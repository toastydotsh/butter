use anyhow::Result;
use butter_core::gc::{MAX_KEPT, collect};

use crate::ui;

/// Forget old operations, and delete what nothing refers to any more.
///
/// Keeps the newest operations, and everything their views, the working
/// copies, the timelines, and unfinished pushes refer to. Undo and redo
/// can't go back past the operations kept. Commands that run meanwhile fail
/// and ask to be run again.
#[derive(clap::Args)]
pub struct Args {
    /// How many operations to keep, at most 1,024.
    #[arg(long, default_value_t = MAX_KEPT)]
    keep: usize,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let collected = collect(&mut repo, args.keep)?;
    let mib = collected.deleted_bytes as f64 / (1024.0 * 1024.0);
    println!(
        "Deleted {} objects ({mib:.1} MiB).",
        collected.deleted_objects
    );
    if collected.forgot_history {
        println!(
            "Kept the last {} operations; undo can't go back further.",
            collected.kept_operations
        );
    }
    Ok(())
}
