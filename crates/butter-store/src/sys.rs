//! File operations that differ between Unix and Windows.

use std::fs::{File, Metadata, OpenOptions};
use std::io;

/// Reads exactly `buf.len()` bytes at `offset`, without moving a cursor
/// other readers of `file` share.
#[cfg(unix)]
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    file.read_exact_at(buf, offset)
}

/// Reads exactly `buf.len()` bytes at `offset`. Windows moves the file's
/// cursor, which nothing here relies on.
#[cfg(windows)]
pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;

    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                buf = &mut buf[read..];
                offset += read as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Makes `options` open a symlink itself rather than what it points to.
/// Opening one then fails on Unix; on Windows the file opened isn't a
/// regular file, which callers check.
pub fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
    }
}

/// What identifies a file's current contents without reading them: which
/// file it is and when it last changed. Anything that writes or replaces
/// the file changes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub ctime: (i64, i64),
    pub mtime: (i64, i64),
}

#[cfg(unix)]
pub fn stamp(metadata: &Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;

    Stamp {
        dev: metadata.dev(),
        ino: metadata.ino(),
        ctime: (metadata.ctime(), metadata.ctime_nsec()),
        mtime: (metadata.mtime(), metadata.mtime_nsec()),
    }
}

/// Windows has no stable file index in std, so the creation time stands in
/// for the file's identity: replacing a file makes a new one.
#[cfg(windows)]
pub fn stamp(metadata: &Metadata) -> Stamp {
    use std::os::windows::fs::MetadataExt;

    let ticks = |t: u64| (t as i64 / 10_000_000, (t % 10_000_000) as i64 * 100);
    Stamp {
        dev: 0,
        ino: 0,
        ctime: ticks(metadata.creation_time()),
        mtime: ticks(metadata.last_write_time()),
    }
}

/// Whether a file is still linked into a directory. Windows reports no link
/// count, so there it's taken to be.
pub fn is_linked(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        metadata.nlink() > 0
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        true
    }
}
