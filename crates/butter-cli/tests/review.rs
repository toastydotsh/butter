mod common;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use butter_core::review::{self, test_support::SoftwareSecurityKey};
use butter_core::revision::resolve;
use common::TestRepo;

/// Signs a review of `revision` the way `butter review` does, but with the
/// software key instead of ssh-keygen.
fn sign_review(repo: &TestRepo, key: &SoftwareSecurityKey, revision: &str) {
    let core = repo.open();
    let id = resolve(&core, revision).unwrap();
    let payload = review::payload(&core, &id).unwrap();
    let signature = key.sign(payload.encode().as_bytes(), true);
    review::record(&core, &payload, &signature).unwrap();
}

fn reviewed_line(repo: &TestRepo) -> String {
    repo.butter(&["log", "-n", "1"])
        .lines()
        .nth(1)
        .unwrap()
        .to_owned()
}

#[test]
fn review_needs_a_configured_security_key() {
    let repo = TestRepo::new();
    let stderr = repo.butter_fails(&["review"]);
    assert!(stderr.contains("set up a way to sign first"), "{stderr}");

    fs::write(
        repo.home.join("id_ed25519.pub"),
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtkHRpKJjvL9GaoIgN86V9wP3Q6YyoD8y6R1z3wF0wK\n",
    )
    .unwrap();
    repo.add_global_config("[review]\nkey = \"~/id_ed25519\"\n");
    let stderr = repo.butter_fails(&["review"]);
    assert!(stderr.contains("isn't a security key"), "{stderr}");
}

#[test]
#[cfg(unix)]
fn review_rejects_whatever_ssh_keygen_returns_unless_it_verifies() {
    let repo = TestRepo::new();
    repo.add_review_key();
    repo.write("a", "one");

    // A stand-in ssh-keygen that records how it was called.
    let bin = repo.home.join("bin");
    fs::create_dir(&bin).unwrap();
    let fake = bin.join("ssh-keygen");
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"$@\" > {0}/args\ncat > {0}/message\necho forged\n",
            repo.home.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let output = repo
        .command(&["review"])
        .env("PATH", path)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("isn't an SSH signature"), "{stderr}");
    // It listed what the person was about to sign.
    assert!(stderr.contains("\n  A a\n"), "{stderr}");
    assert!(stderr.contains("warning: trusted reviewers come from your own config"));

    let args = fs::read_to_string(repo.home.join("args")).unwrap();
    assert!(args.contains("-Y sign -n butter-review -f"), "{args}");
    assert!(args.trim_end().ends_with("/home/id_ed25519_sk"), "{args}");
    let message = fs::read_to_string(repo.home.join("message")).unwrap();
    assert!(
        message.starts_with("butter review v1\nchange "),
        "{message}"
    );
    assert!(message.contains("\nreviewer Test User\n"), "{message}");
    assert!(!reviewed_line(&repo).contains("reviewed by"));
}

#[test]
fn log_shows_who_reviewed_until_the_change_is_edited() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    repo.write("a", "one");
    repo.butter(&["status"]);
    sign_review(&repo, &key, "@");
    assert!(
        reviewed_line(&repo).ends_with("(reviewed by Test User)"),
        "{}",
        reviewed_line(&repo)
    );

    repo.write("a", "two");
    assert!(!reviewed_line(&repo).contains("reviewed by"));
}

#[test]
fn reviews_count_only_from_trusted_reviewers() {
    let repo = TestRepo::new();
    let key = repo.add_review_key();
    repo.write("a", "one");
    repo.butter(&["status"]);
    sign_review(&repo, &key, "@");

    // A repository's own config can't add reviewers or rename one.
    repo.write(
        ".butter.override.toml",
        &format!(
            "[user]\nname = \"Essam\"\n[[review.reviewers]]\nname = \"Agent\"\nkey = \"{}\"\n",
            SoftwareSecurityKey::new(4)
                .public_key()
                .to_openssh()
                .unwrap()
        ),
    );
    assert!(reviewed_line(&repo).ends_with("(reviewed by Test User)"));

    // A review signed by a key that isn't trusted doesn't count.
    let core = repo.open();
    let id = resolve(&core, "@").unwrap();
    let payload = review::payload(&core, &id).unwrap();
    let untrusted = SoftwareSecurityKey::new(4).sign(payload.encode().as_bytes(), true);
    let err = review::record(&core, &payload, &untrusted).unwrap_err();
    assert!(
        err.to_string().contains("isn't a trusted reviewer's"),
        "{err}"
    );
}

#[test]
fn review_refuses_a_key_that_isnt_a_trusted_reviewer() {
    let repo = TestRepo::new();
    let key = SoftwareSecurityKey::new(3);
    fs::write(
        repo.home.join("id_ed25519_sk.pub"),
        key.public_key().to_openssh().unwrap(),
    )
    .unwrap();
    repo.add_global_config("[review]\nkey = \"~/id_ed25519_sk\"\n");
    let stderr = repo.butter_fails(&["review"]);
    assert!(
        stderr.contains("your key isn't a trusted reviewer's"),
        "{stderr}"
    );
}
