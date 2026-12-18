//! Fetching and pushing release records, for hosts with the `releases`
//! feature.

use std::collections::HashSet;

use butter_store::ObjectId;
use butter_store::object::ObjectKind;

use super::client::Client;
use super::fetch::{DEFAULT_MAX_FETCH_GIB, MAX_HAVES, MAX_WANTS, receive, remote_bookmarks};
use crate::error::{Error, Result};
use crate::release::{self, Recorded};
use crate::repo::Repo;

/// The optional protocol feature this needs.
pub const FEATURE: &str = "releases";

/// What fetching releases did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FetchedReleases {
    /// Releases recorded here for the first time, by name.
    pub added: Vec<String>,
    /// Releases the host has under a name a different release has here,
    /// which are left as they are here.
    pub differing: Vec<String>,
    /// Records the host sent that aren't valid, which are ignored.
    pub invalid: usize,
}

/// Records the releases `remote` has that this repository doesn't, with
/// the commits they name. Does nothing for a host without releases.
pub fn fetch(repo: &mut Repo, remote: &str, client: &Client) -> Result<Option<FetchedReleases>> {
    if !client.info()?.supports(FEATURE) {
        return Ok(None);
    }
    let mut fetched = FetchedReleases::default();
    let mut wanted = Vec::new();
    for file in client.releases()? {
        match release::parse(repo, &file)? {
            Some(recorded) => wanted.push(recorded),
            None => fetched.invalid += 1,
        }
    }
    let mut seen = HashSet::new();
    wanted.retain(|recorded| seen.insert(recorded.release.name.clone()));

    let missing: Vec<ObjectId> = wanted
        .iter()
        .map(|recorded| recorded.release.commit)
        .filter(|commit| !repo.store().contains(commit))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let haves: Vec<ObjectId> = remote_bookmarks(repo, remote)
        .into_values()
        .filter(|id| repo.store().contains(id))
        .take(MAX_HAVES)
        .collect();
    let gib = repo
        .config()
        .sync
        .max_fetch_gib
        .unwrap_or(DEFAULT_MAX_FETCH_GIB);
    let mut budget = gib.saturating_mul(1 << 30);
    let received = (|| -> Result<()> {
        for batch in missing.chunks(MAX_WANTS) {
            let pack = client.fetch(batch, &haves, &[])?;
            let received = receive(repo, pack, batch, budget)?;
            budget = budget.saturating_sub(received.bytes);
        }
        Ok(repo.store().flush()?)
    })();
    if let Err(err) = received {
        repo.store().discard_staged();
        return Err(err);
    }

    for recorded in wanted {
        let name = recorded.release.name.clone();
        let commit = recorded.release.commit;
        if !matches!(repo.store().kind(&commit), Ok(ObjectKind::Commit)) {
            return Err(Error::Sync(format!(
                "release {name:?} on the host names {}, which isn't a commit it sent",
                commit.to_hex()
            )));
        }
        match release::get(repo, &name)? {
            Some(existing) if existing.file == recorded.file => {}
            Some(_) => fetched.differing.push(name),
            None => {
                release::store(repo, &recorded, true)?;
                fetched.added.push(name);
            }
        }
    }
    Ok(Some(fetched))
}

/// Sends the releases named `names` to `remote`. Each one's commit must be
/// published there already, so push a bookmark that reaches it first.
pub fn push(repo: &Repo, remote: &str, client: &Client, names: &[String]) -> Result<()> {
    if !client.info()?.supports(FEATURE) {
        return Err(Error::Sync(format!("{remote} doesn't support releases")));
    }
    let marks = remote_bookmarks(repo, remote);
    let published = super::push::ancestors(repo, marks.values())?;
    let mut files = Vec::new();
    for name in names {
        let recorded: Recorded = release::get(repo, name)?
            .ok_or_else(|| Error::Sync(format!("there's no release named {name:?}")))?;
        if !published.contains(&recorded.release.commit) {
            return Err(Error::Sync(format!(
                "release {name:?} names a commit {remote} doesn't have; push a bookmark that \
                 reaches it first"
            )));
        }
        files.push(recorded.file);
    }
    client.push_releases(&files)
}
