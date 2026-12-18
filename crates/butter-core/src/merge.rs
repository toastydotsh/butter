//! Three-way merges of files and trees, for rewriting commits onto new
//! parents.
//!
//! A merge takes a base and two sides that each changed it, and keeps both
//! sides' changes. Where both changed the same lines differently, or one
//! side's insertion touches the other's change, it's a conflict. Butter
//! has no way yet to record a conflict in a commit, so a command whose
//! merge conflicts refuses and changes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use butter_store::{EntryKind, ObjectId, Store};

use crate::diff::{diff_trees, is_binary};
use crate::error::Result;
use crate::tree::{FileEntry, entry_at};

/// A file's lines, each with its line ending.
pub fn lines(contents: &[u8]) -> Vec<&[u8]> {
    contents.split_inclusive(|&byte| byte == b'\n').collect()
}

/// One side's change to the base: base lines `range` replaced by `lines`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit<'a> {
    pub range: Range<usize>,
    pub lines: Vec<&'a [u8]>,
}

/// The edits that turn `base` into `other`, in order, with edits that
/// touch merged into one.
pub fn edits<'a>(base: &[&'a [u8]], other: &[&'a [u8]]) -> Vec<Edit<'a>> {
    let ops = similar::capture_diff_slices(similar::Algorithm::Myers, base, other);
    let mut edits: Vec<Edit<'a>> = Vec::new();
    for op in ops {
        let (tag, old, new) = op.as_tag_tuple();
        if tag == similar::DiffTag::Equal {
            continue;
        }
        let lines = other[new].to_vec();
        match edits.last_mut() {
            Some(last) if last.range.end == old.start => {
                last.range.end = old.end;
                last.lines.extend(lines);
            }
            _ => edits.push(Edit { range: old, lines }),
        }
    }
    edits
}

/// Whether `edit` can't be applied apart from a group of edits spanning
/// base lines `span`: they change the same lines, or lines next to each
/// other. Two diffs can align one change to different copies of a repeated
/// line, such as a blank one, so changes that abut are compared as a whole,
/// as git and jj do, rather than both applied.
fn touches(span: &Range<usize>, edit: &Edit) -> bool {
    let range = &edit.range;
    range.start <= span.end && span.start <= range.end
}

/// `base` lines `span` with `edits`, all inside it, applied.
fn apply<'a>(base: &[&'a [u8]], span: &Range<usize>, edits: &[&Edit<'a>]) -> Vec<&'a [u8]> {
    let mut result = Vec::new();
    let mut at = span.start;
    for edit in edits {
        result.extend_from_slice(&base[at..edit.range.start]);
        result.extend_from_slice(&edit.lines);
        at = edit.range.end;
    }
    result.extend_from_slice(&base[at..span.end]);
    result
}

/// Merges two sides' changes to `base` line by line. Returns `None` on a
/// conflict.
pub fn merge_text(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let base_lines = lines(base);
    let ours_edits = edits(&base_lines, &lines(ours));
    let theirs_edits = edits(&base_lines, &lines(theirs));

    let mut merged: Vec<&[u8]> = Vec::new();
    let mut at = 0;
    let (mut i, mut j) = (0, 0);
    while i < ours_edits.len() || j < theirs_edits.len() {
        // The group starts with whichever edit comes first, and takes in
        // every edit from either side that touches it.
        let ours_first = match (ours_edits.get(i), theirs_edits.get(j)) {
            (Some(o), Some(t)) => o.range.start <= t.range.start,
            (Some(_), None) => true,
            _ => false,
        };
        let mut group_ours = Vec::new();
        let mut group_theirs = Vec::new();
        let mut span = if ours_first {
            group_ours.push(&ours_edits[i]);
            i += 1;
            ours_edits[i - 1].range.clone()
        } else {
            group_theirs.push(&theirs_edits[j]);
            j += 1;
            theirs_edits[j - 1].range.clone()
        };
        loop {
            if let Some(edit) = ours_edits.get(i)
                && touches(&span, edit)
            {
                span = span.start.min(edit.range.start)..span.end.max(edit.range.end);
                group_ours.push(edit);
                i += 1;
                continue;
            }
            if let Some(edit) = theirs_edits.get(j)
                && touches(&span, edit)
            {
                span = span.start.min(edit.range.start)..span.end.max(edit.range.end);
                group_theirs.push(edit);
                j += 1;
                continue;
            }
            break;
        }
        merged.extend_from_slice(&base_lines[at..span.start]);
        let ours_version = apply(&base_lines, &span, &group_ours);
        let theirs_version = apply(&base_lines, &span, &group_theirs);
        if group_theirs.is_empty() {
            merged.extend(ours_version);
        } else if group_ours.is_empty() || ours_version == theirs_version {
            merged.extend(theirs_version);
        } else {
            return None;
        }
        at = span.end;
    }
    merged.extend_from_slice(&base_lines[at..]);
    Some(merged.concat())
}

/// The result of merging trees: the merged tree, or the paths that
/// conflict.
pub type TreeMerge = std::result::Result<ObjectId, Vec<Vec<u8>>>;

/// Merges `theirs`'s changes from `base` into `ours`. Only the files either
/// side changed are read.
pub fn merge_trees(
    store: &Store,
    base: &ObjectId,
    ours: &ObjectId,
    theirs: &ObjectId,
) -> Result<TreeMerge> {
    if ours == theirs || base == theirs {
        return Ok(Ok(*ours));
    }
    if base == ours {
        return Ok(Ok(*theirs));
    }
    let ours_changes: BTreeMap<Vec<u8>, Option<FileEntry>> = diff_trees(store, base, ours)?
        .into_iter()
        .map(|change| (change.path, change.after))
        .collect();
    let mut changes: BTreeMap<Vec<u8>, Option<FileEntry>> = BTreeMap::new();
    let mut conflicts = Vec::new();
    for change in diff_trees(store, base, theirs)? {
        let path = change.path;
        let theirs_entry = change.after;
        let Some(ours_entry) = ours_changes.get(&path) else {
            changes.insert(path, theirs_entry);
            continue;
        };
        if *ours_entry == theirs_entry {
            continue;
        }
        match merge_files(store, change.before, *ours_entry, theirs_entry)? {
            Some(merged) => {
                if merged != *ours_entry {
                    changes.insert(path, merged);
                }
            }
            None => conflicts.push(path),
        }
    }
    // A file one side added where the other has a directory, or the
    // reverse, can't be both.
    for (path, entry) in &changes {
        if entry.is_some() && clashes_with_directories(store, ours, path, &changes)? {
            conflicts.push(path.clone());
        }
    }
    if !conflicts.is_empty() {
        conflicts.sort();
        conflicts.dedup();
        return Ok(Err(conflicts));
    }
    Ok(Ok(crate::tree::update(store, ours, &changes)?))
}

/// Whether putting a file at `path` in `ours` would need a directory of
/// `ours`'s at that path, or a file of `ours`'s above it, to go, though
/// `changes` doesn't remove it.
fn clashes_with_directories(
    store: &Store,
    ours: &ObjectId,
    path: &[u8],
    changes: &BTreeMap<Vec<u8>, Option<FileEntry>>,
) -> Result<bool> {
    if let Some(entry) = entry_at(store, ours, path)?
        && entry.kind == EntryKind::Tree
    {
        // Only if every file under it goes is the directory gone.
        let mut prefix = path.to_vec();
        prefix.push(b'/');
        let files = crate::tree::flatten(store, &entry.id)?;
        let all_removed = files.keys().all(|name| {
            let mut full = prefix.clone();
            full.extend_from_slice(name);
            matches!(changes.get(&full), Some(None))
        });
        if !all_removed {
            return Ok(true);
        }
    }
    let mut ancestor = path;
    while let Some(slash) = ancestor.iter().rposition(|&byte| byte == b'/') {
        ancestor = &ancestor[..slash];
        if let Some(entry) = entry_at(store, ours, ancestor)?
            && entry.kind != EntryKind::Tree
            && !matches!(changes.get(ancestor), Some(None))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Merges one file both sides changed differently. Returns `None` on a
/// conflict: one side deleted it and the other changed it, either isn't a
/// regular file, either is binary or a large file, or their lines clash.
fn merge_files(
    store: &Store,
    base: Option<FileEntry>,
    ours: Option<FileEntry>,
    theirs: Option<FileEntry>,
) -> Result<Option<Option<FileEntry>>> {
    let (Some(ours), Some(theirs)) = (ours, theirs) else {
        return Ok(None);
    };
    let regular = |entry: &FileEntry| matches!(entry.kind, EntryKind::File | EntryKind::Executable);
    if !regular(&ours) || !regular(&theirs) || base.is_some_and(|base| !regular(&base)) {
        return Ok(None);
    }
    // The executable bit merges on its own: a side that kept it takes the
    // other's.
    let kind = match base {
        _ if ours.kind == theirs.kind => ours.kind,
        Some(base) if ours.kind == base.kind => theirs.kind,
        Some(base) if theirs.kind == base.kind => ours.kind,
        _ => return Ok(None),
    };
    let id = if ours.id == theirs.id {
        ours.id
    } else {
        let base_contents = match base {
            Some(base) => store.read_blob(&base.id)?,
            None => Vec::new(),
        };
        let ours_contents = store.read_blob(&ours.id)?;
        let theirs_contents = store.read_blob(&theirs.id)?;
        if [&base_contents, &ours_contents, &theirs_contents]
            .iter()
            .any(|contents| is_binary(contents))
        {
            return Ok(None);
        }
        match merge_text(&base_contents, &ours_contents, &theirs_contents) {
            Some(merged) => store.write_blob(&merged)?,
            None => return Ok(None),
        }
    };
    Ok(Some(Some(FileEntry {
        kind,
        id,
        large: None,
    })))
}

/// Conflicting paths, as a message lists them.
pub fn describe_conflicts(paths: &[Vec<u8>]) -> String {
    let shown: BTreeSet<String> = paths
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    shown.into_iter().collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(base: &str, ours: &str, theirs: &str) -> Option<String> {
        merge_text(base.as_bytes(), ours.as_bytes(), theirs.as_bytes())
            .map(|merged| String::from_utf8(merged).unwrap())
    }

    #[test]
    fn changes_to_different_lines_both_apply() {
        let base = "a\nb\nc\nd\ne\n";
        assert_eq!(
            merge(base, "A\nb\nc\nd\ne\n", "a\nb\nc\nd\nE\n").as_deref(),
            Some("A\nb\nc\nd\nE\n")
        );
        // Lines apart, each changed by one side.
        assert_eq!(
            merge(base, "a\nB\nc\nd\ne\n", "a\nb\nc\nD\ne\n").as_deref(),
            Some("a\nB\nc\nD\ne\n")
        );
        // The same change on both sides is taken once.
        assert_eq!(
            merge(base, "a\nB\nc\nd\ne\n", "a\nB\nc\nd\nE\n").as_deref(),
            Some("a\nB\nc\nd\nE\n")
        );
        // One side unchanged.
        assert_eq!(merge(base, base, "x\n").as_deref(), Some("x\n"));
        assert_eq!(merge(base, "x\n", base).as_deref(), Some("x\n"));
        // Far apart, the later side first.
        assert_eq!(
            merge(base, "a\nb\nc\nd\nE\nf\n", "A\nB\nc\nd\ne\n").as_deref(),
            Some("A\nB\nc\nd\nE\nf\n")
        );
        // Insertions apart from each other.
        assert_eq!(
            merge(base, "0\na\nb\nc\nd\ne\n", "a\nb\nc\nd\ne\nf\n").as_deref(),
            Some("0\na\nb\nc\nd\ne\nf\n")
        );
    }

    #[test]
    fn changes_to_the_same_lines_conflict() {
        let base = "a\nb\nc\n";
        assert_eq!(merge(base, "a\nX\nc\n", "a\nY\nc\n"), None);
        // Insertions at the same place.
        assert_eq!(merge(base, "a\nX\nb\nc\n", "a\nY\nb\nc\n"), None);
        // Neighbouring lines, each changed by one side.
        assert_eq!(merge("a\nb\nc\nd\n", "a\nB\nc\nd\n", "a\nb\nC\nd\n"), None);
        // Each side deleted one of two blank lines, which a diff can align
        // to either.
        assert_eq!(merge("x\n\n\ny\n", "x\n\ny\n", "X\n\ny\n"), None);
        // An insertion right beside the other side's change.
        assert_eq!(merge(base, "a\nX\nb\nc\n", "a\nB\nc\n"), None);
        // Both added the file differently.
        assert_eq!(merge("", "x\n", "y\n"), None);
    }

    #[test]
    fn a_missing_last_newline_survives() {
        assert_eq!(
            merge("a\nb\nc", "A\nb\nc", "a\nb\nc!").as_deref(),
            Some("A\nb\nc!")
        );
        assert_eq!(
            merge("a\nb\nc", "A\nb\nc", "a\nb\nC").as_deref(),
            Some("A\nb\nC")
        );
        // Changed on both sides the same, it merges.
        assert_eq!(merge("a\nb", "a\nB", "a\nB").as_deref(), Some("a\nB"));
    }

    proptest::proptest! {
        #[test]
        fn merging_with_an_unchanged_side_takes_the_other(
            base in proptest::collection::vec("[abc]\n", 0..12),
            other in proptest::collection::vec("[abc]\n", 0..12),
        ) {
            let base = base.concat();
            let other = other.concat();
            proptest::prop_assert_eq!(merge(&base, &base, &other), Some(other.clone()));
            proptest::prop_assert_eq!(merge(&base, &other, &base), Some(other.clone()));
            proptest::prop_assert_eq!(merge(&base, &other, &other), Some(other));
        }

        #[test]
        fn merging_is_the_same_whichever_side_is_ours(
            base in proptest::collection::vec("[abc]?\n", 0..10),
            ours in proptest::collection::vec("[abc]?\n", 0..10),
            theirs in proptest::collection::vec("[abc]?\n", 0..10),
        ) {
            let (base, ours, theirs) = (base.concat(), ours.concat(), theirs.concat());
            proptest::prop_assert_eq!(merge(&base, &ours, &theirs), merge(&base, &theirs, &ours));
        }
    }
}
