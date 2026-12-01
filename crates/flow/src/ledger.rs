//! Opening the ledger, writing to it under the exclusive lock, and reading it under the shared one.

use crate::at::Dir;
use crate::blobs;
use crate::error::{FlowError, Result};
use crate::ids::{HostId, InstanceId};
use crate::layout::{
    self, EPOCH_FILE, EVENTS, HOST_FILE, INDEX_LOCK, INSTANCES, LOCKS, Layout, RETIRED, SNAPSHOT, State,
    instance_lock_name,
};
use crate::lock::{self, FileId, Mode};
use crate::log::{self, Event, InstanceSummary, Log, NewEvent};
use crate::open_index;
use crate::projection;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long to wait for the lock.
#[derive(Debug, Clone)]
pub struct Options {
    pub lock_wait: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self { lock_wait: Duration::from_secs(10) }
    }
}

/// Whether the projection took a write. The log is written first and is the truth, so a cache
/// that could not be written never undoes an append; the next writer or a rebuild repairs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheWrite {
    Updated,
    Failed(String),
}

impl<T> From<Result<T>> for CacheWrite {
    fn from(r: Result<T>) -> Self {
        match r {
            Ok(_) => CacheWrite::Updated,
            Err(e) => CacheWrite::Failed(e.to_string()),
        }
    }
}

/// An appended event and what became of the projection.
#[derive(Debug, Clone, PartialEq)]
pub struct Appended {
    pub event: Event,
    pub cache: CacheWrite,
}

/// A writer's handle on one flows root, bound to its host, to the epoch it opened and to the
/// root directory it opened.
///
/// Holding a `Ledger` holds no lock. [`Ledger::lock`] takes the exclusive lock and returns a
/// [`WriteGuard`]; dropping the guard releases it.
#[derive(Debug)]
pub struct Ledger {
    pub(crate) layout: Layout,
    host: HostId,
    epoch: String,
    root_id: FileId,
    lock_file: File,
    options: Options,
}

pub(crate) fn random_epoch() -> Result<String> {
    let mut buf = [0u8; 16];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).map_err(FlowError::io("/dev/urandom"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Creates `path` with `content`, whole and synced; fails when it exists.
pub(crate) fn write_new(path: &Path, content: &str) -> Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).open(path).map_err(FlowError::io(path))?;
    f.write_all(content.as_bytes()).and_then(|()| f.sync_all()).map_err(FlowError::io(path))
}

/// Best effort: makes a directory's entries durable.
pub(crate) fn sync_dir(path: &Path) {
    if let Ok(dir) = File::open(path) {
        let _ = dir.sync_all();
    }
}

/// Builds a whole root for `epoch` at its stage path: `HOST`, `EPOCH`, `instances/`, `retired/`.
/// A stage no lock names is inert: nothing reads it, and `operator::recover` sweeps it.
pub(crate) fn stage_root(layout: &Layout, host: &HostId, epoch: &str) -> Result<PathBuf> {
    let stage = layout.stage(epoch);
    std::fs::create_dir(&stage).map_err(FlowError::io(&stage))?;
    write_new(&stage.join(HOST_FILE), &format!("{host}\n"))?;
    write_new(&stage.join(EPOCH_FILE), &format!("{epoch}\n"))?;
    for dir in [INSTANCES, RETIRED] {
        std::fs::create_dir(stage.join(dir)).map_err(FlowError::io(stage.join(dir)))?;
    }
    sync_dir(&stage);
    Ok(stage)
}

/// Puts a lock naming `epoch` in place, held exclusive by the returned [`File`]. The lock is
/// never rewritten: a new one is written whole under a private name, locked, synced, and renamed
/// over it. A crash before the rename leaves the old lock as it was. A holder of the old lock
/// file sees `lock_lost` afterwards.
pub(crate) fn install_lock(layout: &Layout, epoch: &str) -> Result<File> {
    let private = layout.private_lock("new", epoch);
    let _ = std::fs::remove_file(&private);
    let mut file =
        OpenOptions::new().read(true).write(true).create_new(true).open(&private).map_err(FlowError::io(&private))?;
    lock::take(&file, Mode::Exclusive, Duration::ZERO, &private)?;
    file.write_all(format!("{epoch}\n").as_bytes()).and_then(|()| file.sync_all()).map_err(FlowError::io(&private))?;
    pause!("lock_written");
    std::fs::rename(&private, &layout.lock).map_err(FlowError::io(&layout.lock))?;
    sync_dir(&layout.parent);
    Ok(file)
}

/// Opens the lock file without creating it. `None` only on an empty tree: no lock, no root, no
/// archive marker, the one state a genesis may start from.
pub(crate) fn open_lock(layout: &Layout) -> Result<Option<File>> {
    let open = || File::open(&layout.lock);
    match open() {
        Ok(f) => return Ok(Some(f)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(FlowError::io(&layout.lock)(e)),
    }
    // A genesis links its lock before it moves its root into place, so a root seen now means the
    // lock is there too, unless it was deleted.
    if std::fs::symlink_metadata(&layout.root).is_ok() {
        return match open() {
            Ok(f) => Ok(Some(f)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(FlowError::LockLost { lock: layout.lock.clone(), detail: "the lock is missing".into() })
            }
            Err(e) => Err(FlowError::io(&layout.lock)(e)),
        };
    }
    // No lock and no root: refused if a ledger was archived here.
    if layout::exists(&layout.archived_marker())? {
        return Err(FlowError::RootMoved { root: layout.root.clone() });
    }
    Ok(None)
}

/// Creates a ledger on an empty tree, bound to `host`. Returns the lock file, held exclusive,
/// when this writer won; `None` when another first writer linked its lock first.
///
/// The root is built whole at a stage path first. Then the lock, written whole and locked under
/// a private name, is linked into place: a hard link fails when the lock exists, so exactly one
/// first writer is elected. Only then is the stage renamed into place. A crash between the two
/// leaves a lock naming a stage, refused `genesis_incomplete` until `operator::recover` moves it
/// in; a crash before the link leaves only an inert stage. Only `operator::create_fresh_ledger`
/// starts one beside an archive marker (`after_archive`).
pub(crate) fn genesis(layout: &Layout, host: &HostId, after_archive: bool) -> Result<Option<File>> {
    std::fs::create_dir_all(&layout.parent).map_err(FlowError::io(&layout.parent))?;
    let epoch = random_epoch()?;
    let stage = stage_root(layout, host, &epoch)?;
    let private = layout.private_lock("genesis", &epoch);
    let linked = (|| {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&private)
            .map_err(FlowError::io(&private))?;
        lock::take(&file, Mode::Exclusive, Duration::ZERO, &private)?;
        file.write_all(format!("{epoch}\n").as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(FlowError::io(&private))?;
        pause!("before_genesis_link");
        match std::fs::hard_link(&private, &layout.lock) {
            Ok(()) => Ok(Some(file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(FlowError::io(&layout.lock)(e)),
        }
    })();
    let _ = std::fs::remove_file(&private);
    let Some(file) = linked? else {
        let _ = std::fs::remove_dir_all(&stage);
        return Ok(None);
    };
    // Between seeing an empty tree and linking, a ledger may have been made here and archived, or
    // a root put in place. Archiving needs the lock this genesis now holds, so this one check,
    // made holding it, closes that window. Our lock is taken back, if it is still ours.
    let archived = !after_archive && layout::exists(&layout.archived_marker())?;
    if archived || layout::exists(&layout.root)? {
        if lock::same_file(&file, &layout.lock)? {
            let _ = std::fs::remove_file(&layout.lock);
        }
        let _ = std::fs::remove_dir_all(&stage);
        return Err(FlowError::RootMoved { root: layout.root.clone() });
    }
    pause!("genesis_linked");
    std::fs::rename(&stage, &layout.root).map_err(FlowError::io(&layout.root))?;
    sync_dir(&layout.parent);
    Ok(Some(file))
}

/// The one identity rule every writer passes under the lock: a live ledger, on this host, and
/// (once opened) the epoch it opened.
fn check_identity(state: State, layout: &Layout, host: &HostId, epoch: Option<&str>) -> Result<String> {
    let (owner, found) = match state {
        State::Live { host, epoch } => (host, epoch),
        State::Empty => return Err(FlowError::RootMoved { root: layout.root.clone() }),
    };
    // The epoch first: a writer of a ledger that was replaced is refused for that, whatever host the new one has.
    if let Some(expected) = epoch
        && found != expected
    {
        return Err(FlowError::EpochMismatch { expected: expected.to_string(), found });
    }
    if owner != host.as_str() {
        return Err(FlowError::ForeignHost { host: host.to_string(), owner });
    }
    Ok(found)
}

impl Ledger {
    /// Opens the ledger at `root` for `host`. On an empty tree (no lock, no root, no archive
    /// marker) this is the genesis that binds the root to `host`; anywhere else it only checks
    /// what is there.
    pub fn open(root: &Path, host: &HostId, options: Options) -> Result<Ledger> {
        let layout = Layout::new(root)?;
        let file = match open_lock(&layout)? {
            Some(f) => {
                pause!("lock_opened");
                f
            }
            None => match genesis(&layout, host, false)? {
                Some(f) => f,
                None => open_lock(&layout)?.ok_or_else(|| FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "another first writer's lock vanished".into(),
                })?,
            },
        };
        // A racing first writer that lost waits here until the winner's root is in place. A
        // no-op for the winner, which holds it exclusive already.
        lock::take(&file, Mode::Shared, options.lock_wait, &layout.lock)?;
        let checked = (|| {
            if !lock::same_file(&file, &layout.lock)? {
                if !layout::exists(&layout.root)? {
                    return Err(FlowError::RootMoved { root: layout.root.clone() });
                }
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this writer opened it".into(),
                });
            }
            let epoch = check_identity(layout::inspect(&layout)?, &layout, host, None)?;
            Ok((epoch, Dir::open_root(&layout.root)?.id()?))
        })();
        let _ = file.unlock();
        let (epoch, root_id) = checked?;
        Ok(Ledger { layout, host: host.clone(), epoch, root_id, lock_file: file, options })
    }

    pub fn root(&self) -> &Path {
        &self.layout.root
    }

    pub fn host(&self) -> &HostId {
        &self.host
    }

    /// The epoch this writer opened. A root recreated with another epoch is refused.
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Takes the exclusive global lock: the lock file, then the root directory itself, which must be
    /// the very directory this writer opened. Used for full-ledger operator operations (repack,
    /// retire, recovery). Normal flow writes use [`Ledger::lock_instance`] or
    /// [`Ledger::lock_instance_pair`] so distinct instances never serialize on the global lock.
    pub fn lock(&mut self) -> Result<WriteGuard<'_>> {
        lock::take(&self.lock_file, Mode::Exclusive, self.options.lock_wait, &self.layout.lock)?;
        let checked = (|| {
            check_identity(layout::inspect(&self.layout)?, &self.layout, &self.host, Some(&self.epoch))?;
            if !lock::same_file(&self.lock_file, &self.layout.lock)? {
                return Err(FlowError::LockLost {
                    lock: self.layout.lock.clone(),
                    detail: "the lock file was deleted or replaced after this writer opened it".into(),
                });
            }
            lock::lock_root(&self.layout.root, Some(self.root_id), Mode::Exclusive, self.options.lock_wait)
        })();
        match checked {
            Ok(root) => Ok(WriteGuard { ledger: self, root, scope: LockScope::Global }),
            Err(e) => {
                let _ = self.lock_file.unlock();
                Err(e)
            }
        }
    }

    /// Acquires `flows.lock` in SHARED mode as the maintenance barrier (Finding #1 P0):
    /// concurrent per-instance writers share it with zero contention, while global maintenance
    /// operations (`Ledger::lock` for repack/archive/retire) acquire `flows.lock` EXCLUSIVE and
    /// therefore never race any in-flight per-instance write.
    fn acquire_maintenance_shared(&self) -> Result<File> {
        let barrier = open_lock(&self.layout)?.ok_or_else(|| FlowError::NoLedger { root: self.layout.root.clone() })?;
        lock::take(&barrier, Mode::Shared, self.options.lock_wait, &self.layout.lock)?;
        if !lock::same_file(&barrier, &self.layout.lock)? {
            return Err(FlowError::LockLost {
                lock: self.layout.lock.clone(),
                detail: "the flows lock file was deleted or replaced while acquiring shared barrier".into(),
            });
        }
        Ok(barrier)
    }

    fn open_verified_root(&self) -> Result<Dir> {
        check_identity(layout::inspect(&self.layout)?, &self.layout, &self.host, Some(&self.epoch))?;
        lock::lock_root(&self.layout.root, Some(self.root_id), Mode::Shared, self.options.lock_wait)
    }

    fn locks_dir(root: &Dir) -> Result<Dir> {
        if let Some(d) = root.dir(LOCKS)? {
            return Ok(d);
        }
        // Best-effort creation: concurrent callers may race mkdir(EEXIST).
        match root.mkdir(LOCKS) {
            Ok(()) => root.sync(),
            Err(FlowError::Io { source, .. }) if source.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        root.dir(LOCKS)?.ok_or_else(|| FlowError::LedgerDamaged { detail: "locks/ is missing".into() })
    }

    fn acquire_instance_lock(&self, root: &Dir, locks: &Dir, id: &InstanceId) -> Result<InstanceLock> {
        let name = instance_lock_name(id);
        let lock_path = locks.path.join(&name);
        let file = lock::acquire_named(locks, &name, true, self.options.lock_wait)?;
        let inst_dir = if let Some(insts) = root.dir(INSTANCES)? {
            lock::lock_dir_exclusive(&insts, id.as_str(), self.options.lock_wait)?
        } else {
            None
        };
        Ok(InstanceLock { _file: file, lock_path, dir: std::sync::Mutex::new(inst_dir) })
    }

    /// Acquires the shared maintenance barrier (`flows.lock` SHARED + root directory SHARED) then
    /// an exclusive per-instance `flock` on `locks/<id>.lock` and `instances/<id>/` (Wave 0 D9 +
    /// Finding #1). Concurrent writers on distinct instances run in parallel while remaining
    /// mutually exclusive with global `Ledger::lock` even if `flows.lock` or `locks/<id>.lock` is
    /// replaced.
    pub fn lock_instance(&self, id: &InstanceId) -> Result<WriteGuard<'_>> {
        let barrier = self.acquire_maintenance_shared()?;
        let root = self.open_verified_root()?;
        let locks = Self::locks_dir(&root)?;
        let lock_handle = self.acquire_instance_lock(&root, &locks, id)?;
        Ok(WriteGuard {
            ledger: self,
            root,
            scope: LockScope::Instance { id: id.clone(), _barrier: barrier, lock: lock_handle },
        })
    }

    /// Acquires the shared maintenance barrier then exclusive per-instance locks for two instances
    /// in strict canonical lexicographic order (`min(a, b) -> max(a, b)`) (Wave 0 D12 + Finding #1).
    /// Guarantees deadlock-free concurrent parent-child map handshakes across sibling items.
    pub fn lock_instance_pair(&self, a: &InstanceId, b: &InstanceId) -> Result<WriteGuard<'_>> {
        self.lock_instances(&[a, b])
    }

    /// Acquires the shared maintenance barrier (`flows.lock` SHARED + root directory SHARED) then
    /// exclusive per-instance locks for any set of instances in strict canonical lexicographic
    /// order (deduplicated) (Additional #2: allows nested subflow/map completion to hold
    /// `(ancestor, instance, child)` atomically with zero lock-drop window and zero deadlock).
    pub fn lock_instances(&self, ids: &[&InstanceId]) -> Result<WriteGuard<'_>> {
        let mut unique: Vec<InstanceId> = ids.iter().map(|&id| id.clone()).collect();
        unique.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        unique.dedup();
        if unique.len() == 1 {
            return self.lock_instance(&unique[0]);
        }
        let barrier = self.acquire_maintenance_shared()?;
        let root = self.open_verified_root()?;
        let locks = Self::locks_dir(&root)?;
        let mut handles = Vec::with_capacity(unique.len());
        for id in &unique {
            handles.push(self.acquire_instance_lock(&root, &locks, id)?);
        }
        Ok(WriteGuard {
            ledger: self,
            root,
            scope: LockScope::Multi { ids: unique, _barrier: barrier, locks: handles },
        })
    }

    /// Starts a new instance following the strict lock order
    /// `flows.lock (Shared) -> index.lock -> locks/<id>.lock` (Wave 0 D9 + D11 + Finding #1/#9):
    /// acquires the shared maintenance barrier, `index.lock`, then `locks/<id>.lock`, appends the
    /// initial `Started` event, seeds `open_index.json` if upgrading/stale, and updates it atomically.
    pub fn start_instance(
        &self,
        id: &InstanceId,
        event: NewEvent,
        owner_session: Option<String>,
        owner_marker_sha256: Option<String>,
    ) -> Result<Appended> {
        let barrier = self.acquire_maintenance_shared()?;
        let root = self.open_verified_root()?;
        // Strict lock order: flows.lock (Shared) -> index.lock -> locks/<id>.lock (never reverse).
        let _index_lock = lock::acquire_named(&root, INDEX_LOCK, true, self.options.lock_wait)?;
        let locks = Self::locks_dir(&root)?;
        let inst_lock = self.acquire_instance_lock(&root, &locks, id)?;
        let mut guard = WriteGuard {
            ledger: self,
            root,
            scope: LockScope::Instance { id: id.clone(), _barrier: barrier, lock: inst_lock },
        };
        let appended = guard.append(id, 0, event)?;
        // Seed pre-existing instances if upgrading/stale BEFORE stamping sampled dir_stat (Item #9).
        let mut idx = open_index::read_raw(&guard.root).unwrap_or_else(|| open_index::OpenIndex::empty(String::new()));
        let sampled_stat = open_index::seed_if_stale(&guard.root, &mut idx);
        idx.entries.insert(
            id.as_str().to_string(),
            open_index::OpenEntry {
                owner_session,
                owner_marker_sha256,
                terminal: false,
                retired: false,
                updated_at: crate::clock::now().to_string(),
            },
        );
        idx.dir_stat = sampled_stat;
        if let Ok(bytes) = serde_json::to_vec(&idx) {
            let _ = guard.root.write_atomic(crate::layout::OPEN_INDEX, &bytes);
        }
        Ok(appended)
    }

    /// Updates `open_index.json` for `id` under `flows.lock (Shared) -> index.lock` (<1 ms). MUST
    /// NOT be called while holding any per-instance lock.
    pub fn open_index_upsert(
        &self,
        id: &InstanceId,
        owner_session: Option<String>,
        owner_marker_sha256: Option<String>,
        terminal: bool,
        retired: bool,
    ) {
        if let Ok(_barrier) = self.acquire_maintenance_shared()
            && let Ok(root) = self.open_verified_root()
        {
            let _ = open_index::upsert_entry(
                &root,
                id,
                owner_session,
                owner_marker_sha256,
                terminal,
                retired,
                self.options.lock_wait,
            );
        }
    }
}

#[derive(Debug)]
struct InstanceLock {
    _file: File,
    lock_path: PathBuf,
    dir: std::sync::Mutex<Option<Dir>>,
}

#[derive(Debug)]
enum LockScope {
    Global,
    Instance { id: InstanceId, _barrier: File, lock: InstanceLock },
    Multi { ids: Vec<InstanceId>, _barrier: File, locks: Vec<InstanceLock> },
}

/// An exclusive write guard on either the whole ledger (`Ledger::lock`), a single instance
/// (`Ledger::lock_instance`), or a canonical-ordered set (`Ledger::lock_instance_pair` /
/// `Ledger::lock_instances`).
#[derive(Debug)]
pub struct WriteGuard<'a> {
    ledger: &'a Ledger,
    root: Dir,
    scope: LockScope,
}

impl WriteGuard<'_> {
    /// Returns the ledger's root path on disk.
    pub fn root_path(&self) -> &std::path::Path {
        &self.ledger.layout.root
    }

    pub(crate) fn root_dir(&self) -> &Dir {
        &self.root
    }

    pub(crate) fn sync_projection_all(&self) -> CacheWrite {
        projection::sync(&self.root, &self.ledger.layout, &self.ledger.epoch, self.ledger.root_id).into()
    }

    pub(crate) fn covers(&self, id: &InstanceId) -> bool {
        match &self.scope {
            LockScope::Global => true,
            LockScope::Instance { id: locked, .. } => locked == id,
            LockScope::Multi { ids, .. } => ids.iter().any(|x| x == id),
        }
    }

    fn instance_lock(&self, id: &InstanceId) -> Option<&InstanceLock> {
        match &self.scope {
            LockScope::Global => None,
            LockScope::Instance { id: locked, lock, .. } if locked == id => Some(lock),
            LockScope::Multi { ids, locks, .. } => ids.iter().position(|x| x == id).and_then(|i| locks.get(i)),
            _ => None,
        }
    }
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        if matches!(self.scope, LockScope::Global) {
            let _ = self.ledger.lock_file.unlock();
        }
    }
}

/// Constant-size O(1) advisory tail checkpoint stored atomically at `instances/<id>/snap.json`
/// (Wave 0 D10 + Finding #8). Never carries unverified event bodies across processes: cold reads
/// always verify `events.jsonl` from byte 0, while in-process verified logs reuse the authenticated
/// tail cache for O(1) reads and O(Δ) incremental tail verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TailCheckpoint {
    version: u32,
    instance: String,
    ino: u64,
    log_bytes: u64,
    stat_key: String,
    seq: u64,
    last_hash: Option<String>,
}

const SNAPSHOT_VERSION: u32 = 2;

struct CachedLog {
    ino: u64,
    log_bytes: u64,
    stat_key: String,
    prefix_hasher: sha2::Sha256,
    prefix_sha256: String,
    counts: std::collections::BTreeMap<String, u64>,
    hydrated_blob_bytes: u64,
    log: Log,
}

struct TailMeta {
    seq: u64,
    last_hash: Option<String>,
    counts: std::collections::BTreeMap<String, u64>,
    hydrated_blob_bytes: u64,
}

fn total_blob_bytes(log: &Log) -> u64 {
    log.events.iter().fold(0u64, |acc, ev| acc.saturating_add(blobs::event_blob_bytes(ev)))
}

fn kind_counts(log: &Log) -> std::collections::BTreeMap<String, u64> {
    let mut counts = std::collections::BTreeMap::new();
    for e in &log.events {
        *counts.entry(e.kind.clone()).or_insert(0) += 1;
    }
    counts
}

fn finish_sha256(hasher: &sha2::Sha256) -> String {
    use sha2::Digest as _;
    let digest = hasher.clone().finalize();
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sha256_of(bytes: &[u8]) -> (sha2::Sha256, String) {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    h.update(bytes);
    let hex = finish_sha256(&h);
    (h, hex)
}

type CacheSlot = std::sync::Arc<std::sync::Mutex<Option<CachedLog>>>;

static VERIFIED_TAIL_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<(FileId, InstanceId), CacheSlot>>,
> = std::sync::OnceLock::new();

fn tail_cache() -> &'static std::sync::Mutex<std::collections::HashMap<(FileId, InstanceId), CacheSlot>> {
    VERIFIED_TAIL_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Returns the per-instance cache slot, holding the global map mutex ONLY for the HashMap lookup.
fn cache_slot(key: (FileId, InstanceId)) -> Option<CacheSlot> {
    let mut map = tail_cache().lock().ok()?;
    Some(map.entry(key).or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(None))).clone())
}

/// Evicts any in-process cached verified log for `id` (called on repack, retire, and truncation).
pub(crate) fn invalidate_cached_log(id: &InstanceId) {
    if let Ok(mut map) = tail_cache().lock() {
        map.retain(|(_, k_id), _| k_id != id);
    }
}

/// `instances/` under `root`: only a genesis makes it.
pub(crate) fn instances(root: &Dir) -> Result<Dir> {
    root.dir(INSTANCES)?.ok_or_else(|| FlowError::LedgerDamaged { detail: "instances/ is missing".into() })
}

/// Refuses an id whose instance was retired. Stats `retired/<id>`, never opens anything in it.
pub(crate) fn refuse_retired(root: &Dir, id: &InstanceId) -> Result<()> {
    match root.dir(RETIRED)? {
        Some(retired) if retired.exists(id.as_str())? => Err(FlowError::Retired { instance: id.to_string() }),
        _ => Ok(()),
    }
}

/// The log's raw bytes (without cache); `None` when the instance has none.
pub(crate) fn read_log(root: &Dir, id: &InstanceId) -> Result<Option<Vec<u8>>> {
    match instances(root)?.dir(id.as_str())? {
        Some(dir) => dir.read(EVENTS, log::MAX_LOG),
        None => Ok(None),
    }
}

/// Reads an instance's raw (un-hydrated) log using a per-instance authenticated verified tail
/// cache slot + prefix-SHA256-verified O(Δ) incremental tail verification when valid, falling back
/// to full byte-0 `log::verify` on cold start or any mismatch/corruption (Wave 0 D10 + Round 5).
fn read_log_raw_cached(root: &Dir, id: &InstanceId) -> Result<Log> {
    refuse_retired(root, id)?;
    let root_id = root.id()?;
    let inst_root = instances(root)?;
    let Some(dir) = inst_root.dir(id.as_str())? else {
        return Err(FlowError::UnknownInstance { instance: id.to_string() });
    };
    let Some((file_len, cur_ino)) = dir.stat_size_ino(EVENTS) else {
        return Err(FlowError::UnknownInstance { instance: id.to_string() });
    };
    if file_len > log::MAX_LOG {
        return Err(FlowError::TooLarge { what: "log", size: file_len, limit: log::MAX_LOG });
    }
    let cur_stat = dir.stat_key(EVENTS);
    let slot = cache_slot((root_id, id.clone()));

    if let Some(ref s) = slot
        && let Ok(mut guard) = s.lock()
        && let Some(cached) = guard.as_mut()
        && cached.ino == cur_ino
    {
        if cached.log_bytes == file_len && cached.stat_key == cur_stat {
            return Ok(cached.log.clone());
        }
        if cached.log_bytes > 0
            && cached.log_bytes < file_len
            && let Some(bytes) = dir.read(EVENTS, log::MAX_LOG)?
        {
            let prefix_len = cached.log_bytes as usize;
            if bytes.len() > prefix_len
                && log::line_hash(&bytes[..prefix_len]) == cached.prefix_sha256
                && let Ok((delta_events, new_last_hash)) =
                    log::verify_delta(id, &bytes[prefix_len..], cached.log.seq(), cached.log.last_hash.as_deref())
            {
                for ev in &delta_events {
                    *cached.counts.entry(ev.kind.clone()).or_insert(0) += 1;
                    cached.hydrated_blob_bytes = cached.hydrated_blob_bytes.saturating_add(blobs::event_blob_bytes(ev));
                }
                cached.log.events.extend(delta_events);
                cached.log.last_hash = new_last_hash;
                {
                    use sha2::Digest as _;
                    cached.prefix_hasher.update(&bytes[prefix_len..]);
                }
                cached.prefix_sha256 = finish_sha256(&cached.prefix_hasher);
                cached.log_bytes = bytes.len() as u64;
                cached.stat_key = cur_stat;
                return Ok(cached.log.clone());
            }
            // Prefix digest mismatched or delta verification failed: verify strictly from byte 0
            // so any in-place corruption fails closed identically to a cold read!
            let verified = log::verify(id, &bytes)?;
            let (prefix_hasher, prefix_sha256) = sha256_of(&bytes);
            let counts = kind_counts(&verified);
            let hydrated_blob_bytes = total_blob_bytes(&verified);
            *cached = CachedLog {
                ino: cur_ino,
                log_bytes: bytes.len() as u64,
                stat_key: cur_stat,
                prefix_hasher,
                prefix_sha256,
                counts,
                hydrated_blob_bytes,
                log: verified.clone(),
            };
            return Ok(verified);
        }
    }

    match dir.read(EVENTS, log::MAX_LOG)? {
        Some(bytes) => {
            let verified = log::verify(id, &bytes)?;
            if let Some(ref s) = slot
                && let Ok(mut guard) = s.lock()
            {
                let (prefix_hasher, prefix_sha256) = sha256_of(&bytes);
                let counts = kind_counts(&verified);
                let hydrated_blob_bytes = total_blob_bytes(&verified);
                *guard = Some(CachedLog {
                    ino: cur_ino,
                    log_bytes: bytes.len() as u64,
                    stat_key: cur_stat,
                    prefix_hasher,
                    prefix_sha256,
                    counts,
                    hydrated_blob_bytes,
                    log: verified.clone(),
                });
            }
            Ok(verified)
        }
        None => Err(FlowError::UnknownInstance { instance: id.to_string() }),
    }
}

/// Returns ONLY `(seq, last_hash, counts, hydrated_blob_bytes)` for `id` in O(1) without cloning
/// `Vec<Event>` when the per-instance cache slot is warm (Round 6 Finding #4), populating the cache
/// on cold miss/growth.
fn read_log_tail_meta(root: &Dir, id: &InstanceId) -> Result<TailMeta> {
    refuse_retired(root, id)?;
    let root_id = root.id()?;
    let inst_root = instances(root)?;
    let Some(dir) = inst_root.dir(id.as_str())? else {
        return Err(FlowError::UnknownInstance { instance: id.to_string() });
    };
    let Some((file_len, cur_ino)) = dir.stat_size_ino(EVENTS) else {
        return Err(FlowError::UnknownInstance { instance: id.to_string() });
    };
    if file_len > log::MAX_LOG {
        return Err(FlowError::TooLarge { what: "log", size: file_len, limit: log::MAX_LOG });
    }
    let cur_stat = dir.stat_key(EVENTS);
    if let Some(slot) = cache_slot((root_id, id.clone()))
        && let Ok(guard) = slot.lock()
        && let Some(cached) = guard.as_ref()
        && cached.ino == cur_ino
        && cached.log_bytes == file_len
        && cached.stat_key == cur_stat
    {
        return Ok(TailMeta {
            seq: cached.log.seq(),
            last_hash: cached.log.last_hash.clone(),
            counts: cached.counts.clone(),
            hydrated_blob_bytes: cached.hydrated_blob_bytes,
        });
    }
    let full = read_log_raw_cached(root, id)?;
    Ok(TailMeta {
        seq: full.seq(),
        last_hash: full.last_hash.clone(),
        counts: kind_counts(&full),
        hydrated_blob_bytes: total_blob_bytes(&full),
    })
}

/// Updates the per-instance authenticated tail cache slot in-place in O(|appended_line|) via
/// streaming `Sha256` + `Vec::push` (ZERO global map contention, ZERO full-file reread, and ZERO
/// full-`Log` deep-clone on warm appends — D10 + Round 6 Finding #4!) and writes `snap.json`.
fn write_snapshot_advisory(
    root: &Dir,
    dir: &Dir,
    id: &InstanceId,
    stored: &Event,
    new_last_hash: Option<&str>,
    appended_line: &[u8],
) {
    let Some((log_bytes, ino)) = dir.stat_size_ino(EVENTS) else {
        return;
    };
    let stat_key = dir.stat_key(EVENTS);
    if let Ok(root_id) = root.id()
        && let Some(slot) = cache_slot((root_id, id.clone()))
        && let Ok(mut guard) = slot.lock()
    {
        if let Some(prev) = guard.as_mut()
            && prev.ino == ino
            && prev.log_bytes + appended_line.len() as u64 == log_bytes
        {
            {
                use sha2::Digest as _;
                prev.prefix_hasher.update(appended_line);
            }
            prev.prefix_sha256 = finish_sha256(&prev.prefix_hasher);
            prev.log_bytes = log_bytes;
            prev.stat_key = stat_key.clone();
            *prev.counts.entry(stored.kind.clone()).or_insert(0) += 1;
            prev.hydrated_blob_bytes = prev.hydrated_blob_bytes.saturating_add(blobs::event_blob_bytes(stored));
            prev.log.events.push(stored.clone());
            prev.log.last_hash = new_last_hash.map(str::to_string);
        } else if log_bytes == appended_line.len() as u64 {
            let (prefix_hasher, prefix_sha256) = sha256_of(appended_line);
            let mut counts = std::collections::BTreeMap::new();
            counts.insert(stored.kind.clone(), 1);
            *guard = Some(CachedLog {
                ino,
                log_bytes,
                stat_key: stat_key.clone(),
                prefix_hasher,
                prefix_sha256,
                counts,
                hydrated_blob_bytes: blobs::event_blob_bytes(stored),
                log: Log {
                    instance: id.clone(),
                    events: vec![stored.clone()],
                    last_hash: new_last_hash.map(str::to_string),
                },
            });
        } else {
            // Uncached pre-existing file: invalidate slot so next reader populates via full verify.
            *guard = None;
        }
    }
    let ckpt = TailCheckpoint {
        version: SNAPSHOT_VERSION,
        instance: id.as_str().to_string(),
        ino,
        log_bytes,
        stat_key,
        seq: stored.seq,
        last_hash: new_last_hash.map(str::to_string),
    };
    if let Ok(bytes) = serde_json::to_vec(&ckpt) {
        let _ = dir.write_atomic(SNAPSHOT, &bytes);
    }
}

/// An instance's verified, blob-hydrated log, refusing a retired one.
pub(crate) fn load_log(root: &Dir, id: &InstanceId) -> Result<Log> {
    let mut log = read_log_raw_cached(root, id)?;
    blobs::hydrate_log(root, &mut log)?;
    Ok(log)
}

/// The file `name` in the root's folder `dir`, at most `limit` bytes (`what` names it when over),
/// read through the root's descriptor and never through a link; `None` when either is missing.
pub(crate) fn read_beside(
    root: &Dir,
    dir: &str,
    name: &str,
    limit: u64,
    what: &'static str,
) -> Result<Option<Vec<u8>>> {
    match root.dir(dir)? {
        Some(d) => d.read_as(name, limit, what),
        None => Ok(None),
    }
}

/// Writes `bytes` as `name` in the root's folder `dir` (made when missing, and the root synced
/// then), whole: written aside under a new name, synced, then renamed over it, all through
/// descriptors, never through a link.
pub(crate) fn write_beside(root: &Dir, dir: &str, name: &str, bytes: &[u8]) -> Result<()> {
    let made = !root.exists(dir)?;
    if made {
        root.mkdir(dir)?;
    }
    let d = root.dir(dir)?.ok_or_else(|| FlowError::LedgerDamaged { detail: format!("{dir}/ vanished") })?;
    let aside = format!(".{name}.{}", random_epoch()?);
    let mut file = d
        .file(&aside, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?
        .ok_or_else(|| FlowError::LedgerDamaged { detail: format!("{dir}/{aside} could not be made") })?;
    let written = file.write_all(bytes).and_then(|()| file.sync_data()).map_err(FlowError::io(d.path.join(&aside)));
    let moved = written.and_then(|()| d.rename(&aside, &d, name));
    if moved.is_err() {
        let _ = rustix::fs::unlinkat(&d.fd, aside.as_str(), rustix::fs::AtFlags::empty());
    }
    moved?;
    d.sync();
    // A folder made here is durable only once the root's entry for it is: synced as `append`
    // syncs `instances/` after it makes an instance's folder.
    if made {
        root.sync();
    }
    Ok(())
}

/// The live instances: the real directories under `instances/` with a valid id.
pub(crate) fn list_instances(root: &Dir) -> Result<Vec<InstanceId>> {
    Ok(instances(root)?.subdirs()?.into_iter().filter_map(|n| InstanceId::new(n).ok()).collect())
}

impl WriteGuard<'_> {
    pub(crate) fn root(&self) -> &Dir {
        &self.root
    }

    /// The epoch of the ledger this guard holds.
    pub(crate) fn epoch(&self) -> &str {
        &self.ledger.epoch
    }

    /// Brings the projection up to the logs. The cache needs a path (SQLite), so it is written
    /// only while the root's path still names the directory this guard holds; otherwise the
    /// write is skipped and reported. It is a cache: the log wins either way.
    pub(crate) fn sync_projection(&self) -> CacheWrite {
        projection::sync(&self.root, &self.ledger.layout, &self.ledger.epoch, self.ledger.root_id).into()
    }

    /// The live instances.
    pub fn instances(&self) -> Result<Vec<InstanceId>> {
        list_instances(&self.root)
    }

    /// An instance's verified log.
    pub fn log(&self, id: &InstanceId) -> Result<Log> {
        load_log(&self.root, id)
    }

    /// Appends `event` to instance `id` if its log is at `expected_seq` (0 creates the
    /// instance). This, under the lock, is the one concurrency rule: a caller that read the log,
    /// released the lock and came back is refused `stale_seq` if anything was appended meanwhile.
    pub fn append(&mut self, id: &InstanceId, expected_seq: u64, event: NewEvent) -> Result<Appended> {
        if !self.covers(id) {
            return Err(FlowError::Invalid {
                what: "lock_scope",
                value: id.to_string(),
                reason: "attempted to write an instance not covered by this lock guard",
            });
        }
        crate::ids::check_kind(&event.kind)?;
        log::shallow(&event.body)?;
        refuse_retired(&self.root, id)?;
        let instances = instances(&self.root)?;
        let dir = instances.dir(id.as_str())?;
        let (mut meta, existing_len, created) = match &dir {
            Some(dir) => {
                if let Some((len, _)) = dir.stat_size_ino(EVENTS) {
                    (read_log_tail_meta(&self.root, id)?, len, false)
                } else if expected_seq == 0 {
                    (
                        TailMeta {
                            seq: 0,
                            last_hash: None,
                            counts: std::collections::BTreeMap::new(),
                            hydrated_blob_bytes: 0,
                        },
                        0,
                        true,
                    )
                } else {
                    return Err(FlowError::UnknownInstance { instance: id.to_string() });
                }
            }
            None if expected_seq == 0 => (
                TailMeta { seq: 0, last_hash: None, counts: std::collections::BTreeMap::new(), hydrated_blob_bytes: 0 },
                0,
                true,
            ),
            None => return Err(FlowError::UnknownInstance { instance: id.to_string() }),
        };
        if expected_seq != meta.seq {
            return Err(FlowError::StaleSeq { instance: id.to_string(), expected: expected_seq, current: meta.seq });
        }
        // D13: Externalize outputs > 16 KiB when MAESTRO_BLOB_REFS=1.
        let mut disk_event = event.clone();
        let externalized = blobs::externalize_event(&self.root, &mut disk_event)?;
        let (stored, line) = log::next_line_with_blobs(meta.seq, meta.last_hash.as_deref(), &disk_event, externalized)?;
        log::fits(line.len() as u64, existing_len, meta.seq)?;
        let next_hydrated = meta.hydrated_blob_bytes.saturating_add(blobs::event_blob_bytes(&stored));
        if next_hydrated > blobs::MAX_HYDRATED_LOG_BYTES as u64 {
            return Err(FlowError::TooLarge {
                what: "hydrated log",
                size: next_hydrated,
                limit: blobs::MAX_HYDRATED_LOG_BYTES as u64,
            });
        }
        pause!("append_checked");
        // Verify lock integrity before mutating a newly created instance directory so replacing
        // `locks/<id>.lock` mid-hold can never let two writers split creation.
        if created
            && let Some(ilock) = self.instance_lock(id)
            && !lock::same_file(&ilock._file, &ilock.lock_path)?
        {
            return Err(FlowError::LockLost {
                lock: ilock.lock_path.clone(),
                detail: "the per-instance lock file was deleted or replaced before creation".into(),
            });
        }
        let dir = match dir {
            Some(dir) => dir,
            None => {
                // Only the instance's own directory is ever made here, inside the held root.
                instances.mkdir(id.as_str())?;
                if let Some(ilock) = self.instance_lock(id)
                    && let Ok(mut slot) = ilock.dir.lock()
                    && slot.is_none()
                    && let Some(locked_dir) = lock::lock_dir_exclusive(&instances, id.as_str(), Duration::ZERO)?
                {
                    *slot = Some(locked_dir);
                }
                instances.dir(id.as_str())?.ok_or_else(|| FlowError::UnknownInstance { instance: id.to_string() })?
            }
        };
        let open_flags = if created {
            OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE | OFlags::EXCL
        } else {
            OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE
        };
        let mut file =
            dir.file(EVENTS, open_flags)?.ok_or_else(|| FlowError::UnknownInstance { instance: id.to_string() })?;
        file.write_all(&line).and_then(|()| file.sync_data()).map_err(FlowError::io(dir.path.join(EVENTS)))?;
        if created {
            dir.sync();
            instances.sync();
        }
        let line_no_nl = &line[..line.len().saturating_sub(1)];
        let new_last_hash = log::line_hash(line_no_nl);
        meta.seq += 1;
        *meta.counts.entry(stored.kind.clone()).or_insert(0) += 1;
        meta.last_hash = Some(new_last_hash);
        // D10 + Round 6 #4: Refresh per-instance cache in O(|line|) in-place with ZERO Vec<Event> clone.
        write_snapshot_advisory(&self.root, &dir, id, &stored, meta.last_hash.as_deref(), &line);
        let summary = log::InstanceSummary {
            instance: id.to_string(),
            seq: meta.seq,
            last_hash: meta.last_hash,
            counts: meta.counts,
        };
        let cache = match self.scope {
            LockScope::Global => self.sync_projection(),
            LockScope::Instance { .. } | LockScope::Multi { .. } => projection::sync_one(
                &self.root,
                &self.ledger.layout,
                &self.ledger.epoch,
                self.ledger.root_id,
                id,
                summary,
            )
            .into(),
        };
        // Return the caller-facing hydrated event (if outputs were externalized, callers still see
        // the exact outputs they passed).
        let mut returned = stored;
        if disk_event.body != event.body {
            returned.body = event.body;
        }
        Ok(Appended { event: returned, cache })
    }

    /// Rebuilds the whole projection from the logs.
    pub fn rebuild_projection(&mut self) -> Result<()> {
        projection::rebuild(&self.root, &self.ledger.layout, &self.ledger.epoch, self.ledger.root_id)
    }
}

/// A reader's handle on one flows root. Reading never creates, writes or repairs anything.
#[derive(Debug, Clone)]
pub struct Reader {
    layout: Layout,
    options: Options,
}

impl Reader {
    pub fn new(root: &Path, options: Options) -> Result<Reader> {
        Ok(Reader { layout: Layout::new(root)?, options })
    }

    /// Acquires the shared maintenance barrier (`flows.lock` SHARED) then a shared per-instance
    /// `flock` on `locks/<id>.lock` (Wave 0 D9 + Finding #1). Falls back to shared global
    /// `flows.lock` if `locks/` has not been created yet on a read-only tree.
    pub fn read_instance(&self, id: &InstanceId) -> Result<ReadGuard> {
        let layout = &self.layout;
        let barrier = match open_lock(layout)? {
            Some(f) => f,
            None => return Err(FlowError::NoLedger { root: layout.root.clone() }),
        };
        lock::take(&barrier, Mode::Shared, self.options.lock_wait, &layout.lock)?;
        let (host, epoch, root) = match layout::inspect(layout)? {
            State::Live { host, epoch } => (host, epoch, Dir::open_root(&layout.root)?),
            State::Empty => return Err(FlowError::NoLedger { root: layout.root.clone() }),
        };
        if let Some(locks) = root.dir(LOCKS)?
            && let Some(file) = locks.file(&instance_lock_name(id), OFlags::RDONLY)?
        {
            lock::take(&file, Mode::Shared, self.options.lock_wait, &locks.path.join(instance_lock_name(id)))?;
            return Ok(ReadGuard { layout: layout.clone(), root, file, _barrier: Some(barrier), host, epoch });
        }
        Ok(ReadGuard { layout: layout.clone(), root, file: barrier, _barrier: None, host, epoch })
    }

    /// Takes the shared lock and checks there is a whole ledger to read. Reads need no more: a
    /// write in flight reads as a torn tail, never as a shorter log.
    pub fn lock(&self) -> Result<ReadGuard> {
        let layout = &self.layout;
        let file = match open_lock(layout)? {
            Some(f) => f,
            None => return Err(FlowError::NoLedger { root: layout.root.clone() }),
        };
        pause!("lock_opened");
        lock::take(&file, Mode::Shared, self.options.lock_wait, &layout.lock)?;
        let checked = (|| {
            if !lock::same_file(&file, &layout.lock)? {
                if !layout::exists(&layout.root)? {
                    return Err(FlowError::RootMoved { root: layout.root.clone() });
                }
                return Err(FlowError::LockLost {
                    lock: layout.lock.clone(),
                    detail: "the lock file was replaced while this reader opened it".into(),
                });
            }
            match layout::inspect(layout)? {
                State::Live { host, epoch } => Ok((host, epoch, Dir::open_root(&layout.root)?)),
                State::Empty => Err(FlowError::RootMoved { root: layout.root.clone() }),
            }
        })();
        // On a refusal `file` is dropped, and closing it releases the lock.
        let (host, epoch, root) = checked?;
        Ok(ReadGuard { layout: self.layout.clone(), root, file, _barrier: None, host, epoch })
    }
}

/// The shared lock on the ledger. Writers wait while any is held; dropping it releases it.
#[derive(Debug)]
pub struct ReadGuard {
    layout: Layout,
    root: Dir,
    file: File,
    #[allow(dead_code)]
    _barrier: Option<File>,
    host: String,
    epoch: String,
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// What the projection says of an instance, beside what its log says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheState {
    Agrees,
    /// The cache says otherwise; the log wins.
    Disagrees(Option<InstanceSummary>),
    /// No projection file.
    Missing,
    Unreadable(String),
}

/// An instance's summary, always derived from its log, and whether the cache agreed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub summary: InstanceSummary,
    pub cache: CacheState,
}

impl ReadGuard {
    /// The root this guard read, through its descriptor.
    pub(crate) fn root(&self) -> &Dir {
        &self.root
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub fn instances(&self) -> Result<Vec<InstanceId>> {
        list_instances(&self.root)
    }

    /// Returns candidate open (non-terminal, non-retired) instance IDs from `open_index.json` when
    /// fresh, optionally filtered by `owner_marker_sha256` (matching `same_owner` across session
    /// aliases); falls back to full `instances()` scan when `open_index.json` is missing, corrupt,
    /// or stale relative to `instances/` (Wave 0 D11).
    pub(crate) fn open_candidates(&self, owner_marker_sha256: Option<&str>) -> Result<Vec<InstanceId>> {
        if let Some(index) = open_index::read_fresh(&self.root) {
            let mut out = Vec::new();
            for (id_str, entry) in index.entries {
                if entry.terminal || entry.retired {
                    continue;
                }
                if let Some(want) = owner_marker_sha256
                    && let Some(ref got) = entry.owner_marker_sha256
                    && got != want
                {
                    continue;
                }
                if let Ok(id) = InstanceId::new(id_str) {
                    out.push(id);
                }
            }
            return Ok(out);
        }
        self.instances()
    }

    /// An instance's verified log. A torn tail is `torn_tail`: unread, never a shorter log.
    pub fn log(&self, id: &InstanceId) -> Result<Log> {
        load_log(&self.root, id)
    }

    /// Every row of the projection, read-only; `None` when there is no projection file. For tests.
    #[cfg(test)]
    pub(crate) fn projection_dump(&self) -> Result<Option<projection::ProjectionDump>> {
        projection::dump(&self.layout)
    }

    /// The instance's summary from its log, compared with the projection. The log wins.
    pub fn summary(&self, id: &InstanceId) -> Result<Summary> {
        let from_log = self.log(id)?.summary();
        let cache = match projection::read(&self.layout, id) {
            Ok(Some(Some(row))) if row.summary == from_log => CacheState::Agrees,
            Ok(Some(row)) => CacheState::Disagrees(row.map(|r| r.summary)),
            Ok(None) => CacheState::Missing,
            Err(e) => CacheState::Unreadable(e.to_string()),
        };
        Ok(Summary { summary: from_log, cache })
    }
}
