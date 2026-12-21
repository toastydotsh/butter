//! Writing a butter repository's bookmarks and releases to Git, through
//! `git fast-import`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::process::{ChildStdin, Stdio};

use butter_store::{Commit, EntryKind, ObjectId, Signature, Store, Timestamp};

use super::trimmed;
use super::{Progress, collect, failed, format_ident, git, output, quote_path, run, spawn_error};
use crate::diff::diff_trees;
use crate::error::{Error, Result};
use crate::release::Release;
use crate::repo::{Repo, empty_tree_id};
use crate::tree::FileEntry;

/// The ref commits are written to before the branches and tags are set,
/// which `git fast-import` needs, deleted after.
const EXPORT_REF: &str = "refs/butter/export";

/// What an export wrote.
pub struct Exported {
    pub commits: u64,
    pub branches: usize,
    pub tags: usize,
    /// Whether the Git repository was made for the export.
    pub created: bool,
    /// The branch Git's `HEAD` is on, if it's one the export wrote.
    pub head: Option<String>,
    /// Visible commits with changes or a description that no bookmark or
    /// release leads to, so Git doesn't have them.
    pub left_out: usize,
    /// What was left out, and why.
    pub warnings: Vec<String>,
}

/// Writes every bookmark to the Git repository at `dir` as a branch of the
/// same name, and every release as an annotated tag, with the commits they
/// lead to, making the Git repository first if there's none. Branches and
/// tags of those names are replaced, whatever they held. Change IDs,
/// timelines, reviews, and trust grants have no place in Git and are left
/// out. If the branch Git has checked out moves, Git's index is reset to
/// it; the files on disk are left as they are.
pub fn export(repo: &Repo, dir: &Path, progress: Progress) -> Result<Exported> {
    super::index::check_not_ours(dir, "export to Git")?;
    let mut warnings = Vec::new();
    let mut branches = Vec::new();
    for (name, commit) in &repo.view().bookmarks {
        if is_git_ref_name(name) {
            branches.push((name.clone(), *commit));
        } else {
            warnings.push(format!(
                "left out the bookmark {name}: Git can't name a branch that"
            ));
        }
    }
    let mut tags = Vec::new();
    for recorded in crate::release::list(repo)? {
        if is_git_ref_name(&recorded.release.name) {
            tags.push(recorded.release);
        } else {
            warnings.push(format!(
                "left out the release {}: Git can't name a tag that",
                recorded.release.name
            ));
        }
    }
    if branches.is_empty() && tags.is_empty() {
        return Err(Error::Git(
            "there's nothing to export without bookmarks or releases; set one with \
             `butter bookmark set main`"
                .to_owned(),
        ));
    }
    let targets: Vec<ObjectId> = branches
        .iter()
        .map(|(_, commit)| *commit)
        .chain(tags.iter().map(|tag| tag.commit))
        .collect();
    let order = parents_first(repo, &targets)?;

    let has_git_dir = dir.join(".git").exists();
    let bare = !has_git_dir && is_bare(dir)?;
    let created = !has_git_dir && !bare;
    // A directory with nothing in it gets the files too.
    let empty = std::fs::read_dir(dir).map_or(true, |mut entries| entries.next().is_none());
    check_ref_conflicts(dir, &branches, &tags, created)?;
    if created {
        std::fs::create_dir_all(dir)
            .map_err(|err| Error::Git(format!("creating {}: {err}", dir.display())))?;
        run(git(dir).args(["init", "-q"]), "init")?;
    }
    crate::repo::hide_from_git(repo.repo_dir())?;
    let old_head = resolve(dir, "HEAD")?;

    let written = write_history(repo, dir, &order, &branches, &tags, progress);
    // Whatever was written, the temporary ref goes, and the index follows
    // a branch that moved under it.
    let removed = run(
        git(dir).args(["update-ref", "-d", EXPORT_REF]),
        "update-ref",
    );
    if created
        && written.is_ok()
        && let Some(branch) = branch_to_check_out(repo, &branches)
    {
        let reference = format!("refs/heads/{branch}");
        run(
            git(dir).args(["symbolic-ref", "HEAD", &reference]),
            "symbolic-ref",
        )?;
    }
    if !bare {
        let new_head = resolve(dir, "HEAD")?;
        if new_head.is_some() && new_head != old_head {
            let reset: &[&str] = if created && empty {
                &["reset", "-q", "--hard"]
            } else {
                &["reset", "-q"]
            };
            run(git(dir).args(reset), "reset")?;
        }
    }
    written?;
    removed?;
    let head =
        checked_out_branch(dir)?.filter(|branch| branches.iter().any(|(name, _)| name == branch));

    let exported: HashSet<ObjectId> = order.iter().map(|(id, _)| *id).collect();
    Ok(Exported {
        commits: order.len() as u64,
        branches: branches.len(),
        tags: tags.len(),
        created,
        head,
        left_out: count_left_out(repo, &exported)?,
        warnings,
    })
}

/// Whether `dir` is a bare Git repository itself.
fn is_bare(dir: &Path) -> Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    let found = output(git(dir).args(["rev-parse", "--is-bare-repository", "--git-dir"]))?;
    Ok(found.status.success() && trimmed(found.stdout) == "true\n.")
}

/// Fails if Git couldn't hold every ref the export writes beside the
/// others: one can't be named like a directory of another, as `a` and
/// `a/b` would be. Checked first, since `git fast-import` finds out only
/// after moving some refs.
fn check_ref_conflicts(
    dir: &Path,
    branches: &[(String, ObjectId)],
    tags: &[Release],
    created: bool,
) -> Result<()> {
    let written: Vec<String> = branches
        .iter()
        .map(|(name, _)| format!("refs/heads/{name}"))
        .chain(tags.iter().map(|tag| format!("refs/tags/{}", tag.name)))
        .collect();
    let mut all: BTreeSet<String> = written.iter().cloned().collect();
    if !created {
        let listed = run(
            git(dir).args(["for-each-ref", "--format=%(refname)"]),
            "for-each-ref",
        )?;
        all.extend(String::from_utf8_lossy(&listed).lines().map(str::to_owned));
    }
    for reference in &written {
        let below = format!("{reference}/");
        let nested = all
            .range(below.clone()..)
            .next()
            .filter(|other| other.starts_with(&below));
        let above = reference
            .match_indices('/')
            .map(|(slash, _)| &reference[..slash])
            .find(|prefix| all.contains(*prefix));
        if let Some(other) = nested.map(String::as_str).or(above) {
            return Err(Error::Git(format!(
                "Git can't have both {reference} and {other}, since one would be a \
                 directory of the other; rename the bookmark or release, or delete \
                 Git's ref"
            )));
        }
    }
    Ok(())
}

/// Whether Git can name a branch or tag `name`, which is already a valid
/// bookmark or release name. Of Git's rules, only `..` can be left.
fn is_git_ref_name(name: &str) -> bool {
    !name.contains("..")
}

/// Every commit `targets` lead to, each after its parents.
fn parents_first(repo: &Repo, targets: &[ObjectId]) -> Result<Vec<(ObjectId, Commit)>> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    // Each commit is pushed once to read it, then again once its parents
    // are done.
    let mut pending: Vec<(ObjectId, bool)> = targets.iter().map(|id| (*id, false)).collect();
    let mut read: HashMap<ObjectId, Commit> = HashMap::new();
    while let Some((id, parents_done)) = pending.pop() {
        if id == ObjectId::ROOT {
            continue;
        }
        if parents_done {
            if let Some(commit) = read.remove(&id) {
                order.push((id, commit));
            }
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        let commit = repo.read_commit(&id)?;
        pending.push((id, true));
        for parent in commit.parents.iter().rev() {
            if !seen.contains(parent) {
                pending.push((*parent, false));
            }
        }
        read.insert(id, commit);
    }
    Ok(order)
}

fn write_history(
    repo: &Repo,
    dir: &Path,
    order: &[(ObjectId, Commit)],
    branches: &[(String, ObjectId)],
    tags: &[Release],
    progress: Progress,
) -> Result<()> {
    let mut child = git(dir)
        .args(["fast-import", "--force", "--quiet", "--done"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_error)?;
    let stdin = child.stdin.take().expect("standard input is piped");
    let stderr = collect(child.stderr.take().expect("standard error is piped"));
    let mut writer = Writer {
        out: BufWriter::with_capacity(1 << 16, stdin),
        store: repo.store(),
        marks: HashMap::new(),
        trees: HashMap::new(),
        next_mark: 1,
        broken: false,
    };
    let written = (|| {
        let writer = &mut writer;
        let total = order.len() as u64;
        progress(0, total);
        for (done, (id, commit)) in order.iter().enumerate() {
            writer.commit(repo, id, commit)?;
            progress(done as u64 + 1, total);
        }
        for (name, commit) in branches {
            writer.branch(name, commit)?;
        }
        for tag in tags {
            writer.tag(tag)?;
        }
        writer.write(b"done\n")?;
        writer.flush()
    })();
    let broken = writer.broken;
    // Closing the stream without `done` makes Git stop without moving a
    // ref.
    drop(writer);
    let status = child
        .wait()
        .map_err(|err| Error::Git(format!("waiting for git: {err}")))?;
    let stderr = stderr.join().unwrap_or_default();
    // Writing fails when Git stopped first, and Git says why.
    match written {
        Err(err) if !broken => Err(err),
        _ if !status.success() => Err(failed("fast-import", &stderr)),
        written => written,
    }
}

fn write_error(err: io::Error) -> Error {
    Error::Git(format!("writing to git fast-import: {err}"))
}

struct Writer<'a> {
    out: BufWriter<ChildStdin>,
    store: &'a Store,
    /// The mark of each commit and file contents written.
    marks: HashMap<ObjectId, u64>,
    /// The tree of each commit written.
    trees: HashMap<ObjectId, ObjectId>,
    next_mark: u64,
    /// Whether writing to Git failed, as when it stopped first.
    broken: bool,
}

impl Writer<'_> {
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let written = self.out.write_all(bytes);
        written.map_err(|err| self.broke(err))
    }

    fn flush(&mut self) -> Result<()> {
        let flushed = self.out.flush();
        flushed.map_err(|err| self.broke(err))
    }

    fn broke(&mut self, err: io::Error) -> Error {
        self.broken = true;
        write_error(err)
    }

    fn new_mark(&mut self, id: ObjectId) -> u64 {
        let mark = self.next_mark;
        self.next_mark += 1;
        self.marks.insert(id, mark);
        mark
    }

    /// Writes a commit whose parents are written, as changes from its
    /// first parent.
    fn commit(&mut self, repo: &Repo, id: &ObjectId, commit: &Commit) -> Result<()> {
        let parents: Vec<ObjectId> = commit
            .parents
            .iter()
            .filter(|parent| **parent != ObjectId::ROOT)
            .copied()
            .collect();
        let base = match parents.first() {
            Some(parent) => self.trees[parent],
            None => empty_tree_id(),
        };
        let changes = diff_trees(self.store, &base, &commit.tree)?;
        let mut files = Vec::new();
        for change in &changes {
            if let Some(entry) = &change.after {
                let mark = self.contents(repo, &change.path, entry)?;
                files.push((&change.path, entry.kind, mark));
            }
        }

        let mark = self.new_mark(*id);
        self.trees.insert(*id, commit.tree);
        let mut text = Vec::new();
        if parents.is_empty() {
            // Otherwise fast-import builds on the ref's last commit.
            text.extend_from_slice(format!("reset {EXPORT_REF}\n").as_bytes());
        }
        let mut message = commit.description.clone();
        if !message.is_empty() && !message.ends_with('\n') {
            message.push('\n');
        }
        text.extend_from_slice(
            format!(
                "commit {EXPORT_REF}\nmark :{mark}\nauthor {}\ncommitter {}\ndata {}\n",
                format_ident(&commit.author),
                format_ident(&commit.committer),
                message.len()
            )
            .as_bytes(),
        );
        text.extend_from_slice(message.as_bytes());
        text.push(b'\n');
        for (index, parent) in parents.iter().enumerate() {
            let line = if index == 0 { "from" } else { "merge" };
            text.extend_from_slice(format!("{line} :{}\n", self.marks[parent]).as_bytes());
        }
        // Deletions first, so a file can take a directory's place and the
        // reverse.
        for change in changes.iter().filter(|change| change.after.is_none()) {
            text.extend_from_slice(b"D ");
            text.extend_from_slice(&quote_path(&change.path));
            text.push(b'\n');
        }
        for (path, kind, mark) in files {
            text.extend_from_slice(format!("M {} :{mark} ", git_mode(kind)).as_bytes());
            text.extend_from_slice(&quote_path(path));
            text.push(b'\n');
        }
        text.push(b'\n');
        self.write(&text)
    }

    /// Writes a file's contents, once, and returns their mark.
    fn contents(&mut self, repo: &Repo, path: &[u8], entry: &FileEntry) -> Result<u64> {
        if let Some(mark) = self.marks.get(&entry.id) {
            return Ok(*mark);
        }
        let mark = self.new_mark(entry.id);
        self.write(format!("blob\nmark :{mark}\n").as_bytes())?;
        if entry.kind.is_large() {
            let missing = || Error::LargeFileMissing(String::from_utf8_lossy(path).into_owned());
            let mut reader = self.store.open_large(&entry.id).map_err(|_| missing())?;
            let size = reader.size();
            self.write(format!("data {size}\n").as_bytes())?;
            let mut left = size;
            let mut chunk = vec![0; 1 << 16];
            while left > 0 {
                let want = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                let read = reader.read(&mut chunk[..want]).map_err(|_| missing())?;
                if read == 0 {
                    return Err(missing());
                }
                self.write(&chunk[..read])?;
                left -= read as u64;
            }
            reader.finish()?;
        } else {
            let contents = repo.read_blob(&entry.id)?;
            self.write(format!("data {}\n", contents.len()).as_bytes())?;
            self.write(&contents)?;
        }
        self.write(b"\n")?;
        Ok(mark)
    }

    fn branch(&mut self, name: &str, commit: &ObjectId) -> Result<()> {
        let mark = self.marks[commit];
        self.write(format!("reset refs/heads/{name}\nfrom :{mark}\n\n").as_bytes())
    }

    fn tag(&mut self, tag: &Release) -> Result<()> {
        let tagger = Signature {
            name: tag.author.clone(),
            email: tag.email.clone(),
            timestamp: Timestamp {
                millis: tag.time,
                tz_offset_minutes: 0,
            },
        };
        let mut message = tag.message.clone();
        if !message.is_empty() && !message.ends_with('\n') {
            message.push('\n');
        }
        let text = format!(
            "tag {}\nfrom :{}\ntagger {}\ndata {}\n{message}\n",
            tag.name,
            self.marks[&tag.commit],
            format_ident(&tagger),
            message.len()
        );
        self.write(text.as_bytes())
    }
}

fn git_mode(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Executable | EntryKind::LargeExecutable => "100755",
        EntryKind::Symlink => "120000",
        _ => "100644",
    }
}

/// The commit `revision` names in the Git repository at `dir`, if any.
fn resolve(dir: &Path, revision: &str) -> Result<Option<String>> {
    let found = output(git(dir).args(["rev-parse", "-q", "--verify", revision]))?;
    Ok(found.status.success().then(|| trimmed(found.stdout)))
}

/// The branch Git's `HEAD` names, such as `main`.
fn checked_out_branch(dir: &Path) -> Result<Option<String>> {
    let found = output(git(dir).args(["symbolic-ref", "-q", "--short", "HEAD"]))?;
    Ok(found.status.success().then(|| trimmed(found.stdout)))
}

/// The branch a new Git repository checks out: the bookmark the working
/// copy builds on, else `main`, else `master`, else the first.
fn branch_to_check_out(repo: &Repo, branches: &[(String, ObjectId)]) -> Option<String> {
    let parents = repo
        .working_copy_commit_id()
        .and_then(|id| repo.read_commit(&id))
        .map(|commit| commit.parents)
        .unwrap_or_default();
    let named = |wanted: &str| branches.iter().find(|(name, _)| name == wanted);
    branches
        .iter()
        .find(|(_, commit)| parents.contains(commit))
        .or_else(|| named("main"))
        .or_else(|| named("master"))
        .or_else(|| branches.first())
        .map(|(name, _)| name.clone())
}

/// How many visible commits with changes or a description weren't
/// exported.
fn count_left_out(repo: &Repo, exported: &HashSet<ObjectId>) -> Result<usize> {
    let mut left_out = 0;
    for (id, commit) in crate::revision::visible_commits(repo)? {
        if !exported.contains(&id) && !crate::rewrite::is_unused(repo, &commit)? {
            left_out += 1;
        }
    }
    Ok(left_out)
}
