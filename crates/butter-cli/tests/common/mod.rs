//! A temporary repository and helpers for running `butter` in it.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;

pub struct TestRepo {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    /// The home directory butter sees, which holds the workspaces folder.
    pub home: PathBuf,
    config_home: PathBuf,
}

impl TestRepo {
    /// A directory with a user config but no repository yet.
    pub fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let config_home = dir.path().join("config");
        let home = dir.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(config_home.join("butter")).unwrap();
        fs::write(
            config_home.join("butter/butter.toml"),
            // Tests that want a watcher start one themselves.
            "[user]\nname = \"Test User\"\nemail = \"test@example.com\"\n\
             [watch]\nenabled = false\n",
        )
        .unwrap();
        Self {
            _dir: dir,
            root,
            home,
            config_home,
        }
    }

    /// An initialized repository.
    pub fn new() -> Self {
        let repo = Self::empty();
        repo.butter(&["init"]);
        repo
    }

    /// Runs butter in `dir` instead of the repository root.
    pub fn butter_in(&self, dir: &Path, args: &[&str]) -> String {
        let mut command = self.std_command(args);
        command.current_dir(dir);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "butter {args:?} in {} failed:\n{}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        Command::from_std(self.std_command(args))
    }

    /// A command to spawn and control directly, such as to kill it.
    pub fn std_command(&self, args: &[&str]) -> std::process::Command {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin!("butter"));
        command
            .args(args)
            .current_dir(&self.root)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("HOME", &self.home)
            // Never the developer's own SSH agent.
            .env("SSH_AUTH_SOCK", self.home.join("no-agent.sock"));
        command
    }

    /// Runs butter and returns its standard output, failing the test if the
    /// command fails.
    pub fn butter(&self, args: &[&str]) -> String {
        let output = self.command(args).output().unwrap();
        assert!(
            output.status.success(),
            "butter {args:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs butter, expecting it to fail, and returns its error output.
    pub fn butter_fails(&self, args: &[&str]) -> String {
        let output: Output = self.command(args).output().unwrap();
        assert!(!output.status.success(), "butter {args:?} succeeded");
        String::from_utf8(output.stderr).unwrap()
    }

    /// Runs `butter hook <args>` with `payload` on standard input. Returns
    /// whether it succeeded and its error output.
    pub fn hook(&self, args: &[&str], payload: &str) -> (bool, String) {
        use std::io::Write;
        use std::process::Stdio;

        let mut full_args = vec!["hook"];
        full_args.extend_from_slice(args);
        let mut child = self
            .std_command(&full_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// Makes a software stand-in for a security key your review key, and
    /// trusts it as "Test User".
    pub fn add_review_key(&self) -> butter_core::review::test_support::SoftwareSecurityKey {
        let key = butter_core::review::test_support::SoftwareSecurityKey::new(3);
        let path = self.home.join("id_ed25519_sk");
        fs::write(
            path.with_extension("pub"),
            key.public_key().to_openssh().unwrap(),
        )
        .unwrap();
        self.add_global_config(&format!(
            "[review]\nkey = {:?}\n[[review.reviewers]]\nname = \"Test User\"\nkey = {:?}\ngrants = true\n",
            path,
            key.public_key().to_openssh().unwrap()
        ));
        key
    }

    /// The repository, opened in this process.
    pub fn open(&self) -> butter_core::Repo {
        butter_core::Repo::open_for_reading(&self.root, Some(&self.global_config())).unwrap()
    }

    /// The global config file butter reads.
    pub fn global_config(&self) -> PathBuf {
        self.config_home.join("butter/butter.toml")
    }

    /// Adds `text` to the global config file.
    pub fn add_global_config(&self, text: &str) {
        let path = self.config_home.join("butter/butter.toml");
        let mut config = fs::read_to_string(&path).unwrap();
        config.push_str(text);
        fs::write(path, config).unwrap();
    }

    pub fn write(&self, path: &str, contents: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap()
    }

    pub fn exists(&self, path: &str) -> bool {
        Path::exists(&self.root.join(path))
    }
}
