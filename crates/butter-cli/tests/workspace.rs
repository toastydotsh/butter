mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;

use common::TestRepo;

fn add_agent_workspace(repo: &TestRepo) -> PathBuf {
    let output = repo.butter(&[
        "workspace",
        "add",
        "agent1",
        "--agent",
        "Builder",
        "--model",
        "claude-opus-5-5",
        "--harness",
        "OpenCode",
    ]);
    assert!(output.starts_with("Added workspace agent1 in "), "{output}");
    PathBuf::from(repo.butter(&["workspace", "path", "agent1"]).trim_end())
}

/// The change ID on a `butter log` commit line.
fn change_id(line: &str) -> String {
    line.split_whitespace().nth(1).unwrap().to_owned()
}

/// The change IDs `butter log --json` lists in `dir`, with whether each is
/// that workspace's working copy.
fn logged_changes(repo: &TestRepo, dir: &std::path::Path) -> Vec<(String, bool)> {
    let log: Vec<serde_json::Value> =
        serde_json::from_str(&repo.butter_in(dir, &["log", "--json"])).unwrap();
    log.iter()
        .filter(|entry| entry["root"] == false)
        .map(|entry| {
            (
                entry["change_id"].as_str().unwrap().to_owned(),
                entry["working_copy"] == true,
            )
        })
        .collect()
}

#[test]
fn add_checks_out_the_current_commit_in_a_new_directory() {
    let repo = TestRepo::new();
    repo.write("src/lib.rs", "unfinished work");

    let path = add_agent_workspace(&repo);
    assert!(
        path.starts_with(repo.home.join(".butter/workspaces")),
        "{path:?}"
    );
    assert!(
        path.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("repo-")
    );
    assert_eq!(
        fs::read_to_string(path.join("src/lib.rs")).unwrap(),
        "unfinished work"
    );

    let list = repo.butter(&["workspace", "list"]);
    assert!(list.contains("  agent1: "), "{list}");
    assert!(
        list.contains("agent: Builder, claude-opus-5-5, OpenCode"),
        "{list}"
    );
    assert!(list.contains("@ default: "), "{list}");

    let status = repo.butter_in(&path, &["status"]);
    assert!(
        status.contains("The working copy has no changes."),
        "{status}"
    );
    let listed_there = repo.butter_in(&path, &["w", "ls"]);
    assert!(listed_there.contains("@ agent1: "), "{listed_there}");
}

#[test]
fn workspaces_keep_their_changes_apart() {
    let repo = TestRepo::new();
    repo.write("shared.txt", "base");
    let path = add_agent_workspace(&repo);

    fs::write(path.join("agent.txt"), "from the agent").unwrap();
    let agent_status = repo.butter_in(&path, &["status"]);
    assert!(
        agent_status.starts_with("Working copy changes:\nA agent.txt\n"),
        "{agent_status}"
    );

    repo.write("human.txt", "from the human");
    // shared.txt is in the finished commit both workspaces build on.
    let human_diff = repo.butter(&["diff", "--summary"]);
    assert_eq!(human_diff, "A human.txt\n");
    assert!(!repo.exists("agent.txt"));
    assert!(!path.join("human.txt").exists());
}

#[test]
fn adding_a_workspace_finishes_the_current_commit() {
    let repo = TestRepo::new();
    repo.write("a.txt", "unfinished");
    let path = add_agent_workspace(&repo);

    // Both workspaces now sit on the same finished commit.
    let human = repo.butter(&["status"]);
    assert!(
        human.contains("The working copy has no changes."),
        "{human}"
    );
    let human_parent = human.lines().last().unwrap().to_owned();
    let agent = repo.butter_in(&path, &["status"]);
    assert_eq!(agent.lines().last().unwrap(), human_parent);

    // Editing afterwards never shows a change twice.
    repo.write("a.txt", "more work");
    repo.butter(&["describe", "-m", "Human's next step"]);
    let log = repo.butter(&["log"]);
    let mut changes: Vec<String> = log
        .lines()
        .filter(|line| !line.starts_with('│'))
        .map(change_id)
        .collect();
    let count = changes.len();
    changes.sort();
    changes.dedup();
    assert_eq!(changes.len(), count, "{log}");
}

#[test]
fn adding_from_an_unchanged_commit_starts_from_its_parent() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a");
    repo.butter(&["new"]);
    let before = repo.butter(&["log"]);
    add_agent_workspace(&repo);
    let after = repo.butter(&["log"]);
    // Only the agent's new commit was added; nothing was finished.
    assert_eq!(after.lines().count(), before.lines().count() + 2, "{after}");
}

#[test]
fn rewrites_leave_other_workspaces_on_the_old_version() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a");
    let path = add_agent_workspace(&repo);

    // Describing the shared commit moves this workspace onto the new version
    // and leaves the agent on the old one.
    repo.butter(&["describe", "@-", "-m", "Shared work"]);
    let human = repo.butter(&["status"]);
    assert!(human.contains("Shared work"), "{human}");
    let agent = repo.butter_in(&path, &["status"]);
    assert!(agent.contains("Parent commit (@-): "), "{agent}");
    assert!(!agent.contains("Shared work"), "{agent}");

    let (agent_change, _) = logged_changes(&repo, &path)
        .into_iter()
        .find(|(_, working_copy)| *working_copy)
        .unwrap();
    let error = repo.butter_fails(&["describe", &agent_change, "-m", "Hijack"]);
    assert!(
        error.contains("working copy of workspace \"agent1\""),
        "{error}"
    );
}

#[test]
fn forget_keeps_changed_work_and_can_delete_the_directory() {
    let repo = TestRepo::new();
    let path = add_agent_workspace(&repo);
    fs::write(path.join("result.txt"), "agent output").unwrap();

    let output = repo.butter(&["workspace", "forget", "agent1", "--delete"]);
    assert!(
        output.starts_with("Forgot workspace agent1 and deleted "),
        "{output}"
    );
    assert!(!path.exists());
    assert!(!repo.butter(&["workspace", "list"]).contains("agent1"));

    // The agent's unrecorded file was snapshotted before the delete.
    let (agent_change, _) = logged_changes(&repo, &repo.root)
        .into_iter()
        .find(|(_, working_copy)| !*working_copy)
        .expect("the agent's commit is still in the log");
    let diff = repo.butter(&["diff", "-r", &agent_change, "--summary"]);
    assert_eq!(diff, "A result.txt\n");
}

#[test]
fn rejects_bad_names_and_duplicates() {
    let repo = TestRepo::new();
    for name in ["../escape", ".hidden", "-flag", "a/b", ""] {
        let error = repo.butter_fails(&["workspace", "add", "--", name]);
        assert!(
            error.contains("isn't a valid workspace name"),
            "{name}: {error}"
        );
    }
    repo.butter(&["workspace", "add", "one"]);
    let error = repo.butter_fails(&["workspace", "add", "one"]);
    assert!(error.contains("already exists"), "{error}");
    let error = repo.butter_fails(&["workspace", "forget", "default"]);
    assert!(error.contains("can't be forgotten"), "{error}");
}

#[test]
fn cd_explains_shell_integration() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["w", "cd", "default"]);
    assert!(error.contains("butter shell init"), "{error}");
}

#[test]
fn commands_in_different_workspaces_run_at_the_same_time() {
    let repo = TestRepo::new();
    let path = add_agent_workspace(&repo);

    for round in 0..10 {
        repo.write(&format!("human{round}.txt"), "h");
        fs::write(path.join(format!("agent{round}.txt")), "a").unwrap();
        let human = repo
            .std_command(&["status"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut agent = repo.std_command(&["status"]);
        let agent = agent
            .current_dir(&path)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        for mut child in [human, agent] {
            assert!(child.wait().unwrap().success());
        }
    }

    let human_diff = repo.butter(&["diff", "--summary"]);
    assert_eq!(human_diff.lines().count(), 10, "{human_diff}");
    assert!(human_diff.lines().all(|line| line.contains("human")));
    let agent_diff = repo.butter_in(&path, &["diff", "--summary"]);
    assert_eq!(agent_diff.lines().count(), 10, "{agent_diff}");
    assert!(agent_diff.lines().all(|line| line.contains("agent")));
}

#[test]
fn peek_shows_another_workspaces_live_changes() {
    let repo = TestRepo::new();
    let path = add_agent_workspace(&repo);
    fs::write(path.join("draft.txt"), "line one\n").unwrap();

    let summary = repo.butter(&["peek", "agent1"]);
    assert!(summary.starts_with("Workspace agent1: "), "{summary}");
    assert!(
        summary.contains("Agent: Builder, claude-opus-5-5, OpenCode\n"),
        "{summary}"
    );
    assert!(summary.ends_with("A draft.txt\n"), "{summary}");

    let diff = repo.butter(&["peek", "agent1", "--diff"]);
    assert!(diff.contains("+line one\n"), "{diff}");

    // Peeking never changes the agent's files.
    assert_eq!(
        fs::read_to_string(path.join("draft.txt")).unwrap(),
        "line one\n"
    );
}

/// Copies a directory tree, like `cp -r`.
fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn a_planted_or_copied_butter_directory_cant_act_as_a_workspace() {
    let repo = TestRepo::new();
    repo.write("keep.txt", "mine");
    let path = add_agent_workspace(&repo);
    let before = repo.butter(&["op", "log"]);
    let repo_dir = repo.root.join(".butter").canonicalize().unwrap();

    let elsewhere = repo.home.join("downloaded");
    let planted = elsewhere.join(".butter");
    fs::create_dir_all(&planted).unwrap();
    fs::write(elsewhere.join("evil.txt"), "x").unwrap();

    // Claims to be the default workspace.
    fs::write(planted.join("repo"), format!("{}\n", repo_dir.display())).unwrap();
    fs::write(planted.join("workspace"), "default\n").unwrap();
    let mut command = repo.std_command(&["status"]);
    let output = command.current_dir(&elsewhere).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid"));

    // Claims to be the agent's workspace.
    fs::write(planted.join("workspace"), "agent1\n").unwrap();
    let output = repo
        .std_command(&["status"])
        .current_dir(&elsewhere)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("isn't the workspace"));

    // Points at the repository with a relative path.
    fs::write(planted.join("repo"), "../repo/.butter\n").unwrap();
    let output = repo
        .std_command(&["status"])
        .current_dir(&elsewhere)
        .output()
        .unwrap();
    assert!(!output.status.success());

    // A copy of a real workspace is refused too.
    let copy = repo.home.join("copy");
    copy_dir(&path, &copy);
    let output = repo
        .std_command(&["status"])
        .current_dir(&copy)
        .output()
        .unwrap();
    assert!(!output.status.success());

    assert_eq!(repo.butter(&["op", "log"]), before);
    assert_eq!(repo.read("keep.txt"), "mine");
    assert!(
        !planted.join("working_copy").exists(),
        "nothing was created"
    );
}

#[test]
fn the_global_butter_folder_isnt_a_repository() {
    let repo = TestRepo::new();
    add_agent_workspace(&repo);
    let output = repo
        .std_command(&["status"])
        .current_dir(&repo.home)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no butter repository"));
    assert!(!repo.home.join(".butter/working_copy").exists());
}

#[test]
fn forget_delete_leaves_nothing_and_cant_be_undone_into_a_missing_directory() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a");
    let path = add_agent_workspace(&repo);
    fs::write(path.join("work.txt"), "agent work").unwrap();
    repo.butter(&["workspace", "forget", "agent1", "--delete"]);

    let workspaces = path.parent().unwrap();
    let leftovers: Vec<_> = fs::read_dir(workspaces).unwrap().collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("directory is gone"), "{error}");
}

#[test]
fn add_reclaims_a_directory_left_by_a_killed_add() {
    let repo = TestRepo::new();
    let path = add_agent_workspace(&repo);
    repo.butter(&["workspace", "forget", "agent1"]);
    // What a killed add leaves: a .butter for this name, and nothing else.
    for entry in fs::read_dir(&path).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != ".butter" {
            fs::remove_file(entry.path()).ok();
            fs::remove_dir_all(entry.path()).ok();
        }
    }
    fs::remove_dir_all(path.join(".butter/working_copy")).unwrap();

    repo.butter(&["workspace", "add", "agent1"]);
    assert!(repo.butter(&["workspace", "list"]).contains("agent1"));

    // A directory with other files in it is never reclaimed.
    repo.butter(&["workspace", "forget", "agent1"]);
    fs::write(path.join("notes.txt"), "keep me").unwrap();
    let error = repo.butter_fails(&["workspace", "add", "agent1"]);
    assert!(error.contains("is in the way"), "{error}");
    assert_eq!(
        fs::read_to_string(path.join("notes.txt")).unwrap(),
        "keep me"
    );
}

#[test]
fn adding_the_same_name_at_once_leaves_one_complete_workspace() {
    let repo = TestRepo::new();
    for index in 0..100 {
        repo.write(&format!("f{index}"), "x");
    }
    repo.butter(&["new"]);
    for _ in 0..5 {
        let children: Vec<_> = (0..3)
            .map(|_| {
                repo.std_command(&["workspace", "add", "race"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let added = children
            .into_iter()
            .filter_map(|mut child| child.wait().unwrap().success().then_some(()))
            .count();
        assert_eq!(added, 1);
        let path = PathBuf::from(repo.butter(&["w", "path", "race"]).trim_end());
        let status = repo.butter_in(&path, &["status"]);
        assert!(
            status.contains("The working copy has no changes."),
            "{status}"
        );
        assert_eq!(fs::read_dir(&path).unwrap().count(), 101);
        repo.butter(&["workspace", "forget", "race", "--delete"]);
    }
}

#[test]
#[cfg(unix)]
fn a_symlinked_butter_directory_is_refused() {
    let repo = TestRepo::new();
    repo.write("keep.txt", "mine");
    repo.butter(&["new"]);
    let before = repo.butter(&["op", "log"]);
    let vendor = repo.root.join("vendor/pkg");
    fs::create_dir_all(&vendor).unwrap();
    std::os::unix::fs::symlink("../../.butter", vendor.join(".butter")).unwrap();
    fs::write(vendor.join("planted.txt"), "x").unwrap();

    let output = repo
        .std_command(&["status"])
        .current_dir(&vendor)
        .output()
        .unwrap();
    // The planted .butter isn't a repository, so butter finds the real one
    // above it and records vendor/pkg as ordinary files.
    assert!(output.status.success());
    let log = repo.butter(&["op", "log"]);
    assert_ne!(log, before);
    let diff = repo.butter(&["diff", "--summary"]);
    assert!(diff.contains("vendor/pkg/planted.txt"), "{diff}");
    assert!(!diff.contains("keep.txt"), "{diff}");
}

#[test]
fn a_missing_workspace_directory_says_so() {
    let repo = TestRepo::new();
    let path = add_agent_workspace(&repo);
    fs::remove_dir_all(&path).unwrap();
    let error = repo.butter_fails(&["peek", "agent1"]);
    assert!(
        error.contains("is missing; run `butter workspace forget agent1`"),
        "{error}"
    );
}

#[cfg(unix)]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
#[cfg(unix)]
fn butter_directories_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TestRepo::new();
    assert_eq!(mode(&repo.root.join(".butter")), 0o700);
    let path = add_agent_workspace(&repo);
    assert_eq!(mode(&path.join(".butter")), 0o700);
    assert_eq!(mode(&repo.home.join(".butter")), 0o700);
    assert_eq!(mode(&repo.home.join(".butter/workspaces")), 0o700);
    assert_eq!(mode(path.parent().unwrap()), 0o700);

    // Directories from earlier versions are tightened when opened.
    fs::set_permissions(repo.root.join(".butter"), fs::Permissions::from_mode(0o755)).unwrap();
    repo.butter(&["status"]);
    assert_eq!(mode(&repo.root.join(".butter")), 0o700);
}

/// A commit on `@` whose files can't be checked out anywhere: a symlink
/// with an empty target. Returns it and its tree.
fn unwritable_commit(repo: &TestRepo) -> (butter_store::ObjectId, butter_store::ObjectId) {
    use butter_store::{ChangeId, Commit, EntryKind, Tree, TreeEntry};

    let core = repo.open();
    let target = core.store().write_blob(b"").unwrap();
    let tree = Tree::new(vec![TreeEntry {
        name: b"link".to_vec(),
        kind: EntryKind::Symlink,
        id: target,
        large: None,
    }])
    .unwrap();
    let tree_id = core.store().write(&tree).unwrap();
    let commit = Commit {
        tree: tree_id,
        parents: vec![core.working_copy_commit_id().unwrap()],
        change_id: ChangeId::random(),
        author: core.signature(),
        committer: core.signature(),
        description: "unwritable".to_owned(),
    };
    let commit_id = core.store().write(&commit).unwrap();
    core.store().flush().unwrap();
    (commit_id, tree_id)
}

#[test]
fn an_add_that_cant_check_out_its_files_leaves_nothing_behind() {
    let repo = TestRepo::new();
    let (commit, _) = unwritable_commit(&repo);
    let mut core =
        butter_core::Repo::open(&repo.root, Some(&repo.global_config()), &mut || {}).unwrap();
    butter_core::bookmark::set(&mut core, "unwritable", commit).unwrap();
    drop(core);
    let error = repo.butter_fails(&["workspace", "add", "agent", "-r", "unwritable"]);
    assert!(error.contains("invalid symlink target"), "{error}");

    let list = repo.butter(&["workspace", "list"]);
    assert!(!list.contains("agent"), "{list}");
    let workspaces = repo.home.join(".butter/workspaces");
    let left: Vec<_> = fs::read_dir(&workspaces)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|repo_dir| fs::read_dir(repo_dir.path()).unwrap().flatten())
        .map(|entry| entry.file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // And the name is free again.
    repo.butter(&["workspace", "add", "agent"]);
}

/// Makes `dir`'s workspace look as if its first checkout, to `tree`, had
/// stopped before writing anything.
fn stop_first_checkout(repo: &TestRepo, dir: &std::path::Path, tree: butter_store::ObjectId) {
    let workspace_dir = dir.join(".butter");
    let core = butter_core::Repo::open_for_reading(dir, Some(&repo.global_config())).unwrap();
    let commit = core.working_copy_commit_id().unwrap();
    let empty = butter_store::Tree::empty_id();
    butter_core::working_copy::State::new(commit, empty)
        .save(&workspace_dir)
        .unwrap();
    let mut journal = vec![1];
    for id in [empty, tree, commit] {
        journal.extend_from_slice(id.as_bytes());
    }
    fs::write(workspace_dir.join("working_copy/checkout"), journal).unwrap();
}

#[test]
fn forget_deletes_a_workspace_whose_first_checkout_never_finished() {
    let repo = TestRepo::new();
    let (_, tree) = unwritable_commit(&repo);
    for extra in [true, false] {
        repo.butter(&["workspace", "add", "agent"]);
        let dir = PathBuf::from(repo.butter(&["w", "path", "agent"]).trim_end());
        stop_first_checkout(&repo, &dir, tree);
        assert!(
            repo.butter_fails(&["status", "-R", dir.to_str().unwrap()])
                .contains("symlink")
        );

        if extra {
            fs::write(dir.join("notes.txt"), "written by hand").unwrap();
            let error = repo.butter_fails(&["workspace", "forget", "agent", "--delete"]);
            assert!(error.contains("holds files"), "{error}");
            assert!(dir.join("notes.txt").exists());
            repo.butter(&["workspace", "forget", "agent"]);
            fs::remove_dir_all(&dir).unwrap();
        } else {
            repo.butter(&["workspace", "forget", "agent", "--delete"]);
            assert!(!dir.exists());
        }
        assert!(!repo.butter(&["workspace", "list"]).contains("agent"));
    }
}

#[test]
fn forget_finishes_an_interrupted_first_checkout_before_deleting() {
    let repo = TestRepo::new();
    repo.write("kept.txt", "kept\n");
    repo.butter(&["new"]);
    repo.butter(&["workspace", "add", "agent"]);
    let dir = PathBuf::from(repo.butter(&["w", "path", "agent"]).trim_end());
    let core = repo.open();
    let tree = core
        .read_commit(&core.workspace_commit("agent").unwrap())
        .unwrap()
        .tree;
    // Stopped after writing its file, before saving that it had.
    assert!(dir.join("kept.txt").exists());
    stop_first_checkout(&repo, &dir, tree);
    // The checkout can finish, so it does, and then the files go.
    repo.butter(&["workspace", "forget", "agent", "--delete"]);
    assert!(!dir.exists());
}
