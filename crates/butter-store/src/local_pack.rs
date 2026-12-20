//! Local packs: many objects in one file.
//!
//! A fetch can bring hundreds of thousands of objects. Writing each to its
//! own file costs a file creation and a rename apiece, and small files
//! compress poorly alone. A local pack holds them together: objects are
//! grouped by kind, in the order they arrived, into chunks of a few
//! megabytes, and each chunk is one zstd frame. Objects that arrive together
//! are often versions of the same file or tree, so a chunk compresses far
//! better than its objects would apart.
//!
//! `docs/format.md` describes the two files: `<name>.pack`, the chunks, and
//! `<name>.idx`, which says where each object is. A pack is written once and
//! never changed. Removing an object writes a new pack without it.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use crate::id::ObjectId;
use crate::object::ObjectKind;
use crate::sys::read_exact_at;

pub(crate) const PACK_MAGIC: &[u8; 8] = b"BTRLPCK\x01";
pub(crate) const INDEX_MAGIC: &[u8; 8] = b"BTRLIDX\x01";

/// How many decompressed bytes a chunk holds before it's closed. An object
/// larger than this gets a chunk to itself.
const CHUNK_BYTES: usize = 4 << 20;

/// The largest object a pack holds. Larger ones stay loose.
pub(crate) const MAX_PACKED_OBJECT: usize = 1 << 30;

/// zstd level for chunks. A pack is written once per fetch and read many
/// times, and chunks are compressed on several threads.
const CHUNK_LEVEL: i32 = 3;

/// The decompressed chunks kept in memory, in bytes, across all packs.
const CACHE_BYTES: usize = 192 << 20;

/// One index entry: the object's ID, then where its chunk is in the pack,
/// the chunk's compressed length, and where the object is in the
/// decompressed chunk.
const ENTRY_BYTES: usize = 32 + 8 + 4 + 4 + 4;
/// The index's header: the magic and the number of entries.
const HEADER_BYTES: usize = 8 + 8;
/// How many entries have each first byte, as cumulative counts.
const FANOUT_BYTES: usize = 256 * 8;

/// Where an object is in a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Location {
    pub chunk_offset: u64,
    pub chunk_len: u32,
    pub inner_offset: u32,
    /// The kind byte and the body.
    pub inner_len: u32,
}

fn other(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

/// A pack's index, read from disk one first-byte bucket at a time, so
/// looking up a few objects doesn't read every entry.
struct Index {
    file: File,
    count: u64,
    /// `fanout[b]` is how many entries have a first byte below `b`.
    fanout: Vec<u64>,
    buckets: Vec<OnceLock<Vec<u8>>>,
}

impl Index {
    fn open(path: &Path) -> io::Result<Index> {
        let file = File::open(path)?;
        let mut header = vec![0u8; HEADER_BYTES + FANOUT_BYTES];
        read_exact_at(&file, &mut header, 0)?;
        if &header[..8] != INDEX_MAGIC {
            return Err(other("not a butter pack index"));
        }
        let count = u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"));
        let mut fanout = Vec::with_capacity(257);
        fanout.push(0);
        let mut previous = 0;
        for bucket in 0..256 {
            let at = HEADER_BYTES + bucket * 8;
            let upto = u64::from_be_bytes(header[at..at + 8].try_into().expect("8 bytes"));
            if upto < previous || upto > count {
                return Err(other("the pack index's fanout is out of order"));
            }
            previous = upto;
            fanout.push(upto);
        }
        if previous != count {
            return Err(other("the pack index's fanout doesn't cover its entries"));
        }
        let expected = (HEADER_BYTES + FANOUT_BYTES) as u64 + count * ENTRY_BYTES as u64 + 32;
        if file.metadata()?.len() != expected {
            return Err(other("the pack index is the wrong size"));
        }
        Ok(Index {
            file,
            count,
            fanout,
            buckets: (0..256).map(|_| OnceLock::new()).collect(),
        })
    }

    fn bucket(&self, first: u8) -> io::Result<&[u8]> {
        let slot = &self.buckets[usize::from(first)];
        if let Some(loaded) = slot.get() {
            return Ok(loaded);
        }
        let start = self.fanout[usize::from(first)];
        let end = self.fanout[usize::from(first) + 1];
        let mut entries = vec![0u8; (end - start) as usize * ENTRY_BYTES];
        read_exact_at(
            &self.file,
            &mut entries,
            (HEADER_BYTES + FANOUT_BYTES) as u64 + start * ENTRY_BYTES as u64,
        )?;
        Ok(slot.get_or_init(|| entries))
    }

    fn find(&self, id: &ObjectId) -> io::Result<Option<Location>> {
        let entries = self.bucket(id.as_bytes()[0])?;
        let count = entries.len() / ENTRY_BYTES;
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = (low + high) / 2;
            let entry = &entries[middle * ENTRY_BYTES..(middle + 1) * ENTRY_BYTES];
            match entry[..32].cmp(id.as_bytes().as_slice()) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return Ok(Some(decode_location(&entry[32..]))),
            }
        }
        Ok(None)
    }

    /// Every entry, in ID order.
    fn entries(&self) -> io::Result<Vec<(ObjectId, Location)>> {
        let mut all = Vec::with_capacity(self.count as usize);
        for first in 0..=255u8 {
            for entry in self.bucket(first)?.as_chunks::<ENTRY_BYTES>().0 {
                let id: [u8; 32] = entry[..32].try_into().expect("32 bytes");
                all.push((ObjectId::from_bytes(id), decode_location(&entry[32..])));
            }
        }
        Ok(all)
    }
}

fn decode_location(bytes: &[u8]) -> Location {
    Location {
        chunk_offset: u64::from_be_bytes(bytes[0..8].try_into().expect("8 bytes")),
        chunk_len: u32::from_be_bytes(bytes[8..12].try_into().expect("4 bytes")),
        inner_offset: u32::from_be_bytes(bytes[12..16].try_into().expect("4 bytes")),
        inner_len: u32::from_be_bytes(bytes[16..20].try_into().expect("4 bytes")),
    }
}

fn encode_index(mut entries: Vec<(ObjectId, Location)>) -> Vec<u8> {
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut out =
        Vec::with_capacity(HEADER_BYTES + FANOUT_BYTES + entries.len() * ENTRY_BYTES + 32);
    out.extend_from_slice(INDEX_MAGIC);
    out.extend_from_slice(&(entries.len() as u64).to_be_bytes());
    let mut counts = [0u64; 256];
    for (id, _) in &entries {
        counts[usize::from(id.as_bytes()[0])] += 1;
    }
    let mut total = 0;
    for count in counts {
        total += count;
        out.extend_from_slice(&total.to_be_bytes());
    }
    for (id, location) in &entries {
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&location.chunk_offset.to_be_bytes());
        out.extend_from_slice(&location.chunk_len.to_be_bytes());
        out.extend_from_slice(&location.inner_offset.to_be_bytes());
        out.extend_from_slice(&location.inner_len.to_be_bytes());
    }
    let checksum = blake3::hash(&out);
    out.extend_from_slice(checksum.as_bytes());
    out
}

/// A pack on disk, open for reading.
pub(crate) struct Pack {
    /// The file name without its extension.
    pub name: String,
    pub pack_path: PathBuf,
    pub index_path: PathBuf,
    pack: File,
    index: Index,
}

impl Pack {
    /// Opens the pack whose index is at `index_path`.
    pub fn open(index_path: &Path) -> io::Result<Pack> {
        let pack_path = index_path.with_extension("pack");
        let name = index_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| other("a pack index needs a name"))?
            .to_owned();
        let index = Index::open(index_path)?;
        let pack = File::open(&pack_path)?;
        let mut magic = [0u8; 8];
        read_exact_at(&pack, &mut magic, 0)?;
        if &magic != PACK_MAGIC {
            return Err(other("not a butter local pack"));
        }
        Ok(Pack {
            name,
            pack_path,
            index_path: index_path.to_path_buf(),
            pack,
            index,
        })
    }

    pub fn find(&self, id: &ObjectId) -> io::Result<Option<Location>> {
        self.index.find(id)
    }

    pub fn ids(&self) -> io::Result<Vec<ObjectId>> {
        Ok(self
            .index
            .entries()?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    #[cfg(test)]
    pub fn len(&self) -> u64 {
        self.index.count
    }

    /// The pack's size on disk, with its index.
    pub fn disk_bytes(&self) -> u64 {
        let size = |path: &Path| fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        size(&self.pack_path) + size(&self.index_path)
    }

    /// The kind byte the chunk at `location` begins with, which is the
    /// kind of every object in it, from the chunk's first block only.
    fn chunk_kind(&self, location: &Location) -> io::Result<u8> {
        // A zstd block is at most 128 KiB compressed.
        let mut start = vec![0u8; (location.chunk_len as usize).min(160 << 10)];
        read_exact_at(&self.pack, &mut start, location.chunk_offset)?;
        let mut tag = [0u8; 1];
        zstd::Decoder::new(start.as_slice())?.read_exact(&mut tag)?;
        Ok(tag[0])
    }

    fn read_chunk(&self, location: &Location) -> io::Result<Vec<u8>> {
        let mut compressed = vec![0u8; location.chunk_len as usize];
        read_exact_at(&self.pack, &mut compressed, location.chunk_offset)?;
        let mut chunk = Vec::new();
        zstd::Decoder::new(compressed.as_slice())?.read_to_end(&mut chunk)?;
        Ok(chunk)
    }
}

/// Decompressed chunks, shared by a store's packs. The least recently used
/// go first once they hold more than [`CACHE_BYTES`].
#[derive(Default)]
pub(crate) struct ChunkCache {
    inner: Mutex<CacheInner>,
}

/// A chunk's place in the cache: filled by the first thread to want it,
/// while others wanting the same chunk wait rather than decompress it too.
type Slot = Arc<OnceLock<Result<Arc<Vec<u8>>, String>>>;

#[derive(Default)]
struct CacheInner {
    /// The kind byte of chunks looked at without decompressing them whole.
    kinds: HashMap<(String, u64), u8>,
    chunks: HashMap<(String, u64), (Slot, u64)>,
    bytes: usize,
    clock: u64,
}

impl ChunkCache {
    /// The kind byte of the object at `location` in `pack`. Every object in
    /// a chunk has the same kind, so the chunk isn't decompressed for it.
    pub fn kind(&self, pack: &Pack, location: &Location) -> io::Result<u8> {
        let key = (pack.name.clone(), location.chunk_offset);
        {
            let inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(kind) = inner.kinds.get(&key) {
                return Ok(*kind);
            }
            let cached = inner.chunks.get(&key).and_then(|(slot, _)| slot.get());
            if let Some(Ok(chunk)) = cached
                && let Some(kind) = chunk.first()
            {
                return Ok(*kind);
            }
        }
        let kind = pack.chunk_kind(location)?;
        let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        inner.kinds.insert(key, kind);
        Ok(kind)
    }

    /// The decompressed chunk at `location` in `pack`.
    pub fn chunk(&self, pack: &Pack, location: &Location) -> io::Result<Arc<Vec<u8>>> {
        let key = (pack.name.clone(), location.chunk_offset);
        let slot: Slot = {
            let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
            inner.clock += 1;
            let now = inner.clock;
            let (slot, used) = inner
                .chunks
                .entry(key.clone())
                .or_insert_with(|| (Slot::default(), now));
            *used = now;
            slot.clone()
        };
        // Decompressed outside the lock, so threads reading different
        // chunks don't wait for each other.
        let mut filled = false;
        let result = slot.get_or_init(|| {
            filled = true;
            pack.read_chunk(location)
                .map(Arc::new)
                .map_err(|err| err.to_string())
        });
        let chunk = match result {
            Ok(chunk) => chunk.clone(),
            Err(message) => {
                let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
                inner.chunks.remove(&key);
                return Err(other(message.clone()));
            }
        };
        if filled {
            let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
            inner.bytes += chunk.len();
            while inner.bytes > CACHE_BYTES && inner.chunks.len() > 1 {
                let oldest = inner
                    .chunks
                    .iter()
                    .filter(|(candidate, (slot, _))| **candidate != key && slot.get().is_some())
                    .min_by_key(|(_, (_, used))| *used)
                    .map(|(key, _)| key.clone());
                let Some(oldest) = oldest else { break };
                if let Some((dropped, _)) = inner.chunks.remove(&oldest) {
                    inner.bytes -= filled_len(&dropped);
                }
            }
        }
        Ok(chunk)
    }

    /// Forgets a pack's chunks, such as when it's deleted.
    pub fn forget(&self, pack: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        let keys: Vec<_> = inner
            .chunks
            .keys()
            .filter(|(name, _)| name == pack)
            .cloned()
            .collect();
        for key in keys {
            if let Some((dropped, _)) = inner.chunks.remove(&key) {
                inner.bytes -= filled_len(&dropped);
            }
        }
    }
}

fn filled_len(slot: &Slot) -> usize {
    match slot.get() {
        Some(Ok(chunk)) => chunk.len(),
        _ => 0,
    }
}

/// The kind byte and body of the object at `location`.
pub(crate) fn slice<'a>(chunk: &'a [u8], location: &Location) -> io::Result<&'a [u8]> {
    let start = location.inner_offset as usize;
    let end = start + location.inner_len as usize;
    chunk
        .get(start..end)
        .filter(|object| !object.is_empty())
        .ok_or_else(|| other("a pack index points outside its chunk"))
}

/// How much of a pack is written between starting what's there on its way
/// to the disk.
const FLUSH_EVERY: u64 = 16 << 20;

/// A chunk waiting to be compressed: its objects' IDs and bodies, and how
/// many bytes they come to with a kind byte each. The thread that
/// compresses the chunk also puts it together, so adding an object copies
/// nothing.
struct OpenChunk {
    tag: u8,
    objects: Vec<(ObjectId, Vec<u8>)>,
    bytes: usize,
}

struct Shared {
    /// Another handle on the pack's file, for starting what was written
    /// on its way to the disk while more is written.
    flushing: File,
    file: Mutex<(File, u64)>,
    entries: Mutex<Vec<(ObjectId, Location)>>,
    error: Mutex<Option<io::Error>>,
}

impl Shared {
    fn fail(&self, err: io::Error) {
        let mut slot = self.error.lock().unwrap_or_else(|err| err.into_inner());
        if slot.is_none() {
            *slot = Some(err);
        }
    }

    fn compress_and_write(&self, chunk: OpenChunk) {
        let result = (|| -> io::Result<()> {
            let mut data = Vec::with_capacity(chunk.bytes);
            let mut objects = Vec::with_capacity(chunk.objects.len());
            for (id, body) in chunk.objects {
                let offset = data.len() as u32;
                data.push(chunk.tag);
                data.extend_from_slice(&body);
                objects.push((id, offset, body.len() as u32 + 1));
            }
            let compressed = zstd::bulk::compress(&data, CHUNK_LEVEL)?;
            drop(data);
            let chunk_len =
                u32::try_from(compressed.len()).map_err(|_| other("a pack chunk is too large"))?;
            let chunk_offset = {
                let mut file = self.file.lock().unwrap_or_else(|err| err.into_inner());
                let offset = file.1;
                file.0.write_all(&compressed)?;
                file.1 += compressed.len() as u64;
                offset
            };
            // A large pack's last sync would otherwise wait for all of it
            // to be written out, after the download that filled it is over.
            let end = chunk_offset + compressed.len() as u64;
            if chunk_offset / FLUSH_EVERY != end / FLUSH_EVERY {
                let _ = self.flushing.sync_data();
            }
            let mut entries = self.entries.lock().unwrap_or_else(|err| err.into_inner());
            entries.extend(objects.into_iter().map(|(id, offset, len)| {
                (
                    id,
                    Location {
                        chunk_offset,
                        chunk_len,
                        inner_offset: offset,
                        inner_len: len,
                    },
                )
            }));
            Ok(())
        })();
        if let Err(err) = result {
            self.fail(err);
        }
    }
}

/// Writes a pack: objects go in, grouped by kind into chunks that several
/// threads compress and append to the file.
pub(crate) struct PackWriter {
    pack_path: PathBuf,
    index_path: PathBuf,
    shared: Arc<Shared>,
    open: HashMap<u8, OpenChunk>,
    added: crate::IdSet,
    sender: Option<SyncSender<OpenChunk>>,
    workers: Vec<JoinHandle<()>>,
}

impl PackWriter {
    /// Starts a pack at `dir/<name>.pack`, which must not exist.
    pub fn create(dir: &Path, name: &str) -> io::Result<PackWriter> {
        let pack_path = dir.join(format!("{name}.pack"));
        let index_path = dir.join(format!("{name}.idx"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pack_path)?;
        file.write_all(PACK_MAGIC)?;
        let shared = Arc::new(Shared {
            flushing: file.try_clone()?,
            file: Mutex::new((file, PACK_MAGIC.len() as u64)),
            entries: Mutex::new(Vec::new()),
            error: Mutex::new(None),
        });
        let threads = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(2)
            .clamp(1, 8);
        // A small queue, so a fast producer waits instead of holding every
        // chunk in memory.
        let (sender, receiver) = sync_channel::<OpenChunk>(threads);
        let receiver: Arc<Mutex<Receiver<OpenChunk>>> = Arc::new(Mutex::new(receiver));
        let workers = (0..threads)
            .map(|_| {
                let receiver = receiver.clone();
                let shared = shared.clone();
                std::thread::spawn(move || {
                    loop {
                        let next = receiver
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .recv();
                        match next {
                            Ok(chunk) => shared.compress_and_write(chunk),
                            Err(_) => break,
                        }
                    }
                })
            })
            .collect();
        Ok(PackWriter {
            pack_path,
            index_path,
            shared,
            open: HashMap::new(),
            added: crate::IdSet::default(),
            sender: Some(sender),
            workers,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
    }

    fn send(&mut self, chunk: OpenChunk) -> io::Result<()> {
        self.sender
            .as_ref()
            .expect("the writer isn't finished")
            .send(chunk)
            .map_err(|_| other("the pack's writers stopped"))
    }

    /// Adds an object. Adding one twice keeps the first.
    pub fn add(&mut self, id: ObjectId, kind: ObjectKind, body: Vec<u8>) -> io::Result<()> {
        if body.len() >= MAX_PACKED_OBJECT {
            return Err(other("the object is too large for a pack"));
        }
        if !self.added.insert(id) {
            return Ok(());
        }
        let tag = kind.tag();
        let needed = body.len() + 1;
        let full = self
            .open
            .get(&tag)
            .is_some_and(|chunk| chunk.bytes > 0 && chunk.bytes + needed > CHUNK_BYTES);
        if full && let Some(chunk) = self.open.remove(&tag) {
            self.send(chunk)?;
        }
        let chunk = self.open.entry(tag).or_insert_with(|| OpenChunk {
            tag,
            objects: Vec::new(),
            bytes: 0,
        });
        chunk.bytes += needed;
        chunk.objects.push((id, body));
        Ok(())
    }

    fn stop_workers(&mut self) {
        self.sender = None;
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }

    /// Writes the remaining chunks and the index. The files aren't synced;
    /// the caller does that before relying on them.
    pub fn finish(mut self) -> io::Result<PathBuf> {
        let mut tags: Vec<u8> = self.open.keys().copied().collect();
        tags.sort_unstable();
        for tag in tags {
            if let Some(chunk) = self.open.remove(&tag) {
                self.send(chunk)?;
            }
        }
        self.stop_workers();
        if let Some(err) = self
            .shared
            .error
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            return Err(err);
        }
        let entries = std::mem::take(
            &mut *self
                .shared
                .entries
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
        );
        let mut index = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.index_path)?;
        index.write_all(&encode_index(entries))?;
        Ok(self.index_path.clone())
    }

    /// Stops writing and deletes what was written.
    pub fn discard(mut self) {
        self.stop_workers();
        let _ = fs::remove_file(&self.pack_path);
        let _ = fs::remove_file(&self.index_path);
    }
}

impl Drop for PackWriter {
    fn drop(&mut self) {
        // A writer dropped without `finish` leaves nothing readable behind.
        if self.sender.is_some() {
            self.stop_workers();
            let _ = fs::remove_file(&self.pack_path);
        }
    }
}

/// Copies `pack` into a new pack in `dir` named `name`, leaving out the
/// objects in `without`. Returns the new index's path, or `None` if nothing
/// would be left.
pub(crate) fn rewrite_without(
    pack: &Pack,
    cache: &ChunkCache,
    dir: &Path,
    name: &str,
    without: &HashSet<ObjectId>,
) -> io::Result<Option<PathBuf>> {
    let mut entries = pack.index.entries()?;
    // In the order they were written, so chunks keep their neighbors.
    entries.sort_by_key(|(_, location)| (location.chunk_offset, location.inner_offset));
    let mut writer = PackWriter::create(dir, name)?;
    for (id, location) in entries {
        if without.contains(&id) {
            continue;
        }
        let chunk = cache.chunk(pack, &location)?;
        let object = slice(&chunk, &location)?;
        let kind = ObjectKind::from_tag(object[0])
            .ok_or_else(|| other("a packed object has an unknown kind"))?;
        writer.add(id, kind, object[1..].to_vec())?;
    }
    if writer.is_empty() {
        writer.discard();
        return Ok(None);
    }
    writer.finish().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pack_gives_back_what_went_in() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(dir.path(), "one").unwrap();
        let mut objects = Vec::new();
        for n in 0..5000u32 {
            let body = format!("object {n} ")
                .repeat((n % 97) as usize + 1)
                .into_bytes();
            let kind = if n % 3 == 0 {
                ObjectKind::Tree
            } else {
                ObjectKind::Blob
            };
            let id = ObjectId::hash(kind, &body);
            writer.add(id, kind, body.clone()).unwrap();
            objects.push((id, kind, body));
        }
        // One object larger than a chunk.
        let big = vec![7u8; CHUNK_BYTES + 10];
        let big_id = ObjectId::hash(ObjectKind::Blob, &big);
        writer.add(big_id, ObjectKind::Blob, big.clone()).unwrap();
        objects.push((big_id, ObjectKind::Blob, big));
        let index = writer.finish().unwrap();

        let pack = Pack::open(&index).unwrap();
        let cache = ChunkCache::default();
        assert_eq!(pack.len(), objects.len() as u64);
        for (id, kind, body) in &objects {
            let location = pack.find(id).unwrap().expect("the object is in the pack");
            let chunk = cache.chunk(&pack, &location).unwrap();
            let object = slice(&chunk, &location).unwrap();
            assert_eq!(object[0], kind.tag());
            assert_eq!(&object[1..], body.as_slice());
        }
        assert!(
            pack.find(&ObjectId::hash(ObjectKind::Blob, b"absent"))
                .unwrap()
                .is_none()
        );
        let mut ids = pack.ids().unwrap();
        ids.sort();
        let mut expected: Vec<ObjectId> = objects.iter().map(|(id, _, _)| *id).collect();
        expected.sort();
        assert_eq!(ids, expected);

        // Rewriting drops exactly what it's told to.
        let gone: HashSet<ObjectId> = objects.iter().take(10).map(|(id, _, _)| *id).collect();
        let rewritten = rewrite_without(&pack, &cache, dir.path(), "two", &gone)
            .unwrap()
            .unwrap();
        let smaller = Pack::open(&rewritten).unwrap();
        assert_eq!(smaller.len(), objects.len() as u64 - 10);
        for (id, _, body) in &objects {
            match smaller.find(id).unwrap() {
                Some(location) => {
                    let chunk = cache.chunk(&smaller, &location).unwrap();
                    assert_eq!(&slice(&chunk, &location).unwrap()[1..], body.as_slice());
                }
                None => assert!(gone.contains(id)),
            }
        }
        let everything: HashSet<ObjectId> = objects.iter().map(|(id, _, _)| *id).collect();
        assert!(
            rewrite_without(&pack, &cache, dir.path(), "three", &everything)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_damaged_index_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(dir.path(), "one").unwrap();
        let id = ObjectId::hash(ObjectKind::Blob, b"x");
        writer.add(id, ObjectKind::Blob, b"x".to_vec()).unwrap();
        let index = writer.finish().unwrap();
        let mut bytes = fs::read(&index).unwrap();
        bytes.truncate(bytes.len() - 1);
        fs::write(&index, bytes).unwrap();
        assert!(Pack::open(&index).is_err());
    }
}
