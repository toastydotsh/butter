//! The on-disk object store.
//!
//! Each object is a zstd-compressed file at `objects/<first 2 hex digits>/<rest>`.
//! New objects are first written to a staging directory in `tmp/` and only
//! move to `objects/` in [`Store::flush`], after their contents are durable. A
//! file in `objects/` is therefore always complete, even after a crash.
//!
//! Several processes can write at once, so each one stages into its own
//! directory and holds a lock on the `lock` file inside it while it runs. A
//! staging directory whose lock is free belongs to a process that stopped,
//! and [`Store::remove_stray_files`] deletes it.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::{self, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::durable::sync_dir;
use crate::durable::{random_suffix, sync_files};
use crate::encoding::DecodeError;
use crate::id::ObjectId;
use crate::object::{LargeMeta, ObjectKind, StoredObject};

/// zstd's fastest level. Snapshots hash and store every changed file, so
/// speed matters more than size here.
const COMPRESSION_LEVEL: i32 = 1;

/// Flushing this many objects or fewer syncs each one, rather than the whole
/// filesystem.
const FEW_OBJECTS: usize = 64;

/// The largest blob the store accepts.
pub const MAX_BLOB_SIZE: u64 = 4 << 30;

/// The largest tree, commit, view, or operation. They're small in practice,
/// so a lower limit keeps a hostile object from exhausting memory.
pub const MAX_METADATA_SIZE: u64 = 64 << 20;

fn max_size(kind: ObjectKind) -> u64 {
    match kind {
        ObjectKind::Blob => MAX_BLOB_SIZE,
        _ => MAX_METADATA_SIZE,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("object {0} is missing from the store")]
    NotFound(ObjectId),
    #[error("object {id} is corrupt: {reason}")]
    Corrupt { id: ObjectId, reason: String },
    #[error("object {id} is a {actual}, not a {expected}")]
    WrongKind {
        id: ObjectId,
        expected: &'static str,
        actual: &'static str,
    },
    #[error("a {kind} of {size} bytes is larger than the {max}-byte limit")]
    TooLarge {
        kind: &'static str,
        size: u64,
        max: u64,
    },
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

pub type Result<T> = std::result::Result<T, StoreError>;

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> StoreError {
    let context = context.into();
    move |source| StoreError::Io { context, source }
}

fn compress(kind: ObjectKind, body: &[u8]) -> io::Result<Vec<u8>> {
    let mut compressed = Vec::with_capacity(body.len() / 2 + 64);
    let mut encoder = zstd::Encoder::new(&mut compressed, COMPRESSION_LEVEL)?;
    encoder.write_all(&[kind.tag()])?;
    encoder.write_all(body)?;
    encoder.finish()?;
    Ok(compressed)
}

/// How old a staging directory without a lock file must be before cleanup
/// deletes it. A new directory briefly has no lock file while its process
/// creates one.
const UNLOCKED_STAGING_GRACE: std::time::Duration = std::time::Duration::from_secs(3600);

/// This process's staging directory, and the open, locked file that marks
/// it as in use.
struct Staging {
    dir: PathBuf,
    _lock: fs::File,
}

pub struct Store {
    objects_dir: PathBuf,
    /// Large files' contents, uncompressed, at `large/<2 hex digits>/<rest>`.
    large_dir: PathBuf,
    tmp_dir: PathBuf,
    staging: Mutex<Option<Staging>>,
    /// Objects written since the last flush, and where they wait in `tmp/`.
    staged: Mutex<HashMap<ObjectId, PathBuf>>,
    /// Blobs whose writes were skipped since the last [`Store::take_reused_blobs`],
    /// because the store already had them.
    reused_blobs: Mutex<Vec<ObjectId>>,
}

impl Store {
    /// Creates an empty store in `path`, which must not exist yet.
    pub fn init(path: &Path) -> Result<Self> {
        fs::create_dir(path).map_err(io_error(format!("creating {}", path.display())))?;
        for dir in ["objects", "tmp"] {
            let dir = path.join(dir);
            fs::create_dir(&dir).map_err(io_error(format!("creating {}", dir.display())))?;
        }
        Ok(Self::open(path))
    }

    pub fn open(path: &Path) -> Self {
        Self {
            objects_dir: path.join("objects"),
            large_dir: path.join("large"),
            tmp_dir: path.join("tmp"),
            staging: Mutex::new(None),
            staged: Mutex::new(HashMap::new()),
            reused_blobs: Mutex::new(Vec::new()),
        }
    }

    /// The blobs whose writes were skipped since the last call, because the
    /// store already had them. A removal may have deleted one since, so an
    /// operation about to refer to them checks.
    pub fn take_reused_blobs(&self) -> Vec<ObjectId> {
        let mut reused = self
            .reused_blobs
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *reused)
    }

    /// Puts back blobs [`Store::take_reused_blobs`] returned, when the
    /// operation that took them wasn't recorded.
    pub fn restore_reused_blobs(&self, blobs: Vec<ObjectId>) {
        let mut reused = self
            .reused_blobs
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        reused.extend(blobs);
    }

    /// Notes that something about to be recorded refers to `id`, already
    /// stored, so the operation checks a removal didn't delete it.
    pub fn note_reused(&self, kind: ObjectKind, id: ObjectId) {
        if kind == ObjectKind::Blob {
            let mut reused = self
                .reused_blobs
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            reused.push(id);
        }
    }

    fn large_path(&self, id: &ObjectId) -> PathBuf {
        let hex = id.to_hex();
        self.large_dir.join(&hex[..2]).join(&hex[2..])
    }

    /// Whether a large file's contents are stored here, as a regular file.
    pub fn contains_large(&self, id: &ObjectId) -> bool {
        fs::symlink_metadata(self.large_path(id)).is_ok_and(|metadata| metadata.is_file())
    }

    /// Stores a large file's contents from `reader`, as they are, durably,
    /// and returns their ID, the blob ID the same contents would have, and
    /// what their entry records. They replace any stored copy, so a damaged
    /// one is repaired.
    pub fn write_large_from(&self, reader: impl Read) -> Result<(ObjectId, LargeMeta)> {
        let (tmp, id, meta) = self.write_large_tmp(reader, u64::MAX)?;
        self.install_large(&tmp, &id, &meta)?;
        // A removal could delete them before the operation naming them is
        // recorded, which checks.
        self.note_reused(ObjectKind::Blob, id);
        Ok((id, meta))
    }

    /// Stores a large file's contents from `reader`, such as a download,
    /// only if they're at most `max` bytes and are what an entry with `id`
    /// and `meta` names; nothing else stored is touched otherwise. At most
    /// one byte more than the entry's size is read.
    pub fn write_large_expecting(
        &self,
        id: &ObjectId,
        meta: &LargeMeta,
        reader: impl Read,
        max: u64,
    ) -> Result<()> {
        if meta.size > max {
            return Err(StoreError::TooLarge {
                kind: "large file",
                size: meta.size,
                max,
            });
        }
        let (tmp, got, got_meta) = self.write_large_tmp(reader, meta.size)?;
        if got != *id || got_meta != *meta {
            let _ = fs::remove_file(&tmp);
            return Err(StoreError::Corrupt {
                id: *id,
                reason: "the contents received don't match its ID, size, and SHA-256".to_owned(),
            });
        }
        self.install_large(&tmp, id, meta)
    }

    /// Writes `reader` to a temporary file, at most `max` + 1 bytes, and
    /// returns it, the ID of what it holds, and their size and SHA-256.
    fn write_large_tmp(
        &self,
        reader: impl Read,
        max: u64,
    ) -> Result<(PathBuf, ObjectId, LargeMeta)> {
        let tmp = self
            .staging_dir()?
            .join(format!("large-{}", random_suffix()));
        let reader = reader.take(max.saturating_add(1));
        let result = (|| -> Result<(ObjectId, LargeMeta)> {
            let context = || format!("writing {}", tmp.display());
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(io_error(context()))?;
            let mut reader = LargeHasher::new(reader);
            let mut buffer = vec![0; 1 << 20];
            loop {
                let read = match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(io_error("reading a large file to store")(err)),
                };
                file.write_all(&buffer[..read])
                    .map_err(io_error(context()))?;
            }
            file.sync_all().map_err(io_error(context()))?;
            Ok(reader.finish())
        })();
        match result {
            Ok((id, meta)) => Ok((tmp, id, meta)),
            Err(err) => {
                let _ = fs::remove_file(&tmp);
                Err(err)
            }
        }
    }

    /// Moves a temporary file whose contents hash to `id`, with `meta`, into
    /// place, replacing whatever is there.
    fn install_large(&self, tmp: &Path, id: &ObjectId, meta: &LargeMeta) -> Result<()> {
        let path = self.large_path(id);
        let dir = path.parent().expect("large paths have a parent");
        let stored = (|| -> Result<()> {
            fs::create_dir_all(dir).map_err(io_error(format!("creating {}", dir.display())))?;
            fs::rename(tmp, &path).map_err(io_error(format!("storing large file {id}")))?;
            sync_dir(dir).map_err(io_error(format!("syncing {}", dir.display())))
        })();
        if stored.is_err() {
            let _ = fs::remove_file(tmp);
            return stored;
        }
        // Stamped after the rename, so the record holds whatever the rename
        // did to the file's ctime. Without a record, the next use reads the
        // contents again, so failing to write one loses nothing.
        if let Ok(Some(stamp)) = self.large_stamp(id) {
            let _ = self.write_large_meta(id, meta, &stamp);
        }
        Ok(())
    }

    fn large_meta_path(&self, id: &ObjectId) -> PathBuf {
        let mut path = self.large_path(id).into_os_string();
        path.push(".meta");
        PathBuf::from(path)
    }

    /// The stored file's identity and times, which change whenever anything
    /// writes or replaces it, or `None` if it isn't a regular file here.
    fn large_stamp(&self, id: &ObjectId) -> Result<Option<LargeStamp>> {
        use std::os::unix::fs::MetadataExt;

        match fs::symlink_metadata(self.large_path(id)) {
            Ok(metadata) if metadata.is_file() => Ok(Some(LargeStamp {
                size: metadata.len(),
                dev: metadata.dev(),
                ino: metadata.ino(),
                ctime: (metadata.ctime(), metadata.ctime_nsec()),
                mtime: (metadata.mtime(), metadata.mtime_nsec()),
            })),
            Ok(_) => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(io_error(format!("reading large file {id}"))(err)),
        }
    }

    /// Records a large file's size and SHA-256 beside its contents, with
    /// `stamp`, the contents' when they were checked against the ID. While
    /// the stamp holds, the contents are as they were. This guards against
    /// accidents, not tampering: whatever can write the store can write a
    /// record too.
    fn write_large_meta(&self, id: &ObjectId, meta: &LargeMeta, stamp: &LargeStamp) -> Result<()> {
        let mut record = Vec::with_capacity(LARGE_META_LEN);
        record.extend_from_slice(&meta.size.to_le_bytes());
        record.extend_from_slice(&meta.sha256);
        record.extend_from_slice(&stamp.dev.to_le_bytes());
        record.extend_from_slice(&stamp.ino.to_le_bytes());
        record.extend_from_slice(&stamp.ctime.0.to_le_bytes());
        record.extend_from_slice(&stamp.ctime.1.to_le_bytes());
        record.extend_from_slice(&stamp.mtime.0.to_le_bytes());
        record.extend_from_slice(&stamp.mtime.1.to_le_bytes());
        let tmp = self
            .staging_dir()?
            .join(format!("large-meta-{}", random_suffix()));
        let path = self.large_meta_path(id);
        let written = fs::write(&tmp, &record)
            .and_then(|()| fs::rename(&tmp, &path))
            .map_err(io_error(format!("writing {}", path.display())));
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written
    }

    /// The size and SHA-256 recorded for a stored large file, if the record
    /// is for the contents there now.
    fn recorded_large_meta(&self, id: &ObjectId) -> Result<Option<LargeMeta>> {
        let Some(stamp) = self.large_stamp(id)? else {
            return Ok(None);
        };
        let Ok(record) = fs::read(self.large_meta_path(id)) else {
            return Ok(None);
        };
        let Ok(record) = <[u8; LARGE_META_LEN]>::try_from(record.as_slice()) else {
            return Ok(None);
        };
        let u64_at = |at: usize| u64::from_le_bytes(record[at..at + 8].try_into().expect("8"));
        let i64_at = |at: usize| i64::from_le_bytes(record[at..at + 8].try_into().expect("8"));
        let recorded = LargeStamp {
            size: u64_at(0),
            dev: u64_at(40),
            ino: u64_at(48),
            ctime: (i64_at(56), i64_at(64)),
            mtime: (i64_at(72), i64_at(80)),
        };
        Ok((recorded == stamp).then(|| LargeMeta {
            size: recorded.size,
            sha256: record[8..40].try_into().expect("32 bytes"),
        }))
    }

    /// A stored large file's size and SHA-256, for its entry, and whether
    /// its contents match its ID. Contents stored and not changed since
    /// aren't read again; others are read whole and checked, and a record
    /// is written for next time. Fails with `NotFound` if it isn't here,
    /// and `Corrupt` if its contents don't match.
    pub fn large_meta(&self, id: &ObjectId) -> Result<LargeMeta> {
        if let Some(meta) = self.recorded_large_meta(id)? {
            return Ok(meta);
        }
        let before = self.large_stamp(id)?;
        let mut contents = self.open_large(id)?;
        io::copy(&mut contents, &mut io::sink())
            .map_err(io_error(format!("reading large file {id}")))?;
        let meta = contents.finish()?;
        // Recorded only if nothing changed the file while it was read.
        if let Some(before) = before
            && self.large_stamp(id)? == Some(before)
        {
            let _ = self.write_large_meta(id, &meta, &before);
        }
        Ok(meta)
    }

    /// Opens a large file's stored contents, never through a symlink. A
    /// reader checks them against the ID with [`LargeReader::finish`].
    pub fn open_large(&self, id: &ObjectId) -> Result<LargeReader> {
        use std::os::unix::fs::OpenOptionsExt;

        let path = self.large_path(id);
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(*id));
            }
            Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
        };
        let metadata = file
            .metadata()
            .map_err(io_error(format!("reading {}", path.display())))?;
        if !metadata.is_file() {
            return Err(StoreError::NotFound(*id));
        }
        Ok(LargeReader::new(*id, metadata.len(), Box::new(file)))
    }

    /// The IDs of every large file stored here.
    pub fn list_large(&self) -> Result<Vec<ObjectId>> {
        let context = || format!("listing {}", self.large_dir.display());
        let dirs = match fs::read_dir(&self.large_dir) {
            Ok(dirs) => dirs,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(io_error(context())(err)),
        };
        let mut ids = Vec::new();
        for dir in dirs {
            let dir = dir.map_err(io_error(context()))?;
            let prefix = dir.file_name();
            if !is_prefix_dir(&dir) {
                continue;
            }
            for file in fs::read_dir(dir.path()).map_err(io_error(context()))? {
                let file = file.map_err(io_error(context()))?;
                let hex = format!(
                    "{}{}",
                    prefix.to_string_lossy(),
                    file.file_name().to_string_lossy()
                );
                if let Some(id) = ObjectId::from_hex(&hex) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }

    /// Deletes a stored large file, for garbage collection. Returns its
    /// size, or `None` if it was already gone.
    pub fn delete_large(&self, id: &ObjectId) -> Result<Option<u64>> {
        let path = self.large_path(id);
        let size = match fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
        };
        let _ = fs::remove_file(self.large_meta_path(id));
        match fs::remove_file(&path) {
            Ok(()) => Ok(Some(size)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(io_error(format!("removing large file {id}"))(err)),
        }
    }

    /// Deletes a stored object of any kind, for garbage collection, which
    /// decides nothing refers to it. Returns its size on disk, or `None` if
    /// it was already gone.
    pub fn delete_unreferenced(&self, id: &ObjectId) -> Result<Option<u64>> {
        let path = self.object_path(id);
        let size = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
        };
        match fs::remove_file(&path) {
            Ok(()) => Ok(Some(size)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(io_error(format!("removing object {id}"))(err)),
        }
    }

    /// Makes a deletion in the directory holding `id` durable.
    pub fn sync_object_dir(&self, id: &ObjectId) -> Result<()> {
        let path = self.object_path(id);
        let dir = path.parent().expect("object paths have a parent");
        match sync_dir(dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io_error(format!("syncing {}", dir.display()))(err)),
        }
    }

    /// Deletes a stored blob for good, durably. Nothing visible may refer
    /// to it; the caller checks. Fails if it isn't a blob, and does nothing
    /// if it's already gone.
    pub fn remove_blob(&self, id: &ObjectId) -> Result<()> {
        match self.kind(id) {
            Ok(ObjectKind::Blob) => {}
            Ok(kind) => {
                return Err(StoreError::WrongKind {
                    id: *id,
                    expected: ObjectKind::Blob.name(),
                    actual: kind.name(),
                });
            }
            Err(StoreError::NotFound(_)) => return Ok(()),
            Err(err) => return Err(err),
        }
        let path = self.object_path(id);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(io_error(format!("removing object {id}"))(err)),
        }
        let dir = path.parent().expect("object paths have a parent");
        sync_dir(dir).map_err(io_error(format!("syncing {}", dir.display())))
    }

    fn object_path(&self, id: &ObjectId) -> PathBuf {
        let hex = id.to_hex();
        self.objects_dir.join(&hex[..2]).join(&hex[2..])
    }

    fn staged(&self) -> std::sync::MutexGuard<'_, HashMap<ObjectId, PathBuf>> {
        // A panic while holding the lock can't leave the map half-updated, so
        // a poisoned lock is still safe to use.
        self.staged.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Drops every object staged since the last flush, such as ones from a
    /// pack that turned out to be invalid, so they're never stored.
    pub fn discard_staged(&self) {
        for (_, tmp) in self.staged().drain() {
            let _ = fs::remove_file(tmp);
        }
    }

    /// This process's staging directory, created on first use.
    fn staging_dir(&self) -> Result<PathBuf> {
        let mut staging = self.staging.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(staging) = staging.as_ref() {
            return Ok(staging.dir.clone());
        }
        // Another process's cleanup can delete a new directory in the moment
        // before its lock is taken. If that happens, start over.
        for _ in 0..10 {
            if let Some(created) = self.create_staging_dir()? {
                let dir = created.dir.clone();
                *staging = Some(created);
                return Ok(dir);
            }
        }
        Err(io_error("creating a staging directory")(io::Error::other(
            "other processes kept deleting it",
        )))
    }

    /// Creates and locks a staging directory, or returns `None` if another
    /// process's cleanup deleted it before the lock was taken.
    fn create_staging_dir(&self) -> Result<Option<Staging>> {
        use std::os::unix::fs::MetadataExt;

        let dir = self.tmp_dir.join(random_suffix());
        fs::create_dir(&dir).map_err(io_error(format!("creating {}", dir.display())))?;
        let lock_path = dir.join("lock");
        let lock = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(lock) => lock,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_error(format!("creating {}", lock_path.display()))(err)),
        };
        lock.lock()
            .map_err(io_error(format!("locking {}", lock_path.display())))?;
        let still_there = lock
            .metadata()
            .map_err(io_error(format!("reading {}", lock_path.display())))?
            .nlink()
            > 0;
        Ok(still_there.then_some(Staging { dir, _lock: lock }))
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.staged().contains_key(id) || self.object_path(id).exists()
    }

    pub fn write<T: StoredObject>(&self, object: &T) -> Result<ObjectId> {
        self.write_raw(T::KIND, &object.encode())
    }

    pub fn write_blob(&self, data: &[u8]) -> Result<ObjectId> {
        self.write_raw(ObjectKind::Blob, data)
    }

    /// Stores a blob read from `reader`, hashing and compressing it in
    /// chunks so a large file never has to fit in memory.
    pub fn write_blob_from(&self, mut reader: impl Read) -> Result<ObjectId> {
        let tmp = self
            .staging_dir()?
            .join(format!("incoming-{}", random_suffix()));
        let result = (|| -> Result<ObjectId> {
            let context = || format!("writing {}", tmp.display());
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(io_error(context()))?;
            let mut encoder =
                zstd::Encoder::new(file, COMPRESSION_LEVEL).map_err(io_error(context()))?;
            encoder
                .write_all(&[ObjectKind::Blob.tag()])
                .map_err(io_error(context()))?;
            let mut hasher = blake3::Hasher::new();
            hasher.update(ObjectKind::Blob.name().as_bytes());
            hasher.update(&[0]);

            let mut buffer = vec![0; 256 * 1024];
            let mut size: u64 = 0;
            loop {
                let read = match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(io_error("reading a file to store")(err)),
                };
                size += read as u64;
                if size > MAX_BLOB_SIZE {
                    return Err(StoreError::TooLarge {
                        kind: ObjectKind::Blob.name(),
                        size,
                        max: MAX_BLOB_SIZE,
                    });
                }
                hasher.update(&buffer[..read]);
                encoder
                    .write_all(&buffer[..read])
                    .map_err(io_error(context()))?;
            }
            encoder.finish().map_err(io_error(context()))?;
            Ok(ObjectId::from_bytes(*hasher.finalize().as_bytes()))
        })();

        let id = match result {
            Ok(id) => id,
            Err(err) => {
                let _ = fs::remove_file(&tmp);
                return Err(err);
            }
        };
        if self.contains(&id) {
            let _ = fs::remove_file(&tmp);
            self.note_reused(ObjectKind::Blob, id);
            return Ok(id);
        }
        match self.staged().entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(tmp);
            }
            Entry::Occupied(_) => {
                let _ = fs::remove_file(&tmp);
            }
        }
        Ok(id)
    }

    fn write_raw(&self, kind: ObjectKind, body: &[u8]) -> Result<ObjectId> {
        let id = ObjectId::hash(kind, body);
        if self.contains(&id) {
            self.note_reused(kind, id);
            return Ok(id);
        }
        self.stage(id, kind, body)
    }

    /// Stores an object received from another machine. Unlike local
    /// writes, an existing copy is checked, and replaced if it's damaged,
    /// so a fetch repairs what `butter verify` would report.
    pub fn write_received(&self, kind: ObjectKind, body: &[u8]) -> Result<ObjectId> {
        let id = ObjectId::hash(kind, body);
        if self.staged().contains_key(&id) {
            return Ok(id);
        }
        if self.object_path(&id).exists() && self.check(&id).is_ok_and(|found| found == kind) {
            self.note_reused(kind, id);
            return Ok(id);
        }
        self.stage(id, kind, body)
    }

    /// Writes an object to the staging directory, to move into place on the
    /// next flush, replacing any copy already there.
    fn stage(&self, id: ObjectId, kind: ObjectKind, body: &[u8]) -> Result<ObjectId> {
        let size = body.len() as u64;
        if size > max_size(kind) {
            return Err(StoreError::TooLarge {
                kind: kind.name(),
                size,
                max: max_size(kind),
            });
        }
        let compressed =
            compress(kind, body).map_err(io_error(format!("compressing object {id}")))?;

        let tmp = self
            .staging_dir()?
            .join(format!("{id}-{}", random_suffix()));
        let write = || -> io::Result<()> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(&compressed)
        };
        write().map_err(io_error(format!("writing {}", tmp.display())))?;

        match self.staged().entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(tmp);
            }
            Entry::Occupied(_) => {
                // Another thread staged the same object first.
                let _ = fs::remove_file(&tmp);
            }
        }
        Ok(id)
    }

    /// The IDs of every object moved into place, in no particular order.
    pub fn list(&self) -> Result<Vec<ObjectId>> {
        let context = || format!("listing {}", self.objects_dir.display());
        let mut ids = Vec::new();
        for dir in fs::read_dir(&self.objects_dir).map_err(io_error(context()))? {
            let dir = dir.map_err(io_error(context()))?;
            let prefix = dir.file_name();
            if !is_prefix_dir(&dir) {
                continue;
            }
            for file in fs::read_dir(dir.path()).map_err(io_error(context()))? {
                let file = file.map_err(io_error(context()))?;
                let hex = format!(
                    "{}{}",
                    prefix.to_string_lossy(),
                    file.file_name().to_string_lossy()
                );
                // Anything else in objects/ isn't butter's and is ignored.
                if let Some(id) = ObjectId::from_hex(&hex) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }

    /// How many bytes an object takes compressed, which is close to what it
    /// takes in a pack.
    pub fn stored_size(&self, id: &ObjectId) -> Result<u64> {
        let path = self
            .staged()
            .get(id)
            .cloned()
            .unwrap_or_else(|| self.object_path(id));
        fs::metadata(&path)
            .map(|metadata| metadata.len())
            .map_err(|err| match err.kind() {
                io::ErrorKind::NotFound => StoreError::NotFound(*id),
                _ => io_error(format!("reading {}", path.display()))(err),
            })
    }

    /// The kind of a stored object, from the first decompressed byte only,
    /// so it's cheap even for a large blob. Staged objects count. It
    /// doesn't check the object's hash; [`Store::check`] does.
    pub fn kind(&self, id: &ObjectId) -> Result<ObjectKind> {
        let path = self
            .staged()
            .get(id)
            .cloned()
            .unwrap_or_else(|| self.object_path(id));
        let file = fs::File::open(&path).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => StoreError::NotFound(*id),
            _ => io_error(format!("reading {}", path.display()))(err),
        })?;
        let corrupt = |reason: String| StoreError::Corrupt { id: *id, reason };
        let mut tag = [0u8; 1];
        zstd::Decoder::new(file)
            .and_then(|mut decoder| decoder.read_exact(&mut tag))
            .map_err(|err| corrupt(format!("can't decompress: {err}")))?;
        ObjectKind::from_tag(tag[0])
            .ok_or_else(|| corrupt(format!("unknown object kind {}", tag[0])))
    }

    /// Reads an object of any kind, checking that its contents match its ID
    /// and that it decodes. Returns its kind.
    pub fn check(&self, id: &ObjectId) -> Result<ObjectKind> {
        let path = self.object_path(id);
        let compressed = fs::read(&path).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => StoreError::NotFound(*id),
            _ => io_error(format!("reading {}", path.display()))(err),
        })?;
        let corrupt = |reason: String| StoreError::Corrupt { id: *id, reason };
        let mut data = Vec::new();
        zstd::Decoder::new(compressed.as_slice())
            .and_then(|decoder| decoder.take(MAX_BLOB_SIZE + 2).read_to_end(&mut data))
            .map_err(|err| corrupt(format!("can't decompress: {err}")))?;
        let (&tag, _) = data
            .split_first()
            .ok_or_else(|| corrupt("empty".to_owned()))?;
        let kind = ObjectKind::from_tag(tag)
            .ok_or_else(|| corrupt(format!("unknown object kind {tag}")))?;
        drop(data);
        let decoded = match kind {
            ObjectKind::Blob => self.read_blob(id).map(drop),
            ObjectKind::Tree => self.read::<crate::Tree>(id).map(drop),
            ObjectKind::Commit => self.read::<crate::Commit>(id).map(drop),
            ObjectKind::View => self.read::<crate::View>(id).map(drop),
            ObjectKind::Operation => self.read::<crate::Operation>(id).map(drop),
        };
        decoded.map(|()| kind)
    }

    pub fn read<T: StoredObject>(&self, id: &ObjectId) -> Result<T> {
        let body = self.read_raw(id, T::KIND)?;
        T::decode(&body).map_err(|DecodeError(reason)| StoreError::Corrupt { id: *id, reason })
    }

    pub fn read_blob(&self, id: &ObjectId) -> Result<Vec<u8>> {
        self.read_raw(id, ObjectKind::Blob)
    }

    /// Reads a blob of at most `max` bytes, or returns `None` if it's
    /// larger, without decompressing more than that.
    pub fn read_blob_at_most(&self, id: &ObjectId, max: u64) -> Result<Option<Vec<u8>>> {
        self.read_limited(id, ObjectKind::Blob, max.min(MAX_BLOB_SIZE))
    }

    fn read_raw(&self, id: &ObjectId, expected: ObjectKind) -> Result<Vec<u8>> {
        let max = max_size(expected);
        self.read_limited(id, expected, max)?
            .ok_or_else(|| StoreError::Corrupt {
                id: *id,
                reason: format!("larger than the {max}-byte limit for a {}", expected.name()),
            })
    }

    /// Reads an object whose body is at most `max` bytes, or returns `None`
    /// if it's larger.
    fn read_limited(
        &self,
        id: &ObjectId,
        expected: ObjectKind,
        max: u64,
    ) -> Result<Option<Vec<u8>>> {
        let path = self
            .staged()
            .get(id)
            .cloned()
            .unwrap_or_else(|| self.object_path(id));
        // Decoded as it's read, so a large object is never read past `max`.
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(*id));
            }
            Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
        };

        let corrupt = |reason: String| StoreError::Corrupt { id: *id, reason };
        // The kind byte comes before the body.
        let limit = max + 1;
        let mut data = Vec::new();
        zstd::Decoder::new(file)
            .and_then(|decoder| decoder.take(limit + 1).read_to_end(&mut data))
            .map_err(|err| corrupt(format!("can't decompress: {err}")))?;
        if data.len() as u64 > limit {
            return Ok(None);
        }

        let (&tag, body) = data
            .split_first()
            .ok_or_else(|| corrupt("empty".to_owned()))?;
        let kind = ObjectKind::from_tag(tag)
            .ok_or_else(|| corrupt(format!("unknown object kind {tag}")))?;
        if ObjectId::hash(kind, body) != *id {
            return Err(corrupt("its contents don't match its ID".to_owned()));
        }
        if kind != expected {
            return Err(StoreError::WrongKind {
                id: *id,
                expected: expected.name(),
                actual: kind.name(),
            });
        }
        data.remove(0);
        Ok(Some(data))
    }

    /// Makes every object written since the last flush durable and moves it
    /// into place. Call this before recording anything that refers to them.
    pub fn flush(&self) -> Result<()> {
        let staged: Vec<(ObjectId, PathBuf)> = self.staged().drain().collect();
        if staged.is_empty() {
            return Ok(());
        }
        let result = self.move_into_place(&staged);
        if result.is_err() {
            // Keep the objects that didn't move readable, so a retry can
            // flush them.
            let mut still_staged = self.staged();
            for (id, tmp) in staged {
                if tmp.exists() {
                    still_staged.insert(id, tmp);
                }
            }
        }
        result
    }

    fn move_into_place(&self, staged: &[(ObjectId, PathBuf)]) -> Result<()> {
        // A filesystem-wide sync flushes other processes' writes too, so
        // it's only worth it for many objects. A few get synced one by one.
        let few = staged.len() <= FEW_OBJECTS;
        if few {
            for (_, tmp) in staged {
                fs::File::open(tmp)
                    .and_then(|file| file.sync_all())
                    .map_err(io_error("syncing new objects"))?;
            }
        } else {
            sync_files(
                &self.objects_dir,
                staged.iter().map(|(_, tmp)| tmp.as_path()),
            )
            .map_err(io_error("syncing new objects"))?;
        }

        let mut touched_dirs = Vec::new();
        for (id, tmp) in staged {
            let path = self.object_path(id);
            let dir = path.parent().expect("object paths have a parent");
            match fs::create_dir(dir) {
                Ok(()) => touched_dirs.push(self.objects_dir.clone()),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(io_error(format!("creating {}", dir.display()))(err)),
            }
            fs::rename(tmp, &path).map_err(io_error(format!("storing object {id}")))?;
            touched_dirs.push(dir.to_path_buf());
        }

        touched_dirs.sort();
        touched_dirs.dedup();
        if few || !cfg!(target_os = "linux") {
            for dir in &touched_dirs {
                sync_dir(dir).map_err(io_error(format!("syncing {}", dir.display())))?;
            }
        } else {
            // One syncfs covers every directory on the filesystem.
            sync_files(&self.objects_dir, []).map_err(io_error("syncing the object store"))?;
        }
        Ok(())
    }

    /// Deletes staging directories left by processes that stopped before
    /// flushing. Directories of running processes are left alone.
    pub fn remove_stray_files(&self) -> Result<()> {
        let context = || format!("cleaning up {}", self.tmp_dir.display());
        let entries = fs::read_dir(&self.tmp_dir).map_err(io_error(context()))?;
        for entry in entries {
            let entry = entry.map_err(io_error(context()))?;
            let path = entry.path();
            let own = self
                .staging
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .as_ref()
                .is_some_and(|staging| staging.dir == path);
            if own {
                continue;
            }
            // Holding the lock while deleting keeps the owner, if it's just
            // starting, from using the directory meanwhile.
            let Some(_lock) = claim_abandoned(&path).map_err(io_error(context()))? else {
                continue;
            };
            let removed = if entry.file_type().map_err(io_error(context()))?.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            match removed {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(io_error(context())(err)),
            }
        }
        Ok(())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // Anything still staged was never flushed and won't be needed.
        let staging = self
            .staging
            .get_mut()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(staging) = staging.take() {
            let _ = fs::remove_dir_all(&staging.dir);
        }
    }
}

/// What lets cleanup delete an entry in `tmp/`: the held lock of an
/// abandoned staging directory, or nothing to hold for a stray file.
enum Claim {
    Locked { _lock: fs::File },
    Unlocked,
}

/// Claims a staging directory, or a stray file, in `tmp/` that belongs to
/// no running process. Returns `None` if a process is using it.
fn claim_abandoned(path: &Path) -> io::Result<Option<Claim>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !metadata.is_dir() {
        return Ok(Some(Claim::Unlocked));
    }
    match OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.join("lock"))
    {
        Ok(lock) => match lock.try_lock() {
            Ok(()) => Ok(Some(Claim::Locked { _lock: lock })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let age = metadata.modified()?.elapsed().unwrap_or_default();
            Ok((age > UNLOCKED_STAGING_GRACE).then_some(Claim::Unlocked))
        }
        Err(err) => Err(err),
    }
}

/// Whether a directory entry is one of the store's two-hex-digit
/// directories. Anything else there, such as a file a tool left, isn't
/// butter's and is ignored.
fn is_prefix_dir(entry: &fs::DirEntry) -> bool {
    let named = entry.file_name().to_str().is_some_and(|name| {
        name.len() == 2 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    named && entry.file_type().is_ok_and(|kind| kind.is_dir())
}

/// The ID, size, and SHA-256 an entry for a large file holding `contents`
/// has.
pub fn hash_large(contents: &[u8]) -> (ObjectId, LargeMeta) {
    let mut hasher = LargeHasher::new(contents);
    io::copy(&mut hasher, &mut io::sink()).expect("reading a slice can't fail");
    hasher.finish()
}

/// How long a large file's record is: its size, SHA-256, and stamp.
const LARGE_META_LEN: usize = 88;

/// What identifies a stored large file's contents as they were written:
/// replacing or writing to it changes its inode or ctime, which no process
/// can set back without changing the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LargeStamp {
    size: u64,
    dev: u64,
    ino: u64,
    ctime: (i64, i64),
    mtime: (i64, i64),
}

/// Hashes what a reader gives, for a large file's ID, the blob ID, and its
/// entry's size and SHA-256.
struct LargeHasher<R> {
    inner: R,
    blake3: blake3::Hasher,
    sha256: sha2::Sha256,
    size: u64,
}

impl<R: Read> LargeHasher<R> {
    fn new(inner: R) -> Self {
        let mut blake3 = blake3::Hasher::new();
        blake3.update(ObjectKind::Blob.name().as_bytes());
        blake3.update(&[0]);
        Self {
            inner,
            blake3,
            sha256: sha2::Digest::new(),
            size: 0,
        }
    }

    fn finish(self) -> (ObjectId, LargeMeta) {
        let id = ObjectId::from_bytes(*self.blake3.finalize().as_bytes());
        let meta = LargeMeta {
            size: self.size,
            sha256: sha2::Digest::finalize(self.sha256).into(),
        };
        (id, meta)
    }
}

impl<R: Read> Read for LargeHasher<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.blake3.update(&buf[..read]);
        sha2::Digest::update(&mut self.sha256, &buf[..read]);
        self.size += read as u64;
        Ok(read)
    }
}

/// Reads a large file's contents, and checks they match the ID once read.
pub struct LargeReader {
    id: ObjectId,
    size: u64,
    inner: LargeHasher<Box<dyn Read + Send>>,
}

impl LargeReader {
    /// Reads `inner`, which should hold the large file `id`, of `size`
    /// bytes.
    pub fn new(id: ObjectId, size: u64, inner: Box<dyn Read + Send>) -> Self {
        Self {
            id,
            size,
            inner: LargeHasher::new(inner),
        }
    }

    /// The size the stored file has.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Fails unless everything read so far, which must be everything,
    /// matches the ID. Returns the contents' size and SHA-256.
    pub fn finish(self) -> Result<LargeMeta> {
        let (id, meta) = self.inner.finish();
        if id == self.id {
            Ok(meta)
        } else {
            Err(StoreError::Corrupt {
                id: self.id,
                reason: "its contents don't match its ID".to_owned(),
            })
        }
    }
}

impl Read for LargeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_files_record_is_trusted_only_while_its_contents_are_untouched() {
        let (_dir, store) = store();
        let (id, meta) = store.write_large_from(&b"large contents"[..]).unwrap();
        assert_eq!((id, meta), hash_large(b"large contents"));
        assert_eq!(store.recorded_large_meta(&id).unwrap(), Some(meta));
        assert_eq!(store.large_meta(&id).unwrap(), meta);

        // A record saying otherwise is believed while the stamp holds...
        let mut record = fs::read(store.large_meta_path(&id)).unwrap();
        record[8] ^= 1;
        fs::write(store.large_meta_path(&id), &record).unwrap();
        assert_ne!(store.large_meta(&id).unwrap(), meta);
        // ...but contents written since are read again, and found damaged.
        fs::write(store.large_path(&id), b"large Contents").unwrap();
        assert!(matches!(
            store.large_meta(&id),
            Err(StoreError::Corrupt { .. })
        ));
        // Stored again, they're repaired, with a new record.
        store.write_large_from(&b"large contents"[..]).unwrap();
        assert_eq!(store.large_meta(&id).unwrap(), meta);

        // Without a record, the contents are read, and a record written.
        fs::remove_file(store.large_meta_path(&id)).unwrap();
        assert_eq!(store.large_meta(&id).unwrap(), meta);
        assert_eq!(store.recorded_large_meta(&id).unwrap(), Some(meta));

        store.delete_large(&id).unwrap();
        assert!(!store.large_meta_path(&id).exists());
        assert!(matches!(
            store.large_meta(&id),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn a_download_reads_no_more_than_its_entry_says() {
        let (_dir, store) = store();
        let (id, meta) = hash_large(b"exact");
        let longer = b"exact, and then some more".repeat(1000);
        assert!(
            store
                .write_large_expecting(&id, &meta, &longer[..], u64::MAX)
                .is_err()
        );
        assert!(!store.contains_large(&id));
        let too_small = LargeMeta { size: 5, ..meta };
        assert!(matches!(
            store.write_large_expecting(&id, &too_small, &b"exact"[..], 4),
            Err(StoreError::TooLarge { .. })
        ));
        store
            .write_large_expecting(&id, &meta, &b"exact"[..], 5)
            .unwrap();
        assert_eq!(store.large_meta(&id).unwrap(), meta);
    }
    use crate::object::{EntryKind, Tree, TreeEntry};

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(&dir.path().join("store")).unwrap();
        (dir, store)
    }

    #[test]
    fn reads_an_objects_kind_cheaply() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(&dir.path().join("store")).unwrap();
        let blob = store.write_blob(&[7; 100_000]).unwrap();
        assert_eq!(store.kind(&blob).unwrap(), ObjectKind::Blob);
        store.flush().unwrap();
        assert_eq!(store.kind(&blob).unwrap(), ObjectKind::Blob);
        assert!(store.kind(&ObjectId::from_bytes([3; 32])).is_err());
    }

    #[test]
    fn received_objects_repair_damaged_copies() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(&dir.path().join("store")).unwrap();
        let id = store.write_blob(b"precious").unwrap();
        store.flush().unwrap();
        let path = store.object_path(&id);
        fs::write(&path, b"damaged").unwrap();
        assert!(store.check(&id).is_err());

        // A local write trusts the existing file; a received one doesn't.
        store.write_blob(b"precious").unwrap();
        store.flush().unwrap();
        assert!(store.check(&id).is_err());
        store.write_received(ObjectKind::Blob, b"precious").unwrap();
        store.flush().unwrap();
        assert_eq!(store.read_blob(&id).unwrap(), b"precious");
    }

    #[test]
    fn reads_staged_and_flushed_objects() {
        let (_dir, store) = store();
        let blob = store.write_blob(b"hello").unwrap();
        assert_eq!(store.read_blob(&blob).unwrap(), b"hello");
        store.flush().unwrap();
        assert_eq!(store.read_blob(&blob).unwrap(), b"hello");

        let reopened = Store::open(&_dir.path().join("store"));
        assert_eq!(reopened.read_blob(&blob).unwrap(), b"hello");
    }

    #[test]
    fn unflushed_objects_are_gone_after_a_crash() {
        let (dir, store) = store();
        let blob = store.write_blob(b"unflushed").unwrap();
        drop(store);

        let reopened = Store::open(&dir.path().join("store"));
        assert!(matches!(
            reopened.read_blob(&blob),
            Err(StoreError::NotFound(_))
        ));
        reopened.remove_stray_files().unwrap();
        assert_eq!(
            fs::read_dir(dir.path().join("store/tmp")).unwrap().count(),
            0
        );
    }

    #[test]
    fn cleanup_leaves_other_running_processes_alone() {
        let (dir, store) = store();
        let blob = store.write_blob(b"in progress").unwrap();

        let other = Store::open(&dir.path().join("store"));
        other.remove_stray_files().unwrap();
        // A brand-new directory that has no lock file yet is also kept.
        fs::create_dir(dir.path().join("store/tmp/starting")).unwrap();
        other.remove_stray_files().unwrap();

        assert!(dir.path().join("store/tmp/starting").exists());
        store.flush().unwrap();
        assert_eq!(other.read_blob(&blob).unwrap(), b"in progress");
    }

    #[test]
    fn lists_and_checks_stored_objects() {
        let (dir, store) = store();
        let blob = store.write_blob(b"one").unwrap();
        let tree = store.write(&Tree::default()).unwrap();
        store.flush().unwrap();
        let mut ids = store.list().unwrap();
        ids.sort();
        let mut expected = vec![blob, tree];
        expected.sort();
        assert_eq!(ids, expected);
        assert_eq!(store.check(&blob).unwrap(), ObjectKind::Blob);
        assert_eq!(store.check(&tree).unwrap(), ObjectKind::Tree);

        let hex = blob.to_hex();
        let path = dir
            .path()
            .join("store/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        fs::write(&path, zstd::encode_all(&b"\x01other"[..], 1).unwrap()).unwrap();
        assert!(matches!(
            store.check(&blob),
            Err(StoreError::Corrupt { .. })
        ));
    }

    #[test]
    fn streamed_blobs_match_blobs_written_whole() {
        let (_dir, store) = store();
        let contents: Vec<u8> = (0..1_000_000u32).flat_map(|n| n.to_le_bytes()).collect();
        let streamed = store.write_blob_from(contents.as_slice()).unwrap();
        assert_eq!(streamed, ObjectId::hash(ObjectKind::Blob, &contents));
        assert_eq!(store.write_blob(&contents).unwrap(), streamed);
        store.flush().unwrap();
        assert_eq!(store.read_blob(&streamed).unwrap(), contents);
        assert_eq!(
            store.write_blob_from(&b""[..]).unwrap(),
            ObjectId::hash(ObjectKind::Blob, b"")
        );
    }

    #[test]
    fn writing_the_same_object_twice_is_a_no_op() {
        let (_dir, store) = store();
        let first = store.write_blob(b"same").unwrap();
        let second = store.write_blob(b"same").unwrap();
        assert_eq!(first, second);
        store.flush().unwrap();
        assert_eq!(store.write_blob(b"same").unwrap(), first);
        store.flush().unwrap();
    }

    #[test]
    fn detects_corruption_and_wrong_kinds() {
        let (dir, store) = store();
        let tree = Tree::new(vec![TreeEntry {
            name: b"file".to_vec(),
            kind: EntryKind::File,
            id: ObjectId::ROOT,
            large: None,
        }])
        .unwrap();
        let tree_id = store.write(&tree).unwrap();
        let blob_id = store.write_blob(b"contents").unwrap();
        store.flush().unwrap();

        assert!(matches!(
            store.read_blob(&tree_id),
            Err(StoreError::WrongKind { .. })
        ));

        let hex = blob_id.to_hex();
        let path = dir
            .path()
            .join("store/objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        let other = zstd::encode_all(&b"\x01tampered"[..], 1).unwrap();
        fs::write(&path, other).unwrap();
        assert!(matches!(
            store.read_blob(&blob_id),
            Err(StoreError::Corrupt { .. })
        ));

        fs::write(&path, b"not zstd").unwrap();
        assert!(matches!(
            store.read_blob(&blob_id),
            Err(StoreError::Corrupt { .. })
        ));
    }
}
