use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use butter_core::Repo;
use butter_core::config::global_config_path;
use butter_core::watch;

use crate::ui;

/// How long after a watcher fails to start commands wait before trying
/// again.
const RETRY_AFTER: Duration = Duration::from_secs(3600);

/// Show, start, or stop the workspace's filesystem watcher.
///
/// Commands start a watcher by themselves, unless `[watch] enabled = false`
/// is in the global config. It makes snapshots look only at files that
/// changed, records edits made without a harness hook, and exits after an
/// hour with nothing to do.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Option<WatchCommand>,
}

#[derive(clap::Subcommand)]
enum WatchCommand {
    /// Show whether a watcher is running. The default.
    Status,
    /// Start a watcher in the background.
    Start,
    /// Stop the watcher.
    Stop,
    /// Run a watcher in the foreground.
    #[command(hide = true)]
    Serve,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let repo = ui::open_repo_for_reading(global)?;
    match args.command.unwrap_or(WatchCommand::Status) {
        WatchCommand::Status => match watch::status(repo.workspace_dir()) {
            Some(status) => println!(
                "Watching {} (process {}).",
                ui::printable(&repo.root().display().to_string()),
                status.pid
            ),
            None => println!("No watcher is running for this workspace."),
        },
        WatchCommand::Start => {
            watch::clear_failures(repo.workspace_dir());
            if watch::status(repo.workspace_dir()).is_some() {
                println!("A watcher is already running.");
            } else {
                start(&repo)?;
                println!("Started a watcher.");
            }
        }
        WatchCommand::Stop => {
            watch::clear_failures(repo.workspace_dir());
            if watch::stop(repo.workspace_dir()) {
                println!("Stopped the watcher.");
            } else {
                println!("No watcher is running for this workspace.");
            }
        }
        WatchCommand::Serve => serve(&repo)?,
    }
    Ok(())
}

/// Starts a watcher for `repo`'s workspace if commands should, and one
/// didn't fail to start there lately. Called when a snapshot found none.
pub fn start_if_wanted(repo: &Repo) {
    if repo.config().watch.enabled && !watch::held_off(repo.workspace_dir(), RETRY_AFTER) {
        let _ = start(repo);
    }
}

/// Starts `butter watch serve` in the background, detached from this
/// command.
fn start(repo: &Repo) -> Result<()> {
    let exe = std::env::current_exe().context("finding the butter program")?;
    Command::new(exe)
        .current_dir(repo.root())
        .arg("-R")
        .arg(repo.root())
        .args(["watch", "serve"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting a watcher")?;
    Ok(())
}

fn serve(repo: &Repo) -> Result<()> {
    // Its own session, so closing the terminal that started it doesn't
    // stop it.
    #[cfg(unix)]
    let _ = rustix::process::setsid();
    let root = repo.root().to_owned();
    let global = global_config_path();
    let snapshot_root = root.clone();
    let options = watch::Options {
        root,
        idle: Duration::from_secs(repo.config().watch.idle_minutes.saturating_mul(60)),
        settle: Duration::from_secs(2),
        settle_at_most: Duration::from_secs(30),
        on_settled: Some(Box::new(move || {
            watch::snapshot_settled(&snapshot_root, global.as_deref())
        })),
    };
    let served = watch::serve(options);
    if let Err(err) = &served {
        watch::record_failure(repo.workspace_dir(), &err.to_string());
    }
    Ok(served?)
}
