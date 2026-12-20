//! An open directory, and operations on the names in it that never follow
//! a symlink.
//!
//! On Unix it holds a descriptor, and every operation is relative to it, so
//! a symlink swapped in for a directory already opened can't redirect
//! anything. Windows has no such calls in std, so there it holds a path and
//! checks each name before using it, which a concurrent swap could race.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::Path;

/// What a name in a directory is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Dir,
    File,
    Symlink,
    Other,
}

/// What a name in a directory refers to, without following a symlink.
#[derive(Clone, Debug)]
pub(crate) struct Stat {
    pub kind: Kind,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub inode: u64,
    pub links: u64,
}

/// Which directory a handle is, to compare it with others however it was
/// reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity(#[cfg(unix)] (u64, u64), #[cfg(windows)] std::path::PathBuf);

fn not_a_directory() -> io::Error {
    io::ErrorKind::NotADirectory.into()
}

#[cfg(unix)]
mod imp {
    use std::os::fd::OwnedFd;

    use rustix::fs::{AtFlags, FileType, Mode, OFlags};

    use super::*;

    const DIR_FLAGS: OFlags = OFlags::DIRECTORY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::RDONLY)
        .union(OFlags::CLOEXEC);

    const CREATE_FLAGS: OFlags = OFlags::CREATE
        .union(OFlags::EXCL)
        .union(OFlags::WRONLY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    #[derive(Debug)]
    pub(crate) struct Dir {
        fd: OwnedFd,
    }

    /// `ELOOP`, from opening a symlink as a directory, means it isn't one.
    fn dir_error(err: rustix::io::Errno) -> io::Error {
        match err {
            rustix::io::Errno::LOOP => not_a_directory(),
            other => other.into(),
        }
    }

    // `Stat` field types differ between Linux and macOS, so these casts are
    // only redundant on some platforms.
    #[allow(clippy::unnecessary_cast)]
    fn stat_of(stat: &rustix::fs::Stat) -> Stat {
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => Kind::Dir,
            FileType::RegularFile => Kind::File,
            FileType::Symlink => Kind::Symlink,
            _ => Kind::Other,
        };
        let ns = |secs: i64, nsec: i64| secs.saturating_mul(1_000_000_000).saturating_add(nsec);
        Stat {
            kind,
            size: stat.st_size as u64,
            mtime_ns: ns(stat.st_mtime as i64, stat.st_mtime_nsec as i64),
            ctime_ns: ns(stat.st_ctime as i64, stat.st_ctime_nsec as i64),
            inode: stat.st_ino as u64,
            links: stat.st_nlink as u64,
        }
    }

    #[allow(clippy::unnecessary_cast)]
    fn identity_of(stat: &rustix::fs::Stat) -> Identity {
        Identity((stat.st_dev as u64, stat.st_ino as u64))
    }

    impl Dir {
        pub(crate) fn open(path: &Path) -> io::Result<Dir> {
            let fd = rustix::fs::open(path, DIR_FLAGS, Mode::empty()).map_err(dir_error)?;
            Ok(Dir { fd })
        }

        pub(crate) fn try_clone(&self) -> io::Result<Dir> {
            Ok(Dir {
                fd: rustix::io::dup(&self.fd)?,
            })
        }

        pub(crate) fn open_dir(&self, name: &OsStr) -> io::Result<Dir> {
            let fd =
                rustix::fs::openat(&self.fd, name, DIR_FLAGS, Mode::empty()).map_err(dir_error)?;
            Ok(Dir { fd })
        }

        pub(crate) fn create_dir(&self, name: &OsStr, mode: u32) -> io::Result<()> {
            Ok(rustix::fs::mkdirat(
                &self.fd,
                name,
                Mode::from_raw_mode(mode as _),
            )?)
        }

        pub(crate) fn stat(&self, name: &OsStr) -> io::Result<Stat> {
            let stat = rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
            Ok(stat_of(&stat))
        }

        pub(crate) fn identity(&self) -> io::Result<Identity> {
            Ok(identity_of(&rustix::fs::fstat(&self.fd)?))
        }

        pub(crate) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
            Ok(rustix::fs::unlinkat(&self.fd, name, AtFlags::empty())?)
        }

        pub(crate) fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
            Ok(rustix::fs::unlinkat(&self.fd, name, AtFlags::REMOVEDIR)?)
        }

        pub(crate) fn rename(&self, name: &OsStr, to: &Dir, to_name: &OsStr) -> io::Result<()> {
            Ok(rustix::fs::renameat(&self.fd, name, &to.fd, to_name)?)
        }

        pub(crate) fn symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
            Ok(rustix::fs::symlinkat(target, &self.fd, name)?)
        }

        pub(crate) fn read_link(&self, name: &OsStr) -> io::Result<Vec<u8>> {
            Ok(rustix::fs::readlinkat(&self.fd, name, Vec::new())?.into_bytes())
        }

        /// Creates a file that isn't there yet, with `mode` before the umask.
        pub(crate) fn create_file(&self, name: &OsStr, mode: u32) -> io::Result<File> {
            let fd =
                rustix::fs::openat(&self.fd, name, CREATE_FLAGS, Mode::from_raw_mode(mode as _))?;
            Ok(File::from(fd))
        }

        /// Opens a file to read without blocking on a FIFO. Callers check
        /// that it's a regular file.
        pub(crate) fn open_file(&self, name: &OsStr) -> io::Result<File> {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            Ok(File::from(rustix::fs::openat(
                &self.fd,
                name,
                flags,
                Mode::empty(),
            )?))
        }

        pub(crate) fn entries(&self) -> io::Result<Vec<OsString>> {
            use std::os::unix::ffi::OsStrExt;

            let mut names = Vec::new();
            for entry in rustix::fs::Dir::read_from(&self.fd)? {
                let name = entry?.file_name().to_bytes().to_vec();
                if name != b"." && name != b".." {
                    names.push(OsStr::from_bytes(&name).to_owned());
                }
            }
            Ok(names)
        }
    }

    /// The identity of the directory at `path`, following symlinks.
    pub(crate) fn identity_at(path: &Path) -> io::Result<Identity> {
        Ok(identity_of(&rustix::fs::stat(path)?))
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::{self, OpenOptions};
    use std::path::PathBuf;

    use super::*;

    #[derive(Debug)]
    pub(crate) struct Dir {
        path: PathBuf,
    }

    fn stat_of(metadata: &fs::Metadata) -> Stat {
        let file_type = metadata.file_type();
        let kind = if file_type.is_symlink() {
            Kind::Symlink
        } else if file_type.is_dir() {
            Kind::Dir
        } else if file_type.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        Stat {
            kind,
            size: metadata.len(),
            mtime_ns: crate::sys::mtime_ns(metadata),
            ctime_ns: crate::sys::ctime_ns(metadata),
            inode: 0,
            links: 1,
        }
    }

    impl Dir {
        pub(crate) fn open(path: &Path) -> io::Result<Dir> {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(not_a_directory());
            }
            Ok(Dir {
                path: path.to_owned(),
            })
        }

        pub(crate) fn try_clone(&self) -> io::Result<Dir> {
            Ok(Dir {
                path: self.path.clone(),
            })
        }

        pub(crate) fn open_dir(&self, name: &OsStr) -> io::Result<Dir> {
            Dir::open(&self.path.join(name))
        }

        pub(crate) fn create_dir(&self, name: &OsStr, _mode: u32) -> io::Result<()> {
            fs::create_dir(self.path.join(name))
        }

        pub(crate) fn stat(&self, name: &OsStr) -> io::Result<Stat> {
            Ok(stat_of(&fs::symlink_metadata(self.path.join(name))?))
        }

        pub(crate) fn identity(&self) -> io::Result<Identity> {
            identity_at(&self.path)
        }

        pub(crate) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
            fs::remove_file(self.path.join(name))
        }

        pub(crate) fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
            fs::remove_dir(self.path.join(name))
        }

        pub(crate) fn rename(&self, name: &OsStr, to: &Dir, to_name: &OsStr) -> io::Result<()> {
            fs::rename(self.path.join(name), to.path.join(to_name))
        }

        /// Windows makes a symlink to a directory differently, so the
        /// target is looked at first. Making one needs Developer Mode or an
        /// administrator.
        pub(crate) fn symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
            use std::os::windows::fs::{symlink_dir, symlink_file};

            let link = self.path.join(name);
            if link.symlink_metadata().is_ok() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            if self.path.join(target).is_dir() {
                symlink_dir(target, &link)
            } else {
                symlink_file(target, &link)
            }
        }

        pub(crate) fn read_link(&self, name: &OsStr) -> io::Result<Vec<u8>> {
            let target = fs::read_link(self.path.join(name))?;
            Ok(target.into_os_string().as_encoded_bytes().to_vec())
        }

        pub(crate) fn create_file(&self, name: &OsStr, _mode: u32) -> io::Result<File> {
            butter_store::sys::no_follow(OpenOptions::new().write(true).create_new(true))
                .open(self.path.join(name))
        }

        pub(crate) fn open_file(&self, name: &OsStr) -> io::Result<File> {
            crate::sys::open_no_follow(&self.path.join(name))
        }

        pub(crate) fn entries(&self) -> io::Result<Vec<OsString>> {
            fs::read_dir(&self.path)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect()
        }
    }

    /// The identity of the directory at `path`: its full path, with links
    /// resolved.
    pub(crate) fn identity_at(path: &Path) -> io::Result<Identity> {
        Ok(Identity(fs::canonicalize(path)?))
    }
}

pub(crate) use imp::{Dir, identity_at};
