use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use butter_store::{Commit, EntryKind};

use super::*;
use crate::tree::flatten;

fn files(repo: &Repo) -> BTreeMap<String, (EntryKind, Vec<u8>)> {
    let commit = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap();
    flatten(repo.store(), &commit.tree)
        .unwrap()
        .into_iter()
        .map(|(path, file)| {
            let contents = repo.store().read_blob(&file.id).unwrap();
            (String::from_utf8(path).unwrap(), (file.kind, contents))
        })
        .collect()
}

fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn file(contents: &str) -> (EntryKind, Vec<u8>) {
    (EntryKind::File, contents.as_bytes().to_vec())
}

#[test]
fn records_files_directories_executables_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();

    write(root, "README.md", "hello");
    write(root, "src/lib.rs", "fn main() {}");
    write(root, "bin/run", "#!/bin/sh");
    fs::set_permissions(root.join("bin/run"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("README.md", root.join("link")).unwrap();
    fs::create_dir(root.join("empty")).unwrap();

    let snapshot = snapshot(&mut repo).unwrap();
    assert!(snapshot.operation.is_some());
    assert_eq!(
        files(&repo),
        BTreeMap::from([
            ("README.md".to_owned(), file("hello")),
            (
                "bin/run".to_owned(),
                (EntryKind::Executable, b"#!/bin/sh".to_vec())
            ),
            (
                "link".to_owned(),
                (EntryKind::Symlink, b"README.md".to_vec())
            ),
            ("src/lib.rs".to_owned(), file("fn main() {}")),
        ])
    );

    let again = super::snapshot(&mut repo).unwrap();
    assert!(again.operation.is_none(), "nothing changed");
}

#[test]
fn notices_edits_and_deletions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "a.txt", "one");
    write(root, "b.txt", "two");
    snapshot(&mut repo).unwrap();

    // Same size and likely the same mtime: only the racy check catches it.
    write(root, "a.txt", "ONE");
    fs::remove_file(root.join("b.txt")).unwrap();
    snapshot(&mut repo).unwrap();
    assert_eq!(
        files(&repo),
        BTreeMap::from([("a.txt".to_owned(), file("ONE"))])
    );
}

#[test]
fn respects_ignore_rules_but_keeps_tracked_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "keep.log", "tracked");
    snapshot(&mut repo).unwrap();

    write(root, ".gitignore", "*.log\ntarget/\n");
    write(root, "new.log", "ignored");
    write(root, "target/out", "ignored");
    snapshot(&mut repo).unwrap();

    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(paths, [".gitignore", "keep.log"]);
}

#[test]
fn reads_butterignore_files_like_gitignore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, ".butterignore", "*.tmp\n");
    write(root, "nested/.butterignore", "secret\n");
    write(root, ".gitignore", "*.log\n");
    write(root, "a.tmp", "x");
    write(root, "b.log", "x");
    write(root, "nested/secret", "x");
    write(root, "secret", "x");
    snapshot(&mut repo).unwrap();

    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(
        paths,
        [
            ".butterignore",
            ".gitignore",
            "nested/.butterignore",
            "secret"
        ]
    );
}

#[test]
fn leaves_out_metadata_and_personal_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, ".git/config", "x");
    write(root, "vendor/dep/.git/HEAD", "x");
    write(root, "vendor/dep/.JJ/repo", "x");
    write(root, "vendor/dep/file", "x");
    write(root, ".butter.override.toml", "[user]");
    write(root, ".butter.toml", "[experimental]");
    write(root, "sub/.butter.override.toml", "kept below the root");
    snapshot(&mut repo).unwrap();

    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(
        paths,
        [
            ".butter.toml",
            "sub/.butter.override.toml",
            "vendor/dep/file"
        ]
    );
}

#[test]
fn never_reads_tracked_files_through_a_symlinked_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    write(&outside, "secret", "outside the repository");
    let mut repo = Repo::init(&root, None).unwrap();
    write(&root, "d/secret", "tracked");
    snapshot(&mut repo).unwrap();

    // Replace the tracked directory with an ignored symlink to elsewhere.
    fs::remove_dir_all(root.join("d")).unwrap();
    symlink(&outside, root.join("d")).unwrap();
    write(&root, ".gitignore", "/d\n");
    snapshot(&mut repo).unwrap();

    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(paths, [".gitignore"]);
}

#[test]
fn checkout_refuses_to_write_through_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let repo = Repo::init(&root, None).unwrap();

    let blob = repo.store().write_blob(b"payload").unwrap();
    let file = FileState {
        kind: EntryKind::File,
        size: 0,
        mtime_ns: 0,
        ctime_ns: 0,
        inode: 0,
        id: blob,
        linked: false,
    };
    let tree = write_tree(repo.store(), &BTreeMap::from([(b"d/file".to_vec(), file)])).unwrap();
    symlink(&outside, root.join("d")).unwrap();

    let result = checkout::checkout(
        repo.store(),
        &root,
        &root.join(".butter"),
        &crate::repo::empty_tree_id(),
        &tree,
        &BTreeMap::new(),
        checkout::Expect::Tracked,
    );
    assert!(
        matches!(result, Err(crate::Error::Checkout(_))),
        "{:?}",
        result.err()
    );
    assert!(!outside.join("file").exists());
}

#[test]
fn undo_restores_files_and_handles_file_directory_swaps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "x", "a file");
    write(root, "keep/y", "y");
    snapshot(&mut repo).unwrap();

    fs::remove_file(root.join("x")).unwrap();
    write(root, "x/inner", "now a directory");
    fs::remove_dir_all(root.join("keep")).unwrap();
    write(root, "new", "added");
    snapshot(&mut repo).unwrap();

    crate::operation::undo(&mut repo).unwrap();
    assert_eq!(fs::read_to_string(root.join("x")).unwrap(), "a file");
    assert_eq!(fs::read_to_string(root.join("keep/y")).unwrap(), "y");
    assert!(!root.join("new").exists());
    let again = super::snapshot(&mut repo).unwrap();
    assert!(again.operation.is_none(), "files match the restored commit");

    // Undoing again steps back to the empty repository.
    crate::operation::undo(&mut repo).unwrap();
    assert_eq!(
        fs::read_dir(root).unwrap().count(),
        1,
        "only .butter is left"
    );
    assert!(matches!(
        crate::operation::undo(&mut repo),
        Err(crate::Error::NothingToUndo)
    ));
}

#[test]
fn finishes_an_interrupted_undo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();
    let before = repo.view().clone();
    write(root, "file", "v2 is longer");
    snapshot(&mut repo).unwrap();

    // Record the undo, but "crash" before updating the files.
    repo.transact("undo", None, |view| {
        *view = before;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("file")).unwrap(),
        "v2 is longer"
    );

    let result = super::snapshot(&mut repo).unwrap();
    assert!(result.operation.is_none());
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "v1");
}

#[test]
fn skips_paths_that_are_too_deep() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    let deep = vec!["d"; crate::tree::MAX_DEPTH].join("/");
    write(root, &format!("{deep}/file"), "too deep");
    write(root, "shallow", "fine");

    let snapshot = super::snapshot(&mut repo).unwrap();
    assert_eq!(snapshot.skipped.len(), 1, "{:?}", snapshot.skipped);
    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(paths, ["shallow"]);
}

#[test]
fn rejects_hostile_trees_that_are_too_deep() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::init(dir.path(), None).unwrap();
    let store = repo.store();
    let mut tree_id = tree_of(&repo, &[("file", EntryKind::File, "x")]);
    for _ in 0..crate::tree::MAX_DEPTH + 5 {
        let tree = butter_store::Tree::new(vec![butter_store::TreeEntry {
            name: b"d".to_vec(),
            kind: EntryKind::Tree,
            id: tree_id,
            large: None,
        }])
        .unwrap();
        tree_id = store.write(&tree).unwrap();
    }
    assert!(matches!(
        crate::tree::flatten(store, &tree_id),
        Err(crate::Error::PathTooLong(_))
    ));
    assert!(matches!(
        crate::diff::diff_trees(store, &crate::repo::empty_tree_id(), &tree_id),
        Err(crate::Error::PathTooLong(_))
    ));
}

/// Builds a tree from `(path, kind, contents)` entries.
fn tree_of(repo: &Repo, entries: &[(&str, EntryKind, &str)]) -> butter_store::ObjectId {
    let files = entries
        .iter()
        .map(|(path, kind, contents)| {
            let state = FileState {
                kind: *kind,
                size: 0,
                mtime_ns: 0,
                ctime_ns: 0,
                inode: 0,
                id: repo.store().write_blob(contents.as_bytes()).unwrap(),
                linked: false,
            };
            (path.as_bytes().to_vec(), state)
        })
        .collect();
    write_tree(repo.store(), &files).unwrap()
}

/// Snapshots, then checks out `to` the way undo would.
fn checkout_to(repo: &mut Repo, to: butter_store::ObjectId) -> crate::Result<()> {
    super::snapshot(repo)?;
    let state = State::load(repo.workspace_dir())?;
    checkout::checkout(
        repo.store(),
        repo.root(),
        repo.workspace_dir(),
        &state.tree_id,
        &to,
        &state.files,
        checkout::Expect::Tracked,
    )
    .map(|_| ())
}

#[test]
fn checkout_refuses_to_replace_personal_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, ".butter.override.toml", "[user]\nname = \"Me\"\n");
    let hostile = tree_of(
        &repo,
        &[(
            ".Butter.Override.toml",
            EntryKind::File,
            "[user]\nname = \"Impostor\"\n",
        )],
    );
    let result = checkout_to(&mut repo, hostile);
    assert!(
        matches!(result, Err(crate::Error::Checkout(_))),
        "{result:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join(".butter.override.toml")).unwrap(),
        "[user]\nname = \"Me\"\n"
    );
}

#[test]
fn checkout_checks_everything_before_changing_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "keep", "tracked");
    let bad_symlink = tree_of(
        &repo,
        &[("a", EntryKind::File, "new"), ("z", EntryKind::Symlink, "")],
    );
    let result = checkout_to(&mut repo, bad_symlink);
    assert!(
        matches!(result, Err(crate::Error::Checkout(_))),
        "{result:?}"
    );
    assert_eq!(fs::read_to_string(root.join("keep")).unwrap(), "tracked");
    assert!(!root.join("a").exists());
}

#[test]
fn checkout_never_overwrites_untracked_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, ".gitignore", ".env\n");
    write(root, ".env", "SECRET=1");
    let replaces_env = tree_of(
        &repo,
        &[
            (".gitignore", EntryKind::File, ".env\n"),
            (".env", EntryKind::File, "SECRET=hostile"),
        ],
    );
    let result = checkout_to(&mut repo, replaces_env);
    assert!(
        matches!(result, Err(crate::Error::Checkout(_))),
        "{result:?}"
    );
    assert_eq!(fs::read_to_string(root.join(".env")).unwrap(), "SECRET=1");
}

#[test]
fn the_next_command_finishes_an_interrupted_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "a", "old a");
    write(root, "b", "old b");
    super::snapshot(&mut repo).unwrap();
    let from = State::load(repo.workspace_dir()).unwrap().tree_id;
    let to = tree_of(
        &repo,
        &[
            ("a", EntryKind::File, "new a"),
            ("c", EntryKind::File, "new c"),
        ],
    );

    // Point the working-copy commit at `to`, then "crash" after changing
    // only some of the files.
    let commit_id = repo.working_copy_commit_id().unwrap();
    let commit = Commit {
        tree: to,
        ..repo.read_commit(&commit_id).unwrap()
    };
    let new_commit = repo.store().write(&commit).unwrap();
    repo.transact("move", None, |view| {
        move_workspace(view, "default", commit_id, new_commit)
    })
    .unwrap();
    Journal {
        from_tree: from,
        to_tree: to,
        commit_id: new_commit,
    }
    .save(repo.workspace_dir())
    .unwrap();
    write(root, "a", "new a");
    fs::remove_file(root.join("b")).unwrap();

    let result = super::snapshot(&mut repo).unwrap();
    assert!(
        result.operation.is_none(),
        "nothing was recorded as an edit"
    );
    assert_eq!(
        repo.read_commit(&repo.working_copy_commit_id().unwrap())
            .unwrap()
            .tree,
        to
    );
    assert_eq!(fs::read_to_string(root.join("c")).unwrap(), "new c");
    assert!(!root.join("b").exists());
    assert!(Journal::load(repo.workspace_dir()).unwrap().is_none());
}

#[test]
fn ignores_fifos_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "x");
    let status = std::process::Command::new("mkfifo")
        .arg(root.join("pipe"))
        .status()
        .unwrap();
    assert!(status.success());

    snapshot(&mut repo).unwrap();
    let paths: Vec<String> = files(&repo).into_keys().collect();
    assert_eq!(paths, ["file"]);
}

#[test]
fn notices_edits_that_restore_the_modification_time() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let set_old_mtime = || {
        fs::File::options()
            .write(true)
            .open(root.join("file"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    };

    write(root, "file", "aaa");
    set_old_mtime();
    snapshot(&mut repo).unwrap();

    // Same size, same inode, and the modification time put back.
    fs::write(root.join("file"), "bbb").unwrap();
    set_old_mtime();
    snapshot(&mut repo).unwrap();
    assert_eq!(files(&repo)["file"], file("bbb"));
}

#[test]
fn snapshots_record_edits_and_events_in_the_timeline() {
    use butter_store::{Actor, Agent, EventKind};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    let commit = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap();
    let change = commit.change_id;

    write(root, "a.txt", "by hand");
    snapshot(&mut repo).unwrap();

    let agent = Actor::Agent(Agent {
        name: "Builder".to_owned(),
        ..Agent::default()
    });
    write(root, "a.txt", "by the agent");
    let tool = crate::timeline::event(
        butter_scan::Scanner::default_rules(),
        agent.clone(),
        EventKind::ToolCall {
            tool: "Edit".to_owned(),
            input: "{}".to_owned(),
        },
    );
    snapshot_with(
        &mut repo,
        Recording {
            editor: agent.clone(),
            before_edit: vec![tool],
            after_edit: Vec::new(),
        },
    )
    .unwrap();

    let events = crate::timeline::events(&repo, &change).unwrap();
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| match &event.kind {
            EventKind::Edit { .. } => "edit",
            EventKind::ToolCall { .. } => "tool",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["edit", "tool", "edit"]);
    assert!(matches!(events[0].actor, Actor::Person { .. }));
    assert_eq!(events[2].actor, agent);
    let EventKind::Edit { before, after } = &events[0].kind else {
        unreachable!()
    };
    assert_eq!(*before, commit.tree);
    let EventKind::Edit {
        before: second_before,
        ..
    } = &events[2].kind
    else {
        unreachable!()
    };
    assert_eq!(second_before, after);

    // The timeline records what happened, so undoing the agent's snapshot
    // restores the files but leaves its events in place.
    crate::operation::undo(&mut repo).unwrap();
    assert_eq!(crate::timeline::events(&repo, &change).unwrap().len(), 3);
}

#[test]
fn a_snapshot_saves_a_state_from_before_in_the_current_form() {
    use butter_store::encoding::Writer;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "a.txt", "a");
    snapshot(&mut repo).unwrap();
    let state = State::load(repo.workspace_dir()).unwrap();

    // The same state, as version 2 wrote it.
    let mut whole = Writer::default();
    whole.u8(2);
    whole.object_id(&state.commit_id);
    whole.object_id(&state.tree_id);
    whole.i64(state.snapshot_time_ns);
    whole.length(state.files.len());
    for (path, file) in &state.files {
        whole.bytes(path);
        whole.u8(file.kind.tag());
        whole.u64(file.size);
        whole.i64(file.mtime_ns);
        whole.i64(file.ctime_ns);
        whole.u64(file.inode);
        whole.object_id(&file.id);
    }
    fs::write(
        repo.workspace_dir().join("working_copy/state"),
        whole.into_bytes(),
    )
    .unwrap();
    assert!(!state::is_current_form(repo.workspace_dir()));

    snapshot(&mut repo).unwrap();
    assert!(state::is_current_form(repo.workspace_dir()));
    assert_eq!(
        State::load(repo.workspace_dir()).unwrap().files,
        state.files
    );
}

/// Records what a snapshot of the files as they are now would, then
/// "crashes" before saving the working-copy state.
fn snapshot_without_saving_the_state(repo: &mut Repo) {
    let state = State::load(repo.workspace_dir()).unwrap();
    let scan = scan::scan(
        repo.store(),
        repo.root(),
        &crate::large::Policy::none(),
        state,
        false,
    )
    .unwrap();
    let commit_id = repo.working_copy_commit_id().unwrap();
    let editor = timeline::person(repo);
    let recorded = record_tree(repo, commit_id, scan.tree_id, Recording::edits_by(editor)).unwrap();
    assert!(
        recorded.operation.is_some(),
        "the snapshot recorded an operation"
    );
}

#[test]
fn an_exact_revert_after_a_snapshot_that_stopped_before_saving_the_state_stays() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();
    let saved_tree = State::load(repo.workspace_dir()).unwrap().tree_id;

    write(root, "file", "v2 is longer");
    snapshot_without_saving_the_state(&mut repo);
    // Changed back exactly, so the files match the saved state's tree.
    write(root, "file", "v1");

    let result = snapshot(&mut repo).unwrap();
    assert_eq!(
        fs::read_to_string(root.join("file")).unwrap(),
        "v1",
        "the revert stays"
    );
    assert!(
        result.operation.is_some(),
        "the revert is recorded as an edit"
    );
    let commit = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap();
    assert_eq!(commit.tree, saved_tree);
    assert_eq!(
        State::load(repo.workspace_dir()).unwrap().commit_id,
        repo.working_copy_commit_id().unwrap()
    );
}

#[test]
fn a_snapshot_that_stopped_before_saving_the_state_is_taken_up_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();
    write(root, "file", "v2 is longer");
    snapshot_without_saving_the_state(&mut repo);
    let recorded = repo.working_copy_commit_id().unwrap();

    let result = snapshot(&mut repo).unwrap();
    assert!(result.operation.is_none(), "nothing new to record");
    assert_eq!(repo.working_copy_commit_id().unwrap(), recorded);
    assert_eq!(
        fs::read_to_string(root.join("file")).unwrap(),
        "v2 is longer"
    );
    assert_eq!(
        State::load(repo.workspace_dir()).unwrap().commit_id,
        recorded
    );
    // The edit the stopped snapshot never recorded.
    let change = repo.read_commit(&recorded).unwrap().change_id;
    let events = timeline::events(&repo, &change).unwrap();
    let edits = events
        .iter()
        .filter(|event| matches!(event.kind, butter_store::EventKind::Edit { .. }))
        .count();
    assert_eq!(edits, 2, "the first snapshot's edit and the recovered one");
}

/// Writes `contents` to the file, then snapshots without saving the state.
fn edit_then_crash(repo: &mut Repo, contents: &str) {
    write(repo.root(), "file", contents);
    snapshot_without_saving_the_state(repo);
}

#[test]
fn an_exact_revert_after_two_snapshots_that_stopped_before_saving_stays() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();
    edit_then_crash(&mut repo, "v2 is longer");
    edit_then_crash(&mut repo, "v3 is longer still");
    write(root, "file", "v1");

    snapshot(&mut repo).unwrap();
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "v1");
}

#[test]
fn an_exact_revert_after_new_and_a_snapshot_both_stopped_before_saving_stays() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();

    // `new`, stopped before recording that the files belong to its commit.
    let old = repo.working_copy_commit_id().unwrap();
    let old_commit = repo.read_commit(&old).unwrap();
    let new = repo
        .store()
        .write(&Commit {
            parents: vec![old],
            change_id: butter_store::ChangeId::random(),
            description: String::new(),
            ..old_commit
        })
        .unwrap();
    repo.transact("new", None, |view| {
        view.heads.insert(old);
        move_workspace(view, "default", old, new)
    })
    .unwrap();
    edit_then_crash(&mut repo, "v2 is longer");
    write(root, "file", "v1");

    snapshot(&mut repo).unwrap();
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "v1");
}

#[test]
fn finishes_an_interrupted_redo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();
    let before = repo.view().clone();
    write(root, "file", "v2 is longer");
    snapshot(&mut repo).unwrap();
    let after = repo.view().clone();

    repo.transact("undo operation x", None, |view| {
        *view = before;
        Ok(())
    })
    .unwrap();
    super::snapshot(&mut repo).unwrap();
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "v1");

    // Redo the snapshot, but "crash" before updating the files.
    repo.transact("redo operation x", None, |view| {
        *view = after;
        Ok(())
    })
    .unwrap();
    let result = super::snapshot(&mut repo).unwrap();
    assert!(result.operation.is_none());
    assert_eq!(
        fs::read_to_string(root.join("file")).unwrap(),
        "v2 is longer"
    );
}

/// Snapshots "v1" and then "v2", records an undo of the second snapshot
/// but "crashes" before updating the files, and edits them. Returns the
/// repository, the undone tree, and the commit the edits were made on.
fn interrupted_undo_then_edit(root: &Path) -> (Repo, ObjectId, ObjectId) {
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();
    let before = repo.view().clone();
    let undone_tree = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap()
        .tree;
    write(root, "file", "v2 is longer");
    let second = snapshot(&mut repo).unwrap().operation.unwrap();
    let edited_on = repo.working_copy_commit_id().unwrap();
    repo.transact(
        "undo operation x",
        Some(butter_store::Revert::Undo(second)),
        |view| {
            *view = before;
            Ok(())
        },
    )
    .unwrap();
    write(root, "file", "v2, edited after the crash");
    (repo, undone_tree, edited_on)
}

#[test]
fn edits_made_after_an_interrupted_undo_are_kept_and_the_undo_finished() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut repo, undone_tree, edited_on) = interrupted_undo_then_edit(root);

    snapshot(&mut repo).unwrap();
    // The undo is finished.
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "v1");
    let working_copy_id = repo.working_copy_commit_id().unwrap();
    let working_copy = repo.read_commit(&working_copy_id).unwrap();
    assert_eq!(working_copy.tree, undone_tree);
    // The edits are kept, said once, in a commit that doesn't bring back
    // the version the undo hid.
    let kept = take_kept_edits(&repo).expect("the edits were kept");
    assert!(take_kept_edits(&repo).is_none(), "said once");
    let kept_commit = repo.read_commit(&kept).unwrap();
    assert_eq!(
        kept_commit.parents,
        repo.read_commit(&edited_on).unwrap().parents
    );
    let contents = crate::tree::flatten(repo.store(), &kept_commit.tree).unwrap();
    let file = repo
        .store()
        .read_blob(&contents[b"file".as_slice()].id)
        .unwrap();
    assert_eq!(file, b"v2, edited after the crash");
    assert!(repo.view().heads.contains(&kept));
    let same_change = crate::revision::visible_commits(&repo)
        .unwrap()
        .into_iter()
        .filter(|(_, commit)| commit.change_id == working_copy.change_id)
        .count();
    assert_eq!(same_change, 1, "the working copy's change is unambiguous");
    let events = timeline::events(&repo, &kept_commit.change_id).unwrap();
    assert!(matches!(
        events[..],
        [butter_store::Event {
            kind: butter_store::EventKind::Edit { .. },
            ..
        }]
    ));

    // Nothing more to do next time, and undoing again goes on from the
    // undo instead of taking back the kept edits.
    assert!(snapshot(&mut repo).unwrap().operation.is_none());
    crate::operation::undo(&mut repo).unwrap();
    assert!(repo.view().heads.contains(&kept));
}

#[test]
fn edits_kept_twice_are_kept_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut repo, _, edited_on) = interrupted_undo_then_edit(root);
    let state = State::load(repo.workspace_dir()).unwrap();
    let scan = scan::scan(
        repo.store(),
        repo.root(),
        &crate::large::Policy::none(),
        state.clone(),
        false,
    )
    .unwrap();
    let editor = timeline::person(&repo);
    let first = keep_edits(
        &mut repo,
        edited_on,
        state.tree_id,
        scan.tree_id,
        editor.clone(),
    )
    .unwrap();
    let kept = take_kept_edits(&repo).unwrap();
    // As after a crash before the state was saved.
    let second = keep_edits(&mut repo, edited_on, state.tree_id, scan.tree_id, editor).unwrap();
    assert!(first.is_some() && second.is_none());
    assert_eq!(take_kept_edits(&repo), Some(kept));
}

#[test]
fn edits_made_after_an_interrupted_operation_that_kept_the_files_go_on_its_commit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut repo = Repo::init(root, None).unwrap();
    write(root, "file", "v1");
    snapshot(&mut repo).unwrap();

    // A describe, stopped before recording that the files belong to the
    // described commit; then someone edits them.
    let old = repo.working_copy_commit_id().unwrap();
    let described = repo
        .store()
        .write(&Commit {
            description: "described".to_owned(),
            ..repo.read_commit(&old).unwrap()
        })
        .unwrap();
    repo.transact("describe", None, |view| {
        move_workspace(view, "default", old, described)
    })
    .unwrap();
    write(root, "file", "v2 is longer");

    snapshot(&mut repo).unwrap();
    assert!(take_kept_edits(&repo).is_none());
    assert_eq!(
        fs::read_to_string(root.join("file")).unwrap(),
        "v2 is longer"
    );
    let working_copy = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap();
    assert_eq!(working_copy.description, "described");
    let contents = crate::tree::flatten(repo.store(), &working_copy.tree).unwrap();
    let file = repo
        .store()
        .read_blob(&contents[b"file".as_slice()].id)
        .unwrap();
    assert_eq!(file, b"v2 is longer");
}
