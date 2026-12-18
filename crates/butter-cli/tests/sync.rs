mod common;

use std::net::TcpListener;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::TestRepo;

/// Kills the child when dropped, so a failed assertion doesn't leave it
/// waiting on the host.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs `butter status` in `repo`, failing the test if it doesn't finish
/// in time.
fn status_finishes(repo: &TestRepo) {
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
    let exit = finished.expect("status waited for a command waiting on a host");
    assert!(exit.success());
}

#[test]
fn commands_waiting_on_a_host_let_others_use_the_workspace() {
    let repo = TestRepo::new();
    // A host that accepts connections and never answers.
    let host = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}/r", host.local_addr().unwrap().port());
    repo.butter(&["remote", "add", "origin", &url]);
    repo.butter(&["bookmark", "set", "main"]);
    // Signing in picks this key before asking the host for a challenge; the
    // host never answers, so it's never signed with.
    let ssh = repo.home.join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::write(
        ssh.join("id_ed25519.pub"),
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtkHRpKJjvL9GaoIgN86V9wP3Q6YyoD8y6R1z3wF0wK\n",
    )
    .unwrap();
    std::fs::write(ssh.join("id_ed25519"), "a stand-in private key\n").unwrap();

    let commands: [&[&str]; 3] = [
        &["fetch"],
        &["push", "-b", "main"],
        &["remote", "clean", "origin"],
    ];
    for args in commands {
        let mut waiting = KillOnDrop(
            repo.std_command(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        // Once it's connected, it's past its snapshot and waiting. A
        // command that fails first would leave this waiting, so it's
        // checked for.
        host.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let connection = loop {
            match host.accept() {
                Ok((connection, _)) => break connection,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("{err}"),
            }
            assert!(
                waiting.0.try_wait().unwrap().is_none(),
                "butter {args:?} stopped before reaching the host"
            );
            assert!(
                Instant::now() < deadline,
                "butter {args:?} never reached the host"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        status_finishes(&repo);
        drop(waiting);
        drop(connection);
    }
}
