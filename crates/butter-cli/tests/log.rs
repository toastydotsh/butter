mod common;

use common::TestRepo;

#[test]
fn log_shows_the_working_copy_and_root() {
    let repo = TestRepo::new();
    repo.write("file", "contents");
    let log = repo.butter(&["log"]);
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 3, "{log}");
    assert!(lines[0].starts_with("@  "), "{log}");
    assert!(lines[0].contains("Test User <test@example.com>"), "{log}");
    assert_eq!(lines[1], "│  (no description)");
    assert!(lines[2].starts_with("◆  zzzzzzzz 00000000 root"), "{log}");
}

/// Records `name@remote` on `revision`, as a fetch would.
fn set_remote_bookmark(repo: &TestRepo, remote: &str, name: &str, revision: &str) {
    let mut core =
        butter_core::Repo::open(&repo.root, Some(&repo.global_config()), &mut || {}).unwrap();
    let id = butter_core::revision::resolve(&core, revision).unwrap();
    core.transact("set a remote bookmark", None, |view| {
        view.remote_bookmarks
            .entry(remote.to_owned())
            .or_default()
            .insert(name.to_owned(), id);
        Ok(())
    })
    .unwrap();
}

/// `base`, `mainline`, and `landed` in a row, then `feature` branched off
/// `base` and an empty working copy on it.
fn branched() -> TestRepo {
    let repo = TestRepo::new();
    for name in ["base", "mainline", "landed"] {
        repo.write(&format!("{name}.txt"), "x\n");
        repo.butter(&["describe", "-m", name]);
        repo.butter(&["new"]);
    }
    repo.butter(&["new", "-r", "@---"]);
    repo.write("feature.txt", "x\n");
    repo.butter(&["describe", "-m", "feature"]);
    repo
}

#[test]
fn log_draws_branches_as_a_graph() {
    let repo = branched();
    let log = repo.butter(&["log"]);
    assert!(log.contains("├─╯"), "{log}");
    assert!(log.lines().last().unwrap().ends_with(" root"), "{log}");
}

#[test]
fn log_hides_the_trunks_history_and_marks_published_commits() {
    let repo = branched();
    let landed = repo.butter(&["log", "--json", "--all"]);
    let entries: Vec<serde_json::Value> = serde_json::from_str(&landed).unwrap();
    let id_of = |title: &str| -> String {
        entries
            .iter()
            .find(|entry| entry["description"] == title)
            .unwrap()["commit_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    set_remote_bookmark(&repo, "origin", "main", &id_of("landed"));

    let log = repo.butter(&["log"]);
    // The trunk, the commit the feature branches off, and the feature show;
    // the trunk's history between them and the root don't.
    assert!(log.contains("landed") && log.contains("base") && log.contains("feature"));
    assert!(!log.contains("mainline") && !log.contains(" root"), "{log}");
    assert!(log.contains("◆") && log.contains("main@origin"), "{log}");

    let all = repo.butter(&["log", "--all"]);
    assert!(all.contains("mainline") && all.contains(" root"), "{all}");

    let json: Vec<serde_json::Value> =
        serde_json::from_str(&repo.butter(&["log", "--json"])).unwrap();
    let landed = json.iter().find(|e| e["description"] == "landed").unwrap();
    assert_eq!(landed["trunk"], true);
    assert_eq!(landed["published"], true);
    assert_eq!(landed["remote_bookmarks"][0], "main@origin");
    let feature = json.iter().find(|e| e["description"] == "feature").unwrap();
    assert_eq!(feature["published"], false);
    assert_eq!(feature["working_copy"], true);
    assert_eq!(feature["graph"]["node"], "@  ");

    // `trunk` names it as a revision, and the config can choose another.
    let trunk = repo.butter(&["diff", "-r", "trunk", "--summary"]);
    assert_eq!(trunk.trim(), "A landed.txt");
    repo.write(".butter.toml", "[revisions]\ntrunk = \"@-\"\n");
    let trunk = repo.butter(&["diff", "-r", "trunk", "--summary"]);
    assert_eq!(trunk.trim(), "A base.txt");
}

#[test]
fn trunk_falls_back_to_other_remotes_and_bookmark_names() {
    let repo = branched();
    let error = repo.butter_fails(&["diff", "-r", "trunk"]);
    assert!(error.contains("there's no trunk"), "{error}");
    set_remote_bookmark(&repo, "github", "master", "@-");
    let trunk = repo.butter(&["diff", "-r", "trunk", "--summary"]);
    assert_eq!(trunk.trim(), "A base.txt");
}
