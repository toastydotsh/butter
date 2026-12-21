//! Reading trees as flat lists of files.

use std::collections::BTreeMap;

use butter_store::{EntryKind, ObjectId, Store, Tree, TreeEntry};

use crate::error::{Error, Result};

/// The deepest a file may be nested. Trees are walked recursively, so this
/// also bounds stack use on hostile trees.
pub const MAX_DEPTH: usize = 128;

/// The longest path butter tracks, in bytes, relative to the working copy's
/// root. macOS rejects absolute paths over 1,024 bytes.
pub const MAX_PATH_LEN: usize = 1000;

/// Checks that a path, with `/` between components, is within the limits.
pub fn check_path(path: &[u8]) -> Result<()> {
    let depth = path.iter().filter(|&&byte| byte == b'/').count() + 1;
    if depth > MAX_DEPTH || path.len() > MAX_PATH_LEN {
        return Err(Error::PathTooLong(
            String::from_utf8_lossy(path).into_owned(),
        ));
    }
    Ok(())
}

/// A file in a flattened tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileEntry {
    pub kind: EntryKind,
    pub id: ObjectId,
    /// A large file's size and SHA-256.
    pub large: Option<butter_store::LargeMeta>,
}

/// The file at `path` in a tree, with `/` between components, if there is
/// one.
pub fn lookup(store: &Store, tree_id: &ObjectId, path: &[u8]) -> Result<Option<FileEntry>> {
    let mut tree_id = *tree_id;
    let mut parts = path.split(|&byte| byte == b'/').peekable();
    while let Some(name) = parts.next() {
        let tree: Tree = store.read(&tree_id)?;
        let Some(entry) = tree.get(name) else {
            return Ok(None);
        };
        match (entry.kind, parts.peek()) {
            (EntryKind::Tree, Some(_)) => tree_id = entry.id,
            (EntryKind::Tree, None) | (_, Some(_)) => return Ok(None),
            (kind, None) => {
                return Ok(Some(FileEntry {
                    kind,
                    id: entry.id,
                    large: entry.large,
                }));
            }
        }
    }
    Ok(None)
}

/// Lists every file in a tree by its path, with `/` between components.
pub fn flatten(store: &Store, tree_id: &ObjectId) -> Result<BTreeMap<Vec<u8>, FileEntry>> {
    let mut files = BTreeMap::new();
    flatten_into(store, tree_id, &mut Vec::new(), &mut files)?;
    Ok(files)
}

fn flatten_into(
    store: &Store,
    tree_id: &ObjectId,
    prefix: &mut Vec<u8>,
    files: &mut BTreeMap<Vec<u8>, FileEntry>,
) -> Result<()> {
    let tree: Tree = store.read(tree_id)?;
    for entry in tree.entries() {
        let prefix_len = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(&entry.name);
        check_path(prefix)?;
        if entry.kind == EntryKind::Tree {
            flatten_into(store, &entry.id, prefix, files)?;
        } else {
            files.insert(
                prefix.clone(),
                FileEntry {
                    kind: entry.kind,
                    id: entry.id,
                    large: entry.large,
                },
            );
        }
        prefix.truncate(prefix_len);
    }
    Ok(())
}

/// Changes to files, by path, each a file's new entry or `None` once it's
/// gone.
type Changes<'a> = Vec<(&'a [u8], Option<FileEntry>)>;

/// Where [`update_in`] reads and writes trees.
pub trait Trees {
    fn read_tree(&mut self, id: &ObjectId) -> Result<Tree>;
    fn write_tree(&mut self, tree: &Tree) -> Result<ObjectId>;
}

impl Trees for &Store {
    fn read_tree(&mut self, id: &ObjectId) -> Result<Tree> {
        Ok(self.read(id)?)
    }

    fn write_tree(&mut self, tree: &Tree) -> Result<ObjectId> {
        Ok(self.write(tree)?)
    }
}

/// The tree `tree_id` with `changes` applied, each a file's new entry or
/// `None` once it's gone, writing only the trees on the way to them; every
/// other subtree is reused as it is. Directories left empty disappear. A
/// file replaced by a directory, or the reverse, ends up as the changes
/// say.
pub fn update(
    store: &Store,
    tree_id: &ObjectId,
    changes: &BTreeMap<Vec<u8>, Option<FileEntry>>,
) -> Result<ObjectId> {
    update_in(&mut &*store, tree_id, changes)
}

/// Like [`update`], reading and writing trees through `trees`.
pub fn update_in(
    trees: &mut dyn Trees,
    tree_id: &ObjectId,
    changes: &BTreeMap<Vec<u8>, Option<FileEntry>>,
) -> Result<ObjectId> {
    let changes: Changes = changes
        .iter()
        .map(|(path, change)| (path.as_slice(), *change))
        .collect();
    Ok(update_dir(trees, Some(tree_id), &changes)?.unwrap_or_else(Tree::empty_id))
}

/// Applies `changes`, paths relative to the directory, to the tree `old`,
/// or to an empty directory. Returns `None` if the result is empty.
fn update_dir(
    trees: &mut dyn Trees,
    old: Option<&ObjectId>,
    changes: &[(&[u8], Option<FileEntry>)],
) -> Result<Option<ObjectId>> {
    let mut entries: BTreeMap<Vec<u8>, TreeEntry> = match old {
        Some(id) => trees
            .read_tree(id)?
            .entries()
            .iter()
            .map(|entry| (entry.name.clone(), entry.clone()))
            .collect(),
        None => BTreeMap::new(),
    };
    let original = entries.clone();
    let mut nested: BTreeMap<&[u8], Changes> = BTreeMap::new();
    // Files first, so a file replaced by a directory, or the reverse, ends
    // up as the changes say.
    for (path, change) in changes {
        match path.iter().position(|&byte| byte == b'/') {
            Some(slash) => nested
                .entry(&path[..slash])
                .or_default()
                .push((&path[slash + 1..], *change)),
            None => match change {
                Some(file) => {
                    let entry = TreeEntry {
                        name: path.to_vec(),
                        kind: file.kind,
                        id: file.id,
                        large: file.large,
                    };
                    entries.insert(path.to_vec(), entry);
                }
                None => {
                    if entries
                        .get(*path)
                        .is_some_and(|entry| entry.kind != EntryKind::Tree)
                    {
                        entries.remove(*path);
                    }
                }
            },
        }
    }
    for (name, changes) in nested {
        let old_subtree = original
            .get(name)
            .filter(|entry| entry.kind == EntryKind::Tree)
            .map(|entry| entry.id);
        match update_dir(trees, old_subtree.as_ref(), &changes)? {
            Some(id) => {
                let entry = TreeEntry {
                    name: name.to_vec(),
                    kind: EntryKind::Tree,
                    id,
                    large: None,
                };
                entries.insert(name.to_vec(), entry);
            }
            None => {
                if entries
                    .get(name)
                    .is_some_and(|entry| entry.kind == EntryKind::Tree)
                {
                    entries.remove(name);
                }
            }
        }
    }
    if entries.is_empty() {
        return Ok(None);
    }
    let tree = Tree::new(entries.into_values().collect())
        .map_err(|err| Error::Damaged(err.to_string()))?;
    Ok(Some(trees.write_tree(&tree)?))
}

/// The entry at `path` in a tree, a file's or a directory's, if any.
pub fn entry_at(store: &Store, tree_id: &ObjectId, path: &[u8]) -> Result<Option<TreeEntry>> {
    let mut tree_id = *tree_id;
    let mut parts = path.split(|&byte| byte == b'/').peekable();
    while let Some(name) = parts.next() {
        let tree: Tree = store.read(&tree_id)?;
        let Some(entry) = tree.get(name) else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            return Ok(Some(entry.clone()));
        }
        if entry.kind != EntryKind::Tree {
            return Ok(None);
        }
        tree_id = entry.id;
    }
    Ok(None)
}
