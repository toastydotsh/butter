//! Syncing with butter hosts, as `docs/protocol.md` describes.

pub mod auth;
pub mod client;
pub mod clone;
pub mod fetch;
pub mod large;
pub mod push;
pub mod redact;
pub mod releases;
pub mod remote;
pub mod transport;

#[cfg(test)]
mod tests;
