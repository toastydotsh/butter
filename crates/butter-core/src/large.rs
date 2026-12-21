//! Large files: files kept outside the object store, so the history stays
//! small. A tree entry for one has the kind `LargeFile` or
//! `LargeExecutable`, and an ID that's the blob ID its contents would have.
//! The contents are in the store's `large/` directory, sent to a host apart
//! from packs, and downloaded when a checkout needs them, so a clone fetches
//! only the large files it checks out.

use std::collections::HashSet;
use std::path::Path;

use butter_store::{EntryKind, LargeMeta, ObjectId, Tree};
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::config::LargeFilesConfig;
use crate::error::Result;
use crate::repo::Repo;

/// Which files are large files.
pub struct Policy {
    /// Files at least this many bytes are; `None` for no threshold.
    threshold: Option<u64>,
    /// Files above this many bytes aren't, by size.
    max: u64,
    patterns: Gitignore,
    /// Patterns left out because they don't parse.
    pub warnings: Vec<String>,
}

impl Policy {
    pub fn new(root: &Path, config: &LargeFilesConfig) -> Policy {
        let mut builder = GitignoreBuilder::new(root);
        let mut warnings = Vec::new();
        for pattern in &config.patterns {
            if let Err(err) = builder.add_line(None, pattern) {
                warnings.push(format!("left out large file pattern {pattern:?}: {err}"));
            }
        }
        let patterns = builder.build().unwrap_or_else(|err| {
            warnings.push(format!("left out the large file patterns: {err}"));
            Gitignore::empty()
        });
        Policy {
            threshold: (config.threshold_mib > 0)
                .then(|| config.threshold_mib.saturating_mul(1 << 20)),
            max: config.max_mib.saturating_mul(1 << 20),
            patterns,
            warnings,
        }
    }

    /// No file is a large file.
    pub fn none() -> Policy {
        Policy {
            threshold: None,
            max: 0,
            patterns: Gitignore::empty(),
            warnings: Vec::new(),
        }
    }

    /// Whether the size rule would make a file of `size` bytes a large file
    /// but for `max_mib`, so it's left out rather than stored as a blob.
    pub fn is_over_max(&self, size: u64) -> bool {
        self.threshold
            .is_some_and(|threshold| size >= threshold && size > self.max)
    }

    /// Whether a regular file at `path`, relative to the root, of `size`
    /// bytes, is a large file: matched by a pattern, whatever its size, or
    /// at least the threshold and at most the most.
    pub fn is_large(&self, path: &[u8], size: u64) -> bool {
        let os_path = crate::sys::os_str(path);
        let os_path = Path::new(&os_path);
        if self
            .patterns
            .matched_path_or_any_parents(os_path, false)
            .is_ignore()
        {
            return true;
        }
        self.is_large_size(size)
    }

    /// Whether the size rule alone makes a file of `size` bytes a large
    /// file, wherever it is.
    pub fn is_large_size(&self, size: u64) -> bool {
        self.threshold
            .is_some_and(|threshold| size >= threshold && size <= self.max)
    }
}

/// A large file a tree has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LargeFile {
    pub path: Vec<u8>,
    pub id: ObjectId,
    pub meta: LargeMeta,
}

/// Whether a large file is here and intact, read only if it changed since
/// it was stored. A damaged copy is deleted, so a fetch replaces it.
fn is_intact(repo: &Repo, id: &ObjectId) -> Result<bool> {
    match repo.store().large_meta(id) {
        Ok(_) => Ok(true),
        Err(butter_store::StoreError::NotFound(_)) => Ok(false),
        Err(butter_store::StoreError::Corrupt { .. }) => {
            repo.store().delete_large(id)?;
            Ok(false)
        }
        Err(err) => Err(err.into()),
    }
}

/// The large files in `tree`, every one, or only the ones not stored here
/// intact.
pub fn in_tree(repo: &Repo, tree: &ObjectId, only_missing: bool) -> Result<Vec<LargeFile>> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut pending = vec![(Vec::new(), *tree)];
    while let Some((prefix, id)) = pending.pop() {
        let tree: Tree = repo.store().read(&id)?;
        for entry in tree.entries() {
            let mut path = prefix.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(&entry.name);
            if entry.kind == EntryKind::Tree {
                pending.push((path, entry.id));
            } else if let Some(meta) = entry.large
                && seen.insert(entry.id)
                && (!only_missing || !is_intact(repo, &entry.id)?)
            {
                found.push(LargeFile {
                    path,
                    id: entry.id,
                    meta,
                });
            }
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}
