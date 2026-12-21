//! A stand-in `.git` that lists the files butter tracks, for tools that ask
//! Git which files belong to a project, such as Nix flakes.
//!
//! With `[git] index = true`, every snapshot and checkout keeps
//! `.git/index` listing the working copy's files. The repository never has
//! commits or objects: tools that read a working tree's files through Git
//! take the list from the index and the contents from disk. Each entry has
//! the file's Git blob ID and the metadata butter recorded, so Git and
//! libgit2 don't read files nothing changed.
//!
//! Butter only writes a `.git` it made, which it marks with
//! [`MARKER_FILE`]. A real Git repository is never touched.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use butter_store::durable::write_atomic;
use butter_store::{EntryKind, ObjectId};
use sha1::{Digest, Sha1};

use crate::error::{Error, Result, io_error};
use crate::repo::Repo;
use crate::working_copy::{FileState, State, StateIndex};

/// The file in `.git` that says butter made it, and what it's for.
pub const MARKER_FILE: &str = "butter-index";

const MARKER: &str = "This .git only lists the files butter tracks, for tools such as Nix \
that ask Git which files belong to a project. butter rewrites its index on \
every snapshot. Record changes with butter; this repository has no commits.\n";

const PRE_COMMIT_HOOK: &str = "#!/bin/sh\n\
echo \"This .git only lists the files butter tracks. Record changes with butter instead.\" >&2\n\
exit 1\n";

/// The file in `.git` that records which butter tree the index lists, and
/// the index's checksum then. When Git rewrites the index, the checksum no
/// longer matches, and the next sync writes it again.
const LISTED_FILE: &str = "butter-listed";

/// Index entries' fixed-width part, before the path.
const ENTRY_LEN: usize = 62;

const SHA1_LEN: usize = 20;

/// Who owns the `.git` beside the working copy.
#[derive(Debug, PartialEq, Eq)]
pub enum Owner {
    /// There's none.
    Missing,
    /// Butter made it to list the tracked files.
    Butter,
    /// It's a real Git repository, or a link to one.
    Git,
}

/// Who owns `root`'s `.git`.
pub fn owner(root: &Path) -> Owner {
    let git_dir = root.join(".git");
    match fs::symlink_metadata(&git_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Owner::Missing,
        Ok(metadata) if metadata.is_dir() && git_dir.join(MARKER_FILE).is_file() => Owner::Butter,
        _ => Owner::Git,
    }
}

/// Fails if `dir`'s `.git` is butter's list of tracked files, which a
/// conversion would mistake for a Git repository.
pub(crate) fn check_not_ours(dir: &Path, action: &str) -> Result<()> {
    if owner(dir) != Owner::Butter {
        return Ok(());
    }
    Err(Error::Git(format!(
        "can't {action}: {} only lists butter's files for `[git] index`; turn that off and \
         delete .git first",
        dir.join(".git").display()
    )))
}

/// Writes `.git/index` to list the working copy's files, if `[git] index`
/// is on and the index doesn't list them already, making `.git` first if
/// there's none. Fails if `.git` is a real Git repository, or Git is using
/// the index.
pub fn sync(repo: &Repo) -> Result<()> {
    if !repo.config().git.index {
        return Ok(());
    }
    let root = repo.root();
    let git_dir = root.join(".git");
    match owner(root) {
        Owner::Missing => create(&git_dir)?,
        Owner::Butter => {}
        Owner::Git => {
            return Err(Error::Git(format!(
                "not listing files in {}: it's a Git repository butter didn't make; delete it \
                 or turn off `[git] index`",
                git_dir.display()
            )));
        }
    }
    let Some(state) = StateIndex::open(repo.workspace_dir())? else {
        return Ok(());
    };
    let index_path = git_dir.join("index");
    if listed_tree(&git_dir) == Some(state.tree_id) {
        return Ok(());
    }
    let state = State::load(repo.workspace_dir())?;
    let previous = read_entries(&index_path).unwrap_or_default();
    let stat = DirStat::of(root);
    let mut entries = Vec::with_capacity(state.files.len());
    for (path, file) in &state.files {
        let blob = match previous.get(path) {
            Some(old) if old.matches(file) => Blob {
                sha1: old.sha1,
                size: old.size,
            },
            _ => blob_sha1(repo, file)?,
        };
        entries.push(Entry::new(path, file, blob, &stat));
    }
    let index = encode(&entries);
    write_locked(&git_dir, &index)?;
    let checksum = &index[index.len() - SHA1_LEN..];
    let listed = format!("{} {}\n", state.tree_id.to_hex(), hex(checksum));
    let listed_path = git_dir.join(LISTED_FILE);
    write_atomic(&listed_path, listed.as_bytes())
        .map_err(io_error(format!("writing {}", listed_path.display())))
}

/// A file's Git blob ID, and its size as Git records it.
struct Blob {
    sha1: [u8; SHA1_LEN],
    size: u32,
}

/// Makes the bare minimum Git takes for a repository: `HEAD` on a branch
/// with no commits, a config, and empty object and ref directories. The
/// marker goes last, so a `.git` left partway isn't taken for butter's.
fn create(git_dir: &Path) -> Result<()> {
    let context = || format!("making {}", git_dir.display());
    for dir in ["objects", "refs/heads", "refs/tags", "info", "hooks"] {
        fs::create_dir_all(git_dir.join(dir)).map_err(io_error(context()))?;
    }
    let filemode = if cfg!(unix) { "true" } else { "false" };
    let config =
        format!("[core]\n\trepositoryformatversion = 0\n\tfilemode = {filemode}\n\tbare = false\n");
    let files: [(&str, &[u8]); 4] = [
        ("HEAD", b"ref: refs/heads/main\n"),
        ("config", config.as_bytes()),
        ("info/exclude", b"/.butter/\n/.butter.override.toml\n"),
        ("hooks/pre-commit", PRE_COMMIT_HOOK.as_bytes()),
    ];
    for (name, contents) in files {
        write_atomic(&git_dir.join(name), contents).map_err(io_error(context()))?;
    }
    make_executable(&git_dir.join("hooks/pre-commit")).map_err(io_error(context()))?;
    write_atomic(&git_dir.join(MARKER_FILE), MARKER.as_bytes()).map_err(io_error(context()))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// The Git blob of a file's recorded contents, read from the store rather
/// than the disk, so it matches the metadata recorded with it. A symlink's
/// size is its target's length, as Git records it, where butter records
/// none.
fn blob_sha1(repo: &Repo, file: &FileState) -> Result<Blob> {
    let mut hasher = Sha1::new();
    let size = match file.kind {
        EntryKind::LargeFile | EntryKind::LargeExecutable => {
            let mut reader = repo.store().open_large(&file.id)?;
            hasher.update(format!("blob {}\0", reader.size()).as_bytes());
            let mut buffer = vec![0; 1 << 16];
            loop {
                let read = reader
                    .read(&mut buffer)
                    .map_err(io_error("reading a large file"))?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
            }
            reader.size()
        }
        _ => {
            let contents = repo.read_blob(&file.id)?;
            hasher.update(format!("blob {}\0", contents.len()).as_bytes());
            hasher.update(&contents);
            contents.len() as u64
        }
    };
    Ok(Blob {
        sha1: hasher.finalize().into(),
        size: size as u32,
    })
}

/// The device, owner, and group Git records for every entry, taken from
/// the working copy's root, which its files share in all but odd setups.
/// Git and libgit2 only reread a file whose recorded metadata differs.
#[derive(Default)]
struct DirStat {
    dev: u32,
    uid: u32,
    gid: u32,
}

impl DirStat {
    #[cfg(unix)]
    fn of(root: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;

        match fs::metadata(root) {
            Ok(metadata) => DirStat {
                dev: metadata.dev() as u32,
                uid: metadata.uid(),
                gid: metadata.gid(),
            },
            Err(_) => DirStat::default(),
        }
    }

    #[cfg(not(unix))]
    fn of(_root: &Path) -> Self {
        DirStat::default()
    }
}

/// One file in a Git index. Times and sizes are truncated to 32 bits, as
/// Git truncates them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    path: Vec<u8>,
    ctime: (u32, u32),
    mtime: (u32, u32),
    dev: u32,
    ino: u32,
    mode: u32,
    uid: u32,
    gid: u32,
    size: u32,
    sha1: [u8; SHA1_LEN],
}

impl Entry {
    fn new(path: &[u8], file: &FileState, blob: Blob, stat: &DirStat) -> Self {
        Entry {
            path: path.to_vec(),
            ctime: split_ns(file.ctime_ns),
            mtime: split_ns(file.mtime_ns),
            dev: stat.dev,
            ino: file.inode as u32,
            mode: git_mode(file.kind),
            uid: stat.uid,
            gid: stat.gid,
            size: blob.size,
            sha1: blob.sha1,
        }
    }

    /// Whether this entry was written for `file` as it's recorded now, so
    /// its blob ID still holds.
    fn matches(&self, file: &FileState) -> bool {
        self.ctime == split_ns(file.ctime_ns)
            && self.mtime == split_ns(file.mtime_ns)
            && self.ino == file.inode as u32
            && (file.kind == EntryKind::Symlink || self.size == file.size as u32)
            && self.mode == git_mode(file.kind)
    }
}

fn split_ns(ns: i64) -> (u32, u32) {
    let secs = ns.div_euclid(1_000_000_000);
    let nanos = ns.rem_euclid(1_000_000_000);
    (secs as u32, nanos as u32)
}

fn git_mode(kind: EntryKind) -> u32 {
    match kind {
        EntryKind::Executable | EntryKind::LargeExecutable => 0o100755,
        EntryKind::Symlink => 0o120000,
        EntryKind::File | EntryKind::LargeFile | EntryKind::Tree => 0o100644,
    }
}

/// A version 2 index of `entries`, which must be sorted by path.
fn encode(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"DIRC");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        let start = out.len();
        let fields = [
            entry.ctime.0,
            entry.ctime.1,
            entry.mtime.0,
            entry.mtime.1,
            entry.dev,
            entry.ino,
            entry.mode,
            entry.uid,
            entry.gid,
            entry.size,
        ];
        for field in fields {
            out.extend_from_slice(&field.to_be_bytes());
        }
        out.extend_from_slice(&entry.sha1);
        let flags = entry.path.len().min(0xFFF) as u16;
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&entry.path);
        // One to eight NULs, ending the entry on a multiple of eight bytes.
        let len = out.len() - start;
        out.resize(start + (len / 8 + 1) * 8, 0);
    }
    let checksum: [u8; SHA1_LEN] = Sha1::digest(&out).into();
    out.extend_from_slice(&checksum);
    out
}

/// The tree `.git/index` lists, if butter wrote it last: what
/// [`LISTED_FILE`] says, if the index's checksum, its last bytes, still
/// matches.
fn listed_tree(git_dir: &Path) -> Option<ObjectId> {
    use std::io::{Seek, SeekFrom};

    let listed = fs::read_to_string(git_dir.join(LISTED_FILE)).ok()?;
    let (tree, checksum) = listed.trim_end().split_once(' ')?;
    let mut index = File::open(git_dir.join("index")).ok()?;
    index.seek(SeekFrom::End(-(SHA1_LEN as i64))).ok()?;
    let mut tail = [0; SHA1_LEN];
    index.read_exact(&mut tail).ok()?;
    (hex(&tail) == checksum).then(|| ObjectId::from_hex(tree))?
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The entries of a version 2 or 3 index, by path. Anything else, or a
/// damaged index, reads as none, which only costs rehashing.
fn read_entries(path: &Path) -> Option<HashMap<Vec<u8>, Entry>> {
    let data = fs::read(path).ok()?;
    if data.len() < 12 + SHA1_LEN || &data[..4] != b"DIRC" {
        return None;
    }
    let (body, checksum) = data.split_at(data.len() - SHA1_LEN);
    if Sha1::digest(body).as_slice() != checksum {
        return None;
    }
    let version = u32::from_be_bytes(data[4..8].try_into().ok()?);
    if version != 2 && version != 3 {
        return None;
    }
    let count = u32::from_be_bytes(data[8..12].try_into().ok()?) as usize;
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?))
    };
    let mut entries = HashMap::with_capacity(count);
    let mut at = 12;
    for _ in 0..count {
        let fields: Vec<u32> = (0..10).map(|i| word(at + i * 4)).collect::<Option<_>>()?;
        let sha1: [u8; SHA1_LEN] = body.get(at + 40..at + 60)?.try_into().ok()?;
        let flags = u16::from_be_bytes(body.get(at + 60..at + 62)?.try_into().ok()?);
        // Version 3's extended flags add two bytes before the path.
        let path_start = at + ENTRY_LEN + if flags & 0x4000 != 0 { 2 } else { 0 };
        let path_len = body.get(path_start..)?.iter().position(|&byte| byte == 0)?;
        let path = body[path_start..path_start + path_len].to_vec();
        let len = path_start + path_len - at;
        at += (len / 8 + 1) * 8;
        let entry = Entry {
            path: path.clone(),
            ctime: (fields[0], fields[1]),
            mtime: (fields[2], fields[3]),
            dev: fields[4],
            ino: fields[5],
            mode: fields[6],
            uid: fields[7],
            gid: fields[8],
            size: fields[9],
            sha1,
        };
        entries.insert(path, entry);
    }
    Some(entries)
}

/// Replaces `.git/index` under Git's own lock, `index.lock`, so Git never
/// sees it half written and never writes it at the same time.
fn write_locked(git_dir: &Path, data: &[u8]) -> Result<()> {
    let lock_path = git_dir.join("index.lock");
    let index_path = git_dir.join("index");
    let mut lock = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(Error::Git(format!(
                "not listing files in {}: Git is using its index; if no Git command is \
                 running, delete {}",
                git_dir.display(),
                lock_path.display()
            )));
        }
        Err(err) => return Err(io_error(format!("writing {}", lock_path.display()))(err)),
    };
    let written = lock
        .write_all(data)
        .and_then(|()| lock.sync_all())
        .and_then(|()| fs::rename(&lock_path, &index_path));
    if written.is_err() {
        let _ = fs::remove_file(&lock_path);
    }
    written.map_err(io_error(format!("writing {}", index_path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, size: u32) -> Entry {
        Entry {
            path: path.as_bytes().to_vec(),
            ctime: (1, 2),
            mtime: (3, 4),
            dev: 5,
            ino: 6,
            mode: 0o100644,
            uid: 7,
            gid: 8,
            size,
            sha1: [9; SHA1_LEN],
        }
    }

    #[test]
    fn entries_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        // Path lengths that end an entry one byte short of, on, and past a
        // multiple of eight.
        let entries = vec![entry("a", 1), entry("bcdefgh", 2), entry("dir/file.txt", 3)];
        fs::write(&path, encode(&entries)).unwrap();

        let read = read_entries(&path).unwrap();
        assert_eq!(read.len(), 3);
        for entry in &entries {
            assert_eq!(&read[&entry.path], entry);
        }
    }

    #[test]
    fn damaged_index_reads_as_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut data = encode(&[entry("a", 1)]);
        data[20] ^= 1;
        fs::write(&path, data).unwrap();

        assert!(read_entries(&path).is_none());
    }

    #[test]
    fn negative_times_split_into_seconds_and_nanoseconds() {
        assert_eq!(split_ns(1_500_000_000), (1, 500_000_000));
        assert_eq!(split_ns(-1), (u32::MAX, 999_999_999));
    }
}
