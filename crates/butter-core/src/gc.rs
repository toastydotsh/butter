//! Garbage collection: forgetting old operations, and deleting objects
//! nothing refers to any more.
//!
//! Everything a recent operation's view reaches is kept, along with what
//! the working copies, timelines, and sync state still name. Operations
//! older than that are forgotten, so undo and redo can't go back past them.
//! The oldest kept operation is recorded in `.butter/op_horizon`, so walks
//! of the log stop there instead of meeting a missing parent.
//!
//! A command can find an object already stored, skip writing it, and refer
//! to it a moment later. Collecting in between would break the repository,
//! so collection holds the operation lock and changes `.butter/gc` before it
//! deletes anything and again once it's done. An operation recorded by a
//! command that started before then fails, and the command is run again.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use butter_store::durable::{random_name, write_atomic};
use butter_store::{Commit, EntryKind, ObjectId, Operation, StoreError, Tree, View};

use crate::error::{Error, Result, io_error};
use crate::repo::Repo;

/// The most operations collection keeps, and its default.
pub const MAX_KEPT: usize = 1024;

const HORIZON_FILE: &str = "op_horizon";
const MARK_FILE: &str = "gc";
/// The start of the mark while objects are being deleted.
const SWEEPING: &str = "sweeping-";

/// What a collection did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Collected {
    /// How many operations the log now holds.
    pub kept_operations: usize,
    /// Whether older operations were forgotten.
    pub forgot_history: bool,
    pub deleted_objects: usize,
    /// The deleted objects' size on disk.
    pub deleted_bytes: u64,
}

/// The longest marker file read; real ones are under 100 bytes.
const MAX_MARKER_LEN: u64 = 128;

/// Reads a small marker file: a regular file, never through a symlink, of
/// at most [`MAX_MARKER_LEN`] bytes.
fn read_marker(path: &Path) -> Option<String> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read;

    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = fs::File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_MARKER_LEN).read_to_string(&mut text).ok()?;
    Some(text.trim().to_owned())
}

/// Where `butter gc` last cut the log, a hint: the log really ends there
/// only if that operation's parent is gone, which [`ends_at`] checks.
pub(crate) fn op_horizon(repo_dir: &Path) -> Option<ObjectId> {
    ObjectId::from_hex(&read_marker(&repo_dir.join(HORIZON_FILE))?)
}

/// Whether the log ends at `id`, because `butter gc` forgot what came
/// before it. A horizon left, or planted, where the parent is still stored
/// doesn't end anything.
pub(crate) fn ends_at(
    repo: &Repo,
    horizon: Option<ObjectId>,
    id: &ObjectId,
    operation: &Operation,
) -> bool {
    horizon == Some(*id)
        && operation
            .parents
            .first()
            .is_some_and(|parent| !repo.store().contains(parent))
}

/// The collection mark, which changes whenever collection runs.
pub(crate) fn read_mark(repo_dir: &Path) -> Option<String> {
    read_marker(&repo_dir.join(MARK_FILE))
}

fn write_mark(repo_dir: &Path, mark: &str) -> Result<()> {
    let path = repo_dir.join(MARK_FILE);
    write_atomic(&path, format!("{mark}\n").as_bytes())
        .map_err(io_error(format!("writing {}", path.display())))
}

/// Fails if collection ran since a command read `at_open`, since objects
/// the command reused may be gone, or if one stopped partway, since then
/// stored objects may have lost what they refer to until it's finished.
/// Called under the operation lock, which collection holds while it runs.
pub(crate) fn check_unchanged(repo_dir: &Path, at_open: Option<&str>) -> Result<()> {
    let now = read_mark(repo_dir);
    if now
        .as_deref()
        .is_some_and(|mark| mark.starts_with(SWEEPING))
    {
        return Err(Error::CollectionUnfinished);
    }
    if now.as_deref() != at_open {
        return Err(Error::CollectedWhileRunning);
    }
    Ok(())
}

/// Keeps the newest `keep` operations and everything they and the rest of
/// the repository refer to, and deletes the rest.
pub fn collect(repo: &mut Repo, keep: usize) -> Result<Collected> {
    if keep == 0 || keep > MAX_KEPT {
        return Err(Error::InvalidKeep(keep));
    }
    let _lock = repo.lock_operations()?;
    repo.reload()?;
    let repo_dir = repo.repo_dir().to_owned();

    let horizon = op_horizon(&repo_dir);
    let mut kept: Vec<(ObjectId, Operation)> = Vec::new();
    let mut id = repo.op_id();
    loop {
        let operation: Operation = read(repo, &id, "the operation log")?;
        let parent = operation.parents.first().copied();
        let ends = ends_at(repo, horizon, &id, &operation);
        kept.push((id, operation));
        match parent {
            Some(parent) if !ends && kept.len() < keep => id = parent,
            _ => break,
        }
    }
    let (oldest, oldest_op) = kept.last().expect("the head is kept");
    // Forgetting means something older is still stored to delete.
    let older = oldest_op.parents.first().copied();
    let forgets = older.is_some_and(|older| repo.store().contains(&older));
    let new_horizon = older.map(|_| *oldest);

    let live = live_objects(repo, &kept)?;

    // Recorded before anything goes, so a walk never meets a deleted
    // operation, even if this stops partway.
    if let Some(oldest) = new_horizon {
        let path = repo_dir.join(HORIZON_FILE);
        write_atomic(&path, format!("{}\n", oldest.to_hex()).as_bytes())
            .map_err(io_error(format!("writing {}", path.display())))?;
    }
    write_mark(&repo_dir, &format!("{SWEEPING}{}", random_name()))?;
    let mut collected = Collected {
        kept_operations: kept.len(),
        forgot_history: forgets,
        ..Collected::default()
    };
    // The horizon's parent goes first, durably, so once anything is deleted
    // the log ends at the horizon, even if this stops partway and a later
    // collection keeps more.
    if forgets && let Some(older) = older {
        if let Some(size) = repo.store().delete_unreferenced(&older)? {
            collected.deleted_objects += 1;
            collected.deleted_bytes += size;
        }
        repo.store().sync_object_dir(&older)?;
    }
    for id in repo.store().list()? {
        if live.contains(&id) {
            continue;
        }
        if let Some(size) = repo.store().delete_unreferenced(&id)? {
            collected.deleted_objects += 1;
            collected.deleted_bytes += size;
        }
    }
    // Packed objects leave the disk when their packs are rewritten.
    repo.store().finish_deletions()?;
    // Large files: a kept tree's entry names one by the same ID.
    for id in repo.store().list_large()? {
        if live.contains(&id) {
            continue;
        }
        if let Some(size) = repo.store().delete_large(&id)? {
            collected.deleted_objects += 1;
            collected.deleted_bytes += size;
        }
    }
    let done = random_name();
    write_mark(&repo_dir, &done)?;
    repo.set_gc_mark(Some(done));
    Ok(collected)
}

/// Reads an object `source` refers to, refusing to go on without it: what
/// a missing object refers to can't be told, so collecting could lose it.
fn read<T: butter_store::StoredObject>(repo: &Repo, id: &ObjectId, source: &str) -> Result<T> {
    repo.store().read(id).map_err(|err| match err {
        StoreError::NotFound(id) => Error::Damaged(format!(
            "object {id}, which {source} refers to, is missing, so collecting could lose \
             what it refers to; run `butter verify`"
        )),
        err => err.into(),
    })
}

/// Every object the kept operations, the working copies, the timelines, and
/// the sync state refer to, directly or not.
fn live_objects(repo: &Repo, kept: &[(ObjectId, Operation)]) -> Result<HashSet<ObjectId>> {
    let mut live = HashSet::new();
    // Each with what refers to it, for an error that says where to look.
    let mut commits: Vec<(ObjectId, String)> = Vec::new();
    let mut trees: Vec<(ObjectId, String)> = Vec::new();
    let mut queued = HashSet::new();
    for (id, operation) in kept {
        live.insert(*id);
        live.insert(operation.view);
        let source = format!("operation {}", id.to_hex());
        let view: View = read(repo, &operation.view, &source)?;
        for commit in view_commits(&view) {
            if queued.insert(commit) {
                commits.push((commit, format!("the view of {source}")));
            }
        }
    }
    for workspace_dir in workspace_dirs(repo)? {
        let source = workspace_dir.display().to_string();
        let (state_commits, state_trees) = crate::working_copy::referenced(&workspace_dir)?;
        commits.extend(state_commits.into_iter().map(|id| (id, source.clone())));
        trees.extend(state_trees.into_iter().map(|id| (id, source.clone())));
    }
    for (tree, journal) in crate::timeline::edit_trees(repo)? {
        trees.push((tree, journal.display().to_string()));
    }
    for (commit, state) in crate::sync::push::referenced_commits(repo)? {
        commits.push((commit, state.display().to_string()));
    }
    for commit in crate::release::commits(repo)? {
        commits.push((commit, "a release".to_owned()));
    }

    while let Some((id, source)) = commits.pop() {
        if id == ObjectId::ROOT || !live.insert(id) {
            continue;
        }
        let commit: Commit = read(repo, &id, &source)?;
        let child = format!("commit {}", id.to_hex());
        commits.extend(
            commit
                .parents
                .into_iter()
                .map(|parent| (parent, child.clone())),
        );
        trees.push((commit.tree, child));
    }
    let mut walked = HashSet::new();
    while let Some((id, source)) = trees.pop() {
        if !walked.insert(id) {
            continue;
        }
        live.insert(id);
        let tree: Tree = read(repo, &id, &source)?;
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                trees.push((entry.id, format!("tree {}", id.to_hex())));
            } else {
                // File contents are never read: a removed one is fine.
                live.insert(entry.id);
            }
        }
    }
    Ok(live)
}

fn view_commits(view: &View) -> Vec<ObjectId> {
    view.heads
        .iter()
        .chain(view.workspaces.values().map(|workspace| &workspace.commit))
        .chain(view.bookmarks.values())
        .chain(
            view.remote_bookmarks
                .values()
                .flat_map(|marks| marks.values()),
        )
        .copied()
        .collect()
}

/// The `.butter` directory of every workspace the current view lists.
/// Fails if one can't be read: what its files refer to might be needed,
/// and only its state says.
fn workspace_dirs(repo: &Repo) -> Result<Vec<PathBuf>> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let mut dirs = Vec::new();
    for (name, workspace) in &repo.view().workspaces {
        let dir = if workspace.path.is_empty() {
            repo.repo_dir().to_owned()
        } else {
            Path::new(OsStr::from_bytes(&workspace.path)).join(crate::repo::REPO_DIR)
        };
        let real = fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir());
        if !real {
            return Err(Error::Damaged(format!(
                "workspace {name}'s {} can't be read, and collecting could lose what it \
                 refers to; bring it back, or run `butter workspace forget {name}`",
                dir.display()
            )));
        }
        dirs.push(dir);
    }
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records an operation that points bookmark `b` at a new commit with a
    /// file of its own, so each operation's view reaches objects no other
    /// does.
    fn record(repo: &mut Repo, n: u8) {
        let blob = repo.store().write_blob(&[n; 64]).unwrap();
        let tree = Tree::new(vec![butter_store::TreeEntry {
            name: b"file".to_vec(),
            kind: EntryKind::File,
            id: blob,
            large: None,
        }])
        .unwrap();
        let commit = Commit {
            tree: repo.store().write(&tree).unwrap(),
            parents: vec![ObjectId::ROOT],
            change_id: butter_store::ChangeId::random(),
            author: repo.signature(),
            committer: repo.signature(),
            description: format!("commit {n}"),
        };
        let commit = repo.store().write(&commit).unwrap();
        repo.transact(format!("op {n}"), None, |view| {
            view.bookmarks.insert("b".to_owned(), commit);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn an_operation_from_before_a_collection_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let orphan = repo.store().write_blob(b"nothing refers to this").unwrap();
        repo.store().flush().unwrap();

        // Another command, opened before the collection.
        let mut before = Repo::open_for_reading(dir.path(), None).unwrap();
        let collected = collect(&mut repo, MAX_KEPT).unwrap();
        assert_eq!(collected.deleted_objects, 1);
        assert!(!collected.forgot_history);
        assert!(!repo.store().contains(&orphan));
        // The collecting command itself carries on.
        repo.transact("after collecting", None, |_| Ok(())).unwrap();
        drop(repo);

        let result = before.transact_relocking("late", None, |_| Ok(()));
        assert!(
            matches!(result, Err(Error::CollectedWhileRunning)),
            "{result:?}"
        );
        // One opened after it is fine.
        let mut after = Repo::open(dir.path(), None, &mut || {}).unwrap();
        after.transact("fine", None, |_| Ok(())).unwrap();
    }

    #[test]
    fn nothing_is_recorded_until_a_collection_that_stopped_partway_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        write_mark(repo.repo_dir(), "sweeping-abc").unwrap();
        drop(repo);
        for _ in 0..2 {
            let mut opened = Repo::open(dir.path(), None, &mut || {}).unwrap();
            let result = opened.transact("refused", None, |_| Ok(()));
            assert!(
                matches!(result, Err(Error::CollectionUnfinished)),
                "{result:?}"
            );
        }
        let mut collector = Repo::open_for_reading(dir.path(), None).unwrap();
        collect(&mut collector, MAX_KEPT).unwrap();
        let mut again = Repo::open(dir.path(), None, &mut || {}).unwrap();
        again.transact("recorded", None, |_| Ok(())).unwrap();
    }

    #[test]
    fn a_collection_that_stopped_partway_can_be_finished_keeping_more() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        for n in 1..=8 {
            record(&mut repo, n);
        }
        // As `collect(&mut repo, 3)` leaves things when stopped just after
        // deleting the horizon's parent.
        let log = crate::operation::log(&repo).unwrap();
        let (horizon, horizon_op) = &log[2];
        fs::write(
            repo.repo_dir().join(HORIZON_FILE),
            format!("{}\n", horizon.to_hex()),
        )
        .unwrap();
        write_mark(repo.repo_dir(), "sweeping-abc").unwrap();
        repo.store()
            .delete_unreferenced(&horizon_op.parents[0])
            .unwrap();

        let collected = collect(&mut repo, MAX_KEPT).unwrap();
        assert_eq!(collected.kept_operations, 3);
        assert_eq!(crate::operation::log(&repo).unwrap().len(), 3);
        assert!(crate::verify::verify(&repo).unwrap().problems.is_empty());
        record(&mut repo, 9);
    }

    #[test]
    fn a_horizon_where_history_still_is_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        for n in 1..=5 {
            record(&mut repo, n);
        }
        // Planted at the newest operation, whose parent is still stored.
        let path = repo.repo_dir().join(HORIZON_FILE);
        fs::write(&path, format!("{}\n", repo.op_id().to_hex())).unwrap();
        assert_eq!(crate::operation::log(&repo).unwrap().len(), 6);
        let collected = collect(&mut repo, MAX_KEPT).unwrap();
        assert_eq!(collected.kept_operations, 6);
        assert_eq!(collected.deleted_objects, 0);
    }

    #[test]
    fn a_missing_workspace_stops_a_collection() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let elsewhere = dir.path().join("gone");
        repo.transact("add a workspace", None, |view| {
            view.workspaces.insert(
                "agent".to_owned(),
                butter_store::Workspace {
                    commit: ObjectId::ROOT,
                    path: elsewhere.as_os_str().as_encoded_bytes().to_vec(),
                    agent: None,
                },
            );
            Ok(())
        })
        .unwrap();
        let result = collect(&mut repo, MAX_KEPT);
        assert!(
            matches!(&result, Err(Error::Damaged(why)) if why.contains("agent")),
            "{result:?}"
        );
    }

    #[test]
    fn old_operations_are_forgotten_and_walks_stop_at_the_horizon() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        for n in 1..=10 {
            record(&mut repo, n);
        }
        let collected = collect(&mut repo, 4).unwrap();
        assert!(collected.forgot_history);
        assert_eq!(collected.kept_operations, 4);
        // Each forgotten operation had its own operation, view, commit,
        // tree, and file.
        assert!(collected.deleted_objects >= 5 * 6, "{collected:?}");

        let log = crate::operation::log(&repo).unwrap();
        assert_eq!(log.len(), 4);
        assert_eq!(log[0].1.description, "op 10");
        assert!(crate::verify::verify(&repo).unwrap().problems.is_empty());
        // Collecting again keeps the same history and deletes nothing.
        let again = collect(&mut repo, 4).unwrap();
        assert_eq!((again.deleted_objects, again.forgot_history), (0, false));
        record(&mut repo, 11);
    }

    #[test]
    fn keep_must_be_between_one_and_the_most() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        for keep in [0, MAX_KEPT + 1] {
            assert!(matches!(
                collect(&mut repo, keep),
                Err(Error::InvalidKeep(_))
            ));
        }
    }

    #[test]
    fn a_damaged_timeline_stops_a_collection() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let timelines = repo.repo_dir().join("timelines");
        fs::create_dir_all(&timelines).unwrap();
        // A complete record whose checksum doesn't match.
        let mut record = vec![0, 0, 0, 4];
        record.extend([0; 16]);
        record.extend(b"oops");
        fs::write(timelines.join("broken"), &record).unwrap();
        let result = collect(&mut repo, MAX_KEPT);
        assert!(matches!(result, Err(Error::Damaged(_))), "{result:?}");
    }
}
