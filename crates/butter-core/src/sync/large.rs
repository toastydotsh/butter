//! Sending and getting large files' contents, for hosts with the
//! `large-files` feature. Packs never carry them: a push uploads the ones a
//! host lacks first, and a checkout downloads the ones it needs.

use std::collections::HashSet;
use std::io::Read;

use butter_store::{Commit, EntryKind, LargeMeta, ObjectId, Tree};

use super::client::Client;
use super::fetch::DEFAULT_MAX_FETCH_GIB;
use crate::error::{Error, Result};
use crate::large::LargeFile;
use crate::repo::Repo;

/// The optional protocol feature this needs.
pub const FEATURE: &str = "large-files";

/// The most large files asked about at once.
pub(crate) const MAX_CHECK: usize = 1000;

/// The large files in `commits`' trees that aren't in `known`, what the
/// host already has published.
pub(crate) fn large_files_in(
    repo: &Repo,
    commits: &[(ObjectId, Commit)],
    known: &HashSet<ObjectId>,
) -> Result<Vec<(ObjectId, LargeMeta)>> {
    let mut seen = butter_store::IdSet::default();
    let mut found = Vec::new();
    let mut pending: Vec<ObjectId> = commits.iter().map(|(_, commit)| commit.tree).collect();
    while let Some(id) = pending.pop() {
        if known.contains(&id) || !seen.insert(id) {
            continue;
        }
        // Read without building each tree: a push of a long history walks
        // every tree it sends.
        let body = repo
            .store()
            .read_encoded(&id, butter_store::object::ObjectKind::Tree)?;
        Tree::each_entry(&body, |kind, _, entry, large| {
            if kind == EntryKind::Tree {
                pending.push(entry);
            } else if let Some(meta) = large
                && !known.contains(&entry)
                && seen.insert(entry)
            {
                found.push((entry, meta));
            }
        })
        .map_err(|err| Error::Damaged(format!("tree {id} can't be read: {err}")))?;
    }
    Ok(found)
}

/// Uploads the large files `large`, from [`large_files_in`], that the host
/// lacks, before a push that refers to them. Returns how many it uploaded.
pub(crate) fn upload_for(
    repo: &Repo,
    client: &Client,
    large: &[(ObjectId, LargeMeta)],
) -> Result<usize> {
    if large.is_empty() {
        return Ok(0);
    }
    let info = client.info()?;
    if !info.supports(FEATURE) {
        return Err(Error::Sync(
            "these commits have large files, which this host doesn't support".to_owned(),
        ));
    }
    if let Some(max) = info.limits.max_large_bytes
        && let Some((id, meta)) = large.iter().find(|(_, meta)| meta.size > max)
    {
        return Err(Error::Sync(format!(
            "large file {} is {} bytes, more than the host's limit of {max}",
            id.to_hex(),
            meta.size
        )));
    }
    let ids: Vec<ObjectId> = large.iter().map(|(id, _)| *id).collect();
    let mut uploaded = 0;
    for batch in ids.chunks(MAX_CHECK) {
        for id in client.large_missing(batch)? {
            upload(repo, client, &id)?;
            uploaded += 1;
        }
    }
    Ok(uploaded)
}

/// Uploads one large file stored here.
pub(crate) fn upload(repo: &Repo, client: &Client, id: &ObjectId) -> Result<()> {
    // Checked first, reading it only if it changed since it was stored, so
    // damage is found here rather than by the host.
    match repo.store().large_meta(id) {
        Ok(_) => {}
        Err(butter_store::StoreError::NotFound(_)) => {
            return Err(Error::Sync(format!(
                "large file {} isn't here to upload; get it with `butter large fetch`",
                id.to_hex()
            )));
        }
        Err(butter_store::StoreError::Corrupt { .. }) => {
            return Err(Error::Sync(format!(
                "large file {} is damaged here; `butter verify` shows where",
                id.to_hex()
            )));
        }
        Err(err) => return Err(err.into()),
    }
    let open = || -> Result<Box<dyn Read + Send>> { Ok(Box::new(repo.store().open_large(id)?)) };
    client.put_large(id, &open)
}

/// Downloads the large files `files` from the host, checking each against
/// its entry's ID, size, and SHA-256. Their sizes are known first, so
/// nothing is downloaded if they'd go past `[sync] max_fetch_gib`. Returns
/// how many bytes it downloaded.
pub fn download(repo: &Repo, client: &Client, files: &[LargeFile]) -> Result<u64> {
    let mut seen = HashSet::new();
    let wanted: Vec<&LargeFile> = files
        .iter()
        .filter(|file| seen.insert(file.id) && !repo.store().contains_large(&file.id))
        .collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let gib = repo
        .config()
        .sync
        .max_fetch_gib
        .unwrap_or(DEFAULT_MAX_FETCH_GIB);
    let budget = gib.saturating_mul(1 << 30);
    let total = wanted
        .iter()
        .fold(0u64, |total, file| total.saturating_add(file.meta.size));
    if total > budget {
        return Err(Error::Sync(format!(
            "the large files needed come to {total} bytes, more than `[sync] max_fetch_gib` \
             allows ({gib} GiB); raise it, or get fewer with `butter large fetch -r REV`"
        )));
    }
    if !client.info()?.supports(FEATURE) {
        return Err(Error::Sync(
            "this host doesn't support large files".to_owned(),
        ));
    }
    let mut downloaded = 0;
    for file in wanted {
        let body = client.get_large(&file.id)?;
        match repo
            .store()
            .write_large_expecting(&file.id, &file.meta, body, budget)
        {
            Ok(()) => {}
            Err(butter_store::StoreError::Corrupt { .. }) => {
                return Err(Error::Sync(format!(
                    "the host sent {} with contents that aren't it",
                    String::from_utf8_lossy(&file.path)
                )));
            }
            Err(err) => return Err(err.into()),
        }
        downloaded += file.meta.size;
    }
    Ok(downloaded)
}
