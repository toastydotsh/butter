//! Signing in to hosts with an SSH key: which key, which agent holds it,
//! and which program signs.
//!
//! The key comes from the remote's settings or `[sync] key`: a key file, the
//! public key itself, or the fingerprint of a key in the agent. Without
//! one, butter takes `~/.ssh/id_ed25519` if the agent holds it, else the
//! agent's only key, else the `~/.ssh/id_ed25519` file. A key in the agent
//! is signed with through it, as password managers such as 1Password keep
//! keys there and never in files.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use butter_core::Repo;

/// The key types `ssh-keygen` can sign with, as a public key line starts.
const KEY_TYPES: [&str; 6] = [
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-",
    "sk-ssh-ed25519",
    "sk-ecdsa-sha2-",
    "ssh-dss",
];

/// What signs a sign-in statement.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    /// A key the agent holds, by its public key line.
    InAgent(String),
    /// A private key file, which may ask for its passphrase.
    File(PathBuf),
}

/// The key to sign in with, and how to sign with it.
#[derive(Debug, Clone)]
pub struct Signer {
    /// The public key, as an `authorized_keys` line.
    public: String,
    key: Key,
    /// The agent's socket, if not `$SSH_AUTH_SOCK`.
    agent: Option<PathBuf>,
    /// The program that signs, taking `ssh-keygen -Y sign`'s arguments.
    program: PathBuf,
    /// The program that lists the agent's keys.
    ssh_add: PathBuf,
    /// Where `~` and `~/.ssh/id_ed25519` are.
    home: PathBuf,
}

/// A public key line's type and key, without its comment, for comparing.
fn key_part(line: &str) -> String {
    line.split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_public_key(text: &str) -> bool {
    let text = text.trim_start();
    KEY_TYPES.iter().any(|kind| text.starts_with(kind))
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
        let home = std::env::home_dir().context("can't find your home directory")?;
        let agent = sync.agent.as_deref().map(|agent| expand_home(&home, agent));
        let program = match &sync.program {
            Some(program) => expand_home(&home, program),
            None => PathBuf::from("ssh-keygen"),
        };
        Signer::resolve(
            spec.as_deref(),
            agent,
            program,
            PathBuf::from("ssh-add"),
            home,
        )
    }

    fn resolve(
        spec: Option<&str>,
        agent: Option<PathBuf>,
        program: PathBuf,
        ssh_add: PathBuf,
        home: PathBuf,
    ) -> Result<Signer> {
        let mut signer = Signer {
            public: String::new(),
            key: Key::File(PathBuf::new()),
            agent,
            program,
            ssh_add,
            home,
        };
        let (public, key) = match spec.map(str::trim) {
            Some(text) if is_public_key(text) => (text.to_owned(), Key::InAgent(text.to_owned())),
            Some(fingerprint) if fingerprint.starts_with("SHA256:") => {
                signer.key_with_fingerprint(fingerprint)?
            }
            Some(path) => signer.key_in_file(&expand_home(&signer.home, Path::new(path)))?,
            None => signer.default_key()?,
        };
        signer.public = public;
        signer.key = key;
        Ok(signer)
    }

    pub fn public_key(&self) -> &str {
        &self.public
    }

    /// Which key this is and how it signs, for people.
    pub fn describe(&self) -> String {
        let comment = self.public.split_whitespace().nth(2).unwrap_or_default();
        let fingerprint = self.fingerprint().unwrap_or_else(|| key_part(&self.public));
        let from = match &self.key {
            Key::InAgent(_) => match &self.agent {
                Some(agent) => format!("through the agent at {}", agent.display()),
                None => match std::env::var_os("SSH_AUTH_SOCK") {
                    Some(socket) => format!(
                        "through the agent at {} ($SSH_AUTH_SOCK)",
                        PathBuf::from(socket).display()
                    ),
                    None => "through the agent, but $SSH_AUTH_SOCK isn't set".to_owned(),
                },
            },
            Key::File(path) => format!("with the key file {}", path.display()),
        };
        format!(
            "{fingerprint} {comment}\nSigned {from}, by {}",
            self.program.display()
        )
    }

    /// The key's SHA-256 fingerprint, from the agent or `ssh-keygen`.
    fn fingerprint(&self) -> Option<String> {
        let wanted = key_part(&self.public);
        if let Some((_, fingerprint)) = self
            .agent_keys()
            .into_iter()
            .find(|(key, _)| key_part(key) == wanted)
        {
            return Some(fingerprint);
        }
        let mut child = Command::new("ssh-keygen")
            .args(["-l", "-E", "sha256", "-f", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        child
            .stdin
            .take()?
            .write_all(format!("{}\n", self.public).as_bytes())
            .ok()?;
        let output = child.wait_with_output().ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        text.split_whitespace().nth(1).map(str::to_owned)
    }

    /// The agent's keys, as public key lines, and their SHA-256
    /// fingerprints. Empty if there's no agent, or it holds none.
    fn agent_keys(&self) -> Vec<(String, String)> {
        let list = |flag: &[&str]| -> Option<Vec<String>> {
            let mut command = Command::new(&self.ssh_add);
            command
                .args(flag)
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            if let Some(agent) = &self.agent {
                command.env("SSH_AUTH_SOCK", agent);
            }
            let output = command.output().ok()?;
            if !output.status.success() {
                return None;
            }
            let text = String::from_utf8(output.stdout).ok()?;
            Some(text.lines().map(str::to_owned).collect())
        };
        let (Some(keys), Some(fingerprints)) = (list(&["-L"]), list(&["-l", "-E", "sha256"]))
        else {
            return Vec::new();
        };
        keys.into_iter()
            .zip(fingerprints)
            .filter(|(key, _)| is_public_key(key))
            .map(|(key, line)| {
                let fingerprint = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                (key, fingerprint)
            })
            .collect()
    }

    fn in_agent(&self, public: &str) -> bool {
        let wanted = key_part(public);
        self.agent_keys()
            .iter()
            .any(|(key, _)| key_part(key) == wanted)
    }

    fn key_with_fingerprint(&self, fingerprint: &str) -> Result<(String, Key)> {
        match self
            .agent_keys()
            .into_iter()
            .find(|(_, listed)| listed == fingerprint)
        {
            Some((public, _)) => Ok((public.clone(), Key::InAgent(public))),
            None => bail!(
                "the SSH agent{} has no key {fingerprint}; {}",
                self.agent_shown(),
                self.agent_listing()
            ),
        }
    }

    /// A key file: a public one, signed with through the agent, or by the
    /// private key beside it when the agent doesn't hold it; or a private
    /// one, whose public key is beside it.
    fn key_in_file(&self, path: &Path) -> Result<(String, Key)> {
        let (public_path, private_path) = if path.extension().is_some_and(|ext| ext == "pub") {
            (path.to_owned(), path.with_extension(""))
        } else {
            let mut public = path.as_os_str().to_owned();
            public.push(".pub");
            (PathBuf::from(public), path.to_owned())
        };
        let public = std::fs::read_to_string(&public_path)
            .with_context(|| format!("reading your SSH key {}", public_path.display()))?
            .trim()
            .to_owned();
        if self.in_agent(&public) {
            return Ok((public.clone(), Key::InAgent(public)));
        }
        if private_path.is_file() {
            return Ok((public, Key::File(private_path)));
        }
        bail!(
            "the SSH agent{} doesn't hold {}, and there's no private key {}; {}",
            self.agent_shown(),
            public_path.display(),
            private_path.display(),
            self.agent_listing()
        )
    }

    /// `~/.ssh/id_ed25519` if the agent holds it, else the agent's only
    /// key, else the `~/.ssh/id_ed25519` file. The agent comes first, since
    /// a password manager's keys are only there, and a key file left over
    /// may be one no host knows.
    fn default_key(&self) -> Result<(String, Key)> {
        let public_path = self.home.join(".ssh/id_ed25519.pub");
        let private_path = self.home.join(".ssh/id_ed25519");
        let default = std::fs::read_to_string(&public_path)
            .ok()
            .map(|text| text.trim().to_owned());
        if let Some(public) = &default
            && self.in_agent(public)
        {
            return Ok((public.clone(), Key::InAgent(public.clone())));
        }
        let mut keys = self.agent_keys();
        if keys.len() == 1 {
            let (public, _) = keys.remove(0);
            return Ok((public.clone(), Key::InAgent(public)));
        }
        if let Some(public) = default
            && private_path.is_file()
        {
            return Ok((public, Key::File(private_path)));
        }
        if keys.is_empty() {
            bail!(
                "no SSH key to sign in with: the agent{} has none, and there's no \
                 ~/.ssh/id_ed25519; set `key` under `[sync]` in your butter config",
                self.agent_shown()
            );
        }
        bail!(
            "the SSH agent{} has several keys; say which to sign in with in your butter \
             config, such as `[sync]` `key = \"{}\"`. {}",
            self.agent_shown(),
            keys[0].1,
            self.agent_listing()
        )
    }

    fn agent_shown(&self) -> String {
        match &self.agent {
            Some(agent) => format!(" at {}", agent.display()),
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
        let listed: Vec<String> = keys
            .iter()
            .map(|(key, fingerprint)| {
                let comment = key.split_whitespace().nth(2).unwrap_or_default();
                format!("{fingerprint} {comment}").trim_end().to_owned()
            })
            .collect();
        format!("it holds {}", listed.join(", "))
    }

    /// Signs `statement` in `namespace`, as `ssh-keygen -Y sign` does, and
    /// returns the armored signature.
    pub fn sign(&self, namespace: &str, statement: &str) -> Result<String> {
        let dir = std::env::temp_dir().join(format!(
            "butter-sign-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("making {}", dir.display()))?;
        let signed = self.sign_in_dir(&dir, namespace, statement);
        let _ = std::fs::remove_dir_all(&dir);
        signed
    }

    fn sign_in_dir(&self, dir: &Path, namespace: &str, statement: &str) -> Result<String> {
        let write = |name: &str, text: &str| -> Result<PathBuf> {
            let path = dir.join(name);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut file| file.write_all(text.as_bytes()))
                .with_context(|| format!("writing {}", path.display()))?;
            Ok(path)
        };
        let message = write("statement", statement)?;
        let mut command = Command::new(&self.program);
        command.args(["-Y", "sign", "-n", namespace, "-f"]);
        let shown = match &self.key {
            Key::InAgent(public) => {
                command
                    .arg(write("key.pub", &format!("{public}\n"))?)
                    .arg("-U");
                key_part(public)
            }
            Key::File(path) => {
                command.arg(path);
                path.display().to_string()
            }
        };
        command.arg(&message);
        if let Some(agent) = &self.agent {
            command.env("SSH_AUTH_SOCK", agent);
        }
        // A passphrase or a password manager's prompt goes to the terminal.
        let output = command
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("running {}", self.program.display()))?;
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            let mut reason = format!(
                "{} couldn't sign in with {shown}: {}",
                self.program.display(),
                said.trim()
            );
            if matches!(self.key, Key::InAgent(_)) {
                reason.push_str(&format!("; {}", self.agent_listing()));
            }
            bail!(reason);
        }
        let signature = dir.join("statement.sig");
        std::fs::read_to_string(&signature)
            .with_context(|| format!("{} wrote no signature", self.program.display()))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const ED: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOb0X8yBMqWbYV4rBA0e9LXAvC2b4lQeVfSthRk2xuMB";
    const OTHER: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHH2N4Q0yCXyUJ0+9a+DZ9w+7OmNk3sTkqS5cRbwvIuH";

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A stand-in `ssh-add` whose agent holds `keys`, and records the
    /// socket it was asked about.
    fn agent_with(dir: &Path, keys: &[(&str, &str)]) -> PathBuf {
        let long: Vec<String> = keys
            .iter()
            .map(|(key, comment)| format!("{key} {comment}"))
            .collect();
        let short: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(n, (_, comment))| format!("256 SHA256:key{n} {comment} (ED25519)"))
            .collect();
        script(
            dir,
            "ssh-add",
            &format!(
                "echo \"$SSH_AUTH_SOCK\" > {0}/socket\nif [ \"$1\" = -L ]; then printf '{1}'; \
                 else printf '{2}'; fi",
                dir.display(),
                long.iter()
                    .map(|line| format!("{line}\\n"))
                    .collect::<String>(),
                short
                    .iter()
                    .map(|line| format!("{line}\\n"))
                    .collect::<String>(),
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
    fn a_key_is_named_by_its_text_its_fingerprint_or_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_add = agent_with(dir.path(), &[(ED, "work"), (OTHER, "home")]);

        // The key itself, as a password manager shows it.
        let signer = resolve(dir.path(), Some(&format!("{OTHER} home")), ssh_add.clone()).unwrap();
        assert_eq!(signer.key, Key::InAgent(format!("{OTHER} home")));

        // Its fingerprint, among the agent's keys.
        let signer = resolve(dir.path(), Some("SHA256:key1"), ssh_add.clone()).unwrap();
        assert_eq!(key_part(signer.public_key()), OTHER);
        let error = resolve(dir.path(), Some("SHA256:nope"), ssh_add.clone()).unwrap_err();
        assert!(error.to_string().contains("SHA256:key0 work"), "{error}");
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
        assert!(matches!(signer.key, Key::InAgent(_)));
        let mine = dir.path().join("mine.pub");
        std::fs::write(&mine, "ssh-ed25519 AAAAmine me\n").unwrap();
        let error = resolve(dir.path(), mine.to_str(), ssh_add.clone()).unwrap_err();
        assert!(error.to_string().contains("doesn't hold"), "{error}");
        std::fs::write(dir.path().join("mine"), "private").unwrap();
        let signer = resolve(dir.path(), mine.to_str(), ssh_add).unwrap();
        assert_eq!(signer.key, Key::File(dir.path().join("mine")));
    }

    #[test]
    fn without_a_key_the_agent_comes_first() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("home/.ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("id_ed25519.pub"), format!("{ED} file\n")).unwrap();
        std::fs::write(ssh.join("id_ed25519"), "private").unwrap();

        // The default key, when the agent holds it.
        let signer = resolve(
            dir.path(),
            None,
            agent_with(dir.path(), &[(OTHER, "a"), (ED, "b")]),
        )
        .unwrap();
        assert_eq!(key_part(signer.public_key()), ED);
        assert!(matches!(signer.key, Key::InAgent(_)));

        // Else the agent's only key, as with a password manager, though a
        // key file is there.
        let signer = resolve(dir.path(), None, agent_with(dir.path(), &[(OTHER, "home")])).unwrap();
        assert_eq!(key_part(signer.public_key()), OTHER);

        // Else the file.
        let signer = resolve(dir.path(), None, agent_with(dir.path(), &[])).unwrap();
        assert_eq!(signer.key, Key::File(ssh.join("id_ed25519")));

        // With several keys and no file, it says how to choose.
        std::fs::remove_file(ssh.join("id_ed25519")).unwrap();
        let several = agent_with(
            dir.path(),
            &[(OTHER, "work"), ("ssh-ed25519 AAAAthird", "x")],
        );
        let error = resolve(dir.path(), None, several).unwrap_err().to_string();
        assert!(error.contains("several keys"), "{error}");
        assert!(error.contains("key = \"SHA256:key0\""), "{error}");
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
            ssh_add,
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

        // A failure says what the agent holds.
        let failing = script(
            dir.path(),
            "failing",
            "echo 'Couldn'\"'\"'t find key in agent' >&2; exit 1",
        );
        let signer = Signer::resolve(
            Some(OTHER),
            Some(dir.path().join("agent.sock")),
            failing,
            agent_with(dir.path(), &[(ED, "work")]),
            dir.path().join("home"),
        )
        .unwrap();
        let error = signer.sign("butter-auth", "x").unwrap_err().to_string();
        assert!(error.contains("Couldn't find key in agent"), "{error}");
        assert!(error.contains("it holds SHA256:key0 work"), "{error}");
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

        let signed = (|| {
            let signer = Signer::resolve(
                Some("SHA256:".to_owned() + &fingerprint(&key.with_extension("pub"))).as_deref(),
                Some(socket.clone()),
                PathBuf::from("ssh-keygen"),
                PathBuf::from("ssh-add"),
                dir.path().to_owned(),
            )?;
            let signature = signer.sign("butter-test", "statement")?;
            Ok::<_, anyhow::Error>((signer.public_key().to_owned(), signature))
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

    fn fingerprint(public: &Path) -> String {
        let output = Command::new("ssh-keygen")
            .args(["-l", "-E", "sha256", "-f"])
            .arg(public)
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let field = text.split_whitespace().nth(1).unwrap();
        field.strip_prefix("SHA256:").unwrap().to_owned()
    }
}
