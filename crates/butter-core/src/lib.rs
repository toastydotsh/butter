//! Repositories, working copies, and the operation log.

pub mod absorb;
pub mod bookmark;
pub mod config;
pub mod diff;
pub mod error;
pub mod gc;
pub mod git;
pub mod large;
pub mod merge;
pub mod operation;
pub mod redaction;
pub mod release;
pub mod removal;
pub mod repo;
pub mod review;
pub mod revision;
pub mod rewrite;
pub mod sync;
pub mod sys;
pub mod timeline;
pub mod trace;
pub mod tree;
pub mod trust;
pub mod verify;
pub mod watch;
pub mod working_copy;
pub mod workspace;

pub use error::{Error, Result};
pub use repo::Repo;
