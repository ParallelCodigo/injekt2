//! Filesystem coordination shared by all cooperating Injekt processes.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(crate) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

pub(crate) fn temporary(path: &Path) -> PathBuf {
    use std::hash::{BuildHasher, RandomState};
    let rng = RandomState::new();
    sibling(path, &format!(".injekt-tmp-{:016x}", rng.hash_one(0u8)))
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn canonical_database(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Do not follow a dangling symlink into a different lock domain.
            if fs::symlink_metadata(path).is_ok() {
                return Err(err);
            }
            let name = path
                .file_name()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
            Ok(parent(path).canonicalize()?.join(name))
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn lock(path: &Path, exclusive: bool) -> io::Result<File> {
    let canonical = canonical_database(path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sibling(&canonical, ".injekt-lock"))?;
    if exclusive {
        file.lock()?;
    } else {
        file.lock_shared()?;
    }
    // The persistent sidecar is intentionally not removed. Unlinking it
    // could leave two processes locking different file objects.
    Ok(file)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) len: u64,
    pub(crate) header: [u8; 48],
    modified: Option<std::time::SystemTime>,
}

pub(crate) fn stamp(path: &Path) -> io::Result<Option<Stamp>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let metadata = file.metadata()?;
    let mut header = [0; 48];
    let count = metadata.len().min(header.len() as u64) as usize;
    file.read_exact(&mut header[..count])?;
    // A new native snapshot always has a new generation in this prefix;
    // incremental commits change length. mtime also detects common edits
    // by tools that do not participate in the locking protocol.
    Ok(Some(Stamp {
        len: metadata.len(),
        header,
        modified: metadata.modified().ok(),
    }))
}

#[cfg(windows)]
pub(crate) fn publish(temp: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const REPLACE_EXISTING: u32 = 0x1;
    const WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(old_name: *const u16, new_name: *const u16, flags: u32) -> i32;
    }

    let temp: Vec<_> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // Both pointers refer to NUL-terminated UTF-16 for the duration of the call;
    // the temp file is on the same filesystem and is already flushed.
    let moved = unsafe {
        MoveFileExW(
            temp.as_ptr(),
            path.as_ptr(),
            REPLACE_EXISTING | WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn publish(temp: &Path, path: &Path) -> io::Result<()> {
    fs::rename(temp, path)?;
    sync_parent(path)
}

#[cfg(unix)]
pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    File::open(parent(path))?.sync_all()
}

#[cfg(all(not(unix), not(windows)))]
pub(crate) fn sync_parent(_path: &Path) -> io::Result<()> {
    Ok(())
}

pub(crate) fn remove_database(path: &Path) -> io::Result<()> {
    let path = canonical_database(path)?;
    #[cfg(windows)]
    {
        let deleted = temporary(&path);
        publish(&path, &deleted)?;
        // The database path is already gone. Cleanup must not turn a
        // completed delete into an apparent failure.
        let _ = fs::remove_file(deleted);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(&path)?;
        sync_parent(&path)
    }
}
