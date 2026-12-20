//! What differs between Unix and Windows: how paths become bytes, what file
//! metadata says, and opening files without following symlinks.
//!
//! Repository paths are bytes with `/` between components. On Unix they're
//! the bytes the filesystem uses; on Windows, UTF-8.

mod dir;

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io;
use std::path::Path;

pub(crate) use dir::{Dir, Identity, Kind, Stat, identity_at};

/// Whether file modes carry an executable bit. Windows has none, so there a
/// file keeps the kind it was recorded with.
pub(crate) const EXECUTABLE_BITS: bool = cfg!(unix);

/// A repository path or name as the platform's string.
#[cfg(unix)]
pub(crate) fn os_str(bytes: &[u8]) -> Cow<'_, OsStr> {
    use std::os::unix::ffi::OsStrExt;

    Cow::Borrowed(OsStr::from_bytes(bytes))
}

/// A repository path or name as the platform's string. Names that aren't
/// UTF-8 can't be written on Windows, so their invalid bytes are replaced.
#[cfg(windows)]
pub(crate) fn os_str(bytes: &[u8]) -> Cow<'_, OsStr> {
    match String::from_utf8_lossy(bytes) {
        Cow::Borrowed(text) => Cow::Borrowed(OsStr::new(text)),
        Cow::Owned(text) => Cow::Owned(text.into()),
    }
}

/// A path relative to a working copy's root, as repository path bytes.
pub fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if cfg!(windows) && bytes.contains(&b'\\') {
        let slashed = bytes
            .iter()
            .map(|&byte| if byte == b'\\' { b'/' } else { byte })
            .collect();
        return Cow::Owned(slashed);
    }
    Cow::Borrowed(bytes)
}

/// A name or path from the platform as text, for configuration and
/// messages. Bytes Windows can't represent were never written.
pub fn os_bytes(text: &OsStr) -> &[u8] {
    text.as_encoded_bytes()
}

#[cfg(unix)]
pub(crate) fn mtime_ns(metadata: &Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;

    metadata
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.mtime_nsec())
}

#[cfg(unix)]
pub(crate) fn ctime_ns(metadata: &Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;

    metadata
        .ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.ctime_nsec())
}

#[cfg(unix)]
pub(crate) fn inode(metadata: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;

    metadata.ino()
}

#[cfg(unix)]
pub(crate) fn links(metadata: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;

    metadata.nlink()
}

#[cfg(unix)]
pub(crate) fn is_executable(metadata: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode() & 0o111 != 0
}

/// Nanoseconds since the Unix epoch from a Windows file time, which counts
/// 100 ns intervals since 1601.
#[cfg(windows)]
fn windows_time_ns(ticks: u64) -> i64 {
    const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;

    (ticks as i64)
        .saturating_sub(UNIX_EPOCH_TICKS)
        .saturating_mul(100)
}

#[cfg(windows)]
pub(crate) fn mtime_ns(metadata: &Metadata) -> i64 {
    use std::os::windows::fs::MetadataExt;

    windows_time_ns(metadata.last_write_time())
}

/// Windows has no change time in std. The creation time changes when a
/// file is replaced, as by a copy that keeps the modification time.
#[cfg(windows)]
pub(crate) fn ctime_ns(metadata: &Metadata) -> i64 {
    use std::os::windows::fs::MetadataExt;

    windows_time_ns(metadata.creation_time())
}

/// Windows has no stable file index in std; every file reads as 0.
#[cfg(windows)]
pub(crate) fn inode(_metadata: &Metadata) -> u64 {
    0
}

/// Windows has no stable link count in std, so every file has one name.
#[cfg(windows)]
pub(crate) fn links(_metadata: &Metadata) -> u64 {
    1
}

#[cfg(windows)]
pub(crate) fn is_executable(_metadata: &Metadata) -> bool {
    false
}

/// Whether the current user owns the file. Windows has no owner in std
/// metadata, so there every file is taken to be the user's.
pub(crate) fn owned_by_me(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        metadata.uid() == rustix::process::geteuid().as_raw()
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        true
    }
}

/// Whether only the current user can reach the file. On Windows a user's
/// profile directory is already private, which is where butter's are.
pub(crate) fn is_private(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        owned_by_me(metadata) && metadata.permissions().mode() & 0o077 == 0
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        true
    }
}

/// Opens a file to read, never through a symlink and never blocking on a
/// FIFO. Callers check that what opened is a regular file.
pub(crate) fn open_no_follow(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};

        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        Ok(File::from(rustix::fs::open(path, flags, Mode::empty())?))
    }
    #[cfg(windows)]
    {
        butter_store::sys::no_follow(std::fs::OpenOptions::new().read(true)).open(path)
    }
}

/// Whether opening a path failed because it's a symlink.
pub(crate) fn is_symlink_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
    }
    #[cfg(windows)]
    {
        let _ = err;
        false
    }
}

/// A builder for directories made with `mode`, where the platform has
/// modes.
pub fn dir_builder(mode: u32) -> DirBuilder {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        let mut builder = DirBuilder::new();
        builder.mode(mode);
        builder
    }
    #[cfg(windows)]
    {
        let _ = mode;
        DirBuilder::new()
    }
}

/// Makes `options` create files with `mode`, where the platform has modes.
pub fn with_mode(options: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(mode)
    }
    #[cfg(windows)]
    {
        let _ = mode;
        options
    }
}

/// A file's permission bits, where the platform has them.
pub fn mode(metadata: &Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        None
    }
}

/// Sets a file's permission bits, where the platform has them.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Whether two metadata are of the same file. Windows has no file index in
/// std, so there it's the same creation and modification times and size.
pub(crate) fn same_file(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(windows)]
    {
        use butter_store::sys::stamp;

        stamp(a) == stamp(b) && a.len() == b.len()
    }
}

/// The user's home directory. On Windows `HOME` wins when it's set, as in
/// Git for Windows, so a shell's home and butter's agree.
pub fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        return Some(home.into());
    }
    std::env::home_dir()
}

/// The machine's name.
pub(crate) fn hostname() -> String {
    #[cfg(unix)]
    {
        rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}
