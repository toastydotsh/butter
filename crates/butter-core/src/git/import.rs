//! Making a butter repository from a Git repository's history, read from
//! `git fast-export`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Stdio};

use butter_store::object::{ObjectKind, is_reserved_name, is_valid_bookmark_name, validate_name};
use butter_store::{
    ChangeId, Commit, EntryKind, LargeMeta, ObjectId, Received, Signature, Store, StoredObject,
    Tree,
};

use super::{Progress, collect, failed, git, output, parse_ident, run, spawn_error, toplevel};
use super::{trimmed, unquote_path};
use crate::error::{Error, Result};
use crate::large::Policy;
use crate::release::{self, Release, is_valid_release_name};
use crate::repo::{IMPORTING_FILE, REPO_DIR, Repo};
use crate::tree::{FileEntry, Trees};

/// What an import made.
pub struct Imported {
    pub repo: Repo,
    pub commits: u64,
    pub bookmarks: usize,
    pub releases: usize,
    /// The commit Git's `HEAD` named, which the working copy is on.
    pub head: Option<ObjectId>,
    /// What was left out, and why.
    pub warnings: Vec<String>,
}

/// Creates a butter repository at the top of the working tree of the Git
/// repository `dir` is in, with its branches as bookmarks and its tags as
/// releases, and starts the working copy on top of the commit Git's `HEAD`
/// names. Neither Git's repository nor the files are changed: whatever
/// differs from that commit, such as changes not committed to Git, becomes
/// the working copy's change at the next snapshot.
pub fn import(dir: &Path, global_config: Option<&Path>, progress: Progress) -> Result<Imported> {
    let root = toplevel(dir)?;
    super::index::check_not_ours(&root, "import from Git")?;
    let repo_dir = root.join(REPO_DIR);
    if repo_dir.join(IMPORTING_FILE).exists() {
        return Err(Error::IncompleteImport(root));
    }
    if repo_dir.exists() {
        return Err(Error::AlreadyExists(root));
    }
    let head = Head::read(&root)?;
    let tags = read_tags(&root)?;
    let revisions = revisions(&head, &tags);
    let total = count_commits(&root, &revisions)?;
    let repo = Repo::init(&root, global_config)?;
    let marker = repo_dir.join(IMPORTING_FILE);
    let filled = std::fs::write(&marker, b"")
        .map_err(|err| Error::Git(format!("writing {}: {err}", marker.display())))
        .and_then(|()| fill(repo, &head, &tags, &revisions, total, progress));
    match filled {
        Ok(imported) => {
            std::fs::remove_file(&marker)
                .map_err(|err| Error::Git(format!("removing {}: {err}", marker.display())))?;
            Ok(imported)
        }
        Err(err) => {
            // Nothing else has used the new repository, so a retry can
            // start over.
            let _ = std::fs::remove_dir_all(&repo_dir);
            Err(err)
        }
    }
}

/// What Git's `HEAD` names.
struct Head {
    /// The branch checked out, such as `refs/heads/main`.
    branch: Option<Vec<u8>>,
    /// The commit checked out, if there is one yet.
    commit: Option<String>,
    /// Whether a commit is checked out without a branch.
    detached: bool,
}

impl Head {
    fn read(root: &Path) -> Result<Head> {
        let symbolic = output(git(root).args(["symbolic-ref", "-q", "HEAD"]))?;
        let branch = symbolic
            .status
            .success()
            .then(|| trimmed(symbolic.stdout).into_bytes());
        let commit = output(git(root).args(["rev-parse", "-q", "--verify", "HEAD^{commit}"]))?;
        let commit = commit.status.success().then(|| trimmed(commit.stdout));
        Ok(Head {
            detached: branch.is_none() && commit.is_some(),
            branch,
            commit,
        })
    }
}

/// A tag as `git for-each-ref` describes it.
struct GitTag {
    name: String,
    /// The Git ID of the commit it leads to, through any tags it names.
    commit: Option<String>,
    /// An annotated tag's tagger, if it has one, and message.
    annotation: Option<(Option<Signature>, String)>,
}

/// The fields [`read_tags`] asks for, in order.
const TAG_FIELDS: [&str; 7] = [
    "%(refname:strip=2)",
    "%(objecttype)",
    "%(objectname)",
    "%(*objecttype)",
    "%(*objectname)",
    "%(if)%(tagger)%(then)%(tagger)%(end)",
    "%(contents)",
];

/// Every tag. Git's `fast-export` can't send a tag of a tag, so tags are
/// read here, and only the commits they lead to come through the stream.
fn read_tags(root: &Path) -> Result<Vec<GitTag>> {
    let mut format: String = TAG_FIELDS.map(|field| format!("{field}%00")).concat();
    format.push_str("%(contents:signature)%00");
    let listed = run(
        git(root).args(["for-each-ref", &format!("--format={format}"), "refs/tags"]),
        "for-each-ref",
    )?;
    let fields: Vec<&[u8]> = listed.split(|&byte| byte == 0).collect();
    let mut tags = Vec::new();
    // Each tag's fields, and the line break for-each-ref ends it with.
    let (records, _) = fields.as_chunks::<{ TAG_FIELDS.len() + 1 }>();
    for record in records {
        let text = |index: usize| {
            let field: &[u8] = record[index];
            let field = if index == 0 {
                field.strip_prefix(b"\n").unwrap_or(field)
            } else {
                field
            };
            String::from_utf8_lossy(field).into_owned()
        };
        let name = text(0);
        let commit = match (text(1).as_str(), text(3).as_str()) {
            ("commit", _) => Some(text(2)),
            ("tag", "commit") => Some(text(4)),
            _ => None,
        };
        let annotation = (text(1) == "tag").then(|| {
            let tagger = Some(text(5))
                .filter(|tagger| !tagger.is_empty())
                .map(|tagger| parse_ident(tagger.as_bytes()));
            let contents = text(6);
            let message = contents
                .strip_suffix(text(7).as_str())
                .unwrap_or(&contents)
                .trim_end()
                .to_owned();
            (tagger, message)
        });
        tags.push(GitTag {
            name,
            commit,
            annotation,
        });
    }
    Ok(tags)
}

/// The revisions to read besides every branch: the commits tags lead to,
/// and a detached `HEAD`.
fn revisions(head: &Head, tags: &[GitTag]) -> Vec<u8> {
    let mut revisions = Vec::new();
    for commit in tags.iter().filter_map(|tag| tag.commit.as_ref()) {
        revisions.extend_from_slice(commit.as_bytes());
        revisions.push(b'\n');
    }
    if head.detached {
        revisions.extend_from_slice(b"HEAD\n");
    }
    revisions
}

fn count_commits(root: &Path, revisions: &[u8]) -> Result<u64> {
    let mut child = git(root)
        .args(["rev-list", "--count", "--branches", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_error)?;
    feed(&mut child, revisions);
    let counted = child
        .wait_with_output()
        .map_err(|err| Error::Git(format!("waiting for git: {err}")))?;
    if !counted.status.success() {
        return Err(failed("rev-list", &counted.stderr));
    }
    Ok(trimmed(counted.stdout).parse().unwrap_or(0))
}

/// Writes `input` to a child's standard input on another thread, and
/// closes it, so neither side waits on the other.
fn feed(child: &mut Child, input: &[u8]) {
    let mut stdin = child.stdin.take().expect("standard input is piped");
    let input = input.to_vec();
    std::thread::spawn(move || {
        let _ = io::Write::write_all(&mut stdin, &input);
    });
}

fn fill(
    mut repo: Repo,
    head: &Head,
    tags: &[GitTag],
    revisions: &[u8],
    total: u64,
    progress: Progress,
) -> Result<Imported> {
    let root = repo.root().to_owned();
    let mut child = spawn_export(&root)?;
    feed(&mut child, revisions);
    let stdout = child.stdout.take().expect("standard output is piped");
    let stderr = collect(child.stderr.take().expect("standard error is piped"));
    let mut importer = Importer::new(&repo);
    let mut stream = Stream {
        reader: BufReader::with_capacity(1 << 16, stdout),
        pending: None,
        broke: false,
    };
    let read = importer.read(&mut stream, total, progress);
    let stream_broke = stream.broke;
    if read.is_err() {
        let _ = child.kill();
    }
    drop(stream);
    let status = child
        .wait()
        .map_err(|err| Error::Git(format!("waiting for git: {err}")))?;
    let stderr = stderr.join().unwrap_or_default();
    // A stream that stopped short is Git's doing, which it explains.
    match read {
        Err(err) if !stream_broke => return Err(err),
        _ if !status.success() => return Err(failed("fast-export", &stderr)),
        read => read?,
    }
    let found = importer.finish(head, tags)?;

    if !found.bookmarks.is_empty() || !found.extra_heads.is_empty() {
        repo.transact("import from git", None, |view| {
            view.bookmarks.extend(found.bookmarks.clone());
            view.heads.extend(found.extra_heads.iter().copied());
            Ok(())
        })?;
    }
    let mut warnings = found.warnings;
    let mut releases = 0;
    for release in &found.releases {
        match release::create(&repo, release, None) {
            Ok(_) => releases += 1,
            Err(err) => warnings.push(format!("left out tag {}: {err}", release.name)),
        }
    }
    if let Some((commit, tree)) = found.head {
        crate::working_copy::adopt(&repo, tree)?;
        crate::rewrite::new_on(&mut repo, commit, String::new())?;
    }
    Ok(Imported {
        repo,
        commits: found.commits,
        bookmarks: found.bookmarks.len(),
        releases,
        head: found.head.map(|(commit, _)| commit),
        warnings,
    })
}

/// Starts `git fast-export` of every branch and the revisions it's given
/// on standard input.
fn spawn_export(root: &Path) -> Result<Child> {
    let mut command = git(root);
    command.args([
        // Paths come as bytes, not escaped for a terminal.
        "-c",
        "core.quotePath=false",
        "fast-export",
        "--branches",
        "--stdin",
        "--show-original-ids",
        "--use-done-feature",
        "--reencode=yes",
    ]);
    // Older versions of Git drop commit signatures without being asked,
    // and don't know the option.
    if knows_signed_commits(root) {
        command.arg("--signed-commits=strip");
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_error)
}

fn knows_signed_commits(root: &Path) -> bool {
    output(git(root).args(["fast-export", "-h"])).is_ok_and(|help| {
        let text = [help.stdout, help.stderr].concat();
        text.windows(14).any(|window| window == b"signed-commits")
    })
}

/// The lines and data of a fast-export stream.
struct Stream<R> {
    reader: R,
    /// A line read ahead, which the next command starts with.
    pending: Option<Vec<u8>>,
    /// Whether the stream ended early or couldn't be read, which Git's
    /// own error explains better.
    broke: bool,
}

impl<R: BufRead> Stream<R> {
    /// The next line without its line break, or `None` at the end.
    fn line(&mut self) -> Result<Option<Vec<u8>>> {
        if let Some(line) = self.pending.take() {
            return Ok(Some(line));
        }
        let mut line = Vec::new();
        let read = self.reader.read_until(b'\n', &mut line);
        if read.map_err(|err| self.broken(read_error(err)))? == 0 {
            return Ok(None);
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        Ok(Some(line))
    }

    fn unread(&mut self, line: Vec<u8>) {
        self.pending = Some(line);
    }

    /// The `size` bytes of data after a `data` line.
    fn data(&mut self, size: u64) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let read = self.reader.by_ref().take(size).read_to_end(&mut data);
        read.map_err(|err| self.broken(read_error(err)))?;
        if data.len() as u64 != size {
            return Err(self.broken(stopped_early()));
        }
        Ok(data)
    }

    /// Skips the `size` bytes of data after a `data` line.
    fn skip(&mut self, size: u64) -> Result<()> {
        let skipped = io::copy(&mut self.reader.by_ref().take(size), &mut io::sink());
        if skipped.map_err(|err| self.broken(read_error(err)))? != size {
            return Err(self.broken(stopped_early()));
        }
        Ok(())
    }

    /// Notes that the stream broke, with `err`.
    fn broken(&mut self, err: Error) -> Error {
        self.broke = true;
        err
    }
}

fn read_error(err: io::Error) -> Error {
    Error::Git(format!("reading from git fast-export: {err}"))
}

fn stopped_early() -> Error {
    Error::Git("git fast-export stopped partway".to_owned())
}

fn unexpected(line: &[u8]) -> Error {
    Error::Git(format!(
        "git fast-export sent something butter can't read: {}",
        String::from_utf8_lossy(line)
    ))
}

/// The size a `data <size>` line gives. Git also has a delimited form,
/// which fast-export never writes.
fn data_size(rest: &[u8]) -> Result<u64> {
    std::str::from_utf8(rest)
        .ok()
        .and_then(|size| size.parse().ok())
        .ok_or_else(|| unexpected(rest))
}

fn mark_number(rest: &[u8]) -> Result<u64> {
    rest.strip_prefix(b":")
        .and_then(|number| std::str::from_utf8(number).ok())
        .and_then(|number| number.parse().ok())
        .ok_or_else(|| unexpected(rest))
}

/// What a mark in the stream stands for.
#[derive(Clone, Copy)]
enum Mark {
    Blob {
        id: ObjectId,
        size: u64,
    },
    /// Contents the size rule made a large file.
    Large {
        id: ObjectId,
        meta: LargeMeta,
    },
    /// Contents over `max_mib`, which butter doesn't track.
    TooLarge(u64),
    Commit(ObjectId),
}

/// What's kept of an imported commit.
struct KnownCommit {
    tree: ObjectId,
    parents: Vec<ObjectId>,
    committer: Signature,
}

/// Trees an import writes into packs, and reads back before the packs are
/// readable.
struct PackTrees<'a> {
    store: &'a Store,
    received: Received<'a>,
    written: HashMap<ObjectId, Tree>,
    /// The encoded size of the trees in `written`.
    written_bytes: usize,
}

/// How much [`PackTrees`] keeps, encoded, before it makes its packs
/// readable and lets the trees go.
const TREE_BYTES_KEPT: usize = 128 << 20;

impl Trees for PackTrees<'_> {
    fn read_tree(&mut self, id: &ObjectId) -> Result<Tree> {
        match self.written.get(id) {
            Some(tree) => Ok(tree.clone()),
            None => Ok(self.store.read(id)?),
        }
    }

    fn write_tree(&mut self, tree: &Tree) -> Result<ObjectId> {
        let encoded = tree.encode();
        self.written_bytes += encoded.len();
        let id = self.received.add(Tree::KIND, encoded)?;
        self.written.insert(id, tree.clone());
        Ok(id)
    }
}

impl PackTrees<'_> {
    /// Makes everything written so far readable from the store.
    fn make_readable(&mut self) -> Result<()> {
        self.received.make_readable()?;
        self.written.clear();
        self.written_bytes = 0;
        Ok(())
    }
}

/// Why an `M` line's file isn't recorded.
enum Left {
    /// Butter can't track it, for this reason.
    Out(String),
    Error(Error),
}

/// What the stream said, once it's all read.
struct Found {
    bookmarks: BTreeMap<String, ObjectId>,
    releases: Vec<Release>,
    /// Commits to keep visible that no bookmark leads to, such as a tag's.
    extra_heads: Vec<ObjectId>,
    /// The commit to start the working copy on, and its tree.
    head: Option<(ObjectId, ObjectId)>,
    commits: u64,
    warnings: Vec<String>,
}

struct Importer<'a> {
    store: &'a Store,
    policy: &'a Policy,
    trees: PackTrees<'a>,
    marks: HashMap<u64, Mark>,
    /// Each ref's latest commit, as the stream sets them.
    tips: HashMap<Vec<u8>, ObjectId>,
    commits: HashMap<ObjectId, KnownCommit>,
    by_git_id: HashMap<String, ObjectId>,
    /// Blobs a large file pattern made large files, stored again as such.
    made_large: HashMap<ObjectId, LargeMeta>,
    warnings: BTreeSet<String>,
}

impl<'a> Importer<'a> {
    fn new(repo: &'a Repo) -> Self {
        let store = repo.store();
        Importer {
            store,
            policy: repo.large_policy(),
            trees: PackTrees {
                store,
                received: store.receive(),
                written: HashMap::new(),
                written_bytes: 0,
            },
            marks: HashMap::new(),
            tips: HashMap::new(),
            commits: HashMap::new(),
            by_git_id: HashMap::new(),
            made_large: HashMap::new(),
            warnings: BTreeSet::new(),
        }
    }

    fn read<R: BufRead>(
        &mut self,
        stream: &mut Stream<R>,
        total: u64,
        progress: Progress,
    ) -> Result<()> {
        progress(0, total);
        while let Some(line) = stream.line()? {
            if line.is_empty() {
                continue;
            }
            if line == b"blob" {
                self.blob(stream)?;
            } else if let Some(reference) = line.strip_prefix(b"commit ") {
                self.commit(stream, reference.to_vec())?;
                let done = self.commits.len() as u64;
                progress(done, total.max(done));
            } else if let Some(reference) = line.strip_prefix(b"reset ") {
                self.reset(stream, reference.to_vec())?;
            } else if line == b"done" {
                return Ok(());
            } else if !is_ignored(&line) {
                return Err(unexpected(&line));
            }
        }
        Err(stream.broken(stopped_early()))
    }

    fn blob<R: BufRead>(&mut self, stream: &mut Stream<R>) -> Result<()> {
        let mut mark = None;
        while let Some(line) = stream.line()? {
            if let Some(rest) = line.strip_prefix(b"mark ") {
                mark = Some(mark_number(rest)?);
            } else if line.starts_with(b"original-oid ") {
            } else if let Some(rest) = line.strip_prefix(b"data ") {
                let stored = self.store_blob(stream, data_size(rest)?)?;
                if let Some(mark) = mark {
                    self.marks.insert(mark, stored);
                }
                return Ok(());
            } else {
                return Err(unexpected(&line));
            }
        }
        Err(stream.broken(stopped_early()))
    }

    /// Stores a blob's contents as a snapshot would store a file of their
    /// size: as a blob, a large file, or not at all, over `max_mib`.
    fn store_blob<R: BufRead>(&mut self, stream: &mut Stream<R>, size: u64) -> Result<Mark> {
        if self.policy.is_over_max(size) {
            stream.skip(size)?;
            return Ok(Mark::TooLarge(size));
        }
        if self.policy.is_large_size(size) {
            let contents = stream.reader.by_ref().take(size);
            let (id, meta) = self.store.write_large_from(contents)?;
            if meta.size != size {
                return Err(stream.broken(stopped_early()));
            }
            return Ok(Mark::Large { id, meta });
        }
        let contents = stream.data(size)?;
        let id = self.trees.received.add(ObjectKind::Blob, contents)?;
        Ok(Mark::Blob { id, size })
    }

    fn commit<R: BufRead>(&mut self, stream: &mut Stream<R>, reference: Vec<u8>) -> Result<()> {
        let mut mark = None;
        let mut git_id = None;
        let mut author = None;
        let mut committer = None;
        let mut message = Vec::new();
        let mut from = None;
        let mut merges = Vec::new();
        let mut delete_all = false;
        let mut changes = BTreeMap::new();
        while let Some(line) = stream.line()? {
            if line.is_empty() {
                break;
            }
            if let Some(rest) = line.strip_prefix(b"mark ") {
                mark = Some(mark_number(rest)?);
            } else if let Some(rest) = line.strip_prefix(b"original-oid ") {
                git_id = Some(String::from_utf8_lossy(rest).into_owned());
            } else if let Some(rest) = line.strip_prefix(b"author ") {
                author = Some(parse_ident(rest));
            } else if let Some(rest) = line.strip_prefix(b"committer ") {
                committer = Some(parse_ident(rest));
            } else if line.starts_with(b"encoding ") {
            } else if let Some(rest) = line.strip_prefix(b"data ") {
                message = stream.data(data_size(rest)?)?;
            } else if let Some(rest) = line.strip_prefix(b"from ") {
                from = Some(self.commit_mark(rest)?);
            } else if let Some(rest) = line.strip_prefix(b"merge ") {
                merges.push(self.commit_mark(rest)?);
            } else if let Some(rest) = line.strip_prefix(b"M ") {
                self.modify(rest, &mut changes)?;
            } else if let Some(path) = line.strip_prefix(b"D ") {
                changes.insert(unquote_path(path)?, None);
            } else if line == b"deleteall" {
                changes.clear();
                delete_all = true;
            } else {
                stream.unread(line);
                break;
            }
        }

        let git_id = git_id.ok_or_else(|| unexpected(b"a commit without its Git ID"))?;
        let committer = committer.ok_or_else(|| unexpected(b"a commit without a committer"))?;
        // A commit without `from` continues its ref, as fast-import reads it.
        let first = from.or_else(|| self.tips.get(&reference).copied());
        let base = match first {
            Some(parent) if !delete_all => self.commits[&parent].tree,
            _ => Tree::empty_id(),
        };
        let tree = crate::tree::update_in(&mut self.trees, &base, &changes)?;
        let mut parents: Vec<ObjectId> = first.into_iter().chain(merges).collect();
        if parents.is_empty() {
            parents.push(ObjectId::ROOT);
        }
        let commit = Commit {
            tree,
            parents: parents.clone(),
            change_id: change_id_for(&git_id),
            author: author.unwrap_or_else(|| committer.clone()),
            committer: committer.clone(),
            description: String::from_utf8_lossy(&message).trim_end().to_owned(),
        };
        let id = self.trees.received.add(Commit::KIND, commit.encode())?;
        if let Some(mark) = mark {
            self.marks.insert(mark, Mark::Commit(id));
        }
        self.tips.insert(reference, id);
        self.by_git_id.insert(git_id, id);
        self.commits.insert(
            id,
            KnownCommit {
                tree,
                parents,
                committer,
            },
        );
        if self.trees.written_bytes > TREE_BYTES_KEPT {
            self.trees.make_readable()?;
        }
        Ok(())
    }

    /// The commit a `from` or `merge` line names.
    fn commit_mark(&self, rest: &[u8]) -> Result<ObjectId> {
        match self.marks.get(&mark_number(rest)?) {
            Some(Mark::Commit(id)) => Ok(*id),
            _ => Err(unexpected(rest)),
        }
    }

    /// Reads an `M <mode> <mark> <path>` line into `changes`. A file butter
    /// can't track is left out with a warning, and whatever was at its path
    /// before is gone, as it is in Git.
    fn modify(
        &mut self,
        rest: &[u8],
        changes: &mut BTreeMap<Vec<u8>, Option<FileEntry>>,
    ) -> Result<()> {
        let mut parts = rest.splitn(3, |&byte| byte == b' ');
        let (Some(mode), Some(data), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(unexpected(rest));
        };
        let path = unquote_path(path)?;
        let entry = match self.entry(mode, data, &path) {
            Ok(entry) => Some(entry),
            Err(Left::Out(reason)) => {
                let shown = String::from_utf8_lossy(&path);
                self.warn(format!("left out {shown}: {reason}"));
                None
            }
            Err(Left::Error(err)) => return Err(err),
        };
        changes.insert(path, entry);
        Ok(())
    }

    /// The entry an `M` line gives `path`.
    fn entry(
        &mut self,
        mode: &[u8],
        data: &[u8],
        path: &[u8],
    ) -> std::result::Result<FileEntry, Left> {
        let kind = match mode {
            b"100644" | b"644" => EntryKind::File,
            b"100755" | b"755" => EntryKind::Executable,
            b"120000" => EntryKind::Symlink,
            b"160000" => return Err(Left::Out("butter doesn't have submodules".to_owned())),
            _ => return Err(Left::Error(unexpected(mode))),
        };
        if let Some(reason) = why_left_out(path) {
            return Err(Left::Out(reason));
        }
        let mark = mark_number(data).map_err(Left::Error)?;
        match self.marks.get(&mark).copied() {
            Some(Mark::Blob { id, size })
                if kind != EntryKind::Symlink && self.policy.is_large(path, size) =>
            {
                Ok(FileEntry {
                    kind: kind.with_large(true),
                    id,
                    large: Some(self.make_large(id).map_err(Left::Error)?),
                })
            }
            Some(Mark::Blob { id, .. }) => Ok(FileEntry {
                kind,
                id,
                large: None,
            }),
            Some(Mark::Large { id, meta }) if kind != EntryKind::Symlink => Ok(FileEntry {
                kind: kind.with_large(true),
                id,
                large: Some(meta),
            }),
            Some(Mark::Large { .. }) => {
                Err(Left::Out("a symlink can't be a large file".to_owned()))
            }
            Some(Mark::TooLarge(size)) => Err(Left::Out(format!(
                "at {size} bytes, it's over [large_files] max_mib"
            ))),
            Some(Mark::Commit(_)) | None => Err(Left::Error(unexpected(data))),
        }
    }

    /// Stores a blob again as a large file, for a path a large file pattern
    /// names.
    fn make_large(&mut self, id: ObjectId) -> Result<LargeMeta> {
        if let Some(meta) = self.made_large.get(&id) {
            return Ok(*meta);
        }
        self.trees.make_readable()?;
        let contents = self.store.read_blob(&id)?;
        let (_, meta) = self.store.write_large_from(&contents[..])?;
        self.made_large.insert(id, meta);
        Ok(meta)
    }

    fn reset<R: BufRead>(&mut self, stream: &mut Stream<R>, reference: Vec<u8>) -> Result<()> {
        let Some(line) = stream.line()? else {
            return Err(stream.broken(stopped_early()));
        };
        match line.strip_prefix(b"from ") {
            Some(rest) => {
                let commit = self.commit_mark(rest)?;
                self.tips.insert(reference, commit);
            }
            None => {
                self.tips.remove(&reference);
                stream.unread(line);
            }
        }
        Ok(())
    }

    fn warn(&mut self, warning: String) {
        self.warnings.insert(warning);
    }

    /// Makes everything read readable from the store, and works out what
    /// to record. Commits only a branch or tag butter leaves out leads to
    /// stay visible all the same.
    fn finish(mut self, head: &Head, tags: &[GitTag]) -> Result<Found> {
        self.trees.make_readable()?;

        let mut bookmarks = BTreeMap::new();
        for (reference, commit) in &self.tips {
            let reference = String::from_utf8_lossy(reference);
            let Some(name) = reference.strip_prefix("refs/heads/") else {
                continue;
            };
            if is_valid_bookmark_name(name) && !name.starts_with(crate::sync::push::UPLOAD_PREFIX) {
                bookmarks.insert(name.to_owned(), *commit);
            } else {
                self.warnings.insert(format!(
                    "left out the branch {name}: butter can't name a bookmark that"
                ));
            }
        }

        let mut releases = Vec::new();
        for tag in tags {
            let Some(target) = tag.commit.as_ref().and_then(|id| self.by_git_id.get(id)) else {
                self.warnings.insert(format!(
                    "left out the tag {}: it doesn't lead to a commit",
                    tag.name
                ));
                continue;
            };
            if !is_valid_release_name(&tag.name) {
                self.warnings.insert(format!(
                    "left out the tag {}: butter can't name a release that",
                    tag.name
                ));
                continue;
            }
            let committer = &self.commits[target].committer;
            let (tagger, message) = match &tag.annotation {
                Some((tagger, message)) => (tagger.as_ref().unwrap_or(committer), message.as_str()),
                None => (committer, ""),
            };
            releases.push(release_of(&tag.name, *target, tagger, message));
        }

        let head_commit = match (&head.branch, &head.commit) {
            (Some(branch), _) => self.tips.get(branch).copied(),
            (None, Some(git_id)) => self.by_git_id.get(git_id).copied(),
            (None, None) => None,
        };
        // Every ref's commit, and so every commit read, stays visible.
        let reachable = self.ancestors(bookmarks.values().copied());
        let tag_commits = tags
            .iter()
            .filter_map(|tag| tag.commit.as_ref())
            .filter_map(|id| self.by_git_id.get(id).copied());
        let mut extra_heads: Vec<ObjectId> = self
            .tips
            .values()
            .copied()
            .chain(tag_commits)
            .chain(head_commit)
            .filter(|commit| !reachable.contains(commit))
            .collect();
        extra_heads.sort();
        extra_heads.dedup();

        Ok(Found {
            head: head_commit.map(|commit| (commit, self.commits[&commit].tree)),
            commits: self.commits.len() as u64,
            bookmarks,
            releases,
            extra_heads,
            warnings: self.warnings.into_iter().collect(),
        })
    }

    /// `starts` and every imported commit they're built on.
    fn ancestors(&self, starts: impl Iterator<Item = ObjectId>) -> HashSet<ObjectId> {
        let mut found = HashSet::new();
        let mut pending: Vec<ObjectId> = starts.collect();
        while let Some(id) = pending.pop() {
            if let Some(commit) = self.commits.get(&id)
                && found.insert(id)
            {
                pending.extend(commit.parents.iter().copied());
            }
        }
        found
    }
}

/// Stream commands that change nothing an import records.
fn is_ignored(line: &[u8]) -> bool {
    [&b"feature "[..], b"option ", b"progress ", b"checkpoint"]
        .iter()
        .any(|prefix| line.starts_with(prefix))
}

/// Why butter can't track a file at `path`, if it can't.
fn why_left_out(path: &[u8]) -> Option<String> {
    for name in path.split(|&byte| byte == b'/') {
        if is_reserved_name(name) {
            return Some("butter never tracks .butter, .git, or .jj".to_owned());
        }
        if let Err(err) = validate_name(name) {
            return Some(err.to_string());
        }
    }
    crate::tree::check_path(path)
        .err()
        .map(|err| err.to_string())
}

/// The change ID for the Git commit `git_id`, the same each time it's
/// imported.
fn change_id_for(git_id: &str) -> ChangeId {
    let hash = blake3::derive_key("butter git import change ID", git_id.as_bytes());
    let mut bytes = [0; ChangeId::LEN];
    bytes.copy_from_slice(&hash[..ChangeId::LEN]);
    ChangeId::from_bytes(bytes)
}

fn release_of(name: &str, commit: ObjectId, by: &Signature, message: &str) -> Release {
    Release {
        name: name.to_owned(),
        commit,
        author: by.name.clone(),
        email: by.email.clone(),
        time: by.timestamp.millis,
        message: message.to_owned(),
    }
}
