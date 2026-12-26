use std::io;
use std::path::PathBuf;

use butter_store::{ObjectId, StoreError};

use crate::config::ConfigError;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no butter repository in {0} or any parent directory")]
    NotARepository(PathBuf),
    #[error(
        "{0} isn't the workspace its .butter directory claims to be; it may be a copy of \
         another workspace"
    )]
    NotThisWorkspace(PathBuf),
    #[error("this workspace's repository at {0} no longer exists; was it moved?")]
    RepositoryGone(PathBuf),
    #[error("another butter command is using {0}")]
    Busy(PathBuf),
    #[error("internal error: {0} without holding the workspace's lock")]
    NotLocked(&'static str),
    #[error("{0} is already a butter repository")]
    AlreadyExists(PathBuf),
    #[error(
        "the repository in {0} is incomplete because `butter init` was interrupted; \
         delete its .butter directory and run `butter init` again"
    )]
    IncompleteInit(PathBuf),
    #[error(
        "the import into {0} was stopped partway; delete its .butter directory and run \
         `butter import git` again"
    )]
    IncompleteImport(PathBuf),
    #[error("the repository is damaged: {0}")]
    Damaged(String),
    #[error("revision {0:?} doesn't match any commit")]
    UnknownRevision(String),
    #[error("revision {revision:?} is ambiguous; it matches {count} commits")]
    AmbiguousRevision { revision: String, count: usize },
    #[error("{0}")]
    InvalidRevision(String),
    #[error("workspace {0:?} changed while this command ran; run it again")]
    WorkspaceChanged(String),
    #[error("commit is the working copy of workspace {0:?}; only that workspace can change it")]
    OtherWorkspace(String),
    #[error(
        "rewriting {change} would conflict in {paths}; butter can't record conflicts yet, \
         so nothing changed"
    )]
    Conflict { change: String, paths: String },
    #[error(
        "commit {0} is published, since a remote's bookmark is on it or a descendant; \
         rewriting it would leave the host's copy behind. Pass `--ignore-immutable` to anyway"
    )]
    Immutable(String),
    #[error("{0}")]
    CantRewrite(String),
    #[error(
        "{0:?} isn't a valid workspace name; use up to 64 letters, digits, `.`, `_`, \
         and `-`, not starting with `.` or `-`"
    )]
    InvalidWorkspaceName(String),
    #[error("{0}")]
    CantForget(String),
    #[error("a workspace named {0:?} already exists")]
    WorkspaceExists(String),
    #[error("{1} is in the way of workspace {0:?}; move or delete it, then try again")]
    WorkspaceDirInTheWay(String, PathBuf),
    #[error("workspace {0:?}'s directory {1} is missing; run `butter workspace forget {0}`")]
    WorkspaceDirMissing(String, PathBuf),
    #[error("there's no workspace named {0:?}")]
    UnknownWorkspace(String),
    #[error("{0}")]
    Review(String),
    #[error("{0}")]
    Sync(String),
    #[error(
        "every pushed commit needs changes and a description, so nothing was pushed:\n{0}\n\
         Describe a commit with `butter describe <commit>`, or drop it with \
         `butter abandon <commit>`"
    )]
    IncompleteCommits(String),
    #[error(
        "{name} on {remote} has commits that aren't in yours, so nothing was pushed; rebase \
         onto {name}@{remote}, or replace what's there with `butter push --force`"
    )]
    WouldOverwrite { name: String, remote: String },
    #[error("{0}")]
    Watch(String),
    #[error("{0}")]
    Git(String),
    #[error("{}", host_message(*.status, .code, .message))]
    Host {
        status: u16,
        code: String,
        message: String,
        /// For `missing_objects`, the IDs the host listed.
        missing: Vec<String>,
    },
    #[error(
        "{0:?} isn't a valid bookmark name; use letters, digits, `.`, `_`, `-`, and `/`, \
         with no part starting with `.` or `-` or ending with `.` or `.lock`"
    )]
    InvalidBookmarkName(String),
    #[error("{0:?} starts with `butter-upload/`, which butter keeps for its temporary uploads")]
    ReservedBookmarkName(String),
    #[error("there's no bookmark named {0:?}")]
    UnknownBookmark(String),
    #[error("the root commit can't be changed")]
    RootCommit,
    #[error("there is no earlier operation to undo in this workspace")]
    NothingToUndo,
    #[error("there is no undo to redo in this workspace")]
    NothingToRedo,
    #[error("can't reverse {0}")]
    CantRevert(String),
    #[error("{0}")]
    Checkout(String),
    #[error("file contents {object} were removed by {reviewer}, a reviewer")]
    Removed { object: ObjectId, reviewer: String },
    #[error("file contents this command stored were removed while it ran; run it again")]
    RemovedWhileRunning,
    #[error("large file {0} isn't here yet; get it with `butter large fetch`")]
    LargeFileMissing(String),
    #[error("`butter gc` ran while this command ran; run it again")]
    CollectedWhileRunning,
    #[error("a `butter gc` stopped partway; run `butter gc` to finish it")]
    CollectionUnfinished,
    #[error("`butter gc` keeps between 1 and {max} operations, not {0}", max = crate::gc::MAX_KEPT)]
    InvalidKeep(usize),
    #[error(
        "the path {0} is too long or too deeply nested; butter tracks paths of up to \
         1,000 bytes and 128 levels"
    )]
    PathTooLong(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
    let context = context.into();
    move |source| Error::Io { context, source }
}

/// How a host's error reads: its message, escaped, with its code.
fn host_message(status: u16, code: &str, message: &str) -> String {
    let message: String = message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(500)
        .collect();
    match (code.is_empty(), message.is_empty()) {
        (true, _) => format!(
            "the host answered HTTP {status} without a butter error; is the URL a butter repository?"
        ),
        (false, true) => format!("the host refused: {code}"),
        _ => format!("the host refused ({code}): {message}"),
    }
}
