//! `butter setup`: a questionnaire that sets up butter on this machine.
//!
//! It asks for your name and email, which agent harnesses you use and
//! whether to add butter's hooks to them, which shells to add integration
//! and completions to, and which SSH key to sign in to hosts with. Then it
//! shows what it will change, and changes it. Without a terminal, flags say
//! what to set instead, so an agent or a script can run it.

mod install;
mod json;
mod tui;

use std::io::IsTerminal;

use anyhow::{Result, bail};

use crate::commands::hook::Harness;
use install::{Env, Outcome, Shell};

/// Set up butter on this machine: your name and email, agent harnesses'
/// hooks, shell integration and completions, and the SSH key to sign in
/// with. From a terminal, it asks; flags set things without asking.
#[derive(clap::Args)]
pub struct Args {
    /// Your name, for commits.
    #[arg(long)]
    name: Option<String>,

    /// Your email address, for commits.
    #[arg(long)]
    email: Option<String>,

    /// Add butter's hooks or plugin to an agent harness, to record its
    /// sessions. Repeat for several.
    #[arg(long = "harness", value_enum)]
    harnesses: Vec<Harness>,

    /// Add shell integration and completions to a shell's startup: bash,
    /// zsh, fish, or nu. Repeat for several.
    #[arg(long = "shell", value_parser = ["bash", "zsh", "fish", "nu"])]
    shells: Vec<String>,

    /// The SSH key to sign in to hosts with: a key file, the public key
    /// itself, or the `SHA256:` fingerprint of a key in the agent.
    #[arg(long)]
    key: Option<String>,

    /// Say what would change, and change nothing.
    #[arg(long)]
    dry_run: bool,
}

/// What setup will change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub name: Option<String>,
    pub email: Option<String>,
    pub harnesses: Vec<Harness>,
    pub shells: Vec<Shell>,
    pub key: Option<String>,
}

/// Why a name can't be used, if it can't.
pub fn check_name(name: &str) -> Option<&'static str> {
    name.trim()
        .is_empty()
        .then_some("Your name goes in every commit you make, so it can't be empty.")
}

/// Why an email address can't be used, if it can't.
pub fn check_email(email: &str) -> Option<&'static str> {
    let email = email.trim();
    let fine = email.split_once('@').is_some_and(|(user, domain)| {
        !user.is_empty() && !domain.is_empty() && !email.contains(char::is_whitespace)
    });
    (!fine).then_some("That doesn't look like an email address.")
}

impl Plan {
    fn is_empty(&self) -> bool {
        self == &Plan::default()
    }

    /// Each change, for people, and the file it's in.
    pub fn steps(&self, env: &Env) -> Vec<(String, String)> {
        let config = shown(env, &env.butter_config);
        let mut steps = Vec::new();
        match (&self.name, &self.email) {
            (Some(name), Some(email)) => {
                steps.push((
                    format!("Set your name to {name} and email to {email}"),
                    config.clone(),
                ));
            }
            (Some(name), None) => steps.push((format!("Set your name to {name}"), config.clone())),
            (None, Some(email)) => {
                steps.push((format!("Set your email to {email}"), config.clone()));
            }
            (None, None) => {}
        }
        if let Some(key) = &self.key {
            steps.push((format!("Sign in to hosts with {key}"), config));
        }
        for harness in &self.harnesses {
            let what = match harness {
                Harness::ClaudeCode | Harness::Codex => "hooks",
                Harness::Opencode | Harness::Pi => "plugin",
            };
            steps.push((
                format!("Add butter's {what} to {}", harness.name()),
                shown(env, &env.harness_file(*harness)),
            ));
        }
        for shell in &self.shells {
            steps.push((
                format!("Add shell integration and completions for {}", shell.name()),
                shown(env, &shell.file(env)),
            ));
        }
        steps
    }
}

/// A path with the home directory as `~`, for people.
fn shown(env: &Env, path: &std::path::Path) -> String {
    match path.strip_prefix(&env.home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// What a change was to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Config,
    Harness(Harness),
    Shell(Shell),
}

impl Part {
    fn name(self) -> String {
        match self {
            Part::Config => "butter's config".to_owned(),
            Part::Harness(harness) => harness.name().to_owned(),
            Part::Shell(shell) => format!("{} startup", shell.name()),
        }
    }
}

/// Makes the changes `plan` says, each one whatever the others did, and
/// returns what each did.
fn apply(env: &Env, plan: &Plan) -> Vec<(Part, Result<Outcome>)> {
    let mut done = Vec::new();
    if plan.name.is_some() || plan.email.is_some() || plan.key.is_some() {
        done.push((
            Part::Config,
            install::set_config(
                env,
                plan.name.as_deref(),
                plan.email.as_deref(),
                plan.key.as_deref(),
            ),
        ));
    }
    for harness in &plan.harnesses {
        done.push((
            Part::Harness(*harness),
            install::install_harness(env, *harness),
        ));
    }
    for shell in &plan.shells {
        let integration = crate::commands::shell::integration(shell.name());
        done.push((
            Part::Shell(*shell),
            install::install_shell(env, *shell, &integration),
        ));
    }
    done
}

/// Prints what `apply` did.
fn report(env: &Env, done: &[(Part, Result<Outcome>)]) -> Result<()> {
    let mut failed = 0;
    for (part, outcome) in done {
        let what = part.name();
        match outcome {
            Ok(Outcome::Unchanged(path)) => {
                println!("  {what}: already set up in {}", shown(env, path));
            }
            Ok(Outcome::Created(path)) => println!("  {what}: wrote {}", shown(env, path)),
            Ok(Outcome::Updated(path)) => println!("  {what}: updated {}", shown(env, path)),
            Ok(Outcome::Changed { path, backup }) => println!(
                "  {what}: updated {}, with the old one kept as {}",
                shown(env, path),
                shown(env, backup)
            ),
            Err(err) => {
                failed += 1;
                eprintln!("  {what}: {err:#}");
            }
        }
    }
    let changed = |wanted: Part| {
        done.iter().any(|(part, outcome)| {
            *part == wanted
                && matches!(
                    outcome,
                    Ok(Outcome::Created(_) | Outcome::Changed { .. } | Outcome::Updated(_))
                )
        })
    };
    if changed(Part::Harness(Harness::Codex)) {
        println!("Codex skips new hooks until you trust them: run /hooks in Codex.");
    }
    if changed(Part::Shell(Shell::Zsh)) && !install::zsh_has_compinit(env) {
        println!(
            "zsh completes commands once completion is on; add `autoload -Uz compinit && \
             compinit` to ~/.zshrc, before butter's line."
        );
    }
    if Shell::ALL.iter().any(|shell| changed(Part::Shell(*shell))) {
        println!("Open a new shell to use it.");
    }
    if failed > 0 {
        bail!("{failed} of the changes couldn't be made");
    }
    Ok(())
}

/// What setup starts from: what's set up already, and what's found.
#[derive(Debug, Clone)]
pub struct Current {
    /// The name and email butter's config has.
    pub name: Option<String>,
    pub email: Option<String>,
    /// What to suggest without them, from Git's config.
    pub suggested_name: String,
    pub suggested_email: String,
    /// Each harness, whether it's found here, and whether butter's hooks
    /// are in it.
    pub harnesses: Vec<(Harness, bool, bool)>,
    /// Each shell, whether it's used here, whether butter's integration is
    /// in its startup, and whether it's `$SHELL`.
    pub shells: Vec<(Shell, bool, bool, bool)>,
    /// The configured sign-in key, if any.
    pub key: Option<String>,
    /// The agent's keys, to choose from.
    pub agent_keys: Vec<crate::ssh::AgentKey>,
}

impl Current {
    fn find(env: &Env) -> Current {
        let config =
            butter_core::config::load(&env.home, Some(&env.butter_config)).unwrap_or_default();
        let git = |field: &str| {
            std::process::Command::new("git")
                .args(["config", "--global", field])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
                .unwrap_or_default()
        };
        let login = Shell::from_env();
        Current {
            suggested_name: config.user.name.clone().unwrap_or_else(|| git("user.name")),
            suggested_email: config
                .user
                .email
                .clone()
                .unwrap_or_else(|| git("user.email")),
            name: config.user.name.clone(),
            email: config.user.email.clone(),
            harnesses: Harness::ALL
                .iter()
                .map(|harness| {
                    (
                        *harness,
                        env.has_harness(*harness),
                        install::harness_installed(env, *harness),
                    )
                })
                .collect(),
            shells: Shell::ALL
                .iter()
                .map(|shell| {
                    let integration = crate::commands::shell::integration(shell.name());
                    (
                        *shell,
                        env.has_shell(*shell),
                        install::shell_installed(env, *shell, &integration),
                        login == Some(*shell),
                    )
                })
                .collect(),
            key: config.sync.key.clone(),
            agent_keys: crate::ssh::agent_keys(&config.sync),
        }
    }
}

pub fn run(args: Args) -> Result<()> {
    let env = Env::from_system()?;
    if let Some(problem) = args.name.as_deref().and_then(check_name) {
        bail!("{problem}");
    }
    if let Some(problem) = args.email.as_deref().and_then(check_email) {
        bail!("{problem}");
    }
    if let Some(key) = &args.key {
        // It must name a key butter can sign with before it's saved.
        let config =
            butter_core::config::load(&env.home, Some(&env.butter_config)).unwrap_or_default();
        crate::ssh::Signer::from_config(&config.sync, Some(key))
            .map_err(|err| anyhow::anyhow!("{err:#}"))?;
    }
    let plan = Plan {
        name: args.name.map(|name| name.trim().to_owned()),
        email: args.email.map(|email| email.trim().to_owned()),
        harnesses: args.harnesses,
        shells: args
            .shells
            .iter()
            .map(|name| Shell::named(name).expect("clap checked the shell"))
            .collect(),
        key: args.key,
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let plan = if !plan.is_empty() {
        plan
    } else if interactive {
        match tui::ask(&env, &Current::find(&env))? {
            Some(plan) => plan,
            None => {
                println!("Nothing was changed.");
                return Ok(());
            }
        }
    } else {
        bail!(
            "there's no terminal to ask in; say what to set with flags, such as \
             `butter setup --name NAME --email EMAIL --harness claude-code --shell zsh`"
        );
    };
    if plan.is_empty() {
        println!("Everything's set up already.");
        return Ok(());
    }
    if args.dry_run {
        println!("butter setup would:");
        for (step, file) in plan.steps(&env) {
            println!("  {step}, in {file}");
        }
        return Ok(());
    }
    println!("Setting up butter:");
    report(&env, &apply(&env, &plan))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_emails_are_checked() {
        assert!(check_name("  ").is_some());
        assert!(check_name("Essam").is_none());
        for bad in ["", "essam", "@example.com", "essam@", "es sam@example.com"] {
            assert!(check_email(bad).is_some(), "{bad:?}");
        }
        assert!(check_email("essam@example.com").is_none());
    }
}
