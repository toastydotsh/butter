use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use butter_core::Repo;
use butter_core::diff::diff_trees;
use butter_core::review::{self, NAMESPACE, TrustRoot};
use butter_core::revision::resolve;

use crate::ui;

/// Sign a review of a commit with your security key.
///
/// The review covers the commit's exact changes, which are listed before you
/// sign, so editing them later makes the commit unreviewed again. Set your
/// key in the global config, and list the people whose reviews count,
/// including you, in /etc/butter/butter.toml:
///
///     [review]
///     key = "~/.ssh/id_ed25519_sk"
///
///     [[review.reviewers]]
///     name = "Mohammad"
///     key = "sk-ssh-ed25519@openssh.com AAAA..."
///
/// On a Mac without a security key, the Secure Enclave works too: see
/// `docs/design.md` in butter's repository.
#[derive(clap::Args)]
pub struct Args {
    /// The commit to review.
    #[arg(default_value = "@")]
    revision: String,

    /// Set up signing with your system password instead of a security key,
    /// and print the reviewer entry to add to /etc/butter/butter.toml.
    #[arg(long, conflicts_with = "revision")]
    setup: bool,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    if args.setup {
        return setup();
    }
    let repo = ui::open_repo(global)?;
    let id = resolve(&repo, &args.revision)?;
    let signer = Signer::check(&repo)?;

    let payload = review::payload(&repo, &id)?;
    let commit = repo.read_commit(&id)?;
    let line = ui::commit_line(&repo, &id)?;
    eprintln!("Reviewing {line}");
    let changes = diff_trees(repo.store(), &payload.base, &commit.tree)?;
    if changes.is_empty() {
        eprintln!("  (no changes)");
    }
    for change in &changes {
        eprintln!(
            "  {} {}",
            change.status_letter(),
            ui::printable_path(&change.path)
        );
    }
    // Don't hold the workspace while waiting for a touch.
    drop(repo);

    eprintln!(
        "{} the review of exactly these changes: change {}, commit {}.",
        signer.prompt(),
        payload.change.to_letters(),
        payload.commit.to_hex()
    );
    let signature = signer.sign(
        NAMESPACE,
        &[&payload.change.to_letters(), &payload.commit.to_hex()],
        payload.encode().as_bytes(),
    )?;

    let repo = ui::open_repo_for_reading(global)?;
    let review = review::record(&repo, &payload, &signature)?;
    println!(
        "Reviewed {line} as {}",
        ui::printable(&review.reviewer.name)
    );
    Ok(())
}

/// Your review key, checked to be a security key that a trusted reviewer
/// holds, ready to sign with.
pub enum Signer {
    /// A security key or platform keychain, through `ssh-keygen`.
    SecurityKey {
        key_file: PathBuf,
        provider: Option<PathBuf>,
    },
    /// A key only root can read, through a helper that runs after the
    /// operating system asks for your password.
    SystemPassword(review::SystemSigner),
}

impl Signer {
    /// Your way of signing: the security key in your config if there is one,
    /// or else the system's password-protected helper.
    pub fn check(repo: &Repo) -> Result<Signer> {
        let (reviewers, root) = review::trusted_reviewers(repo)?;
        match &root {
            TrustRoot::System => {}
            TrustRoot::User => eprintln!(
                "warning: trusted reviewers come from your own config, which agents running \
                 as you can change; list them in {} instead",
                review::SYSTEM_CONFIG
            ),
            TrustRoot::Insecure(why) => bail!("no reviewer is trusted: {why}"),
        }
        let Some(key_file) = review::key_file(repo) else {
            if let Some(system) = review::system_signer() {
                // The helper's key can't be read without the password, so
                // whether it's trusted is checked after signing.
                return Ok(Signer::SystemPassword(system));
            }
            bail!(
                "set up a way to sign first: add `[review]` with \
                 `key = \"~/.ssh/id_ed25519_sk\"` to {} for a security key, or have an \
                 administrator install butter's system signer; see `butter review --help`",
                butter_core::config::global_config_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "your global config".to_owned())
            );
        };
        let key = review::read_public_key(&key_file)?;
        if !review::is_security_key(&key) {
            bail!(
                "{} isn't a security key; reviews need an ed25519-sk or ecdsa-sk key, \
                 made with `ssh-keygen -t ed25519-sk` or by your platform's keychain",
                key_file.display()
            );
        }
        if !reviewers
            .iter()
            .any(|reviewer| reviewer.key.key_data() == key.key_data())
        {
            bail!(
                "your key isn't a trusted reviewer's; add it to `[[review.reviewers]]` with \
                 key = \"{}\"",
                key.to_openssh().unwrap_or_default()
            );
        }
        Ok(Signer::SecurityKey {
            key_file,
            provider: repo.config().review.provider.clone(),
        })
    }

    /// What to ask the person to do before signing.
    pub fn prompt(&self) -> &'static str {
        match self {
            Signer::SecurityKey { .. } => "Touch your security key to sign",
            Signer::SystemPassword { .. } => "Enter your password when asked to sign",
        }
    }

    /// Signs `message` in `namespace`. `summary` names what's signed, such
    /// as the change, so a password prompt can show it.
    pub fn sign(&self, namespace: &str, summary: &[&str], message: &[u8]) -> Result<String> {
        match self {
            Signer::SecurityKey { key_file, provider } => {
                sign(key_file, provider.as_deref(), namespace, message)
            }
            Signer::SystemPassword(system) => {
                let command = match namespace {
                    "butter-review" => "sign-review",
                    "butter-trust" => "sign-trust",
                    "butter-host-redact" => "sign-host-redaction",
                    "butter-redact" => "sign-redaction",
                    "butter-unredact" => "sign-unredaction",
                    "butter-remove" => "sign-removal",
                    "butter-release" => "sign-release",
                    other => bail!("the system signer doesn't sign {other:?} statements"),
                };
                let mut args = vec![command];
                args.extend_from_slice(summary);
                let output = run_helper(system, &args, message)?;
                String::from_utf8(output).context("the signer's output isn't text")
            }
        }
    }
}

/// Runs the system signer through pkexec, which asks for your password.
fn run_helper(system: &review::SystemSigner, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new(&system.pkexec)
        // Never fall back to a password prompt on a terminal an agent can
        // read; only the desktop's authentication agent asks.
        .arg("--disable-internal-agent")
        .arg(&system.helper)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("running pkexec; is polkit installed?")?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input)
        .context("sending the statement to the signer")?;
    let output = child.wait_with_output().context("running pkexec")?;
    if !output.status.success() {
        bail!("the system signer didn't sign; was the password right?");
    }
    Ok(output.stdout)
}

/// Prints the reviewer entry for your system-password key, making the key
/// if needed.
fn setup() -> Result<()> {
    let Some(system) = review::system_signer() else {
        bail!(
            "butter's system signer isn't installed; {} must name it with \
             `[review] helper` and be owned by root",
            review::SYSTEM_CONFIG
        );
    };
    eprintln!("Enter your password to make or read your review key.");
    let public = run_helper(&system, &["public-key"], b"")?;
    let public = String::from_utf8(public).context("the signer's output isn't text")?;
    let name = std::env::var("USER").unwrap_or_default();
    println!(
        "Add this to {} as root:\n\n[[review.reviewers]]\nname = {name:?}\nkey = {:?}\n\
         signer = \"system-password\"\n\n\
         Add `grants = true` too if you'll trust agents with `butter trust add`.",
        review::SYSTEM_CONFIG,
        public.trim()
    );
    Ok(())
}

/// Signs `message` with `ssh-keygen -Y sign`, which asks the security key,
/// or the keychain behind `provider`.
fn sign(
    key_file: &Path,
    provider: Option<&Path>,
    namespace: &str,
    message: &[u8],
) -> Result<String> {
    let mut command = Command::new("ssh-keygen");
    command
        .args(["-q", "-Y", "sign", "-n", namespace, "-f"])
        .arg(key_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(provider) = provider {
        command.env("SSH_SK_PROVIDER", provider);
    }
    let mut child = command
        .spawn()
        .context("running ssh-keygen; is OpenSSH installed?")?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(message)
        .context("sending the review to ssh-keygen")?;
    let output = child.wait_with_output().context("running ssh-keygen")?;
    if !output.status.success() {
        bail!("ssh-keygen couldn't sign");
    }
    String::from_utf8(output.stdout).context("ssh-keygen's signature isn't text")
}
