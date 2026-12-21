mod common;

use common::TestRepo;

/// Whether the log lists a commit titled `title`, wherever the graph puts it.
fn has_title(log: &str, title: &str) -> bool {
    log.lines()
        .any(|line| line.ends_with(&format!("  {title}")))
}

#[test]
fn undo_steps_back_through_operations() {
    let repo = TestRepo::new();
    repo.write("file", "first");
    repo.butter(&["describe", "-m", "First"]);
    repo.butter(&["new"]);
    repo.write("file", "second");

    // The snapshot of "second" is the latest operation.
    let output = repo.butter(&["undo"]);
    assert!(output.starts_with("Undid operation "), "{output}");
    assert!(output.contains("snapshot working copy"), "{output}");
    assert_eq!(repo.read("file"), "first");

    let output = repo.butter(&["undo"]);
    assert!(output.contains("new empty commit"), "{output}");
    let log = repo.butter(&["log"]);
    assert!(has_title(&log, "First"), "{log}");
    assert_eq!(log.lines().count(), 3, "{log}");

    let output = repo.butter(&["undo"]);
    assert!(output.contains("describe commit"), "{output}");
    let log = repo.butter(&["log"]);
    assert!(!log.contains("First"), "{log}");
}

#[test]
fn undo_with_nothing_to_undo_fails() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("no earlier operation"), "{error}");
}

#[test]
fn op_log_lists_operations_newest_first() {
    let repo = TestRepo::new();
    repo.butter(&["new", "-m", "x"]);
    let log = repo.butter(&["op", "log"]);
    let descriptions: Vec<&str> = log
        .lines()
        .filter_map(|line| line.strip_prefix("│  "))
        .collect();
    assert_eq!(descriptions, ["new empty commit", "initialize repository"]);
    assert!(log.starts_with("@  "), "{log}");
    assert!(log.contains("test@example.com@"), "{log}");

    let limited = repo.butter(&["op", "log", "-n", "1"]);
    assert_eq!(limited.lines().count(), 2, "{limited}");
}

#[test]
fn redo_reverses_undo() {
    let repo = TestRepo::new();
    repo.write("file", "one");
    repo.butter(&["describe", "-m", "One"]);

    repo.butter(&["undo"]);
    assert!(!repo.butter(&["log"]).contains("One"));
    let output = repo.butter(&["redo"]);
    assert!(output.starts_with("Redid what operation "), "{output}");
    assert!(has_title(&repo.butter(&["log"]), "One"));
    assert_eq!(repo.read("file"), "one");

    let error = repo.butter_fails(&["redo"]);
    assert!(error.contains("no undo to redo"), "{error}");
}

#[test]
fn redo_stops_after_new_work() {
    let repo = TestRepo::new();
    repo.butter(&["new", "-m", "first"]);
    repo.butter(&["undo"]);
    repo.butter(&["new", "-m", "second"]);
    let error = repo.butter_fails(&["redo"]);
    assert!(error.contains("no undo to redo"), "{error}");
}

#[test]
fn undo_only_affects_the_current_workspace() {
    let repo = TestRepo::new();
    repo.butter(&["workspace", "add", "agent"]);
    let agent = std::path::PathBuf::from(repo.butter(&["w", "path", "agent"]).trim_end());

    std::fs::write(agent.join("agent.txt"), "agent work").unwrap();
    repo.butter_in(&agent, &["describe", "-m", "Agent work"]);
    repo.write("human.txt", "human work");
    repo.butter(&["describe", "-m", "Human work"]);

    // The agent's operations are newer than some of the human's, but the
    // human's undo only reverses the human's own describe.
    repo.butter_in(&agent, &["new"]);
    let output = repo.butter(&["undo"]);
    assert!(output.contains("describe commit"), "{output}");
    let log = repo.butter(&["log"]);
    assert!(has_title(&log, "Agent work"), "{log}");
    assert!(!log.contains("Human work"), "{log}");
    assert_eq!(repo.read("human.txt"), "human work");

    let error = repo.butter_fails(&["undo", "-R", "/nonexistent"]);
    assert!(error.contains("can't use /nonexistent"), "{error}");
}

#[test]
fn undo_refuses_to_remove_a_workspace() {
    let repo = TestRepo::new();
    repo.butter(&["workspace", "add", "agent"]);
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("workspace forget agent"), "{error}");
}

#[test]
fn undoing_redos_keeps_the_history_straight() {
    let repo = TestRepo::new();
    repo.butter(&["new", "-m", "one"]);
    repo.butter(&["new", "-m", "two"]);
    let full = repo.butter(&["log"]);

    repo.butter(&["undo"]);
    repo.butter(&["undo"]);
    repo.butter(&["redo"]);
    repo.butter(&["redo"]);
    assert_eq!(repo.butter(&["log"]).lines().count(), full.lines().count());

    let output = repo.butter(&["undo"]);
    assert!(output.contains("redo operation"), "{output}");
    repo.butter(&["undo"]);
    assert!(!repo.butter(&["log"]).contains("one"));
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("no earlier operation to undo"), "{error}");

    // And both can be redone again.
    repo.butter(&["redo"]);
    repo.butter(&["redo"]);
    let log = repo.butter(&["log"]);
    assert!(
        log.contains("(empty) one") && log.contains("(empty) two"),
        "{log}"
    );
}
