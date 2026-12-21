//! `butter import git` and `butter export git`: converting history from and
//! to Git. And `butter git index`, which lists butter's files for Git tools.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use butter_core::config::global_config_path;
use butter_core::repo::DEFAULT_WORKSPACE;

use crate::progress::Bar;
use crate::ui;

/// Create a butter repository from another version control system's history.
#[derive(clap::Args)]
pub struct ImportArgs {
    #[command(subcommand)]
    from: ImportFrom,
}

#[derive(clap::Subcommand)]
enum ImportFrom {
    /// Create a butter repository from a Git repository, beside its .git.
    ///
    /// Branches become bookmarks and tags become releases. The working copy
    /// starts on Git's HEAD, and changes Git hasn't committed become its
    /// changes. Git's repository isn't changed.
    ///
    /// This is one way: nothing keeps the two in sync afterwards.
    Git {
        /// A directory in the Git repository. Defaults to the current
        /// directory.
        path: Option<PathBuf>,
    },
}

/// Write butter's history to another version control system.
#[derive(clap::Args)]
pub struct ExportArgs {
    #[command(subcommand)]
    to: ExportTo,
}

#[derive(clap::Subcommand)]
enum ExportTo {
    /// Write bookmarks and releases to a Git repository, as branches and
    /// tags.
    ///
    /// This is lossy and replaces what Git has: change IDs, timelines,
    /// reviews, and trust grants don't carry over, commits no bookmark or
    /// release leads to are left out, and Git's branches and tags of the
    /// same names are replaced. Git's repository is created if there's none.
    Git {
        /// Where the Git repository is. Defaults to the directory .butter is
        /// in.
        path: Option<PathBuf>,
    },
}

/// Work with Git tools.
#[derive(clap::Args)]
pub struct GitArgs {
    #[command(subcommand)]
    command: GitCommand,
}

#[derive(clap::Subcommand)]
enum GitCommand {
    /// List the files butter tracks in .git/index now.
    ///
    /// With `[git] index = true`, butter keeps a .git with no commits whose
    /// index lists the files it tracks, for tools that ask Git which files
    /// belong to a project, such as Nix flakes. Every command updates it;
    /// this one fails if it can't, so a script can run it before such a
    /// tool.
    Index,
}

pub fn git(global: &ui::Global, args: GitArgs) -> Result<()> {
    let GitCommand::Index = args.command;
    let repo = ui::open_repo(global)?;
    if !repo.config().git.index {
        bail!(
            "listing files in .git/index is off; turn it on with `index = true` under `[git]` \
             in your butter.toml or the repository's .butter.override.toml"
        );
    }
    // Opening the repository already tried, and warned why it failed.
    if butter_core::git::index::sync(&repo).is_err() {
        bail!(".git/index doesn't list the files butter tracks");
    }
    println!(".git/index lists the files butter tracks");
    Ok(())
}

pub fn import(global: &ui::Global, args: ImportArgs) -> Result<()> {
    let ImportFrom::Git { path } = args.from;
    let dir = global.dir()?;
    let dir = path.map_or(dir.clone(), |path| dir.join(path));
    let mut bar = Bar::new("Importing", "commits");
    let imported =
        butter_core::git::import(&dir, global_config_path().as_deref(), &mut |done, total| {
            bar.set(done, total);
        })?;
    bar.finish();
    for warning in &imported.warnings {
        eprintln!("warning: {}", ui::printable(warning));
    }
    let root = imported.repo.root().to_owned();
    drop(imported.repo);
    // A snapshot records the changes Git hasn't committed.
    let repo = ui::open_repo(&ui::Global {
        repository: Some(root.clone()),
    })?;

    println!(
        "Imported {}, {}, and {} from Git into {}",
        plural(imported.commits, "commit"),
        plural(imported.bookmarks as u64, "bookmark"),
        plural(imported.releases as u64, "release"),
        ui::printable(&root.display().to_string())
    );
    if let Some(head) = imported.head {
        println!("Working copy on top of {}", ui::commit_line(&repo, &head)?);
        let working_copy = repo.read_commit(&repo.working_copy_commit_id()?)?;
        let head_tree = repo.read_commit(&head)?.tree;
        let changes = butter_core::diff::diff_trees(repo.store(), &head_tree, &working_copy.tree)?;
        if !changes.is_empty() {
            println!("Changes Git hadn't committed are in the working copy.");
        }
        warn_about_changes_git_hides(&root, &changes)?;
    }
    crate::commands::init::hint_identity(&repo);
    drop(repo);

    let git_dir = root.join(".git");
    // A worktree's .git is a file naming the repository elsewhere, which
    // isn't this one's to delete.
    if !git_dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return Ok(());
    }
    if !imported.warnings.is_empty() {
        println!("Kept .git, since butter left some of it out.");
        return Ok(());
    }
    let leftovers = butter_core::git::leftovers(&root)?;
    if !leftovers.kept_for.is_empty() {
        println!(
            "Kept .git, since it has {}, which butter doesn't import.",
            list(&leftovers.kept_for)
        );
        return Ok(());
    }
    offer_to_delete(
        &git_dir,
        &format!(
            "Delete .git? Its {} weren't imported.",
            list(&leftovers.lost)
        ),
    )
}

/// Warns about files butter records as changed though Git shows them as
/// they were, such as through line-ending conversion, filters, or ignore
/// rules outside `.gitignore`.
fn warn_about_changes_git_hides(root: &Path, changes: &[butter_core::diff::Change]) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let in_git = butter_core::git::changed_paths(root)?;
    let hidden: Vec<String> = changes
        .iter()
        .filter(|change| !in_git.contains(&change.path))
        .map(|change| ui::printable_path(&change.path))
        .collect();
    if hidden.is_empty() {
        return Ok(());
    }
    const SHOWN: usize = 5;
    let mut named = hidden[..hidden.len().min(SHOWN)].join(", ");
    if hidden.len() > SHOWN {
        named.push_str(&format!(", and {} more", hidden.len() - SHOWN));
    }
    eprintln!(
        "warning: the working copy changes {named}, which Git shows as unchanged or ignores; \
         Git's line-ending conversion, filters, or ignore rules outside .gitignore, such as \
         .git/info/exclude, can cause this. Check with `butter diff`"
    );
    Ok(())
}

/// `a`, `a and b`, or `a, b, and c`.
fn list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

pub fn export(global: &ui::Global, args: ExportArgs) -> Result<()> {
    let ExportTo::Git { path } = args.to;
    let repo = ui::open_repo_for_reading(global)?;
    let main_root = repo
        .repo_dir()
        .parent()
        .context("finding the repository's directory")?
        .to_owned();
    let dir = match path {
        Some(path) => global.dir()?.join(path),
        None => main_root.clone(),
    };
    let mut bar = Bar::new("Exporting", "commits");
    let exported = butter_core::git::export(&repo, &dir, &mut |done, total| {
        bar.set(done, total);
    })?;
    bar.finish();
    for warning in &exported.warnings {
        eprintln!("warning: {}", ui::printable(warning));
    }

    let into = if exported.created {
        "a new Git repository in"
    } else {
        "Git in"
    };
    println!(
        "Exported {}, {}, and {} to {into} {}",
        plural(exported.commits, "commit"),
        plural(exported.branches as u64, "branch"),
        plural(exported.tags as u64, "tag"),
        ui::printable(&dir.display().to_string())
    );
    if exported.created
        && let Some(head) = &exported.head
    {
        println!("Git's HEAD is on {}", ui::printable(head));
    }
    if exported.left_out > 0 {
        eprintln!(
            "warning: {} no bookmark or release leads to, so Git doesn't have {}",
            plural(exported.left_out as u64, "commit"),
            if exported.left_out == 1 { "it" } else { "them" }
        );
    }
    println!(
        "Git has no change IDs, timelines, reviews, or trust grants, so they weren't exported."
    );

    // Only a repository converted in place, which nothing else uses, is
    // offered for deletion.
    if !same_dir(&dir, &main_root) {
        return Ok(());
    }
    let others: Vec<&String> = repo
        .view()
        .workspaces
        .keys()
        .filter(|name| name.as_str() != DEFAULT_WORKSPACE)
        .collect();
    if !others.is_empty() {
        let names: Vec<String> = others.iter().map(|name| ui::printable(name)).collect();
        println!(
            "Kept .butter, since other workspaces use it: {}",
            names.join(", ")
        );
        return Ok(());
    }
    if exported.left_out > 0 || !exported.warnings.is_empty() {
        println!("Kept .butter, since Git doesn't have all of its history.");
        return Ok(());
    }
    let butter_dir = repo.repo_dir().to_owned();
    drop(repo);
    if ui::confirm(
        "Delete .butter? Git doesn't have its timelines, reviews, change IDs, or operation log.",
    )? {
        butter_core::watch::stop(&butter_dir);
        delete(&butter_dir)?;
    }
    Ok(())
}

fn offer_to_delete(dir: &Path, question: &str) -> Result<()> {
    if ui::confirm(question)? {
        delete(dir)?;
    }
    Ok(())
}

fn delete(dir: &Path) -> Result<()> {
    std::fs::remove_dir_all(dir).with_context(|| format!("deleting {}", dir.display()))?;
    println!("Deleted {}", ui::printable(&dir.display().to_string()));
    Ok(())
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// `1 commit`, `2 commits`; `1 branch`, `2 branches`.
fn plural(count: u64, noun: &str) -> String {
    let suffix = match (count, noun.ends_with("ch")) {
        (1, _) => "",
        (_, true) => "es",
        (_, false) => "s",
    };
    format!("{count} {noun}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_in_words() {
        assert_eq!(plural(1, "commit"), "1 commit");
        assert_eq!(plural(0, "commit"), "0 commits");
        assert_eq!(plural(2, "branch"), "2 branches");
        assert_eq!(plural(1, "branch"), "1 branch");
    }

    #[test]
    fn lists_in_words() {
        assert_eq!(list(&["config"]), "config");
        assert_eq!(list(&["config", "hooks"]), "config and hooks");
        assert_eq!(
            list(&["stashes", "config", "hooks"]),
            "stashes, config, and hooks"
        );
    }
}
