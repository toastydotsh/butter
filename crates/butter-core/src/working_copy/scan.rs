//! Turning the files on disk into a tree.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use butter_store::object::{is_reserved_name, validate_name};
use butter_store::store::MAX_BLOB_SIZE;
use butter_store::{EntryKind, ObjectId, Store, Tree, TreeEntry};
use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState};
use rayon::prelude::*;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::state::{FileState, PreviousState, State};
use crate::config::OVERRIDE_CONFIG_FILE;
use crate::error::{Error, Result, io_error};
use crate::large::Policy;
use crate::tree::{MAX_DEPTH, MAX_PATH_LEN};

/// Files modified this close to a scan may change again within the
/// filesystem's timestamp granularity, so the next scan rereads them.
const RACY_WINDOW_NS: i64 = 2_000_000_000;

/// Ignore files with `.gitignore` syntax that butter reads in addition to
/// `.gitignore`. Its rules take precedence where the two disagree.
pub const IGNORE_FILE: &str = ".butterignore";

pub struct Scan {
    pub tree_id: ObjectId,
    pub files: BTreeMap<Vec<u8>, FileState>,
    /// When the scan started, in nanoseconds since the epoch.
    pub time_ns: i64,
    /// Whether any file was read, added, or removed. If not, the saved
    /// state is still accurate and doesn't need rewriting.
    pub changed: bool,
    /// Files and directories left out, and why.
    pub skipped: Vec<Skipped>,
}

/// A file or directory a scan left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub path: PathBuf,
    pub reason: &'static str,
}

struct Found {
    path: Vec<u8>,
    kind: EntryKind,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    inode: u64,
    /// How many names the file has. An edit through one name changes the
    /// others, which a watcher reports under that name only.
    links: u64,
}

/// The paths a partial scan looks at: ones a watcher saw change, each with
/// everything under it, and the directories leading to them.
pub struct Scope {
    changed: HashSet<Vec<u8>>,
    ancestors: HashSet<Vec<u8>>,
}

impl Scope {
    /// The scope for `changed`, paths relative to the root with `/` between
    /// components. Returns `None` when only a full scan will do: when the
    /// root itself or an ignore file changed, since that can change what's
    /// tracked anywhere below it.
    pub fn new(changed: impl IntoIterator<Item = Vec<u8>>) -> Option<Scope> {
        let mut scope = Scope {
            changed: HashSet::new(),
            ancestors: HashSet::new(),
        };
        for path in changed {
            let name = path.rsplit(|&byte| byte == b'/').next().unwrap_or(&[]);
            if path.is_empty() || name == IGNORE_FILE.as_bytes() || name == b".gitignore" {
                return None;
            }
            let mut end = path.len();
            while let Some(slash) = path[..end].iter().rposition(|&byte| byte == b'/') {
                if !scope.ancestors.insert(path[..slash].to_vec()) {
                    break;
                }
                end = slash;
            }
            scope.changed.insert(path);
        }
        Some(scope)
    }

    /// How many paths changed.
    pub fn len(&self) -> usize {
        self.changed.len()
    }

    /// Whether `path` changed, or is under a path that did.
    fn covers(&self, path: &[u8]) -> bool {
        if self.changed.contains(path) {
            return true;
        }
        let mut end = path.len();
        while let Some(slash) = path[..end].iter().rposition(|&byte| byte == b'/') {
            if self.changed.contains(&path[..slash]) {
                return true;
            }
            end = slash;
        }
        false
    }

    /// Whether a walk must enter or report `path`.
    fn reaches(&self, path: &[u8]) -> bool {
        self.ancestors.contains(path) || self.covers(path)
    }
}

/// Scans the working copy at `root`, storing any file that changed since
/// `previous` was saved. Files tracked in `previous` stay tracked even if an
/// ignore rule now matches them.
///
/// Only changed files are read, and the trees are only rebuilt if something
/// changed, so a scan of an unchanged working copy costs one `lstat` per file.
/// `rebuild` rebuilds them anyway, from every file, in case the saved tree
/// drifted from the saved files.
pub fn scan(
    store: &Store,
    root: &Path,
    policy: &Policy,
    previous: State,
    rebuild: bool,
) -> Result<Scan> {
    let time_ns = now_ns();
    let (mut found, mut skipped) = walk(root, None)?;

    let seen: HashSet<&[u8]> = found.iter().map(|file| file.path.as_slice()).collect();
    let inodes = inodes(&found);
    let mut still_tracked = Vec::new();
    let mut removed = Vec::new();
    for path in previous
        .files
        .keys()
        .filter(|path| !seen.contains(path.as_slice()))
    {
        match stat_tracked(root, path, &inodes)? {
            Some(file) => still_tracked.push(file),
            None => removed.push(path.clone()),
        }
    }
    drop(seen);
    found.extend(still_tracked);
    share_links(&mut found);
    sort_by_size(policy, root, &mut found, &mut skipped);

    let racy_after = previous.snapshot_time_ns.saturating_sub(RACY_WINDOW_NS);
    let (candidates, relinked) = to_read(store, found, &previous.files, racy_after);
    let mut updates = store_files(store, root, candidates)?;
    updates.extend(relinked);

    let changed = !updates.is_empty() || !removed.is_empty();
    let mut tree_changed = !removed.is_empty();
    let mut files = previous.files;
    for path in removed {
        files.remove(&path);
    }
    for (path, update) in updates {
        match update {
            Some(state) => {
                let same_content = files
                    .get(&path)
                    .is_some_and(|known| known.kind == state.kind && known.id == state.id);
                tree_changed |= !same_content;
                files.insert(path, state);
            }
            None => {
                tree_changed |= files.remove(&path).is_some();
            }
        }
    }

    let tree_id = if tree_changed || rebuild {
        write_tree(store, &files)?
    } else {
        previous.tree_id
    };
    Ok(Scan {
        // A rebuilt tree that differs corrects the saved one.
        changed: changed || tree_id != previous.tree_id,
        tree_id,
        files,
        time_ns,
        skipped,
    })
}

/// What a partial scan found: only what changed.
pub struct Changes {
    /// The tree the files on disk now match.
    pub tree_id: ObjectId,
    /// When the scan started, in nanoseconds since the epoch.
    pub time_ns: i64,
    /// Each tracked file that changed, and `None` for each no longer
    /// tracked. Includes files whose metadata changed but contents didn't.
    pub files: BTreeMap<Vec<u8>, Option<FileState>>,
    /// Files and directories left out, and why.
    pub skipped: Vec<Skipped>,
}

/// Looks only at the paths in `scope`, trusting that nothing else changed
/// since `previous` was saved, as a watcher reported. Reads only the saved
/// entries in the scope, and writes only the trees on the way to changes.
pub fn scan_scope(
    store: &Store,
    root: &Path,
    policy: &Policy,
    previous: &impl PreviousState,
    scope: Scope,
) -> Result<Changes> {
    let time_ns = now_ns();
    let scope = Arc::new(scope);
    let (mut found, mut skipped) = walk(root, Some(Arc::clone(&scope)))?;

    let mut known: BTreeMap<Vec<u8>, FileState> = BTreeMap::new();
    for path in &scope.changed {
        known.extend(previous.under(path)?);
    }
    let seen: HashSet<Vec<u8>> = found.iter().map(|file| file.path.clone()).collect();
    let inodes = inodes(&found);
    let mut still_tracked = Vec::new();
    let mut removed = Vec::new();
    for path in known.keys().filter(|path| !seen.contains(*path)) {
        match stat_tracked(root, path, &inodes)? {
            Some(file) => still_tracked.push(file),
            None => removed.push(path.clone()),
        }
    }

    // Tracked files outside the scope that are other names of a file that
    // changed: one the walk found, a tracked one now gone or ignored, or a
    // changed name the walk leaves out, such as an ignored one.
    let mut linked: HashSet<u64> = found
        .iter()
        .chain(&still_tracked)
        .filter(|file| file.links > 1)
        .map(|file| file.inode)
        .collect();
    // A linked name removed, or replaced by another file, as by an editor
    // saving through a rename, leaves its old inode's other names behind.
    linked.extend(
        removed
            .iter()
            .filter_map(|path| known.get(path))
            .filter(|file| file.linked)
            .map(|file| file.inode),
    );
    linked.extend(
        found
            .iter()
            .chain(&still_tracked)
            .filter_map(|file| known.get(&file.path).map(|known| (known, file.inode)))
            .filter(|(known, inode)| known.linked && known.inode != *inode)
            .map(|(known, _)| known.inode),
    );
    for path in &scope.changed {
        if seen.contains(path) || known.contains_key(path) {
            continue;
        }
        if let Ok(metadata) = fs::symlink_metadata(root.join(OsStr::from_bytes(path)))
            && metadata.is_file()
            && metadata.nlink() > 1
        {
            linked.insert(metadata.ino());
        }
    }
    // An edit through a name recorded as linked, with all of the file's
    // names listed, needn't read every entry to find the others: the
    // inode's names, and how many the file has now.
    // Vouching must be unanimous: inode numbers repeat across devices, so
    // anything else asking about the same number, such as a new name or a
    // removed one, may be another file's, which only reading every entry
    // finds.
    let mut vouched: HashMap<u64, u64> = HashMap::new();
    let mut unvouched: HashSet<u64> = HashSet::new();
    for file in found.iter().chain(&still_tracked) {
        let known = known.get(&file.path);
        if let Some(known) = known
            && known.linked
            && known.inode != file.inode
        {
            unvouched.insert(known.inode);
        }
        if file.links > 1 {
            if known.is_some_and(|known| known.linked && known.inode == file.inode) {
                let names = vouched.entry(file.inode).or_default();
                *names = (*names).max(file.links);
            } else {
                unvouched.insert(file.inode);
            }
        }
    }
    unvouched.extend(
        removed
            .iter()
            .filter_map(|path| known.get(path))
            .map(|file| file.inode),
    );
    for path in &scope.changed {
        if seen.contains(path) || known.contains_key(path) {
            continue;
        }
        if let Ok(metadata) = fs::symlink_metadata(root.join(OsStr::from_bytes(path))) {
            unvouched.insert(metadata.ino());
        }
    }
    vouched.retain(|inode, _| !unvouched.contains(inode));
    if !linked.is_empty() {
        for (path, file) in previous.with_inodes(&linked, &vouched)? {
            if scope.covers(&path) {
                continue;
            }
            match stat_tracked(root, &path, &inodes)? {
                Some(found) => still_tracked.push(found),
                None => removed.push(path.clone()),
            }
            known.insert(path, file);
        }
    }
    found.extend(still_tracked);
    share_links(&mut found);
    sort_by_size(policy, root, &mut found, &mut skipped);

    let racy_after = previous.snapshot_time_ns().saturating_sub(RACY_WINDOW_NS);
    let (candidates, relinked) = to_read(store, found, &known, racy_after);
    let mut files: BTreeMap<Vec<u8>, Option<FileState>> = BTreeMap::new();
    for path in removed {
        files.insert(path, None);
    }
    for (path, update) in store_files(store, root, candidates)?
        .into_iter()
        .chain(relinked)
    {
        if update.is_some() || known.contains_key(&path) {
            files.insert(path, update);
        }
    }

    let tree_changes: BTreeMap<Vec<u8>, TreeChange> = files
        .iter()
        .filter(|(path, update)| {
            let before = known.get(*path).map(|file| (file.kind, file.id));
            let after = update.as_ref().map(|file| (file.kind, file.id));
            before != after
        })
        .map(|(path, update)| {
            (
                path.clone(),
                update.as_ref().map(|file| (file.kind, file.id)),
            )
        })
        .collect();
    let tree_id = if tree_changes.is_empty() {
        previous.tree_id()
    } else {
        update_tree(store, &previous.tree_id(), &tree_changes)?
    };
    Ok(Changes {
        tree_id,
        time_ns,
        files,
        skipped,
    })
}

/// Counts a file as linked if any name found for its inode has more than
/// one link. A link made partway through a scan shows only in the names
/// looked at after it, and every name of a linked file must be recorded as
/// linked for its others to be found by the index of linked files.
fn share_links(found: &mut [Found]) {
    let linked: HashMap<u64, u64> = found
        .iter()
        .filter(|file| file.links > 1)
        .map(|file| (file.inode, file.links))
        .collect();
    for file in found.iter_mut() {
        if let Some(links) = linked.get(&file.inode) {
            file.links = file.links.max(*links);
        }
    }
}

/// Marks the files `policy` says are large files as such, and leaves out
/// other files too large to store as blobs, noting why.
fn sort_by_size(policy: &Policy, root: &Path, found: &mut Vec<Found>, skipped: &mut Vec<Skipped>) {
    found.retain_mut(|file| {
        let regular = matches!(file.kind, EntryKind::File | EntryKind::Executable);
        if regular && policy.is_large(&file.path, file.size) {
            file.kind = file.kind.with_large(true);
            return true;
        }
        let fits = file.size <= MAX_BLOB_SIZE && !(regular && policy.is_over_max(file.size));
        if !fits {
            skipped.push(Skipped {
                path: root.join(OsStr::from_bytes(&file.path)),
                reason: "it's larger than `[large_files] max_mib`; name it in \
                         `[large_files] patterns` to keep it as a large file",
            });
        }
        fits
    });
}

/// Whether `file` is surely as `known` recorded it: same metadata, and
/// modified long enough before the last scan that a later write within the
/// filesystem's timestamp granularity would show.
fn is_unchanged(known: Option<&FileState>, file: &Found, racy_after: i64) -> bool {
    known.is_some_and(|known| {
        known.kind == file.kind
            && known.size == file.size
            && known.mtime_ns == file.mtime_ns
            && known.ctime_ns == file.ctime_ns
            && known.inode == file.inode
            && file.mtime_ns < racy_after
    })
}

/// A file's new state, or `None` once it's gone.
type Update = (Vec<u8>, Option<FileState>);

/// Splits `found` into the files to read again, and updated entries for
/// files that didn't change but whose hard links did, which needn't be
/// read. A large file whose stored copy is gone or damaged is read again,
/// which stores it again.
fn to_read(
    store: &Store,
    found: Vec<Found>,
    known: &BTreeMap<Vec<u8>, FileState>,
    racy_after: i64,
) -> (Vec<Found>, Vec<Update>) {
    let mut candidates = Vec::new();
    let mut relinked = Vec::new();
    for file in found {
        match known.get(&file.path) {
            Some(known)
                if is_unchanged(Some(known), &file, racy_after)
                    && (!known.kind.is_large() || store.large_meta(&known.id).is_ok()) =>
            {
                if known.linked != (file.links > 1) {
                    let state = FileState {
                        linked: file.links > 1,
                        ..known.clone()
                    };
                    relinked.push((file.path, Some(state)));
                }
            }
            _ => candidates.push(file),
        }
    }
    (candidates, relinked)
}

/// Fewer files than this are read on one thread; starting a thread pool
/// costs more than it saves.
const PARALLEL_FROM: usize = 64;

/// Stores the contents of `files`. Returns each one's new state, or `None`
/// for one deleted since the walk found it.
fn store_files(store: &Store, root: &Path, files: Vec<Found>) -> Result<Vec<Update>> {
    let store_one = |file: Found| {
        let full_path = root.join(OsStr::from_bytes(&file.path));
        let Some(id) = store_contents(store, &full_path, file.kind)? else {
            return Ok((file.path, None));
        };
        let state = FileState {
            kind: file.kind,
            size: file.size,
            mtime_ns: file.mtime_ns,
            ctime_ns: file.ctime_ns,
            inode: file.inode,
            id,
            linked: file.links > 1,
        };
        Ok((file.path, Some(state)))
    };
    if files.len() < PARALLEL_FROM {
        files.into_iter().map(store_one).collect()
    } else {
        files.into_par_iter().map(store_one).collect()
    }
}

/// Looks up a tracked file that the walk didn't find, either because an
/// ignore rule now matches it or because it's gone.
///
/// A filesystem that ignores case or Unicode normalization, as macOS's do
/// by default, still finds a file renamed from `readme.md` to `README.md`
/// under its old name. So a file the walk found under another name, among
/// `found_inodes`, counts only if its directory lists it by this exact name.
fn stat_tracked(root: &Path, path: &[u8], found_inodes: &HashSet<u64>) -> Result<Option<Found>> {
    if !parents_are_directories(root, path)? {
        return Ok(None);
    }
    let full_path = root.join(OsStr::from_bytes(path));
    match fs::symlink_metadata(&full_path) {
        Ok(metadata) if found_inodes.contains(&metadata.ino()) && !is_listed(&full_path)? => {
            Ok(None)
        }
        Ok(metadata) => Ok(describe(path.to_vec(), &metadata)),
        Err(err) if is_missing(&err) => Ok(None),
        Err(err) => Err(io_error(format!("reading {}", full_path.display()))(err)),
    }
}

/// The inodes of the files a walk found.
fn inodes(found: &[Found]) -> HashSet<u64> {
    found.iter().map(|file| file.inode).collect()
}

/// Whether `path`'s directory lists it under exactly its name, byte for
/// byte.
fn is_listed(path: &Path) -> Result<bool> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(false);
    };
    for entry in fs::read_dir(dir).map_err(io_error(format!("reading {}", dir.display())))? {
        let entry = entry.map_err(io_error(format!("reading {}", dir.display())))?;
        if entry.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether every directory above `path` is a real directory rather than a
/// symlink, so reading `path` can't reach outside the working copy.
fn parents_are_directories(root: &Path, path: &[u8]) -> Result<bool> {
    let mut dir = root.to_path_buf();
    let components: Vec<&[u8]> = path.split(|&byte| byte == b'/').collect();
    for component in &components[..components.len() - 1] {
        dir.push(OsStr::from_bytes(component));
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(false),
            Err(err) if is_missing(&err) => return Ok(false),
            Err(err) => return Err(io_error(format!("reading {}", dir.display()))(err)),
        }
    }
    Ok(true)
}

fn now_ns() -> i64 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_nanos()).unwrap_or(i64::MAX)
}

fn is_missing(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn describe(path: Vec<u8>, metadata: &Metadata) -> Option<Found> {
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        EntryKind::Symlink
    } else if file_type.is_file() {
        if metadata.permissions().mode() & 0o111 != 0 {
            EntryKind::Executable
        } else {
            EntryKind::File
        }
    } else {
        return None;
    };
    Some(Found {
        path,
        kind,
        size: metadata.len(),
        mtime_ns: metadata
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.mtime_nsec()),
        ctime_ns: metadata
            .ctime()
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.ctime_nsec()),
        inode: metadata.ino(),
        links: metadata.nlink(),
    })
}

/// Stores a file's contents, or a symlink's target. Returns `None` if the
/// file is gone or is no longer the kind the walk saw; the next scan will
/// see it as it is then.
fn store_contents(store: &Store, path: &Path, kind: EntryKind) -> Result<Option<ObjectId>> {
    let opened = match kind {
        EntryKind::Symlink => {
            fs::read_link(path).map(|target| Contents::Symlink(target.into_os_string()))
        }
        _ => open_regular_file(path).map(|file| match file {
            Some(file) => Contents::File(file),
            None => Contents::Gone,
        }),
    };
    let contents = match opened {
        Ok(contents) => contents,
        Err(err) if is_gone(&err) => Contents::Gone,
        Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
    };
    Ok(match contents {
        Contents::Symlink(target) => Some(store.write_blob(target.as_bytes())?),
        Contents::File(file) if kind.is_large() => Some(store.write_large_from(file)?.0),
        Contents::File(file) => Some(store.write_blob_from(file)?),
        Contents::Gone => None,
    })
}

enum Contents {
    Symlink(std::ffi::OsString),
    File(fs::File),
    Gone,
}

/// Whether reading a path failed because it's gone or became a symlink.
fn is_gone(err: &io::Error) -> bool {
    is_missing(err) || err.raw_os_error() == Some(Errno::LOOP.raw_os_error())
}

/// Opens a regular file without following a symlink or blocking on a FIFO
/// that replaced it since the walk. Returns `None` if it isn't a regular
/// file anymore.
fn open_regular_file(path: &Path) -> io::Result<Option<fs::File>> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = fs::File::from(fd);
    Ok(file.metadata()?.is_file().then_some(file))
}

/// A walker over the working copy at `root`, or only the parts of it
/// `scope` reaches, with the ignore rules and name checks every scan uses.
/// Paths it leaves out for their names go in `skipped`.
fn walker(
    root: &Path,
    scope: Option<Arc<Scope>>,
    skipped: Arc<Mutex<Vec<Skipped>>>,
) -> WalkBuilder {
    let skipped_by_filter = skipped;
    let root_len = root.as_os_str().len();
    let filter_scope = scope;
    let filter_root = root.to_owned();
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .ignore(false)
        .parents(false)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .add_custom_ignore_filename(IGNORE_FILE)
        .follow_links(false)
        .filter_entry(move |entry| {
            let name = entry.file_name();
            if entry.depth() == 0 {
                return true;
            }
            if let Some(scope) = &filter_scope {
                let relative = entry
                    .path()
                    .strip_prefix(&filter_root)
                    .unwrap_or(entry.path());
                if !scope.reaches(relative.as_os_str().as_bytes()) {
                    return false;
                }
            }
            if is_reserved_name(name.as_bytes()) {
                return false;
            }
            if entry.depth() == 1 && name == OVERRIDE_CONFIG_FILE {
                return false;
            }
            let reason = if validate_name(name.as_bytes()).is_err() {
                "butter can't store its name"
            } else if entry.depth() > MAX_DEPTH
                || entry.path().as_os_str().len() > root_len + 1 + MAX_PATH_LEN
            {
                "its path is too long or too deeply nested"
            } else {
                return true;
            };
            skipped_by_filter
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(Skipped {
                    path: entry.path().to_owned(),
                    reason,
                });
            false
        });
    builder
}

/// The directories a scan would walk: every one not ignored, leaving out
/// butter's, Git's, and jj's own, or only those at and under the paths in
/// `under`, in one walk. Paths are relative to `root`. A directory that
/// can't be read is listed, but not what's in it.
pub fn directories(root: &Path, under: Option<&[Vec<u8>]>) -> Vec<Vec<u8>> {
    let scope = match under {
        Some([]) => return Vec::new(),
        Some(paths) => Scope::new(paths.iter().cloned()).map(Arc::new),
        None => None,
    };
    let builder = walker(root, scope.clone(), Arc::new(Mutex::new(Vec::new())));
    let mut found = Vec::new();
    for entry in builder.build().flatten() {
        if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let relative = relative.as_os_str().as_bytes();
        if scope.as_ref().is_none_or(|scope| scope.covers(relative)) {
            found.push(relative.to_vec());
        }
    }
    found
}

/// Walks the working copy, or only the parts of it `scope` reaches.
fn walk(root: &Path, scope: Option<Arc<Scope>>) -> Result<(Vec<Found>, Vec<Skipped>)> {
    let found = Mutex::new(Vec::new());
    // The entry filter must be 'static, so it shares this through an Arc.
    let skipped = Arc::new(Mutex::new(Vec::new()));
    let first_error = Mutex::new(None);
    let builder = walker(root, scope.clone(), Arc::clone(&skipped));

    // A few changed files are walked on this thread: starting the parallel
    // walker's threads costs more than the walk. A changed directory, such
    // as one renamed, can hold any number.
    let few = scope.as_ref().is_some_and(|scope| {
        scope.changed.len() < PARALLEL_FROM
            && scope.changed.iter().all(|path| {
                !fs::symlink_metadata(root.join(OsStr::from_bytes(path)))
                    .is_ok_and(|metadata| metadata.is_dir())
            })
    });
    if few {
        let mut collector = Collector {
            root,
            scope: scope.as_deref(),
            local: Vec::new(),
            found: &found,
            first_error: &first_error,
        };
        for result in builder.build() {
            if matches!(collector.visit(result), WalkState::Quit) {
                break;
            }
        }
    } else {
        builder.build_parallel().visit(&mut CollectorBuilder {
            root,
            scope: scope.as_deref(),
            found: &found,
            first_error: &first_error,
        });
    }

    if let Some(message) = first_error
        .into_inner()
        .unwrap_or_else(|err| err.into_inner())
    {
        return Err(Error::Io {
            context: "scanning the working copy".to_owned(),
            source: io::Error::other(message),
        });
    }
    Ok((
        found.into_inner().unwrap_or_else(|err| err.into_inner()),
        std::mem::take(&mut *skipped.lock().unwrap_or_else(|err| err.into_inner())),
    ))
}

/// Collects the files one walker thread finds, and hands them over when the
/// thread finishes, so threads don't contend on a lock for every file.
struct Collector<'a> {
    root: &'a Path,
    /// Only files this covers are collected; the rest of what the walk
    /// enters are the directories leading to them.
    scope: Option<&'a Scope>,
    local: Vec<Found>,
    found: &'a Mutex<Vec<Found>>,
    first_error: &'a Mutex<Option<String>>,
}

impl Collector<'_> {
    fn fail(&self, message: String) -> WalkState {
        self.first_error
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get_or_insert(message);
        WalkState::Quit
    }
}

impl ParallelVisitor for Collector<'_> {
    fn visit(&mut self, result: std::result::Result<DirEntry, ignore::Error>) -> WalkState {
        let entry = match result {
            Ok(entry) => entry,
            Err(err) => return self.fail(err.to_string()),
        };
        if entry.depth() == 0 {
            return WalkState::Continue;
        }
        let relative = entry
            .path()
            .strip_prefix(self.root)
            .expect("walked paths are inside the root");
        if self
            .scope
            .is_some_and(|scope| !scope.covers(relative.as_os_str().as_bytes()))
        {
            return WalkState::Continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                if err.into_io_error().as_ref().is_some_and(is_missing) {
                    return WalkState::Continue;
                }
                return self.fail(format!("reading {}", entry.path().display()));
            }
        };
        if let Some(file) = describe(relative.as_os_str().as_bytes().to_vec(), &metadata) {
            self.local.push(file);
        }
        WalkState::Continue
    }
}

impl Drop for Collector<'_> {
    fn drop(&mut self) {
        self.found
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .append(&mut self.local);
    }
}

struct CollectorBuilder<'a> {
    root: &'a Path,
    scope: Option<&'a Scope>,
    found: &'a Mutex<Vec<Found>>,
    first_error: &'a Mutex<Option<String>>,
}

impl<'s> ParallelVisitorBuilder<'s> for CollectorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(Collector {
            root: self.root,
            scope: self.scope,
            local: Vec::new(),
            found: self.found,
            first_error: self.first_error,
        })
    }
}

#[derive(Default)]
struct Dir {
    files: Vec<TreeEntry>,
    dirs: BTreeMap<Vec<u8>, Dir>,
}

/// A file's tree entry. A large file's size and SHA-256 come from the
/// large store, which has it, since a snapshot stored it or a checkout
/// wrote it from there.
fn file_entry(store: &Store, name: Vec<u8>, kind: EntryKind, id: ObjectId) -> Result<TreeEntry> {
    let large = match kind.is_large() {
        true => Some(store.large_meta(&id)?),
        false => None,
    };
    Ok(TreeEntry {
        name,
        kind,
        id,
        large,
    })
}

/// Writes the tree for `files`, and a subtree for each directory in it.
pub fn write_tree(store: &Store, files: &BTreeMap<Vec<u8>, FileState>) -> Result<ObjectId> {
    let mut root = Dir::default();
    for (path, file) in files {
        let mut components = path.split(|&byte| byte == b'/').peekable();
        let mut dir = &mut root;
        while let Some(component) = components.next() {
            if components.peek().is_none() {
                dir.files
                    .push(file_entry(store, component.to_vec(), file.kind, file.id)?);
            } else {
                dir = dir.dirs.entry(component.to_vec()).or_default();
            }
        }
    }
    write_dir(store, root)
}

fn write_dir(store: &Store, dir: Dir) -> Result<ObjectId> {
    let mut entries = dir.files;
    for (name, subdir) in dir.dirs {
        entries.push(TreeEntry {
            name,
            kind: EntryKind::Tree,
            id: write_dir(store, subdir)?,
            large: None,
        });
    }
    let tree = Tree::new(entries).map_err(|err| Error::Damaged(err.to_string()))?;
    Ok(store.write(&tree)?)
}

/// A tracked file's new kind and contents, or `None` once it's gone.
pub type TreeChange = Option<(EntryKind, ObjectId)>;

/// The tree `tree_id` with `changes` applied, writing only the trees on
/// the way to them; every other subtree is reused as it is. Directories
/// left empty disappear, as in [`write_tree`].
pub fn update_tree(
    store: &Store,
    tree_id: &ObjectId,
    changes: &BTreeMap<Vec<u8>, TreeChange>,
) -> Result<ObjectId> {
    let changes: Vec<(&[u8], TreeChange)> = changes
        .iter()
        .map(|(path, change)| (path.as_slice(), *change))
        .collect();
    Ok(update_dir(store, Some(tree_id), &changes)?.unwrap_or_else(Tree::empty_id))
}

/// Applies `changes`, paths relative to the directory, to the tree `old`,
/// or to an empty directory. Returns `None` if the result is empty.
fn update_dir(
    store: &Store,
    old: Option<&ObjectId>,
    changes: &[(&[u8], TreeChange)],
) -> Result<Option<ObjectId>> {
    let mut entries: BTreeMap<Vec<u8>, TreeEntry> = match old {
        Some(id) => store
            .read::<Tree>(id)?
            .entries()
            .iter()
            .map(|entry| (entry.name.clone(), entry.clone()))
            .collect(),
        None => BTreeMap::new(),
    };
    let original = entries.clone();
    let mut nested: BTreeMap<&[u8], Vec<(&[u8], TreeChange)>> = BTreeMap::new();
    // Files first, so a file replaced by a directory, or the reverse, ends
    // up as what's on disk now.
    for (path, change) in changes {
        match path.iter().position(|&byte| byte == b'/') {
            Some(slash) => nested
                .entry(&path[..slash])
                .or_default()
                .push((&path[slash + 1..], *change)),
            None => match change {
                Some((kind, id)) => {
                    entries.insert(path.to_vec(), file_entry(store, path.to_vec(), *kind, *id)?);
                }
                None => {
                    if entries
                        .get(*path)
                        .is_some_and(|entry| entry.kind != EntryKind::Tree)
                    {
                        entries.remove(*path);
                    }
                }
            },
        }
    }
    for (name, changes) in nested {
        let old_subtree = original
            .get(name)
            .filter(|entry| entry.kind == EntryKind::Tree)
            .map(|entry| entry.id);
        match update_dir(store, old_subtree.as_ref(), &changes)? {
            Some(id) => {
                entries.insert(
                    name.to_vec(),
                    TreeEntry {
                        name: name.to_vec(),
                        kind: EntryKind::Tree,
                        id,
                        large: None,
                    },
                );
            }
            None => {
                if entries
                    .get(name)
                    .is_some_and(|entry| entry.kind == EntryKind::Tree)
                {
                    entries.remove(name);
                }
            }
        }
    }
    if entries.is_empty() {
        return Ok(None);
    }
    let tree = Tree::new(entries.into_values().collect())
        .map_err(|err| Error::Damaged(err.to_string()))?;
    Ok(Some(store.write(&tree)?))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::repo::Repo;

    fn write(root: &Path, path: &str, contents: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// The state a full scan from `previous` leaves.
    fn rescan(repo: &Repo, previous: State) -> State {
        let scan = scan(repo.store(), repo.root(), &Policy::none(), previous, false).unwrap();
        State {
            commit_id: ObjectId::ROOT,
            tree_id: scan.tree_id,
            snapshot_time_ns: scan.time_ns,
            files: scan.files,
        }
    }

    /// What a partial scan leaves: its tree, and every tracked file once
    /// its changes are applied to `previous`.
    struct Applied {
        tree_id: ObjectId,
        files: BTreeMap<Vec<u8>, FileState>,
    }

    fn partial_scan(store: &Store, root: &Path, previous: State, scope: Scope) -> Result<Applied> {
        let changes = scan_scope(store, root, &Policy::none(), &previous, scope)?;
        let mut files = previous.files;
        for (path, change) in changes.files {
            match change {
                Some(file) => files.insert(path, file),
                None => files.remove(&path),
            };
        }
        Ok(Applied {
            tree_id: changes.tree_id,
            files,
        })
    }

    fn scope(paths: &[&str]) -> Scope {
        Scope::new(paths.iter().map(|path| path.as_bytes().to_vec())).unwrap()
    }

    /// A partial scan of exactly the changed paths finds what a full scan
    /// finds.
    #[test]
    fn a_scan_of_the_changed_paths_matches_a_full_scan() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = dir.path();
        write(root, "keep.txt", "keep");
        write(root, "edit.txt", "before");
        write(root, "gone.txt", "gone");
        write(root, "old/a.txt", "a");
        write(root, "old/deep/b.txt", "b");
        write(root, "tracked/ignored.log", "tracked before the rule");
        // The log file was tracked before the rule that ignores it.
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        write(root, ".gitignore", "*.log\n");
        let previous = rescan(&repo, previous);

        write(root, "edit.txt", "after, and longer");
        fs::remove_file(root.join("gone.txt")).unwrap();
        fs::rename(root.join("old"), root.join("new")).unwrap();
        write(root, "fresh/dir/c.txt", "c");
        write(root, "fresh/skip.log", "ignored");
        symlink("keep.txt", root.join("link")).unwrap();
        write(root, "tracked/ignored.log", "tracked, and edited");

        let full = scan(repo.store(), root, &Policy::none(), previous.clone(), false).unwrap();
        let partial = partial_scan(
            repo.store(),
            root,
            previous,
            scope(&[
                "edit.txt",
                "gone.txt",
                "old",
                "new",
                "fresh",
                "link",
                "tracked/ignored.log",
            ]),
        )
        .unwrap();
        assert_eq!(partial.files, full.files);
        assert_eq!(partial.tree_id, full.tree_id);
        assert!(partial.files.contains_key(b"new/deep/b.txt".as_slice()));
        assert!(!partial.files.contains_key(b"fresh/skip.log".as_slice()));
        assert!(
            partial
                .files
                .contains_key(b"tracked/ignored.log".as_slice())
        );
    }

    /// A filesystem that ignores case or Unicode normalization still finds
    /// a renamed file under its old name, which mustn't stay tracked.
    #[test]
    fn a_file_renamed_to_an_equivalent_name_is_tracked_under_the_new_one_only() {
        let nfc = "caf\u{e9}.txt";
        let nfd = "cafe\u{301}.txt";
        for (from, to) in [("readme.md", "README.md"), (nfc, nfd)] {
            let dir = tempfile::tempdir().unwrap();
            let repo = Repo::init(dir.path(), None).unwrap();
            let root = dir.path();
            write(root, from, "contents");
            let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
            fs::rename(root.join(from), root.join(to)).unwrap();

            let full = rescan(&repo, previous.clone());
            let paths: Vec<&[u8]> = full.files.keys().map(Vec::as_slice).collect();
            assert_eq!(paths, [to.as_bytes()], "{from} renamed to {to}");
            let partial = partial_scan(repo.store(), root, previous, scope(&[from, to])).unwrap();
            assert_eq!(partial.files, full.files, "{from} renamed to {to}");
            assert_eq!(partial.tree_id, full.tree_id);
        }
    }

    #[test]
    fn a_partial_scan_trusts_that_nothing_else_changed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = dir.path();
        write(root, "a.txt", "a");
        write(root, "b.txt", "b");
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        write(root, "a.txt", "a, edited");
        write(root, "b.txt", "b, edited");
        let partial =
            partial_scan(repo.store(), root, previous.clone(), scope(&["a.txt"])).unwrap();
        assert_ne!(
            partial.files[b"a.txt".as_slice()],
            previous.files[b"a.txt".as_slice()]
        );
        assert_eq!(
            partial.files[b"b.txt".as_slice()],
            previous.files[b"b.txt".as_slice()]
        );
    }

    #[test]
    fn an_edit_through_one_hard_link_is_seen_through_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        write(&root, "a.txt", "shared");
        fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        write(&root, "a.txt", "shared, edited");
        let partial = partial_scan(repo.store(), &root, previous, scope(&["a.txt"])).unwrap();
        assert_eq!(
            partial.files[b"a.txt".as_slice()].id,
            partial.files[b"b.txt".as_slice()].id
        );
        assert_eq!(
            partial.tree_id,
            rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT)).tree_id
        );
    }

    #[test]
    fn an_edit_through_a_hard_link_since_removed_or_ignored_is_still_seen() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        write(&root, ".gitignore", "*.log\n");
        write(&root, "c.txt", "shared");
        fs::hard_link(root.join("c.txt"), root.join("d.txt")).unwrap();
        write(&root, "e.txt", "also shared");
        fs::hard_link(root.join("e.txt"), root.join("hidden.log")).unwrap();
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));

        write(&root, "c.txt", "shared, edited");
        fs::remove_file(root.join("c.txt")).unwrap();
        write(&root, "hidden.log", "also shared, edited");
        let partial = partial_scan(
            repo.store(),
            &root,
            previous,
            scope(&["c.txt", "hidden.log"]),
        )
        .unwrap();
        let full = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        assert_eq!(partial.tree_id, full.tree_id);
    }

    #[test]
    fn replacing_a_hard_linked_name_after_editing_it_is_seen_through_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        write(&root, "a.txt", "shared");
        fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
        let previous = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));

        // Edited through `a.txt`, then `a.txt` replaced, as an editor saving
        // through a rename does.
        write(&root, "a.txt", "shared, edited");
        write(&root, "tmp", "replacement");
        fs::rename(root.join("tmp"), root.join("a.txt")).unwrap();
        let partial =
            partial_scan(repo.store(), &root, previous, scope(&["a.txt", "tmp"])).unwrap();
        let full = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        assert_eq!(partial.tree_id, full.tree_id);
    }

    #[test]
    fn ignore_files_and_the_root_need_a_full_scan() {
        let paths = |paths: &[&str]| {
            Scope::new(paths.iter().map(|path| path.as_bytes().to_vec())).is_none()
        };
        assert!(paths(&["src/.gitignore"]));
        assert!(paths(&[".butterignore"]));
        assert!(paths(&[""]));
        assert!(!paths(&["src/main.rs", "src/gitignore"]));
    }

    #[test]
    fn updating_a_tree_matches_writing_it_whole() {
        use butter_store::EntryKind::{Executable, File as Plain, Symlink};

        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let store = repo.store();
        let blob = |text: &str| store.write_blob(text.as_bytes()).unwrap();
        let state = |kind, text: &str| FileState {
            kind,
            size: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            inode: 0,
            id: blob(text),
            linked: false,
        };
        let mut files: BTreeMap<Vec<u8>, FileState> = [
            ("a", Plain, "a"),
            ("dir/b", Plain, "b"),
            ("dir/deep/c", Executable, "c"),
            ("gone/d", Plain, "d"),
            ("swap", Plain, "file"),
            ("other/e", Symlink, "e"),
        ]
        .into_iter()
        .map(|(path, kind, text)| (path.as_bytes().to_vec(), state(kind, text)))
        .collect();
        let before = write_tree(store, &files).unwrap();

        let mut changes: BTreeMap<Vec<u8>, TreeChange> = BTreeMap::new();
        let mut change = |path: &str, new: Option<FileState>| {
            changes.insert(
                path.as_bytes().to_vec(),
                new.as_ref().map(|file| (file.kind, file.id)),
            );
            match new {
                Some(file) => files.insert(path.as_bytes().to_vec(), file),
                None => files.remove(path.as_bytes()),
            };
        };
        change("a", Some(state(Executable, "a2")));
        change("dir/deep/c", None);
        change("gone/d", None);
        change("new/x/y", Some(state(Plain, "y")));
        // A file becomes a directory, and a directory a file.
        change("swap", None);
        change("swap/inside", Some(state(Plain, "inside")));
        change("other/e", None);
        change("other", Some(state(Plain, "other is a file now")));

        let updated = update_tree(store, &before, &changes).unwrap();
        assert_eq!(updated, write_tree(store, &files).unwrap());
        let emptied: BTreeMap<Vec<u8>, TreeChange> =
            files.keys().map(|path| (path.clone(), None)).collect();
        assert_eq!(
            update_tree(store, &updated, &emptied).unwrap(),
            Tree::empty_id()
        );
    }

    /// A partial scan through the saved state's index, as watched
    /// snapshots make, saving what it found. Returns the tree.
    fn indexed_scan(repo: &Repo, workspace: &Path, paths: &[&str]) -> ObjectId {
        let index = crate::working_copy::StateIndex::open(workspace)
            .unwrap()
            .unwrap();
        let changes = scan_scope(
            repo.store(),
            repo.root(),
            &Policy::none(),
            &index,
            scope(paths),
        )
        .unwrap();
        let tree = changes.tree_id;
        index
            .save(
                workspace,
                ObjectId::ROOT,
                tree,
                changes.time_ns,
                changes.files,
            )
            .unwrap();
        tree
    }

    #[test]
    fn edits_through_hard_links_are_seen_through_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        write(&root, "a.txt", "shared");
        write(&root, "c.txt", "alone");
        rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT))
            .save(workspace.path())
            .unwrap();
        let full = || rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT)).tree_id;

        // A link made to a file recorded alone, then edits through either.
        fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
        assert_eq!(indexed_scan(&repo, workspace.path(), &["b.txt"]), full());
        write(&root, "b.txt", "shared, edited through b");
        assert_eq!(indexed_scan(&repo, workspace.path(), &["b.txt"]), full());
        write(&root, "a.txt", "shared, edited through a");
        assert_eq!(indexed_scan(&repo, workspace.path(), &["a.txt"]), full());
        // A third name.
        fs::hard_link(root.join("a.txt"), root.join("d.txt")).unwrap();
        assert_eq!(indexed_scan(&repo, workspace.path(), &["d.txt"]), full());
        write(&root, "a.txt", "shared by three");
        assert_eq!(indexed_scan(&repo, workspace.path(), &["a.txt"]), full());
    }

    /// A name recorded as alone though linked, as a link made partway
    /// through a scan once left it: the next look at the file finds it.
    #[test]
    fn a_linked_name_recorded_as_alone_is_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let root = repo.root().to_owned();
        write(&root, "a.txt", "shared");
        fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
        let mut state = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        state.files.get_mut(b"a.txt".as_slice()).unwrap().linked = false;
        state.save(workspace.path()).unwrap();

        indexed_scan(&repo, workspace.path(), &["b.txt"]);
        write(&root, "b.txt", "shared, edited");
        let partial = indexed_scan(&repo, workspace.path(), &["b.txt"]);
        let full = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
        assert_eq!(partial, full.tree_id);
    }

    #[test]
    fn every_name_found_for_a_linked_file_is_recorded_as_linked() {
        let mut found = vec![
            Found {
                path: b"a".to_vec(),
                kind: EntryKind::File,
                size: 1,
                mtime_ns: 0,
                ctime_ns: 0,
                inode: 7,
                links: 1,
            },
            Found {
                path: b"b".to_vec(),
                kind: EntryKind::File,
                size: 1,
                mtime_ns: 0,
                ctime_ns: 0,
                inode: 7,
                links: 2,
            },
        ];
        share_links(&mut found);
        assert!(found.iter().all(|file| file.links == 2));
    }

    /// The same inode number on two devices: a name newly linked on one is
    /// never vouched for by a linked file on the other. Needs mounts, so it
    /// runs only as `unshare -Urm cargo test -- --ignored two_devices`.
    #[test]
    #[ignore = "needs tmpfs mounts; run under unshare -Urm"]
    fn the_same_inode_number_on_two_devices_is_never_taken_for_one_file() {
        use std::os::unix::fs::MetadataExt;
        for same_batch in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let repo = Repo::init(dir.path(), None).unwrap();
            let root = repo.root().to_owned();
            for mount in ["m1", "m2"] {
                fs::create_dir(root.join(mount)).unwrap();
                let mounted = std::process::Command::new("mount")
                    .args(["-t", "tmpfs", "tmpfs"])
                    .arg(root.join(mount))
                    .status()
                    .unwrap();
                assert!(mounted.success());
            }
            write(&root, "m1/p", "p");
            fs::hard_link(root.join("m1/p"), root.join("m1/p2")).unwrap();
            rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT))
                .save(workspace.path())
                .unwrap();
            // Recorded alone by a scan that sees only it.
            write(&root, "m2/q", "q");
            let inode = |path: &str| fs::metadata(root.join(path)).unwrap().ino();
            assert_eq!(inode("m1/p"), inode("m2/q"), "inode numbers collide");
            indexed_scan(&repo, workspace.path(), &["m2/q"]);

            fs::hard_link(root.join("m2/q"), root.join("m2/q2")).unwrap();
            if same_batch {
                fs::write(root.join("m1/p"), "p, edited").unwrap();
                indexed_scan(&repo, workspace.path(), &["m2/q2", "m1/p"]);
            } else {
                indexed_scan(&repo, workspace.path(), &["m2/q2"]);
            }
            fs::write(root.join("m2/q2"), "q, edited").unwrap();
            let partial = indexed_scan(&repo, workspace.path(), &["m2/q2"]);
            let full = rescan(&repo, State::new(ObjectId::ROOT, ObjectId::ROOT));
            assert_eq!(partial, full.tree_id, "same batch: {same_batch}");
            for mount in ["m1", "m2"] {
                let _ = std::process::Command::new("umount")
                    .arg(root.join(mount))
                    .status();
            }
        }
    }
}
