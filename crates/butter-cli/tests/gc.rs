mod common;

use common::TestRepo;

fn operations(repo: &TestRepo) -> usize {
    repo.butter(&["op", "log"])
        .lines()
        .filter(|line| line.starts_with("│  "))
        .count()
}

#[test]
fn gc_forgets_old_operations_and_keeps_the_history() {
    let repo = TestRepo::new();
    for n in 0..10 {
        repo.write("file.txt", &format!("version {n}\n"));
        repo.butter(&["new", "-m", &format!("change {n}")]);
    }
    let before = repo.butter(&["log"]);
    let output = repo.butter(&["gc", "--keep", "3"]);
    assert!(output.contains("Kept the last 3 operations"), "{output}");
    assert!(!output.starts_with("Deleted 0 objects"), "{output}");

    assert_eq!(operations(&repo), 3);
    assert_eq!(repo.butter(&["log"]), before);
    let verified = repo.butter(&["verify"]);
    assert!(verified.ends_with("everything is intact.\n"), "{verified}");

    // Undo goes back as far as the kept operations, and no further.
    repo.butter(&["undo"]);
    repo.butter(&["undo"]);
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("no earlier operation"), "{error}");
    let again = repo.butter(&["gc"]);
    assert!(again.starts_with("Deleted 0 objects"), "{again}");
}

#[test]
fn gc_keeps_what_timelines_refer_to() {
    let repo = TestRepo::new();
    let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
    repo.write("secret.env", &format!("TOKEN={token}\n"));
    repo.butter(&["status"]);
    std::fs::remove_file(repo.root.join("secret.env")).unwrap();
    repo.butter(&["status"]);
    for n in 0..5 {
        repo.butter(&["describe", "-m", &format!("message {n}")]);
    }
    repo.butter(&["gc", "--keep", "1"]);

    let output = repo.command(&["timeline"]).output().unwrap();
    let warnings = String::from_utf8_lossy(&output.stderr);
    assert!(warnings.contains("left secret.env"), "{warnings}");
    let verified = repo.butter(&["verify"]);
    assert!(verified.ends_with("everything is intact.\n"), "{verified}");
}

#[test]
fn gc_keeps_at_most_1024_operations() {
    let repo = TestRepo::new();
    let error = repo.butter_fails(&["gc", "--keep", "1025"]);
    assert!(error.contains("between 1 and 1024"), "{error}");
}
