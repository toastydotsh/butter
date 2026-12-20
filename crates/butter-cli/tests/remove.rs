mod common;

use butter_core::removal;
use butter_store::ObjectId;
use common::TestRepo;
use serde_json::Value;

/// A token the default rules find, split so this file doesn't hold one.
fn token() -> String {
    ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat()
}

/// The first edit event that added `path`.
fn added(repo: &TestRepo, path: &str) -> u64 {
    let events: Vec<Value> = serde_json::from_str(&repo.butter(&["timeline", "--json"])).unwrap();
    events
        .iter()
        .position(|event| {
            event["kind"] == "edit"
                && event["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|file| file["path"] == path && file["status"] == "added")
        })
        .unwrap() as u64
}

fn timeline_warnings(repo: &TestRepo) -> String {
    let output = repo.command(&["timeline"]).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

fn change(core: &butter_core::Repo) -> butter_store::ChangeId {
    core.read_commit(&core.working_copy_commit_id().unwrap())
        .unwrap()
        .change_id
}

fn object_path(repo: &TestRepo, id: &ObjectId) -> std::path::PathBuf {
    let hex = id.to_hex();
    repo.root
        .join(".butter/store/objects")
        .join(&hex[..2])
        .join(&hex[2..])
}

/// A secret file made and deleted before anything was committed.
fn made_and_deleted(repo: &TestRepo) -> u64 {
    repo.write("keep.txt", "kept\n");
    repo.write("secret.env", &format!("TOKEN={}\n", token()));
    repo.butter(&["status"]);
    std::fs::remove_file(repo.root.join("secret.env")).unwrap();
    repo.butter(&["status"]);
    added(repo, "secret.env")
}

#[test]
fn a_reviewer_removes_a_leftover_secret_file() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    let event = made_and_deleted(&repo);

    let warnings = timeline_warnings(&repo);
    assert!(
        warnings.contains(&format!("event #{event} left secret.env")),
        "{warnings}"
    );
    assert!(warnings.contains("butter remove-file"), "{warnings}");

    let mut core = repo.open();
    let plan = removal::plan(&core, &change(&core), event, b"secret.env").unwrap();
    assert_eq!(plan.path, b"secret.env");
    assert!(plan.events.contains(&event));
    let object = plan.removal().object;
    assert!(object_path(&repo, &object).exists());
    let signature = key.sign_in(removal::NAMESPACE, plan.removal().encode().as_bytes(), true);
    let reviewer = removal::remove(&mut core, &plan, &signature).unwrap();
    assert_eq!(reviewer, "Test User");
    assert!(!object_path(&repo, &object).exists());

    let human = repo.butter(&["timeline"]);
    assert!(
        human.contains("A secret.env [removed by Test User]"),
        "{human}"
    );
    assert!(!timeline_warnings(&repo).contains("secret.env"));
    // Old operations still refer to it, which the signed record explains.
    let verify = repo.butter(&["verify"]);
    assert!(!verify.contains("missing"), "{verify}");

    // Undoing the deletion would need the contents back, so it refuses
    // before recording anything.
    let ops = repo.butter(&["op", "log"]);
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("removed by Test User"), "{error}");
    assert_eq!(repo.butter(&["op", "log"]), ops);
    assert!(!repo.exists("secret.env"));
    assert_eq!(repo.read("keep.txt"), "kept\n");
}

#[test]
fn contents_a_visible_commit_holds_cant_be_removed() {
    let repo = TestRepo::new();
    repo.write("secret.env", &format!("TOKEN={}\n", token()));
    repo.butter(&["status"]);
    let event = added(&repo, "secret.env");
    let core = repo.open();
    let error = removal::plan(&core, &change(&core), event, b"secret.env").unwrap_err();
    assert!(error.to_string().contains("visible commit"), "{error}");
    // The commit has it, so nothing warns about it as left over.
    assert!(!timeline_warnings(&repo).contains("secret.env"));
}

#[test]
fn a_missing_file_without_a_signed_removal_is_damage() {
    let repo = TestRepo::new();
    repo.add_review_key();
    let event = made_and_deleted(&repo);
    let core = repo.open();
    let plan = removal::plan(&core, &change(&core), event, b"secret.env").unwrap();
    let object = plan.removal().object;

    // An agent deletes the contents and writes a record no reviewer signed.
    std::fs::remove_file(object_path(&repo, &object)).unwrap();
    let removed = repo.root.join(".butter/removed");
    std::fs::create_dir_all(&removed).unwrap();
    std::fs::write(removed.join(object.to_hex()), plan.removal().encode()).unwrap();

    let output = repo.command(&["verify"]).output().unwrap();
    let report = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(report.contains(&format!("{object} is missing")), "{report}");
    let human = repo.butter(&["timeline"]);
    assert!(human.contains("A secret.env [missing]"), "{human}");
}

#[test]
#[cfg(unix)]
fn remove_file_deletes_nothing_without_a_valid_signature() {
    use std::os::unix::fs::PermissionsExt;

    let repo = TestRepo::new();
    repo.add_review_key();
    let event = made_and_deleted(&repo);
    let core = repo.open();
    let object = removal::plan(&core, &change(&core), event, b"secret.env")
        .unwrap()
        .removal()
        .object;

    let bin = repo.home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let fake = bin.join("ssh-keygen");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"$@\" > {0}/args\ncat > {0}/message\necho forged\n",
            repo.home.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let output = repo
        .command(&["remove-file", &event.to_string(), "secret.env"])
        .env("PATH", path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("isn't an SSH signature"), "{stderr}");
    assert!(stderr.contains("This removes secret.env"), "{stderr}");

    let args = std::fs::read_to_string(repo.home.join("args")).unwrap();
    assert!(args.contains("-Y sign -n butter-remove -f"), "{args}");
    let message = std::fs::read_to_string(repo.home.join("message")).unwrap();
    assert_eq!(
        message,
        format!(
            "butter removal v1\nrepository {}\nobject {}\nreviewer Test User\ntime {}\n",
            core.repo_id().unwrap(),
            object.to_hex(),
            message.rsplit("time ").next().unwrap().trim_end()
        )
    );
    assert!(object_path(&repo, &object).exists());
    assert!(!repo.root.join(".butter/removed").exists());
}

/// Writes a removal record for `object` signed by `key`, as `remove` would,
/// without deleting anything.
fn write_record(
    repo: &TestRepo,
    key: &butter_core::review::test_support::SoftwareSecurityKey,
    object: ObjectId,
    named: ObjectId,
) {
    let core = repo.open();
    let statement = removal::Removal {
        repository: core.repo_id().unwrap(),
        object,
        reviewer_name: "Test User".to_owned(),
        time: 1,
    };
    let signature = key.sign_in(removal::NAMESPACE, statement.encode().as_bytes(), true);
    let dir = repo.root.join(".butter/removed");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(named.to_hex()),
        format!("{}{}\n", statement.encode(), signature.trim_end()),
    )
    .unwrap();
}

fn verify_report(repo: &TestRepo) -> String {
    let output = repo.command(&["verify"]).output().unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr)
}

#[test]
fn a_signed_record_never_excuses_contents_a_visible_commit_holds() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    repo.write("kept.txt", "committed\n");
    repo.butter(&["status"]);
    let core = repo.open();
    let tree = core
        .read_commit(&core.working_copy_commit_id().unwrap())
        .unwrap()
        .tree;
    let object = butter_core::tree::lookup(core.store(), &tree, b"kept.txt")
        .unwrap()
        .unwrap()
        .id;

    // A record a reviewer once signed, with the contents deleted behind it.
    // Checked without a snapshot, which would store the file again.
    write_record(&repo, &key, object, object);
    std::fs::remove_file(object_path(&repo, &object)).unwrap();
    let report = butter_core::verify::verify(&repo.open()).unwrap();
    let missing = format!("{object} is missing");
    assert!(
        report
            .problems
            .iter()
            .any(|problem| problem.contains(&missing)),
        "{:?}",
        report.problems
    );
}

#[test]
fn records_by_untrusted_keys_or_for_other_contents_dont_count() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    let event = made_and_deleted(&repo);
    let core = repo.open();
    let object = removal::plan(&core, &change(&core), event, b"secret.env")
        .unwrap()
        .removal()
        .object;
    std::fs::remove_file(object_path(&repo, &object)).unwrap();

    let stranger = butter_core::review::test_support::SoftwareSecurityKey::new(9);
    for (signer, named) in [(&stranger, object), (&key, ObjectId::from_bytes([7; 32]))] {
        write_record(&repo, signer, named, object);
        assert!(
            repo.butter(&["timeline"])
                .contains("A secret.env [missing]")
        );
        let report = verify_report(&repo);
        assert!(report.contains(&format!("{object} is missing")), "{report}");
    }
}

#[test]
fn only_file_contents_can_be_removed() {
    let repo = TestRepo::new();
    repo.add_review_key();
    let core = repo.open();
    // A forged edit whose file names the current operation.
    let tree = butter_store::Tree::new(vec![butter_store::TreeEntry {
        name: b"innocent.txt".to_vec(),
        kind: butter_store::EntryKind::File,
        id: core.op_id(),
        large: None,
    }])
    .unwrap();
    let tree_id = core.store().write(&tree).unwrap();
    core.store().flush().unwrap();
    let edit = butter_core::timeline::edit_event(
        butter_core::timeline::person(&core),
        butter_store::Tree::empty_id(),
        tree_id,
    );
    butter_core::timeline::record(&core, &change(&core), &[edit]).unwrap();
    let event = added(&repo, "innocent.txt");

    let error = removal::plan(&core, &change(&core), event, b"innocent.txt").unwrap_err();
    assert!(
        error.to_string().contains("doesn't name file contents"),
        "{error}"
    );
}

#[test]
fn leftovers_too_large_to_scan_are_counted() {
    let repo = TestRepo::new();
    // One that compresses to almost nothing, and one that doesn't compress.
    repo.write("zeros.bin", &"\0".repeat(3 << 20));
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let noise: Vec<u8> = (0..3 << 20)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    std::fs::write(repo.root.join("noise.bin"), noise).unwrap();
    repo.butter(&["status"]);
    std::fs::remove_file(repo.root.join("zeros.bin")).unwrap();
    std::fs::remove_file(repo.root.join("noise.bin")).unwrap();
    repo.butter(&["status"]);
    let warnings = timeline_warnings(&repo);
    assert!(
        warnings.contains("2 files the timeline's edits left were too large"),
        "{warnings}"
    );
}

#[test]
fn a_renamed_file_isnt_a_leftover() {
    let repo = TestRepo::new();
    repo.write("draft.env", &format!("TOKEN={}\n", token()));
    repo.butter(&["status"]);
    std::fs::rename(repo.root.join("draft.env"), repo.root.join("final.env")).unwrap();
    repo.butter(&["status"]);
    assert!(!timeline_warnings(&repo).contains("left"));
}

#[test]
fn a_reviewer_removes_a_leftover_large_file() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    repo.write(".butter.toml", "[large_files]\npatterns = [\"*.env\"]\n");
    let event = made_and_deleted(&repo);

    let mut core = repo.open();
    let plan = removal::plan(&core, &change(&core), event, b"secret.env").unwrap();
    let object = plan.removal().object;
    assert!(core.store().contains_large(&object));
    assert!(!plan.rules.is_empty(), "{:?}", plan.rules);
    let signature = key.sign_in(removal::NAMESPACE, plan.removal().encode().as_bytes(), true);
    removal::remove(&mut core, &plan, &signature).unwrap();
    assert!(!core.store().contains_large(&object));
    drop(core);

    assert!(!timeline_warnings(&repo).contains("secret.env"));
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("removed by Test User"), "{error}");
}

#[test]
fn a_removal_plan_names_other_changes_whose_timelines_hold_the_contents() {
    let repo = TestRepo::new();
    let event = made_and_deleted(&repo);
    let first = change(&repo.open());
    repo.butter(&["new"]);
    // The same secret, made and deleted in another change.
    repo.write("again.env", &format!("TOKEN={}\n", token()));
    repo.butter(&["status"]);
    std::fs::remove_file(repo.root.join("again.env")).unwrap();
    repo.butter(&["status"]);
    let second = change(&repo.open());

    let core = repo.open();
    let plan = removal::plan(&core, &first, event, b"secret.env").unwrap();
    assert_eq!(plan.other_changes, [second]);
}
