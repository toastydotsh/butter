mod common;

use common::TestRepo;

/// Runs git in the repository's directory with a fixed identity and none
/// of the user's config, and returns what it printed.
fn git(repo: &TestRepo, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(&repo.root)
        .args(args)
        .env("HOME", &repo.home)
        .env("XDG_CONFIG_HOME", repo.home.join("xdg"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com")
        .env("GIT_COMMITTER_NAME", "Ada")
        .env("GIT_COMMITTER_EMAIL", "ada@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

/// A Git repository with two commits on main, a tag, and a change it
/// hasn't committed.
fn git_repo() -> TestRepo {
    let repo = TestRepo::empty();
    git(&repo, &["init", "-q", "-b", "main"]);
    repo.write("a.txt", "one\n");
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "Add a"]);
    git(&repo, &["tag", "v1"]);
    repo.write("b.txt", "two\n");
    git(&repo, &["add", "b.txt"]);
    git(&repo, &["commit", "-q", "-m", "Add b"]);
    repo.write("a.txt", "changed\n");
    repo
}

#[test]
fn import_git_makes_bookmarks_and_releases_and_keeps_uncommitted_changes() {
    let repo = git_repo();
    let output = repo.butter(&["import", "git"]);
    assert!(
        output.contains("Imported 2 commits, 1 bookmark, and 1 release from Git"),
        "{output}"
    );
    assert!(output.contains("Working copy on top of"), "{output}");
    assert!(output.contains("Add b"), "{output}");
    assert!(output.contains("Changes Git hadn't committed are in the working copy."));
    // Without a terminal to ask on, .git stays.
    assert!(repo.exists(".git"));

    let log = repo.butter(&["log"]);
    assert!(log.contains("Add a") && log.contains("Add b"), "{log}");
    assert!(repo.butter(&["bookmark", "list"]).contains("main"));
    assert!(repo.butter(&["release", "list"]).contains("v1"));
    let status = repo.butter(&["status"]);
    assert!(status.contains("a.txt"), "{status}");
    assert!(!status.contains("b.txt"), "{status}");
    // Git sees only its own uncommitted change, not .butter.
    assert_eq!(git(&repo, &["status", "--porcelain"]), " M a.txt");
}

#[test]
fn import_git_refuses_a_butter_repository() {
    let repo = git_repo();
    repo.butter(&["init"]);
    let error = repo.butter_fails(&["import", "git"]);
    assert!(error.contains("already a butter repository"), "{error}");
}

#[test]
fn export_git_writes_bookmarks_as_branches_beside_butter() {
    let repo = TestRepo::new();
    repo.write("notes.txt", "hello\n");
    repo.butter(&["describe", "-m", "Write notes"]);
    repo.butter(&["new"]);
    repo.butter(&["bookmark", "set", "main", "-r", "@-"]);
    repo.butter(&["release", "create", "v1", "-r", "@-", "-m", "First"]);

    let output = repo.butter(&["export", "git"]);
    assert!(
        output.contains("Exported 1 commit, 1 branch, and 1 tag to a new Git repository in"),
        "{output}"
    );
    assert!(output.contains("Git's HEAD is on main"), "{output}");
    assert!(output.contains("weren't exported"), "{output}");
    assert!(repo.exists(".butter"));

    assert_eq!(git(&repo, &["log", "--format=%s", "main"]), "Write notes");
    assert_eq!(git(&repo, &["tag", "-n"]), "v1              First");
    // The files match main, and .butter is ignored.
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

#[test]
fn export_git_warns_about_work_no_bookmark_leads_to() {
    let repo = TestRepo::new();
    repo.write("notes.txt", "hello\n");
    repo.butter(&["describe", "-m", "Write notes"]);
    repo.butter(&["new"]);
    repo.butter(&["bookmark", "set", "main", "-r", "@-"]);
    repo.write("more.txt", "unfinished\n");
    // A snapshot records the new file in the working copy.
    repo.butter(&["status"]);

    let output = repo.command(&["export", "git"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("1 commit no bookmark or release leads to, so Git doesn't have it"),
        "{stderr}"
    );
}

#[test]
fn export_git_needs_a_bookmark() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["export", "git"]);
    assert!(error.contains("butter bookmark set main"), "{error}");
    assert!(!repo.exists(".git"));
}

#[test]
fn import_git_warns_about_changes_git_hides() {
    let repo = git_repo();
    repo.write(".git/info/exclude", ".env.local\n");
    repo.write(".env.local", "SECRET=1\n");
    let output = repo.command(&["import", "git"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("the working copy changes .env.local"),
        "{stderr}"
    );
    assert!(!stderr.contains("a.txt"), "{stderr}");
}

#[test]
fn import_git_keeps_git_when_it_left_something_out() {
    let repo = git_repo();
    git(&repo, &["branch", "feat#1"]);
    let output = repo.command(&["import", "git"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("left out the branch feat#1"), "{stderr}");
    assert!(
        stdout.contains("Kept .git, since butter left some of it out."),
        "{stdout}"
    );
}

#[test]
fn export_git_ignores_a_git_dir_it_inherits() {
    let other = git_repo();
    let repo = TestRepo::new();
    repo.write("notes.txt", "hello\n");
    repo.butter(&["describe", "-m", "Write notes"]);
    repo.butter(&["new"]);
    repo.butter(&["bookmark", "set", "main", "-r", "@-"]);
    let before = git(&other, &["rev-parse", "main"]);
    let output = repo
        .command(&["export", "git"])
        .env("GIT_DIR", other.root.join(".git"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(git(&other, &["rev-parse", "main"]), before);
    assert_eq!(git(&repo, &["log", "--format=%s", "main"]), "Write notes");
}

/// A repository with `[git] index` on, in its personal override.
fn indexed_repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.write(".butter.override.toml", "[git]\nindex = true\n");
    repo
}

#[test]
fn git_index_lists_tracked_files_with_their_git_ids() {
    let repo = indexed_repo();
    repo.write(".gitignore", "*.log\n");
    repo.write("a.txt", "one\n");
    repo.write("src/b.txt", "two\n");
    repo.write("build.log", "ignored\n");
    let output = repo.butter(&["git", "index"]);
    assert!(output.contains(".git/index lists the files"), "{output}");

    assert_eq!(git(&repo, &["ls-files"]), ".gitignore\na.txt\nsrc/b.txt");
    let staged = git(&repo, &["ls-files", "--stage", "a.txt"]);
    let id = git(&repo, &["hash-object", "a.txt"]);
    assert!(staged.starts_with(&format!("100644 {id} ")), "{staged}");
    // Git takes every file as added and unchanged, and sees none of
    // butter's own files.
    assert_eq!(
        git(&repo, &["status", "--porcelain"]),
        "A  .gitignore\nA  a.txt\nA  src/b.txt"
    );
}

#[test]
fn git_index_follows_every_command_and_checkout() {
    let repo = indexed_repo();
    repo.write("a.txt", "one\n");
    repo.butter(&["describe", "-m", "Add a"]);
    repo.butter(&["new"]);
    repo.write("b.txt", "two\n");
    repo.butter(&["status"]);
    assert_eq!(git(&repo, &["ls-files"]), "a.txt\nb.txt");

    repo.butter(&["edit", "@-"]);
    assert_eq!(git(&repo, &["ls-files"]), "a.txt");

    std::fs::remove_file(repo.root.join("a.txt")).unwrap();
    repo.butter(&["status"]);
    assert_eq!(git(&repo, &["ls-files"]), "");
}

#[test]
fn git_index_needs_a_personal_setting() {
    let repo = TestRepo::new();
    repo.write(".butter.toml", "[git]\nindex = true\n");
    repo.butter(&["status"]);
    assert!(!repo.exists(".git"));
    let error = repo.butter_fails(&["git", "index"]);
    assert!(error.contains("is off"), "{error}");
}

#[test]
fn git_index_leaves_a_real_git_repository_alone() {
    let repo = git_repo();
    repo.butter(&["import", "git"]);
    repo.write(".butter.override.toml", "[git]\nindex = true\n");
    let before = git(&repo, &["ls-files"]);
    let error = repo.butter_fails(&["git", "index"]);
    assert!(error.contains("butter didn't make"), "{error}");
    assert_eq!(git(&repo, &["ls-files"]), before);
}

#[test]
fn git_index_refuses_commits_and_exports() {
    let repo = indexed_repo();
    repo.write("a.txt", "one\n");
    repo.butter(&["describe", "-m", "Add a"]);
    repo.butter(&["bookmark", "set", "main"]);
    let error = repo.butter_fails(&["export", "git"]);
    assert!(error.contains("only lists butter's files"), "{error}");

    let commit = std::process::Command::new("git")
        .current_dir(&repo.root)
        .args(["commit", "-q", "-m", "x"])
        .env("HOME", &repo.home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(!commit.status.success());
    assert_eq!(git(&repo, &["rev-list", "--all"]), "");
}
