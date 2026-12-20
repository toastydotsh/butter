use std::io::Write;

use anyhow::{Result, bail};
use butter_core::revision::resolve;
use butter_core::workspace;
use butter_store::Agent;
use clap::Subcommand;

use crate::ui;

/// Manage workspaces: separate directories, each with its own working copy.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add a workspace, starting from a new commit on top of a revision.
    Add {
        name: String,
        /// The commit to build on.
        #[arg(short, long, default_value = "@")]
        revision: String,
        /// The name of the agent working in the workspace.
        #[arg(long)]
        agent: Option<String>,
        /// The agent's model.
        #[arg(long)]
        model: Option<String>,
        /// The tool running the agent, such as Claude Code or OpenCode.
        #[arg(long)]
        harness: Option<String>,
        /// The agent's session ID in that tool.
        #[arg(long)]
        session: Option<String>,
    },
    /// List workspaces.
    #[command(alias = "ls")]
    List,
    /// Remove a workspace from the repository.
    Forget {
        name: String,
        /// Also delete the workspace's directory, after recording its files.
        #[arg(long)]
        delete: bool,
    },
    /// Print a workspace's directory.
    Path {
        /// Defaults to the current workspace.
        name: Option<String>,
    },
    /// Change to a workspace's directory. Needs `butter shell init`.
    Cd { name: String },
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    match args.command {
        Command::Add {
            name,
            revision,
            agent,
            model,
            harness,
            session,
        } => {
            let mut repo = ui::open_repo(global)?;
            let base = resolve(&repo, &revision)?;
            let agent =
                (agent.is_some() || model.is_some() || harness.is_some() || session.is_some())
                    .then(|| Agent {
                        name: agent.unwrap_or_default(),
                        model: model.unwrap_or_default(),
                        harness: harness.unwrap_or_default(),
                        session: session.unwrap_or_default(),
                    });
            let path = workspace::add(&mut repo, &name, base, agent)?;
            println!("Added workspace {name} in {}", path.display());
            Ok(())
        }
        Command::List => list(global),
        Command::Forget { name, delete } => {
            let mut repo = ui::open_repo(global)?;
            let path = workspace::path(&repo, &name)?;
            workspace::forget(&mut repo, &name, delete)?;
            if delete {
                println!("Forgot workspace {name} and deleted {}", path.display());
            } else {
                println!(
                    "Forgot workspace {name}; its files are still in {}",
                    path.display()
                );
            }
            Ok(())
        }
        Command::Path { name } => {
            let repo = ui::open_repo_for_reading(global)?;
            let name = name.unwrap_or_else(|| repo.workspace_name().to_owned());
            let path = workspace::path(&repo, &name)?;
            if !path.is_absolute() {
                bail!("workspace {name} has a relative path, {}", path.display());
            }
            let mut out = ui::stdout();
            out.write_all(path.as_os_str().as_encoded_bytes())?;
            out.write_all(b"\n")?;
            out.flush()?;
            Ok(())
        }
        Command::Cd { .. } => bail!(
            "changing directory needs shell integration; see `butter shell init --help`.\n\
             Without it, run `cd \"$(butter workspace path NAME)\"`."
        ),
    }
}

fn list(global: &ui::Global) -> Result<()> {
    let repo = ui::open_repo_to_read(global)?;
    let mut out = ui::stdout();
    for (name, entry) in &repo.view().workspaces {
        let marker = if name == repo.workspace_name() {
            '@'
        } else {
            ' '
        };
        writeln!(
            out,
            "{marker} {name}: {}",
            ui::commit_line(&repo, &entry.commit)?
        )?;
        if let Some(agent) = &entry.agent {
            writeln!(out, "    agent: {}", ui::agent(agent))?;
        }
    }
    out.flush()?;
    Ok(())
}
