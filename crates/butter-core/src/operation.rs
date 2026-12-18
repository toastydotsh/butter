//! Reading the operation log, and undoing and redoing operations.
//!
//! Undo and redo work per workspace: undo reverses the latest operation made
//! in the current workspace, leaving other workspaces' work alone. It
//! reverses the operation's change on top of the latest view rather than
//! restoring an old view wholesale.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use butter_store::{ObjectId, Operation, Revert, View};

use crate::error::{Error, Result};
use crate::repo::{Repo, directory_claims_workspace};
use crate::working_copy;

/// The operation log, newest first, following each operation's first
/// parent.
pub fn log(repo: &Repo) -> Result<Vec<(ObjectId, Operation)>> {
    walk(repo).collect()
}

/// Walks the operation log newest first, following each operation's first
/// parent, as far as `butter gc` kept it. Each operation is read only when
/// the walk reaches it.
pub fn walk(repo: &Repo) -> Walk<'_> {
    Walk {
        repo,
        next: Some((repo.op_id(), Some(repo.operation().clone()))),
        horizon: crate::gc::op_horizon(repo.repo_dir()),
    }
}

/// An iterator over the operation log; see [`walk`].
pub struct Walk<'a> {
    repo: &'a Repo,
    /// The next operation to yield, if it's already read.
    next: Option<(ObjectId, Option<Operation>)>,
    /// The oldest operation kept, whose parents are gone.
    horizon: Option<ObjectId>,
}

impl Iterator for Walk<'_> {
    type Item = Result<(ObjectId, Operation)>;

    fn next(&mut self) -> Option<Self::Item> {
        let (id, operation) = self.next.take()?;
        let operation = match operation {
            Some(operation) => operation,
            None => match self.repo.store().read(&id) {
                Ok(operation) => operation,
                Err(error) => return Some(Err(error.into())),
            },
        };
        self.next = if crate::gc::ends_at(self.repo, self.horizon, &id, &operation) {
            None
        } else {
            operation.parents.first().map(|parent| (*parent, None))
        };
        Some(Ok((id, operation)))
    }
}

/// Undoes the latest operation in this workspace that isn't undone yet, and
/// updates the files on disk. Returns the operation that was undone.
pub fn undo(repo: &mut Repo) -> Result<ObjectId> {
    let (target_id, target) =
        undo_target(walk(repo), repo.workspace_name())?.ok_or(Error::NothingToUndo)?;
    // Its parent, and the view to go back to, were forgotten.
    let horizon = crate::gc::op_horizon(repo.repo_dir());
    if crate::gc::ends_at(repo, horizon, &target_id, &target) {
        return Err(Error::NothingToUndo);
    }
    let parent_id = *target.parents.first().ok_or(Error::NothingToUndo)?;
    let parent: Operation = repo.store().read(&parent_id)?;

    let before: View = repo.store().read(&parent.view)?;
    let after: View = repo.store().read(&target.view)?;
    let restored = restored_trees(repo, &before, &after)?;
    let short_id = short(&target_id);
    let repo_dir = repo.repo_dir().to_owned();
    repo.transact(
        format!("undo operation {short_id}"),
        Some(Revert::Undo(target_id)),
        |current| {
            // Under the operation lock, so no removal comes in between.
            crate::removal::check_checkouts(&repo_dir, &restored)?;
            reverse(current, &after, &before, &target_id, &repo_dir)
        },
    )
    .map_err(|err| crate::removal::explain(repo, err))?;
    working_copy::update_files(repo)?;
    Ok(target_id)
}

/// Redoes the latest undo in this workspace, if nothing else has happened in
/// the workspace since. Returns the undo operation that was reversed.
pub fn redo(repo: &mut Repo) -> Result<ObjectId> {
    let (undo_id, undo) =
        redo_target(walk(repo), repo.workspace_name())?.ok_or(Error::NothingToRedo)?;
    let horizon = crate::gc::op_horizon(repo.repo_dir());
    if crate::gc::ends_at(repo, horizon, &undo_id, &undo) {
        return Err(Error::NothingToRedo);
    }
    let parent_id = *undo.parents.first().ok_or(Error::NothingToRedo)?;
    let parent: Operation = repo.store().read(&parent_id)?;

    let before: View = repo.store().read(&parent.view)?;
    let after: View = repo.store().read(&undo.view)?;
    let restored = restored_trees(repo, &before, &after)?;
    let short_id = short(&undo_id);
    let repo_dir = repo.repo_dir().to_owned();
    repo.transact(
        format!("redo operation {short_id}"),
        Some(Revert::Redo(undo_id)),
        |current| {
            // Under the operation lock, so no removal comes in between.
            crate::removal::check_checkouts(&repo_dir, &restored)?;
            reverse(current, &after, &before, &undo_id, &repo_dir)
        },
    )
    .map_err(|err| crate::removal::explain(repo, err))?;
    working_copy::update_files(repo)?;
    Ok(undo_id)
}

// Undo and redo act like an editor's undo and redo stacks, replayed from the
// workspace's operations oldest first: new work and redos push onto the undo
// stack, an undo moves its target to the redo stack, a redo moves its undo
// back, and new work clears the redo stack. The walks below find the top of
// each stack from the newest end instead, reading back only as far as the
// answer, so a long log doesn't slow them down.

/// Finds the newest operation in `workspace` whose effect is in place: new
/// work or a redo that no later undo has undone.
fn undo_target(
    log: impl Iterator<Item = Result<(ObjectId, Operation)>>,
    workspace: &str,
) -> Result<Option<(ObjectId, Operation)>> {
    let mut undone = HashSet::new();
    for entry in log {
        let (id, operation) = entry?;
        if !is_revertible(&operation, workspace) {
            continue;
        }
        match operation.revert {
            Some(Revert::Undo(target)) => {
                undone.insert(target);
            }
            None | Some(Revert::Redo(_)) => {
                if !undone.remove(&id) {
                    return Ok(Some((id, operation)));
                }
            }
        }
    }
    Ok(None)
}

/// Finds the newest undo in `workspace` that no later redo has redone, as
/// long as no new work happened in the workspace after it.
fn redo_target(
    log: impl Iterator<Item = Result<(ObjectId, Operation)>>,
    workspace: &str,
) -> Result<Option<(ObjectId, Operation)>> {
    let mut redone = HashSet::new();
    for entry in log {
        let (id, operation) = entry?;
        if !is_revertible(&operation, workspace) {
            continue;
        }
        match operation.revert {
            None => return Ok(None),
            Some(Revert::Redo(undo)) => {
                redone.insert(undo);
            }
            Some(Revert::Undo(_)) => {
                if !redone.remove(&id) {
                    return Ok(Some((id, operation)));
                }
            }
        }
    }
    Ok(None)
}

/// Whether undo and redo count `operation` in `workspace`. They skip the
/// first operation, which has nothing before it, and the operation that kept
/// edits after an interrupted undo or redo.
fn is_revertible(operation: &Operation, workspace: &str) -> bool {
    operation.workspace == workspace
        && !operation.parents.is_empty()
        && operation.description != working_copy::KEEP_EDITS_OPERATION
}

/// The checkouts going back from `after` to `before` would make, from each
/// workspace's tree to the one it gets back, whose files must be here.
fn restored_trees(repo: &Repo, before: &View, after: &View) -> Result<Vec<(ObjectId, ObjectId)>> {
    let mut moves = Vec::new();
    for (name, workspace) in &before.workspaces {
        let now = after.workspaces.get(name);
        if now != Some(workspace) {
            let from = match now {
                Some(now) => repo.read_commit(&now.commit)?.tree,
                None => crate::repo::empty_tree_id(),
            };
            moves.push((from, repo.read_commit(&workspace.commit)?.tree));
        }
    }
    Ok(moves)
}

fn short(id: &ObjectId) -> String {
    id.to_hex().chars().take(8).collect()
}

/// Reverses the change from `before` to `after` in `current`. Fails if a
/// later operation changed a workspace this one changed, since reversing it
/// would throw that later work away.
fn reverse(
    current: &mut View,
    after: &View,
    before: &View,
    operation: &ObjectId,
    repo_dir: &Path,
) -> Result<()> {
    let conflict =
        |reason: String| Error::CantRevert(format!("operation {}: {reason}", short(operation)));

    let names: HashSet<&String> = after
        .workspaces
        .keys()
        .chain(before.workspaces.keys())
        .collect();
    for name in names {
        let was = before.workspaces.get(name);
        let became = after.workspaces.get(name);
        if was == became {
            continue;
        }
        if current.workspaces.get(name) != became {
            return Err(conflict(format!(
                "workspace {name} has changed since; undo its later operations first"
            )));
        }
        match was {
            Some(workspace) => {
                let root = Path::new(OsStr::from_bytes(&workspace.path));
                if !workspace.path.is_empty() && !directory_claims_workspace(root, repo_dir, name) {
                    return Err(conflict(format!(
                        "workspace {name}'s directory is gone or no longer belongs to it"
                    )));
                }
                current.workspaces.insert(name.clone(), workspace.clone());
            }
            None => {
                return Err(conflict(format!(
                    "it added workspace {name}; use `butter workspace forget {name}` instead"
                )));
            }
        }
    }

    // Bookmarks go back to where they were, unless one has moved since.
    revert_bookmarks(&mut current.bookmarks, &before.bookmarks, &after.bookmarks).map_err(
        |name| {
            conflict(format!(
                "bookmark {name} has moved since; move it back first"
            ))
        },
    )?;
    let remotes: HashSet<&String> = after
        .remote_bookmarks
        .keys()
        .chain(before.remote_bookmarks.keys())
        .collect();
    let empty = std::collections::BTreeMap::new();
    for remote in remotes {
        let mut marks = current.remote_bookmarks.remove(remote).unwrap_or_default();
        revert_bookmarks(
            &mut marks,
            before.remote_bookmarks.get(remote).unwrap_or(&empty),
            after.remote_bookmarks.get(remote).unwrap_or(&empty),
        )
        .map_err(|name| conflict(format!("{name}@{remote} has changed since; fetch again")))?;
        if !marks.is_empty() {
            current.remote_bookmarks.insert(remote.clone(), marks);
        }
    }

    for head in after.heads.difference(&before.heads) {
        current.heads.remove(head);
    }
    current
        .heads
        .extend(before.heads.difference(&after.heads).copied());
    // A restored working-copy commit may have stopped being reachable from
    // any head, such as when a later operation rewrote it. Keep it visible.
    let workspace_commits: Vec<ObjectId> =
        current.workspaces.values().map(|ws| ws.commit).collect();
    current.heads.extend(workspace_commits);
    Ok(())
}

/// Sets each bookmark that changed from `before` to `after` back to its
/// value in `before`, or returns the name of one that has changed since.
fn revert_bookmarks(
    current: &mut std::collections::BTreeMap<String, ObjectId>,
    before: &std::collections::BTreeMap<String, ObjectId>,
    after: &std::collections::BTreeMap<String, ObjectId>,
) -> std::result::Result<(), String> {
    let names: HashSet<&String> = before.keys().chain(after.keys()).collect();
    for name in names {
        let was = before.get(name);
        let became = after.get(name);
        if was == became {
            continue;
        }
        if current.get(name) != became {
            return Err(name.clone());
        }
        match was {
            Some(target) => current.insert(name.clone(), *target),
            None => current.remove(name),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use butter_store::Timestamp;
    use proptest::prelude::*;

    use super::*;

    /// The undo and redo stacks, replayed from the whole log oldest first.
    /// The walks must agree with this.
    fn replay(log: &[(ObjectId, Operation)], workspace: &str) -> (Vec<ObjectId>, Vec<ObjectId>) {
        let mut undoable = Vec::new();
        let mut redoable: Vec<ObjectId> = Vec::new();
        let remove = |ids: &mut Vec<ObjectId>, id: &ObjectId| {
            if let Some(index) = ids.iter().rposition(|candidate| candidate == id) {
                ids.remove(index);
            }
        };
        for (id, operation) in log.iter().rev() {
            if !is_revertible(operation, workspace) {
                continue;
            }
            match operation.revert {
                None => {
                    undoable.push(*id);
                    redoable.clear();
                }
                Some(Revert::Undo(undone)) => {
                    remove(&mut undoable, &undone);
                    redoable.push(*id);
                }
                Some(Revert::Redo(undo)) => {
                    remove(&mut redoable, &undo);
                    undoable.push(*id);
                }
            }
        }
        (undoable, redoable)
    }

    #[derive(Debug, Clone, Copy)]
    enum Action {
        Work,
        Undo,
        Redo,
        KeepEdits,
        /// An undo (or a redo, if `redo`) of any earlier operation, as a
        /// damaged or hostile log could hold.
        Stray {
            pick: usize,
            redo: bool,
        },
    }

    fn action() -> impl Strategy<Value = (bool, Action)> {
        let action = prop_oneof![
            4 => Just(Action::Work),
            4 => Just(Action::Undo),
            4 => Just(Action::Redo),
            1 => Just(Action::KeepEdits),
            1 => (any::<usize>(), any::<bool>()).prop_map(|(pick, redo)| Action::Stray { pick, redo }),
        ];
        (any::<bool>(), action)
    }

    fn operation(
        parent: ObjectId,
        workspace: &str,
        description: &str,
        revert: Option<Revert>,
    ) -> Operation {
        Operation {
            parents: vec![parent],
            view: ObjectId::ROOT,
            time: Timestamp {
                millis: 0,
                tz_offset_minutes: 0,
            },
            user: String::new(),
            host: String::new(),
            workspace: workspace.to_owned(),
            description: description.to_owned(),
            revert,
        }
    }

    fn targets(
        log: &[(ObjectId, Operation)],
        workspace: &str,
    ) -> (Option<ObjectId>, Option<ObjectId>) {
        let entries = || log.iter().cloned().map(Ok);
        let undo = undo_target(entries(), workspace).unwrap().map(|(id, _)| id);
        let redo = redo_target(entries(), workspace).unwrap().map(|(id, _)| id);
        (undo, redo)
    }

    fn assert_walks_match(log: &[(ObjectId, Operation)]) -> std::result::Result<(), TestCaseError> {
        for workspace in ["default", "agent"] {
            let (undo, redo) = targets(log, workspace);
            let (undoable, redoable) = replay(log, workspace);
            prop_assert_eq!(undo, undoable.last().copied(), "undo in {}", workspace);
            prop_assert_eq!(redo, redoable.last().copied(), "redo in {}", workspace);
        }
        Ok(())
    }

    proptest! {
        /// Two workspaces work, undo, and redo in any order, and the walks
        /// always find the same targets as a full replay.
        #[test]
        fn walks_match_a_full_replay(actions in proptest::collection::vec(action(), 0..60)) {
            let first = Operation {
                parents: Vec::new(),
                ..operation(ObjectId::ROOT, "default", "initialize repository", None)
            };
            let mut log = vec![(ObjectId::from_bytes([0xff; ObjectId::LEN]), first)];
            for (index, (other, action)) in actions.into_iter().enumerate() {
                assert_walks_match(&log)?;
                let workspace = if other { "agent" } else { "default" };
                let (undo, redo) = targets(&log, workspace);
                let revert = match action {
                    Action::Work | Action::KeepEdits => None,
                    Action::Undo => match undo {
                        Some(target) => Some(Revert::Undo(target)),
                        None => continue,
                    },
                    Action::Redo => match redo {
                        Some(target) => Some(Revert::Redo(target)),
                        None => continue,
                    },
                    Action::Stray { pick, redo } => {
                        let target = log[pick % log.len()].0;
                        Some(if redo { Revert::Redo(target) } else { Revert::Undo(target) })
                    }
                };
                let description = match action {
                    Action::KeepEdits => working_copy::KEEP_EDITS_OPERATION,
                    _ => "work",
                };
                let mut id = [0; ObjectId::LEN];
                id[..8].copy_from_slice(&(index as u64).to_le_bytes());
                let next = operation(log[0].0, workspace, description, revert);
                log.insert(0, (ObjectId::from_bytes(id), next));
            }
            assert_walks_match(&log)?;
        }
    }
}
