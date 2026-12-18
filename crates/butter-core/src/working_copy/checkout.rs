//! Updating the files on disk from one tree to another.
//!
//! Every path is opened one component at a time relative to the working
//! copy's root directory, refusing to follow symlinks. A symlink on disk, or
//! one checked out earlier, can never redirect a write outside the working
//! copy. Tree entry names were validated when the trees were read, so no
//! component is empty, `.`, `..`, or contains a slash.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use butter_store::durable::{random_name, sync_filesystem};
use butter_store::object::{ObjectKind, names_match};
use butter_store::{EntryKind, ObjectId, Store};
use rayon::prelude::*;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;

use super::state::FileState;
use crate::config::OVERRIDE_CONFIG_FILE;
use crate::diff::{Change, diff_trees};
use crate::error::{Error, Result};
use crate::tree::{FileEntry, flatten};

/// Where new files are written before being renamed into place. It's inside
/// `.butter`, on the same filesystem as the working copy, and out of sight
/// of snapshots.
pub(crate) const CHECKOUT_TMP_DIR: &str = "checkout_tmp";

const DIR_FLAGS: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::RDONLY)
    .union(OFlags::CLOEXEC);

fn checkout_error(path: &[u8], action: &str, err: impl std::fmt::Display) -> Error {
    Error::Checkout(format!(
        "can't {action} {}: {err}",
        String::from_utf8_lossy(path)
    ))
}

/// What checkout expects to find on disk at the paths it changes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expect {
    /// The files `files` describes, as a snapshot just recorded them.
    Tracked,
    /// Each file as it is in either tree, because an earlier checkout
    /// between them stopped partway.
    EitherTree,
}

/// Changes the files in `root` from `from` to `to`, and returns the updated
/// state of every tracked file.
///
/// Before changing anything, checkout checks that it won't overwrite or
/// delete a file it doesn't know about and that every new file can be
/// written, so problems it can predict leave the files untouched.
pub(crate) fn checkout(
    store: &Store,
    root: &Path,
    repo_dir: &Path,
    from: &ObjectId,
    to: &ObjectId,
    files: &BTreeMap<Vec<u8>, FileState>,
    expect: Expect,
) -> Result<BTreeMap<Vec<u8>, FileState>> {
    let comparing = crate::trace::span("checkout: compare trees");
    let changes = diff_trees(store, from, to)?;
    drop(comparing);
    let root_dir = Root::open(root, repo_dir)?;
    let tmp_dir = open_tmp_dir(repo_dir)?;

    let checking = crate::trace::span("checkout: check what's on disk");
    preflight(store, &root_dir, &tmp_dir, to, &changes, files, expect)?;
    drop(checking);
    let mut files = files.clone();

    // Remove deleted files first, so a directory can take the place of a
    // file, then remove directories they leave empty.
    let mut emptied_dirs = Vec::new();
    for change in changes.iter().filter(|change| change.after.is_none()) {
        let (parent, name) = split_parent(&change.path);
        if let Some(dir) = open_dir(&root_dir, parent, false)? {
            match rustix::fs::unlinkat(&dir, OsStr::from_bytes(name), AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(err) => return Err(checkout_error(&change.path, "delete", err)),
            }
        }
        files.remove(&change.path);
        let mut dir = parent;
        while !dir.is_empty() {
            emptied_dirs.push(dir.to_vec());
            dir = split_parent(dir).0;
        }
    }
    emptied_dirs.sort_by_key(|dir| std::cmp::Reverse(dir.len()));
    emptied_dirs.dedup();
    for path in &emptied_dirs {
        let (parent, name) = split_parent(path);
        if let Some(dir) = open_dir(&root_dir, parent, false)? {
            // Directories that still hold untracked files stay.
            let _ = rustix::fs::unlinkat(&dir, OsStr::from_bytes(name), AtFlags::REMOVEDIR);
        }
    }

    let writing = crate::trace::span("checkout: write files");
    // Each file is written independently, so write them in parallel.
    // In the order their contents are stored, so files packed together are
    // read together.
    let mut to_write: Vec<_> = changes
        .iter()
        .filter_map(|change| change.after.map(|entry| (change, entry)))
        .collect();
    to_write.sort_by_cached_key(|(_, entry)| store.locality(&entry.id));
    let written: Vec<(Vec<u8>, FileState)> = to_write
        .par_iter()
        // Files of one directory are written one after another, so each
        // thread keeps the last directory it opened.
        .map_init(
            || None,
            |last_dir, (change, entry)| {
                let new = change.before.is_none();
                write_file(
                    store,
                    &root_dir,
                    &tmp_dir,
                    last_dir,
                    &change.path,
                    *entry,
                    new,
                )
            },
        )
        .collect::<Result<_>>()?;
    files.extend(written);
    drop(writing);
    let _syncing = crate::trace::span("checkout: sync");

    // Make the new files durable before the caller records them as checked
    // out, so a power loss can't leave an empty file recorded as an edit.
    // Where one call can't cover the filesystem, each file was synced as it
    // was written.
    if !written_files_synced() {
        sync_filesystem(root).map_err(|err| checkout_error(b".", "sync", err))?;
    }
    Ok(files)
}

/// Whether `write_tmp` syncs each file itself, because the platform has no
/// cheaper way to sync them all.
fn written_files_synced() -> bool {
    !cfg!(target_os = "linux")
}

/// Writes one file into place and returns its new state. `new` says the
/// checkout adds the file rather than replacing one.
fn write_file(
    store: &Store,
    root_dir: &Root,
    tmp_dir: &OwnedFd,
    last_dir: &mut Option<(Vec<u8>, OwnedFd)>,
    path: &[u8],
    entry: FileEntry,
    new: bool,
) -> Result<(Vec<u8>, FileState)> {
    let (parent, name) = split_parent(path);
    if last_dir.as_ref().is_none_or(|(opened, _)| opened != parent) {
        let dir = open_dir(root_dir, parent, true)?.expect("open_dir creates directories");
        *last_dir = Some((parent.to_vec(), dir));
    }
    let dir = &last_dir.as_ref().expect("just opened").1;
    let tmp_name = random_name();
    // A file the checkout adds is made where it goes, if nothing is there:
    // every rename between directories waits for one lock of the whole
    // filesystem, which is most of the time a large checkout takes. One
    // that replaces a file is still written apart and renamed over it, so
    // the old contents are there until the new ones are whole.
    let made_in_place = new
        && !entry.kind.is_large()
        && create_in_place(dir, name, entry.kind, &store.read_blob(&entry.id)?)
            .map_err(|err| checkout_error(path, "write", err))?;
    if made_in_place {
    } else if entry.kind.is_large() {
        let mut contents = store.open_large(&entry.id)?;
        let written = write_tmp_from(tmp_dir, &tmp_name, entry.kind, &mut contents)
            .map_err(|err| checkout_error(path, "write", err))
            .and_then(|()| Ok(contents.finish()?));
        if let Err(err) = written {
            let _ = rustix::fs::unlinkat(tmp_dir, &tmp_name, AtFlags::empty());
            // Damaged contents go, so the next try says the file isn't here
            // and a fetch gets it again.
            if matches!(err, Error::Store(butter_store::StoreError::Corrupt { .. })) {
                let _ = store.delete_large(&entry.id);
            }
            return Err(err);
        }
    } else {
        let contents = store.read_blob(&entry.id)?;
        write_tmp(tmp_dir, &tmp_name, entry.kind, &contents)
            .map_err(|err| checkout_error(path, "write", err))?;
    }
    if !made_in_place
        && let Err(err) = rustix::fs::renameat(tmp_dir, &tmp_name, dir, OsStr::from_bytes(name))
    {
        let _ = rustix::fs::unlinkat(tmp_dir, &tmp_name, AtFlags::empty());
        return Err(checkout_error(path, "replace", err));
    }
    let stat = rustix::fs::statat(dir, OsStr::from_bytes(name), AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|err| checkout_error(path, "read", err))?;
    let state = FileState {
        kind: entry.kind,
        size: size(&stat),
        mtime_ns: mtime_ns(&stat),
        ctime_ns: ctime_ns(&stat),
        inode: inode(&stat),
        id: entry.id,
        linked: stat.st_nlink > 1,
    };
    Ok((path.to_vec(), state))
}

/// Checks that `to` could be checked out into `root`, a new workspace's
/// empty directory, without writing any of it, so a workspace that couldn't
/// hold its files is never recorded.
pub(crate) fn check_first_checkout(
    store: &Store,
    root: &Path,
    repo_dir: &Path,
    to: &ObjectId,
) -> Result<()> {
    let empty = butter_store::Tree::empty_id();
    let changes = diff_trees(store, &empty, to)?;
    let root_dir = Root::open(root, repo_dir)?;
    let tmp_dir = open_tmp_dir(repo_dir)?;
    let none = BTreeMap::new();
    preflight(
        store,
        &root_dir,
        &tmp_dir,
        to,
        &changes,
        &none,
        Expect::Tracked,
    )
}

/// Opens the directory new files wait in, creating it if needed.
fn open_tmp_dir(repo_dir: &Path) -> Result<OwnedFd> {
    let tmp_path = repo_dir.join(CHECKOUT_TMP_DIR);
    match std::fs::create_dir(&tmp_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(checkout_error(
                tmp_path.as_os_str().as_bytes(),
                "create",
                err,
            ));
        }
    }
    rustix::fs::open(&tmp_path, DIR_FLAGS, Mode::empty())
        .map_err(|err| checkout_error(tmp_path.as_os_str().as_bytes(), "open", err))
}

/// Checks everything that could make the checkout fail or lose data, before
/// it changes anything.
fn preflight(
    store: &Store,
    root_dir: &Root,
    tmp_dir: &OwnedFd,
    to: &ObjectId,
    changes: &[Change],
    files: &BTreeMap<Vec<u8>, FileState>,
    expect: Expect,
) -> Result<()> {
    let removed: HashSet<&[u8]> = changes
        .iter()
        .filter(|change| change.after.is_none())
        .map(|change| change.path.as_slice())
        .collect();

    // Directories found to be directories, or files this checkout deletes,
    // and ones found not to be there, so the files of one directory ask
    // about it once.
    let mut checked: HashSet<&[u8]> = HashSet::new();
    let mut absent: HashSet<&[u8]> = HashSet::new();
    for change in changes {
        // Nothing is in a directory that isn't there.
        if !absent.contains(split_parent(&change.path).0) {
            check_on_disk(root_dir, change, files, expect)?;
        }
        let Some(entry) = change.after else {
            continue;
        };
        if !change.path.contains(&b'/') && names_match(&change.path, OVERRIDE_CONFIG_FILE) {
            return Err(checkout_error(
                &change.path,
                "check out",
                "it would replace your personal config",
            ));
        }
        if entry.kind == EntryKind::Symlink {
            let target = store.read_blob(&entry.id)?;
            if target.is_empty() || target.contains(&0) {
                return Err(checkout_error(
                    &change.path,
                    "check out",
                    "invalid symlink target",
                ));
            }
        } else if entry.kind.is_large() {
            if !store.contains_large(&entry.id) {
                return Err(Error::LargeFileMissing(
                    String::from_utf8_lossy(&change.path).into_owned(),
                ));
            }
        } else if !store.contains(&entry.id) {
            return Err(butter_store::StoreError::NotFound(entry.id).into());
        }
        // Every directory above a new file must be a directory, or a file
        // this checkout deletes.
        let mut ancestor = split_parent(&change.path).0;
        // One that was checked had every directory above it checked too.
        while !ancestor.is_empty() && checked.insert(ancestor) {
            let stat = stat_at(root_dir, ancestor)?;
            if stat.is_none() {
                absent.insert(ancestor);
            }
            if let Some(stat) = stat
                && FileType::from_raw_mode(stat.st_mode) != FileType::Directory
                && !removed.contains(ancestor)
            {
                return Err(checkout_error(
                    &change.path,
                    "create",
                    format!(
                        "{} is a file, not a directory",
                        String::from_utf8_lossy(ancestor)
                    ),
                ));
            }
            ancestor = split_parent(ancestor).0;
        }
    }

    let folding = probe_folding(tmp_dir)?;
    if folding.case || folding.normalization {
        let paths = flatten(store, to)?.into_keys().collect::<Vec<_>>();
        if let Some((one, other)) = name_collision(&paths, folding) {
            return Err(Error::Checkout(format!(
                "can't check out both {} and {}: this filesystem treats them as one name",
                String::from_utf8_lossy(&one),
                String::from_utf8_lossy(&other)
            )));
        }
    }
    Ok(())
}

/// What a filesystem ignores when it compares names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Folding {
    /// Case, as on macOS and Windows by default.
    case: bool,
    /// Unicode normalization, as APFS does even when it's case-sensitive,
    /// so `é` written as one code point or as `e` and an accent are one
    /// name.
    normalization: bool,
}

/// Two of `paths`' names, files or the directories above them, that a
/// filesystem ignoring what `folding` says would treat as one, if there
/// are any. A file `Foo` and a directory `foo` collide too; a directory
/// shared by several files doesn't collide with itself.
fn name_collision(paths: &[Vec<u8>], folding: Folding) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut seen: HashMap<Vec<u8>, &[u8]> = HashMap::new();
    for path in paths {
        let mut name = path.as_slice();
        while !name.is_empty() {
            let key = fold(name, folding);
            match seen.get(&key) {
                Some(other) if *other != name => return Some((other.to_vec(), name.to_vec())),
                // Seen as it is, so its own parents were checked then.
                Some(_) => break,
                None => {
                    seen.insert(key, name);
                }
            }
            name = split_parent(name).0;
        }
    }
    None
}

/// A name with what `folding` says folded away. Text is decomposed, its
/// case folded by lowercasing, uppercasing, and lowercasing again, which
/// also matches `ß` and `ẞ` with `ss` and `ς` with `σ` as full Unicode case
/// folding does, and decomposed again, as Unicode's canonical caseless
/// matching does. A case-insensitive fold also drops the code points HFS+
/// ignores. Names
/// that aren't UTF-8 fold only ASCII, marked apart, so two different
/// invalid bytes never fold to the same name. Folding more than a
/// filesystem does only refuses a checkout it could have made.
fn fold(name: &[u8], folding: Folding) -> Vec<u8> {
    let nfd = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd();
    match std::str::from_utf8(name) {
        Ok(text) => {
            let mut text = std::borrow::Cow::Borrowed(text);
            if folding.normalization {
                text = std::borrow::Cow::Owned(nfd.normalize(&text).into_owned());
            }
            if folding.case {
                let folded: String = text
                    .to_lowercase()
                    .to_uppercase()
                    .to_lowercase()
                    .chars()
                    .filter(|c| !butter_store::object::is_hfs_ignorable(*c))
                    .collect();
                text = std::borrow::Cow::Owned(match folding.normalization {
                    true => nfd.normalize(&folded).into_owned(),
                    false => folded,
                });
            }
            let mut folded = vec![b't'];
            folded.extend_from_slice(text.as_bytes());
            folded
        }
        Err(_) => {
            let mut folded = vec![b'b'];
            if folding.case {
                folded.extend(name.to_ascii_lowercase());
            } else {
                folded.extend_from_slice(name);
            }
            folded
        }
    }
}

/// Checks that the file on disk at a changed path is one checkout expects,
/// so it never overwrites or deletes anything it can't restore.
fn check_on_disk(
    root_dir: &Root,
    change: &Change,
    files: &BTreeMap<Vec<u8>, FileState>,
    expect: Expect,
) -> Result<()> {
    let Some(stat) = stat_at(root_dir, &change.path)? else {
        return Ok(());
    };
    let file_type = FileType::from_raw_mode(stat.st_mode);
    if file_type == FileType::Directory {
        // Holds files this checkout removes; a leftover untracked file makes
        // the final rename fail without losing anything.
        return Ok(());
    }
    let in_the_way = || {
        checkout_error(
            &change.path,
            "replace",
            "the file on disk isn't the version butter recorded",
        )
    };
    match expect {
        Expect::Tracked => {
            let known = files.get(&change.path).ok_or_else(in_the_way)?;
            let matches = known.size == size(&stat)
                && known.mtime_ns == mtime_ns(&stat)
                && known.ctime_ns == ctime_ns(&stat)
                && known.inode == inode(&stat)
                && (known.kind == EntryKind::Symlink) == (file_type == FileType::Symlink);
            if !matches {
                return Err(in_the_way());
            }
        }
        Expect::EitherTree => {
            let on_disk = read_on_disk(root_dir, &change.path, file_type)
                .map_err(|err| checkout_error(&change.path, "read", err))?;
            let matches = |entry: &Option<FileEntry>| {
                entry.is_some_and(|entry| {
                    Some((entry.kind == EntryKind::Symlink, entry.id)) == on_disk
                })
            };
            if !matches(&change.before) && !matches(&change.after) {
                return Err(in_the_way());
            }
        }
    }
    Ok(())
}

/// Hashes the file at `path` as a blob, noting whether it's a symlink.
fn read_on_disk(
    root_dir: &Root,
    path: &[u8],
    file_type: FileType,
) -> io::Result<Option<(bool, ObjectId)>> {
    let (parent, name) = split_parent(path);
    let Ok(Some(dir)) = open_dir(root_dir, parent, false) else {
        return Ok(None);
    };
    let name = OsStr::from_bytes(name);
    let id = match file_type {
        FileType::Symlink => {
            let target = rustix::fs::readlinkat(&dir, name, Vec::new())?.into_bytes();
            ObjectId::hash(ObjectKind::Blob, &target)
        }
        FileType::RegularFile => {
            let fd = rustix::fs::openat(
                &dir,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            // Hashed as it's read, since a large file may not fit in memory.
            let mut hasher = blake3::Hasher::new();
            hasher.update(ObjectKind::Blob.name().as_bytes());
            hasher.update(&[0]);
            io::copy(&mut File::from(fd), &mut hasher)?;
            ObjectId::from_bytes(*hasher.finalize().as_bytes())
        }
        _ => return Ok(None),
    };
    Ok(Some((file_type == FileType::Symlink, id)))
}

/// `lstat` of `path` below the root, or `None` if it doesn't exist.
fn stat_at(root_dir: &Root, path: &[u8]) -> Result<Option<Stat>> {
    let (parent, name) = split_parent(path);
    let dir = match open_dir(root_dir, parent, false) {
        Ok(Some(dir)) => dir,
        // A missing parent, or a file where the parent should be, means
        // nothing exists at `path`.
        Ok(None) | Err(Error::Checkout(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    match rustix::fs::statat(&dir, OsStr::from_bytes(name), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT | Errno::NOTDIR) => Ok(None),
        Err(err) => Err(checkout_error(path, "read", err)),
    }
}

/// Whether the filesystem holding `dir` treats names that differ only in
/// case as the same file, as macOS usually does.
/// What the filesystem `dir` is on ignores in names, found by making a
/// file and looking it up by another spelling.
fn probe_folding(dir: &OwnedFd) -> Result<Folding> {
    let suffix = random_name();
    Ok(Folding {
        case: probe_one(
            dir,
            &format!("case-probe-{suffix}"),
            &format!("CASE-PROBE-{suffix}"),
        )?,
        // `é` as one code point, then as `e` and a combining accent.
        normalization: probe_one(
            dir,
            &format!("norm-probe-\u{e9}-{suffix}"),
            &format!("norm-probe-e\u{301}-{suffix}"),
        )?,
    })
}

/// Whether a file made as `name` in `dir` is found as `other`.
fn probe_one(dir: &OwnedFd, name: &str, other: &str) -> Result<bool> {
    let probe = |err| checkout_error(b"a probe file", "create", err);
    rustix::fs::openat(
        dir,
        name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(probe)?;
    let found = rustix::fs::statat(dir, other, AtFlags::SYMLINK_NOFOLLOW).is_ok();
    let _ = rustix::fs::unlinkat(dir, name, AtFlags::empty());
    Ok(found)
}

// `Stat` field types differ between Linux and macOS, so these casts are
// only redundant on some platforms.
#[allow(clippy::unnecessary_cast)]
fn mtime_ns(stat: &Stat) -> i64 {
    (stat.st_mtime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(stat.st_mtime_nsec as i64)
}

#[allow(clippy::unnecessary_cast)]
fn ctime_ns(stat: &Stat) -> i64 {
    (stat.st_ctime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(stat.st_ctime_nsec as i64)
}

#[allow(clippy::unnecessary_cast)]
fn size(stat: &Stat) -> u64 {
    stat.st_size as u64
}

#[allow(clippy::unnecessary_cast)]
fn inode(stat: &Stat) -> u64 {
    stat.st_ino as u64
}

/// A file's device and inode. The field types differ between platforms.
#[allow(clippy::unnecessary_cast)]
fn identity(stat: &Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(index) => (&path[..index], &path[index + 1..]),
        None => (&[], path),
    }
}

/// The working copy's root directory, and the `.butter` directories checkout
/// must never write into.
pub(crate) struct Root {
    fd: OwnedFd,
    /// The device and inode of this workspace's `.butter` and the shared
    /// one. Names can't reach them, since trees can't hold `.butter`, but a
    /// hard link or a renamed directory could, so checkout also compares
    /// identities.
    forbidden: Vec<(u64, u64)>,
}

impl Root {
    fn open(root: &Path, repo_dir: &Path) -> Result<Root> {
        let fd = rustix::fs::open(root, DIR_FLAGS, Mode::empty())
            .map_err(|err| checkout_error(root.as_os_str().as_bytes(), "open", err))?;
        let forbidden = [root.join(crate::repo::REPO_DIR), repo_dir.to_owned()]
            .iter()
            .filter_map(|dir| rustix::fs::stat(dir).ok())
            .map(|stat| identity(&stat))
            .collect();
        Ok(Root { fd, forbidden })
    }
}

impl AsFd for Root {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Opens the directory at `path` below `root` without following symlinks.
/// Returns `None` if it doesn't exist and `create` is false. Refuses to
/// open a `.butter` directory, by identity as well as by name.
fn open_dir(root: &Root, path: &[u8], create: bool) -> Result<Option<OwnedFd>> {
    let mut dir = rustix::io::dup(&root.fd).map_err(|err| checkout_error(b".", "open", err))?;
    if path.is_empty() {
        return Ok(Some(dir));
    }
    for component in path.split(|&byte| byte == b'/') {
        let name = OsStr::from_bytes(component);
        let opened = match rustix::fs::openat(&dir, name, DIR_FLAGS, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match rustix::fs::mkdirat(&dir, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(err) => return Err(checkout_error(path, "create directory", err)),
                }
                rustix::fs::openat(&dir, name, DIR_FLAGS, Mode::empty())
            }
            other => other,
        };
        dir = match opened {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::NOTDIR | Errno::LOOP) => {
                return Err(checkout_error(
                    path,
                    "use directory",
                    "a file or symlink is in the way",
                ));
            }
            Err(err) => return Err(checkout_error(path, "open directory", err)),
        };
        let stat =
            rustix::fs::fstat(&dir).map_err(|err| checkout_error(path, "open directory", err))?;
        if root
            .forbidden
            .contains(&(stat.st_dev as u64, stat.st_ino as u64))
        {
            return Err(checkout_error(
                path,
                "use directory",
                "it's butter's own directory",
            ));
        }
    }
    Ok(Some(dir))
}

/// Makes a file or symlink named `name` in `dir`, unless something has
/// that name already, which it reports as `false`. A file it couldn't
/// finish writing is removed.
fn create_in_place(
    dir: &impl AsFd,
    name: &[u8],
    kind: EntryKind,
    contents: &[u8],
) -> io::Result<bool> {
    let name = OsStr::from_bytes(name);
    if kind == EntryKind::Symlink {
        return match rustix::fs::symlinkat(OsStr::from_bytes(contents), dir, name) {
            Ok(()) => Ok(true),
            Err(Errno::EXIST) => Ok(false),
            Err(err) => Err(err.into()),
        };
    }
    let mode = if kind.is_executable() { 0o777 } else { 0o666 };
    let fd = match rustix::fs::openat(
        dir,
        name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(mode),
    ) {
        Ok(fd) => fd,
        Err(Errno::EXIST) => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let mut file = File::from(fd);
    let written = file.write_all(contents).and_then(|()| {
        if written_files_synced() {
            file.sync_all()
        } else {
            Ok(())
        }
    });
    if let Err(err) = written {
        let _ = rustix::fs::unlinkat(dir, name, AtFlags::empty());
        return Err(err);
    }
    Ok(true)
}

fn write_tmp(dir: &impl AsFd, name: &str, kind: EntryKind, contents: &[u8]) -> io::Result<()> {
    if kind == EntryKind::Symlink {
        rustix::fs::symlinkat(OsStr::from_bytes(contents), dir, name)?;
        return Ok(());
    }
    write_tmp_from(dir, name, kind, &mut &*contents)
}

/// Writes a regular file from `contents`, as it's read, such as a large
/// file's.
fn write_tmp_from(
    dir: &impl AsFd,
    name: &str,
    kind: EntryKind,
    contents: &mut impl Read,
) -> io::Result<()> {
    let mode = if kind.is_executable() { 0o777 } else { 0o666 };
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(mode),
    )?;
    let mut file = File::from(fd);
    io::copy(contents, &mut file)?;
    if written_files_synced() {
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_differ_only_in_case_collide() {
        let paths = |names: &[&str]| -> Vec<Vec<u8>> {
            names.iter().map(|name| name.as_bytes().to_vec()).collect()
        };
        let both = Folding {
            case: true,
            normalization: true,
        };
        let collision = |names: &[&str]| name_collision(&paths(names), both).is_some();
        assert!(collision(&["README.md", "readme.md"]));
        assert!(collision(&["Foo", "foo/bar"]));
        assert!(collision(&["src/A/x", "src/a/y"]));
        assert!(collision(&["\u{c9}t\u{e9}", "\u{e9}t\u{e9}"]));
        // Full case folding, beyond lowercasing.
        assert!(collision(&["stra\u{df}e", "STRASSE"]));
        assert!(collision(&["STRA\u{1e9e}E", "stra\u{df}e"]));
        assert!(collision(&["STRA\u{1e9e}E", "strasse"]));
        assert!(collision(&["a\u{200c}b", "AB"]));
        assert!(collision(&[
            "\u{3c3}\u{3bf}\u{3c2}",
            "\u{3a3}\u{39f}\u{3a3}"
        ]));
        assert!(collision(&["\u{fb01}le", "FILE"]));
        // Normalization, and the two together.
        assert!(collision(&["caf\u{e9}", "cafe\u{301}"]));
        assert!(collision(&["CAF\u{c9}", "cafe\u{301}"]));
        assert!(!collision(&["a/x", "a/y", "b"]));
        assert!(!collision(&["foo", "foobar"]));
        let invalid = |byte: u8| vec![b'a', byte];
        assert!(name_collision(&[invalid(0xff), invalid(0xfe)], both).is_none());

        // A case-sensitive filesystem that ignores normalization.
        let normalization = Folding {
            case: false,
            normalization: true,
        };
        let only = |names: &[&str]| name_collision(&paths(names), normalization).is_some();
        assert!(only(&["caf\u{e9}", "cafe\u{301}"]));
        assert!(!only(&["README.md", "readme.md"]));
        assert!(!only(&["stra\u{df}e", "STRASSE"]));
    }

    #[test]
    fn never_enters_a_directory_that_is_butters_own() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("alias/inner")).unwrap();
        std::fs::create_dir(root.join("fine")).unwrap();
        let mut root_dir = Root::open(root, &root.join("missing")).unwrap();
        // Stands in for a bind mount or other alias of `.butter`.
        let stat = rustix::fs::stat(root.join("alias")).unwrap();
        root_dir.forbidden.push(identity(&stat));

        assert!(open_dir(&root_dir, b"fine", false).unwrap().is_some());
        for path in [&b"alias"[..], b"alias/inner", b"alias/new"] {
            let err = open_dir(&root_dir, path, true).unwrap_err().to_string();
            assert!(err.contains("butter's own directory"), "{err}");
        }
        assert!(!root.join("alias/new").exists());
    }
}
