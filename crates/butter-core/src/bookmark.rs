//! Bookmarks: names pointing to commits, which people and agents create to
//! share or track a line of work.

use butter_store::ObjectId;
use butter_store::object::is_valid_bookmark_name;

use crate::error::{Error, Result};
use crate::repo::Repo;

/// Points bookmark `name` at `target`, creating it if needed. Returns where
/// it pointed before.
pub fn set(repo: &mut Repo, name: &str, target: ObjectId) -> Result<Option<ObjectId>> {
    check_name(name)?;
    if target == ObjectId::ROOT {
        return Err(Error::InvalidRevision(
            "a bookmark can't point at the root commit".to_owned(),
        ));
    }
    let mut previous = None;
    repo.transact(format!("set bookmark {name}"), None, |view| {
        previous = view.bookmarks.insert(name.to_owned(), target);
        Ok(())
    })?;
    Ok(previous)
}

/// Deletes bookmark `name`. Returns where it pointed.
pub fn delete(repo: &mut Repo, name: &str) -> Result<ObjectId> {
    let mut previous = None;
    repo.transact(format!("delete bookmark {name}"), None, |view| {
        previous = view.bookmarks.remove(name);
        match previous {
            Some(_) => Ok(()),
            None => Err(Error::UnknownBookmark(name.to_owned())),
        }
    })?;
    Ok(previous.expect("the transaction checked it exists"))
}

fn check_name(name: &str) -> Result<()> {
    if !is_valid_bookmark_name(name) {
        Err(Error::InvalidBookmarkName(name.to_owned()))
    } else if name.starts_with(crate::sync::push::UPLOAD_PREFIX) {
        Err(Error::ReservedBookmarkName(name.to_owned()))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operation::undo;
    use crate::revision::resolve;
    use crate::rewrite::describe;

    #[test]
    fn bookmarks_follow_rewrites_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let commit = repo.working_copy_commit_id().unwrap();
        assert_eq!(set(&mut repo, "main", commit).unwrap(), None);
        assert_eq!(resolve(&repo, "main").unwrap(), commit);

        let described = describe(&mut repo, commit, "Main work".to_owned(), true).unwrap();
        assert_eq!(repo.view().bookmarks["main"], described);

        undo(&mut repo).unwrap();
        assert_eq!(repo.view().bookmarks["main"], commit);
        undo(&mut repo).unwrap();
        assert!(repo.view().bookmarks.is_empty());

        assert!(matches!(
            set(&mut repo, "bad name", commit),
            Err(Error::InvalidBookmarkName(_))
        ));
        assert!(matches!(
            delete(&mut repo, "main"),
            Err(Error::UnknownBookmark(_))
        ));
    }
}
