//! Pushing: sending bookmarks, and the commits, reviews, and timeline
//! segments that go with them, to a remote.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use butter_store::durable::{random_name, write_atomic};
use butter_store::object::{EntryKind, ObjectKind};
use butter_store::pack::PackWriter;
use butter_store::{ChangeId, Commit, Event, EventKind, ObjectId, Tree};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::client::{Client, Limits};
use super::fetch::{is_ancestor, remote_bookmarks};
use crate::error::{Error, Result, io_error};
use crate::repo::Repo;
use crate::{redaction, review, timeline};

/// What the temporary bookmarks of a split push are named under. Fetches
/// and pushes never record them as the remote's bookmarks, and local
/// bookmarks can't use it.
pub const UPLOAD_PREFIX: &str = "butter-upload/";

/// The most bookmark updates the protocol allows in one push.
const MAX_UPDATES: usize = 1000;

/// The most timeline segments the protocol allows in one pack.
const MAX_SEGMENTS: usize = 10_000;

/// A bookmark update: its name, where the remote has it, and where it goes.
type Update = (String, Option<ObjectId>, Option<ObjectId>);

/// What a push did.
#[derive(Debug, Default)]
pub struct Pushed {
    /// Each bookmark sent: its name, where the remote had it, and where it
    /// points now.
    pub updates: Vec<Update>,
    /// Bookmarks a forced push moved to a commit that doesn't descend from
    /// where the remote had them, with the commit each was on.
    pub overwritten: Vec<(String, ObjectId)>,
    pub objects: usize,
    pub reviews: usize,
    pub segments: usize,
    /// Reviewed changes whose timelines the host deleted.
    pub deleted_timelines: usize,
    /// Reviewed changes whose timelines the host didn't delete, and why.
    /// The next push asks again.
    pub undeleted_timelines: Vec<(ChangeId, String)>,
    /// Reviewed changes this client uploaded timelines for that the host
    /// keeps, since it can't delete timelines.
    pub kept_timelines: usize,
    /// Events redacted locally after they were uploaded, which the host
    /// still has: (change, event).
    pub redacted_after_upload: Vec<(ChangeId, u64)>,
    /// Files the uploaded events' edits left that the commits don't have,
    /// with what may be a secret. They aren't uploaded, but stay here.
    pub leftovers: Vec<(ChangeId, crate::removal::Leftover)>,
}

/// How much of each change's timeline has been uploaded to a remote, and
/// what an unfinished push left. Read and written only under the remote's
/// lock.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SyncState {
    /// The remote's URL. State for another URL is ignored, so a remote
    /// re-added with a new URL starts over.
    url: String,
    /// Events the host confirmed, by change ID letters.
    uploaded: BTreeMap<String, u64>,
    /// Events sent in a push whose answer may have been lost, by change.
    attempted: BTreeMap<String, u64>,
    /// Events redacted on the host with `butter redact --remote`, by change.
    host_redacted: BTreeMap<String, Vec<u64>>,
    /// Reviewed changes whose timelines the host deleted, by change ID
    /// letters, and nothing was uploaded for since.
    deleted: BTreeSet<String>,
    /// Upload bookmarks a split push made on the host and hasn't deleted,
    /// with the commits they point at.
    uploads: BTreeMap<String, String>,
    /// Pushed commits whose reviews and timeline segments haven't all
    /// reached the host. The next push sends them.
    pending: Vec<String>,
    /// Whether the host asked for a sign-in to read, so the next command
    /// signs in before asking.
    signs_in: bool,
    /// What the host said its releases were when they were last all
    /// fetched.
    releases: Option<String>,
    /// What the host said its reviews were when this repository last had
    /// every review of the commits it had fetched.
    reviews: Option<String>,
    /// Challenges the host gave to sign in with next time, and when each
    /// stops being good, in seconds since the Unix epoch. Not secrets:
    /// they're worth nothing without a signature by the key.
    challenges: Vec<(String, u64)>,
    /// Whether the host serves the protocol's `sync`, once it's known.
    sync: Option<bool>,
    /// Whether it answers in stripes, once it's known.
    stripes: Option<bool>,
}

/// What a remote's last fetch learned that saves the next one a request.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Hints {
    /// The host asked for a sign-in to read.
    pub signs_in: bool,
    /// What the host said its releases were when they were last all
    /// fetched.
    pub releases: Option<String>,
    /// What the host said its reviews were when this repository last had
    /// every review of the commits it had fetched.
    pub reviews: Option<String>,
    /// Challenges the host gave to sign in with next time, and when each
    /// stops being good, in seconds since the Unix epoch.
    pub challenges: Vec<(String, u64)>,
    /// Whether the host serves the protocol's `sync`, once it's known.
    pub sync: Option<bool>,
    /// Whether it answers in stripes, once it's known.
    pub stripes: Option<bool>,
}

impl Hints {
    /// The kept challenges that are good for at least another minute.
    pub fn usable_challenges(&self) -> Vec<String> {
        let soon = unix_now() + 60;
        self.challenges
            .iter()
            .filter(|(_, until)| soon < *until)
            .map(|(challenge, _)| challenge.clone())
            .collect()
    }

    /// Takes in what `client` learned about signing in and about stripes:
    /// the challenges it was given for next time, in place of the kept
    /// ones, any of which it may have used up.
    pub fn note_sign_in(&mut self, client: &Client) {
        let next = client.next_challenges();
        if !next.is_empty() {
            let now = unix_now();
            self.challenges = next
                .into_iter()
                .map(|next| (next.challenge, now + next.expires_in))
                .collect();
        } else if client.sent_kept_challenge() {
            self.challenges.clear();
        }
        if client.striped().is_some() {
            self.stripes = client.striped();
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// The hints kept for `remote`. None are kept for a remote that's gone or
/// whose URL changed.
pub fn hints(repo: &Repo, remote: &str) -> Hints {
    let Ok(config) = super::remote::get(repo, remote) else {
        return Hints::default();
    };
    let Ok(base) = super::remote::BaseUrl::parse(&config.url) else {
        return Hints::default();
    };
    match load_state(repo, remote, &base.url) {
        Ok(state) => Hints {
            signs_in: state.signs_in,
            releases: state.releases,
            reviews: state.reviews,
            challenges: state.challenges,
            sync: state.sync,
            stripes: state.stripes,
        },
        Err(_) => Hints::default(),
    }
}

/// Keeps `hints` for `remote`, if they changed.
pub fn remember(repo: &Repo, remote: &str, hints: &Hints) -> Result<()> {
    if self::hints(repo, remote) == *hints {
        return Ok(());
    }
    let config = super::remote::get(repo, remote)?;
    let base = super::remote::BaseUrl::parse(&config.url)?;
    let _lock = lock_state(repo, remote)?;
    update_state(repo, remote, &base.url, |state| {
        state.signs_in = hints.signs_in;
        state.releases = hints.releases.clone();
        state.reviews = hints.reviews.clone();
        state.challenges = hints.challenges.clone();
        state.sync = hints.sync;
        state.stripes = hints.stripes;
    })
}

/// Holds a remote's state lock while alive.
pub(super) struct StateLock {
    _file: File,
}

/// The commits every remote's sync state still names: pushes owing reviews
/// or timelines, and upload bookmarks left on a host. Garbage collection
/// keeps them. Fails on a state it can't read, rather than miss one.
pub(crate) fn referenced_commits(repo: &Repo) -> Result<Vec<(ObjectId, PathBuf)>> {
    let dir = repo.repo_dir().join("sync");
    let context = || format!("reading {}", dir.display());
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_error(context())(err)),
    };
    let mut commits = Vec::new();
    for entry in entries {
        let path = entry.map_err(io_error(context()))?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let bytes = fs::read(&path).map_err(io_error(format!("reading {}", path.display())))?;
        let state: SyncState = serde_json::from_slice(&bytes)
            .map_err(|err| Error::Sync(format!("{} isn't valid: {err}", path.display())))?;
        for hex in state.pending.iter().chain(state.uploads.values()) {
            let commit = ObjectId::from_hex(hex).ok_or_else(|| {
                Error::Sync(format!(
                    "{} names {hex:?}, which isn't a commit ID",
                    path.display()
                ))
            })?;
            commits.push((commit, path.clone()));
        }
    }
    Ok(commits)
}

fn state_path(repo: &Repo, remote: &str) -> PathBuf {
    repo.repo_dir().join("sync").join(format!("{remote}.json"))
}

/// Locks `remote`'s upload state, waiting for a push in another workspace
/// to finish.
pub(super) fn lock_state(repo: &Repo, remote: &str) -> Result<StateLock> {
    let dir = repo.repo_dir().join("sync");
    crate::repo::create_private_dir_all(&dir)?;
    let file = crate::repo::lock_file(&dir.join(format!("{remote}.lock")), &mut || {})?;
    Ok(StateLock { _file: file })
}

fn load_state(repo: &Repo, remote: &str, url: &str) -> Result<SyncState> {
    let path = state_path(repo, remote);
    let state: SyncState = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| Error::Sync(format!("{} isn't valid: {err}", path.display())))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => SyncState::default(),
        Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
    };
    if state.url == url {
        Ok(state)
    } else {
        Ok(SyncState {
            url: url.to_owned(),
            ..SyncState::default()
        })
    }
}

fn save_state(repo: &Repo, remote: &str, state: &SyncState) -> Result<()> {
    let path = state_path(repo, remote);
    let dir = path.parent().expect("has a parent");
    crate::repo::create_private_dir_all(dir)?;
    let bytes = serde_json::to_vec(state).map_err(|err| Error::Sync(err.to_string()))?;
    write_atomic(&path, &bytes).map_err(io_error(format!("writing {}", path.display())))
}

/// Changes `remote`'s saved state with `change`.
fn update_state(
    repo: &Repo,
    remote: &str,
    url: &str,
    change: impl FnOnce(&mut SyncState),
) -> Result<()> {
    // Under the operation lock, and only if no `butter gc` ran since this
    // command started, since the commits it names must not be collected.
    let _lock = repo.lock_operations()?;
    repo.check_not_collected()?;
    let mut state = load_state(repo, remote, url)?;
    change(&mut state);
    save_state(repo, remote, &state)
}

/// Records that local event `event` of `change` was redacted on `remote`,
/// at `url`, so pushes stop warning about it.
pub fn record_host_redaction(
    repo: &Repo,
    remote: &str,
    url: &str,
    change: &ChangeId,
    event: u64,
) -> Result<()> {
    let _lock = lock_state(repo, remote)?;
    update_state(repo, remote, url, |state| {
        let redacted = state.host_redacted.entry(change.to_letters()).or_default();
        if !redacted.contains(&event) {
            redacted.push(event);
        }
    })
}

/// Forgets what was uploaded to `remote`, such as when it's removed.
/// Returns the upload bookmarks an interrupted push left on it, which
/// nothing will delete now.
pub fn forget_remote(repo: &Repo, remote: &str) -> Result<Vec<String>> {
    let _lock = lock_state(repo, remote)?;
    let path = state_path(repo, remote);
    let leftover = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<SyncState>(&bytes)
            .map(|state| state.uploads.into_keys().collect())
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    match fs::remove_file(&path) {
        Ok(()) => Ok(leftover),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(leftover),
        Err(err) => Err(io_error(format!("removing {}", path.display()))(err)),
    }
}

/// Pushes the bookmarks named `names` to `remote`. A name with no local
/// bookmark deletes the remote's. Commits without changes or a description
/// are refused before anything is sent, and so is moving a bookmark to a
/// commit that doesn't descend from where the remote has it.
///
/// A push too large for the host goes in parts. Earlier parts are held by
/// temporary upload bookmarks, so the real bookmarks move once, to the
/// whole history; reviews and timelines that don't fit that push follow in
/// pushes that leave the bookmarks where they are.
pub fn push(repo: &mut Repo, remote: &str, client: &Client, names: &[String]) -> Result<Pushed> {
    // The workspace's lock is taken back only to record, while the remote's
    // is held, so it must not be held when taking the remote's.
    repo.while_unlocked(|repo| push_unlocked(repo, remote, client, names, false))
}

/// As [`push`], but moves the bookmarks wherever the host has them now,
/// even if that drops commits from them, including ones never fetched.
pub fn force_push(
    repo: &mut Repo,
    remote: &str,
    client: &Client,
    names: &[String],
) -> Result<Pushed> {
    repo.while_unlocked(|repo| push_unlocked(repo, remote, client, names, true))
}

/// Runs `send` and, if the host says it lacks some of `large`, the large
/// files this push needs, such as uploads it dropped since it was asked
/// about them, uploads those again and runs `send` once more.
fn retry_for_large<T>(
    repo: &Repo,
    client: &Client,
    large: &HashSet<ObjectId>,
    mut send: impl FnMut() -> Result<T>,
) -> Result<T> {
    let missing_large = |err: &Error| -> Option<Vec<ObjectId>> {
        let Error::Host { code, missing, .. } = err else {
            return None;
        };
        if code != "missing_objects" || missing.is_empty() {
            return None;
        }
        missing
            .iter()
            .map(|hex| ObjectId::from_hex(hex).filter(|id| large.contains(id)))
            .collect()
    };
    match send() {
        Err(err) => match missing_large(&err) {
            // The host lists at most 100, so it's asked again about all of
            // them, and any it lacks are uploaded again.
            Some(_) => {
                let ids: Vec<ObjectId> = large.iter().copied().collect();
                for batch in ids.chunks(super::large::MAX_CHECK) {
                    for id in client.large_missing(batch)? {
                        super::large::upload(repo, client, &id)?;
                    }
                }
                send()
            }
            None => Err(err),
        },
        sent => sent,
    }
}

fn push_unlocked(
    repo: &mut Repo,
    remote: &str,
    client: &Client,
    names: &[String],
    force: bool,
) -> Result<Pushed> {
    if names.len() > MAX_UPDATES {
        return Err(Error::Sync(format!(
            "a push can move at most {MAX_UPDATES} bookmarks"
        )));
    }
    if let Some(name) = names.iter().find(|name| name.starts_with(UPLOAD_PREFIX)) {
        return Err(Error::ReservedBookmarkName(name.clone()));
    }
    // Locked before reading what the remote has, which a push from another
    // workspace may have just changed.
    let lock = lock_state(repo, remote)?;
    super::remote::check_unchanged(repo, remote, &client.base.url)?;
    repo.reload()?;
    let remote_marks = if force {
        let mut on_host = client.bookmarks()?;
        on_host.retain(|name, _| !name.starts_with(UPLOAD_PREFIX));
        on_host
    } else {
        remote_bookmarks(repo, remote)
    };
    let mut updates: Vec<Update> = Vec::new();
    for name in names {
        let new = repo.view().bookmarks.get(name).copied();
        let old = remote_marks.get(name).copied();
        if new.is_none() && old.is_none() {
            return Err(Error::UnknownBookmark(name.clone()));
        }
        updates.push((name.clone(), old, new));
    }
    if updates.is_empty() {
        return Err(Error::Sync("name at least one bookmark to push".to_owned()));
    }
    let planning = crate::trace::span("push: plan");
    let url = client.base.url.clone();
    remove_stale_packs(repo);

    // Commits and objects the remote has published, as last fetched, and
    // what an interrupted split push already uploaded.
    let new_targets: Vec<ObjectId> = updates.iter().filter_map(|(_, _, new)| *new).collect();
    let asking = crate::trace::span("push: ask what the host has");
    // Usually what's pushed was built on one of the remote's bookmarks,
    // and that bookmark is all of the remote's history that matters. With
    // work still owed from an earlier push, all of it is read.
    let owes = load_state(repo, remote, &url)
        .map(|state| !state.uploads.is_empty() || !state.pending.is_empty())
        .unwrap_or(true);
    let met = if owes {
        None
    } else {
        where_history_meets(repo, &new_targets, &remote_marks)?
    };
    let overwritten = overwritten_by(repo, &updates, met.as_ref())?;
    if !force && let Some((name, _)) = overwritten.first() {
        return Err(Error::WouldOverwrite {
            name: name.clone(),
            remote: remote.to_owned(),
        });
    }
    let mut known_commits = match &met {
        Some(met) => met.clone(),
        None => ancestors(repo, remote_marks.values())?,
    };
    let unpublished = commits_to_send(repo, &new_targets, &known_commits)?;
    check_complete(repo, &unpublished, &remote_marks)?;
    let mut uploads = resume_uploads(repo, remote, &url, client, &new_targets, &known_commits)?;
    known_commits.extend(ancestors(repo, uploads.iter().map(|(_, id)| id))?);
    let mut known_objects = HashSet::new();
    let known_targets: Vec<&ObjectId> = match &met {
        Some(met) => met.iter().collect(),
        None => remote_marks.values().collect(),
    };
    for target in known_targets
        .into_iter()
        .chain(uploads.iter().map(|(_, id)| id))
    {
        if repo.store().contains(target) {
            let tree = repo.read_commit(target)?.tree;
            collect_tree(repo, &tree, &mut known_objects)?;
        }
    }
    let finding = crate::trace::span("push: find commits");
    drop(asking);
    let commits = if uploads.is_empty() {
        unpublished
    } else {
        commits_to_send(repo, &new_targets, &known_commits)?
    };
    drop(finding);
    let finding = crate::trace::span("push: find objects");
    let parts = plan_parts(repo, &commits, &known_objects)?;
    drop(finding);
    // The host needs them before it accepts a push that refers to them.
    let large = super::large::large_files_in(repo, &commits, &known_objects)?;
    super::large::upload_for(repo, client, &large)?;
    let large: HashSet<ObjectId> = large.into_iter().map(|(id, _)| id).collect();

    // Reviews and timelines for every pushed commit, every bookmark target
    // even if already pushed, so a push can deliver just those, and ones
    // an earlier push couldn't deliver.
    let state = load_state(repo, remote, &url)?;
    let mut with_extras: Vec<(ObjectId, Commit)> = commits.clone();
    let mut listed: HashSet<ObjectId> = commits.iter().map(|(id, _)| *id).collect();
    let mut also: Vec<ObjectId> = new_targets.clone();
    // Left over from an earlier push, if still published; these need a
    // bookmark to push with, so a push that only deletes keeps them for
    // later. One no longer published was never delivered, and goes with
    // the push that sends it again.
    let carried = if new_targets.is_empty() {
        state.pending.clone()
    } else {
        Vec::new()
    };
    if !new_targets.is_empty() {
        also.extend(
            state
                .pending
                .iter()
                .filter_map(|hex| ObjectId::from_hex(hex))
                .filter(|id| known_commits.contains(id)),
        );
    }
    for id in also {
        if listed.insert(id) {
            with_extras.push((id, repo.read_commit(&id)?));
        }
    }
    let finding = crate::trace::span("push: find reviews and timelines");
    let extras = plan_extras(repo, &state, &with_extras)?;
    drop(finding);
    let reserve = header(&updates, &overwritten).to_string().len() as u64 + 4;
    // Asked for only now: the answer may be on its way from another
    // thread, which had the time it took to find what to send.
    let limits = client.info()?.limits;
    let plan = plan_packs(&parts, &extras.items, &limits, reserve)?;
    drop(planning);
    if !extras.items.is_empty() {
        // Before anything moves, so a crash after leaves them for the next
        // push.
        let mut hexes = carried.clone();
        hexes.extend(with_extras.iter().map(|(id, _)| id.to_hex()));
        update_state(repo, remote, &url, |state| state.pending = hexes)?;
    }

    let mut pushed = Pushed {
        overwritten: overwritten.clone(),
        redacted_after_upload: extras.redacted_after_upload.clone(),
        leftovers: extras.leftovers.clone(),
        ..Pushed::default()
    };
    let parts_of = |group: &[usize]| group.iter().map(|index| &parts[*index]).collect::<Vec<_>>();
    let extras_of = |group: &[usize]| {
        group
            .iter()
            .map(|index| &extras.items[*index])
            .collect::<Vec<_>>()
    };

    let sent = (|| -> Result<BTreeMap<String, ObjectId>> {
        let run = random_name();
        for (number, group) in plan.uploads.iter().enumerate() {
            let held: Vec<(String, ObjectId)> = tips(&parts, group)
                .into_iter()
                .enumerate()
                .map(|(tip, id)| (format!("{UPLOAD_PREFIX}{run}/{number}-{tip}"), id))
                .collect();
            // Remembered before sending, so an interrupted push can resume
            // from them or delete them.
            update_state(repo, remote, &url, |state| {
                for (name, id) in &held {
                    state.uploads.insert(name.clone(), id.to_hex());
                }
            })?;
            let part_updates: Vec<Update> = held
                .iter()
                .map(|(name, id)| (name.clone(), None, Some(*id)))
                .collect();
            let (objects, ..) = retry_for_large(repo, client, &large, || {
                send_pack(
                    repo,
                    remote,
                    client,
                    &limits,
                    (&part_updates, &[]),
                    &parts_of(group),
                    &[],
                )
            })?;
            // Only uploads the host confirmed are deleted on failure: a
            // delete naming one it never made would be refused whole.
            uploads.extend(held);
            pushed.objects += objects;
        }
        let (objects, reviews, segments, answered) = retry_for_large(repo, client, &large, || {
            send_pack(
                repo,
                remote,
                client,
                &limits,
                (&updates, &overwritten),
                &parts_of(&plan.last),
                &extras_of(&plan.with_last),
            )
        })?;
        pushed.objects += objects;
        pushed.reviews += reviews;
        pushed.segments += segments;
        Ok(answered)
    })();
    let answered = match sent {
        Ok(answered) => answered,
        Err(err) => {
            // A host that refused what was sent won't take it on a retry,
            // so its uploads go now rather than staying published. Other
            // failures, such as the network or a bookmark that moved, keep
            // them, and the next push resumes from them.
            let refused = matches!(
                &err,
                Error::Host { code, .. } if matches!(
                    code.as_str(),
                    "bad_pack" | "too_large" | "forbidden" | "protected_bookmark" | "missing_objects"
                )
            );
            if refused {
                delete_uploads(repo, remote, &url, client, &uploads);
            }
            return Err(err);
        }
    };

    // Only bookmarks on stored commits are recorded, so a host can't leave
    // the repository pointing at something it can't read.
    let after: BTreeMap<String, ObjectId> = answered
        .into_iter()
        .filter(|(name, _)| !name.starts_with(UPLOAD_PREFIX))
        .filter(|(_, target)| matches!(repo.store().kind(target), Ok(ObjectKind::Commit)))
        .collect();
    super::remote::check_unchanged(repo, remote, &client.base.url)?;
    let recording = crate::trace::span("push: record");
    repo.transact_relocking(format!("push to {remote}"), None, |view| {
        if after.is_empty() {
            view.remote_bookmarks.remove(remote);
        } else {
            view.remote_bookmarks
                .insert(remote.to_owned(), after.clone());
        }
        Ok(())
    })?;
    // The real bookmarks hold everything now. Deleted in a push of their
    // own: deleting them with the real update could leave the host
    // checking objects they no longer publish.
    drop(recording);
    delete_uploads(repo, remote, &url, client, &uploads);

    if !plan.later.is_empty() {
        let unmoved: Vec<Update> = updates
            .iter()
            .filter_map(|(name, _, new)| new.map(|new| (name.clone(), Some(new), Some(new))))
            .collect();
        for group in &plan.later {
            let (_, reviews, segments, _) = send_pack(
                repo,
                remote,
                client,
                &limits,
                (&unmoved, &[]),
                &[],
                &extras_of(group),
            )
            .map_err(|err| {
                Error::Sync(format!(
                    "the bookmarks moved, but sending their reviews and timelines failed, \
                     and the next push sends them: {err}"
                ))
            })?;
            pushed.reviews += reviews;
            pushed.segments += segments;
        }
    }
    update_state(repo, remote, &url, |state| state.pending = carried)?;
    // Only now, with the reviews on the host, which deletes a timeline only
    // once it has the change's review.
    let deleting = crate::trace::span("push: delete reviewed timelines");
    delete_reviewed_timelines(repo, remote, client, &extras.reviewed, &mut pushed)?;
    drop(deleting);
    drop(lock);
    pushed.updates = updates;
    Ok(pushed)
}

/// Asks the host to delete the timelines of the reviewed `changes`, except
/// ones it already deleted. A refusal or failure leaves the timeline there,
/// for the next push to ask again. The local timelines stay.
fn delete_reviewed_timelines(
    repo: &Repo,
    remote: &str,
    client: &Client,
    changes: &[ChangeId],
    pushed: &mut Pushed,
) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let url = &client.base.url;
    let state = load_state(repo, remote, url)?;
    let wanted: Vec<&ChangeId> = changes
        .iter()
        .filter(|change| !state.deleted.contains(&change.to_letters()))
        .collect();
    if !client.info()?.supports("timeline-deletion") {
        pushed.kept_timelines = wanted
            .iter()
            .filter(|change| state.uploaded.contains_key(&change.to_letters()))
            .count();
        return Ok(());
    }
    let mut deleted = Vec::new();
    for change in wanted {
        match client.delete_timeline(change) {
            Ok(()) => deleted.push(change.to_letters()),
            Err(err) => pushed.undeleted_timelines.push((*change, err.to_string())),
        }
    }
    pushed.deleted_timelines = deleted.len();
    update_state(repo, remote, url, |state| state.deleted.extend(deleted))
}

/// A push header for `updates`, asking the host to force the ones in
/// `overwritten`.
fn header(updates: &[Update], overwritten: &[(String, ObjectId)]) -> serde_json::Value {
    let update = |(name, old, new): &Update| {
        let mut update = json!({
            "name": name,
            "old": old.map(|id| id.to_hex()),
            "new": new.map(|id| id.to_hex()),
        });
        if overwritten.iter().any(|(forced, _)| forced == name) {
            update["force"] = json!(true);
        }
        update
    };
    json!({"bookmarks": updates.iter().map(update).collect::<Vec<_>>()})
}

/// The upload bookmarks interrupted pushes left on `remote`, as recorded.
pub fn leftover_uploads(repo: &Repo, remote: &str, url: &str) -> Result<Vec<String>> {
    let _lock = lock_state(repo, remote)?;
    Ok(load_state(repo, remote, url)?.uploads.into_keys().collect())
}

/// Deletes the upload bookmarks interrupted pushes left on `remote`, each
/// only where it was made. Returns how many are still recorded.
pub fn clean_uploads(repo: &Repo, remote: &str, client: &Client) -> Result<usize> {
    let _lock = lock_state(repo, remote)?;
    let url = &client.base.url;
    resume_uploads(repo, remote, url, client, &[], &HashSet::new())?;
    Ok(load_state(repo, remote, url)?.uploads.len())
}

/// The upload bookmarks an interrupted split push left that this push can
/// build on: ones the host still shows at the recorded commit, which is
/// one this push would send. The rest are deleted from the host, or
/// forgotten if it no longer shows them there.
fn resume_uploads(
    repo: &Repo,
    remote: &str,
    url: &str,
    client: &Client,
    targets: &[ObjectId],
    known: &HashSet<ObjectId>,
) -> Result<Vec<(String, ObjectId)>> {
    let state = load_state(repo, remote, url)?;
    if state.uploads.is_empty() {
        return Ok(Vec::new());
    }
    let on_host = client.bookmarks()?;
    let wanted: HashSet<ObjectId> = commits_to_send(repo, targets, known)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let mut reuse = Vec::new();
    let mut stale = Vec::new();
    let mut gone = Vec::new();
    for (name, hex) in &state.uploads {
        let recorded = ObjectId::from_hex(hex);
        let shown = on_host.get(name).copied();
        match recorded {
            Some(id) if name.starts_with(UPLOAD_PREFIX) && shown == Some(id) => {
                if wanted.contains(&id) {
                    reuse.push((name.clone(), id));
                } else {
                    stale.push((name.clone(), id));
                }
            }
            // Deleted already, moved by someone else, or not ours: never
            // touched.
            _ => gone.push(name.clone()),
        }
    }
    update_state(repo, remote, url, |state| {
        for name in &gone {
            state.uploads.remove(name);
        }
    })?;
    delete_uploads(repo, remote, url, client, &stale);
    Ok(reuse)
}

/// Deletes upload bookmarks from the host, each only if it still points at
/// the commit it was made for, and forgets the ones deleted. Best effort:
/// any left are deleted by a later push.
fn delete_uploads(
    repo: &Repo,
    remote: &str,
    url: &str,
    client: &Client,
    uploads: &[(String, ObjectId)],
) {
    for chunk in uploads.chunks(MAX_UPDATES) {
        let deletes: Vec<Update> = chunk
            .iter()
            .map(|(name, id)| (name.clone(), Some(*id), None))
            .collect();
        let empty = || -> Result<Box<dyn Read + Send>> {
            let pack = PackWriter::new(Vec::new())
                .and_then(PackWriter::finish)
                .map_err(|err| Error::Sync(format!("writing the push pack: {err}")))?;
            Ok(Box::new(io::Cursor::new(pack)))
        };
        if client.push(&header(&deletes, &[]), &empty, 0).is_ok() {
            let _ = update_state(repo, remote, url, |state| {
                for (name, _) in chunk {
                    state.uploads.remove(name);
                }
            });
        }
    }
}

/// Writes and sends one push: `updates`, some of them `overwritten`, with
/// the objects of `parts` and the reviews and segments in `extras`. Segments are recorded as possibly
/// sent before, and as uploaded once the host shows every update where it
/// was sent. Returns the counts of objects, reviews, and segments sent, and
/// the host's bookmarks.
fn send_pack(
    repo: &Repo,
    remote: &str,
    client: &Client,
    limits: &Limits,
    (updates, overwritten): (&[Update], &[(String, ObjectId)]),
    parts: &[&Part],
    extras: &[&Extra],
) -> Result<(usize, usize, usize, BTreeMap<String, ObjectId>)> {
    let url = &client.base.url;
    let header = header(updates, overwritten);
    let path = repo.repo_dir().join(format!("push-{}.pack", random_name()));
    let result = (|| {
        let io = |err: io::Error| Error::Sync(format!("writing the push pack: {err}"));
        let writing = crate::trace::span("push: write pack");
        let mut writer = PackWriter::new(create_pack_file(&path)?).map_err(io)?;
        let objects = write_objects(repo, &mut writer, parts)?;
        let (mut reviews, mut segments) = (0, 0);
        for extra in extras {
            match extra {
                Extra::Review(file) => {
                    writer.review(file).map_err(io)?;
                    reviews += 1;
                }
                Extra::Segment { change, events, .. } if !events.is_empty() => {
                    writer.timeline(change, events).map_err(io)?;
                    segments += 1;
                }
                Extra::Segment { .. } => {}
            }
        }
        writer.finish().map_err(io)?.sync_all().map_err(io)?;
        drop(writing);
        let size = fs::metadata(&path)
            .map_err(io_error("reading the push pack"))?
            .len()
            + header.to_string().len() as u64
            + 4;
        if size > limits.max_push_bytes {
            return Err(Error::Sync(format!(
                "a part of this push came to {size} bytes, more than the host accepts ({})",
                limits.max_push_bytes
            )));
        }

        // Before sending: if the answer is lost, the next push knows these
        // events may already be on the host.
        let totals: Vec<(String, u64, bool)> = extras
            .iter()
            .filter_map(|extra| match extra {
                Extra::Segment {
                    change,
                    events,
                    total,
                } => Some((change.to_letters(), *total, !events.is_empty())),
                Extra::Review(_) => None,
            })
            .collect();
        update_state(repo, remote, url, |state| {
            for (letters, total, _) in &totals {
                state.attempted.insert(letters.clone(), *total);
            }
        })?;
        let open = || -> Result<Box<dyn Read + Send>> {
            let file = File::open(&path).map_err(io_error("reading the push pack"))?;
            Ok(Box::new(file))
        };
        let sending = crate::trace::span("push: send and wait for the host");
        let pack_bytes = fs::metadata(&path)
            .map_err(io_error("reading the push pack"))?
            .len();
        let answered = client.push(&header, &open, pack_bytes)?;
        drop(sending);
        for (name, _, new) in updates {
            if answered.get(name) != new.as_ref() {
                return Err(Error::Sync(format!(
                    "the host's answer doesn't show {name} where it was pushed; fetch to see what it has"
                )));
            }
        }
        update_state(repo, remote, url, |state| {
            for (letters, total, sent) in &totals {
                state.attempted.remove(letters);
                if *total > 0 {
                    state.uploaded.insert(letters.clone(), *total);
                }
                // Events uploaded after the host deleted the timeline, for
                // a change edited after its review, are deleted in turn
                // once it's reviewed again.
                if *sent {
                    state.deleted.remove(letters);
                }
            }
        })?;
        Ok((objects, reviews, segments, answered))
    })();
    let _ = fs::remove_file(&path);
    result
}

/// One commit to send: the objects it adds, in the order they go, and
/// their size in the store, which is at least their size in a pack.
struct Part {
    id: ObjectId,
    parents: Vec<ObjectId>,
    objects: Vec<PartObject>,
    size: u64,
}

/// An object a commit adds, and what orders it in a pack: the path it was
/// first found at, and for a tree, how many levels of trees it holds.
struct PartObject {
    id: ObjectId,
    kind: ObjectKind,
    path: Vec<u8>,
    height: u16,
}

/// The objects each commit adds, parents first: blobs and trees before the
/// trees holding them, then the commit, skipping what the remote has or an
/// earlier commit sends.
fn plan_parts(
    repo: &Repo,
    commits: &[(ObjectId, Commit)],
    known: &HashSet<ObjectId>,
) -> Result<Vec<Part>> {
    let mut sent: butter_store::IdSet = known.iter().copied().collect();
    // Heights of the trees being sent; one the remote has holds nothing
    // that must come first.
    let mut heights: butter_store::IdMap<u16> = butter_store::IdMap::default();
    let mut parts = Vec::new();
    for (id, commit) in commits {
        let mut objects = Vec::new();
        // A tree is visited twice: to queue what it holds, then, once those
        // are placed, to place it after them.
        let mut stack: Vec<(ObjectId, Vec<u8>, bool)> = vec![(commit.tree, Vec::new(), false)];
        while let Some((tree_id, path, expanded)) = stack.pop() {
            if sent.contains(&tree_id) {
                continue;
            }
            let body = repo.store().read_encoded(&tree_id, ObjectKind::Tree)?;
            let corrupt = |err: butter_store::DecodeError| {
                Error::Damaged(format!("tree {tree_id} can't be read: {err}"))
            };
            if expanded {
                let mut height = 0u16;
                Tree::each_entry(&body, |kind, _, entry, _| {
                    if kind == EntryKind::Tree
                        && let Some(below) = heights.get(&entry)
                    {
                        height = height.max(below.saturating_add(1));
                    }
                })
                .map_err(corrupt)?;
                heights.insert(tree_id, height);
                objects.push(PartObject {
                    id: tree_id,
                    kind: ObjectKind::Tree,
                    path,
                    height,
                });
                sent.insert(tree_id);
                continue;
            }
            let mut below: Vec<(ObjectId, Vec<u8>)> = Vec::new();
            Tree::each_entry(&body, |kind, name, entry, _| {
                let entry_path = || {
                    let mut entry_path = Vec::with_capacity(path.len() + name.len() + 1);
                    entry_path.extend_from_slice(&path);
                    entry_path.push(b'/');
                    entry_path.extend_from_slice(name);
                    entry_path
                };
                if kind == EntryKind::Tree {
                    if !sent.contains(&entry) {
                        below.push((entry, entry_path()));
                    }
                } else if kind.is_large() {
                    // Uploaded apart, before the push.
                } else if sent.insert(entry) {
                    objects.push(PartObject {
                        id: entry,
                        kind: ObjectKind::Blob,
                        path: entry_path(),
                        height: 0,
                    });
                }
            })
            .map_err(corrupt)?;
            stack.push((tree_id, path, true));
            stack.extend(below.into_iter().map(|(id, path)| (id, path, false)));
        }
        objects.push(PartObject {
            id: *id,
            kind: ObjectKind::Commit,
            path: Vec::new(),
            height: 0,
        });
        sent.insert(*id);
        let mut size = 0;
        for object in &objects {
            size += repo.store().stored_size(&object.id)?;
        }
        parts.push(Part {
            id: *id,
            parents: commit.parents.clone(),
            objects,
            size,
        });
    }
    Ok(parts)
}

/// A review or timeline segment to send, and the upload state it advances.
enum Extra {
    Review(String),
    /// A change's events not yet uploaded, possibly none, and the length of
    /// its local timeline, which the host has once this is sent.
    Segment {
        change: ChangeId,
        events: Vec<Event>,
        total: u64,
    },
}

impl Extra {
    /// At least the bytes it takes in a pack, uncompressed.
    fn size(&self) -> u64 {
        match self {
            Extra::Review(file) => file.len() as u64 + 16,
            Extra::Segment { events, .. } => {
                let bodies: usize = events.iter().map(|event| event.encode().len() + 10).sum();
                bodies as u64 + 48
            }
        }
    }
}

struct Extras {
    items: Vec<Extra>,
    redacted_after_upload: Vec<(ChangeId, u64)>,
    leftovers: Vec<(ChangeId, crate::removal::Leftover)>,
    /// Changes whose pushed commit has a trusted review, whose timelines
    /// aren't uploaded but deleted from the host.
    reviewed: Vec<ChangeId>,
}

/// What one change adds to a push besides objects.
#[derive(Default)]
struct ChangeExtras {
    segment: Option<Extra>,
    redacted_after_upload: Vec<(ChangeId, u64)>,
    leftovers: Vec<(ChangeId, crate::removal::Leftover)>,
}

fn change_extras(
    repo: &Repo,
    state: &SyncState,
    commit: &Commit,
    reviewed: bool,
) -> Result<ChangeExtras> {
    // A reviewed timeline isn't uploaded: the host deletes it.
    if reviewed {
        return Ok(ChangeExtras::default());
    }
    let change = commit.change_id;
    let letters = change.to_letters();
    let start = state.uploaded.get(&letters).copied().unwrap_or(0);
    let attempted = state.attempted.get(&letters).copied().unwrap_or(0);
    let (events, total, late) = segment(repo, &change, start, attempted)?;
    let done = state
        .host_redacted
        .get(&letters)
        .cloned()
        .unwrap_or_default();
    let redacted_after_upload = late
        .into_iter()
        .filter(|event| !done.contains(event))
        .map(|event| (change, event))
        .collect();
    // Its edits may have left files with secrets, which only the local
    // timeline can name for `butter remove-file`. Ones in events uploaded
    // before were warned about then.
    let local = timeline::events(repo, &change)?;
    let scan = crate::removal::scan_leftovers(repo, &local, &commit.tree)?;
    let leftovers = scan
        .leftovers
        .into_iter()
        .filter(|leftover| leftover.event >= start)
        .map(|leftover| (change, leftover))
        .collect();
    let segment = (!events.is_empty() || total > start).then_some(Extra::Segment {
        change,
        events,
        total,
    });
    Ok(ChangeExtras {
        segment,
        redacted_after_upload,
        leftovers,
    })
}

/// The reviews of `commits` and the timeline segments of their changes.
fn plan_extras(repo: &Repo, state: &SyncState, commits: &[(ObjectId, Commit)]) -> Result<Extras> {
    let mut items = Vec::new();
    let mut seen_reviews = HashSet::new();
    let mut reviewed_commits = HashSet::new();
    for (id, commit) in commits {
        for file in review::files(repo, commit)? {
            reviewed_commits.insert(*id);
            if seen_reviews.insert(file.clone()) {
                items.push(Extra::Review(file));
            }
        }
    }
    // The first commit of each change, in order, and whether it's reviewed.
    let mut reviewed = Vec::new();
    let mut firsts: Vec<(&Commit, bool)> = Vec::new();
    let mut seen_changes = HashSet::new();
    for (id, commit) in commits {
        if seen_changes.insert(commit.change_id) {
            let is_reviewed = reviewed_commits.contains(id);
            if is_reviewed {
                reviewed.push(commit.change_id);
            }
            firsts.push((commit, is_reviewed));
        }
    }
    // Reading and scanning a timeline takes a third of a millisecond, and a
    // push of many changes has one each, so several threads share them.
    let threads = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(firsts.len().div_ceil(16).max(1));
    let per_thread = firsts.len().div_ceil(threads).max(1);
    let planned: Vec<Result<Vec<ChangeExtras>>> = std::thread::scope(|scope| {
        let workers: Vec<_> = firsts
            .chunks(per_thread)
            .map(|group| {
                scope.spawn(move || {
                    group
                        .iter()
                        .map(|(commit, reviewed)| change_extras(repo, state, commit, *reviewed))
                        .collect::<Result<Vec<_>>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("planning a change doesn't panic"))
            .collect()
    });
    let mut redacted_after_upload = Vec::new();
    let mut leftovers = Vec::new();
    for group in planned {
        for found in group? {
            redacted_after_upload.extend(found.redacted_after_upload);
            leftovers.extend(found.leftovers);
            items.extend(found.segment);
        }
    }
    Ok(Extras {
        items,
        redacted_after_upload,
        leftovers,
        reviewed,
    })
}

/// Which parts and extras go in which push, by index.
#[derive(Debug, PartialEq)]
struct Plan {
    /// Earlier parts, each held by upload bookmarks.
    uploads: Vec<Vec<usize>>,
    /// The parts that go with the real update.
    last: Vec<usize>,
    /// The extras that fit with them.
    with_last: Vec<usize>,
    /// Extras sent after, in pushes that don't move bookmarks.
    later: Vec<Vec<usize>>,
}

/// The most a bookmark update takes in a push header, for upload names.
const UPDATE_BYTES: u64 = 256;

/// Packs parts and extras into pushes that each fit the host's limits, in
/// order, so every push's commits have their parents in it or in earlier
/// pushes. Leaves a tenth of the host's size limit as a margin, and
/// `reserve` bytes for the real update's header in every push. Refuses up
/// front, before anything is sent, if a single commit or segment can't fit.
fn plan_packs(parts: &[Part], extras: &[Extra], limits: &Limits, reserve: u64) -> Result<Plan> {
    let budget = (limits.max_push_bytes / 10 * 9).saturating_sub(reserve + UPDATE_BYTES);
    let max_objects = limits.max_pack_objects.max(1);
    for part in parts {
        if part.size > budget {
            return Err(Error::Sync(format!(
                "commit {} alone adds {} bytes, more than fits in one push to this host \
                 ({budget} bytes, leaving a margin under its limit)",
                part.id.to_hex(),
                part.size
            )));
        }
        if part.objects.len() as u64 > max_objects {
            return Err(Error::Sync(format!(
                "commit {} alone adds {} objects, more than the host accepts in one push ({max_objects})",
                part.id.to_hex(),
                part.objects.len()
            )));
        }
    }
    let sizes: Vec<u64> = extras.iter().map(Extra::size).collect();
    if let Some(size) = sizes.iter().find(|size| **size > budget) {
        return Err(Error::Sync(format!(
            "a review or timeline of {size} bytes is more than fits in one push to this host ({budget} bytes)"
        )));
    }

    // Objects, cut where a push would exceed the size budget with its
    // header, or the object limit, or need more bookmarks than one push
    // can make.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut tips: HashSet<ObjectId> = HashSet::new();
    let (mut size, mut objects) = (0, 0);
    for (index, part) in parts.iter().enumerate() {
        let joined = part
            .parents
            .iter()
            .filter(|parent| tips.contains(*parent))
            .count();
        let tips_after = (tips.len() - joined + 1) as u64;
        let full = size + part.size + tips_after * UPDATE_BYTES > budget
            || objects + part.objects.len() as u64 > max_objects
            || tips_after > MAX_UPDATES as u64;
        if full && !current.is_empty() {
            groups.push(std::mem::take(&mut current));
            tips.clear();
            (size, objects) = (0, 0);
        }
        for parent in &part.parents {
            tips.remove(parent);
        }
        tips.insert(part.id);
        current.push(index);
        size += part.size;
        objects += part.objects.len() as u64;
    }
    let last = current;

    // Extras fill the last push, then pushes of their own.
    let mut with_last = Vec::new();
    let mut later: Vec<Vec<usize>> = Vec::new();
    let mut segments = 0;
    for (index, extra) in extras.iter().enumerate() {
        let is_segment = matches!(extra, Extra::Segment { .. });
        if size + sizes[index] > budget || is_segment && segments == MAX_SEGMENTS {
            later.push(Vec::new());
            (size, segments) = (0, 0);
        }
        later.last_mut().unwrap_or(&mut with_last).push(index);
        size += sizes[index];
        segments += usize::from(is_segment);
    }
    Ok(Plan {
        uploads: groups,
        last,
        with_last,
        later,
    })
}

/// The commits in `group` that no other commit in it has as a parent: the
/// ones a bookmark must point at to publish the whole group.
fn tips(parts: &[Part], group: &[usize]) -> Vec<ObjectId> {
    let parents: HashSet<ObjectId> = group
        .iter()
        .flat_map(|index| parts[*index].parents.iter().copied())
        .collect();
    group
        .iter()
        .map(|index| parts[*index].id)
        .filter(|id| !parents.contains(id))
        .collect()
}

/// Writes the objects of `parts`, in order.
/// How many objects are read at once, to be written in order.
const WRITE_BATCH: usize = 4096;

/// Writes the parts' objects in an order that compresses well and keeps
/// every object after what it refers to: blobs by path, so a file's
/// versions sit together, newest first; then trees from the leaves up, by
/// path; then commits, parents first.
fn write_objects(repo: &Repo, writer: &mut PackWriter<File>, parts: &[&Part]) -> Result<usize> {
    let io = |err: io::Error| Error::Sync(format!("writing the push pack: {err}"));
    let all = || {
        parts
            .iter()
            .flat_map(|part| part.objects.iter())
            .enumerate()
    };
    let mut blobs: Vec<(usize, &PartObject)> = all()
        .filter(|(_, object)| object.kind == ObjectKind::Blob)
        .collect();
    blobs.sort_by(|(a_order, a), (b_order, b)| a.path.cmp(&b.path).then(b_order.cmp(a_order)));
    let mut trees: Vec<(usize, &PartObject)> = all()
        .filter(|(_, object)| object.kind == ObjectKind::Tree)
        .collect();
    trees.sort_by(|(a_order, a), (b_order, b)| {
        a.height
            .cmp(&b.height)
            .then(a.path.cmp(&b.path))
            .then(b_order.cmp(a_order))
    });
    let commits = all().filter(|(_, object)| object.kind == ObjectKind::Commit);
    let ordered: Vec<&PartObject> = blobs
        .into_iter()
        .chain(trees)
        .chain(commits)
        .map(|(_, object)| object)
        .collect();
    for batch in ordered.chunks(WRITE_BATCH) {
        let bodies: Vec<Vec<u8>> = batch
            .par_iter()
            .map(|object| Ok(repo.store().read_encoded(&object.id, object.kind)?))
            .collect::<Result<_>>()?;
        for (object, body) in batch.iter().zip(&bodies) {
            writer.object(object.kind, body).map_err(io)?;
        }
    }
    Ok(ordered.len())
}

/// Creates a push pack file only you can read.
fn create_pack_file(path: &Path) -> Result<File> {
    crate::sys::with_mode(fs::OpenOptions::new().write(true).create_new(true), 0o600)
        .open(path)
        .map_err(io_error(format!("writing {}", path.display())))
}

/// Removes push packs a crash left behind: ones over a day old, so a push
/// running in another workspace keeps its own.
fn remove_stale_packs(repo: &Repo) {
    let Ok(entries) = fs::read_dir(repo.repo_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > std::time::Duration::from_secs(24 * 3600));
        if name.starts_with("push-") && name.ends_with(".pack") && old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Every commit reachable from `starts`, including them.
pub(crate) fn ancestors<'a>(
    repo: &Repo,
    starts: impl Iterator<Item = &'a ObjectId>,
) -> Result<HashSet<ObjectId>> {
    let mut seen = HashSet::new();
    let mut pending: Vec<ObjectId> = starts.copied().collect();
    while let Some(id) = pending.pop() {
        if id == ObjectId::ROOT || !repo.store().contains(&id) || !seen.insert(id) {
            continue;
        }
        pending.extend(repo.read_commit(&id)?.parents);
    }
    Ok(seen)
}

/// The most commits [`where_history_meets`] reads before giving up.
const MEETING_LIMIT: usize = 20_000;

/// The remote's bookmarks that the history of `targets` runs into: where
/// every path back from them ends, if each ends at one. Those commits are
/// then all a push needs to know of what the remote has, which saves
/// reading every commit behind every bookmark. `None` if a path reaches
/// the root, as in a first push, or the history is very long; the caller
/// then reads it all. A commit behind one of the remote's other bookmarks
/// may be sent again this way, which a host takes.
fn where_history_meets(
    repo: &Repo,
    targets: &[ObjectId],
    remote_marks: &BTreeMap<String, ObjectId>,
) -> Result<Option<HashSet<ObjectId>>> {
    let published: HashSet<ObjectId> = remote_marks.values().copied().collect();
    let mut met = HashSet::new();
    let mut seen = HashSet::new();
    let mut pending: Vec<ObjectId> = targets.to_vec();
    while let Some(id) = pending.pop() {
        if id == ObjectId::ROOT {
            return Ok(None);
        }
        if published.contains(&id) {
            met.insert(id);
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        if seen.len() > MEETING_LIMIT {
            return Ok(None);
        }
        pending.extend(repo.read_commit(&id)?.parents);
    }
    Ok(Some(met))
}

/// Every tree and blob in `tree`, added to `seen`.
fn collect_tree(repo: &Repo, tree: &ObjectId, seen: &mut HashSet<ObjectId>) -> Result<()> {
    let mut pending = vec![*tree];
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let tree: Tree = repo.store().read(&id)?;
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                pending.push(entry.id);
            } else {
                seen.insert(entry.id);
            }
        }
    }
    Ok(())
}

/// The commits to send, parents before children: those reachable from
/// `targets` that the remote doesn't have.
fn commits_to_send(
    repo: &Repo,
    targets: &[ObjectId],
    known: &HashSet<ObjectId>,
) -> Result<Vec<(ObjectId, Commit)>> {
    let mut order = Vec::new();
    let mut done = HashSet::new();
    // An iterative post-order walk: a commit is emitted after its parents.
    let mut stack: Vec<(ObjectId, bool)> = targets.iter().map(|id| (*id, false)).collect();
    while let Some((id, expanded)) = stack.pop() {
        if id == ObjectId::ROOT || known.contains(&id) || done.contains(&id) {
            continue;
        }
        let commit = repo.read_commit(&id)?;
        if expanded {
            done.insert(id);
            order.push((id, commit));
        } else {
            stack.push((id, true));
            stack.extend(commit.parents.iter().map(|parent| (*parent, false)));
        }
    }
    Ok(order)
}

/// The bookmarks `updates` moves to a commit that doesn't descend from
/// where the remote has them, with the commit each is on there. `met` is
/// what [`where_history_meets`] found, which saves reading the history.
fn overwritten_by(
    repo: &Repo,
    updates: &[Update],
    met: Option<&HashSet<ObjectId>>,
) -> Result<Vec<(String, ObjectId)>> {
    let mut overwritten = Vec::new();
    for (name, old, new) in updates {
        let (Some(old), Some(new)) = (old, new) else {
            continue;
        };
        // With several targets, what's met may be behind another one.
        let descends = updates.len() == 1 && met.is_some_and(|met| met.contains(old));
        if !descends && !is_ancestor(repo, old, new)? {
            overwritten.push((name.clone(), *old));
        }
    }
    Ok(overwritten)
}

/// The most commits [`check_complete`] lists.
const MAX_LISTED: usize = 10;

/// Refuses a push of `commits` if any has no changes or no description.
/// Ones the remote already published are let through, since work built on
/// them couldn't be pushed otherwise.
fn check_complete(
    repo: &Repo,
    commits: &[(ObjectId, Commit)],
    remote_marks: &BTreeMap<String, ObjectId>,
) -> Result<()> {
    let mut incomplete = Vec::new();
    for (id, commit) in commits {
        let unchanged = has_no_changes(repo, commit)?;
        let undescribed = commit.description.trim().is_empty();
        let problem = match (unchanged, undescribed) {
            (true, true) => "no changes and no description",
            (true, false) => "no changes",
            (false, true) => "no description",
            (false, false) => continue,
        };
        incomplete.push((id, commit, problem));
    }
    if incomplete.is_empty() {
        return Ok(());
    }
    // `commits` may include ones behind the remote's other bookmarks, as
    // `where_history_meets` says.
    let published = ancestors(repo, remote_marks.values())?;
    incomplete.retain(|(id, ..)| !published.contains(id));
    if incomplete.is_empty() {
        return Ok(());
    }

    let mut lines: Vec<String> = incomplete
        .iter()
        .take(MAX_LISTED)
        .map(|(id, commit, problem)| {
            let change = commit.change_id.to_letters();
            format!("  {} {}: {problem}", &change[..8], &id.to_hex()[..8])
        })
        .collect();
    if incomplete.len() > MAX_LISTED {
        lines.push(format!("  and {} more", incomplete.len() - MAX_LISTED));
    }
    Err(Error::IncompleteCommits(lines.join("\n")))
}

/// Whether a commit has the same files as its only parent. A merge joins
/// histories, so it's never without changes.
fn has_no_changes(repo: &Repo, commit: &Commit) -> Result<bool> {
    match commit.parents.as_slice() {
        [parent] => Ok(repo.read_commit(parent)?.tree == commit.tree),
        _ => Ok(false),
    }
}

/// The events of `change`'s timeline from `start` on, redacted for upload:
/// every finding replaced, except ones a reviewer unredacted, and no
/// findings left. Redaction and unredaction events point within the
/// segment; ones pointing at events uploaded earlier are left out and
/// returned as the third value, since the host needs its own redaction for
/// those. Also returns the timeline's length.
fn segment(
    repo: &Repo,
    change: &ChangeId,
    start: u64,
    attempted: u64,
) -> Result<(Vec<Event>, u64, Vec<u64>)> {
    let events = timeline::events(repo, change)?;
    let total = events.len() as u64;
    if start >= total {
        return Ok((Vec::new(), total, Vec::new()));
    }
    let marks = redaction::marks(repo, change, &events)?;
    let target_of = |event: &Event| match event.kind {
        EventKind::Redaction { event, .. } | EventKind::Unredaction { event, .. } => Some(event),
        _ => None,
    };
    // Markers aimed at events uploaded earlier stay behind; every other
    // event from `start` on goes, at a new position.
    let mut late = Vec::new();
    let mut positions = BTreeMap::new();
    for (index, event) in events.iter().enumerate().skip(start as usize) {
        match target_of(event) {
            Some(target) if target < start => {
                if matches!(event.kind, EventKind::Redaction { .. }) {
                    late.push(target);
                }
            }
            Some(target) => {
                // A push whose answer was lost may have delivered the
                // target already, unredacted.
                if target < attempted && matches!(event.kind, EventKind::Redaction { .. }) {
                    late.push(target);
                }
                positions.insert(index as u64, positions.len() as u64);
            }
            None => {
                positions.insert(index as u64, positions.len() as u64);
            }
        }
    }
    let mut segment = Vec::new();
    for &index in positions.keys() {
        let event = &events[index as usize];
        let unredacted: Vec<(String, String)> = marks
            .unredacted
            .get(&index)
            .into_iter()
            .flatten()
            .map(|(rule, hash, _)| (rule.clone(), hash.clone()))
            .collect();
        let (mut shown, _) = timeline::redact(repo.scanner(), event, &unredacted);
        if let EventKind::Redaction { event: target, .. }
        | EventKind::Unredaction { event: target, .. } = &mut shown.kind
        {
            match positions.get(target) {
                Some(position) => *target = *position,
                // It points at another marker or outside the timeline.
                None => continue,
            }
        }
        segment.push(shown);
    }
    Ok((segment, total, late))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(max_push_bytes: u64) -> Limits {
        Limits {
            max_object_bytes: 1 << 20,
            max_push_bytes,
            max_pack_objects: 10_000_000,
            max_timeline_bytes: 1 << 20,
            max_large_bytes: None,
        }
    }

    /// `count` one-object commits, each the child of the one before if
    /// `linear`.
    fn commits(count: u8, linear: bool) -> Vec<Part> {
        let id = |n: u32| ObjectId::from_bytes(*blake3::hash(&n.to_be_bytes()).as_bytes());
        (0..u32::from(count) * 10)
            .map(|n| Part {
                id: id(n),
                parents: if linear && n > 0 {
                    vec![id(n - 1)]
                } else {
                    Vec::new()
                },
                objects: vec![PartObject {
                    id: id(n),
                    kind: ObjectKind::Commit,
                    path: Vec::new(),
                    height: 0,
                }],
                size: 1,
            })
            .collect()
    }

    #[test]
    fn upload_parts_are_cut_by_how_many_bookmarks_they_need_not_by_commits() {
        // 1,500 commits in a line need one bookmark: no split.
        let plan = plan_packs(&commits(150, true), &[], &limits(1 << 30), 100).unwrap();
        assert!(plan.uploads.is_empty());
        assert_eq!(plan.last.len(), 1500);
        // 1,500 unrelated commits need a bookmark each: 1,000 at most.
        let plan = plan_packs(&commits(150, false), &[], &limits(1 << 30), 100).unwrap();
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].len(), MAX_UPDATES);
        assert_eq!(plan.last.len(), 500);
    }
}
