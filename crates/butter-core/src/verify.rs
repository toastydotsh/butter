//! Checking that the repository is complete and undamaged.

use std::collections::HashSet;

use butter_store::{Commit, EntryKind, ObjectId, Operation, Tree, View};
use rayon::prelude::*;

use crate::error::Result;
use crate::repo::Repo;

pub struct Report {
    /// How many stored objects were checked.
    pub objects: usize,
    /// Each problem found, in plain words.
    pub problems: Vec<String>,
}

/// Checks every stored object against its ID, then that everything the
/// operation log refers to, down to file contents, is present and readable.
pub fn verify(repo: &Repo) -> Result<Report> {
    let store = repo.store();
    let ids = store.list()?;
    let mut problems: Vec<String> = ids
        .par_iter()
        .filter_map(|id| store.check(id).err().map(|err| err.to_string()))
        .collect();

    let mut seen = HashSet::new();
    let horizon = crate::gc::op_horizon(repo.repo_dir());
    let mut pending_ops = vec![repo.op_id()];
    let mut pending_commits = Vec::new();
    while let Some(op_id) = pending_ops.pop() {
        if !seen.insert(op_id) {
            continue;
        }
        let operation: Operation = match store.read(&op_id) {
            Ok(operation) => operation,
            Err(err) => {
                problems.push(format!("operation log: {err}"));
                continue;
            }
        };
        // `butter gc` forgot the operations before its horizon.
        if !crate::gc::ends_at(repo, horizon, &op_id, &operation) {
            pending_ops.extend(operation.parents);
        }
        match store.read::<View>(&operation.view) {
            Ok(view) => {
                pending_commits.extend(view.heads);
                pending_commits.extend(view.workspaces.values().map(|ws| ws.commit));
            }
            Err(err) => problems.push(format!("view of operation {op_id}: {err}")),
        }
    }

    let mut pending_trees = Vec::new();
    let mut removed = Vec::new();
    while let Some(commit_id) = pending_commits.pop() {
        if commit_id == ObjectId::ROOT || !seen.insert(commit_id) {
            continue;
        }
        match store.read::<Commit>(&commit_id) {
            Ok(commit) => {
                pending_commits.extend(commit.parents);
                pending_trees.push(commit.tree);
            }
            Err(err) => problems.push(format!("commit: {err}")),
        }
    }

    while let Some(tree_id) = pending_trees.pop() {
        if !seen.insert(tree_id) {
            continue;
        }
        let tree: Tree = match store.read(&tree_id) {
            Ok(tree) => tree,
            Err(err) => {
                problems.push(format!("tree: {err}"));
                continue;
            }
        };
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                pending_trees.push(entry.id);
            } else if entry.kind.is_large() {
                // Downloaded when a checkout needs it, so one that isn't
                // here is fine; one that is must match its ID.
                if seen.insert(entry.id)
                    && store.contains_large(&entry.id)
                    && let Err(problem) = check_large(store, entry)
                {
                    problems.push(format!(
                        "large file {} in tree {tree_id}: {problem}",
                        String::from_utf8_lossy(&entry.name)
                    ));
                }
            } else if seen.insert(entry.id) && !store.contains(&entry.id) {
                let problem = format!(
                    "file {} in tree {tree_id}: object {} is missing",
                    String::from_utf8_lossy(&entry.name),
                    entry.id
                );
                // Contents a reviewer removed are meant to be gone, unless
                // a visible commit needs them, checked for all at once.
                if crate::removal::removed(repo, &entry.id)?.is_some() {
                    removed.push((entry.id, problem));
                } else {
                    problems.push(problem);
                }
            }
        }
    }
    let removed_ids: HashSet<ObjectId> = removed.iter().map(|(id, _)| *id).collect();
    let needed = crate::removal::visible_among(repo, &removed_ids)?;
    problems.extend(
        removed
            .into_iter()
            .filter(|(id, _)| needed.contains(id))
            .map(|(_, problem)| problem),
    );

    problems.sort();
    problems.dedup();
    Ok(Report {
        objects: ids.len(),
        problems,
    })
}

/// Reads a stored large file whole, checking it matches its entry's ID,
/// size, and SHA-256.
fn check_large(store: &butter_store::Store, entry: &butter_store::TreeEntry) -> Result<()> {
    let id = &entry.id;
    let mut contents = store.open_large(id)?;
    std::io::copy(&mut contents, &mut std::io::sink())
        .map_err(crate::error::io_error(format!("reading large file {id}")))?;
    let meta = contents.finish()?;
    if entry.large != Some(meta) {
        return Err(crate::error::Error::Sync(
            "its entry's size or SHA-256 doesn't match its contents".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn finds_corrupt_and_missing_objects() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        fs::write(dir.path().join("file"), "contents").unwrap();
        crate::working_copy::snapshot(&mut repo).unwrap();

        let report = verify(&repo).unwrap();
        assert!(report.objects > 5);
        assert_eq!(report.problems, Vec::<String>::new());

        let blob = ObjectId::hash(butter_store::object::ObjectKind::Blob, b"contents");
        let hex = blob.to_hex();
        let path = dir
            .path()
            .join(".butter/store/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        fs::remove_file(&path).unwrap();
        let report = verify(&repo).unwrap();
        assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
        assert!(report.problems[0].contains("is missing"));

        fs::write(&path, b"garbage").unwrap();
        let report = verify(&repo).unwrap();
        assert!(
            report.problems.iter().any(|p| p.contains("corrupt")),
            "{:?}",
            report.problems
        );
    }
}
