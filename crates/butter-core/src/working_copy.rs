//! The files on disk, and moving changes between them and commits.

mod checkout;
mod journal;
pub(crate) mod scan;
mod state;

use std::collections::BTreeMap;

use butter_store::{Actor, Commit, Event, ObjectId, Operation, View};

pub(crate) use checkout::{CHECKOUT_TMP_DIR, check_first_checkout};
pub use scan::{Skipped, write_tree};
pub use state::{FileState, State, StateIndex};
pub use state::{load_watch_token, save_watch_token};

use self::checkout::Expect;
use self::journal::Journal;
use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::timeline;

pub struct Snapshot {
    /// The new operation, if the files changed.
    pub operation: Option<ObjectId>,
    /// Files and directories left out, and why.
    pub skipped: Vec<Skipped>,
    /// Why the timeline couldn't be updated, if it couldn't. The snapshot
    /// itself still succeeded.
    pub timeline_error: Option<String>,
    /// Whether a filesystem watcher answered, so the snapshot could skip
    /// what it said didn't change.
    pub watched: bool,
    /// Why `.git/index` couldn't list the files, with `[git] index` on.
    /// The snapshot itself still succeeded.
    pub git_index_error: Option<String>,
    /// Descendants of the working-copy commit that stayed on its earlier
    /// version, because rebasing them onto the new one conflicted, and the
    /// paths that did.
    pub left_behind: Vec<(ObjectId, Vec<Vec<u8>>)>,
}

/// Events to record in the working-copy change's timeline along with a
/// snapshot.
pub struct Recording {
    /// Who made any edits the snapshot finds.
    pub editor: Actor,
    /// Events that happened before those edits.
    pub before_edit: Vec<Event>,
    /// Events that happened after them.
    pub after_edit: Vec<Event>,
}

impl Recording {
    /// No events besides an edit by `editor`, if the files changed.
    pub fn edits_by(editor: Actor) -> Self {
        Self {
            editor,
            before_edit: Vec::new(),
            after_edit: Vec::new(),
        }
    }
}

/// How often a snapshot scans every file even with a watcher.
const FULL_SCAN_EVERY_SECS: u64 = 300;

/// Records the files on disk in the working-copy commit, and the edit in its
/// timeline. Every command runs this first, so changes are never lost.
pub fn snapshot(repo: &mut Repo) -> Result<Snapshot> {
    let editor = timeline::person(repo);
    snapshot_with(repo, Recording::edits_by(editor))
}

/// Like [`snapshot`], also recording `recording`'s events in the same
/// operation.
pub fn snapshot_with(repo: &mut Repo, recording: Recording) -> Result<Snapshot> {
    repo.check_locked("snapshotting the working copy")?;
    // Asked first, before anything here looks at or writes files: whatever
    // changes after this, including by a checkout below, is in the next
    // answer.
    let saved = load_watch_token(repo.workspace_dir());
    let now = crate::repo::now().millis.max(0) as u64 / 1000;
    // Some writes, such as through a memory map, make no event; a full scan
    // now and then finds those.
    // A last full scan in the future means the clock moved back: scan now.
    let full_scan_due = saved
        .as_ref()
        .is_none_or(|(_, full_scan)| *full_scan > now || now - *full_scan >= FULL_SCAN_EVERY_SECS);
    let answer = crate::watch::query(repo.workspace_dir(), saved.as_ref().map(|(token, _)| token));
    let watched = answer.is_some();
    let (token, changed) = match answer {
        Some(crate::watch::Answer::Changes { token, paths }) if !full_scan_due => {
            (Some(token), Some(paths))
        }
        Some(answer) => (Some(answer.token().clone()), None),
        None => (None, None),
    };
    let full_scan = match (&changed, &saved) {
        (Some(_), Some((_, full_scan))) => *full_scan,
        _ => now,
    };
    // A changed project config may change which files are large files, so
    // every file is looked at again.
    let changed = changed.filter(|paths| {
        !paths
            .iter()
            .any(|path| path.as_slice() == crate::config::PROJECT_CONFIG_FILE.as_bytes())
    });
    let index = match changed.and_then(scan::Scope::new) {
        Some(scope) => watched_index(repo)?.map(|index| (index, scope)),
        None => None,
    };
    let scanned_all = index.is_none();
    let snapshot = match index {
        Some((index, scope)) => snapshot_watched(repo, recording, index, scope)?,
        // With a watcher, a full scan also rebuilds the tree from the
        // files, in case partial updates ever let them drift apart.
        None => snapshot_scanning(repo, recording, watched)?,
    };
    let full_scan = if scanned_all { now } else { full_scan };
    // Saved after the state, so a crash between leaves an older token,
    // whose answer lists more than needed, never less.
    save_watch_token(repo.workspace_dir(), token.as_ref(), full_scan);
    let git_index_error = crate::git::index::sync(repo)
        .err()
        .map(|err| err.to_string());
    Ok(Snapshot {
        watched,
        git_index_error,
        ..snapshot
    })
}

/// The saved state, opened for a snapshot of only what a watcher saw
/// change, if nothing calls for more: no checkout stopped partway, the
/// state is in the current form, and it belongs to the working-copy commit.
fn watched_index(repo: &Repo) -> Result<Option<StateIndex>> {
    if Journal::load(repo.workspace_dir())?.is_some() {
        return Ok(None);
    }
    let Some(index) = StateIndex::open(repo.workspace_dir())? else {
        return Ok(None);
    };
    Ok((index.commit_id == repo.working_copy_commit_id()?).then_some(index))
}

/// Snapshots by looking only at the paths in `scope`, and saving only what
/// changed.
fn snapshot_watched(
    repo: &mut Repo,
    recording: Recording,
    index: StateIndex,
    scope: scan::Scope,
) -> Result<Snapshot> {
    // Past a few hundred paths, reading the state whole is faster than
    // looking each one up.
    let changes = if scope.len() > MANY_PATHS {
        let whole = State::load(repo.workspace_dir())?;
        scan::scan_scope(
            repo.store(),
            repo.root(),
            repo.large_policy(),
            &whole,
            scope,
        )?
    } else {
        scan::scan_scope(
            repo.store(),
            repo.root(),
            repo.large_policy(),
            &index,
            scope,
        )?
    };
    let commit_id = index.commit_id;
    let recorded = record_tree(repo, commit_id, changes.tree_id, recording)?;
    let new_commit_id = recorded.commit_id;
    if !changes.files.is_empty() || new_commit_id != commit_id {
        index.save(
            repo.workspace_dir(),
            new_commit_id,
            changes.tree_id,
            changes.time_ns,
            changes.files,
        )?;
    }
    Ok(Snapshot {
        operation: recorded.operation,
        skipped: changes.skipped,
        timeline_error: record_events(repo, &recorded.events),
        watched: false,
        git_index_error: None,
        left_behind: recorded.left_behind,
    })
}

/// Records `tree`, the files as edited after an operation stopped before
/// updating them, as a commit of its own, with the edit in its timeline,
/// and leaves a notice for the next command to print. Returns the
/// operation, if one was needed.
///
/// The commit goes on `made_on`, the commit the edits were made on, if
/// that's visible. An undo has usually just hidden it, and building on it
/// would show it again beside its newer version, so then the commit goes on
/// its parents instead. A commit already kept with the same parents and
/// files, by an earlier try that stopped, is used again.
fn keep_edits(
    repo: &mut Repo,
    made_on: ObjectId,
    made_on_tree: ObjectId,
    tree: ObjectId,
    editor: Actor,
) -> Result<Option<ObjectId>> {
    let visible = crate::revision::visible_commits(repo)?
        .iter()
        .any(|(id, _)| *id == made_on);
    let parents = if visible {
        vec![made_on]
    } else {
        repo.read_commit(&made_on)?.parents
    };
    let mut existing = None;
    for head in &repo.view().heads {
        let commit = repo.read_commit(head)?;
        if commit.parents == parents && commit.tree == tree {
            existing = Some(*head);
            break;
        }
    }
    let (operation, commit_id) = match existing {
        Some(commit_id) => (None, commit_id),
        None => {
            let signature = repo.signature();
            let commit = Commit {
                tree,
                parents: parents.clone(),
                change_id: butter_store::ChangeId::random(),
                author: signature.clone(),
                committer: signature,
                description: String::new(),
            };
            let commit_id = repo.store().write(&commit)?;
            let operation = repo.transact(KEEP_EDITS_OPERATION, None, |view| {
                for parent in &parents {
                    view.heads.remove(parent);
                }
                view.heads.insert(commit_id);
                Ok(())
            })?;
            let edit = timeline::edit_event(editor, made_on_tree, tree);
            // The commit and operation are what keep the edits; a timeline
            // problem costs only its entry.
            let _ = timeline::record(repo, &commit.change_id, &[edit]);
            (Some(operation), commit_id)
        }
    };
    // Before anything else can fail, so whoever runs next, a command or
    // the watcher, the person hears of it.
    let dir = repo.workspace_dir().join("working_copy");
    crate::watch::write_private(&dir, KEPT_EDITS_NOTICE, commit_id.to_hex().as_bytes());
    Ok(operation)
}

/// What the operation keeping edits made while another stopped is called.
/// Undo and redo pass over it: the commit it adds keeps edits aside, and
/// isn't a step to take back.
pub(crate) const KEEP_EDITS_OPERATION: &str = "keep edits made while an operation was unfinished";

/// The notice of kept edits, in the working-copy directory.
const KEPT_EDITS_NOTICE: &str = "kept_edits";

/// The commit edits were last kept in, if no command has said so yet, and
/// forgets it.
pub fn take_kept_edits(repo: &Repo) -> Option<ObjectId> {
    let path = repo
        .workspace_dir()
        .join("working_copy")
        .join(KEPT_EDITS_NOTICE);
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    let text = metadata
        .is_file()
        .then(|| std::fs::read_to_string(&path).ok())
        .flatten();
    let _ = std::fs::remove_file(&path);
    ObjectId::from_hex(text?.trim())
}

/// What every snapshot's operation is called. Recovery tells a snapshot
/// whose working-copy state wasn't saved by it.
const SNAPSHOT_OPERATION: &str = "snapshot working copy";

/// The most operations recovery looks back through.
const MAX_OPERATIONS_BACK: usize = 10_000;

/// Whether the last operation to move the workspace to the working-copy
/// commit `commit_id` was a snapshot of the workspace, which stopped before
/// saving the working-copy state. Its files matched the snapshot then, and
/// nothing has asked for them to change since.
///
/// Without this, the next snapshot couldn't tell that from an operation
/// that moved the workspace and stopped before checking out the new files:
/// if the files had since been changed back to exactly the saved tree, it
/// would check out the snapshot's files over them. An operation it can't
/// read counts as not a snapshot, which finishes a checkout as before.
fn snapshot_left_unsaved(repo: &Repo, commit_id: ObjectId) -> bool {
    let workspace = repo.workspace_name();
    let mut operation = repo.operation().clone();
    for _ in 0..MAX_OPERATIONS_BACK {
        let Some(parent_id) = operation.parents.first() else {
            return false;
        };
        let Ok(parent) = repo.store().read::<Operation>(parent_id) else {
            return false;
        };
        // The same view can't have moved the workspace.
        if parent.view != operation.view {
            let Ok(before) = repo.store().read::<View>(&parent.view) else {
                return false;
            };
            let before = before.workspaces.get(workspace).map(|entry| entry.commit);
            if before != Some(commit_id) {
                // `operation` is the one that moved the workspace here.
                return operation.description == SNAPSHOT_OPERATION
                    && operation.workspace == workspace;
            }
        }
        operation = parent;
    }
    false
}

/// How many changed paths a watched snapshot looks up one by one.
const MANY_PATHS: usize = 256;

/// Snapshots by scanning every file. `rebuild` rebuilds the tree from them.
fn snapshot_scanning(repo: &mut Repo, recording: Recording, rebuild: bool) -> Result<Snapshot> {
    if let Some(journal) = Journal::load(repo.workspace_dir())? {
        // The files are partway between two trees. Finish moving them, so
        // the half-updated files are never recorded as edits.
        finish_checkout(repo, &journal, Expect::EitherTree)?;
    }
    let mut state = State::load(repo.workspace_dir())?;
    let commit_id = repo.working_copy_commit_id()?;
    let mut lost_edit = None;
    if state.commit_id != commit_id && snapshot_left_unsaved(repo, commit_id) {
        // The working-copy commit is a snapshot of these files whose state
        // wasn't saved. The files on disk are what someone made, not a
        // checkout to finish: scan them as belonging to that commit. The
        // snapshot stopped before recording its edit, so record it now.
        let snapshot_tree = repo.read_commit(&commit_id)?.tree;
        if snapshot_tree != state.tree_id {
            lost_edit = Some(timeline::edit_event(
                recording.editor.clone(),
                state.tree_id,
                snapshot_tree,
            ));
        }
        state.commit_id = commit_id;
    }
    let previous_commit = state.commit_id;
    let previous_tree = state.tree_id;
    let scan = scan::scan(
        repo.store(),
        repo.root(),
        repo.large_policy(),
        state,
        rebuild,
    )?;

    let edited = scan.tree_id != previous_tree;
    let unfinished = previous_commit != commit_id
        && (!edited || repo.read_commit(&commit_id)?.tree != previous_tree);
    if unfinished {
        // An operation changed the working-copy commit, but butter stopped
        // before updating the files. Finish updating them. Edits made since
        // would be overwritten, or else recorded on a commit meant to have
        // other files, such as an undo's: they go in a commit of their own,
        // on the one they were made on.
        // Edits that already match the operation's files need no keeping.
        let kept = if edited && repo.read_commit(&commit_id)?.tree != scan.tree_id {
            keep_edits(
                repo,
                previous_commit,
                previous_tree,
                scan.tree_id,
                recording.editor.clone(),
            )?
        } else {
            None
        };
        State {
            commit_id: previous_commit,
            tree_id: scan.tree_id,
            snapshot_time_ns: scan.time_ns,
            files: scan.files,
        }
        .save(repo.workspace_dir())?;
        update_files(repo)?;
        let events: Vec<Event> = recording
            .before_edit
            .into_iter()
            .chain(recording.after_edit)
            .collect();
        return Ok(Snapshot {
            operation: kept,
            skipped: scan.skipped,
            timeline_error: record_events(repo, &events),
            watched: false,
            git_index_error: None,
            left_behind: Vec::new(),
        });
    }

    let recorded = record_tree(repo, commit_id, scan.tree_id, recording)?;
    let (operation, new_commit_id, mut events) =
        (recorded.operation, recorded.commit_id, recorded.events);
    if let Some(edit) = lost_edit {
        events.insert(0, edit);
    }
    // An older form is saved in the current one, so the next snapshot can
    // read just what a watcher says changed.
    let upgrade = !state::is_current_form(repo.workspace_dir());
    if scan.changed || new_commit_id != previous_commit || upgrade {
        State {
            commit_id: new_commit_id,
            tree_id: scan.tree_id,
            snapshot_time_ns: scan.time_ns,
            files: scan.files,
        }
        .save(repo.workspace_dir())?;
    }

    // Recorded last, after the snapshot is complete: a timeline problem
    // costs only the timeline entry, never the snapshot.
    Ok(Snapshot {
        operation,
        skipped: scan.skipped,
        timeline_error: record_events(repo, &events),
        watched: false,
        git_index_error: None,
        left_behind: recorded.left_behind,
    })
}

/// Records `tree_id`, the files as scanned, in the working-copy commit
/// `commit_id` if they differ from its tree: rewrites the commit, and moves
/// the workspace and its bookmarks in one operation. Returns the operation,
/// the commit now checked out, and the events to record, with the edit
/// among them.
/// What [`record_tree`] recorded.
struct Recorded {
    operation: Option<ObjectId>,
    /// The working-copy commit now.
    commit_id: ObjectId,
    events: Vec<Event>,
    left_behind: Vec<(ObjectId, Vec<Vec<u8>>)>,
}

fn record_tree(
    repo: &mut Repo,
    commit_id: ObjectId,
    tree_id: ObjectId,
    recording: Recording,
) -> Result<Recorded> {
    let commit = repo.read_commit(&commit_id)?;
    if tree_id == commit.tree {
        let events = recording
            .before_edit
            .into_iter()
            .chain(recording.after_edit)
            .collect();
        return Ok(Recorded {
            operation: None,
            commit_id,
            events,
            left_behind: Vec::new(),
        });
    }
    let edit = timeline::edit_event(recording.editor, commit.tree, tree_id);
    let rewritten = Commit {
        tree: tree_id,
        committer: repo.signature(),
        ..commit
    };
    let new_commit_id = repo.store().write(&rewritten)?;
    let workspace = repo.workspace_name().to_owned();
    // A working copy that isn't a head has descendants, as after `butter
    // edit`, which follow it. Heads have none, so the usual snapshot needn't
    // look.
    let descendants = if repo.view().heads.contains(&commit_id) {
        None
    } else {
        let mut plan = crate::rewrite::Plan::default();
        plan.replaced.insert(commit_id, new_commit_id);
        Some(crate::rewrite::execute(
            repo,
            &plan,
            crate::rewrite::OnConflict::Leave,
        )?)
    };
    let operation = repo.transact(SNAPSHOT_OPERATION, None, |view| match &descendants {
        None => {
            // A snapshot rewrites the same change, so its bookmarks follow.
            view.move_bookmarks(&commit_id, &new_commit_id);
            move_workspace(view, &workspace, commit_id, new_commit_id)
        }
        Some(rewritten) => {
            if view.workspaces.get(&workspace).map(|entry| entry.commit) != Some(commit_id) {
                return Err(Error::WorkspaceChanged(workspace.clone()));
            }
            crate::rewrite::apply(view, rewritten, &workspace);
            Ok(())
        }
    })?;
    let left_behind = descendants
        .map(|rewritten| rewritten.left)
        .unwrap_or_default();
    let events = recording
        .before_edit
        .into_iter()
        .chain([edit])
        .chain(recording.after_edit)
        .collect();
    Ok(Recorded {
        operation: Some(operation),
        commit_id: new_commit_id,
        events,
        left_behind,
    })
}

/// Records `events` in the working-copy change's timeline, if there are any,
/// and returns why that failed, if it did.
fn record_events(repo: &Repo, events: &[Event]) -> Option<String> {
    if events.is_empty() {
        return None;
    }
    // Edits name trees, so they're recorded under the operation lock, and
    // only if no `butter gc` ran since this command started, which could
    // have collected them.
    let names_trees = events
        .iter()
        .any(|event| matches!(event.kind, butter_store::EventKind::Edit { .. }));
    let record = || {
        let commit = repo.read_commit(&repo.working_copy_commit_id()?)?;
        timeline::record(repo, &commit.change_id, events)
    };
    let recorded = if names_trees {
        repo.lock_operations().and_then(|_lock| {
            repo.check_not_collected()?;
            record()
        })
    } else {
        record()
    };
    recorded.err().map(|err| err.to_string())
}

/// The commits and trees a workspace's own files name: its recorded state,
/// a checkout in progress, and a notice of kept edits. Garbage collection
/// keeps them.
pub(crate) fn referenced(
    workspace_dir: &std::path::Path,
) -> Result<(Vec<ObjectId>, Vec<ObjectId>)> {
    let state = State::load(workspace_dir)?;
    let mut commits = vec![state.commit_id];
    let mut trees = vec![state.tree_id];
    if let Some(journal) = Journal::load(workspace_dir)? {
        commits.push(journal.commit_id);
        trees.extend([journal.from_tree, journal.to_tree]);
    }
    let notice = workspace_dir.join("working_copy").join(KEPT_EDITS_NOTICE);
    if let Ok(text) = std::fs::read_to_string(notice)
        && let Some(commit) = ObjectId::from_hex(text.trim())
    {
        commits.push(commit);
    }
    Ok((commits, trees))
}

/// Whether the workspace's first checkout, into its empty directory, never
/// finished, as when its files couldn't be written there. Then it has no
/// files of its own to record.
pub(crate) fn first_checkout_pending(repo: &Repo) -> Result<bool> {
    let Some(journal) = Journal::load(repo.workspace_dir())? else {
        return Ok(false);
    };
    let empty = crate::repo::empty_tree_id();
    let state = State::load(repo.workspace_dir())?;
    Ok(journal.from_tree == empty && state.tree_id == empty)
}

/// Updates the files on disk to match the view's working-copy commit. Call
/// this after an operation that moves the working copy to another tree, once
/// the operation is recorded, so a crash can't lose track of the files.
pub fn update_files(repo: &Repo) -> Result<()> {
    repo.check_locked("updating the files")?;
    let commit_id = repo.working_copy_commit_id()?;
    let tree_id = repo.read_commit(&commit_id)?.tree;
    if set_commit_if_same_tree(repo, commit_id, tree_id)? {
        return Ok(());
    }
    let mut state = State::load(repo.workspace_dir())?;
    if state.tree_id == tree_id {
        state.commit_id = commit_id;
        return state.save(repo.workspace_dir());
    }
    let journal = Journal {
        from_tree: state.tree_id,
        to_tree: tree_id,
        commit_id,
    };
    journal.save(repo.workspace_dir())?;
    finish_checkout(repo, &journal, Expect::Tracked)?;
    // The checkout is done either way; the next snapshot tries again and
    // says why it couldn't.
    let _ = crate::git::index::sync(repo);
    Ok(())
}

/// Writes `tree`'s files into a workspace that has none, and returns what
/// to record of them. For a clone, which does this while the rest of its
/// pack arrives: nothing is recorded here, so until [`record_ahead`] the
/// files aren't the workspace's.
pub(crate) fn check_out_ahead(
    store: &butter_store::Store,
    root: &std::path::Path,
    workspace_dir: &std::path::Path,
    tree: &ObjectId,
) -> Result<BTreeMap<Vec<u8>, FileState>> {
    checkout::checkout(
        store,
        root,
        workspace_dir,
        &crate::repo::empty_tree_id(),
        tree,
        &BTreeMap::new(),
        Expect::Tracked,
    )
}

/// Whether the workspace has no files of its own yet, as a new clone's.
pub(crate) fn is_empty(workspace_dir: &std::path::Path) -> bool {
    State::load(workspace_dir)
        .is_ok_and(|state| state.tree_id == crate::repo::empty_tree_id() && state.files.is_empty())
        && matches!(Journal::load(workspace_dir), Ok(None))
}

/// Records that the files [`check_out_ahead`] wrote, `tree`'s, are the
/// workspace's. The working-copy commit isn't changed: the caller moves it
/// to one with that tree next.
pub(crate) fn record_ahead(
    repo: &Repo,
    tree: ObjectId,
    files: BTreeMap<Vec<u8>, FileState>,
) -> Result<()> {
    repo.check_locked("recording the files")?;
    let state = State::load(repo.workspace_dir())?;
    State {
        commit_id: state.commit_id,
        tree_id: tree,
        snapshot_time_ns: state.snapshot_time_ns,
        files,
    }
    .save(repo.workspace_dir())
}

/// Records a checkout that the next snapshot in the workspace will carry
/// out.
pub(crate) fn start_checkout(
    workspace_dir: &std::path::Path,
    from_tree: ObjectId,
    to_tree: ObjectId,
    commit_id: ObjectId,
) -> Result<()> {
    Journal {
        from_tree,
        to_tree,
        commit_id,
    }
    .save(workspace_dir)
}

/// Checks out the journal's target tree, saves the new state, and removes
/// the journal.
fn finish_checkout(repo: &Repo, journal: &Journal, expect: Expect) -> Result<()> {
    let state = State::load(repo.workspace_dir())?;
    let files = checkout::checkout(
        repo.store(),
        repo.root(),
        repo.workspace_dir(),
        &journal.from_tree,
        &journal.to_tree,
        &state.files,
        expect,
    )
    .map_err(|err| crate::removal::explain(repo, err))?;
    State {
        commit_id: journal.commit_id,
        tree_id: journal.to_tree,
        snapshot_time_ns: state.snapshot_time_ns,
        files,
    }
    .save(repo.workspace_dir())?;
    Journal::remove(repo.workspace_dir())
}

/// Records that the files on disk are `tree`'s, as another tool such as
/// Git wrote them, without reading them. The next snapshot reads each one
/// again and records only what differs, and `tree`'s files stay tracked even
/// where an ignore rule matches them. The working-copy commit isn't changed:
/// the caller moves it to one with that tree next.
pub(crate) fn adopt(repo: &Repo, tree: ObjectId) -> Result<()> {
    repo.check_locked("recording the files")?;
    let state = State::load(repo.workspace_dir())?;
    let files = crate::tree::flatten(repo.store(), &tree)?
        .into_iter()
        .map(|(path, file)| {
            // No file on disk has inode 0 and the epoch's times, so none
            // looks unchanged.
            let unread = FileState {
                kind: file.kind,
                size: file.large.map_or(0, |large| large.size),
                mtime_ns: 0,
                ctime_ns: 0,
                inode: 0,
                id: file.id,
                linked: false,
            };
            (path, unread)
        })
        .collect();
    State {
        commit_id: state.commit_id,
        tree_id: tree,
        snapshot_time_ns: state.snapshot_time_ns,
        files,
    }
    .save(repo.workspace_dir())
}

/// Records that the working copy now belongs to the view's working-copy
/// commit, after an operation that changed the commit but not its tree.
pub(crate) fn record_unchanged_tree(repo: &Repo) -> Result<()> {
    repo.check_locked("recording the working copy")?;
    let commit_id = repo.working_copy_commit_id()?;
    let tree_id = repo.read_commit(&commit_id)?.tree;
    if set_commit_if_same_tree(repo, commit_id, tree_id)? {
        return Ok(());
    }
    let mut state = State::load(repo.workspace_dir())?;
    debug_assert_eq!(tree_id, state.tree_id);
    state.commit_id = commit_id;
    state.save(repo.workspace_dir())
}

/// Records that the files on disk belong to `commit_id`, if they're
/// recorded as `tree_id` already and the state is in the current form,
/// rewriting only the small part of it. Returns whether it did.
fn set_commit_if_same_tree(repo: &Repo, commit_id: ObjectId, tree_id: ObjectId) -> Result<bool> {
    match StateIndex::open(repo.workspace_dir())? {
        Some(index) if index.tree_id == tree_id => {
            let time = index.snapshot_time_ns;
            index.save(
                repo.workspace_dir(),
                commit_id,
                tree_id,
                time,
                Default::default(),
            )?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Moves a workspace from commit `old` to `new`, which replaces `old` as a
/// head. Fails if another command moved the workspace in the meantime.
pub(crate) fn move_workspace(
    view: &mut View,
    workspace: &str,
    old: ObjectId,
    new: ObjectId,
) -> Result<()> {
    let entry = view
        .workspaces
        .get_mut(workspace)
        .ok_or_else(|| Error::UnknownWorkspace(workspace.to_owned()))?;
    if entry.commit != old {
        return Err(Error::WorkspaceChanged(workspace.to_owned()));
    }
    entry.commit = new;
    view.heads.remove(&old);
    view.heads.insert(new);
    Ok(())
}

// These use symlinks, modes, and inodes.
#[cfg(all(test, unix))]
mod tests;
