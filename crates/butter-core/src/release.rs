//! Release records: names for commits that never move, like Git's
//! annotated tags.
//!
//! A release names a commit, with a message, who made it, and when. It can
//! be signed by a trusted reviewer, like a review, so a release says who
//! vouched for it. Each is a file in `.butter/releases/`, named by a hash of
//! its name, holding the record and its signature, if it has one. A
//! release's name never points anywhere else: making it again for another
//! commit is refused, and pushing it to a host makes that permanent there.

use std::fs;
use std::io;
use std::path::PathBuf;

use butter_store::ObjectId;
use butter_store::durable::{sync_dir, write_atomic};
use butter_store::object::is_valid_bookmark_name;

use crate::error::{Error, Result, io_error};
use crate::repo::Repo;
use crate::review::{read_signed_file, split_signed, trusted_reviewers, verify_signature};

pub const NAMESPACE: &str = "butter-release";

const HEADER: &str = "butter release v1";
const RELEASES_DIR: &str = "releases";

/// The longest release message, in bytes.
pub const MAX_MESSAGE_LEN: usize = 16 << 10;

/// The longest record, encoded, and the longest file, with its signature,
/// so whatever is stored reads back whole.
pub const MAX_RECORD_LEN: usize = 32 << 10;
pub const MAX_FILE_LEN: usize = 64 << 10;

/// The most releases a repository keeps or a host lists.
pub const MAX_RELEASES: usize = 100_000;

/// A release record, the part a reviewer signs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub name: String,
    pub commit: ObjectId,
    pub author: String,
    pub email: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
    pub message: String,
}

impl Release {
    pub fn encode(&self) -> String {
        let message = serde_json::to_string(&self.message).expect("strings encode");
        format!(
            "{HEADER}\nname {}\ncommit {}\nauthor {}\nemail {}\ntime {}\nmessage {message}\n",
            self.name,
            self.commit.to_hex(),
            self.author,
            self.email,
            self.time
        )
    }

    /// Decodes a record, accepting only its one encoded form.
    pub fn decode(text: &str) -> Option<Release> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        if lines.next()? != HEADER {
            return None;
        }
        let mut field = |key: &str| lines.next()?.strip_prefix(key)?.strip_prefix(' ');
        let name = field("name")?.to_owned();
        let commit = ObjectId::from_hex(field("commit")?)?;
        let author = field("author")?.to_owned();
        let email = field("email")?.to_owned();
        let time = field("time")?.parse().ok()?;
        let message: String = serde_json::from_str(field("message")?).ok()?;
        if lines.next().is_some() {
            return None;
        }
        let release = Release {
            name,
            commit,
            author,
            email,
            time,
            message,
        };
        (release.is_valid() && release.encode() == text).then_some(release)
    }

    fn is_valid(&self) -> bool {
        is_valid_release_name(&self.name)
            && !self.author.contains(['\n', '\r'])
            && !self.email.contains(['\n', '\r'])
            && self.message.len() <= MAX_MESSAGE_LEN
            && self.commit != ObjectId::ROOT
            && self.encode().len() <= MAX_RECORD_LEN
    }
}

/// Whether `name` can name a release: the same rules as a bookmark's name,
/// not one the butter client keeps for itself, and not one that reads as a
/// commit or change ID, since releases arrive from hosts and could otherwise
/// stand in for an ID.
pub fn is_valid_release_name(name: &str) -> bool {
    let like_commit_id = name.bytes().all(|b| b.is_ascii_hexdigit());
    let like_change_id = name.bytes().all(|b| (b'k'..=b'z').contains(&b));
    is_valid_bookmark_name(name)
        && !name.starts_with(crate::sync::push::UPLOAD_PREFIX)
        && !like_commit_id
        && !like_change_id
}

/// A release record as stored: the record, and its signature if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub release: Release,
    /// The file, as stored and as sent to hosts.
    pub file: String,
    pub signature: Signature,
}

/// What a release's signature says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signature {
    Unsigned,
    /// Signed by this trusted reviewer.
    SignedBy(String),
    /// Signed, but not by a trusted reviewer, or not validly.
    Untrusted,
}

/// A record file: the record, then the signature if there is one.
pub fn file(release: &Release, signature: Option<&str>) -> String {
    match signature {
        Some(signature) => format!("{}{}\n", release.encode(), signature.trim_end()),
        None => release.encode(),
    }
}

/// Reads a record file, checking its signature against the trusted
/// reviewers. Returns `None` for a file that isn't a valid record.
pub fn parse(repo: &Repo, file: &str) -> Result<Option<Recorded>> {
    let (reviewers, _) = trusted_reviewers(repo)?;
    Ok(parse_with(file, &reviewers))
}

/// Like [`parse`], with the trusted reviewers already read.
pub(crate) fn parse_with(file: &str, reviewers: &[crate::review::Reviewer]) -> Option<Recorded> {
    if file.len() > MAX_FILE_LEN {
        return None;
    }
    let (text, signature) = match split_signed(file) {
        Some((text, signature)) => (text, Some(signature)),
        None => (file, None),
    };
    let release = Release::decode(text)?;
    let signature = match signature {
        None => Signature::Unsigned,
        Some(signature) => match verify_signature(NAMESPACE, text, signature, reviewers) {
            Ok(reviewer) => Signature::SignedBy(reviewer.name),
            Err(_) => Signature::Untrusted,
        },
    };
    Some(Recorded {
        release,
        file: file.to_owned(),
        signature,
    })
}

fn releases_dir(repo: &Repo) -> PathBuf {
    repo.repo_dir().join(RELEASES_DIR)
}

fn record_path(repo: &Repo, name: &str) -> PathBuf {
    let hash = blake3::Hasher::new_derive_key("butter 2026 release name v1")
        .update(name.as_bytes())
        .finalize();
    releases_dir(repo).join(hash.to_hex().as_str())
}

/// A release by you, now, of `commit` under `name`, for a reviewer to sign
/// or to record unsigned.
pub fn statement(repo: &Repo, name: &str, commit: ObjectId, message: &str) -> Result<Release> {
    if !is_valid_release_name(name) {
        return Err(Error::InvalidBookmarkName(name.to_owned()));
    }
    if commit == ObjectId::ROOT {
        return Err(Error::RootCommit);
    }
    repo.read_commit(&commit)?;
    if get(repo, name)?.is_some() {
        return Err(Error::Sync(format!(
            "a release named {name:?} already exists"
        )));
    }
    let me = repo.signature();
    let release = Release {
        name: name.to_owned(),
        commit,
        author: me.name,
        email: me.email,
        time: me.timestamp.millis,
        message: message.to_owned(),
    };
    if !release.is_valid() {
        return Err(Error::Sync(format!(
            "a release message is at most {MAX_MESSAGE_LEN} bytes, and {MAX_RECORD_LEN} \
             written out, and names and emails can't hold line breaks"
        )));
    }
    Ok(release)
}

/// Records `release`, signed or not. A signature must be a trusted
/// reviewer's. Fails if a release of that name exists already.
pub fn create(repo: &Repo, release: &Release, signature: Option<&str>) -> Result<Recorded> {
    if let Some(signature) = signature {
        let (reviewers, _) = trusted_reviewers(repo)?;
        verify_signature(NAMESPACE, &release.encode(), signature, &reviewers)
            .map_err(|why| Error::Review(format!("the signature {why}")))?;
    }
    let text = file(release, signature);
    let recorded = parse(repo, &text)?
        .ok_or_else(|| Error::Sync("that isn't a valid release record".to_owned()))?;
    store(repo, &recorded, Existing::Refuse)?;
    Ok(recorded)
}

/// How [`store`] treats a release of the same name already here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Existing {
    /// Refuse.
    Refuse,
    /// Leave an identical file alone, and refuse any other.
    SameOk,
    /// Replace a release of the same record without a trusted signature
    /// with this one, signed by a trusted reviewer: the record never
    /// changes, but it can gain a signature.
    SignatureOk,
}

/// Writes a record, unless a release of its name exists, as `existing`
/// says.
pub(crate) fn store(repo: &Repo, recorded: &Recorded, existing: Existing) -> Result<()> {
    let name = &recorded.release.name;
    // Under the operation lock, and only if no `butter gc` ran since this
    // command started, since the record keeps its commit.
    let _lock = repo.lock_operations()?;
    repo.check_not_collected()?;
    if let Some(current) = get(repo, name)? {
        let gains_signature = existing == Existing::SignatureOk
            && current.release == recorded.release
            && !matches!(current.signature, Signature::SignedBy(_))
            && matches!(recorded.signature, Signature::SignedBy(_));
        if existing != Existing::Refuse && current.file == recorded.file {
            return Ok(());
        }
        if !gains_signature {
            return Err(Error::Sync(format!(
                "a release named {name:?} already exists"
            )));
        }
    }
    if !repo.store().contains(&recorded.release.commit) {
        return Err(butter_store::StoreError::NotFound(recorded.release.commit).into());
    }
    let dir = releases_dir(repo);
    let context = || format!("recording a release in {}", dir.display());
    if !dir.exists() {
        crate::repo::create_private_dir_all(&dir)?;
        sync_dir(repo.repo_dir()).map_err(io_error(context()))?;
    }
    write_atomic(&record_path(repo, name), recorded.file.as_bytes())
        .map_err(io_error(context()))?;
    sync_dir(&dir).map_err(io_error(context()))
}

/// Whether a file in the releases directory is named as a record is.
fn is_record_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The release named `name`, if there is one.
pub fn get(repo: &Repo, name: &str) -> Result<Option<Recorded>> {
    let Some(file) = read_signed_file(&record_path(repo, name)) else {
        return Ok(None);
    };
    Ok(parse(repo, &file)?.filter(|recorded| recorded.release.name == name))
}

/// Every release, by name. Files that aren't valid records, or are filed
/// under another name, are skipped.
pub fn list(repo: &Repo) -> Result<Vec<Recorded>> {
    let dir = releases_dir(repo);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
    };
    let (reviewers, _) = trusted_reviewers(repo)?;
    let mut found = Vec::new();
    for entry in entries.take(MAX_RELEASES) {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        if !is_record_name(&entry.file_name()) {
            continue;
        }
        let Some(file) = read_signed_file(&entry.path()) else {
            continue;
        };
        if let Some(recorded) = parse_with(&file, &reviewers)
            && record_path(repo, &recorded.release.name) == entry.path()
        {
            found.push(recorded);
        }
    }
    found.sort_by(|a, b| a.release.name.cmp(&b.release.name));
    Ok(found)
}

/// Deletes a release here. A host that has it keeps it.
pub fn delete(repo: &Repo, name: &str) -> Result<()> {
    if get(repo, name)?.is_none() {
        return Err(Error::Sync(format!("there's no release named {name:?}")));
    }
    let path = record_path(repo, name);
    fs::remove_file(&path).map_err(io_error(format!("removing {}", path.display())))
}

/// The commits every release names, which garbage collection keeps. Fails
/// on a file it can't read, rather than miss one.
pub(crate) fn commits(repo: &Repo) -> Result<Vec<ObjectId>> {
    let dir = releases_dir(repo);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
    };
    let mut commits = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        // A temporary file a write left when it stopped isn't a record.
        if !is_record_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let release = read_signed_file(&path).and_then(|file| {
            let text = split_signed(&file).map_or(file.as_str(), |(text, _)| text);
            Release::decode(text)
        });
        match release {
            Some(release) => commits.push(release.commit),
            None => {
                return Err(Error::Damaged(format!(
                    "{} isn't a release record, and what it names can't be told; move it away",
                    path.display()
                )));
            }
        }
    }
    Ok(commits)
}
