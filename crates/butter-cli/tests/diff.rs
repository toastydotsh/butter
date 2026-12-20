mod common;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use common::TestRepo;

#[test]
fn shows_added_modified_and_deleted_files() {
    let repo = TestRepo::new();
    repo.write("keep.txt", "one\ntwo\nthree\n");
    repo.write("gone.txt", "bye\n");
    repo.butter(&["new"]);
    repo.write("keep.txt", "one\n2\nthree\n");
    fs::remove_file(repo.root.join("gone.txt")).unwrap();
    repo.write("new.txt", "hello\n");

    let diff = repo.butter(&["diff"]);
    assert_eq!(
        diff,
        "diff gone.txt\n\
         deleted file\n\
         --- a/gone.txt\n\
         +++ /dev/null\n\
         @@ -1 +0,0 @@\n\
         -bye\n\
         diff keep.txt\n\
         --- a/keep.txt\n\
         +++ b/keep.txt\n\
         @@ -1,3 +1,3 @@\n \
         one\n\
         -two\n\
         +2\n \
         three\n\
         diff new.txt\n\
         new file\n\
         --- /dev/null\n\
         +++ b/new.txt\n\
         @@ -0,0 +1 @@\n\
         +hello\n"
    );

    let summary = repo.butter(&["diff", "--summary"]);
    assert_eq!(summary, "D gone.txt\nM keep.txt\nA new.txt\n");

    let previous = repo.butter(&["diff", "-r", "@-", "--summary"]);
    assert_eq!(previous, "A gone.txt\nA keep.txt\n");
}

#[test]
#[cfg(unix)]
fn shows_binary_files_and_mode_changes() {
    let repo = TestRepo::new();
    repo.write("script", "#!/bin/sh\n");
    fs::write(repo.root.join("image"), b"\x89PNG\0\x01").unwrap();
    repo.butter(&["new"]);
    fs::set_permissions(repo.root.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.root.join("image"), b"\x89PNG\0\x02").unwrap();

    let diff = repo.butter(&["diff"]);
    assert_eq!(
        diff,
        "diff image\nBinary file image differs\n\
         diff script\nchanged from file to executable file\n"
    );
}

#[test]
fn a_diff_waiting_on_its_reader_lets_other_commands_run() {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let repo = TestRepo::new();
    // Far more than a pipe holds, so the diff blocks writing it.
    let big: String = (0..40_000).map(|line| format!("line {line}\n")).collect();
    repo.write("big.txt", &big);

    let mut diff = repo
        .std_command(&["diff"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Once it prints, it's done with the workspace.
    let mut first = [0; 1];
    diff.stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut first)
        .expect("diff printed nothing; see its errors above");

    let mut status = repo
        .std_command(&["status"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let finished = loop {
        if let Some(exit) = status.try_wait().unwrap() {
            break Some(exit);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = status.kill();
    diff.kill().unwrap();
    diff.wait().unwrap();
    let exit = finished.expect("status waited for the diff that was printing");
    assert!(exit.success());
}
