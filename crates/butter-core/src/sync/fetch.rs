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
    /// What the host sent to say which releases it has, before any were
    /// fetched.
    pub releases_state: Option<String>,
    /// The files a clone wrote while its pack arrived, if it did.
    pub checked_out: Option<CheckedOutAhead>,
}

/// A tree whose files were written into the workspace while the fetch that
/// brought it went on, and what to record of them once it's known to be
/// the tree to check out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedOutAhead {
    pub tree: ObjectId,
    pub(crate) files: Files,
}

/// What to record of the files a checkout wrote, by path.
type Files = BTreeMap<Vec<u8>, crate::working_copy::FileState>;

#[cfg(test)]
impl CheckedOutAhead {
    /// One that claims `tree` was checked out, with no files.
    pub(crate) fn for_test(tree: ObjectId) -> Self {
        CheckedOutAhead {
            tree,
            files: BTreeMap::new(),
        }
    }
}

/// A tree to check out as soon as it has arrived, on another thread, while
/// the rest of the pack is read.
struct Ahead<'a> {
    tree: ObjectId,
    store: &'a butter_store::Store,
    root: std::path::PathBuf,
    workspace_dir: std::path::PathBuf,
    /// How the checkout went, once it has run.
    done: std::sync::Mutex<Option<Result<Files>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub name: String,
    pub old: Option<ObjectId>,
    pub new: Option<ObjectId>,
    /// Whether the new commit doesn't descend from the old one, meaning the
    /// host rewrote or replaced history.
    pub forced: bool,
    /// Whether the local bookmark of the same name was on the old commit,
    /// and so moved to the new one too.
    pub local_followed: bool,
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
/// A local bookmark that was where the remote's bookmark of the same name
/// was moves with it. One that was anywhere else stays, as does one whose
/// bookmark the remote deleted. Working copies never move.
pub fn fetch(repo: &mut Repo, remote: &str, client: &Client) -> Result<Fetched> {
    fetch_how(repo, remote, client, false, false)
}

/// As [`fetch`], in one request where the host serves the protocol's
/// `sync`, which it's asked for unless it was found not to.
pub fn fetch_in_one(repo: &mut Repo, remote: &str, client: &Client) -> Result<Fetched> {
    fetch_how(repo, remote, client, true, false)
}

/// As [`fetch_in_one`], for a clone that will check out the host's default
/// bookmark: where the host says which tree that is, its files are written
/// into the empty workspace as soon as they've arrived, while the rest of
/// the pack does. [`Fetched::checked_out`] then says so, and the caller
/// records them or, if anything fails, removes them.
pub fn fetch_for_clone(repo: &mut Repo, remote: &str, client: &Client) -> Result<Fetched> {
    fetch_how(repo, remote, client, true, true)
}

fn fetch_how(
    repo: &mut Repo,
    remote: &str,
    client: &Client,
    in_one: bool,
    ahead: bool,
) -> Result<Fetched> {
    // Whether a checkout ahead began, and so may have written files.
    let wrote = std::sync::atomic::AtomicBool::new(false);
    // Whatever goes wrong, nothing staged from this fetch is kept.
    let attempt = |repo: &mut Repo| {
        repo.while_unlocked(|repo| {
            fetch_staged(repo, remote, client, in_one, ahead, &wrote)
                .inspect_err(|_| repo.store().discard_staged())
        })
    };
    match attempt(repo) {
        // Stripes that didn't make one pack, as when a host built them
        // from different packs under one name, are asked for again whole,
        // unless files were written from them already.
        Err(Error::Sync(message))
            if client.striped() == Some(true)
                && message.contains("bad pack")
                && !wrote.load(std::sync::atomic::Ordering::Relaxed) =>
        {
            client.set_stripes(1);
            attempt(repo)
        }
        other => other,
    }
}

fn fetch_staged(
    repo: &mut Repo,
    remote: &str,
    client: &Client,
    in_one: bool,
    ahead: bool,
    wrote: &std::sync::atomic::AtomicBool,
) -> Result<Fetched> {
    let gib = repo
        .config()
        .sync
        .max_fetch_gib
        .unwrap_or(DEFAULT_MAX_FETCH_GIB);
    let mut budget = gib.saturating_mul(1 << 30);
    let before = repo
        .view()
        .remote_bookmarks
        .get(remote)
        .cloned()
        .unwrap_or_default();
    // Only what this remote already has: other work stays private.
    let haves: Vec<ObjectId> = before
        .values()
        .copied()
        .filter(|id| repo.store().contains(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .take(MAX_HAVES)
        .collect();
    let mut hints = super::push::hints(repo, remote);
    let listing = crate::trace::span("fetch: list bookmarks");
    // A host that serves `sync` sends what the bookmarks reach with them.
    let synced = if in_one && hints.sync != Some(false) {
        client.sync(&haves)?
    } else {
        None
    };
    let served = synced.is_some();
    let (listed, mut pack) = match synced {
        Some((listed, pack)) => (listed, Some(pack)),
        None => (client.bookmarks_and_default()?, None),
    };
    drop(listing);
    if in_one && hints.sync != Some(served) {
        hints.sync = Some(served);
        // Only saves the next fetch a request.
        let _ = super::push::remember(repo, remote, &hints);
    }
    // Other people's split pushes in progress aren't anyone's work yet.
    let bookmarks: BTreeMap<String, ObjectId> = listed
        .bookmarks
        .into_iter()
        .filter(|(name, _)| !name.starts_with(super::push::UPLOAD_PREFIX))
        .collect();

    let mut wants: Vec<ObjectId> = bookmarks
        .values()
        .copied()
        .filter(|id| !repo.store().contains(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    wants.sort();
    // A host that says its reviews are as they were when this repository
    // last had them all isn't asked about every fetched change again.
    // Reviews of commits this fetch brings come with them either way.
    let reviews_state = listed.reviews.clone();
    let reviews_for = if reviews_state.is_some() && reviews_state == hints.reviews {
        Vec::new()
    } else {
        reviews_wanted(repo, &before)?
    };

    let listed_default_tree = listed.default_tree;
    let mut fetched = Fetched {
        default_bookmark: listed.default,
        releases_state: listed.releases,
        ..Fetched::default()
    };
    // A sync's pack answers every want: what any bookmark reaches, some of
    // which may be here already.
    if let Some(pack) = pack.take() {
        let _reading = crate::trace::span("fetch: receive pack");
        let reached: Vec<ObjectId> = bookmarks.values().copied().collect();
        // A clone starts writing the default bookmark's files once its
        // tree is here, if the host said which tree that is.
        let default_tree = fetched
            .default_bookmark
            .as_ref()
            .filter(|name| ahead && bookmarks.contains_key(*name))
            .and(listed_default_tree)
            .filter(|_| crate::working_copy::is_empty(repo.workspace_dir()));
        let ahead = default_tree.map(|tree| Ahead {
            tree,
            store: repo.store(),
            root: repo.root().to_owned(),
            workspace_dir: repo.workspace_dir().to_owned(),
            done: std::sync::Mutex::new(None),
        });
        let received = receive_with(
            repo,
            ReadAhead::new(pack),
            &reached,
            budget,
            ahead.as_ref(),
            wrote,
        )?;
        let done = ahead.and_then(|ahead| {
            let done = ahead
                .done
                .into_inner()
                .unwrap_or_else(|err| err.into_inner());
            done.map(|done| (ahead.tree, done))
        });
        match done {
            Some((tree, Ok(files))) => {
                fetched.checked_out = Some(CheckedOutAhead { tree, files });
            }
            // Found before anything was written: the usual checkout gets
            // the large files first.
            Some((_, Err(Error::LargeFileMissing(_)))) | None => {}
            Some((_, Err(err))) => return Err(err),
        }
        budget = budget.saturating_sub(received.bytes);
        fetched.objects += received.objects;
        fetched.reviews += received.reviews;
        wants.clear();
    }
    // An empty want list still asks for reviews made since the last fetch,
    // unless there's nothing to ask about either.
    let batches: Vec<&[ObjectId]> = if !wants.is_empty() {
        wants.chunks(MAX_WANTS).collect()
    } else if reviews_for.is_empty() {
        Vec::new()
    } else {
        vec![&[]]
    };
    for batch in batches {
        let _reading = crate::trace::span("fetch: receive pack");
        let pack = ReadAhead::new(client.fetch(batch, &haves, &reviews_for)?);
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
    let checking = crate::trace::span("fetch: check bookmarks");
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
                local_followed: false,
            });
        }
    }
    drop(checking);
    for (name, old) in &before {
        if !bookmarks.contains_key(name) {
            fetched.moved.push(Moved {
                name: name.clone(),
                old: Some(*old),
                new: None,
                forced: false,
                local_followed: false,
            });
        }
    }
    let _recording = crate::trace::span("fetch: make durable and record");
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
            for moved in &mut fetched.moved {
                let (Some(old), Some(new)) = (moved.old, moved.new) else {
                    continue;
                };
                if let Some(local) = view.bookmarks.get_mut(&moved.name)
                    && *local == old
                {
                    *local = new;
                    moved.local_followed = true;
                }
            }
            Ok(())
        })?;
    } else {
        repo.store().flush()?;
    }
    if reviews_state.is_some() && reviews_state != hints.reviews {
        hints.reviews = reviews_state;
        // Only saves the next fetch a request, so failing to keep it is no
        // reason to fail this one.
        let _ = super::push::remember(repo, remote, &hints);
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
        ObjectKind::Tree => Tree::references(body)
            .map_err(damaged)?
            .into_iter()
            // A large file's contents never come in a pack.
            .filter(|(_, kind)| !kind.is_large())
            .map(|(id, kind)| {
                let kind = match kind {
                    EntryKind::Tree => ObjectKind::Tree,
                    _ => ObjectKind::Blob,
                };
                (id, kind)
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

/// Reads a response on its own thread, a little ahead of whoever reads
/// this, so receiving and decrypting it don't wait for decompression.
struct ReadAhead {
    blocks: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    current: Vec<u8>,
    at: usize,
}

impl ReadAhead {
    const BLOCK: usize = 256 << 10;
    /// Blocks waiting to be read: 16 MiB.
    const AHEAD: usize = 64;

    fn new(mut inner: Box<dyn Read + Send>) -> ReadAhead {
        let (sender, blocks) = std::sync::mpsc::sync_channel(Self::AHEAD);
        std::thread::spawn(move || {
            let _downloading = crate::trace::span("fetch: download");
            let mut downloaded = 0u64;
            loop {
                let mut block = vec![0u8; Self::BLOCK];
                let mut filled = 0;
                let mut ended = false;
                while filled < block.len() {
                    match inner.read(&mut block[filled..]) {
                        Ok(0) => {
                            ended = true;
                            break;
                        }
                        Ok(read) => filled += read,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(err) => {
                            block.truncate(filled);
                            let _ = sender.send(Ok(block));
                            let _ = sender.send(Err(err));
                            return;
                        }
                    }
                }
                block.truncate(filled);
                downloaded += filled as u64;
                if ended {
                    crate::trace::note("fetch", &format!("{downloaded} bytes"));
                }
                // The reader stopped early, such as on a bad pack.
                if (!block.is_empty() && sender.send(Ok(block)).is_err()) || ended {
                    return;
                }
            }
        });
        ReadAhead {
            blocks,
            current: Vec::new(),
            at: 0,
        }
    }
}

impl Read for ReadAhead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.current.len() {
            match self.blocks.recv() {
                Ok(Ok(block)) => {
                    self.current = block;
                    self.at = 0;
                }
                Ok(Err(err)) => return Err(err),
                // The response ended.
                Err(_) => return Ok(0),
            }
        }
        let count = buf.len().min(self.current.len() - self.at);
        buf[..count].copy_from_slice(&self.current[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

/// How many recently looked-up objects [`receive`] remembers.
const RECENT_SLOTS: usize = 1 << 16;

fn recent_slot(id: &ObjectId) -> usize {
    let bytes = id.as_bytes();
    (usize::from(bytes[8]) | usize::from(bytes[9]) << 8) & (RECENT_SLOTS - 1)
}

/// Reads a fetch pack, checks it as `docs/protocol.md` requires, and stages
/// its objects and stores its reviews. Every object must refer only to
/// objects earlier in the pack or already stored, with the right kinds, and
/// must be reachable from `wants`. Nothing is flushed here; on an error the
/// caller discards what was staged.
pub(crate) fn receive(
    repo: &Repo,
    pack: impl Read + Send,
    wants: &[ObjectId],
    budget: u64,
) -> Result<Received> {
    let wrote = std::sync::atomic::AtomicBool::new(false);
    receive_with(repo, pack, wants, budget, None, &wrote)
}

/// As [`receive`], checking `ahead`'s tree out on another thread once it
/// and everything in it has arrived, and setting `wrote` when that begins.
fn receive_with(
    repo: &Repo,
    pack: impl Read + Send,
    wants: &[ObjectId],
    budget: u64,
    ahead: Option<&Ahead>,
    wrote: &std::sync::atomic::AtomicBool,
) -> Result<Received> {
    // The pack's objects in the order they came, by number: each one's ID,
    // kind, and the earlier objects it refers to. Numbers, not IDs, keep
    // this small for a pack with millions of references.
    let mut numbers: butter_store::IdMap<u32> = butter_store::IdMap::default();
    let mut kinds: Vec<ObjectKind> = Vec::new();
    let mut refs: Vec<u32> = Vec::new();
    let mut refs_end: Vec<u32> = Vec::new();
    // Versions of a tree name mostly the same objects, so the last few
    // looked up are found without the big table.
    let mut recent: Vec<(ObjectId, u32)> = vec![(ObjectId::ROOT, u32::MAX); RECENT_SLOTS];
    // Objects the client already had. A host may send them again; they
    // don't need to be reachable through the pack.
    let mut already_had: Vec<u32> = Vec::new();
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
    // Many objects go into one local pack rather than a file each.
    let mut received = store.receive();
    // What each object refers to is worked out on the threads that check
    // it; looking those up, which needs the objects before it, is all
    // that's left for this one.
    let refer = |entry: &Entry| match entry {
        Entry::Object { kind, body, .. } => {
            references(*kind, body).map_err(|err| PackError::Invalid(err.to_string()))
        }
        _ => Ok(Vec::new()),
    };
    let result = std::thread::scope(|scope| {
        pack::read_with(pack, &fetch_limits(budget), refer, |entry, references| {
            match entry {
                Entry::Object { id, kind, body } => {
                    reference_count += references.len();
                    if reference_count > MAX_REFERENCES {
                        return Err(PackError::TooLarge(
                            "too many objects to check in one fetch".to_owned(),
                        ));
                    }
                    let number = kinds.len() as u32;
                    for (target, expected) in &references {
                        let slot = recent_slot(target);
                        let earlier = if recent[slot].0 == *target && recent[slot].1 < number {
                            Some(recent[slot].1)
                        } else {
                            let found = numbers.get(target).copied();
                            if let Some(found) = found {
                                recent[slot] = (*target, found);
                            }
                            found
                        };
                        let ok = match earlier {
                            Some(earlier) => {
                                refs.push(earlier);
                                kinds[earlier as usize] == *expected
                            }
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
                    if received.had(&id) {
                        already_had.push(number);
                    }
                    bytes += body.len() as u64;
                    numbers.insert(id, number);
                    kinds.push(kind);
                    refs_end.push(refs.len() as u32);
                    received
                        .add_hashed(id, kind, body)
                        .map_err(|err| PackError::Invalid(err.to_string()))?;
                    // Everything a tree holds came before it, so its files can
                    // be written now, from what's made readable for that.
                    if let Some(ahead) = ahead
                        && kind == ObjectKind::Tree
                        && id == ahead.tree
                        && !wrote.swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        received
                            .make_readable()
                            .map_err(|err| PackError::Invalid(err.to_string()))?;
                        scope.spawn(move || {
                            let _writing = crate::trace::span("clone: check out ahead");
                            let done = crate::working_copy::check_out_ahead(
                                ahead.store,
                                &ahead.root,
                                &ahead.workspace_dir,
                                &ahead.tree,
                            );
                            *ahead.done.lock().unwrap_or_else(|err| err.into_inner()) = Some(done);
                        });
                    }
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
        })
    });
    result.map_err(|err| Error::Sync(format!("the host sent a bad pack: {err}")))?;

    // Every object must be reachable from what was asked for. An object
    // refers only to ones before it, so one pass from the last to the first
    // reaches everything.
    let mut reachable = vec![false; kinds.len()];
    for want in wants {
        if let Some(number) = numbers.get(want) {
            reachable[*number as usize] = true;
        }
    }
    for at in (0..kinds.len()).rev() {
        if !reachable[at] {
            continue;
        }
        let start = if at == 0 {
            0
        } else {
            refs_end[at - 1] as usize
        };
        for target in &refs[start..refs_end[at] as usize] {
            reachable[*target as usize] = true;
        }
    }
    for number in already_had {
        reachable[number as usize] = true;
    }
    if reachable.iter().any(|reached| !reached) {
        return Err(Error::Sync(
            "the host sent objects that weren't asked for".to_owned(),
        ));
    }
    let sealing = crate::trace::span("fetch: finish local pack");
    received.seal()?;
    drop(sealing);

    for (payload, file) in &reviews {
        importer.store(repo, payload, file)?;
    }
    Ok(Received {
        objects: kinds.len(),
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
