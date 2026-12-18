use std::io::Write;

use anyhow::Result;
use butter_core::Repo;
use butter_core::diff::{Change, diff_trees, is_binary};
use butter_core::revision::resolve;
use butter_core::tree::FileEntry;
use butter_store::EntryKind;
use similar::TextDiff;

use crate::ui;

/// Show the changes a commit makes compared with its parent.
#[derive(clap::Args)]
pub struct Args {
    /// The commit to show.
    #[arg(short, long, default_value = "@")]
    revision: String,

    /// List the changed files instead of their contents.
    #[arg(long)]
    summary: bool,
}

pub fn run(global: &ui::Global, args: Args) -> Result<()> {
    let repo = ui::open_repo_to_read(global)?;
    let id = resolve(&repo, &args.revision)?;
    let commit = repo.read_commit(&id)?;
    let parent_tree = match commit.parents.first() {
        Some(parent) => repo.read_commit(parent)?.tree,
        None => commit.tree,
    };
    let changes = diff_trees(repo.store(), &parent_tree, &commit.tree)?;

    let mut out = ui::stdout();
    write_changes(&mut out, &repo, &changes, args.summary)?;
    out.flush()?;
    Ok(())
}

/// Writes `changes` as a unified diff, or as one line per file with
/// `summary`.
pub fn write_changes(
    out: &mut impl Write,
    repo: &Repo,
    changes: &[Change],
    summary: bool,
) -> Result<()> {
    for change in changes {
        let path = ui::printable_path(&change.path);
        if summary {
            writeln!(out, "{} {path}", change.status_letter())?;
        } else {
            write_file_diff(out, repo, change, &path)?;
        }
    }
    Ok(())
}

fn write_file_diff(out: &mut impl Write, repo: &Repo, change: &Change, path: &str) -> Result<()> {
    writeln!(out, "diff {path}")?;
    // Large files' contents aren't compared, and may not be here at all.
    let large = |entry: &Option<FileEntry>| entry.is_some_and(|entry| entry.kind.is_large());
    if large(&change.before) || large(&change.after) {
        write_kind_change(out, change)?;
        if change.before.map(|entry| entry.id) != change.after.map(|entry| entry.id) {
            let size = |entry: &Option<FileEntry>| match entry {
                Some(FileEntry {
                    large: Some(meta), ..
                }) => ui::bytes(meta.size),
                Some(_) => "a file".to_owned(),
                None => "nothing".to_owned(),
            };
            writeln!(
                out,
                "Large file {path} differs: {} before, {} after",
                size(&change.before),
                size(&change.after)
            )?;
        }
        return Ok(());
    }
    let read = |entry: &Option<FileEntry>| -> Result<Vec<u8>> {
        match entry {
            Some(entry) => Ok(repo.read_blob(&entry.id)?),
            None => Ok(Vec::new()),
        }
    };
    let before = read(&change.before)?;
    let after = read(&change.after)?;
    write_kind_change(out, change)?;
    if before == after {
        return Ok(());
    }

    if is_binary(&before) || is_binary(&after) {
        writeln!(out, "Binary file {path} differs")?;
        return Ok(());
    }
    let before = String::from_utf8_lossy(&before);
    let after = String::from_utf8_lossy(&after);
    let old_name = match change.before {
        Some(_) => format!("a/{path}"),
        None => "/dev/null".to_owned(),
    };
    let new_name = match change.after {
        Some(_) => format!("b/{path}"),
        None => "/dev/null".to_owned(),
    };
    let diff = TextDiff::from_lines(before.as_ref(), after.as_ref());
    write!(
        out,
        "{}",
        diff.unified_diff()
            .context_radius(3)
            .header(&old_name, &new_name)
    )?;
    Ok(())
}

/// Says when a file is new, deleted, or of another kind now.
fn write_kind_change(out: &mut impl Write, change: &Change) -> Result<()> {
    let kinds = (
        change.before.map(|entry| entry.kind),
        change.after.map(|entry| entry.kind),
    );
    match kinds {
        (None, Some(kind)) => writeln!(out, "new {}", kind_name(kind))?,
        (Some(kind), None) => writeln!(out, "deleted {}", kind_name(kind))?,
        (Some(old), Some(new)) if old != new => {
            writeln!(out, "changed from {} to {}", kind_name(old), kind_name(new))?;
        }
        _ => {}
    }
    Ok(())
}

fn kind_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "file",
        EntryKind::Executable => "executable file",
        EntryKind::Symlink => "symlink",
        EntryKind::Tree => "directory",
        EntryKind::LargeFile => "large file",
        EntryKind::LargeExecutable => "large executable file",
    }
}
