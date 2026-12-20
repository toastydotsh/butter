//! Helpers that make file writes survive crashes and power loss.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Replaces `path` with `data` so that readers, and the file after a crash,
/// see either the old contents or the new ones, never a mix.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        name.to_string_lossy(),
        random_suffix()
    ));
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Makes a file's contents durable. Windows only flushes a file opened for
/// writing.
pub fn sync_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let file = fs::File::open(path)?;
    #[cfg(windows)]
    let file = fs::OpenOptions::new().write(true).open(path)?;
    file.sync_all()
}

/// Makes a directory's entries durable, such as a file just renamed into it.
/// Windows journals them itself, and can't open a directory as a file.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(dir)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = dir;
        Ok(())
    }
}

/// Makes the contents of `files`, all on the filesystem holding `dir`,
/// durable. On Linux one `syncfs` call covers every file, which is much
/// faster than calling `fsync` on each.
pub(crate) fn sync_files<'a>(
    dir: &Path,
    files: impl IntoIterator<Item = &'a Path>,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = files;
        rustix::fs::syncfs(fs::File::open(dir)?)?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        for file in files {
            sync_file(file)?;
        }
        Ok(())
    }
}

/// Makes everything written to the filesystem holding `dir` durable, where
/// the platform can do that in one call. Returns `false` where it can't, and
/// callers must sync each file themselves.
pub fn sync_filesystem(dir: &Path) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        rustix::fs::syncfs(fs::File::open(dir)?)?;
        Ok(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        Ok(false)
    }
}

/// Deletes everything inside `dir`, which may not exist. Symlinks are
/// removed, never followed.
pub fn empty_dir(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// A random file name for temporary files.
pub fn random_name() -> String {
    random_suffix()
}

pub(crate) fn random_suffix() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("the operating system's random number generator failed");
    format!("{:016x}", u64::from_ne_bytes(bytes))
}
