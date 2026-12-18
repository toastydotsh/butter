//! `butter setup`: a questionnaire that sets up butter on this machine.
//!
//! It asks for your name and email, which agent harnesses you use and
//! whether to add butter's hooks to them, whether to add shell integration
//! and completions, and which SSH key to sign in to hosts with. Then it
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

    /// Add shell integration and completions to this shell's startup.
    #[arg(long)]
    shell: Option<String>,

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
    pub shell: Option<Shell>,
    pub key: Option<String>,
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
                steps.push((format!("Set your email to {email}"), config.clone()))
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
        if let Some(shell) = self.shell {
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

/// Makes the changes `plan` says, each one whatever the others did, and
/// returns what each did.
pub fn apply(env: &Env, plan: &Plan) -> Vec<(String, Result<Outcome>)> {
    let mut done = Vec::new();
    if plan.name.is_some() || plan.email.is_some() || plan.key.is_some() {
        done.push((
            "butter's config".to_owned(),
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
            harness.name().to_owned(),
            install::install_harness(env, *harness),
        ));
    }
    if let Some(shell) = plan.shell {
        let integration = crate::commands::shell::integration(shell.name());
        done.push((
            format!("{} startup", shell.name()),
            install::install_shell(env, shell, &integration),
        ));
    }
    done
}

/// Prints what `apply` did.
fn report(env: &Env, done: &[(String, Result<Outcome>)]) -> Result<()> {
    let mut failed = 0;
    for (what, outcome) in done {
        match outcome {
            Ok(Outcome::Unchanged(path)) => {
                println!("  {what}: already set up in {}", shown(env, path));
            }
            Ok(Outcome::Created(path)) => println!("  {what}: wrote {}", shown(env, path)),
            Ok(Outcome::Changed { path, backup }) => println!(
                "  {what}: updated {}, keeping the old one as {}",
                shown(env, path),
                shown(env, backup)
            ),
            Err(err) => {
                failed += 1;
                eprintln!("  {what}: {err:#}");
            }
        }
    }
    if done
        .iter()
        .any(|(what, outcome)| what == "Codex" && outcome.is_ok())
    {
        println!("Codex asks you to trust new hooks: run /hooks in Codex.");
    }
    if failed > 0 {
        bail!("{failed} of the changes couldn't be made");
    }
    Ok(())
}

/// What setup starts from: what's set up already, and what's found.
#[derive(Debug, Clone)]
pub struct Current {
    pub name: String,
    pub email: String,
    /// Each harness, whether it's found here, and whether butter's hooks
    /// are in it.
    pub harnesses: Vec<(Harness, bool, bool)>,
    /// The shell `$SHELL` names, and whether its integration is there.
    pub shell: Option<(Shell, bool)>,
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
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
                .unwrap_or_default()
        };
        let name = config.user.name.clone().unwrap_or_else(|| git("user.name"));
        let email = config
            .user
            .email
            .clone()
            .unwrap_or_else(|| git("user.email"));
        Current {
            name,
            email,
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
            shell: Shell::from_env().map(|shell| (shell, install::shell_installed(env, shell))),
            key: config.sync.key.clone(),
            agent_keys: crate::ssh::agent_keys(&config.sync),
        }
    }
}

pub fn run(args: Args) -> Result<()> {
    let env = Env::from_system()?;
    let shell = match &args.shell {
        Some(name) => Some(Shell::named(name).ok_or_else(|| {
            anyhow::anyhow!("butter has no integration for {name:?}; use bash, zsh, fish, or nu")
        })?),
        None => None,
    };
    let plan = Plan {
        name: args.name,
        email: args.email,
        harnesses: args.harnesses,
        shell,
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
        println!("Nothing to change.");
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
