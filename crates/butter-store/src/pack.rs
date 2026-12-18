//! Packs: how objects, reviews, and timelines travel between a client and a
//! host. `docs/protocol.md` describes the format; this is its reference
//! implementation.
//!
//! A pack is one zstd frame. Inside are a magic number, entries, an end
//! entry, and a BLAKE3 checksum of everything before it. Object IDs aren't
//! sent: the reader computes each from the bytes, so a sender can't claim an
//! object has an ID it doesn't.

use std::io::{self, Read, Write};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};

use crate::encoding::{DecodeError, Reader, Writer};
use crate::id::{ChangeId, ObjectId};
use crate::object::{Commit, ObjectKind, StoredObject, Tree};
use crate::timeline::{Event, EventKind};

const MAGIC: &[u8; 8] = b"BTRPACK\x01";

const ENTRY_END: u8 = 0;
const ENTRY_OBJECT: u8 = 1;
const ENTRY_REVIEW: u8 = 2;
const ENTRY_TIMELINE: u8 = 3;

/// The largest zstd window a reader accepts, 2^27 bytes, so a pack can't make
/// the reader allocate more than that for decompression.
const MAX_WINDOW_LOG: u32 = 27;

/// The largest review file in a pack.
pub const MAX_REVIEW_BYTES: u64 = 64 << 10;

/// The largest timeline event in a pack.
pub const MAX_EVENT_BYTES: u64 = 1 << 20;

/// The most timeline segments in a pack.
pub const MAX_SEGMENTS: u64 = 10_000;

/// What a reader accepts. A pack over any limit is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Decompressed bytes in the whole pack.
    pub max_pack_bytes: u64,
    /// Bytes in one object's body.
    pub max_object_bytes: u64,
    /// Objects in the pack.
    pub max_pack_objects: u64,
    /// Bytes of events in one timeline.
    pub max_timeline_bytes: u64,
}

impl Default for Limits {
    /// The minimums `docs/protocol.md` asks hosts to support.
    fn default() -> Self {
        Limits {
            max_pack_bytes: 2 << 30,
            max_object_bytes: 64 << 20,
            max_pack_objects: 10_000_000,
            max_timeline_bytes: 16 << 20,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PackError {
    #[error("the pack is invalid: {0}")]
    Invalid(String),
    #[error("the pack is over the limit: {0}")]
    TooLarge(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl From<DecodeError> for PackError {
    fn from(err: DecodeError) -> Self {
        PackError::Invalid(err.to_string())
    }
}

fn invalid(message: impl Into<String>) -> PackError {
    PackError::Invalid(message.into())
}

/// An entry read from a pack, already checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// An object whose body decodes as its kind. `id` was computed from it.
    Object {
        id: ObjectId,
        kind: ObjectKind,
        body: Vec<u8>,
    },
    /// A review attestation file. Its signature isn't checked here.
    Review(String),
    /// A segment of a change's timeline. Every event decoded as version 2
    /// with no findings.
    Timeline {
        change: ChangeId,
        events: Vec<Event>,
    },
}

/// Writes a pack.
pub struct PackWriter<W: Write> {
    encoder: zstd::Encoder<'static, W>,
    hasher: blake3::Hasher,
}

impl<W: Write> PackWriter<W> {
    pub fn new(out: W) -> io::Result<Self> {
        let mut writer = PackWriter {
            encoder: zstd::Encoder::new(out, 3)?,
            hasher: blake3::Hasher::new(),
        };
        writer.encoder.set_pledged_src_size(None)?;
        // Still one frame: zstd compresses its blocks on several threads.
        let threads = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
            .clamp(1, 8);
        if threads > 1 {
            writer.encoder.multithread(threads as u32)?;
        }
        writer.write(MAGIC)?;
        Ok(writer)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hasher.update(bytes);
        self.encoder.write_all(bytes)
    }

    fn varint(&mut self, value: u64) -> io::Result<()> {
        let mut w = Writer::default();
        w.varint(value);
        self.write(&w.into_bytes())
    }

    /// Adds an object. Only blobs, trees, and commits travel.
    pub fn object(&mut self, kind: ObjectKind, body: &[u8]) -> io::Result<()> {
        let tag = match kind {
            ObjectKind::Blob | ObjectKind::Tree | ObjectKind::Commit => kind.tag(),
            ObjectKind::View | ObjectKind::Operation => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "views and operations never leave a machine",
                ));
            }
        };
        self.write(&[ENTRY_OBJECT, tag])?;
        self.varint(body.len() as u64)?;
        self.write(body)
    }

    /// Adds a review attestation file.
    pub fn review(&mut self, file: &str) -> io::Result<()> {
        self.write(&[ENTRY_REVIEW])?;
        self.varint(file.len() as u64)?;
        self.write(file.as_bytes())
    }

    /// Adds a change's timeline. Events should already be redacted, with no
    /// findings.
    pub fn timeline(&mut self, change: &ChangeId, events: &[Event]) -> io::Result<()> {
        self.write(&[ENTRY_TIMELINE])?;
        self.write(change.as_bytes())?;
        self.varint(events.len() as u64)?;
        for event in events {
            let body = event.encode();
            self.varint(body.len() as u64)?;
            self.write(&body)?;
        }
        Ok(())
    }

    /// Ends the pack and returns the output.
    pub fn finish(mut self) -> io::Result<W> {
        self.write(&[ENTRY_END])?;
        let checksum = *self.hasher.finalize().as_bytes();
        self.encoder.write_all(&checksum)?;
        self.encoder.finish()
    }
}

/// Reads decompressed pack bytes, hashing them and counting them against the
/// pack limit.
struct Source<R: Read> {
    inner: R,
    hasher: blake3::Hasher,
    read: u64,
    limit: u64,
    /// Whether bytes read go into the checksum. Off for the checksum itself.
    hashing: bool,
}

impl<R: Read> Source<R> {
    fn exact(&mut self, buf: &mut [u8]) -> Result<(), PackError> {
        self.read += buf.len() as u64;
        if self.read > self.limit {
            return Err(PackError::TooLarge(format!(
                "more than {} bytes decompressed",
                self.limit
            )));
        }
        self.inner.read_exact(buf).map_err(|err| {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                invalid("it ends early")
            } else {
                PackError::Io(err)
            }
        })?;
        if self.hashing {
            self.hasher.update(buf);
        }
        Ok(())
    }

    fn u8(&mut self) -> Result<u8, PackError> {
        let mut byte = [0];
        self.exact(&mut byte)?;
        Ok(byte[0])
    }

    /// A minimally encoded LEB128 varint of at most 10 bytes.
    fn varint(&mut self) -> Result<u64, PackError> {
        let mut bytes = [0u8; 10];
        let mut len = 0;
        loop {
            let byte = self.u8()?;
            bytes[len] = byte;
            len += 1;
            if byte & 0x80 == 0 {
                break;
            }
            if len == 10 {
                return Err(invalid("a varint is too long"));
            }
        }
        let mut reader = Reader::new(&bytes[..len]);
        let value = reader.varint()?;
        reader.finish()?;
        Ok(value)
    }

    fn bytes(&mut self, len: u64) -> Result<Vec<u8>, PackError> {
        let remaining = self.limit.saturating_sub(self.read);
        if len > remaining {
            return Err(PackError::TooLarge(format!(
                "more than {} bytes decompressed",
                self.limit
            )));
        }
        let mut buf = vec![0; len as usize];
        self.exact(&mut buf)?;
        Ok(buf)
    }
}

/// An entry as the reading thread hands it on: an object still to be
/// checked and hashed, or an entry that's ready.
enum Raw {
    Object { kind: ObjectKind, body: Vec<u8> },
    Ready(Entry),
}

/// What the reading thread and the checkers send the caller's thread.
enum Message<P> {
    Batch(u64, Result<Vec<(Entry, P)>, PackError>),
    /// The pack ended, after this many batches.
    End(u64, Result<(), PackError>),
}

/// Entries gathered to be checked together, so threads trade a few large
/// messages instead of one per object.
struct Batcher<'a> {
    items: Vec<Raw>,
    bytes: usize,
    sent: u64,
    out: &'a SyncSender<(u64, Vec<Raw>)>,
}

/// About how many bytes of entries go in one batch.
const BATCH_BYTES: usize = 1 << 20;
const BATCH_ENTRIES: usize = 1024;

impl Batcher<'_> {
    fn push(&mut self, raw: Raw, size: usize) -> Result<(), PackError> {
        self.items.push(raw);
        self.bytes += size;
        if self.bytes >= BATCH_BYTES || self.items.len() >= BATCH_ENTRIES {
            self.flush()?;
        }
        Ok(())
    }

    fn ready(&mut self, entry: Entry, size: usize) -> Result<(), PackError> {
        self.push(Raw::Ready(entry), size)
    }

    fn flush(&mut self) -> Result<(), PackError> {
        if self.items.is_empty() {
            return Ok(());
        }
        let items = std::mem::take(&mut self.items);
        self.bytes = 0;
        self.out
            .send((self.sent, items))
            // The caller's thread stopped, and reports why.
            .map_err(|_| invalid("reading stopped early"))?;
        self.sent += 1;
        Ok(())
    }
}

/// Checks a batch's objects against format.md and computes their IDs.
fn check_batch(items: Vec<Raw>) -> Result<Vec<Entry>, PackError> {
    items
        .into_iter()
        .map(|raw| match raw {
            Raw::Ready(entry) => Ok(entry),
            Raw::Object { kind, body } => {
                match kind {
                    ObjectKind::Tree => drop(Tree::decode(&body)?),
                    ObjectKind::Commit => drop(Commit::decode(&body)?),
                    _ => {}
                }
                let id = ObjectId::hash(kind, &body);
                Ok(Entry::Object { id, kind, body })
            }
        })
        .collect()
}

/// Reads and checks a pack, calling `visit` with each entry in order.
///
/// Entries are checked one at a time; the checksum is only known at the end.
/// Callers may store objects as they arrive, since each is checked against
/// its own ID, but MUST NOT act on the pack, such as by moving a bookmark,
/// unless this returns `Ok`.
///
/// One thread decompresses the pack and splits it into entries, several
/// check and hash objects, and `visit` runs on the caller's thread.
pub fn read(
    input: impl Read + Send,
    limits: &Limits,
    mut visit: impl FnMut(Entry) -> Result<(), PackError>,
) -> Result<(), PackError> {
    read_with(input, limits, |_| Ok(()), |entry, ()| visit(entry))
}

/// As [`read`], with `prepare` called on each checked entry by the checking
/// threads, and what it returns handed to `visit` with the entry. Work on
/// an entry that needs nothing from the entries before it belongs there,
/// since `visit` runs on one thread.
pub fn read_with<P: Send>(
    input: impl Read + Send,
    limits: &Limits,
    prepare: impl Fn(&Entry) -> Result<P, PackError> + Sync,
    mut visit: impl FnMut(Entry, P) -> Result<(), PackError>,
) -> Result<(), PackError> {
    let prepare = &prepare;
    let checkers = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(2)
        .clamp(1, 8);
    std::thread::scope(|scope| {
        let (raw_sender, raw_receiver) = sync_channel::<(u64, Vec<Raw>)>(checkers * 2);
        let raw_receiver = Arc::new(Mutex::new(raw_receiver));
        let (sender, receiver) = sync_channel::<Message<P>>(checkers * 2);
        for _ in 0..checkers {
            let raw_receiver = raw_receiver.clone();
            let sender = sender.clone();
            scope.spawn(move || {
                loop {
                    let next = raw_receiver
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .recv();
                    let Ok((sequence, items)) = next else { break };
                    let checked = check_batch(items).and_then(|entries| {
                        entries
                            .into_iter()
                            .map(|entry| prepare(&entry).map(|prepared| (entry, prepared)))
                            .collect()
                    });
                    if sender.send(Message::Batch(sequence, checked)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(raw_receiver);
        scope.spawn(move || {
            let mut batch = Batcher {
                items: Vec::new(),
                bytes: 0,
                sent: 0,
                out: &raw_sender,
            };
            let result = split(input, limits, &mut batch).and_then(|()| batch.flush());
            let _ = sender.send(Message::End(batch.sent, result));
        });

        let mut seen = crate::IdSet::default();
        let mut waiting = std::collections::BTreeMap::new();
        let mut next = 0u64;
        let mut end = None;
        loop {
            while let Some(checked) = waiting.remove(&next) {
                let entries: Vec<(Entry, P)> = checked?;
                for (entry, prepared) in entries {
                    if let Entry::Object { id, .. } = &entry
                        && !seen.insert(*id)
                    {
                        return Err(invalid(format!("object {} appears twice", id.to_hex())));
                    }
                    visit(entry, prepared)?;
                }
                next += 1;
            }
            if let Some((batches, _)) = &end
                && next == *batches
            {
                return end.take().expect("the end was just seen").1;
            }
            match receiver.recv() {
                Ok(Message::Batch(sequence, checked)) => {
                    waiting.insert(sequence, checked);
                }
                Ok(Message::End(batches, result)) => end = Some((batches, result)),
                Err(_) => return Err(invalid("reading stopped early")),
            }
        }
    })
}

/// Decompresses a pack and splits it into entries, checking its framing,
/// limits, and checksum.
fn split(input: impl Read, limits: &Limits, batch: &mut Batcher) -> Result<(), PackError> {
    let mut decoder = zstd::Decoder::new(input)?;
    decoder.window_log_max(MAX_WINDOW_LOG)?;
    let decoder = decoder.single_frame();
    let mut source = Source {
        // Entries are read a few bytes at a time.
        inner: io::BufReader::with_capacity(1 << 20, decoder),
        hasher: blake3::Hasher::new(),
        read: 0,
        limit: limits.max_pack_bytes,
        hashing: true,
    };
    let mut magic = [0; 8];
    source.exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("it doesn't start with the pack magic number"));
    }
    let mut objects = 0u64;
    let mut segments = std::collections::HashSet::new();
    loop {
        match source.u8()? {
            ENTRY_END => break,
            ENTRY_OBJECT => {
                objects += 1;
                if objects > limits.max_pack_objects {
                    return Err(PackError::TooLarge(format!(
                        "more than {} objects",
                        limits.max_pack_objects
                    )));
                }
                let kind = match source.u8()? {
                    1 => ObjectKind::Blob,
                    2 => ObjectKind::Tree,
                    3 => ObjectKind::Commit,
                    other => return Err(invalid(format!("object kind {other} can't be sent"))),
                };
                let len = source.varint()?;
                if len > limits.max_object_bytes {
                    return Err(PackError::TooLarge(format!(
                        "an object of {len} bytes is over {}",
                        limits.max_object_bytes
                    )));
                }
                let body = source.bytes(len)?;
                batch.push(Raw::Object { kind, body }, len as usize)?;
            }
            ENTRY_REVIEW => {
                let len = source.varint()?;
                if len > MAX_REVIEW_BYTES {
                    return Err(PackError::TooLarge("a review over 64 KiB".to_owned()));
                }
                let file = String::from_utf8(source.bytes(len)?)
                    .map_err(|_| invalid("a review isn't UTF-8"))?;
                batch.ready(Entry::Review(file), len as usize)?;
            }
            ENTRY_TIMELINE => {
                let mut change = [0; ChangeId::LEN];
                source.exact(&mut change)?;
                if !segments.insert(change) {
                    return Err(invalid("a change has two timeline segments"));
                }
                if segments.len() as u64 > MAX_SEGMENTS {
                    return Err(PackError::TooLarge(format!(
                        "more than {MAX_SEGMENTS} timeline segments"
                    )));
                }
                let count = source.varint()?;
                if count == 0 {
                    return Err(invalid("a timeline segment has no events"));
                }
                let mut events = Vec::new();
                let mut total = 0u64;
                for _ in 0..count {
                    let len = source.varint()?;
                    if len == 0 || len > MAX_EVENT_BYTES {
                        return Err(invalid(format!("a timeline event of {len} bytes")));
                    }
                    total = total.saturating_add(len);
                    if total > limits.max_timeline_bytes {
                        return Err(PackError::TooLarge(format!(
                            "a timeline over {} bytes",
                            limits.max_timeline_bytes
                        )));
                    }
                    let body = source.bytes(len)?;
                    if body.first() != Some(&2) {
                        return Err(invalid("a timeline event isn't version 2"));
                    }
                    let event = Event::decode(&body)?;
                    if !event.findings.is_empty() {
                        return Err(invalid("a timeline event still has findings"));
                    }
                    events.push(event);
                }
                // Redactions and unredactions point within their own segment.
                for event in &events {
                    if let EventKind::Redaction { event: target, .. }
                    | EventKind::Unredaction { event: target, .. } = event.kind
                        && target >= count
                    {
                        return Err(invalid("a redaction points outside its segment"));
                    }
                }
                batch.ready(
                    Entry::Timeline {
                        change: ChangeId::from_bytes(change),
                        events,
                    },
                    total as usize,
                )?;
            }
            other => return Err(invalid(format!("unknown entry type {other}"))),
        }
    }
    let expected = *source.hasher.finalize().as_bytes();
    source.hashing = false;
    let mut checksum = [0; 32];
    source.exact(&mut checksum)?;
    if checksum != expected {
        return Err(invalid("its checksum doesn't match"));
    }
    let mut rest = [0; 1];
    if source.inner.read(&mut rest)? != 0 {
        return Err(invalid("there are bytes after its end"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{EntryKind, Signature, Timestamp, TreeEntry};
    use crate::timeline::{Actor, EventKind};

    fn sample() -> (Vec<u8>, Vec<Entry>) {
        let blob = b"hello\n".to_vec();
        let blob_id = ObjectId::hash(ObjectKind::Blob, &blob);
        let tree = Tree::new(vec![TreeEntry {
            name: b"hello.txt".to_vec(),
            kind: EntryKind::File,
            id: blob_id,
            large: None,
        }])
        .unwrap();
        let person = Signature {
            name: "Mohammad".to_owned(),
            email: "m@example.com".to_owned(),
            timestamp: Timestamp {
                millis: 1_800_000_000_000,
                tz_offset_minutes: 0,
            },
        };
        let commit = Commit {
            tree: ObjectId::hash(ObjectKind::Tree, &tree.encode()),
            parents: vec![ObjectId::ROOT],
            change_id: ChangeId::from_bytes([7; 16]),
            author: person.clone(),
            committer: person,
            description: "Say hello\n".to_owned(),
        };
        let event = Event {
            time: Timestamp {
                millis: 1_800_000_000_000,
                tz_offset_minutes: 0,
            },
            actor: Actor::Person {
                name: "Mohammad".to_owned(),
                email: "m@example.com".to_owned(),
            },
            kind: EventKind::Prompt {
                text: "say hello".to_owned(),
            },
            findings: Vec::new(),
        };
        let mut writer = PackWriter::new(Vec::new()).unwrap();
        writer.object(ObjectKind::Blob, &blob).unwrap();
        writer.object(ObjectKind::Tree, &tree.encode()).unwrap();
        writer.object(ObjectKind::Commit, &commit.encode()).unwrap();
        writer.review("butter review v1\n").unwrap();
        writer
            .timeline(&commit.change_id, std::slice::from_ref(&event))
            .unwrap();
        let bytes = writer.finish().unwrap();
        let entries = vec![
            Entry::Object {
                id: blob_id,
                kind: ObjectKind::Blob,
                body: blob,
            },
            Entry::Object {
                id: ObjectId::hash(ObjectKind::Tree, &tree.encode()),
                kind: ObjectKind::Tree,
                body: tree.encode(),
            },
            Entry::Object {
                id: ObjectId::hash(ObjectKind::Commit, &commit.encode()),
                kind: ObjectKind::Commit,
                body: commit.encode(),
            },
            Entry::Review("butter review v1\n".to_owned()),
            Entry::Timeline {
                change: commit.change_id,
                events: vec![event],
            },
        ];
        (bytes, entries)
    }

    fn read_all(bytes: &[u8], limits: &Limits) -> Result<Vec<Entry>, PackError> {
        let mut entries = Vec::new();
        read(bytes, limits, |entry| {
            entries.push(entry);
            Ok(())
        })?;
        Ok(entries)
    }

    /// The decompressed contents of a pack.
    fn raw(bytes: &[u8]) -> Vec<u8> {
        zstd::decode_all(bytes).unwrap()
    }

    fn compress(raw: &[u8]) -> Vec<u8> {
        zstd::encode_all(raw, 3).unwrap()
    }

    /// `raw` with its checksum recomputed, so a test reaches the check it
    /// means to.
    fn resealed(mut raw: Vec<u8>) -> Vec<u8> {
        let body = raw.len() - 32;
        let checksum = *blake3::hash(&raw[..body]).as_bytes();
        raw[body..].copy_from_slice(&checksum);
        compress(&raw)
    }

    #[test]
    fn packs_round_trip() {
        let (bytes, entries) = sample();
        assert_eq!(read_all(&bytes, &Limits::default()).unwrap(), entries);
    }

    #[test]
    fn rejects_damaged_or_hostile_packs() {
        let (bytes, _) = sample();
        let limits = Limits::default();
        let rejects = |pack: &[u8], why: &str| {
            let err = read_all(pack, &limits).unwrap_err().to_string();
            assert!(err.contains(why), "{err}");
        };

        let mut flipped = raw(&bytes);
        let at = flipped.len() - 40;
        flipped[at] ^= 1;
        rejects(&compress(&flipped), "");

        let mut trailing = raw(&bytes);
        trailing.push(0);
        rejects(&compress(&trailing), "after its end");

        rejects(&compress(b"NOTAPACK"), "magic");

        // A view, which must never travel.
        let mut view = MAGIC.to_vec();
        view.extend([ENTRY_OBJECT, 4, 0, ENTRY_END]);
        view.extend([0; 32]);
        rejects(&resealed(view), "kind 4");

        // A tree that isn't sorted.
        let mut w = Writer::default();
        w.u8(1);
        w.varint(2);
        for name in [b"b", b"a"] {
            w.u8(1);
            w.bytes(name);
            w.object_id(&ObjectId::from_bytes([1; 32]));
        }
        let tree = w.into_bytes();
        let mut unsorted = MAGIC.to_vec();
        unsorted.extend([ENTRY_OBJECT, 2, tree.len() as u8]);
        unsorted.extend(&tree);
        unsorted.push(ENTRY_END);
        unsorted.extend([0; 32]);
        rejects(&resealed(unsorted), "invalid");

        // Over the size limit, counted after decompression.
        let small = Limits {
            max_pack_bytes: 64,
            ..limits
        };
        let big = {
            let mut writer = PackWriter::new(Vec::new()).unwrap();
            writer.object(ObjectKind::Blob, &[0; 10_000]).unwrap();
            writer.finish().unwrap()
        };
        assert!(big.len() < 200, "compresses well: {}", big.len());
        assert!(matches!(
            read_all(&big, &small),
            Err(PackError::TooLarge(_))
        ));
    }

    #[test]
    fn rejects_timeline_events_with_findings() {
        let mut event = match sample().1.pop().unwrap() {
            Entry::Timeline { events, .. } => events[0].clone(),
            _ => unreachable!(),
        };
        event.findings.push(crate::timeline::Finding {
            rule: "r".to_owned(),
            start: 0,
            end: 3,
        });
        let mut writer = PackWriter::new(Vec::new()).unwrap();
        writer
            .timeline(&ChangeId::from_bytes([7; 16]), &[event])
            .unwrap();
        let pack = writer.finish().unwrap();
        let err = read_all(&pack, &Limits::default()).unwrap_err().to_string();
        assert!(err.contains("findings"), "{err}");
    }
}
