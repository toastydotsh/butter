//! Finishing a clone: once a new repository has fetched from its remote,
//! choosing a bookmark and checking it out.

use butter_store::ObjectId;

use crate::bookmark;
use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::rewrite::new_on;

/// What a clone checked out.
#[derive(Debug, PartialEq, Eq)]
pub struct Cloned {
    pub bookmark: String,
    /// The commit the bookmark points to, which the working copy builds on.
    pub commit: ObjectId,
}

/// Sets a local bookmark to `remote`'s bookmark `chosen`, or if that's
/// `None`, to the one the host names as its default, and starts the working
/// copy on top of it. Returns `None` for a repository with no bookmarks yet,
/// which is left as it is.
pub fn finish(
    repo: &mut Repo,
    remote: &str,
    chosen: Option<&str>,
    host_default: Option<&str>,
    before_checkout: &mut dyn FnMut(&Repo, &ObjectId) -> Result<()>,
    checked_out: Option<super::fetch::CheckedOutAhead>,
) -> Result<Option<Cloned>> {
    let has_bookmarks = repo
        .view()
        .remote_bookmarks
        .get(remote)
        .is_some_and(|marks| !marks.is_empty());
    // An empty repository has nothing to check out, whatever default the
    // host names for it.
    if chosen.is_none() && !has_bookmarks {
        return Ok(None);
    }
    let Some(name) = chosen.or(host_default) else {
        return Err(Error::Sync(format!(
            "{remote} doesn't name a default bookmark; choose one with `-b NAME`"
        )));
    };
    let commit = repo
        .view()
        .remote_bookmarks
        .get(remote)
        .and_then(|marks| marks.get(name))
        .copied()
        .ok_or_else(|| Error::Sync(format!("{remote} has no bookmark named {name:?}")))?;
    let _checkout = crate::trace::span("clone: check out");
    // Files written while the pack arrived are the checkout, if they are
    // the commit's. A host that named another tree had the wrong files
    // written, and none of them are kept: the caller removes them.
    let tree = repo.read_commit(&commit)?.tree;
    if checked_out.as_ref().is_some_and(|ahead| ahead.tree != tree) {
        return Err(Error::Sync(format!(
            "{remote} said {name} had another tree than it has, so the files written from \
             it are the wrong ones"
        )));
    }
    let setting = crate::trace::span("clone: set the bookmark");
    bookmark::set(repo, name, commit)?;
    drop(setting);
    match checked_out {
        Some(ahead) => crate::working_copy::record_ahead(repo, ahead.tree, ahead.files)?,
        None => {
            // Such as getting the large files the checkout needs.
            let _preparing = crate::trace::span("clone: get large files");
            before_checkout(repo, &commit)?;
        }
    }
    new_on(repo, commit, String::new())?;
    Ok(Some(Cloned {
        bookmark: name.to_owned(),
        commit,
    }))
}
