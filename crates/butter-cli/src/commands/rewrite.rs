//! Commands that rewrite commits: abandon, rebase, squash, absorb, and edit.

use anyhow::Result;
use butter_core::Repo;
use butter_core::revision::resolve;
use butter_core::rewrite::{self, RebaseWhat, Rewritten, Squash};
use butter_store::ObjectId;

use crate::ui;

/// Drop commits. Their descendants go onto their parents, without their
/// changes, and bookmarks on them go to their parents.
#[derive(clap::Args)]
pub struct AbandonArgs {
    /// The commits to drop.
    #[arg(default_value = "@")]
    revisions: Vec<String>,

    /// Rewrite commits even if a remote's bookmark is on them.
    #[arg(long)]
    ignore_immutable: bool,
}

pub fn abandon(global: &ui::Global, args: AbandonArgs) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let ids = args
        .revisions
        .iter()
        .map(|revision| resolve(&repo, revision))
        .collect::<butter_core::Result<Vec<_>>>()?;
    let lines = ids
        .iter()
        .map(|id| ui::commit_line(&repo, id))
        .collect::<Result<Vec<_>>>()?;
    let rewritten = rewrite::abandon(&mut repo, &ids, args.ignore_immutable)?;
    for line in lines {
        println!("Abandoned {line}");
    }
    report(&repo, &rewritten)
}

/// Move commits onto another commit, keeping each one's own changes. With
/// none of `-r`, `-s`, or `-b`, moves the working copy's branch: every
/// commit it's built on that the destination isn't.
#[derive(clap::Args)]
pub struct RebaseArgs {
    /// Move only this commit; its children go onto its parents.
    #[arg(short, long, conflicts_with_all = ["source", "branch"])]
    revision: Option<String>,

    /// Move this commit and its descendants.
    #[arg(short, long, conflicts_with = "branch")]
    source: Option<String>,

    /// Move the branch this commit is on: every commit it's built on that
    /// the destination isn't, with their descendants.
    #[arg(short, long)]
    branch: Option<String>,

    /// The commit to move them onto.
    #[arg(short, long, visible_alias = "onto")]
    destination: String,

    /// Rewrite commits even if a remote's bookmark is on them.
    #[arg(long)]
    ignore_immutable: bool,
}

pub fn rebase(global: &ui::Global, args: RebaseArgs) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let destination = resolve(&repo, &args.destination)?;
    let what = match (&args.revision, &args.source, &args.branch) {
        (Some(revision), _, _) => RebaseWhat::Revision(resolve(&repo, revision)?),
        (_, Some(source), _) => RebaseWhat::Source(resolve(&repo, source)?),
        (_, _, Some(branch)) => RebaseWhat::Branch(resolve(&repo, branch)?),
        _ => RebaseWhat::Branch(repo.working_copy_commit_id()?),
    };
    let rewritten = rewrite::rebase(&mut repo, what, destination, args.ignore_immutable)?;
    if rewritten.is_empty() {
        println!("Nothing changed.");
        return Ok(());
    }
    println!(
        "Rebased {} commits onto {}",
        rewritten.replaced.len(),
        ui::commit_line(&repo, &destination)?
    );
    report(&repo, &rewritten)
}

/// Move a commit's changes into another commit, its parent by default. A
/// commit left with no changes is dropped, and its description goes with
/// its changes.
#[derive(clap::Args)]
pub struct SquashArgs {
    /// The commit whose changes move.
    #[arg(short, long, visible_alias = "from", default_value = "@")]
    revision: String,

    /// Where they go; the commit's parent by default.
    #[arg(short, long, visible_alias = "to")]
    into: Option<String>,

    /// The description the destination gets.
    #[arg(short, long)]
    message: Option<String>,

    /// Keep the commit even when it has no changes left.
    #[arg(long)]
    keep_emptied: bool,

    /// Rewrite commits even if a remote's bookmark is on them.
    #[arg(long)]
    ignore_immutable: bool,

    /// Move only the changes to these files or directories.
    paths: Vec<String>,
}

pub fn squash(global: &ui::Global, args: SquashArgs) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let from = resolve(&repo, &args.revision)?;
    let into = args
        .into
        .as_deref()
        .map(|into| resolve(&repo, into))
        .transpose()?;
    let squash = Squash {
        from: Some(from),
        into,
        paths: ui::paths_in_repo(&repo, &args.paths)?,
        description: args.message,
        keep_emptied: args.keep_emptied,
    };
    let rewritten = rewrite::squash(&mut repo, &squash, args.ignore_immutable)?;
    if rewritten.is_empty() {
        println!("Nothing changed.");
        return Ok(());
    }
    let into = into.unwrap_or_else(|| rewritten_parent(&repo, from));
    println!(
        "Squashed into {}",
        ui::commit_line(&repo, &rewritten.now(&into))?
    );
    report(&repo, &rewritten)
}

/// The parent `from` had, which a squash without `--into` used.
fn rewritten_parent(repo: &Repo, from: ObjectId) -> ObjectId {
    repo.store()
        .read::<butter_store::Commit>(&from)
        .ok()
        .and_then(|commit| commit.parents.first().copied())
        .unwrap_or(ObjectId::ROOT)
}

/// Move each hunk of a commit's changes into the commit below that wrote
/// the lines it replaces. Hunks that only add lines, or replace lines more
/// than one commit wrote, stay.
#[derive(clap::Args)]
pub struct AbsorbArgs {
    /// The commit whose changes move.
    #[arg(short, long, visible_alias = "from", default_value = "@")]
    revision: String,

    /// Move only the changes to these files or directories.
    paths: Vec<String>,
}

pub fn absorb(global: &ui::Global, args: AbsorbArgs) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let from = resolve(&repo, &args.revision)?;
    let paths = ui::paths_in_repo(&repo, &args.paths)?;
    let absorbed = butter_core::absorb::absorb(&mut repo, from, &paths)?;
    if absorbed.into.is_empty() {
        println!("Nothing to absorb.");
    }
    for (commit, paths) in &absorbed.into {
        let shown: Vec<String> = paths.iter().map(|path| ui::printable_path(path)).collect();
        println!(
            "Absorbed into {}: {}",
            ui::commit_line(&repo, commit)?,
            shown.join(", ")
        );
    }
    if absorbed.stayed > 0 {
        println!(
            "{} hunks stayed, since no one commit below wrote what they replace.",
            absorbed.stayed
        );
    }
    Ok(())
}

/// Check out a commit to edit it. Changes to the files then go into that
/// commit, and its descendants follow each new version.
#[derive(clap::Args)]
pub struct EditArgs {
    /// The commit to edit.
    revision: String,

    /// Edit the commit even if a remote's bookmark is on it.
    #[arg(long)]
    ignore_immutable: bool,
}

pub fn edit(global: &ui::Global, args: EditArgs) -> Result<()> {
    let mut repo = ui::open_repo(global)?;
    let id = resolve(&repo, &args.revision)?;
    rewrite::edit(&mut repo, id, args.ignore_immutable)?;
    println!("Working copy  (@) : {}", ui::commit_line(&repo, &id)?);
    Ok(())
}

/// Says which bookmarks were deleted, and where the working copy is now,
/// if a new one was started.
fn report(repo: &Repo, rewritten: &Rewritten) -> Result<()> {
    for name in &rewritten.deleted_bookmarks {
        println!("Deleted bookmark {name}, whose commit was on the root.");
    }
    if let Some(new) = rewritten.new_working_copy {
        println!("Working copy  (@) : {}", ui::commit_line(repo, &new)?);
    }
    Ok(())
}
