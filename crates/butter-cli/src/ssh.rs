//! Signing in to hosts with an SSH key: which key, which agent holds it,
//! and which program signs.
//!
//! The key comes from the remote's settings or `[sync] key`: a key file, the
//! public key itself, or the fingerprint of a key in the agent. Without
//! one, butter takes `~/.ssh/id_ed25519` if the agent holds it, else the
//! agent's only key, else, with no agent keys, the `~/.ssh/id_ed25519`
//! file. A key in the agent is signed with through it, as password managers
//! such as 1Password keep keys there and never in files.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use butter_core::Repo;
use butter_core::config::SyncConfig;
use ssh_key::{HashAlg, PublicKey};

use crate::ui::printable;

/// What signs a sign-in statement.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    /// A key the agent holds.
    InAgent,
    /// A private key file, which may ask for its passphrase.
    File(PathBuf),
}

/// The key to sign in with, and how to sign with it.
#[derive(Debug, Clone)]
pub struct Signer {
    public: PublicKey,
    key: Key,
    lookup: Lookup,
    /// The program that signs, taking `ssh-keygen -Y sign`'s arguments.
    program: PathBuf,
}

/// Where keys are looked for.
#[derive(Debug, Clone)]
struct Lookup {
    /// The agent's socket, if not `$SSH_AUTH_SOCK`.
    agent: Option<PathBuf>,
    /// The program that lists the agent's keys.
    ssh_add: PathBuf,
    /// Where `~` and `~/.ssh/id_ed25519` are.
    home: PathBuf,
    /// How long to wait for the agent to list its keys; signing in waits
    /// as long as it takes, as a password manager may ask first.
    timeout: Option<std::time::Duration>,
}

/// A public key from one line of text, as in a `.pub` file or
/// `authorized_keys`.
fn parse(text: &str) -> Option<PublicKey> {
    let text = text.trim();
    if text.lines().count() != 1 {
        return None;
    }
    PublicKey::from_openssh(text).ok()
}

/// The `SHA256:` fingerprint `ssh-keygen -l` shows.
fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// A key's fingerprint and comment, for people.
fn shown(key: &PublicKey) -> String {
    format!(
        "{} {}",
        fingerprint(key),
        printable(key.comment().as_str_lossy())
    )
    .trim_end()
    .to_owned()
}

fn same_key(a: &PublicKey, b: &PublicKey) -> bool {
    a.key_data() == b.key_data()
}

fn expand_home(home: &Path, path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_owned(),
    }
}

impl Signer {
    /// The signer for a remote whose settings name `remote_key`, or `None`
    /// to use `[sync] key`.
    pub fn for_remote(repo: &Repo, remote_key: Option<&Path>) -> Result<Signer> {
        let sync = &repo.config().sync;
        let spec = match remote_key {
            Some(path) => Some(path.to_string_lossy().into_owned()),
            None => sync.key.clone(),
        };
        Signer::from_config(sync, spec.as_deref())
    }

    /// The signer `[sync]` settings give, for the key `spec`.
    pub fn from_config(sync: &SyncConfig, spec: Option<&str>) -> Result<Signer> {
        let lookup = Lookup::from_config(sync)?;
        let home = lookup.home.clone();
        let program = match &sync.program {
            Some(program) => expand_home(&home, program),
            None => PathBuf::from("ssh-keygen"),
        };
        Signer::resolve(spec, lookup.agent, program, lookup.ssh_add, home)
    }

    fn resolve(
        spec: Option<&str>,
        agent: Option<PathBuf>,
        program: PathBuf,
        ssh_add: PathBuf,
        home: PathBuf,
    ) -> Result<Signer> {
        let lookup = Lookup {
            agent,
            ssh_add,
            home,
            timeout: None,
        };
        let (public, key) = match spec.map(str::trim) {
            Some(text) if let Some(public) = parse(text) => (public, Key::InAgent),
            Some(fingerprint) if fingerprint.starts_with("SHA256:") => {
                lookup.key_with_fingerprint(fingerprint)?
            }
            Some(path) => lookup.key_in_file(&expand_home(&lookup.home, Path::new(path)))?,
            None => lookup.default_key()?,
        };
        Ok(Signer {
            public,
            key,
            lookup,
            program,
        })
    }

    /// The public key, as an `authorized_keys` line.
    pub fn public_key(&self) -> String {
        self.public
            .to_openssh()
            .expect("a parsed key encodes again")
    }

    /// Which key this is and how it signs, for people.
    pub fn describe(&self) -> String {
        let from = match &self.key {
            Key::InAgent => match &self.lookup.agent {
                Some(agent) => format!("through the agent at {}", printable_path(agent)),
                None => match std::env::var_os("SSH_AUTH_SOCK") {
                    Some(socket) => format!(
                        "through the agent at {} ($SSH_AUTH_SOCK)",
                        printable_path(Path::new(&socket))
                    ),
                    None => "through the agent, but $SSH_AUTH_SOCK isn't set".to_owned(),
                },
            },
            Key::File(path) => format!("with the key file {}", printable_path(path)),
        };
        format!(
            "{}\nSigned {from}, by {}",
            shown(&self.public),
            printable_path(&self.program)
        )
    }

    /// Signs `statement` in `namespace`, as `ssh-keygen -Y sign` does, and
    /// returns the armored signature.
    pub fn sign(&self, namespace: &str, statement: &str) -> Result<String> {
        // The agent is asked directly where that's all ssh-keygen would
        // do, which saves starting it; anything else is left to it.
        if self.key == Key::InAgent
            && self.program == Path::new("ssh-keygen")
            && let Some(socket) = self.lookup.socket()
            && let Some(signature) = crate::agent::sign(&socket, &self.public, namespace, statement)
        {
            return Ok(signature);
        }
        // Private to this user, and removed when it goes out of scope.
        let dir = tempfile::Builder::new()
            .prefix("butter-sign-")
            .tempdir()
            .context("making a directory to sign in")?;
        let write = |name: &str, text: &str| -> Result<PathBuf> {
            let path = dir.path().join(name);
            butter_core::sys::with_mode(
                std::fs::OpenOptions::new().write(true).create_new(true),
                0o600,
            )
            .open(&path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .with_context(|| format!("writing {}", path.display()))?;
            Ok(path)
        };
        let message = write("statement", statement)?;
        let mut command = Command::new(&self.program);
        command.args(["-Y", "sign", "-n", namespace, "-f"]);
        match &self.key {
            Key::InAgent => {
                let public = format!("{}\n", self.public_key());
                command.arg(write("key.pub", &public)?).arg("-U");
            }
            Key::File(path) => {
                command.arg(path);
            }
        }
        command.arg(&message);
        if let Some(agent) = &self.lookup.agent {
            command.env("SSH_AUTH_SOCK", agent);
        }
        // A passphrase or a password manager's prompt is asked for on the
        // terminal. What the program says, such as asking for a security
        // key's touch, is passed on as it comes, but for ssh-keygen's notes
        // on which files it read and wrote, and kept for an error.
        command
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = retry_busy(|| command.spawn())
            .with_context(|| format!("running {}", printable_path(&self.program)))?;
        let stderr = child.stderr.take().expect("stderr is piped");
        let said = std::thread::spawn(move || {
            use std::io::BufRead;

            let mut said = Vec::new();
            let mut reader = std::io::BufReader::new(stderr);
            let mut bytes = Vec::new();
            // Read as bytes, so one that isn't UTF-8 doesn't stop it.
            while reader
                .read_until(b'\n', &mut bytes)
                .is_ok_and(|read| read > 0)
            {
                let line = String::from_utf8_lossy(&bytes).trim_end().to_owned();
                bytes.clear();
                let noise =
                    line.starts_with("Signing file ") || line.starts_with("Write signature to ");
                if !noise {
                    eprintln!("{}", printable(&line));
                    said.push(line);
                }
            }
            said
        });
        let status = child.wait()?;
        let said = said.join().unwrap_or_default();
        if !status.success() {
            let mut reason = format!(
                "{} couldn't sign in with {} ({status})",
                printable_path(&self.program),
                shown(&self.public)
            );
            if let Some(last) = said.last() {
                reason.push_str(&format!(": {}", printable(last)));
            }
            if self.key == Key::InAgent {
                reason.push_str(&format!("; {}", self.lookup.agent_listing()));
            }
            bail!(reason);
        }
        std::fs::read_to_string(dir.path().join("statement.sig"))
            .with_context(|| format!("{} wrote no signature", printable_path(&self.program)))
    }
}

/// A key in the agent, for choosing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentKey {
    pub fingerprint: String,
    /// Its comment, safe to print.
    pub comment: String,
}

/// The keys the agent `[sync]` names, or `$SSH_AUTH_SOCK`, holds.
pub fn agent_keys(sync: &SyncConfig) -> Vec<AgentKey> {
    let Ok(mut lookup) = Lookup::from_config(sync) else {
        return Vec::new();
    };
    lookup.timeout = Some(std::time::Duration::from_secs(5));
    lookup
        .agent_keys()
        .iter()
        .map(|key| AgentKey {
            fingerprint: fingerprint(key),
            comment: printable(key.comment().as_str_lossy()),
        })
        .collect()
}

impl Lookup {
    fn from_config(sync: &SyncConfig) -> Result<Lookup> {
        let home = butter_core::sys::home_dir().context("can't find your home directory")?;
        Ok(Lookup {
            agent: sync.agent.as_deref().map(|agent| expand_home(&home, agent)),
            ssh_add: PathBuf::from("ssh-add"),
            home,
            timeout: None,
        })
    }

    /// The lines `ssh-add -L` lists. Empty if there's no agent, or it
    /// holds no keys.
    /// The agent's socket, if there's a place to look for one.
    fn socket(&self) -> Option<PathBuf> {
        self.agent
            .clone()
            .or_else(|| std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from))
    }

    fn agent_lines(&self) -> Vec<String> {
        // Asked directly, which saves starting ssh-add, unless another
        // program was chosen to list the keys.
        if self.ssh_add == Path::new("ssh-add")
            && let Some(socket) = self.socket()
            && let Some(lines) = crate::agent::list(&socket, self.timeout)
        {
            return lines;
        }
        let mut command = Command::new(&self.ssh_add);
        command.arg("-L").stdin(Stdio::null()).stderr(Stdio::null());
        if let Some(agent) = &self.agent {
            command.env("SSH_AUTH_SOCK", agent);
        }
        command.stdout(Stdio::piped());
        let Ok(mut child) = retry_busy(|| command.spawn()) else {
            return Vec::new();
        };
        // Read as it comes, so a long listing never fills the pipe.
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut out);
            out
        });
        let status = match self.timeout {
            None => child.wait(),
            // An agent that doesn't answer, such as a locked one, mustn't
            // hold up what's only listing keys; it holds none, then.
            Some(timeout) => {
                let deadline = std::time::Instant::now() + timeout;
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break Ok(status),
                        Ok(None) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Vec::new();
                        }
                    }
                }
            }
        };
        let stdout = reader.join().unwrap_or_default();
        let Ok(status) = status else {
            return Vec::new();
        };
        let output = std::process::Output {
            status,
            stdout,
            stderr: Vec::new(),
        };
        if !output.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The agent's keys. Empty if there's no agent, or it holds none.
    fn agent_keys(&self) -> Vec<PublicKey> {
        self.agent_lines()
            .iter()
            .filter_map(|line| parse(line))
            .collect()
    }

    /// The agent's keys and how many others it holds that butter can't
    /// read, certificates aside, so one of those is never mistaken for
    /// there being only one key.
    fn agent_keys_and_unread(&self) -> (Vec<PublicKey>, usize) {
        let mut keys = Vec::new();
        let mut unread = 0;
        for line in self.agent_lines() {
            match parse(&line) {
                Some(key) => keys.push(key),
                None if line.contains("-cert-v01@openssh.com") => {}
                None => unread += 1,
            }
        }
        (keys, unread)
    }

    fn in_agent(&self, public: &PublicKey) -> bool {
        self.agent_keys().iter().any(|key| same_key(key, public))
    }

    fn key_with_fingerprint(&self, wanted: &str) -> Result<(PublicKey, Key)> {
        match self
            .agent_keys()
            .into_iter()
            .find(|key| fingerprint(key) == wanted)
        {
            Some(public) => Ok((public, Key::InAgent)),
            None => bail!(
                "the SSH agent{} has no key {}; {}",
                self.agent_shown(),
                printable(wanted),
                self.agent_listing()
            ),
        }
    }

    /// A key file: a public one, signed with through the agent, or by the
    /// private key beside it when the agent doesn't hold it; or a private
    /// one, whose public key is beside it.
    fn key_in_file(&self, path: &Path) -> Result<(PublicKey, Key)> {
        let (public_path, private_path) = if path.extension().is_some_and(|ext| ext == "pub") {
            (path.to_owned(), path.with_extension(""))
        } else {
            let mut public = path.as_os_str().to_owned();
            public.push(".pub");
            (PathBuf::from(public), path.to_owned())
        };
        let text = std::fs::read_to_string(&public_path)
            .with_context(|| format!("reading your SSH key {}", printable_path(&public_path)))?;
        let public = parse(&text)
            .with_context(|| format!("{} isn't an SSH public key", printable_path(&public_path)))?;
        if self.in_agent(&public) {
            return Ok((public, Key::InAgent));
        }
        if private_path.is_file() {
            return Ok((public, Key::File(private_path)));
        }
        bail!(
            "the SSH agent{} doesn't hold {}, and there's no private key {}; {}",
            self.agent_shown(),
            printable_path(&public_path),
            printable_path(&private_path),
            self.agent_listing()
        )
    }

    /// `~/.ssh/id_ed25519` if the agent holds it, else the agent's only
    /// key, else, if the agent has none, the `~/.ssh/id_ed25519` file. The
    /// agent comes first, since a password manager's keys are only there,
    /// and a key file left over may be one no host knows; with several
    /// agent keys, which one is asked for rather than guessed.
    fn default_key(&self) -> Result<(PublicKey, Key)> {
        let public_path = self.home.join(".ssh/id_ed25519.pub");
        let private_path = self.home.join(".ssh/id_ed25519");
        let default = std::fs::read_to_string(&public_path)
            .ok()
            .and_then(|text| parse(&text));
        let (mut keys, unread) = self.agent_keys_and_unread();
        if let Some(public) = &default
            && keys.iter().any(|key| same_key(key, public))
        {
            return Ok((public.clone(), Key::InAgent));
        }
        match keys.len() + unread {
            1 if unread == 0 => Ok((keys.remove(0), Key::InAgent)),
            0 => match default {
                Some(public) if private_path.is_file() => Ok((public, Key::File(private_path))),
                _ => bail!(
                    "no SSH key to sign in with: the agent{} has none, and there's no \
                     ~/.ssh/id_ed25519; set `key` under `[sync]` in your butter config",
                    self.agent_shown()
                ),
            },
            _ => {
                let example = keys
                    .first()
                    .map(fingerprint)
                    .unwrap_or_else(|| "SHA256:...".to_owned());
                bail!(
                    "the SSH agent{} has keys butter can't choose between; say which to sign \
                     in with in your butter config, such as `[sync]` `key = \"{example}\"`. {}",
                    self.agent_shown(),
                    self.agent_listing()
                )
            }
        }
    }

    fn agent_shown(&self) -> String {
        match &self.agent {
            Some(agent) => format!(" at {}", printable_path(agent)),
            None => String::new(),
        }
    }

    /// What the agent holds, for an error.
    fn agent_listing(&self) -> String {
        let keys = self.agent_keys();
        if keys.is_empty() {
            return "the agent holds no keys, or can't be reached; `[sync] agent` says which \
                    to ask"
                .to_owned();
        }
        let listed: Vec<String> = keys.iter().map(shown).collect();
        format!("it holds {}", listed.join(", "))
    }
}

/// Runs `start`, again a few times if the program is busy being written,
/// as just after it's installed or updated.
fn retry_busy<T>(mut start: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tries = 0;
    loop {
        match start() {
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 10 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => return other,
        }
    }
}

fn printable_path(path: &Path) -> String {
    printable(&path.to_string_lossy())
}

// These use file modes, symlinks, and shell scripts.
#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Keys made for these tests with `ssh-keygen`, and the fingerprints
    /// it showed, whose private halves were thrown away.
    const ED: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINGmLesjUBrmLvLTxDxMVUyY+Gkmpzf3oSQkAZUVDwLY";
    const ED_PRINT: &str = "SHA256:bZoH5Wttf4zjLm4bPq3gDaCph8KPCSEiCjLkQEbCSjw";
    const OTHER: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHKdGe95i/sqTrNQop+20gCwfZbIQaEXD50Aa2g0b82K";
    const OTHER_PRINT: &str = "SHA256:QIKivymOKp1UrF9yKl0k6jcsaxScx2pouVQkiTrEJNY";
    const THIRD: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPu8UNJvjYnjrnhSfOgOf4/Wci48esdNdDdb/p++See+";

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A stand-in `ssh-add` whose agent holds `keys`, and records the
    /// socket it was asked about.
    fn agent_with(dir: &Path, keys: &[(&str, &str)]) -> PathBuf {
        let listed: String = keys
            .iter()
            .map(|(key, comment)| format!("{key} {comment}\\n"))
            .collect();
        script(
            dir,
            "ssh-add",
            &format!(
                "echo \"$SSH_AUTH_SOCK\" > {}/socket\n[ \"$1\" = -L ] && printf '{listed}'",
                dir.display()
            ),
        )
    }

    fn resolve(dir: &Path, spec: Option<&str>, ssh_add: PathBuf) -> Result<Signer> {
        Signer::resolve(
            spec,
            Some(dir.join("agent.sock")),
            PathBuf::from("ssh-keygen"),
            ssh_add,
            dir.join("home"),
        )
    }

    #[test]
    fn fingerprints_match_ssh_keygens() {
        assert_eq!(fingerprint(&parse(ED).unwrap()), ED_PRINT);
        assert_eq!(fingerprint(&parse(OTHER).unwrap()), OTHER_PRINT);
        // A file name that happens to start like a key isn't one.
        assert!(parse("ssh-ed25519_work.pub").is_none());
        assert!(parse(&format!("{ED}\n{OTHER}")).is_none());
    }

    #[test]
    fn a_key_is_named_by_its_text_its_fingerprint_or_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_add = agent_with(dir.path(), &[(ED, "work"), (OTHER, "home")]);

        // The key itself, as a password manager shows it.
        let signer = resolve(dir.path(), Some(&format!("{OTHER} home")), ssh_add.clone()).unwrap();
        assert_eq!(signer.key, Key::InAgent);
        assert_eq!(signer.public_key(), format!("{OTHER} home"));

        // Its fingerprint, among the agent's keys.
        let signer = resolve(dir.path(), Some(OTHER_PRINT), ssh_add.clone()).unwrap();
        assert_eq!(signer.public_key(), format!("{OTHER} home"));
        let error = resolve(dir.path(), Some("SHA256:nope"), ssh_add.clone()).unwrap_err();
        assert!(
            error.to_string().contains(&format!("{ED_PRINT} work")),
            "{error}"
        );
        // Asked at the configured socket.
        let socket = std::fs::read_to_string(dir.path().join("socket")).unwrap();
        assert_eq!(
            socket.trim(),
            dir.path().join("agent.sock").to_str().unwrap()
        );

        // A public key file the agent holds is signed with through it; one
        // it doesn't, by the private key beside it.
        let public = dir.path().join("work.pub");
        std::fs::write(&public, format!("{ED} work\n")).unwrap();
        let signer = resolve(dir.path(), public.to_str(), ssh_add.clone()).unwrap();
        assert_eq!(signer.key, Key::InAgent);
        let mine = dir.path().join("mine.pub");
        std::fs::write(&mine, format!("{THIRD} me\n")).unwrap();
        let error = resolve(dir.path(), mine.to_str(), ssh_add.clone()).unwrap_err();
        assert!(error.to_string().contains("doesn't hold"), "{error}");
        std::fs::write(dir.path().join("mine"), "private").unwrap();
        let signer = resolve(dir.path(), mine.to_str(), ssh_add.clone()).unwrap();
        assert_eq!(signer.key, Key::File(dir.path().join("mine")));

        // Something in a key file that isn't a key is said to be so.
        std::fs::write(&mine, "not a key\n").unwrap();
        let error = resolve(dir.path(), mine.to_str(), ssh_add).unwrap_err();
        assert!(
            error.to_string().contains("isn't an SSH public key"),
            "{error}"
        );
    }

    #[test]
    fn without_a_key_the_agent_comes_first() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("home/.ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("id_ed25519.pub"), format!("{ED} file\n")).unwrap();
        std::fs::write(ssh.join("id_ed25519"), "private").unwrap();

        // The default key, when the agent holds it.
        let agent = agent_with(dir.path(), &[(OTHER, "a"), (ED, "b")]);
        let signer = resolve(dir.path(), None, agent).unwrap();
        assert!(same_key(&signer.public, &parse(ED).unwrap()));
        assert_eq!(signer.key, Key::InAgent);

        // Else the agent's only key, as with a password manager, though a
        // key file is there.
        let signer = resolve(dir.path(), None, agent_with(dir.path(), &[(OTHER, "home")])).unwrap();
        assert!(same_key(&signer.public, &parse(OTHER).unwrap()));

        // With several, it asks which rather than taking the file.
        let several = agent_with(dir.path(), &[(OTHER, "work"), (THIRD, "x")]);
        let error = resolve(dir.path(), None, several).unwrap_err().to_string();
        assert!(error.contains("can't choose between"), "{error}");
        assert!(
            error.contains(&format!("key = \"{OTHER_PRINT}\"")),
            "{error}"
        );

        // With none, the file.
        let signer = resolve(dir.path(), None, agent_with(dir.path(), &[])).unwrap();
        assert_eq!(signer.key, Key::File(ssh.join("id_ed25519")));
    }

    #[test]
    fn a_key_butter_cant_read_is_never_mistaken_for_there_being_one() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_with(dir.path(), &[(OTHER, "a"), ("ssh-unknown AAAAAAAA", "b")]);
        let error = resolve(dir.path(), None, agent).unwrap_err().to_string();
        assert!(error.contains("can't choose between"), "{error}");
        let agent = agent_with(dir.path(), &[("ssh-unknown AAAAAAAA", "b")]);
        let error = resolve(dir.path(), None, agent).unwrap_err().to_string();
        assert!(error.contains("key = \"SHA256:...\""), "{error}");
    }

    #[test]
    fn signing_runs_the_program_like_ssh_keygen_and_reads_its_signature() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_add = agent_with(dir.path(), &[(ED, "work")]);
        let program = script(
            dir.path(),
            "signer",
            &format!(
                "echo \"$@\" > {0}/args\necho \"$SSH_AUTH_SOCK\" > {0}/sign-socket\n\
                 for last; do :; done\nprintf 'signature of %s' \"$(cat \"$last\")\" > \"$last.sig\"",
                dir.path().display()
            ),
        );
        let signer = Signer::resolve(
            Some(ED),
            Some(dir.path().join("agent.sock")),
            program,
            ssh_add.clone(),
            dir.path().join("home"),
        )
        .unwrap();
        let signature = signer.sign("butter-auth", "the statement").unwrap();
        assert_eq!(signature, "signature of the statement");
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(args.starts_with("-Y sign -n butter-auth -f "), "{args}");
        assert!(args.contains("key.pub -U "), "{args}");
        let socket = std::fs::read_to_string(dir.path().join("sign-socket")).unwrap();
        assert_eq!(
            socket.trim(),
            dir.path().join("agent.sock").to_str().unwrap()
        );

        // A failure says which key, what the program said, and what the
        // agent holds.
        let failing = script(
            dir.path(),
            "failing",
            "echo 'Signing file x' >&2; echo 'Couldn'\\''t find key in agent' >&2; exit 1",
        );
        let signer = Signer::resolve(
            Some(OTHER),
            Some(dir.path().join("agent.sock")),
            failing,
            ssh_add,
            dir.path().join("home"),
        )
        .unwrap();
        let error = signer.sign("butter-auth", "x").unwrap_err().to_string();
        assert!(
            error.contains(&format!("couldn't sign in with {OTHER_PRINT}")),
            "{error}"
        );
        assert!(error.contains("Couldn't find key in agent"), "{error}");
        assert!(!error.contains("Signing file"), "{error}");
        assert!(
            error.contains(&format!("it holds {ED_PRINT} work")),
            "{error}"
        );
    }

    #[test]
    fn what_an_agent_says_is_printed_safely() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_add = agent_with(dir.path(), &[(ED, "evil\\033]0;title\\007")]);
        let signer = resolve(dir.path(), Some(ED_PRINT), ssh_add).unwrap();
        assert!(
            !signer.describe().contains('\u{1b}'),
            "{}",
            signer.describe()
        );
    }

    /// With OpenSSH installed: a throwaway agent holding a new key signs a
    /// statement that `ssh-keygen -Y verify` accepts.
    #[test]
    fn real_openssh_signs_through_an_agent() {
        let have = |program: &str| {
            Command::new(program)
                .arg("-?")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok()
        };
        if !have("ssh-agent") || !have("ssh-keygen") || !have("ssh-add") {
            eprintln!("skipped: OpenSSH isn't installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        let socket = dir.path().join("agent.sock");
        let made = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "test", "-f"])
            .arg(&key)
            .status()
            .unwrap();
        assert!(made.success());
        let mut agent = Command::new("ssh-agent")
            .arg("-D")
            .arg("-a")
            .arg(&socket)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let added = Command::new("ssh-add")
            .arg(&key)
            .env("SSH_AUTH_SOCK", &socket)
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(added.success());
        // The private key file goes, so only the agent can sign.
        std::fs::remove_file(&key).unwrap();
        let text = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        let wanted = fingerprint(&parse(&text).unwrap());

        let signed = (|| {
            let signer = Signer::resolve(
                Some(&wanted),
                Some(socket.clone()),
                PathBuf::from("ssh-keygen"),
                PathBuf::from("ssh-add"),
                dir.path().to_owned(),
            )?;
            let signature = signer.sign("butter-test", "statement")?;
            Ok::<_, anyhow::Error>((signer.public_key(), signature))
        })();
        let _ = agent.kill();
        let _ = agent.wait();
        let (public, signature) = signed.unwrap();

        let allowed = dir.path().join("allowed");
        std::fs::write(&allowed, format!("test {public}\n")).unwrap();
        let sig = dir.path().join("sig");
        std::fs::write(&sig, signature).unwrap();
        let mut verify = Command::new("ssh-keygen")
            .args(["-Y", "verify", "-n", "butter-test", "-I", "test", "-f"])
            .arg(&allowed)
            .arg("-s")
            .arg(&sig)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        verify
            .stdin
            .take()
            .unwrap()
            .write_all(b"statement")
            .unwrap();
        assert!(verify.wait().unwrap().success());
    }
}
