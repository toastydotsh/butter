mod common;

use butter_store::{EntryKind, ObjectId, Tree};
use common::TestRepo;

/// Two MiB of text no two calls repeat.
fn big(seed: u8) -> String {
    (0..(2 << 20) / 16)
        .map(|n| format!("{seed:02x}{n:014x}"))
        .collect()
}

fn entry(repo: &TestRepo, path: &str) -> butter_store::TreeEntry {
    let core = repo.open();
    let commit = core
        .read_commit(&core.working_copy_commit_id().unwrap())
        .unwrap();
    let tree: Tree = core.store().read(&commit.tree).unwrap();
    tree.get(path.as_bytes()).unwrap().clone()
}

fn large_path(repo: &TestRepo, id: &ObjectId) -> std::path::PathBuf {
    let hex = id.to_hex();
    repo.root
        .join(".butter/store/large")
        .join(&hex[..2])
        .join(&hex[2..])
}

#[test]
fn files_over_the_threshold_or_matching_a_pattern_are_large_files() {
    let repo = TestRepo::new();
    repo.write(
        ".butter.toml",
        "[large_files]\nthreshold_mib = 1\npatterns = [\"*.psd\"]\n",
    );
    repo.write("video.bin", &big(1));
    repo.write("art.psd", "small, but a pattern says so");
    repo.write("notes.txt", "small");
    repo.butter(&["status"]);

    let video = entry(&repo, "video.bin");
    assert_eq!(video.kind, EntryKind::LargeFile);
    assert_eq!(entry(&repo, "art.psd").kind, EntryKind::LargeFile);
    assert_eq!(entry(&repo, "notes.txt").kind, EntryKind::File);
    // Its contents are kept apart, under the blob ID they'd have.
    assert!(large_path(&repo, &video.id).is_file());
    assert_eq!(
        video.id,
        ObjectId::hash(butter_store::object::ObjectKind::Blob, big(1).as_bytes())
    );
    assert!(!repo.open().store().contains(&video.id));

    // Nothing changed, so nothing is recorded again.
    let ops = repo.butter(&["op", "log"]);
    repo.butter(&["status"]);
    assert_eq!(repo.butter(&["op", "log"]), ops);

    let diff = repo.butter(&["diff"]);
    assert!(diff.contains("new large file"), "{diff}");
    let list = repo.butter(&["large", "list"]);
    assert!(list.contains("video.bin  2.0 MiB  here"), "{list}");
}

#[test]
fn checkout_writes_large_files_from_their_store_and_says_when_one_is_missing() {
    let repo = TestRepo::new();
    repo.write(".butter.toml", "[large_files]\nthreshold_mib = 1\n");
    repo.write("video.bin", &big(2));
    repo.butter(&["describe", "-m", "with video"]);
    repo.butter(&["new"]);
    let id = entry(&repo, "video.bin").id;

    repo.butter(&["new", "-r", "root"]);
    assert!(!repo.exists("video.bin"));
    repo.butter(&["undo"]);
    assert_eq!(repo.read("video.bin"), big(2));

    // Without its contents here, checkout stops before changing anything.
    repo.butter(&["new", "-r", "root"]);
    std::fs::remove_file(large_path(&repo, &id)).unwrap();
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("video.bin isn't here yet"), "{error}");
    assert!(error.contains("butter large fetch"), "{error}");
    // Which isn't damage.
    let verified = repo.butter(&["verify"]);
    assert!(verified.ends_with("everything is intact.\n"), "{verified}");
}

#[test]
fn verify_checks_large_files_and_gc_deletes_unneeded_ones() {
    let repo = TestRepo::new();
    repo.write(".butter.toml", "[large_files]\nthreshold_mib = 1\n");
    repo.write("old.bin", &big(3));
    repo.butter(&["status"]);
    let old = entry(&repo, "old.bin").id;
    std::fs::remove_file(repo.root.join("old.bin")).unwrap();
    repo.write("kept.bin", &big(4));
    repo.butter(&["status"]);
    let kept = entry(&repo, "kept.bin").id;

    // A large file that doesn't match its ID is damage. Checked without a
    // snapshot, which would store the file on disk again and repair it.
    let path = large_path(&repo, &kept);
    let good = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"changed").unwrap();
    let report = butter_core::verify::verify(&repo.open()).unwrap();
    assert!(
        report
            .problems
            .iter()
            .any(|problem| problem.contains("kept.bin")),
        "{:?}",
        report.problems
    );
    std::fs::write(&path, good).unwrap();

    for n in 0..3 {
        repo.butter(&["describe", "-m", &format!("later {n}")]);
    }
    repo.butter(&["gc", "--keep", "1"]);
    // The timeline's edits still name the old one, so it stays.
    assert!(large_path(&repo, &old).is_file());
    assert!(large_path(&repo, &kept).is_file());

    // One nothing refers to goes.
    let orphan = repo
        .open()
        .store()
        .write_large_from(&b"nobody's"[..])
        .unwrap()
        .0;
    assert!(large_path(&repo, &orphan).is_file());
    repo.butter(&["gc"]);
    assert!(!large_path(&repo, &orphan).exists());
    assert!(large_path(&repo, &kept).is_file());
}

#[test]
fn calling_every_file_large_doesnt_hide_a_leftover_secret() {
    let repo = TestRepo::new();
    repo.write(".butter.toml", "[large_files]\npatterns = [\"*.env\"]\n");
    let token = ["ghp_8xZq2Lm4Rt7Vw1Ny5K", "b9Pc3Hd6Fj0Sg2Ue4A"].concat();
    repo.write("secret.env", &format!("TOKEN={token}\n"));
    repo.butter(&["status"]);
    assert_eq!(entry(&repo, "secret.env").kind, EntryKind::LargeFile);
    std::fs::remove_file(repo.root.join("secret.env")).unwrap();
    repo.butter(&["status"]);
    let output = repo.command(&["timeline"]).output().unwrap();
    let warnings = String::from_utf8_lossy(&output.stderr);
    assert!(warnings.contains("left secret.env"), "{warnings}");
}

#[test]
fn the_size_rule_stops_at_max_mib_but_patterns_dont() {
    let repo = TestRepo::new();
    repo.write(
        ".butter.toml",
        "[large_files]\nthreshold_mib = 1\nmax_mib = 1\npatterns = [\"keep.bin\"]\n",
    );
    repo.write("grown.log", &big(5));
    repo.write("keep.bin", &big(6));
    repo.butter(&["status"]);
    // Left out, not kept as an ordinary file a host would refuse.
    let core = repo.open();
    let commit = core
        .read_commit(&core.working_copy_commit_id().unwrap())
        .unwrap();
    let tree: Tree = core.store().read(&commit.tree).unwrap();
    assert!(tree.get(b"grown.log").is_none());
    assert_eq!(entry(&repo, "keep.bin").kind, EntryKind::LargeFile);
}

#[test]
fn a_damaged_large_file_is_dropped_at_checkout_so_a_fetch_can_repair_it() {
    let repo = TestRepo::new();
    repo.write(".butter.toml", "[large_files]\nthreshold_mib = 1\n");
    repo.write("video.bin", &big(7));
    repo.butter(&["describe", "-m", "with video"]);
    repo.butter(&["new"]);
    let id = entry(&repo, "video.bin").id;
    repo.butter(&["new", "-r", "root"]);
    std::fs::write(large_path(&repo, &id), b"damaged").unwrap();

    // Found before anything is recorded, and dropped, so nothing is left
    // half done and a fetch can get it again.
    let ops = repo.butter(&["op", "log"]);
    let error = repo.butter_fails(&["undo"]);
    assert!(error.contains("isn't here yet"), "{error}");
    assert!(!large_path(&repo, &id).exists());
    assert_eq!(repo.butter(&["op", "log"]), ops);
    repo.butter(&["status"]);
}

#[test]
fn a_damaged_stored_copy_doesnt_stop_snapshots_and_is_stored_again() {
    let repo = TestRepo::new();
    repo.write(".butter.toml", "[large_files]\nthreshold_mib = 1\n");
    repo.write("video.bin", &big(8));
    repo.butter(&["status"]);
    let id = entry(&repo, "video.bin").id;
    std::fs::write(large_path(&repo, &id), b"damaged").unwrap();

    // Another file changes, so the tree is written again.
    repo.write("notes.txt", "more");
    repo.butter(&["status"]);
    assert_eq!(entry(&repo, "notes.txt").kind, EntryKind::File);
    assert_eq!(
        std::fs::read_to_string(large_path(&repo, &id)).unwrap(),
        big(8)
    );
    let verified = repo.butter(&["verify"]);
    assert!(verified.ends_with("everything is intact.\n"), "{verified}");
}
