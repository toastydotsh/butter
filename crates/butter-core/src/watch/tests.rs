use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::*;
use crate::repo::REPO_DIR;

/// A workspace root with its `.butter` directory, and a watcher on it.
struct Watched {
    _dir: tempfile::TempDir,
    root: PathBuf,
    watcher: Option<JoinHandle<crate::Result<()>>>,
}

impl Watched {
    fn start(settle: Option<(Duration, Arc<AtomicUsize>)>) -> Watched {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join(REPO_DIR)).unwrap();
        let watcher = spawn(&root, settle);
        let watched = Watched {
            _dir: dir,
            root,
            watcher: Some(watcher),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while status(&watched.workspace_dir()).is_none() {
            assert!(Instant::now() < deadline, "the watcher started");
            thread::sleep(Duration::from_millis(10));
        }
        watched
    }

    fn workspace_dir(&self) -> PathBuf {
        self.root.join(REPO_DIR)
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn query(&self, since: Option<&Token>) -> Answer {
        query(&self.workspace_dir(), since).expect("the watcher answers")
    }

    /// The paths that changed since `since`, sorted, and the next token.
    fn changes(&self, since: &Token) -> (Vec<String>, Token) {
        match self.query(Some(since)) {
            Answer::Changes { token, paths } => {
                let mut paths: Vec<String> = paths
                    .into_iter()
                    .map(|path| String::from_utf8(path).unwrap())
                    .collect();
                paths.sort();
                (paths, token)
            }
            Answer::Rescan { .. } => panic!("the watcher asked for a rescan"),
        }
    }

    fn stop(mut self) {
        assert!(stop(&self.workspace_dir()));
        self.watcher.take().unwrap().join().unwrap().unwrap();
    }
}

fn spawn(
    root: &Path,
    settle: Option<(Duration, Arc<AtomicUsize>)>,
) -> JoinHandle<crate::Result<()>> {
    let root = root.to_owned();
    thread::spawn(move || {
        let (settle, on_settled) = match settle {
            Some((settle, count)) => {
                let on_settled: Box<dyn FnMut() -> bool> = Box::new(move || {
                    count.fetch_add(1, Ordering::SeqCst);
                    true
                });
                (settle, Some(on_settled))
            }
            None => (Duration::from_secs(3600), None),
        };
        serve(Options {
            root,
            idle: Duration::from_secs(600),
            settle,
            settle_at_most: settle * 20,
            on_settled,
        })
    })
}

#[test]
fn the_watcher_lists_what_changed_since_a_token() {
    let watched = Watched::start(None);
    let Answer::Rescan { token } = watched.query(None) else {
        panic!("a question without a token gets a rescan");
    };
    // Asked right after writing: the cookie makes sure it's in the answer.
    watched.write("a.txt", "a");
    watched.write("dir/b.txt", "b");
    // Files written into a new directory before the watcher watches it may
    // not be listed, but the directory is, and a scan covers what's in it.
    let (paths, token) = watched.changes(&token);
    assert!(paths.contains(&"a.txt".to_owned()), "{paths:?}");
    assert!(paths.contains(&"dir".to_owned()), "{paths:?}");

    let (paths, token) = watched.changes(&token);
    assert!(paths.is_empty(), "{paths:?}");
    fs::remove_file(watched.root.join("a.txt")).unwrap();
    let (paths, _) = watched.changes(&token);
    assert_eq!(paths, ["a.txt"]);
    watched.stop();
}

#[test]
fn a_token_the_watcher_cant_answer_for_gets_a_rescan() {
    let watched = Watched::start(None);
    let Answer::Rescan { token } = watched.query(None) else {
        panic!("a question without a token gets a rescan");
    };
    let other = Token {
        watcher: "another".to_owned(),
        seq: token.seq,
    };
    assert!(matches!(watched.query(Some(&other)), Answer::Rescan { .. }));
    let ahead = Token {
        seq: token.seq + 100,
        ..token.clone()
    };
    assert!(matches!(watched.query(Some(&ahead)), Answer::Rescan { .. }));

    // A token answered for still works until a newer one is used.
    watched.write("a.txt", "a");
    let (_, newer) = watched.changes(&token);
    assert!(matches!(
        watched.query(Some(&token)),
        Answer::Changes { .. }
    ));
    watched.changes(&newer);
    assert!(matches!(watched.query(Some(&token)), Answer::Rescan { .. }));
    watched.stop();
}

#[test]
fn changes_inside_butter_git_and_jj_directories_arent_listed() {
    let watched = Watched::start(None);
    let token = watched.query(None).token().clone();
    fs::create_dir_all(watched.root.join("sub/.butter")).unwrap();
    let token = watched.changes(&token).1;
    watched.write(".butter/store/object", "x");
    watched.write("sub/.butter/file", "nested ones too");
    let (paths, _) = watched.changes(&token);
    assert!(paths.is_empty(), "{paths:?}");
    watched.stop();
}

#[test]
fn a_stopped_watcher_is_gone_once_stop_returns() {
    let watched = Watched::start(None);
    assert!(stop(&watched.workspace_dir()));
    assert_eq!(status(&watched.workspace_dir()), None);
    // Its lock is free too, so a new watcher can start right away.
    let second = spawn(&watched.root, None);
    wait_for_watcher(&watched.root);
    let mut watched = watched;
    watched.watcher.take().unwrap().join().unwrap().unwrap();
    assert!(stop(&watched.workspace_dir()));
    second.join().unwrap().unwrap();
}

#[test]
fn only_one_watcher_watches_a_workspace() {
    let watched = Watched::start(None);
    let second = spawn(&watched.root, None);
    second.join().unwrap().unwrap();
    assert!(status(&watched.workspace_dir()).is_some());
    watched.stop();
}

#[test]
fn the_watcher_runs_its_hook_once_changes_pause() {
    let count = Arc::new(AtomicUsize::new(0));
    let watched = Watched::start(Some((Duration::from_millis(200), Arc::clone(&count))));
    watched.write("a.txt", "a");
    watched.write("b.txt", "b");
    let deadline = Instant::now() + Duration::from_secs(10);
    while count.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "the hook ran");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(600));
    assert_eq!(count.load(Ordering::SeqCst), 1, "once for both writes");
    watched.stop();
}

#[test]
fn the_watcher_exits_when_its_workspace_is_removed() {
    let mut watched = Watched::start(None);
    fs::remove_dir_all(watched.workspace_dir()).unwrap();
    watched.watcher.take().unwrap().join().unwrap().unwrap();
}

/// Waits until `root`'s watcher answers.
fn wait_for_watcher(root: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while status(&root.join(REPO_DIR)).is_none() {
        assert!(Instant::now() < deadline, "the watcher started");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The tree a full scan from nothing finds.
fn fully_scanned(repo: &Repo) -> butter_store::ObjectId {
    let empty =
        crate::working_copy::State::new(butter_store::ObjectId::ROOT, butter_store::ObjectId::ROOT);
    crate::working_copy::scan::scan(
        repo.store(),
        repo.root(),
        &crate::large::Policy::none(),
        empty,
        false,
    )
    .unwrap()
    .tree_id
}

#[test]
fn snapshots_with_a_watcher_record_what_full_scans_would() {
    use crate::working_copy::snapshot;

    let dir = tempfile::tempdir().unwrap();
    let mut repo = Repo::init(dir.path(), None).unwrap();
    let root = repo.root().to_owned();
    let watcher = spawn(&root, None);
    wait_for_watcher(&root);
    let tree = |repo: &Repo| {
        repo.read_commit(&repo.working_copy_commit_id().unwrap())
            .unwrap()
            .tree
    };
    let write = |path: &str, contents: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    };

    write("keep.txt", "keep");
    assert!(snapshot(&mut repo).unwrap().watched);
    assert!(crate::working_copy::load_watch_token(repo.workspace_dir()).is_some());

    write("a.txt", "a");
    write("new/deep/b.txt", "b");
    write("old/c.txt", "c");
    assert!(snapshot(&mut repo).unwrap().watched);
    assert_eq!(tree(&repo), fully_scanned(&repo));

    write("a.txt", "a, edited");
    fs::remove_file(root.join("keep.txt")).unwrap();
    fs::rename(root.join("old"), root.join("renamed")).unwrap();
    write("new/deep/d.txt", "d");
    write(".gitignore", "*.log\n");
    write("x.log", "ignored");
    snapshot(&mut repo).unwrap();
    assert_eq!(tree(&repo), fully_scanned(&repo));
    let flat = crate::tree::flatten(repo.store(), &tree(&repo)).unwrap();
    let paths: Vec<&[u8]> = flat.keys().map(Vec::as_slice).collect();
    assert_eq!(
        paths,
        [
            b".gitignore".as_slice(),
            b"a.txt",
            b"new/deep/b.txt",
            b"new/deep/d.txt",
            b"renamed/c.txt"
        ]
    );

    assert!(stop(repo.workspace_dir()));
    watcher.join().unwrap().unwrap();
}

#[test]
fn edits_found_once_changes_pause_are_recorded_as_the_workspace_agents() {
    use butter_store::{Actor, Agent, EventKind};

    let dir = tempfile::tempdir().unwrap();
    let mut repo = Repo::init(dir.path(), None).unwrap();
    let agent = Agent {
        name: "Docs bot".to_owned(),
        model: "model".to_owned(),
        harness: "harness".to_owned(),
        session: "session".to_owned(),
    };
    let workspace = repo.workspace_name().to_owned();
    repo.transact("give the workspace an agent", None, |view| {
        view.workspaces.get_mut(&workspace).unwrap().agent = Some(agent.clone());
        Ok(())
    })
    .unwrap();
    let root = repo.root().to_owned();
    let change = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap()
        .change_id;
    // The watcher snapshots only when no command is using the workspace.
    drop(repo);

    let settled_root = root.clone();
    let watcher = thread::spawn(move || {
        serve(Options {
            root: settled_root.clone(),
            idle: Duration::from_secs(600),
            settle: Duration::from_millis(200),
            settle_at_most: Duration::from_secs(5),
            on_settled: Some(Box::new(move || snapshot_settled(&settled_root, None))),
        })
    });
    wait_for_watcher(&root);
    fs::write(root.join("notes.txt"), "written without a hook").unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let edit = loop {
        let repo = Repo::open_for_reading(&root, None).unwrap();
        let events = crate::timeline::events(&repo, &change).unwrap();
        if let Some(edit) = events
            .into_iter()
            .find(|event| matches!(event.kind, EventKind::Edit { .. }))
        {
            break edit;
        }
        assert!(Instant::now() < deadline, "the watcher recorded the edit");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(edit.actor, Actor::Agent(agent));

    assert!(stop(&root.join(REPO_DIR)));
    watcher.join().unwrap().unwrap();
}

#[test]
fn a_workspace_too_deep_for_a_socket_path_still_gets_a_watcher() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path())
        .unwrap()
        .join("a-directory-name-long-enough".repeat(4));
    fs::create_dir_all(root.join(REPO_DIR)).unwrap();
    let in_place = watch_dir(&root.join(REPO_DIR)).join("sock");
    assert!(in_place.as_os_str().len() > MAX_SOCKET_PATH);
    let watcher = spawn(&root, None);
    wait_for_watcher(&root);
    if cfg!(target_os = "linux") {
        assert!(in_place.exists(), "the socket is in the workspace");
    }
    assert!(stop(&root.join(REPO_DIR)));
    watcher.join().unwrap().unwrap();
    assert!(!in_place.exists(), "the watcher removed its socket");
}

#[test]
fn reads_and_links_out_of_the_workspace_arent_changes() {
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(outside.path().join("sub")).unwrap();
    let watched = Watched::start(None);
    watched.write("a.txt", "a");
    std::os::unix::fs::symlink(outside.path(), watched.root.join("link")).unwrap();
    let token = watched.changes(&watched.query(None).token().clone()).1;

    let _ = fs::read(watched.root.join("a.txt")).unwrap();
    let _ = fs::read_dir(&watched.root).unwrap().count();
    fs::write(outside.path().join("sub/b.txt"), "b").unwrap();
    fs::create_dir_all(watched.root.join("dir/.git")).unwrap();
    let token = watched.changes(&token).1;
    fs::write(watched.root.join("dir/.git/index"), "x").unwrap();
    let (paths, _) = watched.changes(&token);
    assert!(paths.is_empty(), "{paths:?}");
    watched.stop();
}

#[test]
fn a_planted_symlink_never_redirects_the_watchers_files() {
    use crate::working_copy::snapshot;

    let dir = tempfile::tempdir().unwrap();
    let victim = dir.path().join("victim");
    fs::write(&victim, "precious").unwrap();
    let root = dir.path().join("repo");
    fs::create_dir(&root).unwrap();
    let mut repo = Repo::init(&root, None).unwrap();
    let root = repo.root().to_owned();
    let watcher = spawn(&root, None);
    wait_for_watcher(&root);
    let token_path = repo.workspace_dir().join("working_copy/watch_token");
    let _ = fs::remove_file(&token_path);
    std::os::unix::fs::symlink(&victim, &token_path).unwrap();
    snapshot(&mut repo).unwrap();
    assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
    assert!(!fs::symlink_metadata(&token_path).unwrap().is_symlink());
    assert!(stop(repo.workspace_dir()));
    watcher.join().unwrap().unwrap();
}

#[test]
fn the_watcher_leaves_recording_edits_to_active_hooks() {
    use butter_store::EventKind;

    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::init(dir.path(), None).unwrap();
    let root = repo.root().to_owned();
    let change = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap()
        .change_id;
    note_hook(repo.workspace_dir());
    drop(repo);
    fs::write(root.join("a.txt"), "a").unwrap();
    assert!(snapshot_settled(&root, None));
    let repo = Repo::open_for_reading(&root, None).unwrap();
    let events = crate::timeline::events(&repo, &change).unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::Edit { .. }))
    );
}

// Only a watch per directory can fail on an unreadable one, as on Linux;
// FSEvents watches the whole tree with one stream.
#[cfg(target_os = "linux")]
#[test]
fn an_unreadable_directory_is_listed_in_every_answer_instead_of_stopping_the_watcher() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir(root.join(REPO_DIR)).unwrap();
    let locked = root.join("vol/data");
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Root can read anything, so there's nothing to test.
    if fs::read_dir(&locked).is_ok() {
        return;
    }
    let watcher = spawn(&root, None);
    wait_for_watcher(&root);
    let token = query(&root.join(REPO_DIR), None).unwrap().token().clone();
    fs::write(root.join("a.txt"), "a").unwrap();
    let Some(Answer::Changes { paths, token }) = query(&root.join(REPO_DIR), Some(&token)) else {
        panic!("the watcher kept answering");
    };
    assert!(paths.contains(&b"vol/data".to_vec()), "{paths:?}");
    assert!(paths.contains(&b"a.txt".to_vec()), "{paths:?}");
    let Some(Answer::Changes { paths, .. }) = query(&root.join(REPO_DIR), Some(&token)) else {
        panic!("the watcher kept answering");
    };
    assert_eq!(paths, [b"vol/data".to_vec()]);
    assert!(stop(&root.join(REPO_DIR)));
    watcher.join().unwrap().unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_watcher_that_starts_clears_earlier_failures() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let workspace_dir = root.join(REPO_DIR);
    fs::create_dir(&workspace_dir).unwrap();
    mark(&workspace_dir, UNRESPONSIVE, "");
    record_failure(&workspace_dir, "earlier");
    assert!(held_off(&workspace_dir, Duration::from_secs(3600)));
    let watcher = spawn(&root, None);
    let deadline = Instant::now() + Duration::from_secs(10);
    while held_off(&workspace_dir, Duration::from_secs(3600)) {
        assert!(Instant::now() < deadline, "the markers were cleared");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(query(&workspace_dir, None).is_some());
    assert!(stop(&workspace_dir));
    watcher.join().unwrap().unwrap();
}

/// A watched workspace with `files` written before the watcher starts.
#[cfg(target_os = "linux")]
fn watched_with(files: &[(&str, &str)]) -> Watched {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir(root.join(REPO_DIR)).unwrap();
    for (path, contents) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    let watcher = spawn(&root, None);
    let watched = Watched {
        _dir: dir,
        root,
        watcher: Some(watcher),
    };
    wait_for_watcher(&watched.root);
    watched
}

#[cfg(target_os = "linux")]
impl Watched {
    /// Every change so far, and the token after them.
    fn settle(&self, token: &Token) -> Token {
        self.changes(token).1
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ignored_directories_report_nothing_even_ones_made_later() {
    let watched = watched_with(&[(".gitignore", "target*/\n"), ("target/deep/old", "x")]);
    let token = watched.settle(&watched.query(None).token().clone());
    watched.write("target/deep/new", "x");
    watched.write("target/y", "y");
    let (paths, token) = watched.changes(&token);
    assert!(paths.is_empty(), "{paths:?}");

    fs::create_dir_all(watched.root.join("target2/sub")).unwrap();
    let token = watched.settle(&token);
    watched.write("target2/sub/z", "z");
    let (paths, _) = watched.changes(&token);
    assert!(paths.is_empty(), "{paths:?}");
    watched.stop();
}

#[cfg(target_os = "linux")]
#[test]
fn new_directories_are_watched_all_the_way_down() {
    let watched = watched_with(&[("src/main.rs", "fn main() {}")]);
    let token = watched.settle(&watched.query(None).token().clone());
    fs::create_dir_all(watched.root.join("src/new/deep")).unwrap();
    let (paths, token) = watched.changes(&token);
    assert!(paths.contains(&"src/new".to_owned()), "{paths:?}");
    watched.write("src/new/deep/f", "f");
    let (paths, _) = watched.changes(&token);
    assert_eq!(paths, ["src/new/deep/f"]);
    watched.stop();
}

#[cfg(target_os = "linux")]
#[test]
fn changing_an_ignore_rule_changes_what_is_watched() {
    let watched = watched_with(&[(".gitignore", "logs/\n"), ("logs/a", "a"), ("src/b", "b")]);
    let token = watched.settle(&watched.query(None).token().clone());
    watched.write("logs/a", "a2");
    let (paths, token) = watched.changes(&token);
    assert!(paths.is_empty(), "{paths:?}");

    // No longer ignored: watched now.
    watched.write(".gitignore", "src/\n");
    let token = watched.settle(&token);
    watched.write("logs/c", "c");
    watched.write("src/b", "b2");
    let (paths, _) = watched.changes(&token);
    assert_eq!(paths, ["logs/c"]);
    watched.stop();
}

#[cfg(target_os = "linux")]
#[test]
fn a_renamed_directory_reports_changes_under_its_new_name() {
    let watched = watched_with(&[("a/b/file", "x")]);
    let token = watched.settle(&watched.query(None).token().clone());
    fs::rename(watched.root.join("a"), watched.root.join("c")).unwrap();
    let token = watched.settle(&token);
    watched.write("c/b/file", "y");
    let (paths, _) = watched.changes(&token);
    assert_eq!(paths, ["c/b/file"]);
    watched.stop();
}

#[cfg(target_os = "linux")]
#[test]
fn a_tracked_file_an_ignore_rule_covers_is_still_watched() {
    use crate::working_copy::snapshot;

    let dir = tempfile::tempdir().unwrap();
    let mut repo = Repo::init(dir.path(), None).unwrap();
    let root = repo.root().to_owned();
    fs::create_dir_all(root.join("vendor/lib")).unwrap();
    fs::write(root.join("vendor/lib/keep.txt"), "tracked").unwrap();
    snapshot(&mut repo).unwrap();
    fs::write(root.join(".gitignore"), "vendor/\n").unwrap();
    snapshot(&mut repo).unwrap();
    drop(repo);

    let watcher = spawn(&root, None);
    wait_for_watcher(&root);
    let workspace_dir = root.join(REPO_DIR);
    let token = query(&workspace_dir, None).unwrap().token().clone();
    fs::write(root.join("vendor/lib/keep.txt"), "tracked, edited").unwrap();
    fs::write(root.join("vendor/lib/untracked.txt"), "ignored").unwrap();
    let Some(Answer::Changes { mut paths, .. }) = query(&workspace_dir, Some(&token)) else {
        panic!("the watcher answered with changes");
    };
    paths.sort();
    // The directory is watched for the tracked file; the untracked one is
    // listed too, and a scan leaves it out as ignored.
    assert!(
        paths.contains(&b"vendor/lib/keep.txt".to_vec()),
        "{paths:?}"
    );
    assert!(stop(&workspace_dir));
    watcher.join().unwrap().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn butters_own_files_changing_doesnt_count() {
    let watched = watched_with(&[("a.txt", "a")]);
    let token = watched.settle(&watched.query(None).token().clone());
    watched.write(".butter/working_copy/state", "x");
    watched.write(".butter/store/object", "x");
    let (paths, _) = watched.changes(&token);
    assert!(paths.is_empty(), "{paths:?}");
    watched.stop();
}

#[cfg(target_os = "linux")]
mod per_directory {
    use super::*;

    #[test]
    fn a_directory_removed_and_made_again_is_watched_again() {
        let watched = watched_with(&[("a/f", "x")]);
        let token = watched.settle(&watched.query(None).token().clone());
        fs::remove_dir_all(watched.root.join("a")).unwrap();
        let token = watched.settle(&token);
        fs::create_dir(watched.root.join("a")).unwrap();
        let token = watched.settle(&token);
        watched.write("a/g", "g");
        let (paths, _) = watched.changes(&token);
        assert_eq!(paths, ["a/g"]);
        watched.stop();
    }

    #[test]
    fn a_directory_renamed_and_its_old_name_reused_are_both_watched() {
        let watched = watched_with(&[("a/f", "x")]);
        let token = watched.settle(&watched.query(None).token().clone());
        fs::rename(watched.root.join("a"), watched.root.join("b")).unwrap();
        fs::create_dir(watched.root.join("a")).unwrap();
        let token = watched.settle(&token);
        watched.write("a/g", "g");
        watched.write("b/h", "h");
        let (paths, _) = watched.changes(&token);
        assert_eq!(paths, ["a/g", "b/h"]);
        watched.stop();
    }

    #[test]
    fn swapped_directories_are_both_watched() {
        let watched = watched_with(&[("a/f", "x"), ("b/f", "x")]);
        let token = watched.settle(&watched.query(None).token().clone());
        fs::rename(watched.root.join("a"), watched.root.join("t")).unwrap();
        fs::rename(watched.root.join("b"), watched.root.join("a")).unwrap();
        fs::rename(watched.root.join("t"), watched.root.join("b")).unwrap();
        let token = watched.settle(&token);
        watched.write("a/g", "g");
        watched.write("b/h", "h");
        let (paths, _) = watched.changes(&token);
        assert_eq!(paths, ["a/g", "b/h"]);
        watched.stop();
    }

    /// Trees made fast, as by tar or cp -r: every directory ends up watched.
    #[test]
    fn trees_made_fast_are_watched_all_the_way_down() {
        let watched = watched_with(&[("src/f", "x")]);
        let mut token = watched.settle(&watched.query(None).token().clone());
        let mut missed = Vec::new();
        for round in 0..30 {
            let mut dirs = Vec::new();
            for wide in 0..8 {
                let mut path = format!("r{round}/w{wide}");
                for deep in 0..12 {
                    path.push_str(&format!("/d{deep}"));
                    dirs.push(path.clone());
                }
                fs::create_dir_all(watched.root.join(&path)).unwrap();
            }
            thread::sleep(Duration::from_millis(300));
            token = watched.settle(&token);
            for dir in &dirs {
                fs::write(watched.root.join(dir).join("file"), "x").unwrap();
            }
            let (paths, next) = watched.changes(&token);
            token = next;
            for dir in &dirs {
                let file = format!("{dir}/file");
                let covered = paths
                    .iter()
                    .any(|path| *path == file || file.starts_with(&format!("{path}/")));
                if !covered {
                    missed.push(dir.clone());
                }
            }
        }
        assert!(
            missed.is_empty(),
            "{} missed, e.g. {:?}",
            missed.len(),
            &missed[..missed.len().min(5)]
        );
        watched.stop();
    }

    #[test]
    fn an_ignored_directory_with_a_tracked_file_made_again_is_watched() {
        use crate::working_copy::snapshot;
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        fs::create_dir_all(root.join("vendor/lib")).unwrap();
        fs::write(root.join("vendor/lib/keep.txt"), "tracked").unwrap();
        snapshot(&mut repo).unwrap();
        fs::write(root.join(".gitignore"), "vendor/\n").unwrap();
        snapshot(&mut repo).unwrap();
        drop(repo);
        let watcher = spawn(&root, None);
        wait_for_watcher(&root);
        let workspace_dir = root.join(REPO_DIR);
        let token = query(&workspace_dir, None).unwrap().token().clone();
        fs::remove_dir_all(root.join("vendor/lib")).unwrap();
        fs::create_dir(root.join("vendor/lib")).unwrap();
        fs::write(root.join("vendor/lib/keep.txt"), "v1").unwrap();
        let Some(Answer::Changes { token, .. }) = query(&workspace_dir, Some(&token)) else {
            panic!("changes");
        };
        fs::write(root.join("vendor/lib/keep.txt"), "v2").unwrap();
        let Some(Answer::Changes { paths, .. }) = query(&workspace_dir, Some(&token)) else {
            panic!("changes");
        };
        let ok = paths.contains(&b"vendor/lib/keep.txt".to_vec());
        assert!(stop(&workspace_dir));
        watcher.join().unwrap().unwrap();
        assert!(ok, "{paths:?}");
    }

    /// A tracked file's directory replaced by a symlink out of the workspace.
    #[test]
    fn a_symlink_on_the_way_to_a_tracked_file_isnt_followed_out() {
        use crate::working_copy::snapshot;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(outside.path().join("secret")).unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        fs::create_dir_all(root.join("x/secret")).unwrap();
        fs::write(root.join("x/secret/f"), "tracked").unwrap();
        snapshot(&mut repo).unwrap();
        drop(repo);
        fs::rename(root.join("x"), root.join("x.old")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("x")).unwrap();
        let watcher = spawn(&root, None);
        wait_for_watcher(&root);
        let workspace_dir = root.join(REPO_DIR);
        let token = query(&workspace_dir, None).unwrap().token().clone();
        fs::write(outside.path().join("secret/id"), "outside").unwrap();
        let Some(Answer::Changes { paths, .. }) = query(&workspace_dir, Some(&token)) else {
            panic!("changes");
        };
        let paths: Vec<String> = paths
            .iter()
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect();
        assert!(stop(&workspace_dir));
        watcher.join().unwrap().unwrap();
        assert!(paths.is_empty(), "{paths:?}");
    }

    /// A directory that becomes a file between the walk and the watch.
    #[test]
    fn a_directory_replaced_by_a_file_doesnt_stop_the_watcher() {
        let watched = watched_with(&[("src/f", "x")]);
        let mut token = watched.settle(&watched.query(None).token().clone());
        for round in 0..200 {
            let top = watched.root.join(format!("n{round}"));
            fs::create_dir_all(top.join("a/b")).unwrap();
            fs::remove_dir_all(&top).unwrap();
            fs::write(&top, "file").unwrap();
            match query(&watched.workspace_dir(), Some(&token)) {
                Some(answer) => token = answer.token().clone(),
                None => panic!(
                    "the watcher died at round {round}: {:?}",
                    fs::read_to_string(watched.workspace_dir().join("watch-1/failed"))
                ),
            }
        }
        watched.write("src/g", "g");
        let (paths, _) = watched.changes(&token);
        assert_eq!(paths, ["src/g"]);
        watched.stop();
    }
}
