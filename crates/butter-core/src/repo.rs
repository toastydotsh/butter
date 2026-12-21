//! Opening repositories and recording operations.
//!
//! The repository's shared data lives in `.butter/` at the root of the
//! default workspace:
//!
//! - `store/` holds every object, including operations and views.
//! - `op_head` names the latest operation. Replacing this file atomically is
//!   what commits an operation, so a crash leaves the repository at either the
//!   previous operation or the new one.
//! - `op_lock` is held while an operation is recorded, which takes moments.
//! - `repo_id` is a random ID that names the repository's workspaces folder.
//!
//! Each workspace also has a `.butter/` of its own, holding:
//!
//! - `working_copy/`: what the files on disk were last recorded as, and
//!   `working_copy/lock`, held by the command using the workspace.
//! - `checkout_tmp/`: new files waiting to be renamed into place.
//! - `repo` and `workspace`, in every workspace but the default one: the path
//!   of the shared `.butter/` and the workspace's name.
//!
//! Commands in different workspaces run at the same time. Each one holds its
//! own workspace's lock, and takes the operation lock only to apply its change
//! on top of the latest view.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use butter_store::durable::{empty_dir, random_name, sync_dir, write_atomic};
use butter_store::{
    ChangeId, Commit, ObjectId, Operation, Revert, Signature, Store, Timestamp, Tree, View,
    Workspace,
};

use butter_store::object::is_valid_workspace_name;

use crate::config::{self, Config};
use crate::error::{Error, Result, io_error};

pub const REPO_DIR: &str = ".butter";
pub const DEFAULT_WORKSPACE: &str = "default";
const OP_HEAD_FILE: &str = "op_head";
const OP_LOCK_FILE: &str = "op_lock";
const REPO_ID_FILE: &str = "repo_id";
/// Present while `butter import git` fills a new repository, so one that
/// was stopped partway is never taken for a finished one.
pub(crate) const IMPORTING_FILE: &str = "importing";
const REPO_POINTER_FILE: &str = "repo";
const WORKSPACE_NAME_FILE: &str = "workspace";
const WORKSPACE_LOCK_FILE: &str = "working_copy/lock";

/// How opening a workspace treats its lock.
enum Lock<'a> {
    /// Wait for it, calling the function first if another command holds it.
    Wait(&'a mut dyn FnMut()),
    /// Take it if it's free, or give up.
    Try,
    /// Wait for it this long, then fail with [`Error::Busy`].
    WaitAtMost(std::time::Duration),
    /// Don't take it, to only read.
    None,
}

pub struct Repo {
    /// The root of this workspace's files.
    root: PathBuf,
    workspace: String,
    /// This workspace's `.butter`.
    workspace_dir: PathBuf,
    /// The shared `.butter`, in the default workspace.
    repo_dir: PathBuf,
    store: Store,
    config: Config,
    /// The global config file this repository was opened with, so other
    /// workspaces open with the same settings.
    global_config: Option<PathBuf>,
    op_id: ObjectId,
    operation: Operation,
    view: View,
    /// The secret scanner for this repository's rules, made when first
    /// needed, and messages about rules it left out.
    scanner: std::sync::OnceLock<(butter_scan::Scanner, Vec<String>)>,
    /// Which files are large files, made when first needed.
    large_policy: std::sync::OnceLock<crate::large::Policy>,
    /// `butter gc`'s mark when this was opened, so an operation recorded
    /// after a collection ran meanwhile can be refused.
    gc_mark: Option<String>,
    /// Held until the repository is dropped or unlocked. Closing the file
    /// releases it. `None` for a repository opened only for reading.
    workspace_lock: Option<File>,
}

/// The current time in the local time zone.
pub fn now() -> Timestamp {
    let zoned = jiff::ZonedDateTime::now();
    Timestamp {
        millis: zoned.timestamp().as_millisecond(),
        tz_offset_minutes: (zoned.offset().seconds() / 60) as i16,
    }
}

impl Repo {
    /// Creates a repository in `root` with an empty working-copy commit.
    pub fn init(root: &Path, global_config: Option<&Path>) -> Result<Repo> {
        let dir = root.join(REPO_DIR);
        if dir.exists() {
            return Err(Error::AlreadyExists(root.to_owned()));
        }
        let config = config::load(root, global_config)?;
        create_private_dir(&dir)?;
        hide_from_git(&dir)?;
        let store = Store::init(&dir.join("store"))?;
        create_repo_id(&dir)?;

        let empty_tree = store.write(&Tree::default())?;
        let signature = signature(&config, now());
        let commit = Commit {
            tree: empty_tree,
            parents: vec![ObjectId::ROOT],
            change_id: ChangeId::random(),
            author: signature.clone(),
            committer: signature,
            description: String::new(),
        };
        let commit_id = store.write(&commit)?;
        let view = View {
            heads: [commit_id].into(),
            workspaces: [(
                DEFAULT_WORKSPACE.to_owned(),
                Workspace {
                    commit: commit_id,
                    path: Vec::new(),
                    agent: None,
                },
            )]
            .into(),
            ..View::default()
        };
        let operation = Operation {
            parents: Vec::new(),
            view: store.write(&view)?,
            time: now(),
            user: operation_user(&config),
            host: hostname(),
            workspace: DEFAULT_WORKSPACE.to_owned(),
            description: "initialize repository".to_owned(),
            revert: None,
        };
        let op_id = store.write(&operation)?;
        store.flush()?;

        crate::working_copy::State::new(commit_id, empty_tree).save(&dir)?;
        // Written last: a repository without an op head is incomplete.
        write_op_head(&dir, &op_id)?;

        Repo::open(root, global_config, &mut || {})
    }

    /// Opens the workspace containing `start`. Calls `on_wait` if another
    /// command is using the workspace, then waits for it.
    pub fn open(
        start: &Path,
        global_config: Option<&Path>,
        on_wait: &mut dyn FnMut(),
    ) -> Result<Repo> {
        let root = find_root(start)?;
        Self::open_at(&root, global_config, Lock::Wait(on_wait))
            .map(|repo| repo.expect("opening waits for the lock"))
    }

    /// Opens the workspace containing `start`, waiting at most `limit` for a
    /// command using it to finish. Fails with [`Error::Busy`] after that.
    pub fn open_waiting_at_most(
        start: &Path,
        global_config: Option<&Path>,
        limit: std::time::Duration,
    ) -> Result<Repo> {
        let root = find_root(start)?;
        Self::open_at(&root, global_config, Lock::WaitAtMost(limit))
            .map(|repo| repo.expect("opening waits for the lock"))
    }

    /// Opens the workspace whose root is exactly `root`, or returns `None`
    /// if a command is using it.
    pub fn try_open(root: &Path, global_config: Option<&Path>) -> Result<Option<Repo>> {
        Self::open_at(root, global_config, Lock::Try)
    }

    /// Opens the workspace containing `start` to read the view, without
    /// waiting for or blocking other commands. It must not record operations
    /// or touch the working copy.
    pub fn open_for_reading(start: &Path, global_config: Option<&Path>) -> Result<Repo> {
        let root = find_root(start)?;
        Self::open_at(&root, global_config, Lock::None)
            .map(|repo| repo.expect("opening without a lock always succeeds"))
    }

    /// Opens the workspace whose root is exactly `root`, or returns `None`
    /// instead of waiting if another command is using it. `on_wait` of
    /// `None` means don't wait.
    ///
    /// Before touching anything, this checks that the repository's view
    /// lists `root` as the workspace its `.butter` names, so a `.butter` copied
    /// or planted elsewhere can't act as another repository's workspace.
    fn open_at(root: &Path, global_config: Option<&Path>, lock: Lock<'_>) -> Result<Option<Repo>> {
        let root = root.to_owned();
        let workspace_dir = root.join(REPO_DIR);
        let own_dir = fs::canonicalize(&root).map(|root| root.join(REPO_DIR));
        let real = is_real_dir(&workspace_dir)
            && matches!((own_dir, fs::canonicalize(&workspace_dir)), (Ok(a), Ok(b)) if a == b);
        if !real {
            return Err(Error::NotThisWorkspace(root));
        }
        let (repo_dir, workspace) = match read_trimmed(&workspace_dir.join(REPO_POINTER_FILE))? {
            None => (workspace_dir.clone(), DEFAULT_WORKSPACE.to_owned()),
            Some(repo_dir) => {
                let repo_dir = PathBuf::from(repo_dir);
                let name =
                    read_trimmed(&workspace_dir.join(WORKSPACE_NAME_FILE))?.unwrap_or_default();
                let damaged =
                    |reason: &str| Error::Damaged(format!("{}: {reason}", workspace_dir.display()));
                if !repo_dir.is_absolute() {
                    return Err(damaged("the repository path isn't absolute"));
                }
                if name == DEFAULT_WORKSPACE || !is_valid_workspace_name(&name) {
                    return Err(damaged("the workspace name is invalid"));
                }
                if !repo_dir.join(OP_HEAD_FILE).is_file() {
                    return Err(Error::RepositoryGone(repo_dir));
                }
                (repo_dir, name)
            }
        };

        if repo_dir.join(IMPORTING_FILE).exists() {
            return Err(Error::IncompleteImport(root));
        }
        // Read before the log, so a collection after this point is noticed
        // when this command records anything.
        let gc_mark = crate::gc::read_mark(&repo_dir);
        let op_id = read_op_head(&repo_dir, &root)?;
        let store = Store::open(&repo_dir.join("store"));
        let operation: Operation = store.read(&op_id)?;
        let view: View = store.read(&operation.view)?;
        check_workspace_identity(&view, &workspace, &root, &repo_dir)?;

        let lock_path = workspace_dir.join(WORKSPACE_LOCK_FILE);
        let lock = match lock {
            Lock::Wait(on_wait) => Some(lock_file(&lock_path, on_wait)?),
            Lock::Try => match try_lock_file(&lock_path)? {
                Some(lock) => Some(lock),
                None => return Ok(None),
            },
            Lock::WaitAtMost(limit) => {
                let deadline = std::time::Instant::now() + limit;
                loop {
                    if let Some(lock) = try_lock_file(&lock_path)? {
                        break Some(lock);
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(Error::Busy(root));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
            Lock::None => None,
        };
        // Another command may have run while this one waited for the lock.
        let op_id = read_op_head(&repo_dir, &root)?;
        let operation: Operation = store.read(&op_id)?;
        let view: View = store.read(&operation.view)?;
        check_workspace_identity(&view, &workspace, &root, &repo_dir)?;

        // Repositories made by earlier versions may be readable by others.
        if lock.is_some() {
            make_private(&repo_dir)?;
            make_private(&workspace_dir)?;
        }

        // Cleanup is best effort: a leftover file must never stop a command.
        if lock.is_some() {
            let _ = store.remove_stray_files();
            let _ = remove_checkout_leftovers(&workspace_dir);
        }
        let main_root = repo_dir.parent().unwrap_or(&root).to_owned();
        let config = config::load(&main_root, global_config)?;

        Ok(Some(Repo {
            root,
            workspace,
            workspace_dir,
            repo_dir,
            store,
            config,
            global_config: global_config.map(Path::to_owned),
            op_id,
            operation,
            view,
            scanner: std::sync::OnceLock::new(),
            large_policy: std::sync::OnceLock::new(),
            gc_mark,
            workspace_lock: lock,
        }))
    }

    /// Opens another workspace of this repository by name, waiting for any
    /// command using it to finish.
    pub fn open_other(&self, name: &str) -> Result<Repo> {
        let root = self.other_root(name)?;
        let other = Self::open_at(&root, self.global_config.as_deref(), Lock::Wait(&mut || {}))?
            .expect("opening waits for the lock");
        self.check_same_repo(&other, name)?;
        Ok(other)
    }

    /// Opens another workspace of this repository by name, or returns `None`
    /// if a command is using it.
    pub fn try_open_other(&self, name: &str) -> Result<Option<Repo>> {
        let root = self.other_root(name)?;
        let other = Self::open_at(&root, self.global_config.as_deref(), Lock::Try)?;
        if let Some(other) = &other {
            self.check_same_repo(other, name)?;
        }
        Ok(other)
    }

    fn other_root(&self, name: &str) -> Result<PathBuf> {
        let workspace = self
            .view
            .workspaces
            .get(name)
            .ok_or_else(|| Error::UnknownWorkspace(name.to_owned()))?;
        let root = workspace_root(&self.repo_dir, workspace);
        // Without its pointer file, the directory would open as a default
        // workspace, or not at all.
        if name != DEFAULT_WORKSPACE && !root.join(REPO_DIR).join(REPO_POINTER_FILE).is_file() {
            return Err(Error::WorkspaceDirMissing(name.to_owned(), root));
        }
        Ok(root)
    }

    fn check_same_repo(&self, other: &Repo, name: &str) -> Result<()> {
        let same = other.workspace == name && same_dir(&other.repo_dir, &self.repo_dir);
        if same {
            Ok(())
        } else {
            Err(Error::NotThisWorkspace(other.root.clone()))
        }
    }

    /// The root of this workspace's files.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn workspace_name(&self) -> &str {
        &self.workspace
    }

    /// This workspace's `.butter` directory.
    pub fn workspace_dir(&self) -> &Path {
        &self.workspace_dir
    }

    /// The shared `.butter` directory, in the default workspace.
    pub fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Lets other commands use the workspace while this one goes on reading,
    /// such as while a read command prints. From then on, this can't record
    /// operations or touch the working copy.
    pub fn unlock_workspace(&mut self) {
        self.workspace_lock = None;
    }

    /// Fails unless this holds the workspace's lock, which recording an
    /// operation or touching the working copy needs.
    pub(crate) fn check_locked(&self, action: &'static str) -> Result<()> {
        match self.workspace_lock {
            Some(_) => Ok(()),
            None => Err(Error::NotLocked(action)),
        }
    }

    /// Which files are large files, by this repository's config.
    pub fn large_policy(&self) -> &crate::large::Policy {
        self.large_policy
            .get_or_init(|| crate::large::Policy::new(&self.root, &self.config.large_files))
    }

    /// The secret scanner: butter's default rules with this repository's
    /// configured changes.
    pub fn scanner(&self) -> &butter_scan::Scanner {
        &self.scanner_and_warnings().0
    }

    /// Why configured secret rules were left out, if any were.
    pub fn scanner_warnings(&self) -> &[String] {
        &self.scanner_and_warnings().1
    }

    fn scanner_and_warnings(&self) -> &(butter_scan::Scanner, Vec<String>) {
        self.scanner.get_or_init(|| {
            let secrets = &self.config.secrets;
            let (disabled, allowlists) = match crate::review::system_secrets() {
                Some(system) => (system.disabled, system.allowlists),
                None => (secrets.disabled.clone(), secrets.allowlists.clone()),
            };
            let custom = butter_scan::Customization {
                rules: secrets.rules.clone(),
                disabled,
                allowlists,
            };
            let (rules, warnings) = butter_scan::RuleSet::default_rules().customize(custom);
            let scanner =
                butter_scan::Scanner::new(rules).expect("customized rules are checked to compile");
            (scanner, warnings)
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn op_id(&self) -> ObjectId {
        self.op_id
    }

    pub fn operation(&self) -> &Operation {
        &self.operation
    }

    pub fn view(&self) -> &View {
        &self.view
    }

    /// The commit checked out in this workspace.
    pub fn working_copy_commit_id(&self) -> Result<ObjectId> {
        self.workspace_commit(&self.workspace)
    }

    /// The commit checked out in the named workspace.
    pub fn workspace_commit(&self, name: &str) -> Result<ObjectId> {
        self.view
            .workspaces
            .get(name)
            .map(|workspace| workspace.commit)
            .ok_or_else(|| Error::UnknownWorkspace(name.to_owned()))
    }

    /// The repository's random ID, created if this repository predates it.
    pub fn repo_id(&self) -> Result<String> {
        match read_trimmed(&self.repo_dir.join(REPO_ID_FILE))? {
            Some(id) if is_repo_id(&id) => Ok(id),
            _ => create_repo_id(&self.repo_dir),
        }
    }

    /// A signature for the configured user at the current time.
    pub fn signature(&self) -> Signature {
        signature(&self.config, now())
    }

    /// Reads a file's contents, saying who removed them if a reviewer did.
    pub fn read_blob(&self, id: &ObjectId) -> Result<Vec<u8>> {
        self.store
            .read_blob(id)
            .map_err(|err| crate::removal::explain(self, err.into()))
    }

    pub fn read_commit(&self, id: &ObjectId) -> Result<Commit> {
        if *id == ObjectId::ROOT {
            return Ok(self.root_commit());
        }
        Ok(self.store.read(id)?)
    }

    /// The virtual root commit that every history starts from. It isn't
    /// stored, so its tree is the ID of the empty tree.
    pub fn root_commit(&self) -> Commit {
        let nobody = Signature {
            name: String::new(),
            email: String::new(),
            timestamp: Timestamp {
                millis: 0,
                tz_offset_minutes: 0,
            },
        };
        Commit {
            tree: empty_tree_id(),
            parents: Vec::new(),
            change_id: ChangeId::ROOT,
            author: nobody.clone(),
            committer: nobody,
            description: String::new(),
        }
    }

    /// Loads the latest operation, which commands in other workspaces may
    /// have recorded since this repository was opened.
    pub fn reload(&mut self) -> Result<()> {
        let op_id = read_op_head(&self.repo_dir, &self.root)?;
        if op_id != self.op_id {
            self.operation = self.store.read(&op_id)?;
            self.view = self.store.read(&self.operation.view)?;
            self.op_id = op_id;
        }
        Ok(())
    }

    /// Records an operation like [`Repo::transact`], taking the workspace's
    /// lock back for it if this gave the lock up, and giving it up again
    /// after. For commands that let go of the workspace while they wait on
    /// a host, so hooks and other commands can use it meanwhile.
    ///
    /// The lock is waited for while the caller may hold a remote's lock, so
    /// nothing may wait for a remote's lock while holding a workspace's.
    /// `edit` must not change `view.workspaces`: nothing checked the files
    /// since the lock was given up.
    pub(crate) fn transact_relocking(
        &mut self,
        description: impl Into<String>,
        revert: Option<Revert>,
        edit: impl FnOnce(&mut View) -> Result<()>,
    ) -> Result<ObjectId> {
        if self.workspace_lock.is_some() {
            return self.transact(description, revert, edit);
        }
        self.relock_workspace()?;
        let recorded = self.transact(description, revert, edit);
        self.workspace_lock = None;
        recorded
    }

    /// Runs `work` without the workspace's lock, such as while it waits on
    /// a host or for a remote's lock, then takes the lock back if this held
    /// it before. `work` records operations with
    /// [`Repo::transact_relocking`].
    pub(crate) fn while_unlocked<T>(
        &mut self,
        work: impl FnOnce(&mut Repo) -> Result<T>,
    ) -> Result<T> {
        let held = self.workspace_lock.take();
        let was_locked = held.is_some();
        drop(held);
        let result = work(self);
        if was_locked {
            // The work's own error says more than failing to relock after.
            let relocked = self.relock_workspace();
            let value = result?;
            relocked?;
            return Ok(value);
        }
        result
    }

    /// Takes the workspace's lock back, checking it's still this workspace,
    /// which may have been forgotten or moved while the lock was free.
    fn relock_workspace(&mut self) -> Result<()> {
        let changed = || Error::WorkspaceChanged(self.workspace.clone());
        let lock_path = self.workspace_dir.join(WORKSPACE_LOCK_FILE);
        let lock = lock_file(&lock_path, &mut || {}).map_err(|_| changed())?;
        let op_id = read_op_head(&self.repo_dir, &self.root)?;
        let operation: Operation = self.store.read(&op_id)?;
        let view: View = self.store.read(&operation.view)?;
        check_workspace_identity(&view, &self.workspace, &self.root, &self.repo_dir)
            .map_err(|_| changed())?;
        // Other commands may have recorded operations while it was free.
        self.op_id = op_id;
        self.operation = operation;
        self.view = view;
        self.workspace_lock = Some(lock);
        Ok(())
    }

    /// Fails if a `butter gc` ran, or stopped partway, since this was
    /// opened. Call it under the operation lock.
    pub(crate) fn check_not_collected(&self) -> Result<()> {
        crate::gc::check_unchanged(&self.repo_dir, self.gc_mark.as_deref())
    }

    /// Notes the mark a collection this process ran left, so its own later
    /// operations aren't refused.
    pub(crate) fn set_gc_mark(&mut self, mark: Option<String>) {
        self.gc_mark = mark;
    }

    /// Takes the repository-wide lock held while an operation is recorded.
    pub(crate) fn lock_operations(&self) -> Result<File> {
        lock_file(&self.repo_dir.join(OP_LOCK_FILE), &mut || {})
    }

    /// Records an operation. `edit` changes the latest view, which may be
    /// newer than the one this command started with, so it must describe the
    /// change rather than replace the view wholesale.
    pub fn transact(
        &mut self,
        description: impl Into<String>,
        revert: Option<Revert>,
        edit: impl FnOnce(&mut View) -> Result<()>,
    ) -> Result<ObjectId> {
        self.check_locked("recording an operation")?;
        let reused = self.store.take_reused_blobs();
        let recorded = self.record_operation(&reused, description.into(), revert, edit);
        if recorded.is_err() {
            // A later try checks them again.
            self.store.restore_reused_blobs(reused);
        }
        recorded
    }

    fn record_operation(
        &mut self,
        reused: &[ObjectId],
        description: String,
        revert: Option<Revert>,
        edit: impl FnOnce(&mut View) -> Result<()>,
    ) -> Result<ObjectId> {
        // Make the commits, trees, and files this operation refers to durable
        // before taking the lock, so other workspaces don't wait on it.
        self.store.flush()?;
        let _lock = self.lock_operations()?;
        self.check_not_collected()?;
        self.reload()?;
        crate::removal::check_reused(self, reused)?;
        let mut view = self.view.clone();
        edit(&mut view)?;

        let operation = Operation {
            parents: vec![self.op_id],
            view: self.store.write(&view)?,
            time: now(),
            user: operation_user(&self.config),
            host: hostname(),
            workspace: self.workspace.clone(),
            description,
            revert,
        };
        let op_id = self.store.write(&operation)?;
        self.store.flush()?;
        write_op_head(&self.repo_dir, &op_id)?;

        self.op_id = op_id;
        self.operation = operation;
        self.view = view;
        Ok(op_id)
    }
}

/// Creates the `.butter` directory of a new, non-default workspace at
/// `root`, pointing at the shared repository directory.
pub(crate) fn create_workspace_dir(
    root: &Path,
    repo_dir: &Path,
    name: &str,
    commit_id: ObjectId,
    tree_id: ObjectId,
) -> Result<()> {
    let dir = root.join(REPO_DIR);
    create_private_dir(&dir)?;
    let repo_dir = repo_dir
        .to_str()
        .ok_or_else(|| Error::Damaged(format!("{} isn't valid UTF-8", repo_dir.display())))?;
    write_atomic(
        &dir.join(REPO_POINTER_FILE),
        format!("{repo_dir}\n").as_bytes(),
    )
    .map_err(io_error(format!("writing {}", dir.display())))?;
    write_atomic(
        &dir.join(WORKSPACE_NAME_FILE),
        format!("{name}\n").as_bytes(),
    )
    .map_err(io_error(format!("writing {}", dir.display())))?;
    // The directory starts out empty, with a pending checkout of the commit.
    // Whichever command opens the workspace first finishes it, so the empty
    // directory is never recorded as deleting every file.
    crate::working_copy::State::new(commit_id, empty_tree_id()).save(&dir)?;
    crate::working_copy::start_checkout(&dir, empty_tree_id(), tree_id, commit_id)
}

/// Writes a `.gitignore` that ignores everything in the repository's
/// `.butter`, if it has none, so a Git repository in the same directory never
/// tracks it.
pub fn hide_from_git(repo_dir: &Path) -> Result<()> {
    let path = repo_dir.join(".gitignore");
    if path.exists() {
        return Ok(());
    }
    write_atomic(&path, b"*\n").map_err(io_error(format!("writing {}", path.display())))
}

pub fn empty_tree_id() -> ObjectId {
    Tree::empty_id()
}

fn signature(config: &Config, timestamp: Timestamp) -> Signature {
    Signature {
        name: config.user.name.clone().unwrap_or_default(),
        email: config.user.email.clone().unwrap_or_default(),
        timestamp,
    }
}

fn operation_user(config: &Config) -> String {
    config
        .user
        .email
        .clone()
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_default()
}

fn hostname() -> String {
    crate::sys::hostname()
}

/// The directory a workspace's files live in.
pub(crate) fn workspace_root(repo_dir: &Path, workspace: &Workspace) -> PathBuf {
    if workspace.path.is_empty() {
        repo_dir
            .parent()
            .expect("the repository directory has a parent")
            .to_owned()
    } else {
        PathBuf::from(&*crate::sys::os_str(&workspace.path))
    }
}

/// Whether the `.butter` in `root` says it's the workspace `name` of the
/// repository whose shared directory is `repo_dir`.
pub(crate) fn directory_claims_workspace(root: &Path, repo_dir: &Path, name: &str) -> bool {
    let dot_butter = root.join(REPO_DIR);
    let read = |file: &str| read_trimmed(&dot_butter.join(file)).ok().flatten();
    read(REPO_POINTER_FILE).as_deref() == repo_dir.to_str()
        && read(WORKSPACE_NAME_FILE).as_deref() == Some(name)
}

/// Finds the workspace containing `start`: the nearest directory with a
/// `.butter` that belongs to a repository. A `.butter` without the files a
/// repository or workspace has, such as the global `~/.butter`, doesn't
/// count.
fn find_root(start: &Path) -> Result<PathBuf> {
    start
        .ancestors()
        .find(|dir| {
            let dot_butter = dir.join(REPO_DIR);
            is_real_dir(&dot_butter)
                && [OP_HEAD_FILE, REPO_POINTER_FILE, "store"]
                    .iter()
                    .any(|marker| dot_butter.join(marker).exists())
        })
        .map(Path::to_owned)
        .ok_or_else(|| Error::NotARepository(start.to_owned()))
}

/// Creates a directory only its owner can enter. Butter's directories hold
/// prompts, tool input, and the repository's history, and hiding a directory
/// hides everything in it, including lock files others could otherwise hold.
pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    crate::sys::dir_builder(0o700)
        .create(dir)
        .map_err(io_error(format!("creating {}", dir.display())))
}

/// Creates a directory, and any missing parents, only its owner can enter.
pub(crate) fn create_private_dir_all(dir: &Path) -> Result<()> {
    crate::sys::dir_builder(0o700)
        .recursive(true)
        .create(dir)
        .map_err(io_error(format!("creating {}", dir.display())))
}

/// Removes group and other access from a directory, if it has any.
#[cfg(unix)]
pub(crate) fn make_private(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let context = || format!("making {} private", dir.display());
    let mode = fs::metadata(dir)
        .map_err(io_error(context()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode & 0o7700))
            .map_err(io_error(context()))?;
    }
    Ok(())
}

/// Windows has no group and other access to remove.
#[cfg(windows)]
pub(crate) fn make_private(_dir: &Path) -> Result<()> {
    Ok(())
}

/// Whether `path` is a directory and not a symlink to one. A symlinked
/// `.butter` could make one repository's metadata appear inside another
/// directory.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// Whether two paths name the same existing directory. Paths that can't be
/// resolved never match.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Checks that the view lists `root` as the workspace named `name`.
fn check_workspace_identity(view: &View, name: &str, root: &Path, repo_dir: &Path) -> Result<()> {
    let listed = view
        .workspaces
        .get(name)
        .map(|workspace| workspace_root(repo_dir, workspace));
    let matches = match listed {
        Some(listed) => same_dir(&listed, root),
        None => false,
    };
    if matches {
        Ok(())
    } else {
        Err(Error::NotThisWorkspace(root.to_owned()))
    }
}

/// Opens and locks `path`, creating it if needed. Calls `on_wait` if
/// another process holds the lock, then waits for it.
/// Opens a lock file, creating it if needed, but never through a symlink,
/// which could make this hold some other lock.
fn open_lock(path: &Path) -> Result<File> {
    butter_store::sys::no_follow(
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
    )
    .open(path)
    .map_err(io_error(format!("opening {}", path.display())))
}

pub(crate) fn lock_file(path: &Path, on_wait: &mut dyn FnMut()) -> Result<File> {
    if let Some(dir) = path.parent() {
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(io_error(format!("creating {}", dir.display()))(err)),
        }
    }
    let lock = open_lock(path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            on_wait();
            lock.lock()
                .map_err(io_error(format!("locking {}", path.display())))?;
        }
        Err(TryLockError::Error(err)) => {
            return Err(io_error(format!("locking {}", path.display()))(err));
        }
    }
    Ok(lock)
}

/// Opens and locks `path` like [`lock_file`], or returns `None` if another
/// process holds the lock.
pub(crate) fn try_lock_file(path: &Path) -> Result<Option<File>> {
    let mut busy = false;
    let lock = open_lock(path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => busy = true,
        Err(TryLockError::Error(err)) => {
            return Err(io_error(format!("locking {}", path.display()))(err));
        }
    }
    Ok((!busy).then_some(lock))
}

/// Reads a small text file without its trailing newline, or `None` if it
/// doesn't exist.
fn read_trimmed(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim_end_matches('\n').to_owned())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(format!("reading {}", path.display()))(err)),
    }
}

fn is_repo_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Writes a new random repository ID, or returns the one another process
/// wrote first.
fn create_repo_id(repo_dir: &Path) -> Result<String> {
    let path = repo_dir.join(REPO_ID_FILE);
    let id = format!("{}{}", random_name(), random_name());
    let tmp = repo_dir.join(format!(".{REPO_ID_FILE}.tmp-{}", random_name()));
    let context = || format!("writing {}", path.display());
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(io_error(context()))?;
    file.write_all(format!("{id}\n").as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(io_error(context()))?;
    // Linking fails if the file exists, so the first writer's ID wins.
    let linked = fs::hard_link(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => {
            sync_dir(repo_dir).map_err(io_error(context()))?;
            Ok(id)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => match read_trimmed(&path)? {
            Some(existing) if is_repo_id(&existing) => Ok(existing),
            _ => Err(Error::Damaged(format!("{} is invalid", path.display()))),
        },
        Err(err) => Err(io_error(context())(err)),
    }
}

/// Deletes files a crashed checkout left in its temporary directory.
fn remove_checkout_leftovers(dir: &Path) -> Result<()> {
    let tmp = dir.join(crate::working_copy::CHECKOUT_TMP_DIR);
    empty_dir(&tmp).map_err(io_error(format!("cleaning up {}", tmp.display())))
}

fn write_op_head(dir: &Path, op_id: &ObjectId) -> Result<()> {
    let path = dir.join(OP_HEAD_FILE);
    write_atomic(&path, format!("{op_id}\n").as_bytes())
        .map_err(io_error(format!("writing {}", path.display())))
}

fn read_op_head(dir: &Path, root: &Path) -> Result<ObjectId> {
    let path = dir.join(OP_HEAD_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(Error::IncompleteInit(root.to_owned()));
        }
        Err(err) => return Err(io_error(format!("reading {}", path.display()))(err)),
    };
    ObjectId::from_hex(text.trim()).ok_or_else(|| {
        Error::Damaged(format!(
            "{} doesn't contain an operation ID",
            path.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_then_open() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let repo_id = repo.repo_id().unwrap();
        assert!(is_repo_id(&repo_id));
        assert_eq!(repo.repo_id().unwrap(), repo_id);
        let commit_id = repo.working_copy_commit_id().unwrap();
        let op_id = repo.op_id();
        drop(repo);

        let nested = dir.path().join("a/b");
        fs::create_dir_all(&nested).unwrap();
        let repo = Repo::open(&nested, None, &mut || {}).unwrap();
        assert_eq!(repo.root(), dir.path());
        assert_eq!(repo.op_id(), op_id);
        assert_eq!(repo.working_copy_commit_id().unwrap(), commit_id);
        let commit = repo.read_commit(&commit_id).unwrap();
        assert_eq!(commit.parents, vec![ObjectId::ROOT]);
        assert_eq!(commit.tree, empty_tree_id());
    }

    #[test]
    fn init_hides_the_repository_from_git() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let ignore = fs::read_to_string(repo.repo_dir().join(".gitignore")).unwrap();
        assert_eq!(ignore, "*\n");
    }

    #[test]
    fn try_open_other_doesnt_wait_for_a_busy_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        assert!(repo.try_open_other(DEFAULT_WORKSPACE).unwrap().is_none());
        let root = repo.root().to_owned();
        drop(repo);
        let again = Repo::open(&root, None, &mut || {}).unwrap();
        drop(again);
        // Other tests in this process spawn programs. Until a child calls
        // exec, it shares this process's open files, and so briefly holds the
        // lock too. Retry to ride out that window.
        let opened = (0..50).any(|_| {
            let free = Repo::open_at(&root, None, Lock::Try).unwrap().is_some();
            if !free {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            free
        });
        assert!(opened);
    }

    #[test]
    fn waiting_at_most_gives_up_on_a_busy_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(dir.path(), None).unwrap();
        let start = std::time::Instant::now();
        let limit = std::time::Duration::from_millis(200);
        let result = Repo::open_waiting_at_most(dir.path(), None, limit);
        assert!(matches!(result, Err(Error::Busy(_))));
        assert!(start.elapsed() >= limit);
        drop(repo);
        assert!(Repo::open_waiting_at_most(dir.path(), None, limit).is_ok());
    }

    #[test]
    fn init_refuses_an_existing_repository() {
        let dir = tempfile::tempdir().unwrap();
        drop(Repo::init(dir.path(), None).unwrap());
        assert!(matches!(
            Repo::init(dir.path(), None),
            Err(Error::AlreadyExists(_))
        ));
    }

    #[test]
    fn reports_interrupted_init() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(REPO_DIR).join("store")).unwrap();
        assert!(matches!(
            Repo::open(dir.path(), None, &mut || {}),
            Err(Error::IncompleteInit(_))
        ));
    }

    #[test]
    fn open_outside_a_repository_fails() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            Repo::open(dir.path(), None, &mut || {}),
            Err(Error::NotARepository(_))
        ));
    }

    #[test]
    fn relocking_takes_the_lock_only_to_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        repo.unlock_workspace();
        let other = Repo::try_open(dir.path(), None).unwrap().unwrap();
        // Another command has the workspace, so recording waits for it.
        let waiter = std::thread::spawn(move || {
            repo.transact_relocking("test", None, |_| Ok(())).unwrap();
            repo
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!waiter.is_finished());
        drop(other);
        let repo = waiter.join().unwrap();
        assert_eq!(repo.operation().description, "test");
        // And it's let go again after.
        assert!(Repo::try_open(dir.path(), None).unwrap().is_some());
        assert!(matches!(
            repo.check_locked("writing"),
            Err(Error::NotLocked(_))
        ));
    }

    #[test]
    fn an_unlocked_workspace_refuses_to_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        repo.unlock_workspace();
        let not_locked = |result: Result<()>| matches!(result, Err(Error::NotLocked(_)));
        assert!(not_locked(
            repo.transact("test", None, |_| Ok(())).map(|_| ())
        ));
        assert!(not_locked(
            crate::working_copy::snapshot(&mut repo).map(|_| ())
        ));
        assert!(not_locked(crate::working_copy::update_files(&repo)));
        assert!(not_locked(crate::working_copy::record_unchanged_tree(
            &repo
        )));

        // Another command can now take the lock.
        assert!(Repo::try_open(dir.path(), None).unwrap().is_some());
    }

    #[test]
    fn operations_persist_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repo::init(dir.path(), None).unwrap();
        let first_op = repo.op_id();
        let extra = ObjectId::from_bytes([7; 32]);
        let op_id = repo
            .transact("test", None, |view| {
                view.heads.insert(extra);
                Ok(())
            })
            .unwrap();
        let view = repo.view().clone();
        drop(repo);

        let repo = Repo::open(dir.path(), None, &mut || {}).unwrap();
        assert_eq!(repo.op_id(), op_id);
        assert_eq!(repo.view(), &view);
        assert!(repo.view().heads.contains(&extra));
        assert_eq!(repo.operation().parents, vec![first_op]);
    }

    #[test]
    fn transactions_apply_on_top_of_newer_operations() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = Repo::init(dir.path(), None).unwrap();
        // A second handle, as another workspace's command would have.
        let workspace_dir = dir.path().join(REPO_DIR);
        let mut second = Repo {
            root: first.root.clone(),
            workspace: "other".to_owned(),
            workspace_dir: workspace_dir.clone(),
            repo_dir: workspace_dir.clone(),
            store: Store::open(&workspace_dir.join("store")),
            config: Config::default(),
            global_config: None,
            op_id: first.op_id,
            operation: first.operation.clone(),
            view: first.view.clone(),
            scanner: std::sync::OnceLock::new(),
            large_policy: std::sync::OnceLock::new(),
            gc_mark: None,
            workspace_lock: Some(lock_file(&dir.path().join("other.lock"), &mut || {}).unwrap()),
        };

        let a = ObjectId::from_bytes([1; 32]);
        let b = ObjectId::from_bytes([2; 32]);
        let first_op = first
            .transact("a", None, |view| {
                view.heads.insert(a);
                Ok(())
            })
            .unwrap();
        second
            .transact("b", None, |view| {
                view.heads.insert(b);
                Ok(())
            })
            .unwrap();

        assert!(second.view().heads.contains(&a) && second.view().heads.contains(&b));
        assert_eq!(second.operation().parents, vec![first_op]);
        assert_eq!(second.operation().workspace, "other");
    }
}
