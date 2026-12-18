//! Sending and getting large files' contents, for hosts with the
//! `large-files` feature. Packs never carry them: a push uploads the ones a
//! host lacks first, and a checkout downloads the ones it needs.

use std::collections::HashSet;
use std::io::Read;

use butter_store::{Commit, EntryKind, ObjectId, Tree};

use super::client::Client;
use super::fetch::DEFAULT_MAX_FETCH_GIB;
use crate::error::{Error, Result};
use crate::repo::Repo;

/// The optional protocol feature this needs.
pub const FEATURE: &str = "large-files";

/// The most large files asked about at once.
const MAX_CHECK: usize = 1000;

/// The large files in `commits`' trees that aren't in `known`, what the
/// host already has published.
fn large_files_in(
    repo: &Repo,
    commits: &[(ObjectId, Commit)],
    known: &HashSet<ObjectId>,
) -> Result<Vec<ObjectId>> {
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut found = Vec::new();
    let mut pending: Vec<ObjectId> = commits.iter().map(|(_, commit)| commit.tree).collect();
    while let Some(id) = pending.pop() {
        if known.contains(&id) || !seen.insert(id) {
            continue;
        }
        let tree: Tree = repo.store().read(&id)?;
        for entry in tree.entries() {
            if entry.kind == EntryKind::Tree {
                pending.push(entry.id);
            } else if entry.kind.is_large() && !known.contains(&entry.id) && seen.insert(entry.id) {
                found.push(entry.id);
            }
        }
    }
    Ok(found)
}

/// Uploads the large files `commits` have that the host lacks, before a
/// push that refers to them. Returns how many it uploaded.
pub(crate) fn upload_for(
    repo: &Repo,
    client: &Client,
    commits: &[(ObjectId, Commit)],
    known: &HashSet<ObjectId>,
) -> Result<usize> {
    let large = large_files_in(repo, commits, known)?;
    if large.is_empty() {
        return Ok(0);
    }
    if !client.info()?.supports(FEATURE) {
        return Err(Error::Sync(
            "these commits have large files, which this host doesn't support".to_owned(),
        ));
    }
    let mut uploaded = 0;
    for batch in large.chunks(MAX_CHECK) {
        for id in client.large_missing(batch)? {
            if !repo.store().contains_large(&id) {
                return Err(Error::LargeFileMissing(id.to_hex()));
            }
            let open =
                || -> Result<Box<dyn Read + Send>> { Ok(Box::new(repo.store().open_large(&id)?)) };
            client.put_large(&id, &open)?;
            uploaded += 1;
        }
    }
    Ok(uploaded)
}

/// Downloads the large files `ids` from the host, checking each against its
/// ID. Returns how many bytes it downloaded.
pub fn download(repo: &Repo, client: &Client, ids: &[ObjectId]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    if !client.info()?.supports(FEATURE) {
        return Err(Error::Sync(
            "this host doesn't support large files".to_owned(),
        ));
    }
    let gib = repo
        .config()
        .sync
        .max_fetch_gib
        .unwrap_or(DEFAULT_MAX_FETCH_GIB);
    let mut budget = gib.saturating_mul(1 << 30);
    let mut downloaded = 0;
    for id in ids {
        if repo.store().contains_large(id) {
            continue;
        }
        let mut body = client.get_large(id)?.take(budget.saturating_add(1));
        let got = repo.store().write_large_from(&mut body)?;
        let read = body.limit();
        let size = budget.saturating_add(1) - read;
        if got != *id {
            let _ = repo.store().delete_large(&got);
            let why = if size > budget {
                format!("larger than {gib} GiB; raise `[sync] max_fetch_gib` if it really is")
            } else {
                "not the file asked for".to_owned()
            };
            return Err(Error::Sync(format!(
                "the host sent large file {} {why}",
                id.to_hex()
            )));
        }
        budget = budget.saturating_sub(size);
        downloaded += size;
    }
    Ok(downloaded)
}
