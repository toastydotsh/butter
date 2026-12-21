//! Finding commits by name.
//!
//! A revision is one of:
//!
//! - `@`, the working-copy commit.
//! - `root`, the virtual root commit.
//! - `trunk`, the remote bookmark the project's work lands on: see [`trunk`].
//! - A prefix of a change ID, written with the letters `k` to `z`.
//! - A prefix of a commit ID, written in hex.
//!
//! followed by any number of `-`, each meaning "the parent of".

use std::collections::{BinaryHeap, HashMap};

use butter_store::{Commit, ObjectId};

use crate::error::{Error, Result};
use crate::repo::Repo;

/// Every commit reachable from the view's heads, bookmarks, and workspaces,
/// children before parents and newer commits first. The virtual root commit
/// isn't included.
pub fn visible_commits(repo: &Repo) -> Result<Vec<(ObjectId, Commit)>> {
    let mut commits: HashMap<ObjectId, Commit> = HashMap::new();
    let view = repo.view();
    let mut pending: Vec<ObjectId> = view
        .heads
        .iter()
        .chain(view.bookmarks.values())
        .chain(view.workspaces.values().map(|workspace| &workspace.commit))
        .copied()
        .collect();
    // A remote's bookmark that can't be read, such as one a host lied
    // about, mustn't stop every command from listing commits.
    pending.extend(
        view.remote_bookmarks
            .values()
            .flat_map(|marks| marks.values())
            .filter(|id| repo.read_commit(id).is_ok()),
    );
    while let Some(id) = pending.pop() {
        if id == ObjectId::ROOT || commits.contains_key(&id) {
            continue;
        }
        let commit = repo.read_commit(&id)?;
        pending.extend(commit.parents.iter().copied());
        commits.insert(id, commit);
    }

    let mut child_counts: HashMap<ObjectId, usize> = HashMap::new();
    for commit in commits.values() {
        for parent in &commit.parents {
            *child_counts.entry(*parent).or_default() += 1;
        }
    }

    // Kahn's algorithm, always taking the newest commit whose children have
    // all been emitted.
    let order_key = |id: &ObjectId, commit: &Commit| (commit.committer.timestamp.millis, *id);
    let mut ready: BinaryHeap<(i64, ObjectId)> = commits
        .iter()
        .filter(|(id, _)| !child_counts.contains_key(id))
        .map(|(id, commit)| order_key(id, commit))
        .collect();
    let mut sorted = Vec::with_capacity(commits.len());
    while let Some((_, id)) = ready.pop() {
        let commit = commits.remove(&id).expect("each commit is ready once");
        for parent in &commit.parents {
            let count = child_counts
                .get_mut(parent)
                .expect("parents have child counts");
            *count -= 1;
            if *count == 0
                && let Some(parent_commit) = commits.get(parent)
            {
                ready.push(order_key(parent, parent_commit));
            }
        }
        sorted.push((id, commit));
    }
    Ok(sorted)
}

/// The bookmarks a trunk is looked for under, in order, when the config
/// doesn't name one.
const TRUNK_BOOKMARKS: [&str; 3] = ["main", "master", "trunk"];

/// The trunk: the revision `trunk` under `[revisions]` names, or the first of
/// `main`, `master`, and `trunk` on `origin`, then `upstream`, then the other
/// remotes by name. Returns its name, such as `main@origin`, and its commit,
/// or `None` when no remote has one.
pub fn trunk(repo: &Repo) -> Result<Option<(String, ObjectId)>> {
    if let Some(name) = &repo.config().revisions.trunk {
        if name == "trunk" {
            return Err(Error::InvalidRevision(
                "`trunk` under `[revisions]` can't name itself".to_owned(),
            ));
        }
        return Ok(Some((name.clone(), resolve(repo, name)?)));
    }
    let remotes = &repo.view().remote_bookmarks;
    let mut names: Vec<&String> = remotes.keys().collect();
    names.sort_by_key(|name| match name.as_str() {
        "origin" => 0,
        "upstream" => 1,
        _ => 2,
    });
    for remote in names {
        for bookmark in TRUNK_BOOKMARKS {
            if let Some(id) = remotes[remote].get(bookmark) {
                return Ok(Some((format!("{bookmark}@{remote}"), *id)));
            }
        }
    }
    Ok(None)
}

/// Resolves a revision to a commit ID.
pub fn resolve(repo: &Repo, revision: &str) -> Result<ObjectId> {
    let base = revision.trim_end_matches('-');
    let parent_steps = revision.len() - base.len();
    let mut id = resolve_base(repo, base, revision)?;
    for _ in 0..parent_steps {
        let commit = repo.read_commit(&id)?;
        id = match commit.parents.as_slice() {
            [parent] => *parent,
            [] => {
                return Err(Error::InvalidRevision(
                    "the root commit has no parent".to_owned(),
                ));
            }
            _ => {
                return Err(Error::InvalidRevision(format!(
                    "{revision:?} has more than one parent; name the one you mean"
                )));
            }
        };
    }
    Ok(id)
}

fn resolve_base(repo: &Repo, base: &str, revision: &str) -> Result<ObjectId> {
    match base {
        "@" => return repo.working_copy_commit_id(),
        "root" => return Ok(ObjectId::ROOT),
        "" => return Err(Error::UnknownRevision(revision.to_owned())),
        _ => {}
    }
    // Bookmarks come first, so a bookmark named like an ID prefix still
    // names its commit.
    let view = repo.view();
    if let Some(target) = view.bookmarks.get(base) {
        return Ok(*target);
    }
    if base == "trunk" {
        return match trunk(repo)? {
            Some((_, id)) => Ok(id),
            None => Err(Error::InvalidRevision(
                "there's no trunk: no remote has a main, master, or trunk bookmark; \
                 set one with `trunk` under `[revisions]`"
                    .to_owned(),
            )),
        };
    }
    if let Some((name, remote)) = base.rsplit_once('@')
        && let Some(target) = view
            .remote_bookmarks
            .get(remote)
            .and_then(|marks| marks.get(name))
    {
        return Ok(*target);
    }
    if crate::release::is_valid_release_name(base)
        && let Some(recorded) = crate::release::get(repo, base)?
    {
        return Ok(recorded.release.commit);
    }

    let is_change_id = base.chars().all(|c| ('k'..='z').contains(&c));
    let is_commit_id = base.chars().all(|c| c.is_ascii_hexdigit());
    if !is_change_id && !is_commit_id {
        return Err(Error::UnknownRevision(revision.to_owned()));
    }
    let base = base.to_ascii_lowercase();

    let root = repo.root_commit();
    let candidates = visible_commits(repo)?;
    let mut matches: Vec<ObjectId> = std::iter::once((ObjectId::ROOT, &root))
        .chain(candidates.iter().map(|(id, commit)| (*id, commit)))
        .filter(|(id, commit)| {
            if is_change_id {
                commit.change_id.to_letters().starts_with(&base)
            } else {
                id.to_hex().starts_with(&base)
            }
        })
        .map(|(id, _)| id)
        .collect();
    match matches.len() {
        0 => Err(Error::UnknownRevision(revision.to_owned())),
        1 => Ok(matches.remove(0)),
        count => Err(Error::AmbiguousRevision {
            revision: revision.to_owned(),
            count,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_symbols_prefixes_and_parents() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let working_copy = repo.working_copy_commit_id().unwrap();
        let change = repo.read_commit(&working_copy).unwrap().change_id;

        assert_eq!(resolve(&repo, "@").unwrap(), working_copy);
        assert_eq!(resolve(&repo, "@-").unwrap(), ObjectId::ROOT);
        assert_eq!(resolve(&repo, "root").unwrap(), ObjectId::ROOT);
        assert_eq!(
            resolve(&repo, &working_copy.to_hex()[..6]).unwrap(),
            working_copy
        );
        assert_eq!(
            resolve(&repo, &change.to_letters()[..6]).unwrap(),
            working_copy
        );
        assert_eq!(
            resolve(&repo, &working_copy.to_hex().to_uppercase()).unwrap(),
            working_copy
        );

        assert!(matches!(
            resolve(&repo, "@--"),
            Err(Error::InvalidRevision(_))
        ));
        assert!(matches!(
            resolve(&repo, "nope!"),
            Err(Error::UnknownRevision(_))
        ));
        assert!(matches!(
            resolve(&repo, "-"),
            Err(Error::UnknownRevision(_))
        ));
    }
}
