//! Fetching and pushing release records, for hosts with the `releases`
//! feature.

use std::collections::HashSet;

use butter_store::ObjectId;
use butter_store::object::ObjectKind;

use super::client::Client;
use super::fetch::{DEFAULT_MAX_FETCH_GIB, MAX_HAVES, MAX_WANTS, receive, remote_bookmarks};
use crate::error::{Error, Result};
use crate::release::{self, Existing, Recorded, Signature};
use crate::repo::Repo;

/// The optional protocol feature this needs.
pub const FEATURE: &str = "releases";

/// What fetching releases did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FetchedReleases {
    /// Releases recorded here for the first time, by name.
    pub added: Vec<String>,
    /// Releases here, without a trusted signature, that the host has signed
    /// by a trusted reviewer since,
    /// which now carry that signature.
    pub signed: Vec<String>,
    /// Releases the host has under a name a different release has here,
    /// which are left as they are here.
    pub differing: Vec<Differing>,
    /// Records the host sent that aren't valid, or whose commit it didn't
    /// send, which are ignored.
    pub invalid: usize,
}

/// A release the host has differently.
#[derive(Debug, PartialEq, Eq)]
pub struct Differing {
    pub name: String,
    /// Whether the host's copy is signed by a trusted reviewer.
    pub host_trusted: bool,
    /// Whether the copy here is.
    pub here_trusted: bool,
}

/// Records the releases `remote` has that this repository doesn't, with
/// the commits they name. Does nothing for a host without releases.
pub fn fetch(repo: &mut Repo, remote: &str, client: &Client) -> Result<Option<FetchedReleases>> {
    if !client.info()?.supports(FEATURE) {
        return Ok(None);
    }
    let mut fetched = FetchedReleases::default();
    let (reviewers, _) = crate::review::trusted_reviewers(repo)?;
    let mut wanted = Vec::new();
    for file in client.releases()? {
        match release::parse_with(&file, &reviewers) {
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
        // One whose commit the host didn't send is left out, like an
        // invalid record, and the rest are still recorded.
        if !matches!(repo.store().kind(&commit), Ok(ObjectKind::Commit)) {
            fetched.invalid += 1;
            continue;
        }
        match release::get(repo, &name)? {
            Some(existing) if existing.file == recorded.file => {}
            // The same record, which a trusted reviewer has signed since.
            Some(existing)
                if existing.release == recorded.release
                    && !matches!(existing.signature, Signature::SignedBy(_))
                    && matches!(recorded.signature, Signature::SignedBy(_)) =>
            {
                release::store(repo, &recorded, Existing::SignatureOk)?;
                fetched.signed.push(name);
            }
            Some(existing) => fetched.differing.push(Differing {
                name,
                host_trusted: matches!(recorded.signature, Signature::SignedBy(_)),
                here_trusted: matches!(existing.signature, Signature::SignedBy(_)),
            }),
            None => {
                release::store(repo, &recorded, Existing::SameOk)?;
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
