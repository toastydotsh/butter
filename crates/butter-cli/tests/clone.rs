mod common;

use common::TestRepo;

#[test]
fn new_on_another_commit_checks_out_its_files_and_keeps_the_work_left() {
    let repo = TestRepo::new();
    repo.write("a.txt", "one\n");
    repo.butter(&["describe", "-m", "A"]);
    repo.butter(&["new"]);
    repo.write("b.txt", "two\n");
    repo.butter(&["describe", "-m", "B"]);

    let output = repo.butter(&["new", "-r", "@-", "-m", "on A"]);
    assert!(output.contains("on A"), "{output}");
    assert_eq!(repo.read("a.txt"), "one\n");
    assert!(!repo.exists("b.txt"));
    // B still has its change, so it stays visible.
    let log = repo.butter(&["log"]);
    assert!(log.lines().any(|line| line.ends_with("  B")), "{log}");
    // And going back is an undo away.
    repo.butter(&["undo"]);
    assert_eq!(repo.read("b.txt"), "two\n");
}

#[test]
fn new_on_another_commit_from_an_empty_working_copy_keeps_what_it_was_on() {
    let repo = TestRepo::new();
    repo.write("a.txt", "one\n");
    repo.butter(&["describe", "-m", "A"]);
    repo.butter(&["new"]);
    repo.butter(&["new", "-r", "root", "-m", "elsewhere"]);
    assert!(!repo.exists("a.txt"));
    let log = repo.butter(&["log"]);
    assert!(log.lines().any(|line| line.ends_with("  A")), "{log}");
    assert!(log.contains("elsewhere"), "{log}");
}

#[test]
fn clone_refuses_a_hidden_directory_name_from_the_url() {
    let repo = TestRepo::empty();
    let error = repo.butter_fails(&["clone", "https://toasty.sh/essam/.ssh"]);
    assert!(error.contains("give one"), "{error}");
    assert!(!repo.root.join(".ssh").exists());
}

#[test]
fn clone_refuses_a_directory_with_files_in_it() {
    let repo = TestRepo::empty();
    std::fs::create_dir_all(repo.root.join("project")).unwrap();
    std::fs::write(repo.root.join("project/mine.txt"), "mine").unwrap();
    let error = repo.butter_fails(&["clone", "https://toasty.sh/essam/project"]);
    assert!(error.contains("isn't empty"), "{error}");
    assert_eq!(
        std::fs::read_to_string(repo.root.join("project/mine.txt")).unwrap(),
        "mine"
    );
}

#[test]
fn a_clone_that_fails_leaves_nothing_behind() {
    let repo = TestRepo::empty();
    // A port nothing listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}/essam/project");
    repo.butter_fails(&["clone", &url]);
    assert!(!repo.root.join("project").exists());

    // Into an empty directory that was already there, only butter's own
    // files go.
    std::fs::create_dir_all(repo.root.join("mine")).unwrap();
    repo.butter_fails(&["clone", &url, "mine"]);
    assert!(repo.root.join("mine").exists());
    assert!(!repo.root.join("mine/.butter").exists());
}
