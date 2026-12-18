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
/// copy on top of it.
pub fn finish(
    repo: &mut Repo,
    remote: &str,
    chosen: Option<&str>,
    host_default: Option<&str>,
) -> Result<Cloned> {
    let name = chosen.or(host_default).ok_or_else(|| {
        Error::Sync(format!(
            "{remote} doesn't name a default bookmark; choose one with `-b NAME`"
        ))
    })?;
    let commit = repo
        .view()
        .remote_bookmarks
        .get(remote)
        .and_then(|marks| marks.get(name))
        .copied()
        .ok_or_else(|| Error::Sync(format!("{remote} has no bookmark named {name:?}")))?;
    bookmark::set(repo, name, commit)?;
    new_on(repo, commit, String::new())?;
    Ok(Cloned {
        bookmark: name.to_owned(),
        commit,
    })
}
