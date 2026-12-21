use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use butter_store::{EntryKind, ObjectId, Signature, Timestamp};

use super::*;
use crate::repo::Repo;

/// A directory for a test, with an empty Git config so the user's own,
/// such as commit signing, doesn't apply.
struct Scratch {
    dir: tempfile::TempDir,
    config: PathBuf,
}

impl Scratch {
    fn new() -> Scratch {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gitconfig");
        fs::write(&config, "").unwrap();
        Scratch { dir, config }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn git_command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", &self.config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Ada")
            .env("GIT_AUTHOR_EMAIL", "ada@example.com")
            .env("GIT_AUTHOR_DATE", "1767323045 +0100")
            .env("GIT_COMMITTER_NAME", "Ada")
            .env("GIT_COMMITTER_EMAIL", "ada@example.com")
            .env("GIT_COMMITTER_DATE", "1767323045 +0100");
        command
    }

    /// Runs git and returns what it printed, trimmed.
    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.git_command(dir, args).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned()
    }

    /// A new Git repository at `name`, on `main`, with the history the
    /// fast-import `stream` gives it. Its files aren't checked out.
    fn git_repo(&self, name: &str, stream: &str) -> PathBuf {
        let dir = self.path(name);
        fs::create_dir_all(&dir).unwrap();
        self.git(&dir, &["init", "-q", "-b", "main"]);
        let mut child = self
            .git_command(&dir, &["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), stream.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        dir
    }
}

/// A `data` command holding `text`.
fn data(text: &str) -> String {
    format!("data {}\n{text}", text.len())
}

fn commit(reference: &str, mark: u32, message: &str, rest: &str) -> String {
    let who = "Ada <ada@example.com> 1767323045 +0100";
    format!(
        "commit {reference}\nmark :{mark}\nauthor {who}\ncommitter {who}\n{}\n{rest}\n",
        data(message)
    )
}

fn blob(mark: u32, contents: &str) -> String {
    format!("blob\nmark :{mark}\n{}\n", data(contents))
}

/// A name that needs quoting in a fast-import stream. Git refuses it on
/// Windows, where no file can be named so.
const ODD_NAME: Option<&str> = if cfg!(windows) {
    None
} else {
    Some("odd \"name\"\nwith a line break")
};

/// History with a merge, two roots, a lightweight and an annotated tag, a
/// symlink, an executable, a file that becomes a directory and the
/// reverse, and, except on Windows, a path that needs quoting.
fn varied_history() -> String {
    let odd = match ODD_NAME {
        Some(name) => {
            let quoted = String::from_utf8(quote_path(name.as_bytes())).unwrap();
            format!("M 100644 :1 {quoted}\n")
        }
        None => String::new(),
    };
    [
        blob(1, "hello\n"),
        blob(2, "#!/bin/sh\n"),
        blob(3, "hello.txt"),
        blob(4, "side\n"),
        commit(
            "refs/heads/main",
            10,
            "First\n\nWith a body.\n",
            &format!(
                "M 100644 :1 hello.txt\nM 100755 :2 bin/run\nM 120000 :3 link\n\
                 {odd}M 100644 :1 x\n"
            ),
        ),
        commit(
            "refs/heads/main",
            11,
            "x becomes a directory\n",
            "from :10\nD x\nM 100644 :1 x/inside\nD bin/run\nM 100755 :2 renamed\n",
        ),
        commit(
            "refs/heads/side",
            12,
            "Side\n",
            "from :10\nM 100644 :4 side.txt\n",
        ),
        commit(
            "refs/heads/side",
            15,
            "bin becomes a file\n",
            "from :12\nD bin/run\nM 100644 :1 bin\n",
        ),
        commit(
            "refs/heads/main",
            13,
            "Merge side\n",
            "from :11\nmerge :12\nM 100644 :4 side.txt\n",
        ),
        "reset refs/heads/orphan\n".to_owned(),
        commit(
            "refs/heads/orphan",
            14,
            "Orphan\n",
            "M 100644 :1 only.txt\n",
        ),
        "reset refs/tags/light\nfrom :12\n\n".to_owned(),
        format!(
            "tag annotated\nfrom :13\ntagger Ada <ada@example.com> 1767323045 +0000\n{}\n",
            data("Release!\n")
        ),
    ]
    .concat()
}

fn import_quietly(dir: &Path) -> Imported {
    import(dir, None, &mut |_, _| {}).unwrap()
}

fn export_quietly(repo: &Repo, dir: &Path) -> Exported {
    export(repo, dir, &mut |_, _| {}).unwrap()
}

#[test]
fn importing_then_exporting_gives_back_the_same_commits() {
    let scratch = Scratch::new();
    let source = scratch.git_repo("source", &varied_history());
    let imported = import_quietly(&source);
    assert_eq!(imported.commits, 6);
    assert_eq!(imported.bookmarks, 3);
    assert_eq!(imported.releases, 2);
    assert!(imported.warnings.is_empty(), "{:?}", imported.warnings);

    let target = scratch.path("target");
    let exported = export_quietly(&imported.repo, &target);
    assert!(exported.created);
    assert_eq!(exported.commits, 6);
    assert_eq!(exported.head.as_deref(), Some("main"));

    let refs = |dir: &Path| {
        scratch.git(
            dir,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads",
            ],
        )
    };
    assert_eq!(refs(&target), refs(&source));
    for tag in ["annotated", "light^{commit}"] {
        assert_eq!(
            scratch.git(&target, &["rev-parse", tag]),
            scratch.git(&source, &["rev-parse", tag])
        );
    }
    // A new, empty directory gets main's files. Git checked them out with
    // the system's config, such as Windows' line endings, so it's asked
    // with that config too.
    let status = Command::new("git")
        .arg("-C")
        .arg(&target)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.status.success());
    assert_eq!(String::from_utf8_lossy(&status.stdout), "");
    let side = fs::read_to_string(target.join("side.txt")).unwrap();
    assert_eq!(side.trim_end(), "side");
    assert!(
        !scratch
            .git(&target, &["for-each-ref", "refs/butter"])
            .contains("export")
    );
}

#[test]
fn an_import_records_branches_tags_and_files_as_butter_has_them() {
    let scratch = Scratch::new();
    let source = scratch.git_repo("source", &varied_history());
    let imported = import_quietly(&source);
    let repo = &imported.repo;
    let main = repo.view().bookmarks["main"];
    assert_eq!(imported.head, Some(main));

    let merge = repo.read_commit(&main).unwrap();
    assert_eq!(merge.description, "Merge side");
    assert_eq!(merge.parents.len(), 2);
    assert_eq!(merge.author.timestamp.tz_offset_minutes, 60);
    let files = crate::tree::flatten(repo.store(), &merge.tree).unwrap();
    let names: Vec<String> = files
        .keys()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    let mut expected = vec!["hello.txt", "link", "renamed", "side.txt", "x/inside"];
    expected.extend(ODD_NAME);
    expected.sort();
    assert_eq!(names, expected);
    assert_eq!(files[&b"link"[..]].kind, EntryKind::Symlink);
    assert_eq!(files[&b"renamed"[..]].kind, EntryKind::Executable);

    let side = repo.read_commit(&repo.view().bookmarks["side"]).unwrap();
    let bin = crate::tree::lookup(repo.store(), &side.tree, b"bin").unwrap();
    assert_eq!(bin.map(|file| file.kind), Some(EntryKind::File));
    let first = repo.read_commit(&side.parents[0]).unwrap();
    let first = repo.read_commit(&first.parents[0]).unwrap();
    assert_eq!(first.description, "First\n\nWith a body.");
    assert_eq!(first.parents, [ObjectId::ROOT]);

    let releases = crate::release::list(repo).unwrap();
    let names: Vec<&str> = releases.iter().map(|r| r.release.name.as_str()).collect();
    assert_eq!(names, ["annotated", "light"]);
    assert_eq!(releases[0].release.message, "Release!");
    assert_eq!(releases[0].release.commit, main);

    // The working copy starts on HEAD's commit.
    let working_copy = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap();
    assert_eq!(working_copy.parents, [main]);
    assert_eq!(working_copy.tree, merge.tree);
}

#[test]
fn importing_again_makes_the_same_change_ids() {
    let scratch = Scratch::new();
    let history = varied_history();
    let change_of_main = |name: &str| {
        let imported = import_quietly(&scratch.git_repo(name, &history));
        let main = imported.repo.view().bookmarks["main"];
        imported.repo.read_commit(&main).unwrap().change_id
    };
    assert_eq!(change_of_main("one"), change_of_main("two"));
}

#[test]
fn changes_git_hasnt_committed_land_in_the_working_copy() {
    let scratch = Scratch::new();
    let source = scratch.path("source");
    fs::create_dir_all(&source).unwrap();
    scratch.git(&source, &["init", "-q", "-b", "main"]);
    fs::write(source.join(".gitignore"), "*.log\n").unwrap();
    fs::write(source.join("kept.txt"), "one\n").unwrap();
    fs::write(source.join("forced.log"), "tracked anyway\n").unwrap();
    scratch.git(&source, &["add", ".gitignore", "kept.txt"]);
    scratch.git(&source, &["add", "-f", "forced.log"]);
    scratch.git(&source, &["commit", "-q", "-m", "Start"]);
    fs::write(source.join("kept.txt"), "two\n").unwrap();
    fs::write(source.join("new.txt"), "new\n").unwrap();

    let mut repo = import_quietly(&source).repo;
    crate::working_copy::snapshot(&mut repo).unwrap();
    let working_copy = repo
        .read_commit(&repo.working_copy_commit_id().unwrap())
        .unwrap();
    let parent = repo.read_commit(&working_copy.parents[0]).unwrap();
    assert_eq!(parent.description, "Start");
    let changes = crate::diff::diff_trees(repo.store(), &parent.tree, &working_copy.tree).unwrap();
    let changed: Vec<&[u8]> = changes
        .iter()
        .map(|change| change.path.as_slice())
        .collect();
    assert_eq!(changed, [&b"kept.txt"[..], b"new.txt"]);
    assert!(
        crate::tree::lookup(repo.store(), &working_copy.tree, b"forced.log")
            .unwrap()
            .is_some()
    );
    // Git's repository is as it was.
    assert_eq!(
        scratch.git(&source, &["status", "--porcelain"]),
        " M kept.txt\n?? new.txt"
    );
}

#[test]
fn an_import_leaves_out_what_butter_cant_track() {
    let scratch = Scratch::new();
    let history = [
        blob(1, "x\n"),
        commit(
            "refs/heads/main",
            2,
            "Odd files\n",
            "M 100644 :1 ok.txt\nM 100644 :1 .jj/working_copy\n\
             M 160000 0123456789012345678901234567890123456789 vendor/lib\n",
        ),
        "reset refs/tags/12345\nfrom :2\n\n".to_owned(),
    ]
    .concat();
    let imported = import_quietly(&scratch.git_repo("source", &history));
    let tree = imported
        .repo
        .read_commit(&imported.head.unwrap())
        .unwrap()
        .tree;
    let files = crate::tree::flatten(imported.repo.store(), &tree).unwrap();
    assert_eq!(files.keys().collect::<Vec<_>>(), [b"ok.txt"]);
    assert_eq!(imported.warnings.len(), 3, "{:?}", imported.warnings);
    assert!(
        imported
            .warnings
            .iter()
            .any(|w| w.contains("vendor/lib: butter doesn't have submodules"))
    );
    assert!(
        imported
            .warnings
            .iter()
            .any(|w| w.contains(".jj/working_copy"))
    );
    assert!(imported.warnings.iter().any(|w| w.contains("tag 12345")));
}

#[test]
fn files_a_large_file_pattern_names_import_as_large_files() {
    let scratch = Scratch::new();
    let history = [
        blob(1, "not really large\n"),
        commit(
            "refs/heads/main",
            2,
            "Assets\n",
            "M 100644 :1 art.bin\nM 100644 :1 notes.txt\n",
        ),
    ]
    .concat();
    let source = scratch.git_repo("source", &history);
    fs::write(
        source.join(".butter.toml"),
        "[large_files]\npatterns = [\"*.bin\"]\n",
    )
    .unwrap();
    let imported = import_quietly(&source);
    let tree = imported
        .repo
        .read_commit(&imported.head.unwrap())
        .unwrap()
        .tree;
    let files = crate::tree::flatten(imported.repo.store(), &tree).unwrap();
    assert_eq!(files[&b"art.bin"[..]].kind, EntryKind::LargeFile);
    assert_eq!(files[&b"notes.txt"[..]].kind, EntryKind::File);
    assert_eq!(files[&b"art.bin"[..]].id, files[&b"notes.txt"[..]].id);

    // Git gets the contents back as an ordinary file.
    let target = scratch.path("target");
    export_quietly(&imported.repo, &target);
    assert_eq!(
        scratch.git(&target, &["rev-parse", "main"]),
        scratch.git(&source, &["rev-parse", "main"])
    );
}

#[test]
fn an_import_refuses_a_butter_repository() {
    let scratch = Scratch::new();
    let source = scratch.git_repo("source", &varied_history());
    drop(Repo::init(&source, None).unwrap());
    assert!(matches!(
        import(&source, None, &mut |_, _| {}),
        Err(Error::AlreadyExists(_))
    ));
}

#[test]
fn importing_an_empty_git_repository_makes_an_empty_one() {
    let scratch = Scratch::new();
    let source = scratch.path("source");
    fs::create_dir_all(&source).unwrap();
    scratch.git(&source, &["init", "-q"]);
    let imported = import_quietly(&source);
    assert_eq!(imported.commits, 0);
    assert_eq!(imported.head, None);
    assert!(imported.repo.view().bookmarks.is_empty());
}

#[test]
fn an_export_needs_a_bookmark_or_release() {
    let scratch = Scratch::new();
    fs::create_dir_all(scratch.path("repo")).unwrap();
    let repo = Repo::init(&scratch.path("repo"), None).unwrap();
    let target = scratch.path("target");
    assert!(matches!(
        export(&repo, &target, &mut |_, _| {}),
        Err(Error::Git(_))
    ));
    assert!(!target.exists());
}

#[test]
fn exporting_again_replaces_moved_branches_and_resets_the_index() {
    let scratch = Scratch::new();
    let source = scratch.git_repo("source", &varied_history());
    let mut repo = import_quietly(&source).repo;
    let target = scratch.path("target");
    export_quietly(&repo, &target);
    let first_main = scratch.git(&target, &["rev-parse", "main"]);

    // Move main back to its first parent, which isn't a fast-forward.
    let main = repo.view().bookmarks["main"];
    let parent = repo.read_commit(&main).unwrap().parents[0];
    crate::bookmark::set(&mut repo, "main", parent).unwrap();
    let exported = export_quietly(&repo, &target);
    assert!(!exported.created);
    assert_eq!(
        scratch.git(&target, &["rev-parse", "main"]),
        scratch.git(&target, &["rev-parse", &format!("{first_main}^1")])
    );
    // The index follows the branch: side.txt isn't staged as deleted.
    let staged = scratch.git(&target, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "");
}

#[test]
fn an_export_counts_work_no_bookmark_leads_to() {
    let scratch = Scratch::new();
    let source = scratch.git_repo("source", &varied_history());
    let mut repo = import_quietly(&source).repo;
    let main = repo.view().bookmarks["main"];
    crate::rewrite::new_on(&mut repo, main, "Unfinished".to_owned()).unwrap();
    let exported = export_quietly(&repo, &scratch.path("target"));
    assert_eq!(exported.left_out, 1);
}

#[test]
fn reads_and_writes_identities_as_git_does() {
    let ident = parse_ident(b"Ada Lovelace <ada@example.com> 1767323045 -0530");
    assert_eq!(
        ident,
        Signature {
            name: "Ada Lovelace".to_owned(),
            email: "ada@example.com".to_owned(),
            timestamp: Timestamp {
                millis: 1_767_323_045_000,
                tz_offset_minutes: -330,
            },
        }
    );
    assert_eq!(
        format_ident(&ident),
        "Ada Lovelace <ada@example.com> 1767323045 -0530"
    );
    let nameless = parse_ident(b"<a@b> 0 +0000");
    assert_eq!(nameless.name, "");
    assert_eq!(format_ident(&nameless), "<a@b> 0 +0000");
    let odd = Signature {
        name: "Eve <evil>\n".to_owned(),
        email: "e@x".to_owned(),
        timestamp: Timestamp {
            millis: -1500,
            tz_offset_minutes: 0,
        },
    };
    assert_eq!(format_ident(&odd), "Eve evil <e@x> -2 +0000");
}

#[test]
fn quotes_paths_as_git_reads_them() {
    for path in [
        &b"plain name.txt"[..],
        b"\"starts with a quote",
        b"line\nbreak",
        b"tab\tand\\backslash",
        b"bell\x07",
        "caf\u{e9}".as_bytes(),
    ] {
        assert_eq!(unquote_path(&quote_path(path)).unwrap(), path);
    }
    assert_eq!(quote_path(b"plain name.txt"), b"plain name.txt");
    assert_eq!(
        unquote_path(b"\"caf\\303\\251\"").unwrap(),
        "caf\u{e9}".as_bytes()
    );
}

#[test]
fn commits_only_a_left_out_ref_leads_to_stay_visible() {
    let scratch = Scratch::new();
    let history = [
        blob(1, "x\n"),
        commit("refs/heads/main", 2, "Base\n", "M 100644 :1 base.txt\n"),
        "reset refs/heads/feat#1\n".to_owned(),
        commit(
            "refs/heads/feat#1",
            3,
            "Feature\n",
            "M 100644 :1 feature.txt\n",
        ),
        "reset refs/tags/20240101\n".to_owned(),
        commit(
            "refs/tags/20240101",
            4,
            "Dated\n",
            "M 100644 :1 dated.txt\n",
        ),
    ]
    .concat();
    let source = scratch.git_repo("source", &history);
    scratch.git(&source, &["tag", "-a", "-m", "Build", "v1.0+build", "main"]);
    let imported = import_quietly(&source);
    assert_eq!(imported.warnings.len(), 3, "{:?}", imported.warnings);
    let visible = crate::revision::visible_commits(&imported.repo).unwrap();
    let titles: BTreeSet<String> = visible
        .iter()
        .map(|(_, commit)| commit.description.clone())
        .collect();
    for title in ["Base", "Feature", "Dated"] {
        assert!(titles.contains(title), "{titles:?}");
    }
}

#[test]
fn a_file_that_becomes_a_submodule_is_gone_from_then_on() {
    let scratch = Scratch::new();
    let history = [
        blob(1, "x\n"),
        commit(
            "refs/heads/main",
            2,
            "File\n",
            "M 100644 :1 sub\nM 100644 :1 kept\n",
        ),
        commit(
            "refs/heads/main",
            3,
            "Submodule\n",
            "from :2\nM 160000 0123456789012345678901234567890123456789 sub\n",
        ),
    ]
    .concat();
    let imported = import_quietly(&scratch.git_repo("source", &history));
    let tree = imported
        .repo
        .read_commit(&imported.head.unwrap())
        .unwrap()
        .tree;
    let files = crate::tree::flatten(imported.repo.store(), &tree).unwrap();
    assert_eq!(files.keys().collect::<Vec<_>>(), [b"kept"]);
}

#[test]
fn a_tag_of_a_tag_names_the_commit_it_leads_to() {
    let scratch = Scratch::new();
    let source = scratch.git_repo("source", &varied_history());
    scratch.git(&source, &["tag", "-a", "-m", "Outer", "outer", "annotated"]);
    let imported = import_quietly(&source);
    let outer = crate::release::get(&imported.repo, "outer")
        .unwrap()
        .unwrap();
    assert_eq!(outer.release.commit, imported.repo.view().bookmarks["main"]);
    assert_eq!(outer.release.message, "Outer");
}

#[test]
fn a_stopped_import_is_never_taken_for_a_finished_one() {
    let scratch = Scratch::new();
    let source = scratch.git_repo("source", &varied_history());
    drop(Repo::init(&source, None).unwrap());
    fs::write(source.join(".butter").join(crate::repo::IMPORTING_FILE), "").unwrap();
    assert!(matches!(
        Repo::open(&source, None, &mut || {}),
        Err(Error::IncompleteImport(_))
    ));
    assert!(matches!(
        import(&source, None, &mut |_, _| {}),
        Err(Error::IncompleteImport(_))
    ));
}

#[test]
fn an_export_refuses_refs_git_cant_hold_together_before_writing() {
    let scratch = Scratch::new();
    let source = scratch.git_repo("source", &varied_history());
    let mut repo = import_quietly(&source).repo;
    let main = repo.view().bookmarks["main"];
    crate::bookmark::set(&mut repo, "main/next", main).unwrap();
    let target = scratch.path("target");
    let refused = export(&repo, &target, &mut |_, _| {});
    assert!(
        matches!(&refused, Err(Error::Git(message)) if message.contains("refs/heads/main/next"))
    );
    assert!(!target.exists());

    // Against a branch Git has, too.
    crate::bookmark::delete(&mut repo, "main/next").unwrap();
    crate::bookmark::set(&mut repo, "side/new", main).unwrap();
    let before = scratch.git(&source, &["for-each-ref"]);
    assert!(matches!(
        export(&repo, &source, &mut |_, _| {}),
        Err(Error::Git(_))
    ));
    assert_eq!(scratch.git(&source, &["for-each-ref"]), before);
}

#[test]
fn an_export_says_which_large_file_is_missing() {
    let scratch = Scratch::new();
    let history = [
        blob(1, "pretend this is big\n"),
        commit("refs/heads/main", 2, "Asset\n", "M 100644 :1 art.bin\n"),
    ]
    .concat();
    let source = scratch.git_repo("source", &history);
    fs::write(
        source.join(".butter.toml"),
        "[large_files]\npatterns = [\"*.bin\"]\n",
    )
    .unwrap();
    let repo = import_quietly(&source).repo;
    let large = repo.repo_dir().join("store/large");
    fs::remove_dir_all(&large).unwrap();
    fs::create_dir(&large).unwrap();
    assert!(matches!(
        export(&repo, &scratch.path("target"), &mut |_, _| {}),
        Err(Error::LargeFileMissing(path)) if path == "art.bin"
    ));
}
