//! Asking a workspace's watcher what changed.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::protocol::{self, Request, Response};
use super::{Token, socket_path};

/// Longer than a watcher waits for its cookie, so it can answer a rescan
/// before this gives up, but short, since every command asks.
const TIMEOUT: Duration = Duration::from_secs(1);

/// How long `stop` waits for a watcher to exit: several of its ticks, for
/// the threads it joins on the way out.
const STOP_WAIT: Duration = Duration::from_secs(2);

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

fn ask(workspace_dir: &Path, request: &Request) -> io::Result<Response> {
    let socket = socket_path(workspace_dir, false)
        .ok_or_else(|| io::Error::other("there's no place for this workspace's watcher"))?;
    let mut stream = UnixStream::connect(&socket.path)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    protocol::send(&mut stream, &request.encode())?;
    let answer = protocol::receive(&mut stream)?;
    Response::decode(&answer).map_err(|err| io::Error::other(err.0))
}

/// What changed in the workspace since `since`, or `None` if no watcher
/// answers. Without a token, the answer is always a rescan.
///
/// A watcher that doesn't answer in time isn't asked again for a while, so
/// a stuck watcher doesn't slow down every command.
pub fn query(workspace_dir: &Path, since: Option<&Token>) -> Option<Answer> {
    if super::marked_within(workspace_dir, super::UNRESPONSIVE, super::UNRESPONSIVE_FOR) {
        return None;
    }
    let request = Request::Changes {
        since: since.cloned(),
    };
    let answer = match ask(workspace_dir, &request) {
        Ok(answer) => answer,
        Err(err) => {
            let slow = matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            );
            if slow {
                super::mark(workspace_dir, super::UNRESPONSIVE, "");
            }
            return None;
        }
    };
    match answer {
        Response::Changes { token, paths } => Some(Answer::Changes { token, paths }),
        Response::Rescan { token } => Some(Answer::Rescan { token }),
        _ => None,
    }
}

/// The workspace's watcher, if one is running.
pub fn status(workspace_dir: &Path) -> Option<Status> {
    match ask(workspace_dir, &Request::Status).ok()? {
        Response::Status { pid, token } => Some(Status { pid, token }),
        _ => None,
    }
}

/// Asks the workspace's watcher to stop, and waits until it has, so the
/// next command neither reaches it nor finds its lock still held. Returns
/// whether one was running.
pub fn stop(workspace_dir: &Path) -> bool {
    let Some(socket) = socket_path(workspace_dir, false) else {
        return false;
    };
    let identity = socket_identity(&socket.path);
    if !matches!(ask(workspace_dir, &Request::Stop), Ok(Response::Stopping)) {
        return false;
    }
    // The watcher removes its own socket as it exits; one that differs
    // belongs to a newer watcher.
    let deadline = Instant::now() + STOP_WAIT;
    while identity.is_some()
        && socket_identity(&socket.path) == identity
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    true
}

/// A socket file's device and inode.
fn socket_identity(path: &Path) -> Option<(u64, u64)> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}
