//! Object types and their encodings. `docs/format.md` describes the same
//! formats for other implementations.

use std::collections::{BTreeMap, BTreeSet};

use crate::encoding::{DecodeError, Reader, Writer};
use crate::id::{ChangeId, ObjectId};

const FORMAT_VERSION: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Blob,
    Tree,
    Commit,
    View,
    Operation,
}

impl ObjectKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::View => "view",
            Self::Operation => "operation",
        }
    }

    pub(crate) fn tag(self) -> u8 {
        match self {
            Self::Blob => 1,
            Self::Tree => 2,
            Self::Commit => 3,
            Self::View => 4,
            Self::Operation => 5,
        }
    }

    pub(crate) fn from_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            1 => Self::Blob,
            2 => Self::Tree,
            3 => Self::Commit,
            4 => Self::View,
            5 => Self::Operation,
            _ => return None,
        })
    }
}

/// An object that the store can encode and decode.
pub trait StoredObject: Sized {
    const KIND: ObjectKind;
    fn encode(&self) -> Vec<u8>;
    fn decode(body: &[u8]) -> Result<Self, DecodeError>;
}

/// The kinds of tree entries. The first four match the file modes Git
/// supports; large files are regular files kept apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    File,
    Executable,
    Symlink,
    Tree,
    /// A file whose contents are kept outside the object store, and sent
    /// and fetched apart from packs. Its ID is the blob ID its contents
    /// would have.
    LargeFile,
    LargeExecutable,
}

impl EntryKind {
    pub fn tag(self) -> u8 {
        match self {
            Self::File => 1,
            Self::Executable => 2,
            Self::Symlink => 3,
            Self::Tree => 4,
            Self::LargeFile => 5,
            Self::LargeExecutable => 6,
        }
    }

    pub fn from_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            1 => Self::File,
            2 => Self::Executable,
            3 => Self::Symlink,
            4 => Self::Tree,
            5 => Self::LargeFile,
            6 => Self::LargeExecutable,
            _ => return None,
        })
    }

    /// Whether the entry's contents are a large file's, outside the object
    /// store.
    pub fn is_large(self) -> bool {
        matches!(self, Self::LargeFile | Self::LargeExecutable)
    }

    /// Whether the file is executable.
    pub fn is_executable(self) -> bool {
        matches!(self, Self::Executable | Self::LargeExecutable)
    }

    /// This kind of file kept as a large file, or not.
    pub fn with_large(self, large: bool) -> Self {
        match (self, large) {
            (Self::File | Self::LargeFile, true) => Self::LargeFile,
            (Self::Executable | Self::LargeExecutable, true) => Self::LargeExecutable,
            (Self::LargeFile, false) => Self::File,
            (Self::LargeExecutable, false) => Self::Executable,
            (kind, _) => kind,
        }
    }
}

/// The longest file name most filesystems accept.
pub const MAX_NAME_LEN: usize = 255;

/// Directories that hold version-control metadata. Trees may never contain
/// them, at any depth, and snapshots never record them. Checking one out
/// could overwrite butter's, Git's, or jj's repository data.
pub const RESERVED_NAMES: [&str; 3] = [".butter", ".git", ".jj"];

/// Whether a file system could treat `name` as the same file as
/// `reserved`. macOS ignores case, and HFS+ also ignores some invisible
/// Unicode code points, so `.GIT` and `.git` followed by U+200C both name
/// `.git` there. This follows Git's check for CVE-2014-9390.
pub fn names_match(name: &[u8], reserved: &str) -> bool {
    match std::str::from_utf8(name) {
        Ok(name) => {
            let visible: String = name.chars().filter(|c| !is_hfs_ignorable(*c)).collect();
            visible.eq_ignore_ascii_case(reserved)
        }
        Err(_) => name.eq_ignore_ascii_case(reserved.as_bytes()),
    }
}

/// Code points HFS+ drops when comparing names.
pub fn is_hfs_ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
    )
}

pub fn is_reserved_name(name: &[u8]) -> bool {
    RESERVED_NAMES
        .iter()
        .any(|reserved| names_match(name, reserved))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid file name {name:?}: {reason}")]
pub struct InvalidName {
    pub name: String,
    pub reason: &'static str,
}

/// Checks that `name` is safe to use as one path component on disk.
pub fn validate_name(name: &[u8]) -> Result<(), InvalidName> {
    let reason = if name.is_empty() {
        Some("it is empty")
    } else if name == b"." || name == b".." {
        Some("it refers to a directory")
    } else if name.contains(&b'/') {
        Some("it contains a slash")
    } else if name.contains(&0) {
        Some("it contains a NUL byte")
    } else if name.len() > MAX_NAME_LEN {
        Some("it is longer than 255 bytes")
    } else if is_reserved_name(name) {
        Some("the name is reserved")
    } else {
        None
    };
    match reason {
        Some(reason) => Err(InvalidName {
            name: String::from_utf8_lossy(name).into_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: Vec<u8>,
    pub kind: EntryKind,
    pub id: ObjectId,
    /// A large file's size and SHA-256, which an entry has exactly when its
    /// kind is a large file's.
    pub large: Option<LargeMeta>,
}

/// What a large file's entry records besides its ID: its size, so a client
/// knows what a download costs before it starts, and its contents' SHA-256,
/// which Git LFS names it by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LargeMeta {
    pub size: u64,
    pub sha256: [u8; 32],
}

impl LargeMeta {
    pub fn sha256_hex(&self) -> String {
        self.sha256
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// A directory listing, sorted by name with no duplicates.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tree {
    entries: Vec<TreeEntry>,
}

impl Tree {
    pub fn new(mut entries: Vec<TreeEntry>) -> Result<Self, DecodeError> {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Self::from_sorted(entries)
    }

    fn from_sorted(entries: Vec<TreeEntry>) -> Result<Self, DecodeError> {
        let empty_tree = Tree::empty_id();
        for entry in &entries {
            validate_name(&entry.name).map_err(|err| DecodeError::new(err.to_string()))?;
            // Empty directories aren't tracked, so each set of files has
            // exactly one tree.
            if entry.kind.is_large() != entry.large.is_some() {
                return Err(DecodeError::new(format!(
                    "entry {} has a large file's size and SHA-256 only if it's a large file",
                    String::from_utf8_lossy(&entry.name)
                )));
            }
            if entry.kind == EntryKind::Tree && entry.id == empty_tree {
                return Err(DecodeError::new(format!(
                    "directory {} is empty",
                    String::from_utf8_lossy(&entry.name)
                )));
            }
        }
        if entries.windows(2).any(|pair| pair[0].name >= pair[1].name) {
            return Err(DecodeError::new(
                "tree entries are not sorted or contain duplicates",
            ));
        }
        Ok(Self { entries })
    }

    /// The ID of the tree with no entries.
    pub fn empty_id() -> ObjectId {
        ObjectId::hash(ObjectKind::Tree, &Tree::default().encode())
    }

    pub fn entries(&self) -> &[TreeEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, name: &[u8]) -> Option<&TreeEntry> {
        self.entries
            .binary_search_by(|entry| entry.name.as_slice().cmp(name))
            .ok()
            .map(|index| &self.entries[index])
    }
}

impl StoredObject for Tree {
    const KIND: ObjectKind = ObjectKind::Tree;

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        w.length(self.entries.len());
        for entry in &self.entries {
            w.u8(entry.kind.tag());
            w.bytes(&entry.name);
            w.object_id(&entry.id);
            if let Some(large) = &entry.large {
                w.varint(large.size);
                w.array(&large.sha256);
            }
        }
        w.into_bytes()
    }

    fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(body);
        r.version(FORMAT_VERSION)?;
        // Kind, a one-byte name length, a one-byte name, and an ID.
        let count = r.count(3 + ObjectId::LEN)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = EntryKind::from_tag(r.u8()?)
                .ok_or_else(|| DecodeError::new("unknown tree entry kind"))?;
            let name = r.bytes()?.to_vec();
            let id = r.object_id()?;
            let large = if kind.is_large() {
                Some(LargeMeta {
                    size: r.varint()?,
                    sha256: r.array()?,
                })
            } else {
                None
            };
            entries.push(TreeEntry {
                name,
                kind,
                id,
                large,
            });
        }
        r.finish()?;
        Self::from_sorted(entries)
    }
}

impl Tree {
    /// The object each entry of an encoded tree refers to, without building
    /// the tree. The body must be one [`Tree::decode`] accepts; this skips
    /// its checks of names and order.
    pub fn references(body: &[u8]) -> Result<Vec<(ObjectId, EntryKind)>, DecodeError> {
        let mut references = Vec::new();
        Self::each_entry(body, |kind, _, id, _| references.push((id, kind)))?;
        Ok(references)
    }

    /// Calls `visit` with each entry's kind, name, ID, and what a large
    /// file's entry records, without building the tree. The body must be one [`Tree::decode`] accepts; this skips
    /// its checks of names and order.
    pub fn each_entry(
        body: &[u8],
        mut visit: impl FnMut(EntryKind, &[u8], ObjectId, Option<LargeMeta>),
    ) -> Result<(), DecodeError> {
        let mut r = Reader::new(body);
        r.version(FORMAT_VERSION)?;
        let count = r.count(3 + ObjectId::LEN)?;
        for _ in 0..count {
            let kind = EntryKind::from_tag(r.u8()?)
                .ok_or_else(|| DecodeError::new("unknown tree entry kind"))?;
            let name = r.bytes()?;
            let id = r.object_id()?;
            let large = if kind.is_large() {
                Some(LargeMeta {
                    size: r.varint()?,
                    sha256: r.array()?,
                })
            } else {
                None
            };
            visit(kind, name, id, large);
        }
        r.finish()
    }
}

/// Who made a commit or operation, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    pub name: String,
    pub email: String,
    pub timestamp: Timestamp,
}

/// Milliseconds since the Unix epoch, and the local time zone's offset from
/// UTC in minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp {
    pub millis: i64,
    pub tz_offset_minutes: i16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub change_id: ChangeId,
    pub author: Signature,
    pub committer: Signature,
    pub description: String,
}

pub(crate) fn write_timestamp(w: &mut Writer, timestamp: &Timestamp) {
    w.i64(timestamp.millis);
    w.i16(timestamp.tz_offset_minutes);
}

pub(crate) fn read_timestamp(r: &mut Reader) -> Result<Timestamp, DecodeError> {
    Ok(Timestamp {
        millis: r.i64()?,
        tz_offset_minutes: r.i16()?,
    })
}

fn write_signature(w: &mut Writer, signature: &Signature) {
    w.str(&signature.name);
    w.str(&signature.email);
    write_timestamp(w, &signature.timestamp);
}

fn read_signature(r: &mut Reader) -> Result<Signature, DecodeError> {
    Ok(Signature {
        name: r.str()?.to_owned(),
        email: r.str()?.to_owned(),
        timestamp: read_timestamp(r)?,
    })
}

fn write_ids(w: &mut Writer, ids: &[ObjectId]) {
    w.length(ids.len());
    for id in ids {
        w.object_id(id);
    }
}

fn read_ids(r: &mut Reader) -> Result<Vec<ObjectId>, DecodeError> {
    let count = r.count(ObjectId::LEN)?;
    (0..count).map(|_| r.object_id()).collect()
}

impl StoredObject for Commit {
    const KIND: ObjectKind = ObjectKind::Commit;

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        w.object_id(&self.tree);
        write_ids(&mut w, &self.parents);
        w.change_id(&self.change_id);
        write_signature(&mut w, &self.author);
        write_signature(&mut w, &self.committer);
        w.str(&self.description);
        w.into_bytes()
    }

    fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(body);
        r.version(FORMAT_VERSION)?;
        let commit = Self {
            tree: r.object_id()?,
            parents: read_ids(&mut r)?,
            change_id: r.change_id()?,
            author: read_signature(&mut r)?,
            committer: read_signature(&mut r)?,
            description: r.str()?.to_owned(),
        };
        r.finish()?;
        validate_parents(&commit.parents)?;
        if commit.tree == ObjectId::ROOT || commit.change_id == ChangeId::ROOT {
            return Err(DecodeError::new(
                "a commit's tree and change ID can't be all zeros",
            ));
        }
        Ok(commit)
    }
}

/// Checks that a commit's parents are distinct and that only a commit with a
/// single parent can start from the root, so each history has one encoding.
fn validate_parents(parents: &[ObjectId]) -> Result<(), DecodeError> {
    if parents.is_empty() {
        return Err(DecodeError::new(
            "commit has no parents; only the virtual root commit may",
        ));
    }
    if parents.len() > 1 && parents.contains(&ObjectId::ROOT) {
        return Err(DecodeError::new(
            "a merge commit can't have the root as a parent",
        ));
    }
    let mut sorted = parents.to_vec();
    sorted.sort();
    if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(DecodeError::new("commit lists a parent twice"));
    }
    Ok(())
}

/// The state of the repository after an operation: which commits are
/// visible, and the workspaces.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct View {
    pub heads: BTreeSet<ObjectId>,
    pub workspaces: BTreeMap<String, Workspace>,
    /// Local bookmarks: names pointing to commits.
    pub bookmarks: BTreeMap<String, ObjectId>,
    /// Each remote's bookmarks as last fetched or pushed, by remote name.
    pub remote_bookmarks: BTreeMap<String, BTreeMap<String, ObjectId>>,
}

impl View {
    /// Moves local bookmarks pointing at `old` to `new`, as when a commit
    /// is rewritten.
    pub fn move_bookmarks(&mut self, old: &ObjectId, new: &ObjectId) {
        for target in self.bookmarks.values_mut() {
            if target == old {
                *target = *new;
            }
        }
    }
}

/// Whether `name` can name a bookmark, by the rules in `docs/protocol.md`:
/// 1 to 255 bytes of letters, digits, `.`, `_`, `-`, and `/`, split at `/`
/// into components that are non-empty, don't start with `.` or `-`, and
/// don't end with `.` or `.lock`.
pub fn is_valid_bookmark_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/'))
        && name.split('/').all(|component| {
            !component.is_empty()
                && !component.starts_with(['.', '-'])
                && !component.ends_with('.')
                && !component.ends_with(".lock")
        })
}

fn write_bookmarks(w: &mut Writer, bookmarks: &BTreeMap<String, ObjectId>) {
    w.length(bookmarks.len());
    for (name, target) in bookmarks {
        w.str(name);
        w.object_id(target);
    }
}

fn read_bookmarks(r: &mut Reader) -> Result<BTreeMap<String, ObjectId>, DecodeError> {
    // A one-byte name length, a one-byte name, and an ID.
    let count = r.count(2 + ObjectId::LEN)?;
    let mut bookmarks = BTreeMap::new();
    let mut previous: Option<String> = None;
    for _ in 0..count {
        let name = r.str()?.to_owned();
        if previous.as_ref().is_some_and(|previous| *previous >= name) {
            return Err(DecodeError::new("bookmark names are not sorted"));
        }
        if !is_valid_bookmark_name(&name) {
            return Err(DecodeError::new(format!("invalid bookmark name {name:?}")));
        }
        let target = r.object_id()?;
        if target == ObjectId::ROOT {
            return Err(DecodeError::new("a bookmark points at the root commit"));
        }
        previous = Some(name.clone());
        bookmarks.insert(name, target);
    }
    Ok(bookmarks)
}

/// Whether `name` can name a workspace: letters, digits, `.`, `_`, and `-`,
/// up to 64 bytes, not starting with `.` or `-`. Names become directory
/// names, so these rules keep a name from ever reaching outside the
/// workspaces folder.
pub fn is_valid_workspace_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['.', '-'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// A workspace: a directory with its own working-copy commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// The commit checked out in the workspace.
    pub commit: ObjectId,
    /// The workspace's directory. Empty for the default workspace, which is
    /// the repository's own directory.
    pub path: Vec<u8>,
    /// The agent working in the workspace, if one is.
    pub agent: Option<Agent>,
}

/// An AI agent working in a workspace. Each field is empty when unknown.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Agent {
    pub name: String,
    pub model: String,
    /// The tool running the agent, such as Claude Code or OpenCode.
    pub harness: String,
    /// The harness's ID for the agent's session.
    pub session: String,
}

const VIEW_VERSION: u8 = 1;

/// Development builds wrote version 2 views, which also listed timeline
/// segments. Timelines now live outside views, so those entries are skipped.
const VIEW_VERSION_WITH_TIMELINES: u8 = 2;

/// Views with bookmarks. Views without any are still written as version 1,
/// so their IDs don't change.
const VIEW_VERSION_WITH_BOOKMARKS: u8 = 3;

pub(crate) fn write_agent(w: &mut Writer, agent: &Agent) {
    w.str(&agent.name);
    w.str(&agent.model);
    w.str(&agent.harness);
    w.str(&agent.session);
}

pub(crate) fn read_agent(r: &mut Reader) -> Result<Agent, DecodeError> {
    Ok(Agent {
        name: r.str()?.to_owned(),
        model: r.str()?.to_owned(),
        harness: r.str()?.to_owned(),
        session: r.str()?.to_owned(),
    })
}

impl StoredObject for View {
    const KIND: ObjectKind = ObjectKind::View;

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        let has_bookmarks = !self.bookmarks.is_empty() || !self.remote_bookmarks.is_empty();
        w.u8(if has_bookmarks {
            VIEW_VERSION_WITH_BOOKMARKS
        } else {
            VIEW_VERSION
        });
        write_ids(&mut w, &self.heads.iter().copied().collect::<Vec<_>>());
        w.length(self.workspaces.len());
        for (name, workspace) in &self.workspaces {
            w.str(name);
            w.object_id(&workspace.commit);
            w.bytes(&workspace.path);
            match &workspace.agent {
                None => w.u8(0),
                Some(agent) => {
                    w.u8(1);
                    write_agent(&mut w, agent);
                }
            }
        }
        if has_bookmarks {
            write_bookmarks(&mut w, &self.bookmarks);
            w.length(self.remote_bookmarks.len());
            for (remote, bookmarks) in &self.remote_bookmarks {
                w.str(remote);
                write_bookmarks(&mut w, bookmarks);
            }
        }
        w.into_bytes()
    }

    fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(body);
        let version = r.u8()?;
        let has_timelines = match version {
            VIEW_VERSION | VIEW_VERSION_WITH_BOOKMARKS => false,
            VIEW_VERSION_WITH_TIMELINES => true,
            version => {
                return Err(DecodeError::new(format!(
                    "unsupported format version {version}"
                )));
            }
        };
        let heads = read_ids(&mut r)?;
        // A one-byte name length, a one-byte name, an ID, an empty path, and
        // an agent marker.
        let workspace_count = r.count(4 + ObjectId::LEN)?;
        let mut workspaces = BTreeMap::new();
        let mut previous_name: Option<&str> = None;
        for _ in 0..workspace_count {
            let name = r.str()?;
            if previous_name.is_some_and(|previous| previous >= name) {
                return Err(DecodeError::new("workspace names are not sorted"));
            }
            if !is_valid_workspace_name(name) {
                return Err(DecodeError::new(format!("invalid workspace name {name:?}")));
            }
            previous_name = Some(name);
            let commit = r.object_id()?;
            let path = r.bytes()?.to_vec();
            let agent = match r.u8()? {
                0 => None,
                1 => Some(read_agent(&mut r)?),
                _ => return Err(DecodeError::new("invalid agent marker")),
            };
            workspaces.insert(
                name.to_owned(),
                Workspace {
                    commit,
                    path,
                    agent,
                },
            );
        }
        if has_timelines {
            let count = r.count(ChangeId::LEN + ObjectId::LEN)?;
            for _ in 0..count {
                r.change_id()?;
                r.object_id()?;
            }
        }
        let mut bookmarks = BTreeMap::new();
        let mut remote_bookmarks = BTreeMap::new();
        if version == VIEW_VERSION_WITH_BOOKMARKS {
            bookmarks = read_bookmarks(&mut r)?;
            // A one-byte remote name and an empty bookmark list.
            let remote_count = r.count(3)?;
            let mut previous: Option<String> = None;
            for _ in 0..remote_count {
                let remote = r.str()?.to_owned();
                if previous
                    .as_ref()
                    .is_some_and(|previous| *previous >= remote)
                {
                    return Err(DecodeError::new("remote names are not sorted"));
                }
                if !is_valid_workspace_name(&remote) {
                    return Err(DecodeError::new(format!("invalid remote name {remote:?}")));
                }
                let remote_marks = read_bookmarks(&mut r)?;
                if remote_marks.is_empty() {
                    return Err(DecodeError::new("a remote is listed with no bookmarks"));
                }
                previous = Some(remote.clone());
                remote_bookmarks.insert(remote, remote_marks);
            }
            if bookmarks.is_empty() && remote_bookmarks.is_empty() {
                return Err(DecodeError::new("a version 3 view has no bookmarks"));
            }
        }
        r.finish()?;
        if heads.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(DecodeError::new("view heads are not sorted"));
        }
        Ok(Self {
            heads: heads.into_iter().collect(),
            workspaces,
            bookmarks,
            remote_bookmarks,
        })
    }
}

/// An operation that reverses an earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revert {
    /// Undid the effect of this operation.
    Undo(ObjectId),
    /// Reapplied what this undo operation undid.
    Redo(ObjectId),
}

/// One entry in the operation log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub parents: Vec<ObjectId>,
    pub view: ObjectId,
    pub time: Timestamp,
    pub user: String,
    pub host: String,
    /// The workspace the operation ran in.
    pub workspace: String,
    pub description: String,
    pub revert: Option<Revert>,
}

impl StoredObject for Operation {
    const KIND: ObjectKind = ObjectKind::Operation;

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        write_ids(&mut w, &self.parents);
        w.object_id(&self.view);
        write_timestamp(&mut w, &self.time);
        w.str(&self.user);
        w.str(&self.host);
        w.str(&self.workspace);
        w.str(&self.description);
        match &self.revert {
            None => w.u8(0),
            Some(Revert::Undo(id)) => {
                w.u8(1);
                w.object_id(id);
            }
            Some(Revert::Redo(id)) => {
                w.u8(2);
                w.object_id(id);
            }
        }
        w.into_bytes()
    }

    fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(body);
        r.version(FORMAT_VERSION)?;
        let operation = Self {
            parents: read_ids(&mut r)?,
            view: r.object_id()?,
            time: read_timestamp(&mut r)?,
            user: r.str()?.to_owned(),
            host: r.str()?.to_owned(),
            workspace: r.str()?.to_owned(),
            description: r.str()?.to_owned(),
            revert: match r.u8()? {
                0 => None,
                1 => Some(Revert::Undo(r.object_id()?)),
                2 => Some(Revert::Redo(r.object_id()?)),
                _ => return Err(DecodeError::new("invalid revert marker")),
            },
        };
        r.finish()?;
        Ok(operation)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn id(byte: u8) -> ObjectId {
        ObjectId::from_bytes([byte; 32])
    }

    fn arb_id() -> impl Strategy<Value = ObjectId> {
        any::<[u8; 32]>().prop_map(ObjectId::from_bytes)
    }

    fn arb_name() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(any::<u8>(), 1..20)
            .prop_filter("valid names only", |name| validate_name(name).is_ok())
    }

    fn arb_kind() -> impl Strategy<Value = EntryKind> {
        prop_oneof![
            Just(EntryKind::File),
            Just(EntryKind::Executable),
            Just(EntryKind::Symlink),
            Just(EntryKind::Tree),
            Just(EntryKind::LargeFile),
            Just(EntryKind::LargeExecutable),
        ]
    }

    fn arb_signature() -> impl Strategy<Value = Signature> {
        (".*", ".*", any::<i64>(), any::<i16>()).prop_map(|(name, email, millis, tz)| Signature {
            name,
            email,
            timestamp: Timestamp {
                millis,
                tz_offset_minutes: tz,
            },
        })
    }

    proptest! {
        #[test]
        fn tree_round_trips(
            entries in prop::collection::btree_map(
                arb_name(),
                (arb_kind(), arb_id(), any::<u64>(), any::<[u8; 32]>()),
                0..20,
            )
        ) {
            let entries = entries
                .into_iter()
                .map(|(name, (kind, id, size, sha256))| TreeEntry {
                    name,
                    kind,
                    id,
                    large: kind.is_large().then_some(LargeMeta { size, sha256 }),
                })
                .collect();
            let tree = Tree::new(entries).unwrap();
            prop_assert_eq!(Tree::decode(&tree.encode()).unwrap(), tree);
        }

        #[test]
        fn commit_round_trips(
            tree in arb_id(),
            parents in prop::collection::vec(arb_id(), 1..4),
            change in any::<[u8; 16]>(),
            author in arb_signature(),
            committer in arb_signature(),
            description in ".*",
        ) {
            let commit = Commit {
                tree,
                parents,
                change_id: ChangeId::from_bytes(change),
                author,
                committer,
                description,
            };
            prop_assert_eq!(Commit::decode(&commit.encode()).unwrap(), commit);
        }

        #[test]
        fn decoding_garbage_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
            let _ = Tree::decode(&bytes);
            let _ = Commit::decode(&bytes);
            let _ = View::decode(&bytes);
            let _ = Operation::decode(&bytes);
        }
    }

    #[test]
    fn rejects_unsafe_names() {
        for name in [
            &b""[..],
            b".",
            b"..",
            b"a/b",
            b"a\0b",
            b".butter",
            b".BUTTER",
            b".git",
            b".Git",
            b".jj",
            b".JJ",
            ".git\u{200c}".as_bytes(),
            "\u{feff}.butter".as_bytes(),
            ".b\u{200d}utter".as_bytes(),
        ] {
            assert!(validate_name(name).is_err(), "{name:?} should be rejected");
        }
        assert!(validate_name(&[b'a'; 256]).is_err());
        assert!(validate_name(b".butterfly").is_ok());
        assert!(validate_name(b".gitignore").is_ok());
        assert!(validate_name(b".jjconfig").is_ok());
        assert!(validate_name(&[b'.', b'g', b'i', b't', 0xff]).is_ok());
    }

    #[test]
    fn rejects_unsorted_or_duplicate_tree_entries() {
        let entry = |name: &[u8]| TreeEntry {
            name: name.to_vec(),
            kind: EntryKind::File,
            id: id(1),
            large: None,
        };
        assert!(Tree::new(vec![entry(b"a"), entry(b"a")]).is_err());

        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        w.length(2);
        for name in [b"b", b"a"] {
            w.u8(1);
            w.bytes(name);
            w.object_id(&id(1));
        }
        assert!(Tree::decode(&w.into_bytes()).is_err());
    }

    #[test]
    fn rejects_duplicate_or_mixed_root_parents() {
        let signature = Signature {
            name: String::new(),
            email: String::new(),
            timestamp: Timestamp {
                millis: 0,
                tz_offset_minutes: 0,
            },
        };
        let commit = |parents: Vec<ObjectId>| Commit {
            tree: id(1),
            parents,
            change_id: ChangeId::from_bytes([1; 16]),
            author: signature.clone(),
            committer: signature.clone(),
            description: String::new(),
        };
        assert!(Commit::decode(&commit(vec![id(2), id(2)]).encode()).is_err());
        assert!(Commit::decode(&commit(vec![id(2), ObjectId::ROOT]).encode()).is_err());
        assert!(Commit::decode(&commit(vec![]).encode()).is_err());
        assert!(Commit::decode(&commit(vec![id(2), id(3)]).encode()).is_ok());
    }

    #[test]
    fn rejects_counts_larger_than_the_data() {
        let mut w = Writer::default();
        w.u8(FORMAT_VERSION);
        w.length(1 << 30);
        assert!(Tree::decode(&w.into_bytes()).is_err());
    }

    #[test]
    fn rejects_empty_subtrees() {
        let entry = TreeEntry {
            name: b"empty".to_vec(),
            kind: EntryKind::Tree,
            id: Tree::empty_id(),
            large: None,
        };
        assert!(Tree::new(vec![entry]).is_err());
    }

    #[test]
    fn bookmark_names_follow_the_protocol_rules() {
        for name in ["main", "feature/parser", "v1.2", "release_2026-12"] {
            assert!(is_valid_bookmark_name(name), "{name}");
        }
        for name in [
            "",
            "/main",
            "main/",
            "a//b",
            ".hidden",
            "-x",
            "a.",
            "a.lock",
            "a/b.lock",
            "x/.y",
            "sp ace",
            "at@",
            "é",
            &"a".repeat(256),
        ] {
            assert!(!is_valid_bookmark_name(name), "{name:?}");
        }
    }

    #[test]
    fn view_and_operation_round_trip() {
        let view = View {
            heads: [id(1), id(2)].into(),
            workspaces: [
                (
                    "agent".to_owned(),
                    Workspace {
                        commit: id(2),
                        path: b"/home/me/.butter/workspaces/repo/agent".to_vec(),
                        agent: Some(Agent {
                            name: "Reviewer".to_owned(),
                            model: "claude-opus-5-5".to_owned(),
                            harness: "OpenCode".to_owned(),
                            session: "ses_123".to_owned(),
                        }),
                    },
                ),
                (
                    "default".to_owned(),
                    Workspace {
                        commit: id(1),
                        path: Vec::new(),
                        agent: None,
                    },
                ),
            ]
            .into(),
            ..View::default()
        };
        assert_eq!(View::decode(&view.encode()).unwrap(), view);
        assert_eq!(
            view.encode()[0],
            1,
            "views without bookmarks stay version 1"
        );

        let mut marked = view.clone();
        marked.bookmarks.insert("main".to_owned(), id(1));
        marked
            .remote_bookmarks
            .insert("origin".to_owned(), [("main".to_owned(), id(2))].into());
        assert_eq!(marked.encode()[0], 3);
        assert_eq!(View::decode(&marked.encode()).unwrap(), marked);

        // A development build's version 2 view, with a timeline entry,
        // decodes without it.
        let mut newer = view.encode();
        newer[0] = VIEW_VERSION_WITH_TIMELINES;
        newer.push(1);
        newer.extend_from_slice(&[3; 16]);
        newer.extend_from_slice(id(9).as_bytes());
        assert_eq!(View::decode(&newer).unwrap(), view);

        let operation = Operation {
            parents: vec![id(3)],
            view: id(4),
            time: Timestamp {
                millis: 1_700_000_000_000,
                tz_offset_minutes: 60,
            },
            user: "mohammad".to_owned(),
            host: "laptop".to_owned(),
            workspace: "default".to_owned(),
            description: "snapshot working copy".to_owned(),
            revert: Some(Revert::Redo(id(5))),
        };
        assert_eq!(Operation::decode(&operation.encode()).unwrap(), operation);
    }
}
