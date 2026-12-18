//! Comparing trees.

use butter_store::{EntryKind, ObjectId, Store, Tree, TreeEntry};

use crate::error::Result;
use crate::tree::{FileEntry, check_path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The file's path, with `/` between components.
    pub path: Vec<u8>,
    pub before: Option<FileEntry>,
    pub after: Option<FileEntry>,
}

impl Change {
    pub fn status_letter(&self) -> char {
        match (&self.before, &self.after) {
            (None, Some(_)) => 'A',
            (Some(_), None) => 'D',
            _ => 'M',
        }
    }
}

/// Lists the files that differ between two trees, sorted by path. Subtrees
/// with the same ID are skipped without being read, so the cost depends on
/// the size of the change, not of the tree.
pub fn diff_trees(store: &Store, before: &ObjectId, after: &ObjectId) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    diff_into(
        store,
        Some(before),
        Some(after),
        &mut Vec::new(),
        &mut changes,
    )?;
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(changes)
}

fn read_tree(store: &Store, id: Option<&ObjectId>) -> Result<Tree> {
    Ok(match id {
        Some(id) => store.read(id)?,
        None => Tree::default(),
    })
}

fn diff_into(
    store: &Store,
    before: Option<&ObjectId>,
    after: Option<&ObjectId>,
    prefix: &mut Vec<u8>,
    changes: &mut Vec<Change>,
) -> Result<()> {
    if before == after {
        return Ok(());
    }
    let before = read_tree(store, before)?;
    let after = read_tree(store, after)?;
    let mut before_entries = before.entries().iter().peekable();
    let mut after_entries = after.entries().iter().peekable();

    loop {
        let (old, new) = match (before_entries.peek(), after_entries.peek()) {
            (None, None) => return Ok(()),
            (Some(old), Some(new)) if old.name == new.name => {
                (before_entries.next(), after_entries.next())
            }
            (Some(old), Some(new)) if old.name < new.name => (before_entries.next(), None),
            (Some(_), None) => (before_entries.next(), None),
            _ => (None, after_entries.next()),
        };
        let name = &old.or(new).expect("one side has an entry").name;
        let prefix_len = prefix.len();
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        prefix.extend_from_slice(name);
        check_path(prefix)?;
        diff_entries(store, old, new, prefix, changes)?;
        prefix.truncate(prefix_len);
    }
}

/// Compares two entries with the same name. A directory on one side and a
/// file on the other shows up as the file's change plus every file in the
/// directory.
fn diff_entries(
    store: &Store,
    old: Option<&TreeEntry>,
    new: Option<&TreeEntry>,
    path: &mut Vec<u8>,
    changes: &mut Vec<Change>,
) -> Result<()> {
    let as_dir = |entry: Option<&TreeEntry>| {
        entry
            .filter(|entry| entry.kind == EntryKind::Tree)
            .map(|entry| entry.id)
    };
    let as_file = |entry: Option<&TreeEntry>| {
        entry
            .filter(|entry| entry.kind != EntryKind::Tree)
            .map(|entry| FileEntry {
                kind: entry.kind,
                id: entry.id,
                large: entry.large,
            })
    };

    let (old_dir, new_dir) = (as_dir(old), as_dir(new));
    if old_dir.is_some() || new_dir.is_some() {
        diff_into(store, old_dir.as_ref(), new_dir.as_ref(), path, changes)?;
    }
    let (old_file, new_file) = (as_file(old), as_file(new));
    if old_file != new_file {
        changes.push(Change {
            path: path.clone(),
            before: old_file,
            after: new_file,
        });
    }
    Ok(())
}

/// A changed range of lines. Lines are numbered from 1; a range with no
/// lines starts after the line before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
}

/// Bytes checked for a NUL to decide whether a file is binary, as Git does.
const BINARY_CHECK_LEN: usize = 8000;

pub fn is_binary(contents: &[u8]) -> bool {
    contents[..contents.len().min(BINARY_CHECK_LEN)].contains(&0)
}

/// The line ranges that differ between two versions of a file, or `None`
/// if either is binary.
pub fn hunks(before: &[u8], after: &[u8]) -> Option<Vec<Hunk>> {
    if is_binary(before) || is_binary(after) {
        return None;
    }
    let before = String::from_utf8_lossy(before);
    let after = String::from_utf8_lossy(after);
    let diff = similar::TextDiff::from_lines(before.as_ref(), after.as_ref());
    let hunks = diff
        .grouped_ops(0)
        .iter()
        .map(|group| {
            let old =
                group.first().unwrap().old_range().start..group.last().unwrap().old_range().end;
            let new =
                group.first().unwrap().new_range().start..group.last().unwrap().new_range().end;
            Hunk {
                old_start: old.start + usize::from(!old.is_empty()),
                old_lines: old.len(),
                new_start: new.start + usize::from(!new.is_empty()),
                new_lines: new.len(),
            }
        })
        .collect();
    Some(hunks)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::working_copy::FileState;

    fn tree(store: &Store, files: &[(&str, &str)]) -> ObjectId {
        let files: BTreeMap<Vec<u8>, FileState> = files
            .iter()
            .map(|(path, contents)| {
                let state = FileState {
                    kind: EntryKind::File,
                    size: 0,
                    mtime_ns: 0,
                    ctime_ns: 0,
                    inode: 0,
                    id: store.write_blob(contents.as_bytes()).unwrap(),
                    linked: false,
                };
                (path.as_bytes().to_vec(), state)
            })
            .collect();
        crate::working_copy::write_tree(store, &files).unwrap()
    }

    fn summary(changes: &[Change]) -> Vec<String> {
        changes
            .iter()
            .map(|change| {
                format!(
                    "{} {}",
                    change.status_letter(),
                    String::from_utf8_lossy(&change.path)
                )
            })
            .collect()
    }

    #[test]
    fn lists_added_modified_and_removed_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(&dir.path().join("store")).unwrap();
        let before = tree(
            &store,
            &[("a", "1"), ("dir/b", "2"), ("dir/c", "3"), ("same/x", "4")],
        );
        let after = tree(
            &store,
            &[
                ("a", "changed"),
                ("dir/c", "3"),
                ("dir/d", "5"),
                ("same/x", "4"),
            ],
        );
        let changes = diff_trees(&store, &before, &after).unwrap();
        assert_eq!(summary(&changes), ["M a", "D dir/b", "A dir/d"]);
        assert!(diff_trees(&store, &after, &after).unwrap().is_empty());
    }

    #[test]
    fn finds_changed_line_ranges() {
        let before = b"one\ntwo\nthree\nfour\n";
        let after = b"one\n2\nthree\nfour\nfive\n";
        let hunks = super::hunks(before, after).unwrap();
        assert_eq!(
            hunks,
            [
                Hunk {
                    old_start: 2,
                    old_lines: 1,
                    new_start: 2,
                    new_lines: 1
                },
                Hunk {
                    old_start: 4,
                    old_lines: 0,
                    new_start: 5,
                    new_lines: 1
                },
            ]
        );
        assert_eq!(super::hunks(b"a\0b", b"c"), None);
    }

    #[test]
    fn handles_a_file_replaced_by_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(&dir.path().join("store")).unwrap();
        let before = tree(&store, &[("x", "file")]);
        let after = tree(&store, &[("x/inner", "nested")]);
        let changes = diff_trees(&store, &before, &after).unwrap();
        assert_eq!(summary(&changes), ["D x", "A x/inner"]);
    }
}
