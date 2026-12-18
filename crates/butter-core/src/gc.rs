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
use std::io;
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

/// The oldest operation the log still holds, if garbage collection has
/// forgotten older ones.
pub(crate) fn op_horizon(repo_dir: &Path) -> Option<ObjectId> {
    let text = fs::read_to_string(repo_dir.join(HORIZON_FILE)).ok()?;
    ObjectId::from_hex(text.trim())
}

/// The collection mark, which changes whenever collection runs.
pub(crate) fn read_mark(repo_dir: &Path) -> Option<String> {
    fs::read_to_string(repo_dir.join(MARK_FILE))
        .ok()
        .map(|text| text.trim().to_owned())
}

fn write_mark(repo_dir: &Path, mark: &str) -> Result<()> {
    let path = repo_dir.join(MARK_FILE);
    write_atomic(&path, format!("{mark}\n").as_bytes())
        .map_err(io_error(format!("writing {}", path.display())))
}

/// Fails if collection ran since a command read `at_open`, or stopped
/// partway, since then objects the command reused may be gone. Called
/// under the operation lock, which collection holds while it runs, so a
/// mark that still says it's sweeping was left by one that stopped: it's
/// replaced, and only this command has to run again.
pub(crate) fn check_unchanged(repo_dir: &Path, at_open: Option<&str>) -> Result<()> {
    let now = read_mark(repo_dir);
    if let Some(mark) = &now
        && mark.starts_with(SWEEPING)
    {
        write_mark(repo_dir, &random_name())?;
        return Err(Error::CollectedWhileRunning);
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
        let operation: Operation = read(repo, &id)?;
        let parent = operation.parents.first().copied();
        let at_horizon = Some(id) == horizon;
        kept.push((id, operation));
        match parent {
            Some(parent) if !at_horizon && kept.len() < keep => id = parent,
            _ => break,
        }
    }
    let (oldest, oldest_op) = kept.last().expect("the head is kept");
    let forgets = Some(*oldest) != horizon && !oldest_op.parents.is_empty();
    let new_horizon = if oldest_op.parents.is_empty() {
        None
    } else {
        Some(*oldest)
    };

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
    for id in repo.store().list()? {
        if live.contains(&id) {
            continue;
        }
        if let Some(size) = repo.store().delete_unreferenced(&id)? {
            collected.deleted_objects += 1;
            collected.deleted_bytes += size;
        }
    }
    let done = random_name();
    write_mark(&repo_dir, &done)?;
    repo.set_gc_mark(Some(done));
    Ok(collected)
}

fn read<T: butter_store::StoredObject>(repo: &Repo, id: &ObjectId) -> Result<T> {
    repo.store().read(id).map_err(|err| match err {
        StoreError::NotFound(id) => Error::Damaged(format!(
            "object {id} is missing, so collecting could lose what it refers to; \
             run `butter verify`"
        )),
        err => err.into(),
    })
}

/// Every object the kept operations, the working copies, the timelines, and
/// the sync state refer to, directly or not.
fn live_objects(repo: &Repo, kept: &[(ObjectId, Operation)]) -> Result<HashSet<ObjectId>> {
    let mut live = HashSet::new();
    let mut commits = Vec::new();
    let mut trees = Vec::new();
    for (id, operation) in kept {
        live.insert(*id);
        live.insert(operation.view);
        let view: View = read(repo, &operation.view)?;
        commits.extend(view_commits(&view));
    }
    for workspace_dir in workspace_dirs(repo) {
        let (state_commits, state_trees) = crate::working_copy::referenced(&workspace_dir)?;
        commits.extend(state_commits);
        trees.extend(state_trees);
    }
    trees.extend(crate::timeline::edit_trees(repo)?);
    commits.extend(crate::sync::push::referenced_commits(repo)?);

    while let Some(id) = commits.pop() {
        if id == ObjectId::ROOT || !live.insert(id) {
            continue;
        }
        let commit: Commit = read(repo, &id)?;
        commits.extend(commit.parents);
        trees.push(commit.tree);
    }
    let mut walked = HashSet::new();
    while let Some(id) = trees.pop() {
        if !walked.insert(id) {
            continue;
        }
        live.insert(id);
        let tree: Tree = read(repo, &id)?;
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                trees.push(entry.id);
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

/// The `.butter` directory of every workspace the current view lists whose
/// directory still exists.
fn workspace_dirs(repo: &Repo) -> Vec<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    repo.view()
        .workspaces
        .values()
        .map(|workspace| {
            if workspace.path.is_empty() {
                repo.repo_dir().to_owned()
            } else {
                Path::new(OsStr::from_bytes(&workspace.path)).join(crate::repo::REPO_DIR)
            }
        })
        .filter(|dir| match fs::symlink_metadata(dir) {
            Ok(metadata) => metadata.is_dir(),
            Err(err) => err.kind() != io::ErrorKind::NotFound,
        })
        .collect()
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
    fn a_collection_that_stopped_partway_makes_one_command_run_again() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        write_mark(repo.repo_dir(), "sweeping-abc").unwrap();
        drop(repo);
        let mut opened = Repo::open(dir.path(), None, &mut || {}).unwrap();
        let first = opened.transact("first", None, |_| Ok(()));
        assert!(
            matches!(first, Err(Error::CollectedWhileRunning)),
            "{first:?}"
        );
        drop(opened);
        let mut again = Repo::open(dir.path(), None, &mut || {}).unwrap();
        again.transact("second", None, |_| Ok(())).unwrap();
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
