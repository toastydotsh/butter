//! Converting history between butter and Git. Git's own `fast-export` and
//! `fast-import` read and write its objects, so butter only speaks their
//! text stream.
//!
//! Both directions are lossy. Git has no change IDs, timelines, reviews,
//! or trust grants, so an export drops them, and an import makes new change
//! IDs from Git's commit IDs.
//!
//! [`index`] is apart from conversion: it keeps a `.git` with no history
//! that lists the files butter tracks.

mod export;
mod import;
pub mod index;
#[cfg(test)]
mod tests;

use std::io;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, Command, Output, Stdio};
use std::thread::JoinHandle;

use butter_store::{Signature, Timestamp};

use crate::error::{Error, Result};

pub use export::{Exported, export};
pub use import::{Imported, import};

/// Called as a conversion goes, with the commits converted so far and the
/// total.
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64);

/// Variables that point Git at another repository than the one in the
/// directory it runs in, as Git sets them for its hooks.
const REPOSITORY_VARIABLES: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
];

/// A `git` command run on the repository in `dir`, and only that one.
fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir);
    for variable in REPOSITORY_VARIABLES {
        command.env_remove(variable);
    }
    command
}

/// Runs `command`, with the `git` subcommand `what`, and returns what it
/// printed. Fails if it does.
fn run(command: &mut Command, what: &str) -> Result<Vec<u8>> {
    let output = command.stdin(Stdio::null()).output().map_err(spawn_error)?;
    if !output.status.success() {
        return Err(failed(what, &output.stderr));
    }
    Ok(output.stdout)
}

/// Runs `command` and returns its output, whether or not it succeeded.
fn output(command: &mut Command) -> Result<Output> {
    command.stdin(Stdio::null()).output().map_err(spawn_error)
}

/// Reads all of `stderr` on another thread, so Git never waits on it.
fn collect(mut stderr: ChildStderr) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = io::Read::read_to_end(&mut stderr, &mut text);
        text
    })
}

/// What `command`'s output says, one line without its line break.
fn trimmed(stdout: Vec<u8>) -> String {
    String::from_utf8_lossy(&stdout).trim_end().to_owned()
}

fn spawn_error(err: io::Error) -> Error {
    if err.kind() == io::ErrorKind::NotFound {
        return Error::Git(
            "converting needs Git; install it and make sure `git` is on your PATH".to_owned(),
        );
    }
    Error::Git(format!("couldn't run git: {err}"))
}

fn failed(what: &str, stderr: &[u8]) -> Error {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        return Error::Git(format!("`git {what}` failed"));
    }
    Error::Git(format!("`git {what}` failed: {stderr}"))
}

/// The top of the working tree of the Git repository `dir` is in, as
/// butter names directories. Fails for a bare repository, which has none.
fn toplevel(dir: &Path) -> Result<PathBuf> {
    let bare = output(git(dir).args(["rev-parse", "--is-bare-repository"]))?;
    if !bare.status.success() {
        return Err(Error::Git(format!(
            "{} isn't in a Git repository",
            dir.display()
        )));
    }
    if trimmed(bare.stdout) == "true" {
        return Err(Error::Git(format!(
            "{} is a bare Git repository; butter needs one with a working tree",
            dir.display()
        )));
    }
    let mut top = run(git(dir).args(["rev-parse", "--show-toplevel"]), "rev-parse")?;
    if top.last() == Some(&b'\n') {
        top.pop();
    }
    let top = PathBuf::from(crate::sys::os_str(&top).into_owned());
    // As `butter init` names it, whatever form Git prints it in.
    top.canonicalize()
        .map_err(|err| Error::Git(format!("finding {}: {err}", top.display())))
}

/// What deleting a Git repository's `.git` would lose that an import
/// doesn't bring.
pub struct GitLeftovers {
    /// Things whose loss is never worth a prompt: linked worktrees,
    /// submodules' repositories, and Git LFS objects.
    pub kept_for: Vec<&'static str>,
    /// Things worth naming before deleting, such as stashes.
    pub lost: Vec<&'static str>,
}

/// What `.git` at `root` holds that an import leaves behind.
pub fn leftovers(root: &Path) -> Result<GitLeftovers> {
    let git_dir = root.join(".git");
    let has_entries = |path: &str| {
        std::fs::read_dir(git_dir.join(path)).is_ok_and(|mut entries| entries.next().is_some())
    };
    let kept_for = [
        ("worktrees", "linked worktrees"),
        ("modules", "submodules"),
        ("lfs/objects", "Git LFS objects"),
    ]
    .into_iter()
    .filter(|(path, _)| has_entries(path))
    .map(|(_, what)| what)
    .collect();
    let mut lost = Vec::new();
    for (pattern, what) in [
        ("refs/stash", "stashes"),
        ("refs/remotes", "remote-tracking branches"),
        ("refs/notes", "notes"),
    ] {
        let found = run(
            git(root).args(["for-each-ref", "--count=1", "--format=x", pattern]),
            "for-each-ref",
        )?;
        if !found.is_empty() {
            lost.push(what);
        }
    }
    lost.extend(["config", "hooks"]);
    Ok(GitLeftovers { kept_for, lost })
}

/// The files Git sees as changed or untracked in the working tree at
/// `root`, ignoring what its ignore rules do.
pub fn changed_paths(root: &Path) -> Result<std::collections::BTreeSet<Vec<u8>>> {
    let listed = run(
        git(root).args([
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ]),
        "status",
    )?;
    Ok(listed
        .split(|&byte| byte == 0)
        .filter(|entry| entry.len() > 3)
        .map(|entry| entry[3..].to_vec())
        .collect())
}

/// Reads an identity as Git writes it, `Name <email> 1700000000 +0100`.
/// A time Git can't have written reads as the epoch.
fn parse_ident(text: &[u8]) -> Signature {
    let text = String::from_utf8_lossy(text);
    let (who, when) = match text.rfind('>') {
        Some(end) => (&text[..=end], text[end + 1..].trim()),
        None => (&text[..], ""),
    };
    let (name, email) = match who.rfind('<') {
        Some(start) => (who[..start].trim(), who[start + 1..].trim_end_matches('>')),
        None => (who.trim(), ""),
    };
    let mut parts = when.split_whitespace();
    let seconds: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let offset = parts.next().and_then(parse_offset).unwrap_or(0);
    Signature {
        name: name.to_owned(),
        email: email.to_owned(),
        timestamp: Timestamp {
            millis: seconds.saturating_mul(1000),
            tz_offset_minutes: offset,
        },
    }
}

/// Reads a time zone offset such as `+0100` or `-0530`, in minutes.
fn parse_offset(text: &str) -> Option<i16> {
    let (sign, digits) = match text.as_bytes().first()? {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return None,
    };
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i16 = digits[..2].parse().ok()?;
    let minutes: i16 = digits[2..].parse().ok()?;
    Some(sign * (hours * 60 + minutes))
}

/// Writes an identity as `git fast-import` reads one. Git can't hold
/// `<`, `>`, or line breaks in a name or email, so they're left out, and a
/// time has whole seconds.
fn format_ident(signature: &Signature) -> String {
    let clean = |text: &str| -> String {
        text.chars()
            .filter(|c| !matches!(c, '<' | '>' | '\n' | '\r' | '\0'))
            .collect::<String>()
            .trim()
            .to_owned()
    };
    let name = clean(&signature.name);
    let email = clean(&signature.email);
    let seconds = signature.timestamp.millis.div_euclid(1000);
    let offset = signature.timestamp.tz_offset_minutes;
    let sign = if offset < 0 { '-' } else { '+' };
    let offset = offset.unsigned_abs();
    let when = format!("{seconds} {sign}{:02}{:02}", offset / 60, offset % 60);
    if name.is_empty() {
        format!("<{email}> {when}")
    } else {
        format!("{name} <{email}> {when}")
    }
}

/// A path as `git fast-import` reads one: as it is, or quoted C-style when
/// it starts with a quote or holds a line break or other control character.
fn quote_path(path: &[u8]) -> Vec<u8> {
    let needs_quotes = path.first() == Some(&b'"') || path.iter().any(|&b| b < 0x20 || b == 0x7f);
    if !needs_quotes {
        return path.to_vec();
    }
    let mut quoted = vec![b'"'];
    for &byte in path {
        match byte {
            b'"' => quoted.extend_from_slice(b"\\\""),
            b'\\' => quoted.extend_from_slice(b"\\\\"),
            b'\n' => quoted.extend_from_slice(b"\\n"),
            b'\t' => quoted.extend_from_slice(b"\\t"),
            byte if byte < 0x20 || byte == 0x7f => {
                quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes());
            }
            byte => quoted.push(byte),
        }
    }
    quoted.push(b'"');
    quoted
}

/// A path as `git fast-export` writes one, quoted C-style or not.
fn unquote_path(text: &[u8]) -> Result<Vec<u8>> {
    let Some(inner) = text
        .strip_prefix(b"\"")
        .and_then(|rest| rest.strip_suffix(b"\""))
    else {
        return Ok(text.to_vec());
    };
    let bad = || {
        Error::Git(format!(
            "can't read the path {}",
            String::from_utf8_lossy(text)
        ))
    };
    let mut path = Vec::with_capacity(inner.len());
    let mut bytes = inner.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            path.push(byte);
            continue;
        }
        let escaped = bytes.next().ok_or_else(bad)?;
        path.push(match escaped {
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            b'0'..=b'3' => {
                let mut value = u32::from(escaped - b'0');
                for _ in 0..2 {
                    let digit = bytes
                        .next()
                        .filter(|digit| (b'0'..=b'7').contains(digit))
                        .ok_or_else(bad)?;
                    value = value * 8 + u32::from(digit - b'0');
                }
                u8::try_from(value).map_err(|_| bad())?
            }
            other => other,
        });
    }
    Ok(path)
}
