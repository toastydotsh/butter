// The shell integration is for bash, zsh, fish, and nu on Unix.
#![cfg(unix)]

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use common::TestRepo;

/// Runs `script` in `shell` with butter's shell integration loaded, or
/// returns `None` if the shell isn't installed.
fn run_in_shell(repo: &TestRepo, shell: &str, script: &str) -> Option<String> {
    let butter = PathBuf::from(assert_cmd::cargo::cargo_bin!("butter"));
    let integration = repo
        .root
        .parent()
        .unwrap()
        .join(format!("butter-init.{shell}"));
    let init = repo.butter(&["shell", "init", shell]);
    fs::write(&integration, init).unwrap();

    // zsh always reads /etc/zshenv, which can reset PATH, so the script sets
    // it after startup.
    let bin = butter.parent().unwrap().display().to_string();
    let setup = match shell {
        "fish" => format!("set -x PATH {bin} $PATH\nsource {}", integration.display()),
        "nu" => format!(
            "$env.PATH = ($env.PATH | prepend '{bin}')\nsource {}",
            integration.display()
        ),
        _ => format!("PATH={bin}:$PATH\n. {}", integration.display()),
    };
    let mut command = Command::new(shell);
    let full_script = format!("{setup}\n{script}");
    // Skip startup files, which may reset PATH.
    match shell {
        "zsh" => command.args(["-f", "-c", &full_script]),
        "fish" => command.args(["--no-config", "-c", &full_script]),
        "nu" => command.args(["--no-config-file", "-c", &full_script]),
        _ => command.args(["-c", &full_script]),
    };
    let output = command
        .current_dir(&repo.root)
        .env("HOME", &repo.home)
        .env(
            "XDG_CONFIG_HOME",
            repo.root.parent().unwrap().join("config"),
        )
        .output()
        .ok()?;
    assert!(
        output.status.success(),
        "{shell} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(String::from_utf8(output.stdout).unwrap())
}

#[test]
fn workspace_cd_changes_directory_in_each_shell() {
    let repo = TestRepo::new();
    repo.butter(&["workspace", "add", "agent1"]);
    let expected = repo.butter(&["workspace", "path", "agent1"]);

    let mut ran = Vec::new();
    for shell in ["bash", "zsh", "fish", "nu"] {
        let Some(output) = run_in_shell(&repo, shell, "butter w cd agent1\npwd") else {
            continue;
        };
        assert_eq!(output, expected, "{shell}");
        ran.push(shell);
    }
    assert!(ran.contains(&"bash"), "bash must be available to test");
    eprintln!("tested shells: {ran:?}");
}

#[test]
fn other_commands_pass_through_the_wrapper() {
    let repo = TestRepo::new();
    let output = run_in_shell(&repo, "bash", "butter status").unwrap();
    assert!(
        output.contains("The working copy has no changes."),
        "{output}"
    );
}

#[test]
fn the_wrapper_only_handles_cd_to_a_name() {
    let repo = TestRepo::new();
    let help = run_in_shell(&repo, "bash", "butter w cd --help\npwd").unwrap();
    assert!(help.contains("Change to a workspace's directory"), "{help}");
    assert!(
        help.ends_with(&format!("{}\n", repo.root.display())),
        "{help}"
    );
}
