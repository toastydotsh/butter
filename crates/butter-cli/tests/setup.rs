mod common;

use std::process::Stdio;

use common::TestRepo;

/// `butter setup` with `args`, in the test's home, never the developer's
/// harness settings.
fn setup(repo: &TestRepo, args: &[&str]) -> std::process::Output {
    let mut all = vec!["setup"];
    all.extend(args);
    repo.std_command(&all)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("ZDOTDIR")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
// It sets up Unix shells and paths.
#[cfg(unix)]
fn flags_set_butter_up_without_asking() {
    let repo = TestRepo::empty();
    let args = [
        "--name",
        "Essam",
        "--email",
        "essam@example.com",
        "--harness",
        "claude-code",
        "--harness",
        "pi",
        "--shell",
        "bash",
    ];

    let mut dry = args.to_vec();
    dry.push("--dry-run");
    let output = setup(&repo, &dry);
    assert!(output.status.success());
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        said.contains("Add butter's hooks to Claude Code, in ~/.claude/settings.json"),
        "{said}"
    );
    assert!(
        !repo.home.join(".claude").exists(),
        "a dry run changes nothing"
    );

    let output = setup(&repo, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        said.contains("Claude Code: wrote ~/.claude/settings.json"),
        "{said}"
    );

    let config = std::fs::read_to_string(repo.global_config()).unwrap();
    assert!(config.contains("name = \"Essam\""), "{config}");
    let settings = std::fs::read_to_string(repo.home.join(".claude/settings.json")).unwrap();
    assert!(settings.contains("\"claude-code\""), "{settings}");
    assert!(repo.home.join(".pi/agent/extensions/butter.ts").is_file());
    let bashrc = std::fs::read_to_string(repo.home.join(".bashrc")).unwrap();
    assert!(
        bashrc.contains("eval \"$(butter shell init bash)\""),
        "{bashrc}"
    );

    // Again, nothing changes.
    let output = setup(&repo, &args);
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("Claude Code: already set up"), "{said}");
    assert!(said.contains("bash startup: already set up"), "{said}");

    // And commits now carry the name.
    repo.butter(&["init"]);
    repo.write("a", "a");
    let log = repo.butter(&["log"]);
    assert!(log.contains("Essam"), "{log}");
}

#[test]
fn without_a_terminal_or_flags_it_says_what_to_pass() {
    let repo = TestRepo::empty();
    let output = setup(&repo, &[]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("no terminal to ask in"), "{error}");
    assert!(error.contains("--name"), "{error}");

    let output = setup(&repo, &["--shell", "tcsh"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid value 'tcsh'"));
}

#[test]
fn flags_are_checked_like_answers() {
    let repo = TestRepo::empty();
    for (args, problem) in [
        (&["--name", " "][..], "can't be empty"),
        (&["--email", "essam"][..], "doesn't look like an email"),
        (&["--key", "SHA256:nothing"][..], "no key SHA256:nothing"),
    ] {
        let output = setup(&repo, args);
        assert!(!output.status.success(), "{args:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(problem), "{args:?}: {error}");
    }
    assert!(
        !repo
            .global_config()
            .with_file_name("butter.toml.before-butter")
            .exists()
    );
}

#[test]
fn btr_is_butter() {
    let repo = TestRepo::empty();
    let output = std::process::Command::new(assert_cmd::cargo::cargo_bin!("btr"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("butter "));
    let output = std::process::Command::new(assert_cmd::cargo::cargo_bin!("btr"))
        .args(["init"])
        .current_dir(&repo.root)
        .env("HOME", &repo.home)
        .env("XDG_CONFIG_HOME", repo.home.join(".config"))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(repo.root.join(".butter").is_dir());
}
