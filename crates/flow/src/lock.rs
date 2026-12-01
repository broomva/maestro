//! The flows lock: OS file locks (`flock`, through `std::fs::File::lock`) on the lock
//! file beside the root, and for writers then on the root directory itself. Writers take them
//! exclusive, readers take the lock file shared. The lock is released when its guard drops, and
//! the kernel drops it before any slow external work (filing an ask can wait 30 s on the ask
//! ledger's own lock).

use crate::at::Dir;
use crate::error::{FlowError, Result};
use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Exclusive,
    Shared,
}

/// Takes `mode` on `file`, waiting up to `wait` for the current holder.
pub(crate) fn take(file: &File, mode: Mode, wait: Duration, lock: &Path) -> Result<()> {
    let deadline = Instant::now() + wait;
    loop {
        let attempt = match mode {
            Mode::Exclusive => file.try_lock(),
            Mode::Shared => file.try_lock_shared(),
        };
        match attempt {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(FlowError::io(lock)(e)),
        }
        if Instant::now() >= deadline {
            return Err(FlowError::Busy { lock: lock.to_path_buf() });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether the file at `path` is still the one `file` locked. A lock file deleted or replaced
/// after it was opened would let two holders each lock a different file.
pub(crate) fn same_file(file: &File, path: &Path) -> Result<bool> {
    let held = file_id(&file.metadata().map_err(FlowError::io(path))?);
    match std::fs::metadata(path) {
        Ok(now) => Ok(held == file_id(&now)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(FlowError::io(path)(e)),
    }
}

/// A file's identity: device and inode.
pub(crate) type FileId = (u64, u64);

pub(crate) fn file_id(meta: &std::fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt as _;
    (meta.dev(), meta.ino())
}

/// The root directory's identity now, by `lstat`: a link put in its place is never taken for it.
/// Refused `root_moved` when it is gone or not a directory.
pub(crate) fn root_id(root: &Path) -> Result<FileId> {
    match std::fs::symlink_metadata(root) {
        Ok(m) if m.is_dir() => Ok(file_id(&m)),
        Ok(_) => Err(FlowError::RootMoved { root: root.to_path_buf() }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(FlowError::RootMoved { root: root.to_path_buf() }),
        Err(e) => Err(FlowError::io(root)(e)),
    }
}

/// Opens (or creates) `name` inside `dir` with `O_NOFOLLOW` and acquires an OS `flock`
/// (exclusive or shared), waiting up to `wait` (Wave 0 D9/D12). Re-verifies that `dir/name`
/// still points to the locked inode after acquisition so lock-file replacement cannot split
/// exclusion.
pub(crate) fn acquire_named(dir: &Dir, name: &str, exclusive: bool, wait: Duration) -> Result<File> {
    use rustix::fs::OFlags;
    let path = dir.path.join(name);
    let flags = OFlags::RDWR | OFlags::CREATE;
    let file = dir.file(name, flags)?.ok_or_else(|| FlowError::Io {
        path: path.clone(),
        source: std::io::Error::other("failed to open lock file"),
    })?;
    let mode = if exclusive { Mode::Exclusive } else { Mode::Shared };
    take(&file, mode, wait, &path)?;
    if !same_file(&file, &path)? {
        let _ = file.unlock();
        return Err(FlowError::LockLost {
            lock: path,
            detail: "the lock file was deleted or replaced while acquiring it".into(),
        });
    }
    Ok(file)
}

/// If subdirectory `name` exists inside `parent`, opens it (`O_NOFOLLOW`) and acquires an
/// exclusive OS `flock` on the directory inode itself, then re-verifies that `parent/name` still
/// resolves to the locked directory inode. Because a non-empty instance directory cannot be
/// unlinked, locking it prevents lock splitting even if `locks/<id>.lock` is replaced.
pub(crate) fn lock_dir_exclusive(parent: &Dir, name: &str, wait: Duration) -> Result<Option<Dir>> {
    let Some(dir) = parent.dir(name)? else {
        return Ok(None);
    };
    take(&dir.fd, Mode::Exclusive, wait, &dir.path)?;
    let still_same = match parent.dir(name)? {
        Some(now) => now.id()? == dir.id()?,
        None => false,
    };
    if !still_same {
        let _ = dir.fd.unlock();
        return Err(FlowError::LockLost {
            lock: dir.path.clone(),
            detail: "the instance directory was moved or replaced while acquiring its lock".into(),
        });
    }
    Ok(Some(dir))
}

/// Opens and locks the root directory itself, so writers exclude each other even when the lock
/// file was replaced, and checks the directory it holds is the root `expected` (when given). The
/// returned descriptor is how every write reaches the root: a path swapped later cannot redirect
/// it.
pub(crate) fn lock_root(root: &Path, expected: Option<FileId>, mode: Mode, wait: Duration) -> Result<Dir> {
    let dir = Dir::open_root(root)?;
    pause!("root_opened");
    take(&dir.fd, mode, wait, root)?;
    // The wait can be long: the path must still name the directory now locked, or a root moved
    // (or archived) meanwhile would be written to.
    if root_id(root)? != dir.id()? {
        return Err(FlowError::RootMoved { root: root.to_path_buf() });
    }
    if let Some(want) = expected
        && dir.id()? != want
    {
        return Err(FlowError::RootMoved { root: root.to_path_buf() });
    }
    Ok(dir)
}
