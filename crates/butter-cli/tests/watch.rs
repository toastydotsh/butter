mod common;

use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use common::TestRepo;

/// Runs `butter watch` until its output contains `wanted`.
#[cfg(unix)]
fn wait_for(repo: &TestRepo, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let output = repo.butter(&["watch"]);
        if output.contains(wanted) {
            return;
        }
        assert!(Instant::now() < deadline, "never saw {wanted:?}: {output}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
// Windows has no watcher yet.
#[cfg(unix)]
fn commands_start_a_watcher_and_butter_watch_stops_it() {
    let repo = TestRepo::new();
    std::fs::write(
        repo.global_config(),
        "[user]\nname = \"Test User\"\nemail = \"test@example.com\"\n",
    )
    .unwrap();
    assert!(repo.butter(&["watch"]).contains("No watcher"));

    repo.butter(&["status"]);
    wait_for(&repo, "Watching");
    repo.write("a.txt", "a");
    assert!(repo.butter(&["status"]).contains("A a.txt"));

    assert!(
        repo.butter(&["watch", "stop"])
            .contains("Stopped the watcher")
    );
    wait_for(&repo, "No watcher");
}

#[test]
fn the_global_config_can_turn_the_watcher_off() {
    let repo = TestRepo::new();
    repo.butter(&["status"]);
    std::thread::sleep(Duration::from_millis(300));
    assert!(repo.butter(&["watch"]).contains("No watcher"));
}
