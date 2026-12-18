//! Fetching: bringing a remote's bookmarks, and the commits and reviews
//! that go with them, into the local repository.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;

use butter_store::ObjectId;
use butter_store::object::{EntryKind, ObjectKind, StoredObject};
use butter_store::pack::{self, Entry, PackError};
use butter_store::{Commit, Tree};

use super::client::Client;
use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::review;

/// The most objects accepted in one fetch.
const MAX_FETCH_OBJECTS: u64 = 10_000_000;

/// The most commit IDs sent as `wants` or `haves`, and change IDs as
/// `reviews_for`, in one request.
pub(crate) const MAX_WANTS: usize = 1000;
pub(crate) const MAX_HAVES: usize = 256;
const MAX_REVIEWS_FOR: usize = 10_000;

/// The most reviews kept for one change, and in all, from a fetch.
const MAX_REVIEWS_PER_CHANGE: usize = 100;
const MAX_REVIEWS: usize = 10_000;

/// The most decompressed bytes one fetch may bring, in all, unless
/// `[sync] max_fetch_gib` says otherwise.
pub(crate) const DEFAULT_MAX_FETCH_GIB: u64 = 8;

/// The most review entries read from one fetch, valid or not.
const MAX_REVIEW_ENTRIES: usize = 100_000;

/// The most references between received objects kept while checking a
/// fetch, so a pack of tiny, highly compressible trees can't exhaust memory.
const MAX_REFERENCES: usize = 20_000_000;

/// What a fetch did.
#[derive(Debug, Default)]
pub struct Fetched {
    /// Each remote bookmark that changed: its name, where it was, and where
    /// it is now.
    pub moved: Vec<Moved>,
    pub objects: usize,
    pub reviews: usize,
    /// The bookmark the host names as its default, if any.
    pub default_bookmark: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub name: String,
    pub old: Option<ObjectId>,
    pub new: Option<ObjectId>,
    /// Whether the new commit doesn't descend from the old one, meaning the
    /// host rewrote or replaced history.
    pub forced: bool,
}

/// The pack's limits for a fetch with `budget` decompressed bytes left.
fn fetch_limits(budget: u64) -> pack::Limits {
    pack::Limits {
        max_pack_bytes: budget,
        max_object_bytes: 64 << 20,
        max_pack_objects: MAX_FETCH_OBJECTS,
        max_timeline_bytes: 16 << 20,
    }
}

/// Fetches every bookmark of `remote`, recording them as its bookmarks.
/// Local bookmarks and working copies never move.
pub fn fetch(repo: &mut Repo, remote: &str, client: &Client) -> Result<Fetched> {
    // Whatever goes wrong, nothing staged from this fetch is kept.
    repo.while_unlocked(|repo| {
        fetch_staged(repo, remote, client).inspect_err(|_| repo.store().discard_staged())
    })
}

fn fetch_staged(repo: &mut Repo, remote: &str, client: &Client) -> Result<Fetched> {
    let gib = repo
        .config()
        .sync
        .max_fetch_gib
        .unwrap_or(DEFAULT_MAX_FETCH_GIB);
    let mut budget = gib.saturating_mul(1 << 30);
    // Other people's split pushes in progress aren't anyone's work yet.
    let listed = client.bookmarks_and_default()?;
    let bookmarks: BTreeMap<String, ObjectId> = listed
        .bookmarks
        .into_iter()
        .filter(|(name, _)| !name.starts_with(super::push::UPLOAD_PREFIX))
        .collect();
    let view = repo.view();
    let before = view
        .remote_bookmarks
        .get(remote)
        .cloned()
        .unwrap_or_default();

    let mut wants: Vec<ObjectId> = bookmarks
        .values()
        .copied()
        .filter(|id| !repo.store().contains(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    wants.sort();
    // Only what this remote already has: other work stays private.
    let haves: Vec<ObjectId> = before
        .values()
        .copied()
        .filter(|id| repo.store().contains(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .take(MAX_HAVES)
        .collect();
    let reviews_for = reviews_wanted(repo, &before)?;

    let mut fetched = Fetched {
        default_bookmark: listed.default,
        ..Fetched::default()
    };
    // An empty want list still asks for reviews made since the last fetch.
    let batches: Vec<&[ObjectId]> = if wants.is_empty() {
        vec![&[]]
    } else {
        wants.chunks(MAX_WANTS).collect()
    };
    for batch in batches {
        let pack = client.fetch(batch, &haves, &reviews_for)?;
        let received = receive(repo, pack, batch, budget).map_err(|err| match err {
            Error::Sync(message) if message.contains("over the limit") => Error::Sync(format!(
                "{message}; this fetch is larger than {gib} GiB, so raise `[sync] max_fetch_gib` \
                 if the repository really is that large"
            )),
            other => other,
        })?;
        budget = budget.saturating_sub(received.bytes);
        fetched.objects += received.objects;
        fetched.reviews += received.reviews;
    }
    // Every bookmark must point at a stored commit, or recording it would
    // leave the repository unable to list its commits.
    for target in bookmarks.values() {
        if !matches!(repo.store().kind(target), Ok(ObjectKind::Commit)) {
            return Err(Error::Sync(format!(
                "a bookmark on the host points at {}, which isn't a commit it sent",
                target.to_hex()
            )));
        }
        repo.read_commit(target)?;
    }

    for (name, new) in &bookmarks {
        let old = before.get(name).copied();
        if old != Some(*new) {
            let forced = match old {
                Some(old) => !is_ancestor(repo, &old, new)?,
                None => false,
            };
            fetched.moved.push(Moved {
                name: name.clone(),
                old,
                new: Some(*new),
                forced,
            });
        }
    }
    for (name, old) in &before {
        if !bookmarks.contains_key(name) {
            fetched.moved.push(Moved {
                name: name.clone(),
                old: Some(*old),
                new: None,
                forced: false,
            });
        }
    }
    if !fetched.moved.is_empty() {
        // Under the remote's lock, so a push or a removal of the remote
        // since the fetch began isn't overwritten with an older listing.
        let _lock = super::push::lock_state(repo, remote)?;
        super::remote::check_unchanged(repo, remote, &client.base.url)?;
        repo.transact_relocking(format!("fetch from {remote}"), None, |view| {
            let now = view
                .remote_bookmarks
                .get(remote)
                .cloned()
                .unwrap_or_default();
            if now != before {
                return Err(Error::Sync(format!(
                    "{remote}'s bookmarks changed during the fetch; run it again"
                )));
            }
            if bookmarks.is_empty() {
                view.remote_bookmarks.remove(remote);
            } else {
                view.remote_bookmarks
                    .insert(remote.to_owned(), bookmarks.clone());
            }
            Ok(())
        })?;
    } else {
        repo.store().flush()?;
    }
    Ok(fetched)
}

/// The changes whose reviews to ask for: those of commits this remote's
/// bookmarks reached last time, so reviews made after a push come back.
/// Unpushed work isn't named.
fn reviews_wanted(repo: &Repo, remote: &BTreeMap<String, ObjectId>) -> Result<Vec<String>> {
    let mut changes = Vec::new();
    let mut seen_changes = HashSet::new();
    let mut seen = HashSet::new();
    let mut pending: Vec<ObjectId> = remote.values().copied().collect();
    while let Some(id) = pending.pop() {
        if changes.len() == MAX_REVIEWS_FOR {
            break;
        }
        if id == ObjectId::ROOT || !seen.insert(id) || !repo.store().contains(&id) {
            continue;
        }
        let commit = repo.read_commit(&id)?;
        if seen_changes.insert(commit.change_id) {
            changes.push(commit.change_id.to_letters());
        }
        pending.extend(commit.parents);
    }
    Ok(changes)
}

/// What [`receive`] stored.
#[derive(Debug, Default)]
pub(crate) struct Received {
    pub objects: usize,
    pub reviews: usize,
    /// Decompressed bytes of the objects received.
    pub bytes: u64,
}

/// The objects an object refers to, with the kind each must have.
pub(crate) fn references(kind: ObjectKind, body: &[u8]) -> Result<Vec<(ObjectId, ObjectKind)>> {
    let damaged = |err: butter_store::DecodeError| {
        Error::Sync(format!("a received object is invalid: {err}"))
    };
    Ok(match kind {
        ObjectKind::Tree => Tree::decode(body)
            .map_err(damaged)?
            .entries()
            .iter()
            // A large file's contents never come in a pack.
            .filter(|entry| !entry.kind.is_large())
            .map(|entry| {
                let kind = match entry.kind {
                    EntryKind::Tree => ObjectKind::Tree,
                    _ => ObjectKind::Blob,
                };
                (entry.id, kind)
            })
            .collect(),
        ObjectKind::Commit => {
            let commit = Commit::decode(body).map_err(damaged)?;
            std::iter::once((commit.tree, ObjectKind::Tree))
                .chain(
                    commit
                        .parents
                        .iter()
                        .filter(|parent| **parent != ObjectId::ROOT)
                        .map(|parent| (*parent, ObjectKind::Commit)),
                )
                .collect()
        }
        _ => Vec::new(),
    })
}

/// Reads a fetch pack, checks it as `docs/protocol.md` requires, and stages
/// its objects and stores its reviews. Every object must refer only to
/// objects earlier in the pack or already stored, with the right kinds, and
/// must be reachable from `wants`. Nothing is flushed here; on an error the
/// caller discards what was staged.
pub(crate) fn receive(
    repo: &Repo,
    pack: impl Read,
    wants: &[ObjectId],
    budget: u64,
) -> Result<Received> {
    let mut objects: HashMap<ObjectId, (ObjectKind, Vec<ObjectId>)> = HashMap::new();
    // Objects the client already had. A host may send them again; they
    // don't need to be reachable through the pack.
    let mut already_had: HashSet<ObjectId> = HashSet::new();
    let importer = review::Importer::new(repo)?;
    let mut reviews: Vec<(review::Payload, String)> = Vec::new();
    let mut reviews_per_change: HashMap<butter_store::ChangeId, usize> = HashMap::new();
    let mut reference_count = 0usize;
    let mut bytes = 0u64;
    // Kinds of stored objects, looked up once each.
    let mut stored_kinds: HashMap<ObjectId, Option<ObjectKind>> = HashMap::new();
    let mut review_entries = 0usize;
    let mut seen_reviews: HashSet<blake3::Hash> = HashSet::new();
    let store = repo.store();
    let result = pack::read(pack, &fetch_limits(budget), |entry| {
        match entry {
            Entry::Object { id, kind, body } => {
                let refs =
                    references(kind, &body).map_err(|err| PackError::Invalid(err.to_string()))?;
                reference_count += refs.len();
                if reference_count > MAX_REFERENCES {
                    return Err(PackError::TooLarge(
                        "too many objects to check in one fetch".to_owned(),
                    ));
                }
                for (target, expected) in &refs {
                    let ok = match objects.get(target) {
                        Some((found, _)) => found == expected,
                        None => {
                            let found = *stored_kinds
                                .entry(*target)
                                .or_insert_with(|| store.kind(target).ok());
                            // Already stored, so a removal could delete it
                            // before the fetch's operation refers to it.
                            store.note_reused(*expected, *target);
                            found == Some(*expected)
                        }
                    };
                    if !ok {
                        return Err(PackError::Invalid(format!(
                            "{} refers to {}, which isn't earlier in the pack or stored, or is the wrong kind",
                            id.to_hex(),
                            target.to_hex()
                        )));
                    }
                }
                if store.contains(&id) {
                    already_had.insert(id);
                }
                bytes += body.len() as u64;
                store
                    .write_received(kind, &body)
                    .map_err(|err| PackError::Invalid(err.to_string()))?;
                objects.insert(id, (kind, refs.into_iter().map(|(id, _)| id).collect()));
            }
            Entry::Review(file) => {
                review_entries += 1;
                if review_entries > MAX_REVIEW_ENTRIES {
                    return Err(PackError::TooLarge("too many reviews".to_owned()));
                }
                bytes += file.len() as u64;
                // Copies of one review are checked once.
                if !seen_reviews.insert(blake3::hash(file.as_bytes())) {
                    return Ok(());
                }
                // Only reviews by trusted reviewers are kept, counted by the
                // change they verifiably cover; the rest are dropped.
                if reviews.len() < MAX_REVIEWS
                    && let Some(payload) = importer.check(&file)
                {
                    let count = reviews_per_change.entry(payload.change).or_default();
                    if *count < MAX_REVIEWS_PER_CHANGE {
                        *count += 1;
                        reviews.push((payload, file));
                    }
                }
            }
            Entry::Timeline { .. } => {
                return Err(PackError::Invalid(
                    "a fetch pack can't hold timeline segments".to_owned(),
                ));
            }
        }
        Ok(())
    });
    result.map_err(|err| Error::Sync(format!("the host sent a bad pack: {err}")))?;

    // Every object must be reachable from what was asked for.
    let mut reachable: HashSet<ObjectId> = HashSet::new();
    let mut pending: Vec<ObjectId> = wants.to_vec();
    while let Some(id) = pending.pop() {
        if let Some((_, refs)) = objects.get(&id)
            && reachable.insert(id)
        {
            pending.extend(refs.iter().copied());
        }
    }
    if objects
        .keys()
        .any(|id| !reachable.contains(id) && !already_had.contains(id))
    {
        return Err(Error::Sync(
            "the host sent objects that weren't asked for".to_owned(),
        ));
    }

    for (payload, file) in &reviews {
        importer.store(repo, payload, file)?;
    }
    Ok(Received {
        objects: objects.len(),
        reviews: reviews.len(),
        bytes,
    })
}

/// Whether `ancestor` is `descendant` or one of its ancestors.
pub fn is_ancestor(repo: &Repo, ancestor: &ObjectId, descendant: &ObjectId) -> Result<bool> {
    let mut pending = vec![*descendant];
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if id == *ancestor {
            return Ok(true);
        }
        if id == ObjectId::ROOT || !seen.insert(id) {
            continue;
        }
        pending.extend(repo.read_commit(&id)?.parents);
    }
    Ok(false)
}

/// The remote bookmarks of `remote`, as last fetched or pushed.
pub fn remote_bookmarks(repo: &Repo, remote: &str) -> BTreeMap<String, ObjectId> {
    repo.view()
        .remote_bookmarks
        .get(remote)
        .cloned()
        .unwrap_or_default()
}
