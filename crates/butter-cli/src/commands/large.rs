use anyhow::Result;
use butter_core::large::in_tree;
use butter_core::revision::resolve;
use clap::Subcommand;

use crate::commands::sync::{connect_for_reading, https_for};
use crate::ui;

/// Large files: kept outside the history's object store, and downloaded
/// when a checkout needs them. Which files are large is set in
/// `[large_files]`.
#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List a commit's large files, and whether each is here.
    List {
        #[arg(short, long, default_value = "@")]
        revision: String,
    },
    /// Download the large files a commit needs that aren't here.
    Fetch {
        #[arg(short, long, default_value = "@")]
        revision: String,
        /// The remote to download them from.
        #[arg(long, default_value = "origin")]
        remote: String,
    },
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    match args.command {
        Command::List { revision } => {
            let repo = ui::open_repo_to_read(global)?;
            let tree = repo.read_commit(&resolve(&repo, &revision)?)?.tree;
            for file in in_tree(&repo, &tree, false)? {
                let here = if repo.store().contains_large(&file.id) {
                    "here"
                } else {
                    "not here"
                };
                println!(
                    "{}  {}  {here}",
                    ui::printable_path(&file.path),
                    ui::bytes(file.meta.size)
                );
            }
        }
        Command::Fetch { revision, remote } => {
            let repo = ui::open_repo_to_read(global)?;
            let tree = repo.read_commit(&resolve(&repo, &revision)?)?.tree;
            let missing = in_tree(&repo, &tree, true)?;
            if missing.is_empty() {
                println!("Every large file is here.");
                return Ok(());
            }
            let https = https_for(&repo, &remote)?;
            let client = connect_for_reading(&repo, &remote, &https)?;
            let bytes = butter_core::sync::large::download(&repo, &client, &missing)?;
            println!(
                "Downloaded {} large files ({}).",
                missing.len(),
                ui::bytes(bytes)
            );
        }
    }
    Ok(())
}
