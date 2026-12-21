//! Helpers shared by commands: opening the repository and formatting output.

use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result};
use butter_core::Repo;
use butter_core::config::global_config_path;
use butter_core::working_copy::snapshot;
use butter_store::{Commit, ObjectId};

const SHORT_ID_LEN: usize = 8;

/// Buffered standard output. Commands can print thousands of lines, and
/// unbuffered output costs a system call per line.
pub fn stdout() -> std::io::BufWriter<std::io::StdoutLock<'static>> {
    std::io::BufWriter::new(std::io::stdout().lock())
}

/// Options that apply to every command.
#[derive(clap::Args)]
pub struct Global {
    /// Use the repository containing this directory instead of the current
    /// one.
    #[arg(short = 'R', long, global = true, value_name = "PATH")]
    pub repository: Option<PathBuf>,
}

impl Global {
    /// The directory the command works in.
    pub fn dir(&self) -> Result<PathBuf> {
        let cwd = env::current_dir()?;
        match &self.repository {
            // Resolve `..` and symlinks for real, so `-R ../x` means the
            // directory `x` and not whatever its path looks like.
            Some(path) => cwd
                .join(path)
                .canonicalize()
                .with_context(|| format!("can't use {}", path.display())),
            None => Ok(cwd),
        }
    }
}

/// Opens the repository to read its view, without snapshotting or waiting
/// for other commands.
pub fn open_repo_for_reading(global: &Global) -> Result<Repo> {
    let dir = global.dir()?;
    Ok(Repo::open_for_reading(
        &dir,
        global_config_path().as_deref(),
    )?)
}

/// Opens the repository containing the working directory and snapshots the
/// working copy, so every command sees the latest files.
pub fn open_repo(global: &Global) -> Result<Repo> {
    let dir = global.dir()?;
    let mut repo = Repo::open(&dir, global_config_path().as_deref(), &mut || {
        eprintln!("Waiting for another butter command, or the watcher, to finish...");
    })?;
    let result = snapshot(&mut repo)?;
    if !result.watched {
        crate::commands::watch::start_if_wanted(&repo);
    }
    if let Some(kept) = butter_core::working_copy::take_kept_edits(&repo) {
        eprintln!(
            "warning: an earlier command stopped before updating the files, and they were \
             edited since; the edits are kept in {}, and the files now match the working copy",
            commit_line(&repo, &kept)?
        );
    }
    if let Some(error) = result.timeline_error {
        eprintln!("warning: couldn't update the timeline: {error}");
    }
    if let Some(error) = result.git_index_error {
        eprintln!("warning: {}", printable(&error));
    }
    for skipped in result.skipped {
        eprintln!(
            "warning: not tracking {}: {}",
            skipped.path.display(),
            skipped.reason
        );
    }
    for (commit, paths) in &result.left_behind {
        eprintln!(
            "warning: {} stays on the earlier version of the working copy, since rebasing \
             it would conflict in {}",
            commit_line(&repo, commit)?,
            butter_core::merge::describe_conflicts(paths)
        );
    }
    Ok(repo)
}

/// Opens the repository and snapshots the working copy like [`open_repo`],
/// then lets go of the workspace, so hooks and other commands can use it
/// while this one prints, which may wait on a pager, or waits on a host. For
/// commands that only read, or that record operations only through core
/// functions that take the lock back for it, such as fetch and push.
pub fn open_repo_to_read(global: &Global) -> Result<Repo> {
    let mut repo = open_repo(global)?;
    repo.unlock_workspace();
    Ok(repo)
}

/// Asks a yes-or-no question on the terminal. Anything but yes is no, and
/// without a terminal to ask on, the answer is no.
pub fn confirm(question: &str) -> Result<bool> {
    use std::io::{IsTerminal, Write};

    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(false);
    }
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("reading the answer")?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

pub fn short_change_id(commit: &Commit) -> String {
    short_change(&commit.change_id)
}

pub fn short_change(change: &butter_store::ChangeId) -> String {
    change.to_letters()[..SHORT_ID_LEN].to_owned()
}

pub fn short_commit_id(id: &ObjectId) -> String {
    id.to_hex()[..SHORT_ID_LEN].to_owned()
}

/// Escapes control characters, so text from a commit or path can't send
/// escape sequences to the terminal.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if (c.is_control() && c != '\t') || is_invisible_format(c) {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Characters that change how text around them is shown without showing
/// themselves: bidirectional overrides, which can make text read in a
/// different order than it is stored, zero-width and other invisible
/// characters, line separators, and tag characters, which can hide text.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// A path from a tree, ready to print.
/// A size for people: bytes, or KiB, MiB, or GiB with one decimal.
pub fn bytes(size: u64) -> String {
    const UNITS: [&str; 3] = ["KiB", "MiB", "GiB"];
    if size < 1024 {
        return format!("{size} B");
    }
    let mut value = size as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Paths given on the command line, relative to the current directory, as
/// paths in the repository, with `/` between components. Empty, meaning
/// every path, if one of them is the repository's root.
pub fn paths_in_repo(repo: &Repo, paths: &[String]) -> Result<Vec<Vec<u8>>> {
    use std::path::{Component, PathBuf};

    let cwd = std::env::current_dir().context("finding the current directory")?;
    let mut found = Vec::new();
    for path in paths {
        // `..` is resolved by name, never past the root, without following
        // symlinks.
        let mut absolute = PathBuf::new();
        for component in cwd.join(path).components() {
            match component {
                Component::ParentDir => {
                    absolute.pop();
                }
                Component::CurDir => {}
                other => absolute.push(other),
            }
        }
        let relative = absolute
            .strip_prefix(repo.root())
            .with_context(|| format!("{path} is outside the repository"))?;
        if relative.as_os_str().is_empty() {
            return Ok(Vec::new());
        }
        found.push(butter_core::sys::path_bytes(relative).into_owned());
    }
    Ok(found)
}

pub fn printable_path(path: &[u8]) -> String {
    printable(&String::from_utf8_lossy(path))
}

/// The first line of a commit's description, or a placeholder.
pub fn title(commit: &Commit) -> String {
    let title = commit
        .description
        .lines()
        .next()
        .filter(|line| !line.trim().is_empty())
        .unwrap_or("(no description)");
    printable(title)
}

/// Whether a commit changes nothing compared with its first parent.
pub fn is_empty(repo: &Repo, commit: &Commit) -> Result<bool> {
    match commit.parents.first() {
        Some(parent) => Ok(repo.read_commit(parent)?.tree == commit.tree),
        None => Ok(true),
    }
}

/// A one-line description such as `kxlmnopq 1a2b3c4d (empty) Fix the parser`.
pub fn commit_line(repo: &Repo, id: &ObjectId) -> Result<String> {
    if *id == ObjectId::ROOT {
        return Ok(format!(
            "{} {} root",
            "z".repeat(SHORT_ID_LEN),
            short_commit_id(id)
        ));
    }
    let commit = repo.read_commit(id)?;
    let empty = if is_empty(repo, &commit)? {
        "(empty) "
    } else {
        ""
    };
    Ok(format!(
        "{} {} {empty}{}",
        short_change_id(&commit),
        short_commit_id(id),
        title(&commit)
    ))
}

/// Formats a timestamp in the time zone it was recorded in, such as
/// `2026-12-17 14:05`.
pub fn format_time(timestamp: &butter_store::Timestamp) -> String {
    use jiff::tz::{Offset, TimeZone};

    let Ok(instant) = jiff::Timestamp::from_millisecond(timestamp.millis) else {
        return "(invalid time)".to_owned();
    };
    let offset =
        Offset::from_seconds(i32::from(timestamp.tz_offset_minutes) * 60).unwrap_or(Offset::UTC);
    instant
        .to_zoned_datetime(TimeZone::fixed(offset))
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
}

/// `Name <email>`, or a placeholder when neither is set.
pub fn author(signature: &butter_store::Signature) -> String {
    let name = printable(&signature.name);
    let email = printable(&signature.email);
    match (name.as_str(), email.as_str()) {
        ("", "") => "(no author)".to_owned(),
        (name, "") => name.to_owned(),
        ("", email) => format!("<{email}>"),
        (name, email) => format!("{name} <{email}>"),
    }
}

/// An agent's details, such as `Builder, claude-opus-5-5, OpenCode`.
pub fn agent(agent: &butter_store::Agent) -> String {
    let details: Vec<String> = [&agent.name, &agent.model, &agent.harness, &agent.session]
        .into_iter()
        .filter(|field| !field.is_empty())
        .map(|field| printable(field))
        .collect();
    details.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_control_characters() {
        assert_eq!(printable("plain\ttext"), "plain\ttext");
        assert_eq!(printable("evil\u{1b}[2J"), "evil\\u{1b}[2J");
        assert_eq!(printable_path(b"a\nb"), "a\\u{a}b");
        assert_eq!(printable("safe\u{202e}txt.exe"), "safe\\u{202e}txt.exe");
        assert_eq!(printable("zero\u{200b}width"), "zero\\u{200b}width");
        assert_eq!(printable("tag\u{e0041}"), "tag\\u{e0041}");
        assert_eq!(printable("line\u{2028}sep"), "line\\u{2028}sep");
        assert_eq!(printable("café ✓"), "café ✓");
    }
}
