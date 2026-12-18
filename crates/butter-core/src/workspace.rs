//! Adding, listing, and forgetting workspaces.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use butter_store::durable::random_name;
use butter_store::object::is_valid_workspace_name;
use butter_store::{Agent, ChangeId, Commit, ObjectId, Workspace};

use crate::error::{Error, Result, io_error};
use crate::repo::{
    DEFAULT_WORKSPACE, Repo, create_workspace_dir, directory_claims_workspace, lock_file,
    make_private, workspace_root,
};
use crate::working_copy;

/// The name prefix of a workspace directory being deleted. Workspace names
/// can't start with `.`, so it never matches a workspace.
const TRASH_PREFIX: &str = ".trash-";

/// Held in the shared `.butter` while adding a workspace.
const ADD_LOCK_FILE: &str = "add_lock";

/// Checks that `name` can name a workspace and its directory. Names are
/// limited to letters, digits, `.`, `_`, and `-`, and can't start with `.` or
/// `-`, so a name can never reach outside the workspaces folder.
pub fn validate_name(name: &str) -> Result<()> {
    if is_valid_workspace_name(name) {
        Ok(())
    } else {
        Err(Error::InvalidWorkspaceName(name.to_owned()))
    }
}

/// The folder that holds this repository's workspaces:
/// `~/.butter/workspaces/<repository name>-<ID>`.
pub fn workspaces_dir(repo: &Repo) -> Result<PathBuf> {
    let home = std::env::home_dir()
        .filter(|home| home.is_absolute())
        .ok_or_else(|| Error::Damaged("can't find your home directory".to_owned()))?;
    let repo_name: String = repo
        .repo_dir()
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect();
    let repo_name = repo_name.trim_start_matches(['.', '-']);
    let repo_name = if repo_name.is_empty() {
        "repo"
    } else {
        repo_name
    };
    let id = repo.repo_id()?;
    Ok(home
        .join(".butter")
        .join("workspaces")
        .join(format!("{repo_name}-{}", &id[..8])))
}

/// The directory of the named workspace.
pub fn path(repo: &Repo, name: &str) -> Result<PathBuf> {
    let workspace = repo
        .view()
        .workspaces
        .get(name)
        .ok_or_else(|| Error::UnknownWorkspace(name.to_owned()))?;
    Ok(workspace_root(repo.repo_dir(), workspace))
}

/// Adds a workspace whose working copy is a new commit on top of `base`, and
/// checks out its files. Returns the workspace's directory.
///
/// When `base` is this workspace's own working-copy commit, that commit is
/// finished first: this workspace moves to a new empty commit on top of it,
/// and the new workspace builds on it too. Both start from exactly the same
/// files, and neither workspace builds on the other's working copy.
pub fn add(repo: &mut Repo, name: &str, base: ObjectId, agent: Option<Agent>) -> Result<PathBuf> {
    validate_name(name)?;
    if repo.view().workspaces.contains_key(name) {
        return Err(Error::WorkspaceExists(name.to_owned()));
    }
    let workspaces = workspaces_dir(repo)?;
    let dir = workspaces.join(name);
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&workspaces)
            .map_err(io_error(format!("creating {}", workspaces.display())))?;
    }
    // Workspace paths and agent names say what you work on.
    for dir in [
        workspaces.parent(),
        workspaces.parent().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    {
        make_private(dir)?;
    }
    // One add at a time, so two adds of the same name can't each decide the
    // other's new directory is a leftover.
    let _adding = lock_file(&repo.repo_dir().join(ADD_LOCK_FILE), &mut || {})?;
    repo.reload()?;
    if repo.view().workspaces.contains_key(name) {
        return Err(Error::WorkspaceExists(name.to_owned()));
    }
    empty_trash(repo)?;
    reclaim_leftover(repo, name, &dir)?;

    let own_commit_id = repo.working_copy_commit_id()?;
    let mut base = base;
    let mut finish_own = false;
    if base == own_commit_id {
        let own = repo.read_commit(&own_commit_id)?;
        if is_unused(repo, &own)? {
            // Nothing to finish; build on the same files from its parent.
            base = own.parents[0];
        } else {
            finish_own = true;
        }
    }

    let base_tree = repo.read_commit(&base)?.tree;
    let signature = repo.signature();
    let new_commit_on_base = || Commit {
        tree: base_tree,
        parents: vec![base],
        change_id: ChangeId::random(),
        author: signature.clone(),
        committer: signature.clone(),
        description: String::new(),
    };
    let commit_id = repo.store().write(&new_commit_on_base())?;
    let own_next = if finish_own {
        Some(repo.store().write(&new_commit_on_base())?)
    } else {
        None
    };

    fs::create_dir(&dir).map_err(io_error(format!("creating {}", dir.display())))?;
    let workspace = Workspace {
        commit: commit_id,
        path: dir.as_os_str().as_bytes().to_vec(),
        agent,
    };
    let own_name = repo.workspace_name().to_owned();
    let created = create_workspace_dir(&dir, repo.repo_dir(), name, commit_id, base_tree)
        .and_then(|()| {
            // Checked before recording it, so a workspace whose files can't
            // be written here, such as two names a filesystem that ignores
            // case can't tell apart, leaves nothing behind.
            let workspace_dir = dir.join(crate::repo::REPO_DIR);
            working_copy::check_first_checkout(repo.store(), &dir, &workspace_dir, &base_tree)
        })
        .and_then(|()| {
            repo.transact(format!("add workspace {name}"), None, |view| {
                if view.workspaces.contains_key(name) {
                    return Err(Error::WorkspaceExists(name.to_owned()));
                }
                if let Some(own_next) = own_next {
                    working_copy::move_workspace(view, &own_name, own_commit_id, own_next)?;
                    view.heads.remove(&own_next);
                }
                view.heads.remove(&base);
                view.heads.insert(commit_id);
                if let Some(own_next) = own_next {
                    view.heads.insert(own_next);
                }
                view.workspaces.insert(name.to_owned(), workspace);
                Ok(())
            })
        });
    if let Err(err) = created {
        // The workspace was never recorded, so its directory is just in the way.
        let _ = fs::remove_dir_all(&dir);
        return Err(err);
    }
    if own_next.is_some() {
        working_copy::record_unchanged_tree(repo)?;
    }

    // Opening the workspace and snapshotting it finishes the pending checkout.
    let mut new_workspace = repo.open_other(name)?;
    working_copy::snapshot(&mut new_workspace)?;
    Ok(dir)
}

/// Whether `dir` holds nothing but its `.butter`.
fn holds_only_butter(dir: &Path) -> Result<bool> {
    let context = || format!("reading {}", dir.display());
    for entry in fs::read_dir(dir).map_err(io_error(context()))? {
        let entry = entry.map_err(io_error(context()))?;
        if entry.file_name() != crate::repo::REPO_DIR {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a commit has no description and no changes from its only parent.
fn is_unused(repo: &Repo, commit: &Commit) -> Result<bool> {
    Ok(commit.description.is_empty()
        && commit.parents.len() == 1
        && repo.read_commit(&commit.parents[0])?.tree == commit.tree)
}

/// Removes a directory that a killed `add` left behind: one the view doesn't
/// list, holding only a `.butter` for this repository and workspace name.
/// Anything else in the way is an error.
fn reclaim_leftover(repo: &Repo, name: &str, dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let in_the_way = || Error::WorkspaceDirInTheWay(name.to_owned(), dir.to_owned());
    let entries: Vec<_> = fs::read_dir(dir)
        .map_err(io_error(format!("reading {}", dir.display())))?
        .collect::<std::io::Result<_>>()
        .map_err(io_error(format!("reading {}", dir.display())))?;
    let only_butter = entries.len() == 1 && entries[0].file_name() == ".butter";
    if only_butter && directory_claims_workspace(dir, repo.repo_dir(), name) {
        fs::remove_dir_all(dir).map_err(io_error(format!("removing {}", dir.display())))
    } else {
        Err(in_the_way())
    }
}

/// Removes a workspace from the repository. Its working-copy commit stays
/// unless it's empty. With `delete`, the workspace's files are recorded and
/// then its directory is deleted.
pub fn forget(repo: &mut Repo, name: &str, delete: bool) -> Result<()> {
    if name == DEFAULT_WORKSPACE {
        return Err(Error::CantForget(
            "the default workspace can't be forgotten".to_owned(),
        ));
    }
    if name == repo.workspace_name() {
        return Err(Error::CantForget(format!(
            "run this from another workspace to forget {name}"
        )));
    }
    let dir = path(repo, name)?;
    // While deleting, hold the workspace's lock so no command starts in it.
    let mut held = None;
    if delete {
        let workspaces = workspaces_dir(repo)?;
        let inside = dir
            .parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            == fs::canonicalize(&workspaces).ok();
        if !inside {
            return Err(Error::CantForget(format!(
                "{} isn't in {}, so butter won't delete it; forget it without --delete",
                dir.display(),
                workspaces.display()
            )));
        }
        // Opening it checks that the directory really is this workspace.
        let mut other = repo.try_open_other(name)?.ok_or_else(|| {
            Error::CantForget(format!("{name} is in use; try again when it's idle"))
        })?;
        // Record anything the workspace hasn't yet, so deleting the files
        // loses nothing tracked. A first checkout that can't finish, such as
        // of files this filesystem can't hold, fails that, but then there's
        // nothing to record if nothing but `.butter` is there.
        if let Err(err) = working_copy::snapshot(&mut other) {
            // A damaged state says nothing about the checkout; the
            // snapshot's error is the one to report.
            let pending = working_copy::first_checkout_pending(&other).unwrap_or(false);
            if !pending {
                return Err(err);
            }
            if !holds_only_butter(&dir)? {
                return Err(Error::CantForget(format!(
                    "{name} never finished checking out its files ({err}), and {} holds \
                     files; forget it without --delete, then look at them",
                    dir.display()
                )));
            }
        }
        held = Some(other);
        repo.reload()?;
    }

    let commit_id = repo.workspace_commit(name)?;
    let commit = repo.read_commit(&commit_id)?;
    let unused = is_unused(repo, &commit)?;
    repo.transact(format!("forget workspace {name}"), None, |view| {
        let workspace = view
            .workspaces
            .remove(name)
            .ok_or_else(|| Error::UnknownWorkspace(name.to_owned()))?;
        if workspace.commit != commit_id {
            return Err(Error::WorkspaceChanged(name.to_owned()));
        }
        if unused && view.heads.remove(&commit_id) {
            view.heads
                .extend(commit.parents.iter().filter(|p| **p != ObjectId::ROOT));
        }
        Ok(())
    })?;

    if delete {
        // Rename first, so a deletion that stops partway leaves nothing that
        // looks like the workspace. Later commands finish deleting it.
        let trash = dir.with_file_name(format!("{TRASH_PREFIX}{name}-{}", random_name()));
        fs::rename(&dir, &trash).map_err(io_error(format!("moving {}", dir.display())))?;
        drop(held);
        fs::remove_dir_all(&trash).map_err(io_error(format!("deleting {}", trash.display())))?;
    }
    Ok(())
}

/// Deletes workspace directories that a `forget --delete` renamed but didn't
/// finish deleting.
pub fn empty_trash(repo: &Repo) -> Result<()> {
    let Ok(entries) = fs::read_dir(workspaces_dir(repo)?) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(TRASH_PREFIX)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}
