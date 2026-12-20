//! The record of what the files on disk were last snapshotted or checked out
//! as. Comparing a file's metadata with this record tells a snapshot whether
//! it needs to read the file again.
//!
//! It's kept in two files in `working_copy`, so a snapshot that a watcher
//! says touched a few files reads and writes only a little:
//!
//! - A base, `base-<random>`: every tracked file, sorted by path, as a table
//!   of fixed-width entries followed by the paths. A lookup binary-searches
//!   it with a few positioned reads instead of reading it whole. A base is
//!   never changed once written.
//! - `state`: the commit and tree the files belong to, the base's name, and
//!   the entries that changed since the base was written. It's small, and
//!   replaced whole on each save. Once it holds many changes, the next save
//!   writes a new base instead.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use butter_store::durable::{random_name, write_atomic};
use butter_store::encoding::{DecodeError, Reader, Writer};
use butter_store::object::validate_name;
use butter_store::sys::read_exact_at;
use butter_store::{EntryKind, ObjectId};

use crate::error::{Error, Result, io_error};
use crate::tree::MAX_PATH_LEN;

/// Version 3 was a development form with another layout, which no longer
/// loads.
const FORMAT_VERSION: u8 = 5;

/// Version 4 had no index of hard-linked files. It still loads, finding a
/// linked file's other names by reading the base, until a save writes a new
/// base.
const FORMAT_VERSION_WITHOUT_LINKED_INDEX: u8 = 4;

/// The most hard-linked files `state` lists, which keeps it small, since
/// it's rewritten on every save. Past it, finding a linked file's other
/// names reads the base.
const MAX_LINKED: usize = 1024;

/// Version 2 kept every entry in `state` itself. It still loads, and the
/// next save writes the current form.
const FORMAT_VERSION_WHOLE: u8 = 2;

/// Version 1 had no change times either. Its entries load with a change
/// time of zero, which never matches, so the next snapshot rereads every
/// file once.
const FORMAT_VERSION_WITHOUT_CTIME: u8 = 1;

/// How many changed entries `state` holds before a save writes a new base.
const MAX_CHANGES: usize = 4096;

/// What a base file starts with: this, the entry count, the paths' length,
/// and a BLAKE3 hash of the rest, which loading the whole base checks.
const BASE_MAGIC: &[u8; 8] = b"BTRWCB02";
const BASE_HEADER_LEN: u64 = 56;
const BASE_ENTRY_LEN: u64 = 80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ns: i64,
    /// When the file's metadata last changed. Unlike the modification time,
    /// no process can set it back, so it catches edits that hide their
    /// modification time.
    pub ctime_ns: i64,
    pub inode: u64,
    pub id: ObjectId,
    /// Whether the file had other names, as hard links, when it was
    /// recorded. Removing it then means checking those names too.
    pub linked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// The commit the files on disk belong to.
    pub commit_id: ObjectId,
    /// The tree the files on disk matched when this state was saved.
    pub tree_id: ObjectId,
    /// When the files were last examined, in nanoseconds since the epoch.
    pub snapshot_time_ns: i64,
    /// Tracked files by path, with `/` between components.
    pub files: BTreeMap<Vec<u8>, FileState>,
}

fn state_dir(workspace_dir: &Path) -> PathBuf {
    workspace_dir.join("working_copy")
}

fn state_path(workspace_dir: &Path) -> PathBuf {
    state_dir(workspace_dir).join("state")
}

fn damaged(path: &Path, err: impl std::fmt::Display) -> Error {
    Error::Damaged(format!("{} is invalid: {err}", path.display()))
}

/// What `state` holds.
struct Header {
    commit_id: ObjectId,
    tree_id: ObjectId,
    snapshot_time_ns: i64,
    /// The base's file name, or empty for none.
    base: String,
    /// Entries changed since the base: a file's state, or `None` for one no
    /// longer tracked.
    changes: BTreeMap<Vec<u8>, Option<FileState>>,
    /// Every tracked file recorded as hard-linked, with its inode, so its
    /// other names are found without reading the base; `None` if there are
    /// too many, or it isn't known.
    linked: Option<BTreeMap<Vec<u8>, u64>>,
    /// Whether it's from a version without that index, so the next save
    /// writes a new base with one.
    without_linked_index: bool,
}

/// The index of hard-linked files among `files`, unless there are too many.
fn linked_index<'a>(
    files: impl Iterator<Item = (&'a Vec<u8>, &'a FileState)>,
) -> Option<BTreeMap<Vec<u8>, u64>> {
    let mut linked = BTreeMap::new();
    for (path, file) in files {
        if file.linked {
            linked.insert(path.clone(), file.inode);
            if linked.len() > MAX_LINKED {
                return None;
            }
        }
    }
    Some(linked)
}

/// `state` in either form: a header, or an older whole state.
enum Saved {
    Header(Header),
    Whole(State),
}

fn write_file_state(w: &mut Writer, file: &FileState) {
    w.u8(file.kind.tag());
    w.u64(file.size);
    w.i64(file.mtime_ns);
    w.i64(file.ctime_ns);
    w.u64(file.inode);
    w.object_id(&file.id);
    w.u8(u8::from(file.linked));
}

/// Reads a file's state. Versions before 3 didn't record links, so their
/// files count as linked until a scan looks at them.
fn read_file_state(r: &mut Reader, version: u8) -> std::result::Result<FileState, DecodeError> {
    let kind = EntryKind::from_tag(r.u8()?).ok_or_else(|| DecodeError::new("unknown file kind"))?;
    Ok(FileState {
        kind,
        size: r.u64()?,
        mtime_ns: r.i64()?,
        ctime_ns: if version >= FORMAT_VERSION_WHOLE {
            r.i64()?
        } else {
            0
        },
        inode: r.u64()?,
        id: r.object_id()?,
        linked: if version >= FORMAT_VERSION_WITHOUT_LINKED_INDEX {
            r.u8()? != 0
        } else {
            true
        },
    })
}

/// Whether `path` is one a working copy can track: `/`-separated names
/// butter can store, none reserved, within the length limit. Paths from a
/// damaged or planted state must not reach outside the working copy.
fn is_valid_path(path: &[u8]) -> bool {
    path.len() <= MAX_PATH_LEN
        && path
            .split(|&byte| byte == b'/')
            .all(|name| validate_name(name).is_ok())
}

/// Reads a regular file whole, never through a symlink and never blocking
/// on something that isn't a file, such as a FIFO planted in its place.
fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = open_regular(path)?;
    let len = file.metadata()?.len();
    let mut data = Vec::new();
    data.try_reserve_exact(usize::try_from(len).map_err(io::Error::other)?)
        .map_err(io::Error::other)?;
    file.read_to_end(&mut data)?;
    Ok(data)
}

/// Opens a regular file for reading, never through a symlink and never
/// blocking.
fn open_regular(path: &Path) -> io::Result<File> {
    let file = crate::sys::open_no_follow(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("it isn't a regular file"));
    }
    Ok(file)
}

/// Whether `name` could be a base file's name, so a damaged `state` can't
/// point outside `working_copy`.
fn is_base_name(name: &str) -> bool {
    name.strip_prefix("base-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

impl Header {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        w.object_id(&self.commit_id);
        w.object_id(&self.tree_id);
        w.i64(self.snapshot_time_ns);
        w.str(&self.base);
        w.length(self.changes.len());
        for (path, change) in &self.changes {
            w.bytes(path);
            match change {
                Some(file) => {
                    w.u8(1);
                    write_file_state(&mut w, file);
                }
                None => w.u8(0),
            }
        }
        match &self.linked {
            Some(linked) => {
                w.u8(1);
                w.length(linked.len());
                for (path, inode) in linked {
                    w.bytes(path);
                    w.u64(*inode);
                }
            }
            None => w.u8(0),
        }
        w.into_bytes()
    }

    fn save(&self, workspace_dir: &Path) -> Result<()> {
        let path = state_path(workspace_dir);
        write_atomic(&path, &self.encode()).map_err(io_error(format!("writing {}", path.display())))
    }
}

fn decode_saved(data: &[u8]) -> std::result::Result<Saved, DecodeError> {
    let mut r = Reader::new(data);
    let version = r.u8()?;
    let commit_id = r.object_id()?;
    let tree_id = r.object_id()?;
    let snapshot_time_ns = r.i64()?;
    let saved = match version {
        FORMAT_VERSION | FORMAT_VERSION_WITHOUT_LINKED_INDEX => {
            let base = r.str()?.to_owned();
            if !base.is_empty() && !is_base_name(&base) {
                return Err(DecodeError::new("a bad base name"));
            }
            let count = r.length()?;
            let mut changes = BTreeMap::new();
            for _ in 0..count {
                let path = r.bytes()?.to_vec();
                if !is_valid_path(&path) {
                    return Err(DecodeError::new("an invalid path"));
                }
                let change = match r.u8()? {
                    0 => None,
                    1 => Some(read_file_state(&mut r, version)?),
                    _ => return Err(DecodeError::new("a bad change marker")),
                };
                changes.insert(path, change);
            }
            let linked = if version == FORMAT_VERSION_WITHOUT_LINKED_INDEX {
                None
            } else {
                match r.u8()? {
                    0 => None,
                    1 => {
                        let count = r.length()?;
                        if count > MAX_LINKED {
                            return Err(DecodeError::new("too many linked files"));
                        }
                        let mut linked = BTreeMap::new();
                        for _ in 0..count {
                            let path = r.bytes()?.to_vec();
                            if !is_valid_path(&path) {
                                return Err(DecodeError::new("an invalid path"));
                            }
                            if linked.insert(path, r.u64()?).is_some() {
                                return Err(DecodeError::new("a linked file listed twice"));
                            }
                        }
                        Some(linked)
                    }
                    _ => return Err(DecodeError::new("a bad linked-files marker")),
                }
            };
            Saved::Header(Header {
                commit_id,
                tree_id,
                snapshot_time_ns,
                base,
                changes,
                linked,
                without_linked_index: version == FORMAT_VERSION_WITHOUT_LINKED_INDEX,
            })
        }
        FORMAT_VERSION_WHOLE | FORMAT_VERSION_WITHOUT_CTIME => {
            let count = r.length()?;
            let mut files = BTreeMap::new();
            for _ in 0..count {
                let path = r.bytes()?.to_vec();
                let file = read_file_state(&mut r, version)?;
                // Names reserved or limited since: no scan finds them, so
                // they're no longer tracked, as a rebuilt tree would have it.
                if is_valid_path(&path) {
                    files.insert(path, file);
                }
            }
            Saved::Whole(State {
                commit_id,
                tree_id,
                snapshot_time_ns,
                files,
            })
        }
        version => {
            return Err(DecodeError::new(format!(
                "unsupported format version {version}"
            )));
        }
    };
    r.finish()?;
    Ok(saved)
}

fn load_saved(workspace_dir: &Path) -> Result<Saved> {
    let path = state_path(workspace_dir);
    let data = read_regular(&path).map_err(io_error(format!("reading {}", path.display())))?;
    decode_saved(&data).map_err(|err| damaged(&path, err))
}

/// A base file, read an entry at a time.
struct Base {
    path: PathBuf,
    file: File,
    count: u64,
    paths_len: u64,
}

impl Base {
    fn open(workspace_dir: &Path, name: &str) -> Result<Base> {
        let path = state_dir(workspace_dir).join(name);
        let file = open_regular(&path).map_err(io_error(format!("reading {}", path.display())))?;
        let mut header = [0u8; BASE_HEADER_LEN as usize];
        read_exact_at(&file, &mut header, 0).map_err(|err| damaged(&path, err))?;
        let number =
            |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().expect("8 bytes"));
        let (count, paths_len) = (number(8), number(16));
        let len = file
            .metadata()
            .map_err(io_error(format!("reading {}", path.display())))?
            .len();
        let expected = count
            .checked_mul(BASE_ENTRY_LEN)
            .and_then(|table| table.checked_add(BASE_HEADER_LEN))
            .and_then(|end| end.checked_add(paths_len));
        let paths_fit = count
            .checked_mul(MAX_PATH_LEN as u64)
            .is_some_and(|most| paths_len <= most);
        if &header[..8] != BASE_MAGIC || expected != Some(len) || !paths_fit {
            return Err(damaged(&path, "its header doesn't match its size"));
        }
        Ok(Base {
            path,
            file,
            count,
            paths_len,
        })
    }

    fn write(workspace_dir: &Path, files: &BTreeMap<Vec<u8>, FileState>) -> Result<String> {
        let name = format!("base-{}", random_name());
        let mut table = Vec::with_capacity(files.len() * BASE_ENTRY_LEN as usize);
        let mut paths = Vec::new();
        for (path, file) in files {
            table.extend_from_slice(&(paths.len() as u64).to_le_bytes());
            table.extend_from_slice(&(path.len() as u32).to_le_bytes());
            table.extend_from_slice(&[file.kind.tag(), u8::from(file.linked), 0, 0]);
            table.extend_from_slice(&file.size.to_le_bytes());
            table.extend_from_slice(&file.mtime_ns.to_le_bytes());
            table.extend_from_slice(&file.ctime_ns.to_le_bytes());
            table.extend_from_slice(&file.inode.to_le_bytes());
            table.extend_from_slice(file.id.as_bytes());
            paths.extend_from_slice(path);
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(&table);
        hasher.update(&paths);
        let mut data = Vec::with_capacity(BASE_HEADER_LEN as usize + table.len() + paths.len());
        data.extend_from_slice(BASE_MAGIC);
        data.extend_from_slice(&(files.len() as u64).to_le_bytes());
        data.extend_from_slice(&(paths.len() as u64).to_le_bytes());
        data.extend_from_slice(hasher.finalize().as_bytes());
        data.extend_from_slice(&table);
        data.extend_from_slice(&paths);
        let path = state_dir(workspace_dir).join(&name);
        write_atomic(&path, &data).map_err(io_error(format!("writing {}", path.display())))?;
        Ok(name)
    }

    /// Entry `index`: its path and state.
    fn entry(&self, index: u64) -> Result<(Vec<u8>, FileState)> {
        let mut raw = [0u8; BASE_ENTRY_LEN as usize];
        read_exact_at(
            &self.file,
            &mut raw,
            BASE_HEADER_LEN + index * BASE_ENTRY_LEN,
        )
        .map_err(|err| damaged(&self.path, err))?;
        let (path, file) = self.decode_entry(&raw, None)?;
        Ok((path, file))
    }

    /// An entry's path and state, reading the path from `paths` if given.
    fn decode_entry(&self, raw: &[u8], paths: Option<&[u8]>) -> Result<(Vec<u8>, FileState)> {
        let u64_at = |at: usize| u64::from_le_bytes(raw[at..at + 8].try_into().expect("8 bytes"));
        let offset = u64_at(0);
        let len = u64::from(u32::from_le_bytes(raw[8..12].try_into().expect("4 bytes")));
        if len > MAX_PATH_LEN as u64
            || offset
                .checked_add(len)
                .is_none_or(|end| end > self.paths_len)
        {
            return Err(damaged(&self.path, "an entry's path is out of range"));
        }
        let kind = EntryKind::from_tag(raw[12])
            .ok_or_else(|| damaged(&self.path, "an unknown file kind"))?;
        let path = match paths {
            Some(paths) => paths[offset as usize..(offset + len) as usize].to_vec(),
            None => {
                let mut path = vec![0; len as usize];
                let at = BASE_HEADER_LEN + self.count * BASE_ENTRY_LEN + offset;
                read_exact_at(&self.file, &mut path, at).map_err(|err| damaged(&self.path, err))?;
                path
            }
        };
        if !is_valid_path(&path) {
            return Err(damaged(&self.path, "an entry's path is invalid"));
        }
        let file = FileState {
            kind,
            size: u64_at(16),
            mtime_ns: u64_at(24) as i64,
            ctime_ns: u64_at(32) as i64,
            inode: u64_at(40),
            id: ObjectId::from_bytes(raw[48..80].try_into().expect("32 bytes")),
            linked: raw[13] & 1 != 0,
        };
        Ok((path, file))
    }

    /// The index of the first entry whose path isn't less than `path`.
    fn lower_bound(&self, path: &[u8]) -> Result<u64> {
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.entry(middle)?.0.as_slice() < path {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    /// The entries whose inode is in `inodes`. Reads the whole table, but
    /// decodes only those.
    fn with_inodes(&self, inodes: &HashSet<u64>) -> Result<Vec<(Vec<u8>, FileState)>> {
        let table_len = self.count * BASE_ENTRY_LEN;
        let mut table = Vec::new();
        usize::try_from(table_len)
            .ok()
            .and_then(|len| table.try_reserve_exact(len).ok())
            .ok_or_else(|| damaged(&self.path, "it's too large to read"))?;
        table.resize(table_len as usize, 0);
        read_exact_at(&self.file, &mut table, BASE_HEADER_LEN)
            .map_err(|err| damaged(&self.path, err))?;
        let (entries, _) = table.as_chunks::<{ BASE_ENTRY_LEN as usize }>();
        entries
            .iter()
            .filter(|raw| {
                inodes.contains(&u64::from_le_bytes(
                    raw[40..48].try_into().expect("8 bytes"),
                ))
            })
            .map(|raw| self.decode_entry(raw, None))
            .collect()
    }

    /// Every entry, read whole. Checks the base matches its hash, and the
    /// entries are sorted with no duplicates.
    fn all(&self) -> Result<Vec<(Vec<u8>, FileState)>> {
        let len = BASE_HEADER_LEN + self.count * BASE_ENTRY_LEN + self.paths_len;
        let mut data = Vec::new();
        usize::try_from(len)
            .ok()
            .and_then(|len| data.try_reserve_exact(len).ok())
            .ok_or_else(|| damaged(&self.path, "it's too large to read"))?;
        data.resize(len as usize, 0);
        read_exact_at(&self.file, &mut data, 0).map_err(|err| damaged(&self.path, err))?;
        if blake3::hash(&data[BASE_HEADER_LEN as usize..]).as_bytes()[..] != data[24..56] {
            return Err(damaged(&self.path, "its contents don't match its hash"));
        }
        let table_end = (BASE_HEADER_LEN + self.count * BASE_ENTRY_LEN) as usize;
        if data.len() < table_end {
            return Err(damaged(&self.path, "it's shorter than its table"));
        }
        let paths = &data[table_end..];
        let mut entries: Vec<(Vec<u8>, FileState)> = Vec::with_capacity(self.count as usize);
        let (table, _) =
            data[BASE_HEADER_LEN as usize..table_end].as_chunks::<{ BASE_ENTRY_LEN as usize }>();
        for raw in table {
            let entry = self.decode_entry(raw, Some(paths))?;
            if entries.last().is_some_and(|(last, _)| *last >= entry.0) {
                return Err(damaged(&self.path, "its entries are out of order"));
            }
            entries.push(entry);
        }
        Ok(entries)
    }
}

/// Whether the saved state is in the current form, which snapshots can
/// read a little of. Reads only its first byte.
pub fn is_current_form(workspace_dir: &Path) -> bool {
    use std::io::Read;
    let mut version = [0u8; 1];
    File::open(state_path(workspace_dir))
        .and_then(|mut file| file.read_exact(&mut version))
        .is_ok_and(|()| version[0] == FORMAT_VERSION)
}

impl State {
    pub fn new(commit_id: ObjectId, tree_id: ObjectId) -> Self {
        Self {
            commit_id,
            tree_id,
            snapshot_time_ns: 0,
            files: BTreeMap::new(),
        }
    }

    /// Loads every entry.
    pub fn load(workspace_dir: &Path) -> Result<Self> {
        match load_saved(workspace_dir)? {
            Saved::Whole(state) => Ok(state),
            Saved::Header(header) => {
                let mut files: BTreeMap<Vec<u8>, FileState> = if header.base.is_empty() {
                    BTreeMap::new()
                } else {
                    Base::open(workspace_dir, &header.base)?
                        .all()?
                        .into_iter()
                        .collect()
                };
                for (path, change) in header.changes {
                    match change {
                        Some(file) => files.insert(path, file),
                        None => files.remove(&path),
                    };
                }
                Ok(State {
                    commit_id: header.commit_id,
                    tree_id: header.tree_id,
                    snapshot_time_ns: header.snapshot_time_ns,
                    files,
                })
            }
        }
    }

    /// Saves every entry: a new base, then `state` naming it.
    pub fn save(&self, workspace_dir: &Path) -> Result<()> {
        let dir = state_dir(workspace_dir);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(io_error(format!("creating {}", dir.display()))(err)),
        }
        let base = Base::write(workspace_dir, &self.files)?;
        Header {
            commit_id: self.commit_id,
            tree_id: self.tree_id,
            snapshot_time_ns: self.snapshot_time_ns,
            base: base.clone(),
            changes: BTreeMap::new(),
            linked: linked_index(self.files.iter()),
            without_linked_index: false,
        }
        .save(workspace_dir)?;
        remove_other_bases(workspace_dir, &base);
        Ok(())
    }
}

/// Removes base files `state` no longer names, such as ones a crash left.
fn remove_other_bases(workspace_dir: &Path, keep: &str) {
    let Ok(entries) = fs::read_dir(state_dir(workspace_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_base_name(&name) && name != keep {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// What a partial scan needs from the saved state: the tree, the time,
/// and the entries at and under a few paths.
pub trait PreviousState {
    fn tree_id(&self) -> ObjectId;
    fn snapshot_time_ns(&self) -> i64;
    /// The tracked files at `path` and under it.
    fn under(&self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, FileState>>;
    /// Every tracked file whose inode is in `inodes`. `vouched` gives, for
    /// inodes found through a name recorded as linked, how many names the
    /// file has now.
    fn with_inodes(
        &self,
        inodes: &HashSet<u64>,
        vouched: &HashMap<u64, u64>,
    ) -> Result<BTreeMap<Vec<u8>, FileState>>;
}

impl PreviousState for State {
    fn tree_id(&self) -> ObjectId {
        self.tree_id
    }

    fn snapshot_time_ns(&self) -> i64 {
        self.snapshot_time_ns
    }

    fn under(&self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, FileState>> {
        let mut prefix = path.to_vec();
        prefix.push(b'/');
        let mut found: BTreeMap<Vec<u8>, FileState> = self
            .files
            .range(prefix.clone()..)
            .take_while(|(found, _)| found.starts_with(&prefix))
            .map(|(found, file)| (found.clone(), file.clone()))
            .collect();
        if let Some(file) = self.files.get(path) {
            found.insert(path.to_vec(), file.clone());
        }
        Ok(found)
    }

    fn with_inodes(
        &self,
        inodes: &HashSet<u64>,
        _vouched: &HashMap<u64, u64>,
    ) -> Result<BTreeMap<Vec<u8>, FileState>> {
        Ok(self
            .files
            .iter()
            .filter(|(_, file)| inodes.contains(&file.inode))
            .map(|(path, file)| (path.clone(), file.clone()))
            .collect())
    }
}

impl PreviousState for StateIndex {
    fn tree_id(&self) -> ObjectId {
        self.tree_id
    }

    fn snapshot_time_ns(&self) -> i64 {
        self.snapshot_time_ns
    }

    fn under(&self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, FileState>> {
        StateIndex::under(self, path)
    }

    fn with_inodes(
        &self,
        inodes: &HashSet<u64>,
        vouched: &HashMap<u64, u64>,
    ) -> Result<BTreeMap<Vec<u8>, FileState>> {
        StateIndex::with_inodes(self, inodes, vouched)
    }
}

/// The saved state, read only as far as needed: lookups read a few entries
/// of the base. For snapshots that a watcher says touched a few files.
pub struct StateIndex {
    pub commit_id: ObjectId,
    pub tree_id: ObjectId,
    pub snapshot_time_ns: i64,
    base_name: String,
    base: Option<Base>,
    changes: BTreeMap<Vec<u8>, Option<FileState>>,
    linked: Option<BTreeMap<Vec<u8>, u64>>,
    without_linked_index: bool,
}

impl StateIndex {
    /// Opens the saved state, or returns `None` if it's in an older form,
    /// which only [`State::load`] reads.
    pub fn open(workspace_dir: &Path) -> Result<Option<StateIndex>> {
        let Saved::Header(header) = load_saved(workspace_dir)? else {
            return Ok(None);
        };
        let base = if header.base.is_empty() {
            None
        } else {
            Some(Base::open(workspace_dir, &header.base)?)
        };
        Ok(Some(StateIndex {
            commit_id: header.commit_id,
            tree_id: header.tree_id,
            snapshot_time_ns: header.snapshot_time_ns,
            base_name: header.base,
            base,
            changes: header.changes,
            linked: header.linked,
            without_linked_index: header.without_linked_index,
        }))
    }

    /// The tracked file at `path`, if there is one.
    pub fn get(&self, path: &[u8]) -> Result<Option<FileState>> {
        if let Some(change) = self.changes.get(path) {
            return Ok(change.clone());
        }
        match &self.base {
            Some(base) => self.base_get(base, path),
            None => Ok(None),
        }
    }

    /// The tracked files at `path` and under it.
    pub fn under(&self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, FileState>> {
        let mut prefix = path.to_vec();
        prefix.push(b'/');
        let mut found = BTreeMap::new();
        if let Some(base) = &self.base {
            if let Some(file) = self.base_get(base, path)? {
                found.insert(path.to_vec(), file);
            }
            // `a.txt` sorts between `a` and `a/`, so what's under `a` starts
            // at `a/`.
            let mut index = base.lower_bound(&prefix)?;
            while index < base.count {
                let (found_path, file) = base.entry(index)?;
                if !found_path.starts_with(&prefix) {
                    break;
                }
                found.insert(found_path, file);
                index += 1;
            }
        }
        let below = self
            .changes
            .range(prefix.clone()..)
            .take_while(|(changed, _)| changed.starts_with(&prefix));
        let at = self.changes.get_key_value(path);
        for (changed, change) in at.into_iter().chain(below) {
            match change {
                Some(file) => found.insert(changed.clone(), file.clone()),
                None => found.remove(changed),
            };
        }
        Ok(found)
    }

    fn base_get(&self, base: &Base, path: &[u8]) -> Result<Option<FileState>> {
        let index = base.lower_bound(path)?;
        if index < base.count {
            let (found, file) = base.entry(index)?;
            if found == path {
                return Ok(Some(file));
            }
        }
        Ok(None)
    }

    /// Every tracked file whose inode is in `inodes`.
    ///
    /// The index of linked files answers if, for every inode, the file was
    /// found through a name recorded as linked, and the index lists at
    /// least as many names for it as the file has now, in `vouched`. Then
    /// none can be missing: inode numbers alone repeat across devices, and
    /// a name recorded alone may since have been linked. Otherwise, such as
    /// for a name just linked, it reads the base.
    pub fn with_inodes(
        &self,
        inodes: &HashSet<u64>,
        vouched: &HashMap<u64, u64>,
    ) -> Result<BTreeMap<Vec<u8>, FileState>> {
        if let Some(linked) = &self.linked {
            let mut listed: HashMap<u64, u64> = HashMap::new();
            for inode in linked.values() {
                *listed.entry(*inode).or_default() += 1;
            }
            let complete = inodes.iter().all(|inode| {
                vouched
                    .get(inode)
                    .is_some_and(|names| listed.get(inode).is_some_and(|count| count >= names))
            });
            if complete {
                let mut found = BTreeMap::new();
                for (path, inode) in linked {
                    if inodes.contains(inode)
                        && let Some(file) = self.get(path)?
                        && file.inode == *inode
                    {
                        found.insert(path.clone(), file);
                    }
                }
                return Ok(found);
            }
        }
        self.with_inodes_from_base(inodes)
    }

    fn with_inodes_from_base(&self, inodes: &HashSet<u64>) -> Result<BTreeMap<Vec<u8>, FileState>> {
        let mut found: BTreeMap<Vec<u8>, FileState> = match &self.base {
            Some(base) => base
                .with_inodes(inodes)?
                .into_iter()
                .filter(|(path, _)| !self.changes.contains_key(path))
                .collect(),
            None => BTreeMap::new(),
        };
        for (path, change) in &self.changes {
            if let Some(file) = change
                && inodes.contains(&file.inode)
            {
                found.insert(path.clone(), file.clone());
            }
        }
        Ok(found)
    }

    /// Saves the state with `changes` applied, and the given commit, tree,
    /// and time. Rewrites only `state`, until it holds many changes or was
    /// written without an index of hard-linked files; then it writes a new
    /// base.
    pub fn save(
        mut self,
        workspace_dir: &Path,
        commit_id: ObjectId,
        tree_id: ObjectId,
        snapshot_time_ns: i64,
        changes: BTreeMap<Vec<u8>, Option<FileState>>,
    ) -> Result<()> {
        if let Some(linked) = &mut self.linked {
            for (path, change) in &changes {
                linked.remove(path);
                if let Some(file) = change
                    && file.linked
                {
                    linked.insert(path.clone(), file.inode);
                }
            }
            if linked.len() > MAX_LINKED {
                self.linked = None;
            }
        }
        self.changes.extend(changes);
        if self.changes.len() > MAX_CHANGES || self.without_linked_index {
            let mut state = State::load(workspace_dir)?;
            for (path, change) in std::mem::take(&mut self.changes) {
                match change {
                    Some(file) => state.files.insert(path, file),
                    None => state.files.remove(&path),
                };
            }
            state.commit_id = commit_id;
            state.tree_id = tree_id;
            state.snapshot_time_ns = snapshot_time_ns;
            return state.save(workspace_dir);
        }
        Header {
            commit_id,
            tree_id,
            snapshot_time_ns,
            base: self.base_name,
            changes: self.changes,
            linked: self.linked,
            without_linked_index: false,
        }
        .save(workspace_dir)
    }
}

fn watch_token_path(workspace_dir: &Path) -> PathBuf {
    workspace_dir.join("working_copy").join("watch_token")
}

/// The watcher's token for when the files were last scanned, and when the
/// last full scan was, in seconds since the epoch, if there is one.
/// Anything unreadable counts as none, which means a full scan.
pub fn load_watch_token(workspace_dir: &Path) -> Option<(crate::watch::Token, u64)> {
    let text = fs::read_to_string(watch_token_path(workspace_dir)).ok()?;
    let mut fields = text.trim_end().split(' ');
    let (watcher, seq, full_scan) = (fields.next()?, fields.next()?, fields.next()?);
    let plain = !watcher.is_empty()
        && watcher.len() <= 64
        && watcher.bytes().all(|byte| byte.is_ascii_alphanumeric());
    let token = crate::watch::Token {
        watcher: plain.then(|| watcher.to_owned())?,
        seq: seq.parse().ok()?,
    };
    Some((token, full_scan.parse().ok()?))
}

/// Saves the watcher's token and when the last full scan was, or removes
/// them. Never written through a symlink, and not synced to disk: losing
/// it only costs a full scan.
pub fn save_watch_token(workspace_dir: &Path, token: Option<&crate::watch::Token>, full_scan: u64) {
    let path = watch_token_path(workspace_dir);
    let saved = token.is_some_and(|token| {
        let text = format!("{} {} {full_scan}\n", token.watcher, token.seq);
        let dir = path.parent().expect("the token path has a parent");
        crate::watch::write_private(dir, "watch_token", text.as_bytes())
    });
    if !saved {
        let _ = fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::new(ObjectId::from_bytes([1; 32]), ObjectId::from_bytes([2; 32]));
        state.snapshot_time_ns = 123;
        state.files.insert(
            b"src/main.rs".to_vec(),
            FileState {
                kind: EntryKind::Executable,
                size: 42,
                mtime_ns: -5,
                ctime_ns: 7,
                inode: 9,
                id: ObjectId::from_bytes([3; 32]),
                linked: false,
            },
        );
        state.save(dir.path()).unwrap();
        assert_eq!(State::load(dir.path()).unwrap(), state);

        // A version 1 state, which had no change times, still loads.
        let mut old = Writer::default();
        old.u8(FORMAT_VERSION_WITHOUT_CTIME);
        old.object_id(&state.commit_id);
        old.object_id(&state.tree_id);
        old.i64(state.snapshot_time_ns);
        old.length(1);
        old.bytes(b"src/main.rs");
        old.u8(EntryKind::Executable.tag());
        old.u64(42);
        old.i64(-5);
        old.u64(9);
        old.object_id(&ObjectId::from_bytes([3; 32]));
        fs::write(state_path(dir.path()), old.into_bytes()).unwrap();
        let loaded = State::load(dir.path()).unwrap();
        assert_eq!(loaded.files[&b"src/main.rs".to_vec()].ctime_ns, 0);
        assert_eq!(loaded.files[&b"src/main.rs".to_vec()].size, 42);

        fs::write(state_path(dir.path()), b"garbage").unwrap();
        assert!(matches!(State::load(dir.path()), Err(Error::Damaged(_))));
    }

    fn file(inode: u64, id: u8) -> FileState {
        FileState {
            kind: EntryKind::File,
            size: 1,
            mtime_ns: 2,
            ctime_ns: 3,
            inode,
            id: ObjectId::from_bytes([id; 32]),
            linked: false,
        }
    }

    fn state_with(paths: &[&str]) -> State {
        let mut state = State::new(ObjectId::from_bytes([1; 32]), ObjectId::from_bytes([2; 32]));
        for (index, path) in paths.iter().enumerate() {
            state
                .files
                .insert(path.as_bytes().to_vec(), file(index as u64, index as u8));
        }
        state
    }

    #[test]
    fn the_index_looks_up_paths_and_what_is_under_them() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with(&["a", "a.txt", "a/b", "a/c/d", "ab", "b"]);
        state.save(dir.path()).unwrap();
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert_eq!(index.get(b"a.txt").unwrap(), Some(file(1, 1)));
        assert_eq!(index.get(b"a/c").unwrap(), None);
        assert_eq!(index.get(b"zzz").unwrap(), None);
        let under: Vec<Vec<u8>> = index.under(b"a").unwrap().into_keys().collect();
        assert_eq!(under, [b"a".to_vec(), b"a/b".to_vec(), b"a/c/d".to_vec()]);
        assert!(index.under(b"c").unwrap().is_empty());
        let linked = index
            .with_inodes(&HashSet::from([2, 5]), &HashMap::new())
            .unwrap();
        assert_eq!(
            linked.into_keys().collect::<Vec<_>>(),
            [b"a/b".to_vec(), b"b".to_vec()]
        );
    }

    #[test]
    fn changes_go_in_state_until_there_are_many_then_in_a_new_base() {
        let dir = tempfile::tempdir().unwrap();
        let mut expected = state_with(&["a", "b", "c/d"]);
        expected.save(dir.path()).unwrap();
        let base_files = || -> Vec<String> {
            fs::read_dir(state_dir(dir.path()))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with("base-"))
                .collect()
        };
        let first_base = base_files();
        assert_eq!(first_base.len(), 1);

        let changes = BTreeMap::from([
            (b"b".to_vec(), None),
            (b"c/e".to_vec(), Some(file(9, 9))),
            (b"a".to_vec(), Some(file(8, 8))),
        ]);
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        let commit = ObjectId::from_bytes([7; 32]);
        index
            .save(dir.path(), commit, expected.tree_id, 5, changes)
            .unwrap();
        assert_eq!(base_files(), first_base, "only state was written");
        expected.commit_id = commit;
        expected.snapshot_time_ns = 5;
        expected.files.remove(b"b".as_slice());
        expected.files.insert(b"c/e".to_vec(), file(9, 9));
        expected.files.insert(b"a".to_vec(), file(8, 8));
        assert_eq!(State::load(dir.path()).unwrap(), expected);
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert_eq!(index.get(b"b").unwrap(), None);
        assert_eq!(index.get(b"a").unwrap(), Some(file(8, 8)));
        assert_eq!(index.under(b"c").unwrap().len(), 2);

        let many: BTreeMap<Vec<u8>, Option<FileState>> = (0..MAX_CHANGES as u64 + 1)
            .map(|n| (format!("many/{n}").into_bytes(), Some(file(n, 1))))
            .collect();
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        index
            .save(dir.path(), commit, expected.tree_id, 6, many.clone())
            .unwrap();
        let bases = base_files();
        assert_eq!(bases.len(), 1);
        assert_ne!(bases, first_base, "a new base replaced the old one");
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert!(index.changes.is_empty());
        assert_eq!(
            State::load(dir.path()).unwrap().files.len(),
            expected.files.len() + many.len()
        );
    }

    #[test]
    fn a_whole_state_from_before_loads_but_isnt_indexed() {
        let dir = tempfile::tempdir().unwrap();
        let mut whole = Writer::default();
        whole.u8(FORMAT_VERSION_WHOLE);
        whole.object_id(&ObjectId::from_bytes([1; 32]));
        whole.object_id(&ObjectId::from_bytes([2; 32]));
        whole.i64(0);
        whole.length(1);
        whole.bytes(b"a");
        let old = file(0, 0);
        whole.u8(old.kind.tag());
        whole.u64(old.size);
        whole.i64(old.mtime_ns);
        whole.i64(old.ctime_ns);
        whole.u64(old.inode);
        whole.object_id(&old.id);
        fs::create_dir(state_dir(dir.path())).unwrap();
        fs::write(state_path(dir.path()), whole.into_bytes()).unwrap();
        assert!(StateIndex::open(dir.path()).unwrap().is_none());
        // Version 2 didn't record links, so files count as linked until a
        // scan looks.
        let mut expected = state_with(&["a"]);
        expected.files.get_mut(b"a".as_slice()).unwrap().linked = true;
        assert_eq!(State::load(dir.path()).unwrap(), expected);
    }

    #[test]
    fn a_damaged_base_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        state_with(&["a", "b"]).save(dir.path()).unwrap();
        let base = fs::read_dir(state_dir(dir.path()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("base-")
            })
            .unwrap();
        let mut data = fs::read(&base).unwrap();
        data.truncate(data.len() - 1);
        fs::write(&base, data).unwrap();
        assert!(matches!(State::load(dir.path()), Err(Error::Damaged(_))));
        assert!(matches!(
            StateIndex::open(dir.path()),
            Err(Error::Damaged(_))
        ));
    }

    /// The only base file, and its bytes.
    fn base_of(dir: &Path) -> (PathBuf, Vec<u8>) {
        let base = fs::read_dir(state_dir(dir))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("base-")
            })
            .unwrap();
        let data = fs::read(&base).unwrap();
        (base, data)
    }

    #[test]
    fn a_base_that_doesnt_match_its_hash_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        state_with(&["a", "b"]).save(dir.path()).unwrap();
        let (base, mut data) = base_of(dir.path());
        // A size in the second entry, which lookups don't check.
        let at = (BASE_HEADER_LEN + BASE_ENTRY_LEN + 16) as usize;
        data[at] ^= 1;
        fs::write(&base, data).unwrap();
        assert!(matches!(State::load(dir.path()), Err(Error::Damaged(_))));
    }

    #[test]
    fn a_base_with_a_path_outside_the_working_copy_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        state_with(&["a/b"]).save(dir.path()).unwrap();
        let (base, mut data) = base_of(dir.path());
        let paths = (BASE_HEADER_LEN + BASE_ENTRY_LEN) as usize;
        data[paths..paths + 3].copy_from_slice(b"../");
        let hash = blake3::hash(&data[BASE_HEADER_LEN as usize..]);
        data[24..56].copy_from_slice(hash.as_bytes());
        fs::write(&base, data).unwrap();
        assert!(matches!(State::load(dir.path()), Err(Error::Damaged(_))));
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert!(matches!(index.get(b"x"), Err(Error::Damaged(_))));
    }

    #[test]
    // Windows files aren't sparse unless asked, so this would need the space.
    #[cfg(unix)]
    fn a_base_claiming_huge_paths_is_damaged_without_reading_them() {
        let dir = tempfile::tempdir().unwrap();
        state_with(&["a"]).save(dir.path()).unwrap();
        let (base, mut data) = base_of(dir.path());
        let huge: u64 = 1 << 42;
        data[16..24].copy_from_slice(&huge.to_le_bytes());
        fs::write(&base, &data).unwrap();
        // Sized to match, without using the space.
        let len = BASE_HEADER_LEN + BASE_ENTRY_LEN + huge;
        File::options()
            .write(true)
            .open(&base)
            .unwrap()
            .set_len(len)
            .unwrap();
        assert!(matches!(
            StateIndex::open(dir.path()),
            Err(Error::Damaged(_))
        ));
        assert!(matches!(State::load(dir.path()), Err(Error::Damaged(_))));
    }

    #[test]
    #[cfg(unix)]
    fn a_state_that_isnt_a_regular_file_fails_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        state_with(&["a"]).save(dir.path()).unwrap();
        let path = state_path(dir.path());
        fs::remove_file(&path).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        assert!(State::load(dir.path()).is_err());
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
        assert!(State::load(dir.path()).is_err());
    }

    fn linked_file(inode: u64, id: u8) -> FileState {
        FileState {
            linked: true,
            ..file(inode, id)
        }
    }

    #[test]
    fn hard_linked_files_are_found_from_the_index_and_it_follows_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with(&["a", "b", "c"]);
        state.files.insert(b"x".to_vec(), linked_file(50, 1));
        state.files.insert(b"y/x".to_vec(), linked_file(50, 1));
        state.save(dir.path()).unwrap();
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert_eq!(
            index.linked.as_ref().unwrap().keys().collect::<Vec<_>>(),
            [&b"x".to_vec(), &b"y/x".to_vec()]
        );
        let inodes = HashSet::from([50]);
        let both = HashMap::from([(50, 2)]);
        let from_index = index.with_inodes(&inodes, &both).unwrap();
        assert_eq!(from_index, index.with_inodes_from_base(&inodes).unwrap());
        assert_eq!(from_index.len(), 2);
        // An inode not found through a linked name reads the base.
        let mixed = HashSet::from([50, 1]);
        assert_eq!(index.with_inodes(&mixed, &both).unwrap().len(), 3);

        // A link made, one removed, and one recorded as no longer linked.
        let changes = BTreeMap::from([
            (b"z".to_vec(), Some(linked_file(60, 2))),
            (b"x".to_vec(), None),
            (b"y/x".to_vec(), Some(file(50, 1))),
        ]);
        let commit = state.commit_id;
        index
            .save(dir.path(), commit, state.tree_id, 1, changes)
            .unwrap();
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert_eq!(
            index.linked.as_ref().unwrap().clone(),
            BTreeMap::from([(b"z".to_vec(), 60)])
        );
        let inodes = HashSet::from([60]);
        assert_eq!(
            index
                .with_inodes(&inodes, &HashMap::from([(60, 1)]))
                .unwrap(),
            index.with_inodes_from_base(&inodes).unwrap()
        );
    }

    /// The same inode number on two devices, or a name recorded alone and
    /// linked since: the index lists fewer names than the file has, so the
    /// base is read and finds the one recorded alone.
    #[test]
    fn an_index_listing_fewer_names_than_the_file_has_reads_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with(&[]);
        state.files.insert(b"m1/p".to_vec(), linked_file(50, 1));
        state.files.insert(b"m2/q".to_vec(), file(50, 2));
        state.save(dir.path()).unwrap();
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        let inodes = HashSet::from([50]);
        let found = index
            .with_inodes(&inodes, &HashMap::from([(50, 2)]))
            .unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        let found = index
            .with_inodes(&inodes, &HashMap::from([(50, 1)]))
            .unwrap();
        assert_eq!(found.keys().collect::<Vec<_>>(), [&b"m1/p".to_vec()]);
    }

    #[test]
    fn too_many_hard_linked_files_fall_back_to_reading_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with(&[]);
        for n in 0..=MAX_LINKED as u64 {
            state
                .files
                .insert(format!("f{n}").into_bytes(), linked_file(n, 1));
        }
        state.save(dir.path()).unwrap();
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert!(index.linked.is_none());
        assert_eq!(
            index
                .with_inodes(&HashSet::from([7]), &HashMap::from([(7, 1)]))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn a_state_from_before_the_linked_index_gets_one_at_its_next_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with(&["a"]);
        state.files.insert(b"x".to_vec(), linked_file(50, 1));
        state.save(dir.path()).unwrap();
        // The same state as version 4 wrote it: no index at the end.
        let path = state_path(dir.path());
        let mut data = fs::read(&path).unwrap();
        let index_len = {
            let mut w = Writer::default();
            w.u8(1);
            w.length(1);
            w.bytes(b"x");
            w.u64(50);
            w.into_bytes().len()
        };
        data.truncate(data.len() - index_len);
        data[0] = FORMAT_VERSION_WITHOUT_LINKED_INDEX;
        fs::write(&path, data).unwrap();

        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert!(index.linked.is_none() && index.without_linked_index);
        assert_eq!(State::load(dir.path()).unwrap().files, state.files);
        index
            .save(
                dir.path(),
                state.commit_id,
                state.tree_id,
                1,
                BTreeMap::new(),
            )
            .unwrap();
        let index = StateIndex::open(dir.path()).unwrap().unwrap();
        assert_eq!(index.linked, Some(BTreeMap::from([(b"x".to_vec(), 50)])));
    }
}
