//! Everything under the root goes through directory file descriptors: `openat`, `mkdirat`,
//! `renameat` and `statat`, with `O_NOFOLLOW` and `AT_SYMLINK_NOFOLLOW` (through `rustix`, so no
//! `unsafe`). Once a writer holds the root's descriptor, swapping a path cannot redirect a write,
//! and no symbolic link under the root is ever followed: opening one is refused `symlink`.

use crate::error::{FlowError, Result};
use crate::lock::FileId;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

const DIR: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// An open directory, and its path for messages only: nothing is ever opened by that path.
#[derive(Debug)]
pub(crate) struct Dir {
    pub(crate) fd: File,
    pub(crate) path: PathBuf,
}

fn error(path: PathBuf, e: Errno) -> FlowError {
    if e == Errno::LOOP {
        return FlowError::Symlink { path };
    }
    FlowError::Io { path, source: e.into() }
}

impl Dir {
    /// Opens the root itself, refusing a link at its last component.
    pub(crate) fn open_root(root: &Path) -> Result<Dir> {
        match rustix::fs::open(root, DIR, Mode::empty()) {
            Ok(fd) => Ok(Dir { fd: fd.into(), path: root.to_path_buf() }),
            Err(Errno::NOENT) => Err(FlowError::RootMoved { root: root.to_path_buf() }),
            // Linux says `ELOOP` and macOS `ENOTDIR` for a link opened this way: ask the link itself.
            Err(_) if std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_symlink()) => {
                Err(FlowError::Symlink { path: root.to_path_buf() })
            }
            Err(e) => Err(FlowError::Io { path: root.to_path_buf(), source: e.into() }),
        }
    }

    pub(crate) fn id(&self) -> Result<FileId> {
        let st = rustix::fs::fstat(&self.fd).map_err(|e| error(self.path.clone(), e))?;
        Ok((st.st_dev as u64, st.st_ino as u64))
    }

    fn kind(&self, name: &str) -> Result<Option<FileType>> {
        match rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => Ok(Some(FileType::from_raw_mode(st.st_mode as _))),
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(error(self.path.join(name), e)),
        }
    }

    /// Whether `name` exists, whatever it is, without following it.
    pub(crate) fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.kind(name)?.is_some())
    }

    /// Whether `name` is a real directory (never a link to one).
    pub(crate) fn is_dir(&self, name: &str) -> Result<bool> {
        Ok(self.kind(name)? == Some(FileType::Directory))
    }

    /// The directory `name`; `None` when it does not exist. A link is refused `symlink`.
    pub(crate) fn dir(&self, name: &str) -> Result<Option<Dir>> {
        match rustix::fs::openat(&self.fd, name, DIR, Mode::empty()) {
            Ok(fd) => Ok(Some(Dir { fd: fd.into(), path: self.path.join(name) })),
            Err(Errno::NOENT) => Ok(None),
            // Linux says `ELOOP` and macOS `ENOTDIR` for a link opened this way: ask the link itself.
            Err(_) if self.kind(name)? == Some(FileType::Symlink) => {
                Err(FlowError::Symlink { path: self.path.join(name) })
            }
            Err(e) => Err(FlowError::Io { path: self.path.join(name), source: e.into() }),
        }
    }

    pub(crate) fn mkdir(&self, name: &str) -> Result<()> {
        rustix::fs::mkdirat(&self.fd, name, Mode::from_raw_mode(0o755)).map_err(|e| error(self.path.join(name), e))
    }

    /// Opens the file `name` with `flags` (and `O_NOFOLLOW`); `None` when it does not exist.
    pub(crate) fn file(&self, name: &str, flags: OFlags) -> Result<Option<File>> {
        match rustix::fs::openat(&self.fd, name, flags | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(0o644))
        {
            Ok(fd) => Ok(Some(fd.into())),
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(error(self.path.join(name), e)),
        }
    }

    /// The bytes of the file `name`, which must be at most `limit` bytes; `None` when it does not
    /// exist. No more than one byte past `limit` is ever read into memory.
    pub(crate) fn read(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        self.read_as(name, limit, "log")
    }

    /// [`Dir::read`], naming the file `what` when it is over `limit`.
    pub(crate) fn read_as(&self, name: &str, limit: u64, what: &'static str) -> Result<Option<Vec<u8>>> {
        let Some(file) = self.file(name, OFlags::RDONLY)? else { return Ok(None) };
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1)).read_to_end(&mut bytes).map_err(FlowError::io(self.path.join(name)))?;
        if bytes.len() as u64 > limit {
            return Err(FlowError::TooLarge { what, size: bytes.len() as u64, limit });
        }
        Ok(Some(bytes))
    }

    /// Reads bytes starting at `offset` up to `limit` bytes (descriptor-safe, `O_NOFOLLOW`).
    pub(crate) fn read_from(
        &self,
        name: &str,
        offset: u64,
        limit: u64,
        what: &'static str,
    ) -> Result<Option<Vec<u8>>> {
        use std::io::{Seek as _, SeekFrom};
        let Some(mut file) = self.file(name, OFlags::RDONLY)? else { return Ok(None) };
        file.seek(SeekFrom::Start(offset)).map_err(FlowError::io(self.path.join(name)))?;
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1)).read_to_end(&mut bytes).map_err(FlowError::io(self.path.join(name)))?;
        if bytes.len() as u64 > limit {
            return Err(FlowError::TooLarge { what, size: bytes.len() as u64, limit });
        }
        Ok(Some(bytes))
    }

    /// Returns `(size, ino)` for `name` without following symlinks, or `None` if missing.
    pub(crate) fn stat_size_ino(&self, name: &str) -> Option<(u64, u64)> {
        rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)
            .ok()
            .map(|st| (st.st_size as u64, st.st_ino))
    }

    /// Removes a file inside this directory without following symlinks; ignores `ENOENT`.
    pub(crate) fn unlink(&self, name: &str) -> Result<()> {
        match rustix::fs::unlinkat(&self.fd, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(error(self.path.join(name), e)),
        }
    }

    /// Atomically writes `bytes` to `name` via a private temp file + `sync_all` + `renameat`.
    pub(crate) fn write_atomic(&self, name: &str, bytes: &[u8]) -> Result<()> {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = format!(".tmp-{name}-{}-{n}", std::process::id());
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
        let Some(mut f) = self.file(&tmp, flags)? else {
            return Err(FlowError::Io {
                path: self.path.join(&tmp),
                source: std::io::Error::other("failed to create temp file"),
            });
        };
        if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
            let _ = self.unlink(&tmp);
            return Err(FlowError::io(self.path.join(&tmp))(e));
        }
        drop(f);
        if let Err(e) = self.rename(&tmp, self, name) {
            let _ = self.unlink(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Moves `name` here to `to_name` in `to`, both through their descriptors.
    pub(crate) fn rename(&self, name: &str, to: &Dir, to_name: &str) -> Result<()> {
        rustix::fs::renameat(&self.fd, name, &to.fd, to_name).map_err(|e| error(self.path.join(name), e))
    }

    /// The names of the real directories here (never links).
    pub(crate) fn subdirs(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let entries = rustix::fs::Dir::read_from(&self.fd).map_err(|e| error(self.path.clone(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| error(self.path.clone(), e))?;
            let Ok(name) = entry.file_name().to_str() else { continue };
            if name != "." && name != ".." && self.is_dir(name)? {
                out.push(name.to_string());
            }
        }
        out.sort();
        Ok(out)
    }

    /// The `stat` of `name` as a key that changes whenever the file does: length, modification
    /// and change times, inode. `missing` when it does not exist.
    pub(crate) fn stat_key(&self, name: &str) -> String {
        match rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => format!(
                "{}:{}.{}:{}.{}:{}",
                st.st_size, st.st_mtime, st.st_mtime_nsec, st.st_ctime, st.st_ctime_nsec, st.st_ino
            ),
            Err(_) => "missing".to_string(),
        }
    }

    pub(crate) fn sync(&self) {
        let _ = self.fd.sync_all();
        #[cfg(test)]
        seams::SYNCED.with(|s| s.borrow_mut().push(self.path.clone()));
    }
}

/// What this crate's unit tests observe of the writes: an fsync leaves no other trace.
#[cfg(test)]
pub(crate) mod seams {
    use std::cell::RefCell;
    use std::path::PathBuf;

    thread_local! {
        /// Every directory [`super::Dir::sync`] synced on this thread, in order.
        pub(crate) static SYNCED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_takes_a_file_up_to_its_limit_and_refuses_a_byte_more() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("at"), [b'x'; 100]).unwrap();
        std::fs::write(tmp.path().join("over"), [b'x'; 101]).unwrap();
        let dir = Dir::open_root(tmp.path()).unwrap();
        assert_eq!(dir.read("at", 100).unwrap().map(|b| b.len()), Some(100));
        assert_eq!(dir.read("over", 100).unwrap_err().code(), "too_large");
        assert_eq!(dir.read("missing", 100).unwrap(), None);
    }
}
