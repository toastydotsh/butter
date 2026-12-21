mod common;

#[cfg(unix)]
use std::process::Stdio;

use butter_core::revision::resolve;
use butter_store::Commit;
use common::TestRepo;

fn commit(repo: &TestRepo, revision: &str) -> Commit {
    let core = repo.open();
    let id = resolve(&core, revision).unwrap();
    core.read_commit(&id).unwrap()
}

/// A file's contents in a commit, or `None` if it doesn't have it.
fn file_in(repo: &TestRepo, revision: &str, path: &str) -> Option<String> {
    let core = repo.open();
    let tree = commit(repo, revision).tree;
    let entry = butter_core::tree::lookup(core.store(), &tree, path.as_bytes()).unwrap()?;
    Some(String::from_utf8(core.read_blob(&entry.id).unwrap()).unwrap())
}

fn change(repo: &TestRepo, revision: &str) -> String {
    commit(repo, revision).change_id.to_letters()
}

/// Three commits on one file, `f.txt`, each changing one line, and an
/// empty working copy on top: `add f`, then `change two`, then `change
/// five`.
fn stack() -> TestRepo {
    let repo = TestRepo::new();
    repo.write("f.txt", "one\ntwo\nthree\nfour\nfive\n");
    repo.butter(&["describe", "-m", "add f"]);
    repo.butter(&["new"]);
    repo.write("f.txt", "one\nTWO\nthree\nfour\nfive\n");
    repo.butter(&["describe", "-m", "change two"]);
    repo.butter(&["new"]);
    repo.write("f.txt", "one\nTWO\nthree\nfour\nFIVE\n");
    repo.butter(&["describe", "-m", "change five"]);
    repo.butter(&["new"]);
    repo
}

#[test]
fn editing_an_earlier_commit_carries_its_descendants_along() {
    let repo = stack();
    let five = change(&repo, "@-");
    repo.butter(&["edit", "@--"]);
    // The empty working copy left is dropped.
    assert_eq!(commit(&repo, "@").description, "change two");
    assert_eq!(repo.read("f.txt"), "one\nTWO\nthree\nfour\nfive\n");

    repo.write("f.txt", "ONE\nTWO\nthree\nfour\nfive\n");
    repo.butter(&["status"]);
    assert_eq!(
        file_in(&repo, &five, "f.txt").as_deref(),
        Some("ONE\nTWO\nthree\nfour\nFIVE\n")
    );
    let five_commit = commit(&repo, &five);
    assert_eq!(five_commit.parents, [resolve(&repo.open(), "@").unwrap()]);
}

#[test]
fn a_descendant_that_would_conflict_stays_on_the_earlier_version() {
    let repo = stack();
    let five = change(&repo, "@-");
    repo.butter(&["edit", "@--"]);
    let before = commit(&repo, &five);
    repo.write("f.txt", "one\nTWO\nthree\nfour\nfive?\n");
    let output = repo.command(&["status"]).output().unwrap();
    assert!(output.status.success());
    let warnings = String::from_utf8_lossy(&output.stderr);
    assert!(
        warnings.contains("stays on the earlier version"),
        "{warnings}"
    );
    assert!(warnings.contains("f.txt"), "{warnings}");
    assert_eq!(commit(&repo, &five), before);
}

#[test]
fn squash_moves_changes_into_the_parent_and_drops_what_it_empties() {
    let repo = stack();
    repo.write("g.txt", "g\n");
    repo.write("h.txt", "h\n");
    repo.butter(&["describe", "-m", "two files"]);

    // Only one path: the commit keeps the other.
    repo.butter(&["squash", "g.txt"]);
    assert_eq!(file_in(&repo, "@-", "g.txt").as_deref(), Some("g\n"));
    assert_eq!(file_in(&repo, "@-", "h.txt"), None);
    assert_eq!(commit(&repo, "@").description, "two files");

    // The rest empties it: it's dropped, its description joins the
    // parent's, and a new working copy starts there.
    repo.butter(&["squash"]);
    let parent = commit(&repo, "@-");
    assert_eq!(parent.description, "change five\n\ntwo files");
    assert_eq!(file_in(&repo, "@-", "h.txt").as_deref(), Some("h\n"));
    assert_eq!(commit(&repo, "@").description, "");
    assert!(repo.exists("g.txt") && repo.exists("h.txt"));
}

#[test]
fn squash_into_an_earlier_commit_carries_the_change_through_the_ones_between() {
    let repo = TestRepo::new();
    repo.write("f.txt", "1\n2\n3\n4\n5\n6\n7\n");
    repo.butter(&["describe", "-m", "add f"]);
    let add = change(&repo, "@");
    repo.butter(&["new"]);
    repo.write("f.txt", "1\n2\n3\n4\n5\n6\nseven\n");
    repo.butter(&["describe", "-m", "change seven"]);
    repo.butter(&["new"]);
    repo.write("f.txt", "one\n2\n3\n4\n5\n6\nseven\n");
    repo.butter(&["squash", "--into", &add]);
    assert_eq!(
        file_in(&repo, &add, "f.txt").as_deref(),
        Some("one\n2\n3\n4\n5\n6\n7\n")
    );
    assert_eq!(
        file_in(&repo, "@-", "f.txt").as_deref(),
        Some("one\n2\n3\n4\n5\n6\nseven\n")
    );
    assert_eq!(repo.read("f.txt"), "one\n2\n3\n4\n5\n6\nseven\n");
}
#[test]
fn rebase_moves_a_commit_its_descendants_or_its_branch() {
    let repo = TestRepo::new();
    repo.write("base.txt", "base\n");
    repo.butter(&["describe", "-m", "base"]);
    repo.butter(&["new"]);
    repo.write("a.txt", "a\n");
    repo.butter(&["describe", "-m", "a"]);
    repo.butter(&["new"]);
    repo.write("b.txt", "b\n");
    repo.butter(&["describe", "-m", "b"]);
    let base = change(&repo, "@--");
    let a = change(&repo, "@-");
    let b = change(&repo, "@");
    repo.butter(&["new", "-r", &base]);
    repo.write("side.txt", "side\n");
    repo.butter(&["describe", "-m", "side"]);
    let side = change(&repo, "@");

    // -r: only `a`; `b` goes onto `base`, without `a`'s file.
    repo.butter(&["rebase", "-r", &a, "-d", &side]);
    assert_eq!(
        commit(&repo, &a).parents,
        [resolve(&repo.open(), &side).unwrap()]
    );
    assert_eq!(
        commit(&repo, &b).parents,
        [resolve(&repo.open(), &base).unwrap()]
    );
    assert_eq!(file_in(&repo, &b, "a.txt"), None);
    assert_eq!(file_in(&repo, &a, "side.txt").as_deref(), Some("side\n"));

    // -s: `b` and what's on it.
    repo.butter(&["rebase", "-s", &b, "-d", &a]);
    assert_eq!(
        commit(&repo, &b).parents,
        [resolve(&repo.open(), &a).unwrap()]
    );
    assert_eq!(file_in(&repo, &b, "side.txt").as_deref(), Some("side\n"));

    // -b: the working copy's branch, two commits on `base`, onto `b`.
    repo.butter(&["new", "-r", &base]);
    repo.write("c.txt", "c\n");
    repo.butter(&["describe", "-m", "c"]);
    let c = change(&repo, "@");
    repo.butter(&["new"]);
    repo.write("d.txt", "d\n");
    repo.butter(&["rebase", "-d", &b]);
    assert_eq!(
        commit(&repo, &c).parents,
        [resolve(&repo.open(), &b).unwrap()]
    );
    assert_eq!(
        commit(&repo, "@").parents,
        [resolve(&repo.open(), &c).unwrap()]
    );
    assert_eq!(repo.read("b.txt"), "b\n");
    assert_eq!(repo.read("d.txt"), "d\n");

    // Onto its own descendant is refused.
    let error = repo.butter_fails(&["rebase", "-s", &base, "-d", &b]);
    assert!(error.contains("descendants"), "{error}");
}

#[test]
fn a_conflicting_rebase_changes_nothing() {
    let repo = stack();
    let ops = repo.butter(&["op", "log"]);
    let error = repo.butter_fails(&["rebase", "-r", "@--", "-d", "root"]);
    assert!(error.contains("would conflict in f.txt"), "{error}");
    assert_eq!(repo.butter(&["op", "log"]), ops);
}

#[test]
fn abandon_drops_a_commit_and_its_changes_from_what_was_built_on_it() {
    let repo = stack();
    repo.butter(&["bookmark", "set", "two", "-r", "@--"]);
    let five = change(&repo, "@-");
    // `change five` would conflict without `change two`'s line, so drop
    // `change five` first, then `change two`.
    repo.butter(&["abandon", &five]);
    assert_eq!(repo.read("f.txt"), "one\nTWO\nthree\nfour\nfive\n");
    assert_eq!(commit(&repo, "@-").description, "change two");

    repo.butter(&["abandon", "@-"]);
    assert_eq!(commit(&repo, "@-").description, "add f");
    assert_eq!(repo.read("f.txt"), "one\ntwo\nthree\nfour\nfive\n");
    // Its bookmark went to its parent.
    let list = repo.butter(&["bookmark", "list"]);
    assert!(list.contains("two"), "{list}");
    assert_eq!(
        resolve(&repo.open(), "two").unwrap(),
        resolve(&repo.open(), "@-").unwrap()
    );

    // Dropping the working copy starts a new one where it was.
    repo.write("f.txt", "scratch\n");
    repo.butter(&["abandon"]);
    assert_eq!(commit(&repo, "@").description, "");
    assert_eq!(repo.read("f.txt"), "one\ntwo\nthree\nfour\nfive\n");
    repo.butter(&["undo"]);
    assert_eq!(repo.read("f.txt"), "scratch\n");
}

#[test]
fn absorb_moves_each_hunk_to_the_commit_that_wrote_its_lines() {
    let repo = stack();
    let add = change(&repo, "@---");
    let two = change(&repo, "@--");
    let five = change(&repo, "@-");
    repo.write("f.txt", "one\nTwo!\nthree\nfour\nFive!\nnew last line\n");
    repo.write("other.txt", "other\n");
    let output = repo.butter(&["absorb"]);
    assert!(output.contains("change two: f.txt"), "{output}");
    assert!(output.contains("change five: f.txt"), "{output}");

    assert_eq!(
        file_in(&repo, &two, "f.txt").as_deref(),
        Some("one\nTwo!\nthree\nfour\nfive\n")
    );
    assert_eq!(
        file_in(&repo, &five, "f.txt").as_deref(),
        Some("one\nTwo!\nthree\nfour\nFive!\nnew last line\n")
    );
    assert_eq!(
        file_in(&repo, &add, "f.txt").as_deref(),
        Some("one\ntwo\nthree\nfour\nfive\n")
    );
    // A new file has no lines below to go to, so it stays.
    assert_eq!(file_in(&repo, "@", "other.txt").as_deref(), Some("other\n"));
    assert_eq!(file_in(&repo, "@-", "other.txt"), None);
    assert_eq!(
        repo.read("f.txt"),
        "one\nTwo!\nthree\nfour\nFive!\nnew last line\n"
    );
}

#[test]
#[cfg(unix)]
fn describe_takes_the_description_from_an_editor_or_standard_input() {
    let repo = stack();
    let editor = repo.root.join("../editor.sh");
    std::fs::write(
        &editor,
        "#!/bin/sh\ngrep -q '^change five' \"$1\" || exit 1\n{ echo 'Edited by a program'; tail -n +2 \"$1\"; } > \"$1.new\"\nmv \"$1.new\" \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let output = repo
        .command(&["describe", "@-"])
        .env("BUTTER_EDITOR", &editor)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(commit(&repo, "@-").description, "Edited by a program");

    // An editor that fails changes nothing.
    let output = repo
        .command(&["describe", "@-"])
        .env("BUTTER_EDITOR", "false")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(commit(&repo, "@-").description, "Edited by a program");

    let mut piped = repo.std_command(&["describe", "--stdin"]);
    piped.stdin(Stdio::piped()).stdout(Stdio::null());
    let mut child = piped.spawn().unwrap();
    std::io::Write::write_all(
        &mut child.stdin.take().unwrap(),
        b"From a pipe\n\nWith a body.\n",
    )
    .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(
        commit(&repo, "@").description,
        "From a pipe\n\nWith a body."
    );

    // No editor and no terminal: it says what to do rather than wait.
    let output = repo
        .std_command(&["describe"])
        .env_remove("BUTTER_EDITOR")
        .env_remove("VISUAL")
        .env_remove("EDITOR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("--stdin"), "{error}");
}

#[test]
fn another_workspaces_commits_are_left_to_it() {
    let repo = stack();
    repo.butter(&["workspace", "add", "agent"]);
    let path = std::path::PathBuf::from(repo.butter(&["w", "path", "agent"]).trim_end());
    let theirs = {
        let core = repo.open();
        core.view().workspaces["agent"].commit
    };
    let theirs_hex = theirs.to_hex();

    // Its working copy can't be rewritten from here.
    let error = repo.butter_fails(&["abandon", &theirs_hex]);
    assert!(
        error.contains("working copy of workspace \"agent\""),
        "{error}"
    );
    let error = repo.butter_fails(&["edit", &theirs_hex]);
    assert!(
        error.contains("working copy of workspace \"agent\""),
        "{error}"
    );

    // What it's built on can be, but it stays on the old version until it
    // moves itself.
    repo.butter(&["describe", "@--", "-m", "renamed"]);
    assert_eq!(repo.open().view().workspaces["agent"].commit, theirs);
    let status = repo.butter_in(&path, &["status"]);
    assert!(status.contains("Working copy"), "{status}");
}

#[test]
fn moving_away_what_was_built_on_an_edited_commit_keeps_it_visible() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a\n");
    repo.butter(&["describe", "-m", "a"]);
    let a = change(&repo, "@");
    repo.butter(&["new"]);
    repo.write("b.txt", "b\n");
    repo.butter(&["describe", "-m", "b"]);
    let b = change(&repo, "@");
    repo.butter(&["new"]);
    repo.butter(&["edit", &a]);
    repo.butter(&["rebase", "-s", &b, "-d", "root"]);
    repo.write("other.txt", "edited\n");
    repo.butter(&["status"]);
    let log = repo.butter(&["log"]);
    assert!(log.contains(&a[..8]), "{log}");
    assert_eq!(
        file_in(&repo, "@", "other.txt").as_deref(),
        Some("edited\n")
    );
}
#[test]
fn the_commit_a_rebase_moves_off_stays_visible() {
    let repo = TestRepo::new();
    for name in ["a", "b", "c"] {
        repo.write(&format!("{name}.txt"), "x\n");
        repo.butter(&["describe", "-m", name]);
        if name != "c" {
            repo.butter(&["new"]);
        }
    }
    let a = change(&repo, "@--");
    let b = change(&repo, "@-");
    repo.butter(&["rebase", "-s", "@", "-d", &a]);
    let log = repo.butter(&["log"]);
    assert!(log.contains(&b[..8]), "{log}");
    assert_eq!(change(&repo, &b[..8]), b);

    // Moving one commit off the middle of a stack leaves its parent visible
    // too, now with nothing on it.
    repo.butter(&["undo"]);
    repo.butter(&["rebase", "-r", &b, "-d", "root"]);
    let log = repo.butter(&["log"]);
    assert!(log.contains(&a[..8]) && log.contains(&b[..8]), "{log}");
}

#[test]
fn descendants_follow_an_edit_after_an_abandon_or_squash() {
    // Abandoning the two commits between leaves the working copy on `add f`.
    let repo = stack();
    let add = change(&repo, "@---");
    let five = change(&repo, "@-");
    repo.write("x.txt", "x\n");
    repo.butter(&["abandon", &five]);
    repo.butter(&["abandon", "@-"]);
    let top = change(&repo, "@");
    repo.butter(&["edit", &add]);
    repo.write("g.txt", "g\n");
    repo.butter(&["status"]);
    assert_eq!(file_in(&repo, &top, "g.txt").as_deref(), Some("g\n"));
    assert_eq!(
        commit(&repo, &top).parents,
        [resolve(&repo.open(), &add).unwrap()]
    );

    // Squashing the working copy into its parent, then building on it.
    let repo = stack();
    repo.write("h.txt", "h\n");
    repo.butter(&["squash"]);
    let parent = change(&repo, "@-");
    repo.write("i.txt", "i\n");
    repo.butter(&["new"]);
    let built = change(&repo, "@-");
    repo.butter(&["edit", &parent]);
    repo.write("j.txt", "j\n");
    repo.butter(&["status"]);
    assert_eq!(file_in(&repo, &built, "j.txt").as_deref(), Some("j\n"));
}
#[test]
fn absorb_leaves_another_workspaces_commit_alone() {
    let repo = stack();
    repo.butter(&["workspace", "add", "agent"]);
    let theirs = repo.open().view().workspaces["agent"].commit.to_hex();
    let error = repo.butter_fails(&["absorb", "-r", &theirs]);
    assert!(
        error.contains("working copy of workspace \"agent\""),
        "{error}"
    );
}

#[test]
fn rebasing_onto_the_working_copy_carries_the_moved_commits_along_after() {
    let repo = TestRepo::new();
    repo.write("a.txt", "a\n");
    repo.butter(&["describe", "-m", "a"]);
    repo.butter(&["new"]);
    repo.write("b.txt", "b\n");
    repo.butter(&["describe", "-m", "b"]);
    let b = change(&repo, "@");
    repo.butter(&["new", "-r", "@-"]);
    repo.write("w.txt", "w\n");
    repo.butter(&["describe", "-m", "w"]);
    repo.butter(&["rebase", "-s", &b, "-d", "@"]);
    repo.write("w.txt", "w2\n");
    repo.butter(&["status"]);
    assert_eq!(file_in(&repo, &b, "w.txt").as_deref(), Some("w2\n"));
    assert_eq!(
        commit(&repo, &b).parents,
        [resolve(&repo.open(), "@").unwrap()]
    );
}
