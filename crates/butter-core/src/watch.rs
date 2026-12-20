//! The filesystem watcher: a process per workspace that listens for file
//! changes, so a snapshot only looks at the paths that changed instead of
//! every file.
//!
//! A snapshot asks the watcher what changed since the token it saved last
//! time. The watcher answers with the paths and a new token, or says a full
//! scan is needed: when it started after that token, lost events, or saw
//! too much change to list. Before answering, it creates a cookie file in
//! the workspace and waits for the event, so every change made before the
//! question is in the answer.
//!
//! The watcher talks over a Unix socket in the workspace's private
//! `.butter/watch-1` directory, so only its owner can reach it. A workspace
//! too deep for a socket path reaches it through `/proc/self/fd` on Linux,
//! or else through a private directory in the user's runtime directory.
//!
//! Windows has no Unix sockets in std, so there's no watcher there yet, and
//! every snapshot scans the whole working copy.

#[cfg(unix)]
mod client;
#[cfg(unix)]
mod protocol;
#[cfg(unix)]
mod server;
#[cfg(unix)]
mod watches;

use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
pub use client::{query, status, stop};
#[cfg(unix)]
pub use server::serve;

use crate::repo::Repo;
use crate::working_copy::{Recording, snapshot_with};

/// The watcher's directory inside a workspace's `.butter` directory. Its
/// number changes whenever the protocol or the socket's place does, so a
/// watcher left running by an older butter, which holds the old
/// directory's lock, never keeps a new one from starting.
const WATCH_DIR: &str = "watch-1";

/// The longest socket path every platform accepts.
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 100;

/// Where the watcher stands in its stream of changes. A snapshot saves the
/// token it was answered with, and asks what changed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The watcher process's random ID. A token from another process means
    /// a full scan.
    pub watcher: String,
    /// How many changes the watcher had seen.
    pub seq: u64,
}

/// A watcher's answer to what changed.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    /// Only these paths, relative to the root, changed since the token
    /// asked about.
    Changes { token: Token, paths: Vec<Vec<u8>> },
    /// Anything may have changed: scan everything.
    Rescan { token: Token },
}

impl Answer {
    pub fn token(&self) -> &Token {
        match self {
            Answer::Changes { token, .. } | Answer::Rescan { token } => token,
        }
    }
}

/// A running watcher.
#[derive(Debug, PartialEq, Eq)]
pub struct Status {
    pub pid: u32,
    pub token: Token,
}

/// How a watcher runs.
pub struct Options {
    /// The workspace's root.
    pub root: PathBuf,
    /// Exit after this long with no changes and no questions.
    pub idle: Duration,
    /// How long changes must pause before `on_settled` runs.
    pub settle: Duration,
    /// The longest `on_settled` waits while changes keep coming.
    pub settle_at_most: Duration,
    /// Runs once changes pause, such as to snapshot the workspace and record
    /// the edit. Returns `false` to be run again later, such as when a
    /// command is using the workspace.
    pub on_settled: Option<Box<dyn FnMut() -> bool>>,
}

/// What changed since `since`. Windows has no watcher to answer.
#[cfg(windows)]
pub fn query(_workspace_dir: &Path, _since: Option<&Token>) -> Option<Answer> {
    None
}

/// The workspace's watcher; Windows has none.
#[cfg(windows)]
pub fn status(_workspace_dir: &Path) -> Option<Status> {
    None
}

/// Stops the workspace's watcher; Windows has none to stop.
#[cfg(windows)]
pub fn stop(_workspace_dir: &Path) -> bool {
    false
}

#[cfg(windows)]
pub fn serve(_options: Options) -> crate::error::Result<()> {
    Err(crate::error::Error::Io {
        context: "starting the watcher".to_owned(),
        source: std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "the watcher isn't available on Windows yet",
        ),
    })
}

fn watch_dir(workspace_dir: &Path) -> PathBuf {
    workspace_dir.join(WATCH_DIR)
}

/// Where a watcher's socket is, and what must stay open to reach it there.
#[cfg(unix)]
struct SocketPath {
    path: PathBuf,
    /// On Linux, a deep workspace's watch directory, reached through
    /// `/proc/self/fd`.
    _dir: Option<rustix::fd::OwnedFd>,
}

/// The watcher's socket, in the workspace's private watch directory. A
/// path too long for a socket is reached through a descriptor for the
/// directory on Linux, or else is named for the workspace in a private
/// `butter` directory in the user's runtime directory. `create` makes that
/// directory, for the watcher; commands only look.
#[cfg(unix)]
fn socket_path(workspace_dir: &Path, create: bool) -> Option<SocketPath> {
    let dir = watch_dir(workspace_dir);
    if !is_private_dir(&dir) {
        return None;
    }
    let path = dir.join("sock");
    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        return Some(SocketPath { path, _dir: None });
    }
    deep_socket_path(&dir, workspace_dir, create)
}

/// A socket path for a watch directory too deep to name directly: through
/// a descriptor for it, which only Linux can do with `O_PATH` and
/// `/proc/self/fd`.
#[cfg(target_os = "linux")]
fn deep_socket_path(dir: &Path, _workspace_dir: &Path, _create: bool) -> Option<SocketPath> {
    use rustix::fd::AsRawFd;
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        dir,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let path = PathBuf::from(format!("/proc/self/fd/{}/sock", fd.as_raw_fd()));
    Some(SocketPath {
        path,
        _dir: Some(fd),
    })
}

/// A socket path for a watch directory too deep to name directly: one named
/// for the workspace in a private `butter` directory in the user's runtime
/// directory.
#[cfg(all(unix, not(target_os = "linux")))]
fn deep_socket_path(_dir: &Path, workspace_dir: &Path, create: bool) -> Option<SocketPath> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(PathBuf::from)?;
    let dir = runtime.join("butter");
    if create {
        let _ = crate::repo::create_private_dir_all(&dir);
    }
    if !is_private_dir(&dir) {
        return None;
    }
    let real = std::fs::canonicalize(workspace_dir).ok()?;
    let hash = blake3::hash(real.as_os_str().as_encoded_bytes()).to_hex();
    let path = dir.join(format!("{}.sock", &hash[..32]));
    (path.as_os_str().len() <= MAX_SOCKET_PATH).then_some(SocketPath { path, _dir: None })
}

/// Whether `dir` is a directory, not a symlink, that only this user can
/// reach, so nobody else can put a socket there.
fn is_private_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir)
        .is_ok_and(|metadata| metadata.is_dir() && crate::sys::is_private(&metadata))
}

/// Writes a small file in the private directory `dir`, never through a
/// symlink or a file planted at its name: it writes a new file and renames
/// it into place. Not synced to disk; these files are hints.
pub(crate) fn write_private(dir: &Path, name: &str, contents: &[u8]) -> bool {
    use std::io::Write;
    let temporary = dir.join(format!(".{name}.{}", butter_store::durable::random_name()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| file.write_all(contents))
        .and_then(|()| std::fs::rename(&temporary, dir.join(name)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.is_ok()
}

/// Whether the marker `name` in the workspace's watch directory was written
/// within `within`. Never follows a symlink.
fn marked_within(workspace_dir: &Path, name: &str, within: Duration) -> bool {
    std::fs::symlink_metadata(watch_dir(workspace_dir).join(name))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < within)
}

fn mark(workspace_dir: &Path, name: &str, contents: &str) {
    let dir = watch_dir(workspace_dir);
    if crate::repo::create_private_dir_all(&dir).is_ok() && is_private_dir(&dir) {
        write_private(&dir, name, contents.as_bytes());
    }
}

/// Snapshots the workspace at `root` once changes pause, recording the edit
/// as the workspace's agent's, or as the person's in a workspace without
/// one: with no hook to say who edited, that's the likeliest editor.
/// Returns `false` if a command is using the workspace, to try again later.
///
/// While a harness with hooks is active in the workspace, its hooks record
/// edits with the right author, so this leaves them to it.
pub fn snapshot_settled(root: &Path, global_config: Option<&Path>) -> bool {
    let mut repo = match Repo::try_open(root, global_config) {
        Ok(Some(repo)) => repo,
        Ok(None) => return false,
        Err(_) => return true,
    };
    if marked_within(repo.workspace_dir(), HOOKED, HOOKS_ACTIVE_FOR) {
        return true;
    }
    let editor = likely_editor(&repo);
    let _ = snapshot_with(&mut repo, Recording::edits_by(editor));
    true
}

/// Who most likely made edits no hook recorded: the workspace's agent, or
/// else the person.
pub fn likely_editor(repo: &Repo) -> butter_store::Actor {
    match repo
        .view()
        .workspaces
        .get(repo.workspace_name())
        .and_then(|workspace| workspace.agent.clone())
    {
        Some(agent) => butter_store::Actor::Agent(agent),
        None => crate::timeline::person(repo),
    }
}

/// Records that a watcher couldn't start in the workspace, so commands
/// don't keep starting one.
pub fn record_failure(workspace_dir: &Path, reason: &str) {
    mark(workspace_dir, "failed", reason);
}

/// Whether commands should leave the workspace's watcher alone for now:
/// one failed to start within `within`, or one didn't answer in time.
pub fn held_off(workspace_dir: &Path, within: Duration) -> bool {
    marked_within(workspace_dir, "failed", within)
        || marked_within(workspace_dir, UNRESPONSIVE, UNRESPONSIVE_FOR)
}

/// Forgets past failures, such as when someone starts or stops a watcher
/// by hand.
pub fn clear_failures(workspace_dir: &Path) {
    let dir = watch_dir(workspace_dir);
    for marker in ["failed", UNRESPONSIVE] {
        let _ = std::fs::remove_file(dir.join(marker));
    }
}

/// The marker a harness's hooks touch, and how long after the last hook a
/// watcher leaves recording edits to them.
const HOOKED: &str = "hooked";
const HOOKS_ACTIVE_FOR: Duration = Duration::from_secs(3600);

/// The marker a command leaves when the watcher didn't answer in time, and
/// how long commands then don't ask it.
const UNRESPONSIVE: &str = "unresponsive";
const UNRESPONSIVE_FOR: Duration = Duration::from_secs(60);

/// Records that a harness's hook ran in the workspace, so its watcher
/// leaves recording edits to the hooks for a while.
pub fn note_hook(workspace_dir: &Path) {
    mark(workspace_dir, HOOKED, "");
}

#[cfg(all(test, unix))]
mod tests;
