use anyhow::Result;
use butter_core::revision::resolve;
use butter_core::rewrite::{new_commit, new_on};

use crate::ui;

/// Start a new, empty commit on top of the working-copy commit, or of
/// another commit, and check it out.
#[derive(clap::Args)]
pub struct Args {
    /// The new commit's description.
    #[arg(short, long, default_value = "")]
    message: String,

    /// Start it on top of this commit instead, and check out its files.
    #[arg(short, long)]
    revision: Option<String>,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let commit_id = match &args.revision {
        Some(revision) => {
            let parent = resolve(&repo, revision)?;
            new_on(&mut repo, parent, args.message)?
        }
        None => new_commit(&mut repo, args.message)?,
    };
    println!(
        "Working copy  (@) : {}",
        ui::commit_line(&repo, &commit_id)?
    );
    Ok(())
}
