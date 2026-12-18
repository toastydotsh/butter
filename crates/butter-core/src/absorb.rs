//! Moving a commit's changes into the ancestors that last touched the same
//! lines.
//!
//! Each changed hunk goes to the commit in the stack below that wrote every
//! line it replaces, when one commit did. The stack is the commit's first
//! parents, as far as commits can be rewritten: not published, not another
//! workspace's working copy, and not a merge. Hunks that only add lines, or
//! that replace lines several commits wrote, stay where they are.

use std::collections::{BTreeMap, HashMap, HashSet};

use butter_store::{Commit, EntryKind, ObjectId};

use crate::diff::{diff_trees, is_binary};
use crate::error::{Error, Result};
use crate::merge::{edits, lines};
use crate::repo::Repo;
use crate::rewrite::{
    Graph, OnConflict, Plan, check_rewritable_in, execute_in, finish, immutable_in,
};
use crate::tree::{FileEntry, lookup};

/// What [`absorb`] did.
#[derive(Debug, Default)]
pub struct Absorbed {
    /// Each commit that took hunks, as it is now, and the paths it took
    /// them in.
    pub into: Vec<(ObjectId, Vec<Vec<u8>>)>,
    /// Hunks that stayed, since no one commit below wrote what they replace.
    pub stayed: usize,
}

/// For each commit in the stack, by position, the files it takes hunks in:
/// each one's entry there and its new contents.
type Taken = HashMap<usize, BTreeMap<Vec<u8>, (FileEntry, Vec<u8>)>>;

/// A commit's version of a file's lines to replace, and what with.
type Replacement<'a> = (std::ops::Range<usize>, Vec<&'a [u8]>);

/// Where a line of a file came from: the commit that wrote it, and its
/// line number in that commit's version of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Origin {
    commit: usize,
    line: usize,
}

/// Moves hunks of `from`'s changes, or only those in `paths`, into the
/// commits below that wrote the lines they replace.
pub fn absorb(repo: &mut Repo, from: ObjectId, paths: &[Vec<u8>]) -> Result<Absorbed> {
    let graph = Graph::load(repo)?;
    // Its changes leave it, so it's rewritten too.
    check_rewritable_in(repo, &graph, &[from], false)?;
    let source = repo.read_commit(&from)?;
    let stack = stack_below(repo, &graph, &source)?;
    let Some(parent) = stack.first() else {
        return Ok(Absorbed::default());
    };
    let changes = diff_trees(repo.store(), &parent.1.tree, &source.tree)?;

    // For each commit in the stack, the new contents of the files it takes
    // hunks in.
    let mut taken: Taken = HashMap::new();
    let mut stayed = 0;
    for change in changes {
        if !paths.is_empty() && !crate::rewrite::path_selected(paths, &change.path) {
            continue;
        }
        let (Some(before), Some(after)) = (change.before, change.after) else {
            stayed += 1;
            continue;
        };
        let regular =
            |entry: &FileEntry| matches!(entry.kind, EntryKind::File | EntryKind::Executable);
        if !regular(&before) || !regular(&after) || before.kind != after.kind {
            stayed += 1;
            continue;
        }
        let old = repo.read_blob(&before.id)?;
        let new = repo.read_blob(&after.id)?;
        if is_binary(&old) || is_binary(&new) {
            stayed += 1;
            continue;
        }
        let origins = annotate(repo, &stack, &change.path, &old)?;
        let old_lines = lines(&old);
        let new_lines = lines(&new);
        // Per commit, the replacements in its version of the file.
        let mut replacements: HashMap<usize, Vec<Replacement>> = HashMap::new();
        for edit in edits(&old_lines, &new_lines) {
            match destination(&origins, &edit.range) {
                Some((commit, range)) => {
                    replacements
                        .entry(commit)
                        .or_default()
                        .push((range, edit.lines));
                }
                None => stayed += 1,
            }
        }
        for (commit, mut edits) in replacements {
            let entry = lookup(repo.store(), &stack[commit].1.tree, &change.path)?
                .ok_or_else(|| Error::Damaged("an annotated file is missing".to_owned()))?;
            let files = taken.entry(commit).or_default();
            let contents = match files.get(&change.path) {
                Some((_, contents)) => contents.clone(),
                None => repo.read_blob(&entry.id)?,
            };
            let mut result = lines(&contents);
            edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
            for (range, replacement) in edits {
                result.splice(range, replacement);
            }
            let result = result.concat();
            files.insert(change.path.clone(), (entry, result));
        }
    }
    if taken.is_empty() {
        return Ok(Absorbed {
            into: Vec::new(),
            stayed,
        });
    }

    let mut plan = Plan::default();
    let mut paths_by_commit = Vec::new();
    for (commit, files) in &taken {
        let (id, target) = &stack[*commit];
        let mut changes = BTreeMap::new();
        for (path, (entry, contents)) in files {
            let blob = repo.store().write_blob(contents)?;
            changes.insert(
                path.clone(),
                Some(FileEntry {
                    kind: entry.kind,
                    id: blob,
                    large: None,
                }),
            );
        }
        let tree = crate::tree::update(repo.store(), &target.tree, &changes)?;
        plan.trees.insert(*id, tree);
        paths_by_commit.push((*id, files.keys().cloned().collect::<Vec<_>>()));
    }
    let rewritten = execute_in(repo, &graph, &plan, OnConflict::Refuse)?;
    let short: String = source.change_id.to_letters().chars().take(8).collect();
    finish(
        repo,
        &rewritten,
        format!("absorb changes from commit {short}"),
    )?;
    let mut into: Vec<(ObjectId, Vec<Vec<u8>>)> = paths_by_commit
        .into_iter()
        .map(|(id, paths)| (rewritten.now(&id), paths))
        .collect();
    into.sort();
    Ok(Absorbed { into, stayed })
}

/// The commits below `source` that can take hunks, nearest first: its
/// first parents, stopping at the root, a merge, a published commit, or
/// another workspace's working copy.
fn stack_below(repo: &Repo, graph: &Graph, source: &Commit) -> Result<Vec<(ObjectId, Commit)>> {
    let immutable = immutable_in(repo, graph);
    let others: HashSet<ObjectId> = repo
        .view()
        .workspaces
        .iter()
        .filter(|(name, _)| *name != repo.workspace_name())
        .map(|(_, workspace)| workspace.commit)
        .collect();
    let mut stack = Vec::new();
    let mut next = match source.parents.as_slice() {
        [parent] => *parent,
        _ => return Ok(stack),
    };
    while next != ObjectId::ROOT && !immutable.contains(&next) && !others.contains(&next) {
        let commit = repo.read_commit(&next)?;
        let parents = commit.parents.clone();
        stack.push((next, commit));
        match parents.as_slice() {
            [parent] => next = *parent,
            _ => break,
        }
    }
    Ok(stack)
}

/// Which commit in `stack` wrote each line of `contents`, the file at
/// `path` in the first commit's tree, and the line's number there, or
/// `None` for lines older than the stack.
fn annotate(
    repo: &Repo,
    stack: &[(ObjectId, Commit)],
    path: &[u8],
    contents: &[u8],
) -> Result<Vec<Option<Origin>>> {
    let count = lines(contents).len();
    let mut origins: Vec<Option<Origin>> = vec![None; count];
    // Where each line still unattributed is in the version being looked at.
    let mut at: Vec<Option<usize>> = (0..count).map(Some).collect();
    let mut version = contents.to_vec();
    for (index, (_, commit)) in stack.iter().enumerate() {
        let parent_tree = match commit.parents.first() {
            Some(parent) if *parent != ObjectId::ROOT => repo.read_commit(parent)?.tree,
            _ => crate::repo::empty_tree_id(),
        };
        let parent_version = match lookup(repo.store(), &parent_tree, path)? {
            Some(entry) if !entry.kind.is_large() && entry.kind != EntryKind::Symlink => {
                Some(repo.read_blob(&entry.id)?)
            }
            _ => None,
        };
        let here = lines(&version);
        let below = parent_version.as_deref().map(lines).unwrap_or_default();
        // Lines this commit kept map to the parent's numbering; the rest
        // it wrote.
        let mut kept: HashMap<usize, usize> = HashMap::new();
        let ops = similar::capture_diff_slices(similar::Algorithm::Myers, &below, &here);
        for op in ops {
            let (tag, old, new) = op.as_tag_tuple();
            if tag == similar::DiffTag::Equal {
                for (offset, line) in new.enumerate() {
                    kept.insert(line, old.start + offset);
                }
            }
        }
        let mut any_left = false;
        for (line, position) in at.iter_mut().enumerate() {
            let Some(here_line) = *position else {
                continue;
            };
            match kept.get(&here_line) {
                Some(below_line) => {
                    *position = Some(*below_line);
                    any_left = true;
                }
                None => {
                    origins[line] = Some(Origin {
                        commit: index,
                        line: here_line,
                    });
                    *position = None;
                }
            }
        }
        match parent_version {
            Some(parent_version) if any_left => version = parent_version,
            _ => break,
        }
    }
    Ok(origins)
}

/// The commit a hunk replacing lines `range` goes to, and the lines it
/// replaces in that commit's version, if one commit wrote them all and
/// they're together there.
fn destination(
    origins: &[Option<Origin>],
    range: &std::ops::Range<usize>,
) -> Option<(usize, std::ops::Range<usize>)> {
    if range.is_empty() {
        return None;
    }
    let first = origins[range.start]?;
    for (offset, origin) in origins[range.clone()].iter().enumerate() {
        let origin = (*origin)?;
        if origin.commit != first.commit || origin.line != first.line + offset {
            return None;
        }
    }
    Some((first.commit, first.line..first.line + range.len()))
}
