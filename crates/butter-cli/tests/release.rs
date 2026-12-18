mod common;

use butter_core::release;
use butter_core::revision::resolve;
use common::TestRepo;

#[test]
fn a_release_names_a_commit_for_good() {
    let repo = TestRepo::new();
    repo.write("a.txt", "one\n");
    repo.butter(&["describe", "-m", "First"]);
    repo.butter(&["new"]);

    let made = repo.butter(&["release", "create", "v1.0", "-m", "The first release"]);
    assert!(made.starts_with("v1.0  "), "{made}");
    assert!(made.contains("(unsigned)"), "{made}");
    let list = repo.butter(&["release", "list"]);
    assert_eq!(list.lines().count(), 1, "{list}");

    // It works as a revision.
    let core = repo.open();
    let first = resolve(&core, "@-").unwrap();
    assert_eq!(resolve(&core, "v1.0").unwrap(), first);
    let show = repo.butter(&["release", "show", "v1.0"]);
    assert!(show.contains("    The first release"), "{show}");

    // The name is taken.
    let error = repo.butter_fails(&["release", "create", "v1.0", "-r", "@", "-m", "again"]);
    assert!(error.contains("already exists"), "{error}");
    let error = repo.butter_fails(&["release", "create", "butter-upload/x", "-m", "no"]);
    assert!(error.contains("isn't a valid"), "{error}");

    repo.butter(&["release", "delete", "v1.0"]);
    assert!(repo.butter(&["release", "list"]).is_empty());
}

#[test]
fn a_signed_release_says_who_signed_it_and_a_changed_one_doesnt_check_out() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    repo.write("a.txt", "one\n");
    repo.butter(&["new"]);
    let core = repo.open();
    let commit = resolve(&core, "@-").unwrap();
    let statement = release::statement(&core, "v2.0", commit, "Signed").unwrap();
    let signature = key.sign_in(release::NAMESPACE, statement.encode().as_bytes(), true);
    release::create(&core, &statement, Some(&signature)).unwrap();
    let list = repo.butter(&["release", "list"]);
    assert!(list.contains("(signed by Test User)"), "{list}");

    // Someone edits the message after it was signed.
    let dir = repo.root.join(".butter/releases");
    let file = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("\"Signed\"", "\"Changed\"")).unwrap();
    let list = repo.butter(&["release", "list"]);
    assert!(list.contains("(signature doesn't check out)"), "{list}");

    // A signature by anyone but a trusted reviewer is refused up front.
    let other = butter_core::review::test_support::SoftwareSecurityKey::new(9);
    let statement = release::statement(&core, "v3.0", commit, "Forged").unwrap();
    let forged = other.sign_in(release::NAMESPACE, statement.encode().as_bytes(), true);
    assert!(release::create(&core, &statement, Some(&forged)).is_err());
}

#[test]
fn gc_keeps_a_released_commit_nothing_else_reaches() {
    let repo = TestRepo::new();
    repo.write("a.txt", "released\n");
    repo.butter(&["describe", "-m", "Released"]);
    repo.butter(&["release", "create", "v1.0", "-r", "@", "-m", "kept"]);
    // Undo the description and the edit, so only the release reaches it.
    repo.butter(&["undo"]);
    repo.butter(&["undo"]);
    std::fs::write(repo.root.join("a.txt"), "other\n").unwrap();
    for n in 0..3 {
        repo.butter(&["describe", "-m", &format!("later {n}")]);
    }
    repo.butter(&["gc", "--keep", "1"]);
    let verified = repo.butter(&["verify"]);
    assert!(verified.ends_with("everything is intact.\n"), "{verified}");
    let show = repo.butter(&["release", "show", "v1.0"]);
    assert!(show.contains("Released"), "{show}");
    repo.butter(&["new", "-r", "v1.0"]);
    assert_eq!(repo.read("a.txt"), "released\n");
}

#[test]
fn names_that_read_as_ids_and_oversized_records_are_refused() {
    let repo = TestRepo::new();
    repo.write("a.txt", "one\n");
    repo.butter(&["new"]);
    for name in ["2026", "deadbeef", "zzz"] {
        let error = repo.butter_fails(&["release", "create", name, "-m", "no"]);
        assert!(error.contains("isn't a valid"), "{name}: {error}");
    }
    // Control characters take six bytes each written out.
    let long = "\u{1}".repeat(10_000);
    let error = repo.butter_fails(&["release", "create", "v1.0", "-m", &long]);
    assert!(error.contains("written out"), "{error}");

    let core = repo.open();
    let commit = resolve(&core, "@-").unwrap();
    let statement = release::statement(&core, "v1.0", commit, "fine").unwrap();
    let padded = format!("{}{}", statement.encode(), "x".repeat(70_000));
    assert!(release::parse(&core, &padded).unwrap().is_none());
}

#[test]
fn a_write_that_stopped_partway_doesnt_get_in_the_way() {
    let repo = TestRepo::new();
    repo.write("a.txt", "one\n");
    repo.butter(&["new"]);
    repo.butter(&["release", "create", "v1.0", "-m", "kept"]);
    let dir = repo.root.join(".butter/releases");
    std::fs::write(dir.join(".abc.tmp-123"), "butter release v1\nname").unwrap();
    assert_eq!(repo.butter(&["release", "list"]).lines().count(), 1);
    repo.butter(&["gc"]);
}
