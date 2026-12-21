use std::path::PathBuf;

use anyhow::Result;
use butter_core::Repo;
use butter_core::config::global_config_path;

use crate::ui;

/// Create a repository.
#[derive(clap::Args)]
pub struct Args {
    /// The directory to create it in. Defaults to the current directory.
    path: Option<PathBuf>,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let dir = global.dir()?;
    let path = match args.path {
        Some(path) => dir.join(path),
        None => dir,
    };
    std::fs::create_dir_all(&path)?;
    let path = path.canonicalize()?;
    let repo = Repo::init(&path, global_config_path().as_deref())?;
    println!("Created a butter repository in {}", repo.root().display());
    hint_identity(&repo);
    Ok(())
}

/// Says how to set a name and email, if they aren't set.
pub fn hint_identity(repo: &Repo) {
    if repo.config().user.name.is_none() || repo.config().user.email.is_none() {
        eprintln!(
            "hint: set your name and email in ~/.config/butter/butter.toml:\n\n\
             [user]\nname = \"Your Name\"\nemail = \"you@example.com\""
        );
    }
}
