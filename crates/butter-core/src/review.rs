//! Review attestations.
//!
//! A review is a short text payload naming a change and the exact changes it
//! makes, signed with an SSH security key. Butter only verifies signatures;
//! `ssh-keygen` makes them, so it talks to the security key, or to a
//! platform keychain such as the Mac's Secure Enclave through a provider.
//!
//! A review counts only if it's signed with a security key (`sk-ssh-ed25519`
//! or `sk-ecdsa-sha2-nistp256`), the signature says a person touched the key,
//! and the key is one of the trusted reviewers. Any process running as the
//! user can sign with a plain SSH key, including an agent.
//!
//! Trusted reviewers come from `/etc/butter/butter.toml` when it exists, so
//! an agent running as the user can't add its own key; see [`trust_root`].
//!
//! Attestations are stored in `.butter/reviews/<changes>/<hash>`, where
//! `<changes>` is [`changes_id`] in hex and `<hash>` is the BLAKE3 hash of the
//! file, so each file is written once and never changes.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use butter_store::durable::{sync_dir, write_atomic};
use butter_store::{ChangeId, Commit, ObjectId};
use serde::Deserialize;
use ssh_key::{Algorithm, PublicKey, SshSig};

use crate::config::ReviewerConfig;
use crate::diff::diff_trees;
use crate::error::{Error, Result, io_error};
use crate::repo::Repo;

/// The SSH signature namespace for reviews, so a review signature can't be
/// mistaken for any other kind of SSH signature, or the other way around.
pub const NAMESPACE: &str = "butter-review";

/// The system config that lists trusted reviewers. Only root can change it.
pub const SYSTEM_CONFIG: &str = "/etc/butter/butter.toml";

const PAYLOAD_HEADER: &str = "butter review v1";
const SIGNATURE_START: &str = "-----BEGIN SSH SIGNATURE-----";

/// The flag a security key sets in its signature when a person touched it.
const USER_PRESENT: u8 = 0x01;

/// The most read from an attestation file. Real ones are under 2 KiB.
const MAX_ATTESTATION_LEN: u64 = 64 << 10;

/// The most attestations read for one set of changes.
const MAX_ATTESTATIONS: usize = 1000;

/// A person allowed to review, and the security key they sign with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reviewer {
    pub name: String,
    pub key: PublicKey,
    /// Whether this reviewer's trust grants count on this machine.
    pub grants: bool,
    pub kind: KeyKind,
}

/// How a reviewer's key proves a person signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// A security key or platform keychain, whose signatures say a person
    /// touched it.
    SecurityKey,
    /// A plain key only root can read, used by a helper after the operating
    /// system asks for the person's password. Signatures can't show that;
    /// the root-owned config vouches for it.
    SystemPassword,
}

/// What a person signs when they review a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    pub change: ChangeId,
    /// The changes reviewed, from [`changes_id`].
    pub changes: [u8; 32],
    /// The tree the changes applied to when reviewed: the first parent's.
    pub base: ObjectId,
    /// The commit the reviewer looked at.
    pub commit: ObjectId,
    pub reviewer_name: String,
    pub reviewer_email: String,
    /// Milliseconds since the Unix epoch.
    pub time: i64,
}

impl Payload {
    pub fn encode(&self) -> String {
        format!(
            "{PAYLOAD_HEADER}\nchange {}\nchanges {}\nbase {}\ncommit {}\nreviewer {}\nemail {}\ntime {}\n",
            self.change.to_letters(),
            hex(&self.changes),
            self.base.to_hex(),
            self.commit.to_hex(),
            self.reviewer_name,
            self.reviewer_email,
            self.time,
        )
    }

    /// Decodes a payload, accepting only the exact text [`Payload::encode`]
    /// makes, so one review has one signed form.
    fn decode(text: &str) -> Option<Payload> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        if lines.next()? != PAYLOAD_HEADER {
            return None;
        }
        let mut field = |name: &str| lines.next()?.strip_prefix(name)?.strip_prefix(' ');
        let payload = Payload {
            change: ChangeId::from_letters(field("change")?)?,
            changes: from_hex(field("changes")?)?,
            base: ObjectId::from_hex(field("base")?)?,
            commit: ObjectId::from_hex(field("commit")?)?,
            reviewer_name: field("reviewer")?.to_owned(),
            reviewer_email: field("email")?.to_owned(),
            time: field("time")?.parse().ok()?,
        };
        let canonical = lines.next().is_none() && payload.encode() == text;
        canonical.then_some(payload)
    }
}

/// A review whose signature checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub payload: Payload,
    /// The trusted reviewer whose key made the signature.
    pub reviewer: Reviewer,
    /// Whether the commit has moved to a different base since the review.
    /// Its own changes are the same, but what they build on isn't.
    pub moved: bool,
}

/// Where trusted reviewer keys come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustRoot {
    /// `/etc/butter/butter.toml`, which only root can change.
    System,
    /// The global config, because there's no system config. Any process
    /// running as the user can change it.
    User,
    /// The system config exists but others can change it, so no reviewer is
    /// trusted.
    Insecure(String),
}

/// Identifies the changes a commit makes to its first parent: each changed
/// path, with its kind and contents before and after. It doesn't depend on
/// the parent commit, so moving a commit onto a newer base keeps it, unless
/// the base changed one of the same files.
pub fn changes_id(repo: &Repo, commit: &Commit) -> Result<[u8; 32]> {
    let base = base_tree(repo, commit)?;
    let mut hasher = blake3::Hasher::new_derive_key("butter 2026 review changes v1");
    for change in diff_trees(repo.store(), &base, &commit.tree)? {
        hasher.update(&(change.path.len() as u64).to_be_bytes());
        hasher.update(&change.path);
        for side in [&change.before, &change.after] {
            match side {
                Some(entry) => {
                    hasher.update(&[1, entry.kind.tag()]);
                    hasher.update(entry.id.as_bytes());
                }
                None => {
                    hasher.update(&[0]);
                }
            }
        }
    }
    Ok(*hasher.finalize().as_bytes())
}

/// The tree a commit's changes apply to: its first parent's.
fn base_tree(repo: &Repo, commit: &Commit) -> Result<ObjectId> {
    match commit.parents.first() {
        Some(parent) => Ok(repo.read_commit(parent)?.tree),
        None => Ok(crate::repo::empty_tree_id()),
    }
}

/// Whether `key` is a security key, which needs a touch to sign. Platform
/// keychains, such as the Secure Enclave, sign as `sk-ecdsa` keys too.
pub fn is_security_key(key: &PublicKey) -> bool {
    matches!(
        key.algorithm(),
        Algorithm::SkEd25519 | Algorithm::SkEcdsaSha2NistP256
    )
}

/// Builds the payload for reviewing `commit_id` now.
pub fn payload(repo: &Repo, commit_id: &ObjectId) -> Result<Payload> {
    if *commit_id == ObjectId::ROOT {
        return Err(Error::RootCommit);
    }
    let commit = repo.read_commit(commit_id)?;
    let me = repo.signature();
    for field in [&me.name, &me.email] {
        if field.contains(['\n', '\r']) {
            return Err(Error::Review(
                "your name and email can't contain line breaks".to_owned(),
            ));
        }
    }
    Ok(Payload {
        change: commit.change_id,
        changes: changes_id(repo, &commit)?,
        base: base_tree(repo, &commit)?,
        commit: *commit_id,
        reviewer_name: me.name,
        reviewer_email: me.email,
        time: me.timestamp.millis,
    })
}

/// Checks a signature over `payload`, made by `ssh-keygen -Y sign`, and
/// stores the attestation. Returns the review it records.
pub fn record(repo: &Repo, payload: &Payload, signature: &str) -> Result<Review> {
    let text = payload.encode();
    let (reviewers, _) = trusted_reviewers(repo)?;
    let (payload, reviewer) = verify(&text, signature, &reviewers)?;
    let mut file = text.into_bytes();
    file.extend_from_slice(signature.trim_end().as_bytes());
    file.push(b'\n');
    store_file(repo, &payload, &file)?;
    Ok(Review {
        payload,
        reviewer,
        moved: false,
    })
}

/// Stores review files received from a host, keeping only those that
/// verify against the trusted reviewers, since no other would ever count.
pub struct Importer {
    reviewers: Vec<Reviewer>,
}

impl Importer {
    pub fn new(repo: &Repo) -> Result<Importer> {
        Ok(Importer {
            reviewers: trusted_reviewers(repo)?.0,
        })
    }

    /// Checks `file` and, if it's a valid review by a trusted reviewer,
    /// returns its payload without storing it yet.
    pub fn check(&self, file: &str) -> Option<Payload> {
        let (text, signature) = split_signed(file)?;
        verify(text, signature, &self.reviewers)
            .ok()
            .map(|(payload, _)| payload)
    }

    /// Stores a review [`Importer::check`] accepted, in the canonical form:
    /// the payload, the trimmed signature, and one newline, so a host can't
    /// store variants of one review that differ only in whitespace.
    pub fn store(&self, repo: &Repo, payload: &Payload, file: &str) -> Result<()> {
        let (_, signature) = split_signed(file).expect("checked");
        // Re-armored, so variants that wrap or space the signature
        // differently are one file.
        let armored = SshSig::from_pem(signature.trim())
            .and_then(|sig| sig.to_pem(ssh_key::LineEnding::LF))
            .map_err(|err| Error::Review(format!("re-encoding a review signature: {err}")))?;
        let canonical = format!("{}{}\n", payload.encode(), armored.trim_end());
        store_file(repo, payload, canonical.as_bytes())
    }
}

/// Whether the repository has stored any review at all.
pub fn any(repo: &Repo) -> bool {
    fs::read_dir(reviews_dir(repo)).is_ok_and(|mut entries| entries.next().is_some())
}

/// The review files that cover `commit` and verify against the trusted
/// reviewers, exactly as stored, for pushing.
pub fn files(repo: &Repo, commit: &Commit) -> Result<Vec<String>> {
    if !reviews_dir(repo).exists() {
        return Ok(Vec::new());
    }
    let changes = changes_id(repo, commit)?;
    let dir = reviews_dir(repo).join(hex(&changes));
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let (reviewers, _) = trusted_reviewers(repo)?;
    let mut found = Vec::new();
    for entry in entries.take(MAX_ATTESTATIONS) {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        let Some(file) = read_signed_file(&entry.path()) else {
            continue;
        };
        let verified = split_signed(&file)
            .and_then(|(text, signature)| verify(text, signature, &reviewers).ok())
            .is_some_and(|(payload, _)| {
                payload.changes == changes && payload.change == commit.change_id
            });
        if verified {
            found.push(file);
        }
    }
    found.sort();
    Ok(found)
}

/// Writes a review file under its changes ID, named by its hash, so each
/// file is written once.
fn store_file(repo: &Repo, payload: &Payload, file: &[u8]) -> Result<()> {
    let dir = reviews_dir(repo).join(hex(&payload.changes));
    let context = || format!("recording a review in {}", dir.display());
    let created = !dir.exists();
    fs::DirBuilder::new()
        .recursive(true)
        .create(&dir)
        .map_err(io_error(context()))?;
    if created {
        sync_dir(dir.parent().expect("has a parent")).map_err(io_error(context()))?;
    }
    let name = blake3::hash(file).to_hex().to_string();
    let path = dir.join(name);
    if !path.exists() {
        write_atomic(&path, file).map_err(io_error(context()))?;
    }
    Ok(())
}

/// The reviews that cover `commit` and verify against the trusted reviewers,
/// oldest first. Attestations that don't verify are skipped: anyone who can
/// write to the repository can add a file.
pub fn reviews(repo: &Repo, commit: &Commit) -> Result<Vec<Review>> {
    // Skips comparing trees in repositories without any reviews.
    if !reviews_dir(repo).exists() {
        return Ok(Vec::new());
    }
    let changes = changes_id(repo, commit)?;
    let dir = reviews_dir(repo).join(hex(&changes));
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
    };
    let (reviewers, _) = trusted_reviewers(repo)?;
    let base = base_tree(repo, commit)?;
    let mut found = Vec::new();
    for entry in entries.take(MAX_ATTESTATIONS) {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        let Some(file) = read_signed_file(&entry.path()) else {
            continue;
        };
        let Some((text, signature)) = split_signed(&file) else {
            continue;
        };
        let Ok((payload, reviewer)) = verify(text, signature, &reviewers) else {
            continue;
        };
        if payload.changes == changes && payload.change == commit.change_id {
            found.push(Review {
                moved: payload.base != base,
                payload,
                reviewer,
            });
        }
    }
    found.sort_by_key(|review| review.payload.time);
    Ok(found)
}

/// Reads a regular file, never following a symlink or waiting on a pipe.
pub(crate) fn read_signed_file(path: &Path) -> Option<String> {
    use std::io::Read;

    let file = crate::sys::open_no_follow(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_ATTESTATION_LEN)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// Splits a signed file into the signed text and the armored signature.
/// Signed lines all start with a field name, so none can be the
/// signature's first line.
pub(crate) fn split_signed(file: &str) -> Option<(&str, &str)> {
    let start = file.find(&format!("\n{SIGNATURE_START}"))? + 1;
    Some(file.split_at(start))
}

/// Checks that `signature` is a valid review signature over `text` by one of
/// `reviewers`, made with a security key a person touched.
pub fn verify(text: &str, signature: &str, reviewers: &[Reviewer]) -> Result<(Payload, Reviewer)> {
    let payload = Payload::decode(text)
        .ok_or_else(|| Error::Review("the review covers an unknown payload".to_owned()))?;
    let reviewer = verify_signature(NAMESPACE, text, signature, reviewers)
        .map_err(|why| Error::Review(format!("the review signature {why}")))?;
    Ok((payload, reviewer))
}

/// Checks that `signature` is a valid signature over `text` in `namespace`
/// by one of `reviewers`, made with a security key a person touched. Returns
/// the reviewer, or why it isn't valid.
pub(crate) fn verify_signature(
    namespace: &str,
    text: &str,
    signature: &str,
    reviewers: &[Reviewer],
) -> std::result::Result<Reviewer, &'static str> {
    let sig = SshSig::from_pem(signature.trim()).map_err(|_| "isn't an SSH signature")?;
    if sig.namespace() != namespace {
        return Err("is for something else");
    }
    let reviewer = reviewers
        .iter()
        .find(|reviewer| reviewer.key.key_data() == sig.public_key())
        .ok_or("was made with a key that isn't a trusted reviewer's")?;
    let key = &reviewer.key;
    // The flags byte's position depends on the signature matching the key.
    if sig.algorithm() != key.algorithm() {
        return Err("doesn't match its key's type");
    }
    match reviewer.kind {
        KeyKind::SystemPassword => {
            if key.algorithm() != Algorithm::Ed25519 {
                return Err("was made with an unexpected kind of key");
            }
            key.verify(namespace, text.as_bytes(), &sig)
                .map_err(|_| "doesn't match what it signs")?;
        }
        KeyKind::SecurityKey => {
            if !is_security_key(key) {
                return Err("wasn't made with a security key");
            }
            // Credentials for websites have other application strings, so a
            // touch meant for a website can never sign for butter.
            let application = match key.key_data() {
                ssh_key::public::KeyData::SkEd25519(sk) => sk.application(),
                ssh_key::public::KeyData::SkEcdsaSha2NistP256(sk) => sk.application(),
                _ => "",
            };
            if !application.starts_with("ssh:") {
                return Err("was made with a key that isn't for SSH");
            }
            key.verify(namespace, text.as_bytes(), &sig)
                .map_err(|_| "doesn't match what it signs")?;
            // A security key signature ends with a flags byte and a 4-byte
            // counter.
            let bytes = sig.signature_bytes();
            let flags = bytes
                .len()
                .checked_sub(5)
                .map(|at| bytes[at])
                .ok_or("is too short")?;
            if flags & USER_PRESENT == 0 {
                return Err("was made without touching the security key");
            }
        }
    }
    Ok(reviewer.clone())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SystemConfig {
    review: SystemReviewConfig,
    secrets: SystemSecretsConfig,
}

/// Secret rules turned off, and allowlists, for every repository on the
/// machine. Hiding findings is a standing unredaction, so when the system
/// config exists, only it can.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SystemSecretsConfig {
    pub disabled: Vec<String>,
    pub allowlists: Vec<butter_scan::Allowlist>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SystemReviewConfig {
    reviewers: Vec<ReviewerConfig>,
    /// The signing helper that asks for the person's system password, such
    /// as `butter-review-signer` run through pkexec on Linux.
    helper: Option<PathBuf>,
    /// Where pkexec is, so it's never looked up through `PATH`, which an
    /// agent could change.
    pkexec: Option<PathBuf>,
}

/// The system's password-protected signing helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemSigner {
    pub helper: PathBuf,
    pub pkexec: PathBuf,
}

/// Where trusted reviewers come from on this machine.
pub fn trust_root() -> TrustRoot {
    trust_root_at(Path::new(SYSTEM_CONFIG))
}

/// Windows has no root-owned system config, so reviewers come from the
/// user's config.
#[cfg(windows)]
fn trust_root_at(_system: &Path) -> TrustRoot {
    TrustRoot::User
}

#[cfg(unix)]
fn trust_root_at(system: &Path) -> TrustRoot {
    use std::os::unix::fs::MetadataExt;

    match fs::symlink_metadata(system) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return TrustRoot::User,
        Err(err) => return TrustRoot::Insecure(format!("can't read {}: {err}", system.display())),
    }
    // NixOS links /etc files into the Nix store, so follow links and check
    // the real file, and every directory on the way to it and to the link.
    let real = match fs::canonicalize(system) {
        Ok(real) => real,
        Err(err) => return TrustRoot::Insecure(format!("can't read {}: {err}", system.display())),
    };
    let insecure = |path: &Path| {
        TrustRoot::Insecure(format!(
            "{} must be owned by root and writable only by root",
            path.display()
        ))
    };
    match fs::metadata(&real) {
        Ok(metadata) if metadata.uid() == 0 && metadata.mode() & 0o022 == 0 => {}
        _ => return insecure(&real),
    }
    let dirs = real
        .ancestors()
        .skip(1)
        .chain(system.ancestors().skip(1))
        .filter(|dir| !dir.as_os_str().is_empty());
    for dir in dirs {
        // Sticky directories, such as /nix/store, only let owners replace
        // their own entries.
        let safe = fs::metadata(dir).is_ok_and(|metadata| {
            metadata.uid() == 0 && (metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0)
        });
        if !safe {
            return insecure(dir);
        }
    }
    TrustRoot::System
}

/// The trusted reviewers, and where they came from. With an insecure or
/// unreadable system config, nobody is trusted.
pub fn trusted_reviewers(repo: &Repo) -> Result<(Vec<Reviewer>, TrustRoot)> {
    let mut root = trust_root();
    let reviewers = match &root {
        TrustRoot::System => match read_system_config(Path::new(SYSTEM_CONFIG)) {
            Ok(config) => parse_reviewers(&config.reviewers, true),
            Err(why) => {
                root = TrustRoot::Insecure(why);
                Vec::new()
            }
        },
        TrustRoot::User => parse_reviewers(&repo.config().review.reviewers, false),
        TrustRoot::Insecure(_) => Vec::new(),
    };
    Ok((reviewers, root))
}

/// The system-password signing helper the system config names, if the
/// system config is trusted.
pub fn system_signer() -> Option<SystemSigner> {
    if trust_root() != TrustRoot::System {
        return None;
    }
    let config = read_system_config(Path::new(SYSTEM_CONFIG)).ok()?;
    Some(SystemSigner {
        helper: config.helper?,
        pkexec: config
            .pkexec
            .unwrap_or_else(|| PathBuf::from("/usr/bin/pkexec")),
    })
}

fn read_system_config(path: &Path) -> std::result::Result<SystemReviewConfig, String> {
    Ok(read_system_file(path)?.review)
}

fn read_system_file(path: &Path) -> std::result::Result<SystemConfig, String> {
    let text =
        fs::read_to_string(path).map_err(|err| format!("can't read {}: {err}", path.display()))?;
    toml::from_str(&text).map_err(|err| format!("{} isn't valid: {err}", path.display()))
}

/// Where turning secret rules off and allowlists come from: the system
/// config when it's trusted, nothing when it exists but isn't, and
/// otherwise `None`, meaning the global config.
pub fn system_secrets() -> Option<SystemSecretsConfig> {
    match trust_root() {
        TrustRoot::User => None,
        TrustRoot::System => Some(
            read_system_file(Path::new(SYSTEM_CONFIG))
                .map(|config| config.secrets)
                .unwrap_or_default(),
        ),
        TrustRoot::Insecure(_) => Some(SystemSecretsConfig::default()),
    }
}

/// Reviewers whose entries are valid. A bad entry is skipped rather than
/// failing every command that shows reviews. System-password keys count
/// only from the system config, since only root can vouch that a key is
/// out of the user's reach.
fn parse_reviewers(configs: &[ReviewerConfig], system: bool) -> Vec<Reviewer> {
    configs
        .iter()
        .filter_map(|reviewer| {
            let key = PublicKey::from_openssh(reviewer.key.trim()).ok()?;
            let kind = match reviewer.signer.as_deref() {
                None => KeyKind::SecurityKey,
                Some("system-password") if system => KeyKind::SystemPassword,
                Some(_) => return None,
            };
            Some(Reviewer {
                name: reviewer.name.clone(),
                key,
                grants: reviewer.grants,
                kind,
            })
        })
        .collect()
}

/// Your signing key file from the global config, with a leading `~/`
/// expanded.
pub fn key_file(repo: &Repo) -> Option<PathBuf> {
    let path = repo.config().review.key.as_ref()?;
    match (path.strip_prefix("~"), crate::sys::home_dir()) {
        (Ok(rest), Some(home)) => Some(home.join(rest)),
        _ => Some(path.clone()),
    }
}

/// Reads the public key for `path`, which names either a public key file or
/// a private key file with a `.pub` file beside it.
pub fn read_public_key(path: &Path) -> Result<PublicKey> {
    let public = public_key_path(path);
    let text = fs::read_to_string(&public).map_err(io_error(format!(
        "reading your review key {}",
        public.display()
    )))?;
    PublicKey::from_openssh(text.trim()).map_err(|err| {
        Error::Review(format!(
            "{} isn't an SSH public key: {err}",
            public.display()
        ))
    })
}

fn public_key_path(path: &Path) -> PathBuf {
    if path.extension().is_some_and(|ext| ext == "pub") {
        path.to_owned()
    } else {
        let mut public = path.as_os_str().to_owned();
        public.push(".pub");
        PathBuf::from(public)
    }
}

fn reviews_dir(repo: &Repo) -> PathBuf {
    repo.repo_dir().join("reviews")
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// A security key made in software, for tests. Its signatures verify like a
/// real key's, which is why butter only trusts the reviewer keys you list.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use ed25519_dalek::Signer;
    use ssh_key::public::{Ed25519PublicKey, KeyData, SkEd25519};
    use ssh_key::{Algorithm, HashAlg, LineEnding, PublicKey, Signature, SshSig};

    use super::NAMESPACE;

    pub struct SoftwareSecurityKey(ed25519_dalek::SigningKey);

    impl SoftwareSecurityKey {
        pub fn new(seed: u8) -> Self {
            Self(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]))
        }

        pub fn public_key(&self) -> PublicKey {
            let key = Ed25519PublicKey::from(&self.0.verifying_key());
            PublicKey::new(KeyData::SkEd25519(SkEd25519::new(key, "ssh:")), "")
        }

        /// Signs `message` in the `butter-review` namespace, as
        /// `ssh-keygen -Y sign` does, with the user-presence flag set or not.
        pub fn sign(&self, message: &[u8], touched: bool) -> String {
            self.sign_in(NAMESPACE, message, touched)
        }

        pub fn sign_in(&self, namespace: &str, message: &[u8], touched: bool) -> String {
            use ssh_key::sha2::{Digest, Sha256};

            let signed = SshSig::signed_data(namespace, HashAlg::Sha512, message).unwrap();
            let flags_and_counter = [u8::from(touched), 0, 0, 0, 1];
            let mut data = Sha256::digest("ssh:").to_vec();
            data.extend(flags_and_counter);
            data.extend(Sha256::digest(&signed));
            let mut bytes = self.0.sign(&data).to_bytes().to_vec();
            bytes.extend(flags_and_counter);
            let signature = Signature::new(Algorithm::SkEd25519, bytes).unwrap();
            SshSig::new(
                self.public_key().key_data().clone(),
                namespace,
                HashAlg::Sha512,
                signature,
            )
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::SoftwareSecurityKey;
    use super::*;
    use crate::rewrite::{describe, new_commit};
    use crate::working_copy::snapshot;

    struct Setup {
        _dir: tempfile::TempDir,
        root: PathBuf,
        repo: Repo,
        key: SoftwareSecurityKey,
    }

    /// A repository whose global config makes `key` your review key.
    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir(&root).unwrap();
        let key = SoftwareSecurityKey::new(7);
        let public = dir.path().join("id_ed25519_sk.pub");
        fs::write(&public, key.public_key().to_openssh().unwrap()).unwrap();
        let global = dir.path().join("butter.toml");
        fs::write(
            &global,
            format!(
                "[user]\nname = \"Mohammad\"\nemail = \"m@example.com\"\n\
                 [review]\nkey = {:?}\n\
                 [[review.reviewers]]\nname = \"Mohammad\"\nkey = {:?}\n",
                dir.path().join("id_ed25519_sk"),
                key.public_key().to_openssh().unwrap(),
            ),
        )
        .unwrap();
        let repo = Repo::init(&root, Some(&global)).unwrap();
        Setup {
            _dir: dir,
            root,
            repo,
            key,
        }
    }

    fn edit(setup: &mut Setup, path: &str, contents: &str) -> ObjectId {
        fs::write(setup.root.join(path), contents).unwrap();
        snapshot(&mut setup.repo).unwrap();
        setup.repo.working_copy_commit_id().unwrap()
    }

    fn review(setup: &Setup, commit: &ObjectId) -> Result<Review> {
        let payload = payload(&setup.repo, commit)?;
        let signature = setup.key.sign(payload.encode().as_bytes(), true);
        record(&setup.repo, &payload, &signature)
    }

    fn reviewed_by(setup: &Setup, commit: &ObjectId) -> Vec<String> {
        let commit = setup.repo.read_commit(commit).unwrap();
        reviews(&setup.repo, &commit)
            .unwrap()
            .into_iter()
            .map(|review| review.reviewer.name)
            .collect()
    }

    #[test]
    fn a_signed_review_covers_its_commit() {
        let mut setup = setup();
        let commit = edit(&mut setup, "a", "one");
        assert!(reviewed_by(&setup, &commit).is_empty());
        let review = review(&setup, &commit).unwrap();
        assert_eq!(review.payload.reviewer_name, "Mohammad");
        assert_eq!(reviewed_by(&setup, &commit), ["Mohammad"]);
    }

    #[test]
    fn editing_a_reviewed_change_makes_it_unreviewed() {
        let mut setup = setup();
        let commit = edit(&mut setup, "a", "one");
        review(&setup, &commit).unwrap();
        let edited = edit(&mut setup, "a", "two");
        assert!(reviewed_by(&setup, &edited).is_empty());
    }

    #[test]
    fn rewriting_a_parent_keeps_the_review() {
        let mut setup = setup();
        let parent = setup.repo.working_copy_commit_id().unwrap();
        new_commit(&mut setup.repo, String::new()).unwrap();
        let child = edit(&mut setup, "a", "one");
        review(&setup, &child).unwrap();

        describe(&mut setup.repo, parent, "Parent".to_owned(), true).unwrap();
        let rebased = setup.repo.working_copy_commit_id().unwrap();
        assert_ne!(rebased, child);
        assert_eq!(reviewed_by(&setup, &rebased), ["Mohammad"]);
    }

    #[test]
    fn rejects_signatures_that_dont_prove_a_person_reviewed() {
        let mut setup = setup();
        let commit = edit(&mut setup, "a", "one");
        let payload = payload(&setup.repo, &commit).unwrap();
        let text = payload.encode();
        let rejects = |signature: &str, why: &str| {
            let err = record(&setup.repo, &payload, signature).unwrap_err();
            assert!(err.to_string().contains(why), "{err}");
        };

        rejects(
            &setup.key.sign(text.as_bytes(), false),
            "without touching the security key",
        );
        rejects(
            &SoftwareSecurityKey::new(8).sign(text.as_bytes(), true),
            "isn't a trusted reviewer's",
        );
        rejects(
            &setup.key.sign_in("butter-trust", text.as_bytes(), true),
            "is for something else",
        );
        let other = text.clone() + "x";
        rejects(
            &setup.key.sign(other.as_bytes(), true),
            "doesn't match what it signs",
        );
        rejects("not a signature", "isn't an SSH signature");
        assert!(reviewed_by(&setup, &commit).is_empty());
    }

    #[test]
    fn rejects_reviewer_keys_that_arent_security_keys() {
        use ssh_key::private::{Ed25519Keypair, PrivateKey};

        let private = PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32]));
        let reviewers = [Reviewer {
            name: "Essam".to_owned(),
            key: private.public_key().clone(),
            grants: false,
            kind: KeyKind::SecurityKey,
        }];
        let text = Payload::sample().encode();
        let sig = SshSig::sign(
            &private,
            NAMESPACE,
            ssh_key::HashAlg::Sha512,
            text.as_bytes(),
        )
        .unwrap()
        .to_pem(ssh_key::LineEnding::LF)
        .unwrap();
        let err = verify(&text, &sig, &reviewers).unwrap_err();
        assert!(
            err.to_string().contains("wasn't made with a security key"),
            "{err}"
        );
    }

    #[test]
    fn ignores_attestations_that_dont_verify() {
        let mut setup = setup();
        let commit = edit(&mut setup, "a", "one");
        review(&setup, &commit).unwrap();
        let dir = reviews_dir(&setup.repo);
        let changes_dir = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let file = fs::read_dir(&changes_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let forged = fs::read_to_string(&file)
            .unwrap()
            .replace("reviewer Mohammad", "reviewer Essam");
        fs::write(&file, forged).unwrap();
        fs::write(changes_dir.join("junk"), "junk").unwrap();
        // A pipe would block a plain read forever.
        assert!(
            std::process::Command::new("mkfifo")
                .arg(changes_dir.join("pipe"))
                .status()
                .unwrap()
                .success()
        );
        assert!(reviewed_by(&setup, &commit).is_empty());
    }

    #[test]
    fn payloads_round_trip_and_must_be_canonical() {
        let payload = Payload::sample();
        assert_eq!(Payload::decode(&payload.encode()), Some(payload.clone()));
        let text = payload.encode();
        for altered in [
            text.clone() + "extra line\n",
            text.replace("changes ab", "changes AB"),
            text.replace("time 1", "time +1"),
            text.replace("time 1", "time 01"),
        ] {
            assert_eq!(Payload::decode(&altered), None, "{altered}");
        }
    }

    #[test]
    fn a_review_moved_to_another_base_is_marked_moved() {
        use butter_store::Commit;

        let mut setup = setup();
        let reviewed = edit(&mut setup, "a", "one");
        review(&setup, &reviewed).unwrap();
        let reviewed = setup.repo.read_commit(&reviewed).unwrap();

        // Make trees {a, b} and {b}, then a commit with the reviewed change
        // ID that adds `a` on top of a base holding `b`.
        new_commit(&mut setup.repo, String::new()).unwrap();
        let both = edit(&mut setup, "b", "two");
        let both = setup.repo.read_commit(&both).unwrap().tree;
        fs::remove_file(setup.root.join("a")).unwrap();
        snapshot(&mut setup.repo).unwrap();
        let only_b = setup.repo.working_copy_commit_id().unwrap();
        let only_b = setup.repo.read_commit(&only_b).unwrap().tree;
        let base = setup
            .repo
            .store()
            .write(&Commit {
                tree: only_b,
                parents: vec![ObjectId::ROOT],
                change_id: ChangeId::random(),
                ..reviewed.clone()
            })
            .unwrap();
        let moved = Commit {
            tree: both,
            parents: vec![base],
            ..reviewed.clone()
        };

        let found = reviews(&setup.repo, &moved).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].moved);
        assert!(!reviews(&setup.repo, &reviewed).unwrap()[0].moved);
    }

    #[test]
    #[cfg(unix)]
    fn the_system_config_counts_only_if_only_root_can_change_it() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("butter.toml");
        assert_eq!(trust_root_at(&system), TrustRoot::User);
        // Tests don't run as root, so a file they make is never trusted.
        fs::write(&system, "").unwrap();
        assert!(matches!(trust_root_at(&system), TrustRoot::Insecure(_)));
        // A link to a file others can write is just as insecure.
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&system, &link).unwrap();
        assert!(matches!(trust_root_at(&link), TrustRoot::Insecure(_)));
    }

    fn reviewer_config(name: &str, key: &PublicKey, signer: Option<&str>) -> ReviewerConfig {
        ReviewerConfig {
            name: name.to_owned(),
            key: key.to_openssh().unwrap(),
            grants: false,
            signer: signer.map(str::to_owned),
        }
    }

    #[test]
    fn a_missing_or_bad_reviewer_key_doesnt_break_showing_reviews() {
        let essam = SoftwareSecurityKey::new(5).public_key();
        let mut broken = reviewer_config("Broken", &essam, None);
        broken.key = "not a key".to_owned();
        let reviewers = parse_reviewers(&[broken, reviewer_config("Essam", &essam, None)], false);
        assert_eq!(reviewers.len(), 1);
        assert_eq!(reviewers[0].name, "Essam");
    }

    #[test]
    fn system_password_keys_count_only_from_the_system_config() {
        use ssh_key::private::{Ed25519Keypair, PrivateKey};

        let private = PrivateKey::from(Ed25519Keypair::from_seed(&[4; 32]));
        let entry = [reviewer_config(
            "Mohammad",
            private.public_key(),
            Some("system-password"),
        )];
        assert!(parse_reviewers(&entry, false).is_empty());
        let reviewers = parse_reviewers(&entry, true);
        assert_eq!(reviewers[0].kind, KeyKind::SystemPassword);

        let text = Payload::sample().encode();
        let sig = SshSig::sign(
            &private,
            NAMESPACE,
            ssh_key::HashAlg::Sha512,
            text.as_bytes(),
        )
        .unwrap()
        .to_pem(ssh_key::LineEnding::LF)
        .unwrap();
        let (_, reviewer) = verify(&text, &sig, &reviewers).unwrap();
        assert_eq!(reviewer.name, "Mohammad");
        let other = Payload::sample().encode();
        assert!(verify(&other, &sig, &reviewers).is_err());

        // An unknown signer kind is skipped, not treated as a security key.
        let unknown = [reviewer_config("X", private.public_key(), Some("magic"))];
        assert!(parse_reviewers(&unknown, true).is_empty());
    }

    impl Payload {
        fn sample() -> Payload {
            Payload {
                change: ChangeId::random(),
                changes: [0xab; 32],
                base: ObjectId::ROOT,
                commit: ObjectId::ROOT,
                reviewer_name: "Essam".to_owned(),
                reviewer_email: "e@example.com".to_owned(),
                time: 1_700_000_000_000,
            }
        }
    }
}
