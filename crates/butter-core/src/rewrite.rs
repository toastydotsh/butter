//! Creating and rewriting commits.

use std::collections::{HashMap, HashSet};

use butter_store::{ChangeId, Commit, ObjectId};

use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::revision::visible_commits;
use crate::working_copy::{self, move_workspace};

/// Starts a new, empty working-copy commit on top of the current one.
pub fn new_commit(repo: &mut Repo, description: String) -> Result<ObjectId> {
    let parent_id = repo.working_copy_commit_id()?;
    let parent = repo.read_commit(&parent_id)?;
    let signature = repo.signature();
    let commit = Commit {
        tree: parent.tree,
        parents: vec![parent_id],
        change_id: ChangeId::random(),
        author: signature.clone(),
        committer: signature,
        description,
    };
    let commit_id = repo.store().write(&commit)?;

    let workspace = repo.workspace_name().to_owned();
    repo.transact("new empty commit", None, |view| {
        move_workspace(view, &workspace, parent_id, commit_id)
    })?;
    working_copy::record_unchanged_tree(repo)?;
    Ok(commit_id)
}

/// Starts a new, empty commit on top of `parent_id` and checks it out. The
/// working-copy commit it leaves stays visible, unless it has no changes
/// and no description, like one `new_commit` just made.
pub fn new_on(repo: &mut Repo, parent_id: ObjectId, description: String) -> Result<ObjectId> {
    let old_id = repo.working_copy_commit_id()?;
    let old = repo.read_commit(&old_id)?;
    let unused = is_unused(repo, &old)?;
    let parent_tree = if parent_id == ObjectId::ROOT {
        crate::repo::empty_tree_id()
    } else {
        repo.read_commit(&parent_id)?.tree
    };
    let signature = repo.signature();
    let commit = Commit {
        tree: parent_tree,
        parents: vec![parent_id],
        change_id: ChangeId::random(),
        author: signature.clone(),
        committer: signature,
        description,
    };
    let commit_id = repo.store().write(&commit)?;

    // Before anything is recorded, so a checkout that can't be made never
    // leaves the workspace waiting for it.
    crate::removal::check_checkouts(repo.repo_dir(), &[(old.tree, parent_tree)])?;
    let workspace = repo.workspace_name().to_owned();
    let short: String = parent_id.to_hex().chars().take(8).collect();
    repo.transact(format!("new commit on {short}"), None, |view| {
        // What the working copy leaves stays visible: the commit itself if
        // it holds work, or else what it was built on. One with children
        // is visible through them already.
        let was_head = view.heads.contains(&old_id);
        move_workspace(view, &workspace, old_id, commit_id)?;
        if was_head {
            if unused {
                view.heads.extend(
                    old.parents
                        .iter()
                        .filter(|parent| **parent != ObjectId::ROOT),
                );
            } else {
                view.heads.insert(old_id);
            }
        }
        view.heads.remove(&parent_id);
        Ok(())
    })?;
    working_copy::update_files(repo)?;
    Ok(commit_id)
}

/// Whether a commit has no description and no changes from its only parent.
pub(crate) fn is_unused(repo: &Repo, commit: &Commit) -> Result<bool> {
    Ok(commit.description.is_empty()
        && commit.parents.len() == 1
        && repo.read_commit(&commit.parents[0])?.tree == commit.tree)
}

/// Changes a commit's description. Descendants are rewritten onto the new
/// version with their trees unchanged, except those other workspaces are
/// built on: they stay on the old version until their workspace moves them.
pub fn describe(repo: &mut Repo, id: ObjectId, description: String) -> Result<ObjectId> {
    if id == ObjectId::ROOT {
        return Err(Error::RootCommit);
    }
    if let Some(owner) = other_workspace_at(repo, id) {
        return Err(Error::OtherWorkspace(owner));
    }
    let commit = repo.read_commit(&id)?;
    if commit.description == description {
        return Ok(id);
    }
    let change = commit.change_id;
    let rewritten = Commit {
        description,
        committer: repo.signature(),
        ..commit
    };
    let new_id = repo.store().write(&rewritten)?;

    let mut replaced = HashMap::from([(id, new_id)]);
    let tips = rewrite_descendants(repo, &mut replaced)?;

    let workspace = repo.workspace_name().to_owned();
    let short_change: String = change.to_letters().chars().take(8).collect();
    repo.transact(format!("describe commit {short_change}"), None, |view| {
        for (old, new) in &replaced {
            view.heads.remove(old);
            view.move_bookmarks(old, new);
            if let Some(entry) = view.workspaces.get_mut(&workspace)
                && entry.commit == *old
            {
                entry.commit = *new;
            }
        }
        view.heads.extend(tips.iter().map(|tip| replaced[tip]));
        Ok(())
    })?;
    working_copy::record_unchanged_tree(repo)?;
    Ok(new_id)
}

/// The workspace other than this one whose working copy is `id`, if any.
fn other_workspace_at(repo: &Repo, id: ObjectId) -> Option<String> {
    repo.view()
        .workspaces
        .iter()
        .find(|(name, workspace)| workspace.commit == id && *name != repo.workspace_name())
        .map(|(name, _)| name.clone())
}

/// Rewrites the visible descendants of the commits in `replaced` to point at
/// their new versions, adding each rewrite to `replaced`, and returns the
/// rewritten commits that have no rewritten children. This keeps each
/// descendant's tree, so it's only correct when the replaced commits' trees
/// didn't change.
///
/// Commits another workspace is built on aren't rewritten. That workspace
/// keeps building on the old versions until it moves itself.
fn rewrite_descendants(
    repo: &Repo,
    replaced: &mut HashMap<ObjectId, ObjectId>,
) -> Result<Vec<ObjectId>> {
    let others: Vec<ObjectId> = repo
        .view()
        .workspaces
        .iter()
        .filter(|(name, _)| *name != repo.workspace_name())
        .map(|(_, workspace)| workspace.commit)
        .collect();
    let commits = visible_commits(repo)?;
    let protected = ancestors(&commits, &others);

    // Parents come after children in `commits`, so walk it backwards.
    for (id, commit) in commits.into_iter().rev() {
        let has_rewritten_parent = commit.parents.iter().any(|p| replaced.contains_key(p));
        if replaced.contains_key(&id) || !has_rewritten_parent || protected.contains(&id) {
            continue;
        }
        let parents = commit
            .parents
            .iter()
            .map(|parent| replaced.get(parent).copied().unwrap_or(*parent))
            .collect();
        let rebased = Commit {
            parents,
            committer: repo.signature(),
            ..commit
        };
        replaced.insert(id, repo.store().write(&rebased)?);
    }

    let mut has_rewritten_child = HashSet::new();
    for new in replaced.values() {
        for parent in repo.read_commit(new)?.parents {
            has_rewritten_child.insert(parent);
        }
    }
    Ok(replaced
        .iter()
        .filter(|(_, new)| !has_rewritten_child.contains(*new))
        .map(|(old, _)| *old)
        .collect())
}

/// `starts` and all their ancestors among `commits`.
fn ancestors(commits: &[(ObjectId, Commit)], starts: &[ObjectId]) -> HashSet<ObjectId> {
    let parents: HashMap<ObjectId, &[ObjectId]> = commits
        .iter()
        .map(|(id, commit)| (*id, commit.parents.as_slice()))
        .collect();
    let mut found = HashSet::new();
    let mut pending = starts.to_vec();
    while let Some(id) = pending.pop() {
        if found.insert(id)
            && let Some(parents) = parents.get(&id)
        {
            pending.extend(parents.iter().copied());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describing_a_parent_rewrites_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let first = repo.working_copy_commit_id().unwrap();
        let first_change = repo.read_commit(&first).unwrap().change_id;
        let second = new_commit(&mut repo, String::new()).unwrap();
        let second_change = repo.read_commit(&second).unwrap().change_id;
        assert_eq!(repo.view().heads.len(), 1);

        let new_first = describe(&mut repo, first, "First".to_owned()).unwrap();
        assert_ne!(new_first, first);

        let working_copy = repo.working_copy_commit_id().unwrap();
        let child = repo.read_commit(&working_copy).unwrap();
        assert_eq!(child.change_id, second_change);
        assert_eq!(child.parents, vec![new_first]);
        let parent = repo.read_commit(&new_first).unwrap();
        assert_eq!(parent.change_id, first_change);
        assert_eq!(parent.description, "First");
        assert_eq!(repo.view().heads, [working_copy].into());

        let unchanged = describe(&mut repo, new_first, "First".to_owned()).unwrap();
        assert_eq!(unchanged, new_first);
        assert!(matches!(
            describe(&mut repo, ObjectId::ROOT, "x".to_owned()),
            Err(Error::RootCommit)
        ));
    }
}
