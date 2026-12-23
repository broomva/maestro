//! Read-only surface adapters for caller identity and the authenticated T3 effect bridge (`BRO-3268`).
//!
//! Resolves who is calling across [`Surface::Paseo`], [`Surface::T3`], and
//! [`Surface::Direct`]:
//! - [`paseo::PaseoRegistry`] ports `server/callers.ts` and `server/permissions.ts`
//!   from the Paseo plugin;
//! - [`t3::T3Registry`] verifies threads against T3's `statev2.sqlite` (or JSON snapshot)
//!   registry and discovers runtime transport/version metadata;
//! - [`DirectRegistry`] verifies bare processes against per-launch tokens issued at
//!   dispatch;
//! - [`SurfaceRegistry`] routes by surface, verifies node and short-lived tuple-bound
//!   [`BridgeCredential`] bindings with HMAC-SHA256, tracks persistent incarnation-bound
//!   session generations to refuse ID reuse, refuses cross-surface spoofing, and projects
//!   live permission prompts into [`Need`]s.

pub mod attribution;
pub mod paseo;
pub mod read;
pub mod t3;

pub use attribution::{
    Attributed, CODEX_THREAD_ID, IdentityMode, ProcStat, ProcessReader, STDIN_SESSION_ID, SystemProcesses,
    T3CODE_THREAD_ID, ThreadVar, ThreadVars, VarOutcome,
};
pub use maestro_core::session::{Attribution, Audit, IdentityFacts, ProcessFacts};
pub use maestro_core::session::{
    BridgeCredential, BridgeDiscovery, BridgeTransport, CallerClaim, Harness, IdentityRefusal,
    MAX_BRIDGE_CREDENTIAL_TTL_MS, NodeId, PeerCredentials, PermissionPrompt, RefusalReason, SessionError,
    SessionLiveness, SessionRef, SessionSnapshot, SessionUpdate, Surface, VerifiedSession, verified_identity,
};
pub use paseo::{
    PARENT_AGENT_LABEL, PaseoAgent, PaseoRegistry, PermissionLike, describe_permission, permission_request_id,
    resolve_real, within,
};
pub use t3::{LiveThreads, MAX_T3_ID, Resolution, T3Destination, T3PullRequest, T3Registry, T3Thread, is_safe_t3_id};

use maestro_core::SourceError;
use maestro_core::need::Need;
use paseo::{check_peer, is_safe_id, short_id};
use read::Read;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct GenerationEntry {
    generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incarnation: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct GenerationLedger {
    #[serde(default)]
    ledger_id: String,
    #[serde(default)]
    entries: HashMap<String, GenerationEntry>,
}

static SHARED_GENERATIONS: OnceLock<Mutex<HashMap<String, GenerationEntry>>> = OnceLock::new();
static HELD_LOCKS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn shared_generations() -> &'static Mutex<HashMap<String, GenerationEntry>> {
    SHARED_GENERATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn held_locks() -> &'static Mutex<HashSet<PathBuf>> {
    HELD_LOCKS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn set_lock_held(dir: &Path, on: bool) {
    if let Ok(mut set) = held_locks().lock() {
        if on {
            set.insert(dir.to_path_buf());
        } else {
            set.remove(dir);
        }
    }
}

fn is_lock_held_here(dir: &Path) -> bool {
    held_locks().lock().map(|s| s.contains(dir)).unwrap_or(false)
}

/// Current wall-clock timestamp in milliseconds since the Unix epoch.
pub fn current_time_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)).unwrap_or(0)
}

fn now_secs_f64() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if let Ok(mut f) = File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        return buf.iter().map(|b| format!("{b:02x}")).collect();
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fallback = format!("{}:{}:{seq}", std::process::id(), current_time_ms());
    hex_sha256(fallback.as_bytes())[..bytes * 2].to_string()
}

fn etime_seconds(etime: &str) -> Option<u64> {
    let etime = etime.trim();
    let (days, rest) = match etime.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, etime),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let num =
        |s: &str| (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u64>().ok()).flatten();
    let (h, m, s) = match parts.as_slice() {
        [m, s] => (0, num(m)?, num(s)?),
        [h, m, s] => (num(h)?, num(m)?, num(s)?),
        _ => return None,
    };
    Some(((days * 24 + h) * 60 + m) * 60 + s)
}

enum PsState {
    Unknown,
    Gone,
    Running(Option<i64>),
}

fn query_ps(pid: u32) -> PsState {
    if Path::new("/proc/self").exists() && !Path::new(&format!("/proc/{pid}")).exists() {
        return PsState::Gone;
    }
    let Ok(out) = Command::new("/bin/ps").args(["-o", "etime=", "-p", &pid.to_string()]).stdin(Stdio::null()).output()
    else {
        return PsState::Unknown;
    };
    if out.status.success() {
        if out.stdout.iter().all(u8::is_ascii_whitespace) {
            return PsState::Gone;
        }
        return PsState::Running(
            etime_seconds(&String::from_utf8_lossy(&out.stdout)).map(|e| (now_secs_f64() - e as f64).round() as i64),
        );
    }
    if out.status.code() == Some(1) && out.stdout.iter().all(u8::is_ascii_whitespace) && out.stderr.is_empty() {
        return PsState::Gone;
    }
    PsState::Unknown
}

/// Process start timestamp in whole seconds since Unix epoch for the current process.
pub fn own_process_started_secs() -> i64 {
    static OWN: OnceLock<i64> = OnceLock::new();
    if let Some(s) = OWN.get() {
        return *s;
    }
    match query_ps(std::process::id()) {
        PsState::Running(Some(s)) => *OWN.get_or_init(|| s),
        _ => {
            static FIRST: OnceLock<i64> = OnceLock::new();
            *FIRST.get_or_init(|| now_secs_f64().round() as i64)
        }
    }
}

fn parse_pid_file(text: &str) -> Option<(u32, Option<i64>)> {
    let mut words = text.split_whitespace();
    let pid: u32 = words.next()?.parse().ok().filter(|p| *p > 0)?;
    let start = words.next().and_then(|s| s.parse::<f64>().ok()).filter(|s| s.is_finite()).map(|s| s as i64);
    Some((pid, start))
}

fn holder_alive(pid_text: &str) -> bool {
    let Some((pid, start)) = parse_pid_file(pid_text) else {
        return false;
    };
    match (query_ps(pid), start) {
        (PsState::Gone, _) => false,
        (PsState::Running(Some(actual)), Some(s)) => (actual - s).abs() <= 2,
        _ => true,
    }
}

fn path_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(SystemTime::now().duration_since(modified).unwrap_or_default())
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

struct LockGuard {
    flock_file: File,
    dir: PathBuf,
    token: String,
}

impl LockGuard {
    fn still_ours(&self) -> bool {
        std::fs::read_to_string(self.dir.join("token")).is_ok_and(|t| t.trim() == self.token)
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        set_lock_held(&self.dir, false);
        if self.still_ours() {
            let _ = std::fs::remove_file(self.dir.join("token"));
            let _ = std::fs::remove_file(self.dir.join("pid"));
            let _ = std::fs::remove_dir_all(&self.dir);
        }
        let _ = self.flock_file.unlock();
    }
}

/// Whether `dir` is an abandoned lock directory whose holder is confirmed dead.
/// Missing or empty `pid` files are treated as still initializing until 2 seconds have elapsed,
/// so a concurrent contender can never reclaim a freshly created lock directory during initialization.
pub fn lock_dir_stale(dir: &Path, canonical_dir: &Path) -> Option<bool> {
    let age = path_age(dir)?;
    let pid_text = std::fs::read_to_string(dir.join("pid")).ok().filter(|s| !s.trim().is_empty());
    if let Some((pid, start)) = pid_text.as_deref().and_then(parse_pid_file)
        && pid == std::process::id()
        && start.is_some_and(|s| (s - own_process_started_secs()).abs() <= 2)
        && !is_lock_held_here(canonical_dir)
    {
        return Some(true);
    }
    match &pid_text {
        None => Some(age >= Duration::from_secs(2)),
        Some(text) => Some(!holder_alive(text)),
    }
}

fn reclaim_stale_lock(dir: &Path, surface: &Surface) -> Result<(), SessionError> {
    let reclaim_mutex = PathBuf::from(format!("{}.reclaim.d", dir.display()));
    if reclaim_mutex.exists() {
        let cleanup = if reclaim_mutex.is_dir() {
            std::fs::remove_dir_all(&reclaim_mutex)
        } else {
            std::fs::remove_file(&reclaim_mutex)
        };
        if let Err(e) = cleanup {
            return Err(SessionError::RegistryDisconnected {
                surface: surface.clone(),
                detail: format!("stale generation reclaim mutex {} could not be cleared: {e}", reclaim_mutex.display()),
            });
        }
    }
    let aside = PathBuf::from(format!("{}.stale-{}", dir.display(), random_hex(4)));
    std::fs::rename(dir, &aside).map_err(|e| SessionError::RegistryDisconnected {
        surface: surface.clone(),
        detail: format!("stale generation lock {} could not be moved aside: {e}", dir.display()),
    })?;
    if !lock_dir_stale(&aside, dir).unwrap_or(true) {
        let _ = std::fs::rename(&aside, dir);
        return Err(SessionError::RegistryDisconnected {
            surface: surface.clone(),
            detail: format!("generation lock {} became active during reclaim", dir.display()),
        });
    }
    let _ = std::fs::remove_file(aside.join("pid"));
    let _ = std::fs::remove_file(aside.join("token"));
    if let Err(e) = std::fs::remove_dir(&aside) {
        let _ = std::fs::rename(&aside, dir);
        return Err(SessionError::RegistryDisconnected {
            surface: surface.clone(),
            detail: format!("stale generation lock {} could not be removed: {e}", dir.display()),
        });
    }
    Ok(())
}

fn write_synced_file(target: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).open(target)?;
    f.write_all(content)?;
    f.sync_all()
}

fn acquire_generation_lock(path: &Path, surface: &Surface) -> Result<LockGuard, SessionError> {
    let flock_path = PathBuf::from(format!("{}.flock", path.display()));
    let flock_file =
        OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&flock_path).map_err(|e| {
            SessionError::RegistryDisconnected {
                surface: surface.clone(),
                detail: format!("generation lock {} could not be opened: {e}", flock_path.display()),
            }
        })?;

    let lock_dir = PathBuf::from(format!("{}.lock.d", path.display()));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if flock_file.try_lock().is_err() {
            if Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            return Err(SessionError::RegistryDisconnected {
                surface: surface.clone(),
                detail: format!("generation flock {} held by active writer past timeout", flock_path.display()),
            });
        }
        if lock_dir.exists() {
            if lock_dir_stale(&lock_dir, &lock_dir) == Some(true) {
                if let Err(err) = reclaim_stale_lock(&lock_dir, surface) {
                    let _ = flock_file.unlock();
                    return Err(err);
                }
            } else {
                let _ = flock_file.unlock();
                if Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                return Err(SessionError::RegistryDisconnected {
                    surface: surface.clone(),
                    detail: format!("generation lock {} held by active writer past timeout", lock_dir.display()),
                });
            }
        }

        // Populate `pid` and `token` inside a private staging directory BEFORE publishing `lock_dir`
        // via `rename`, so no contender can ever observe `lock_dir` with a missing or empty `pid` file.
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = PathBuf::from(format!("{}.stage.{}.{seq}", lock_dir.display(), std::process::id()));
        let token = random_hex(16);
        let pid_line = format!(
            "{} {}
",
            std::process::id(),
            own_process_started_secs()
        );
        let token_line = format!(
            "{token}
"
        );
        let staged = (|| -> std::io::Result<()> {
            std::fs::create_dir(&stage_dir)?;
            write_synced_file(&stage_dir.join("token"), token_line.as_bytes())?;
            write_synced_file(&stage_dir.join("pid"), pid_line.as_bytes())?;
            std::fs::rename(&stage_dir, &lock_dir)
        })();
        match staged {
            Ok(()) => {
                set_lock_held(&lock_dir, true);
                return Ok(LockGuard { flock_file, dir: lock_dir, token });
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty) => {
                let _ = std::fs::remove_dir_all(&stage_dir);
                let _ = flock_file.unlock();
                if Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                return Err(SessionError::RegistryDisconnected {
                    surface: surface.clone(),
                    detail: format!("generation lock {} could not be acquired before timeout: {e}", lock_dir.display()),
                });
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&stage_dir);
                let _ = flock_file.unlock();
                return Err(SessionError::RegistryDisconnected {
                    surface: surface.clone(),
                    detail: format!("generation lock {} could not be initialized: {e}", lock_dir.display()),
                });
            }
        }
    }
}

fn load_generations_ledger(
    path: &Path,
    surface: &Surface,
    require_existing: bool,
) -> Result<(GenerationLedger, bool), SessionError> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            if let Ok(ledger) = serde_json::from_str::<GenerationLedger>(&text)
                && !ledger.ledger_id.is_empty()
            {
                return Ok((ledger, false));
            }
            if let Ok(legacy_map) = serde_json::from_str::<HashMap<String, GenerationEntry>>(&text) {
                return Ok((GenerationLedger { ledger_id: random_hex(16), entries: legacy_map }, true));
            }
            Err(SessionError::RegistryDisconnected {
                surface: surface.clone(),
                detail: format!("generation ledger {} is corrupt", path.display()),
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if require_existing {
                return Err(SessionError::RegistryDisconnected {
                    surface: surface.clone(),
                    detail: format!("generation ledger {} is missing for presented credential", path.display()),
                });
            }
            Ok((GenerationLedger { ledger_id: random_hex(16), entries: HashMap::new() }, true))
        }
        Err(e) => Err(SessionError::RegistryDisconnected {
            surface: surface.clone(),
            detail: format!("generation ledger {} could not be read: {e}", path.display()),
        }),
    }
}

fn store_generations_ledger(
    path: &Path,
    surface: &Surface,
    lock: &LockGuard,
    ledger: &GenerationLedger,
) -> Result<(), SessionError> {
    if !lock.still_ours() {
        return Err(SessionError::RegistryDisconnected {
            surface: surface.clone(),
            detail: format!("generation lock {} was lost before commit", lock.dir.display()),
        });
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = PathBuf::from(format!("{}.tmp.{}.{seq}", path.display(), std::process::id()));
    let encoded = serde_json::to_vec(ledger).map_err(|e| SessionError::RegistryDisconnected {
        surface: surface.clone(),
        detail: format!("generation ledger serialize failed: {e}"),
    })?;
    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(&encoded)?;
        f.sync_all()?;
        drop(f);
        if !lock.still_ours() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "generation lock token changed before rename",
            ));
        }
        std::fs::rename(&tmp_path, path)
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(SessionError::RegistryDisconnected {
            surface: surface.clone(),
            detail: format!("generation ledger {} could not be persisted: {e}", path.display()),
        });
    }
    Ok(())
}

/// A registered [`Surface::Direct`] session and its per-launch token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectSession {
    pub id: String,
    pub cwd: String,
    #[serde(default, skip_serializing)]
    pub token: String,
    pub liveness: SessionLiveness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<Harness>,
    /// The direct session that launched this one, if any: its owner may name it as the attested
    /// performer of a node (BRO-3828).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The OS PID of the registered Direct worker process, used by the host adapter to attest its
    /// real OS process group ID (`worker_pgid`) for IR v10 quiescence verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Optional host-attested model name for tier inference (IR v11 P2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional explicit host-attested capability tier (`T0`..`T3`) overriding inference (IR v11 P2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_permissions: Vec<PermissionPrompt>,
}

impl fmt::Debug for DirectSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectSession")
            .field("id", &self.id)
            .field("cwd", &self.cwd)
            .field("token", &"<redacted>")
            .field("liveness", &self.liveness)
            .field("harness", &self.harness)
            .field("parent_id", &self.parent_id)
            .field("pid", &self.pid)
            .field("model", &self.model)
            .field("tier", &self.tier)
            .field("pending_permissions", &self.pending_permissions)
            .finish()
    }
}

/// Registry of per-launch tokens issued for [`Surface::Direct`] sessions.
#[derive(Debug, Default)]
pub struct DirectRegistry {
    sessions: Mutex<HashMap<String, DirectSession>>,
    file_path: Option<PathBuf>,
    expected_uid: Option<u32>,
}

impl DirectRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_file(path: impl Into<PathBuf>) -> Self {
        Self { file_path: Some(path.into()), ..Self::default() }
    }

    /// The registry file's sessions by the [`read`] rule: none when it is not there; an error, with
    /// why, when it does not read or parse.
    fn rows_in(path: &Path) -> Result<Vec<DirectSession>, String> {
        match read::read_text(path) {
            Read::Absent => Ok(Vec::new()),
            Read::Present(text) => serde_json::from_str::<Vec<DirectSession>>(&text)
                .map_err(|e| format!("the registry file does not parse: {e}")),
            Read::Unreadable(why) => Err(why),
        }
    }

    pub fn with_expected_uid(mut self, uid: u32) -> Self {
        self.expected_uid = Some(uid);
        self
    }

    /// Register or re-issue a Direct session; returns `true` when an existing session ID was replaced.
    pub fn register(&self, session: DirectSession) -> bool {
        let id = session.id.clone();
        let inc = format!("direct:{}:{}", session.cwd, hex_sha256(session.token.as_bytes()));
        let replaced = self.sessions.lock().unwrap().insert(id.clone(), session).is_some();
        let key = format!("direct:{id}");
        let mut map = shared_generations().lock().unwrap();
        let entry = map.entry(key).or_default();
        if replaced || (entry.incarnation.is_some() && entry.incarnation.as_deref() != Some(inc.as_str())) {
            entry.generation += 1;
        }
        entry.incarnation = Some(inc);
        replaced
    }

    pub fn find(&self, id: &str) -> Option<DirectSession> {
        self.lookup(id).ok().flatten()
    }

    /// A configured file is authoritative. Reads fail closed, and removing a row revokes it.
    fn lookup(&self, id: &str) -> Result<Option<DirectSession>, IdentityRefusal> {
        if !is_safe_id(id) {
            return Ok(None);
        }
        if let Some(path) = &self.file_path {
            let rows = Self::rows_in(path).map_err(|why| {
                IdentityRefusal::new(RefusalReason::RegistryDisconnected, format!("Direct registry: {why}."))
            })?;
            return Ok(rows.into_iter().find(|s| s.id == id));
        }
        Ok(self.sessions.lock().map(|s| s.get(id).cloned()).unwrap_or_default())
    }

    pub fn list_live_sessions(&self) -> Vec<DirectSession> {
        self.list_live_report().0
    }

    /// The live sessions, and what could not be read (BRO-3846): a configured registry file that
    /// is missing, does not read or does not parse is unread, never only the in-memory sessions
    /// shown as complete.
    pub fn list_live_report(&self) -> (Vec<DirectSession>, Vec<(String, String)>) {
        let mut unread = Vec::new();
        let sessions = if let Some(path) = &self.file_path {
            let rows = match read::is_file(path) {
                Read::Absent => Err(format!("the registry file {} is not there", path.display())),
                _ => Self::rows_in(path),
            };
            match rows {
                Ok(rows) => rows,
                Err(why) => {
                    unread.push((format!("direct registry {}", path.display()), why));
                    Vec::new()
                }
            }
        } else {
            self.sessions.lock().map(|s| s.values().cloned().collect()).unwrap_or_default()
        };
        let mut out: Vec<DirectSession> = sessions.into_iter().filter(|s| s.liveness.is_live()).collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        (out, unread)
    }

    /// The direct session `id` as the attested performer of a node `owner` drives (BRO-3828): a
    /// registered session, not closed, whose `parent_id` is the owner's id. Its token is not
    /// asked: the owner names it, and only the registry's record of it is trusted.
    pub fn performer(&self, owner: &VerifiedSession, id: &str) -> Result<VerifiedSession, IdentityRefusal> {
        self.performer_with_reader(owner, id, &SystemProcesses)
    }

    pub fn performer_with_reader(
        &self,
        owner: &VerifiedSession,
        id: &str,
        reader: &dyn ProcessReader,
    ) -> Result<VerifiedSession, IdentityRefusal> {
        let unverified = |detail: String| IdentityRefusal::new(RefusalReason::PerformerUnverified, detail);
        if owner.session().surface != Surface::Direct {
            return Err(unverified("only a direct owner names a direct performer".into()));
        }
        let Some(session) = self.lookup(id)? else {
            return Err(unverified(format!("no direct session has the id {id}")));
        };
        if session.liveness == SessionLiveness::Closed {
            return Err(unverified(format!("direct session {} is closed", short_id(id))));
        }
        // Wave 1 P2: Walk parent links up to MAX_PERFORMER_LINEAGE (3) hops; refuse depth > 3 or cycles.
        let mut lineage = Vec::new();
        let mut cur_parent = session.parent_id.clone();
        let mut seen = std::collections::BTreeSet::new();
        seen.insert(session.id.clone());
        let mut linked_to_owner = false;
        while let Some(pid) = cur_parent.take() {
            if lineage.len() >= maestro_core::session::MAX_PERFORMER_LINEAGE {
                return Err(unverified(format!(
                    "direct session {} exceeds max attested lineage depth ({})",
                    short_id(id),
                    maestro_core::session::MAX_PERFORMER_LINEAGE
                )));
            }
            if !seen.insert(pid.clone()) {
                return Err(unverified(format!("direct session {} has cyclic parent lineage", short_id(id))));
            }
            lineage.push(pid.clone());
            if pid == owner.session().id {
                linked_to_owner = true;
                break;
            }
            let Some(parent_session) = self.lookup(&pid)? else {
                break;
            };
            if parent_session.liveness == SessionLiveness::Closed {
                return Err(unverified(format!(
                    "direct session {} has closed intermediate ancestor {}",
                    short_id(id),
                    short_id(&pid)
                )));
            }
            cur_parent = parent_session.parent_id;
        }
        if !linked_to_owner {
            return Err(unverified(format!("direct session {} is not a child of the owner", short_id(id))));
        }
        let provider = session.harness.as_ref().map(|h| h.as_str().to_string());
        let tier = session.tier.clone().filter(|t| matches!(t.as_str(), "T0" | "T1" | "T2" | "T3")).or_else(|| {
            maestro_core::session::infer_tier(session.model.as_deref(), provider.as_deref(), session.harness.as_ref())
                .map(str::to_string)
        });
        let mut verified = VerifiedSession::new(
            SessionRef { surface: Surface::Direct, environment: None, id: session.id },
            session.cwd,
            session.harness,
            session.parent_id,
            Vec::new(),
        )
        .with_lineage(lineage);
        if let Some(p) = provider {
            verified = verified.with_provider(p);
        }
        if let Some(m) = session.model {
            verified = verified.with_model(m);
        }
        if let Some(t) = tier {
            verified = verified.with_tier(t);
        }
        if let Some(pgid) = session.pid.and_then(|pid| attribution::attest_worker_pgid(reader, pid)) {
            verified = verified.with_worker_pgid(pgid);
        }
        if let Some(cg) = session.pid.and_then(|pid| attribution::attest_worker_cgroup(reader, pid)) {
            verified = verified.with_worker_cgroup(cg);
        }
        Ok(verified)
    }

    pub fn verify(&self, claim: &CallerClaim) -> Result<VerifiedSession, IdentityRefusal> {
        self.verify_with_reader(claim, &SystemProcesses)
    }

    pub fn verify_with_reader(
        &self,
        claim: &CallerClaim,
        reader: &dyn ProcessReader,
    ) -> Result<VerifiedSession, IdentityRefusal> {
        if claim.surface != Surface::Direct {
            return Err(IdentityRefusal::new(
                RefusalReason::CrossSurface,
                format!("Surface `{}` cannot be verified by the Direct registry.", claim.surface.as_str()),
            ));
        }
        check_peer(self.expected_uid, claim.peer)?;
        let Some(id) = claim.session_id.as_deref().filter(|s| !s.is_empty()) else {
            return Err(IdentityRefusal::new(
                RefusalReason::MissingSessionId,
                "Direct session claim carried no session id.",
            ));
        };
        let Some(cwd) = claim.cwd.as_deref().filter(|s| !s.is_empty()) else {
            return Err(IdentityRefusal::new(RefusalReason::MissingCwd, "Direct session claim carried no folder."));
        };
        if !Path::new(cwd).is_absolute() {
            return Err(IdentityRefusal::new(
                RefusalReason::RelativeCwd,
                format!("The shell's folder must be an absolute path, not {cwd}."),
            ));
        }
        let session = match (self.lookup(id)?, claim.token.as_deref().filter(|t| !t.is_empty())) {
            (Some(s), Some(t))
                if !s.token.is_empty() && Sha256::digest(t.as_bytes()) == Sha256::digest(s.token.as_bytes()) =>
            {
                s
            }
            _ => {
                return Err(IdentityRefusal::new(
                    RefusalReason::InvalidToken,
                    "Direct session id or launch token is invalid.",
                ));
            }
        };
        if !session.liveness.is_live() {
            let short = short_id(id);
            return Err(IdentityRefusal::new(
                RefusalReason::NotLive,
                format!("Session {short} is {}, not live.", session.liveness.as_str()),
            ));
        }
        if !within(Path::new(cwd), Path::new(&session.cwd)) {
            let short = short_id(id);
            return Err(IdentityRefusal::new(
                RefusalReason::OutsideCwd,
                format!(
                    "This shell is in {cwd}, but session {short} runs in {}. Run maestro from inside that folder.",
                    session.cwd
                ),
            ));
        }
        let incarnation = format!("direct:{}:{}", session.cwd, hex_sha256(session.token.as_bytes()));
        let owner_marker = format!("direct-owner:{}", hex_sha256(session.token.as_bytes()));
        let provider = session.harness.as_ref().map(|h| h.as_str().to_string());
        let tier = session.tier.clone().filter(|t| matches!(t.as_str(), "T0" | "T1" | "T2" | "T3")).or_else(|| {
            maestro_core::session::infer_tier(session.model.as_deref(), provider.as_deref(), session.harness.as_ref())
                .map(str::to_string)
        });
        let mut verified = VerifiedSession::new(
            SessionRef { surface: Surface::Direct, environment: None, id: session.id },
            session.cwd,
            session.harness,
            None,
            session.pending_permissions,
        )
        .with_incarnation(incarnation)
        .with_owner_marker(owner_marker);
        if let Some(p) = provider {
            verified = verified.with_provider(p);
        }
        if let Some(m) = session.model {
            verified = verified.with_model(m);
        }
        if let Some(t) = tier {
            verified = verified.with_tier(t);
        }
        if let Some(pgid) = session.pid.and_then(|pid| attribution::attest_worker_pgid(reader, pid)) {
            verified = verified.with_worker_pgid(pgid);
        }
        if let Some(cg) = session.pid.and_then(|pid| attribution::attest_worker_cgroup(reader, pid)) {
            verified = verified.with_worker_cgroup(cg);
        }
        Ok(verified)
    }
}

/// Combined read-only surface registry across Paseo, T3, and Direct.
#[derive(Debug, Default)]
pub struct SurfaceRegistry {
    pub paseo: Option<PaseoRegistry>,
    pub t3: Option<T3Registry>,
    pub direct: Option<DirectRegistry>,
    expected_node: Option<NodeId>,
    bridge_secret: Option<Vec<u8>>,
    generations_file: Option<PathBuf>,
    generations: Mutex<GenerationLedger>,
    /// `MAESTRO_IDENTITY` (BRO-3846).
    mode: IdentityMode,
    /// The claiming process's thread variables, captured once at start (BRO-3846).
    thread_vars: ThreadVars,
    /// The T3 root was found (`T3CODE_HOME` or `~/.t3`) rather than configured (`MAESTRO_T3_HOME`):
    /// a claimless agent request is then unverified, as it was before the root was found.
    t3_found: bool,
    /// Where the audit facts are read from; `None` is the running system.
    processes: Option<Arc<dyn ProcessReader>>,
}

impl SurfaceRegistry {
    /// The session `performer` names, as the attested performer of a node `owner` drives
    /// (BRO-3828): on the owner's surface and this host, and the owner's child in its registry
    /// (`T3Registry::performer`, `DirectRegistry::performer`). Anything else is refused
    /// `performer_unverified`, so a reviewer's provider is never taken from its own word.
    pub fn performer(
        &self,
        owner: &VerifiedSession,
        performer: &SessionRef,
    ) -> Result<VerifiedSession, IdentityRefusal> {
        let unverified = |detail: &str| IdentityRefusal::new(RefusalReason::PerformerUnverified, detail.to_string());
        if performer.surface != owner.session().surface {
            return Err(unverified("the performer is not on the owner's surface"));
        }
        let resolved = match performer.surface {
            Surface::T3 => {
                self.t3.as_ref().ok_or_else(|| unverified("no T3 registry"))?.performer(owner, &performer.id)?
            }
            Surface::Direct => {
                let reader: &dyn ProcessReader = self.processes.as_deref().unwrap_or(&SystemProcesses);
                self.direct.as_ref().ok_or_else(|| unverified("no direct registry"))?.performer_with_reader(
                    owner,
                    &performer.id,
                    reader,
                )?
            }
            _ => return Err(unverified("only a T3 or direct session is named as a performer")),
        };
        let host = owner.session().environment.as_deref();
        if performer.canonical(host) != resolved.session().canonical(host) {
            return Err(unverified("the performer is not a session on this host"));
        }
        Ok(resolved)
    }

    pub fn new(paseo: Option<PaseoRegistry>, t3: Option<T3Registry>, direct: Option<DirectRegistry>) -> Self {
        Self {
            paseo,
            t3,
            direct,
            generations: Mutex::new(GenerationLedger {
                ledger_id: "in-memory-default".to_string(),
                entries: HashMap::new(),
            }),
            ..Self::default()
        }
    }

    /// The T3 registry root (BRO-3846): `MAESTRO_T3_HOME`, then `T3CODE_HOME` (which T3 sets), then
    /// `~/.t3` when a registry is there. The flag says whether it was found rather than configured.
    ///
    /// An explicit `MAESTRO_T3_HOME` or `T3CODE_HOME` is configured: a registry missing there is
    /// unread. The `~/.t3` fallback is found only when a registry database or snapshot is under it,
    /// by T3's own `locate` and the [`read`] rule: one there is found; one whose probe does not read
    /// (an inaccessible home, an unreadable folder) is found but unreadable, which every reader then
    /// reports; none there (a `~/.t3` of client config, logs or worktrees only) is no registry, and
    /// the owner's views stay complete.
    pub fn t3_root_from(
        maestro_t3_home: Option<&str>,
        t3code_home: Option<&str>,
        home: Option<&Path>,
    ) -> Option<(PathBuf, bool)> {
        if let Some(p) = maestro_t3_home.filter(|s| !s.is_empty()) {
            return Some((PathBuf::from(p), false));
        }
        if let Some(p) = t3code_home.filter(|s| !s.is_empty()) {
            return Some((PathBuf::from(p), true));
        }
        let t3 = home?.join(".t3");
        match T3Registry::new(&t3).locate() {
            Read::Present(_) | Read::Unreadable(_) => Some((t3, true)),
            Read::Absent => None,
        }
    }

    /// Construct a `SurfaceRegistry` from environment variables (`MAESTRO_PASEO_AGENTS_DIR`,
    /// `MAESTRO_T3_HOME` or `T3CODE_HOME` or `~/.t3`, `MAESTRO_DIRECT_REGISTRY`,
    /// `MAESTRO_GENERATIONS_FILE`, `MAESTRO_NODE`, `MAESTRO_BRIDGE_SECRET`, `MAESTRO_IDENTITY`), and
    /// the claiming process's thread variables (`T3CODE_THREAD_ID`, `CODEX_THREAD_ID`).
    pub fn from_env() -> Self {
        let paseo = std::env::var("MAESTRO_PASEO_AGENTS_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|p| PaseoRegistry::new(PathBuf::from(p)));
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let root = Self::t3_root_from(
            std::env::var("MAESTRO_T3_HOME").ok().as_deref(),
            std::env::var("T3CODE_HOME").ok().as_deref(),
            home.as_deref(),
        );
        let t3_found = root.as_ref().is_some_and(|(_, found)| *found);
        let t3 = root.map(|(p, _)| T3Registry::new(p));
        let direct =
            std::env::var("MAESTRO_DIRECT_REGISTRY").ok().filter(|s| !s.is_empty()).map(DirectRegistry::from_file);
        let mut reg = Self::new(paseo, t3, direct)
            .with_identity_mode(IdentityMode::parse(std::env::var("MAESTRO_IDENTITY").ok().as_deref()))
            .with_thread_vars(ThreadVars::from_env());
        reg.t3_found = t3_found;
        if let Ok(gen_file) = std::env::var("MAESTRO_GENERATIONS_FILE")
            && !gen_file.is_empty()
        {
            reg = reg.with_generations_file(PathBuf::from(gen_file));
        }
        if let Ok(node_raw) = std::env::var("MAESTRO_NODE")
            && let Ok(node) = node_raw.trim().parse::<NodeId>()
        {
            reg = reg.with_expected_node(node);
        }
        if let Ok(secret) = std::env::var("MAESTRO_BRIDGE_SECRET")
            && !secret.is_empty()
        {
            reg = reg.with_bridge_secret(secret.into_bytes());
        }
        reg
    }

    pub fn with_identity_mode(mut self, mode: IdentityMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn identity_mode(&self) -> IdentityMode {
        self.mode
    }

    /// The claiming process's thread variables, as captured (tests pass their own).
    pub fn with_thread_vars(mut self, vars: ThreadVars) -> Self {
        self.thread_vars = vars;
        self
    }

    pub fn thread_vars(&self) -> &ThreadVars {
        &self.thread_vars
    }

    /// Mark the T3 root as found (`T3CODE_HOME`, `~/.t3`) rather than configured.
    pub fn with_t3_found(mut self, found: bool) -> Self {
        self.t3_found = found;
        self
    }

    /// Where the audit facts are read from (tests inject a reader).
    pub fn with_process_reader(mut self, reader: Arc<dyn ProcessReader>) -> Self {
        self.processes = Some(reader);
        self
    }

    /// Whether `surface` has a registry here that was configured, not merely found: a claimless
    /// agent request from a surface with none is unverified, never refused (BRO-3846 keeps that
    /// for the T3 root it now finds through `T3CODE_HOME` or `~/.t3`).
    pub fn has_configured_surface(&self, surface: &Surface) -> bool {
        self.has_surface(surface) && !(surface == &Surface::T3 && self.t3_found)
    }

    /// This host's T3 environment id, the canonical form of a `local` or `-` T3 session.
    pub fn t3_environment(&self) -> Option<String> {
        self.t3.as_ref().and_then(T3Registry::environment_id)
    }

    /// This host's T3 registry, if one was configured or discovered.
    pub fn t3(&self) -> Option<&T3Registry> {
        self.t3.as_ref()
    }

    /// Resolve a T3 session destination against this host's T3 registry (BRO-4229).
    pub fn resolve_t3_destination(&self, session: &SessionRef) -> T3Destination {
        if session.surface != Surface::T3 {
            return T3Destination::Unresolved { reason: format!("{session} is not a T3 session") };
        }
        if !t3::is_safe_t3_id(&session.id) {
            return T3Destination::Unresolved { reason: format!("{} is not a T3 thread id", short_id(&session.id)) };
        }
        match &self.t3 {
            Some(t3) => t3.resolve_destination(session),
            None => T3Destination::Unavailable { reason: "no T3 registry is found on this host".into() },
        }
    }

    /// What each of `vars` resolves to in T3's registry (BRO-3846). With no T3 registry here, each
    /// is unreadable, never absent.
    pub fn resolve_each(&self, vars: &ThreadVars) -> Vec<(ThreadVar, VarOutcome)> {
        let environment = self.t3_environment();
        vars.iter()
            .map(|v| {
                let outcome = match &self.t3 {
                    None => VarOutcome::Unreadable("no T3 registry is found on this host".to_string()),
                    Some(t3) => match t3.resolve(&v.value, v.native) {
                        Ok(Resolution::Thread(t)) => VarOutcome::Thread {
                            id: t.id,
                            environment: t.environment_id.or_else(|| environment.clone()),
                        },
                        Ok(Resolution::Unresolved(why)) => VarOutcome::Unresolved(why),
                        Ok(Resolution::Unnamed(why)) => VarOutcome::Unnamed(why),
                        Err(r) => VarOutcome::Unreadable(r.message),
                    },
                };
                (v.clone(), outcome)
            })
            .collect()
    }

    /// The captured variables, resolved and combined by the spec's precedence.
    pub fn attribution(&self) -> Attributed {
        attribution::combine(&self.resolve_each(&self.thread_vars))
    }

    /// The audit facts for a write accepted under `mode` (`t3-attributed`, `bridge-credential`,
    /// `direct-token`), about this process: the claiming process.
    pub fn audit(&self, mode: &str, attribution: Option<&Attribution>) -> Audit {
        let system = SystemProcesses;
        let reader: &dyn ProcessReader = match &self.processes {
            Some(r) => r.as_ref(),
            None => &system,
        };
        Audit {
            identity: IdentityFacts {
                mode: mode.to_string(),
                variable: attribution.map(|a| a.variable.clone()),
                thread: attribution.map(|a| a.thread.clone()),
            },
            process: attribution::process_facts(reader, std::process::id(), self.thread_vars.names()),
        }
    }

    pub fn with_expected_node(mut self, node: NodeId) -> Self {
        if let Some(t3) = self.t3.take() {
            self.t3 = Some(t3.with_expected_node(node.clone()));
        }
        self.expected_node = Some(node);
        self
    }

    pub fn with_bridge_secret(mut self, secret: impl Into<Vec<u8>>) -> Self {
        let bytes = secret.into();
        self.bridge_secret = (!bytes.is_empty()).then_some(bytes);
        self
    }

    pub fn has_bridge_secret(&self) -> bool {
        self.bridge_secret.is_some()
    }

    pub fn with_generations_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.generations_file = Some(path.into());
        self
    }

    pub fn has_surface(&self, surface: &Surface) -> bool {
        match surface {
            Surface::Paseo => self.paseo.is_some(),
            Surface::T3 => self.t3.is_some(),
            Surface::Direct => self.direct.is_some(),
            Surface::Other(_) => false,
        }
    }

    /// Synchronize and return `(ledger_id, generation)` for `(surface, session_id)` and its
    /// observed `incarnation`. Fails closed (`RegistryDisconnected`) if `generations_file` is
    /// configured and unreadable, corrupt, missing when `require_existing` is true, or unwritable.
    fn sync_generation(
        &self,
        surface: &Surface,
        session_id: &str,
        incarnation: Option<&str>,
        require_existing: bool,
    ) -> Result<(String, u64), SessionError> {
        let key = format!("{}:{session_id}", surface.as_str());
        if let Some(path) = &self.generations_file {
            let lock = acquire_generation_lock(path, surface)?;
            let (mut ledger, created_or_migrated) = load_generations_ledger(path, surface, require_existing)?;
            let mut dirty = created_or_migrated;
            let entry = ledger.entries.entry(key.clone()).or_insert_with(|| {
                dirty = true;
                GenerationEntry::default()
            });
            if let Some(inc) = incarnation {
                match entry.incarnation.as_deref() {
                    Some(prev) if prev != inc => {
                        entry.generation += 1;
                        entry.incarnation = Some(inc.to_string());
                        dirty = true;
                    }
                    None => {
                        entry.incarnation = Some(inc.to_string());
                        dirty = true;
                    }
                    _ => {}
                }
            }
            let gen_val = entry.generation;
            let cloned_entry = entry.clone();
            let ledger_id = ledger.ledger_id.clone();
            if dirty {
                store_generations_ledger(path, surface, &lock, &ledger)?;
            }
            let mut local = self.generations.lock().unwrap();
            local.ledger_id = ledger_id.clone();
            local.entries.insert(key.clone(), cloned_entry.clone());
            shared_generations().lock().unwrap().insert(key, cloned_entry);
            return Ok((ledger_id, gen_val));
        }

        let mut local = self.generations.lock().unwrap();
        if local.ledger_id.is_empty() {
            local.ledger_id = "in-memory-default".to_string();
        }
        let ledger_id = local.ledger_id.clone();
        let entry = local.entries.entry(key).or_default();
        if let Some(inc) = incarnation {
            match entry.incarnation.as_deref() {
                Some(prev) if prev != inc => {
                    entry.generation += 1;
                    entry.incarnation = Some(inc.to_string());
                }
                None => {
                    entry.incarnation = Some(inc.to_string());
                }
                _ => {}
            }
        }
        Ok((ledger_id, entry.generation))
    }

    /// Current generation counter for `(surface, session_id)`.
    pub fn generation_of(&self, surface: &Surface, session_id: &str) -> u64 {
        let key = format!("{}:{session_id}", surface.as_str());
        if let Some(path) = &self.generations_file
            && let Ok((ledger, _)) = load_generations_ledger(path, surface, false)
            && let Some(entry) = ledger.entries.get(&key)
        {
            return entry.generation;
        }
        self.generations.lock().unwrap().entries.get(&key).map(|e| e.generation).unwrap_or(0)
    }

    /// Fallible explicit generation bump that fails closed if `generations_file` cannot be read or written.
    pub fn try_bump_generation(&self, surface: &Surface, session_id: &str) -> Result<u64, SessionError> {
        let key = format!("{}:{session_id}", surface.as_str());
        if let Some(path) = &self.generations_file {
            let lock = acquire_generation_lock(path, surface)?;
            let (mut ledger, _) = load_generations_ledger(path, surface, false)?;
            let entry = ledger.entries.entry(key.clone()).or_default();
            entry.generation += 1;
            let next = entry.generation;
            let cloned = entry.clone();
            store_generations_ledger(path, surface, &lock, &ledger)?;
            let mut local = self.generations.lock().unwrap();
            local.ledger_id = ledger.ledger_id;
            local.entries.insert(key.clone(), cloned.clone());
            shared_generations().lock().unwrap().insert(key, cloned);
            return Ok(next);
        }
        let mut local = self.generations.lock().unwrap();
        let entry = local.entries.entry(key.clone()).or_default();
        entry.generation += 1;
        let next = entry.generation;
        shared_generations().lock().unwrap().insert(key, entry.clone());
        Ok(next)
    }

    /// Increment the generation counter when a session ID is re-issued or restarted,
    /// invalidating any earlier [`BridgeCredential`] for that ID.
    pub fn bump_generation(&self, surface: &Surface, session_id: &str) -> u64 {
        self.try_bump_generation(surface, session_id).unwrap_or_else(|_| {
            let key = format!("{}:{session_id}", surface.as_str());
            let mut local = self.generations.lock().unwrap();
            let entry = local.entries.entry(key).or_default();
            entry.generation += 1;
            entry.generation
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn sign_tuple(
        secret: &[u8],
        ledger_id: &str,
        incarnation: &str,
        session: &SessionRef,
        node: &NodeId,
        cwd: &str,
        issued_at_ms: i64,
        expires_at_ms: i64,
        generation: u64,
    ) -> String {
        let mut msg = Vec::new();
        msg.extend_from_slice(ledger_id.as_bytes());
        msg.push(0);
        msg.extend_from_slice(incarnation.as_bytes());
        msg.push(0);
        msg.extend_from_slice(session.to_string().as_bytes());
        msg.push(0);
        msg.extend_from_slice(node.as_str().as_bytes());
        msg.push(0);
        msg.extend_from_slice(cwd.as_bytes());
        msg.push(0);
        msg.extend_from_slice(&issued_at_ms.to_be_bytes());
        msg.extend_from_slice(&expires_at_ms.to_be_bytes());
        msg.extend_from_slice(&generation.to_be_bytes());
        let mac = hmac_sha256(secret, &msg);
        let mut hex = String::with_capacity(64);
        for b in mac {
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    /// Issue a short-lived tuple-bound [`BridgeCredential`] for a verified session.
    pub fn issue_bridge_credential(
        &self,
        verified: &VerifiedSession,
        node: NodeId,
        issued_at_ms: i64,
        expires_at_ms: i64,
    ) -> Result<BridgeCredential, SessionError> {
        let Some(secret) = self.bridge_secret.as_deref() else {
            return Err(SessionError::Refused(IdentityRefusal::new(
                RefusalReason::InvalidToken,
                "Bridge secret is not configured on this host.",
            )));
        };
        let Some(incarnation) = verified.incarnation() else {
            return Err(SessionError::Refused(IdentityRefusal::new(
                RefusalReason::InvalidToken,
                "Session record lacks an authoritative incarnation marker.",
            )));
        };
        let Some(ttl) = expires_at_ms.checked_sub(issued_at_ms) else {
            return Err(SessionError::StaleCredential {
                session_id: verified.agent_id().to_string(),
                reason: "timestamp subtraction overflowed".to_string(),
            });
        };
        if ttl <= 0 || ttl > MAX_BRIDGE_CREDENTIAL_TTL_MS {
            return Err(SessionError::StaleCredential {
                session_id: verified.agent_id().to_string(),
                reason: "credential lifetime must be > 0 and at most 1 hour".to_string(),
            });
        }
        if let Some(want_node) = &self.expected_node
            && want_node != &node
        {
            return Err(SessionError::WrongNode { expected: want_node.clone(), actual: node });
        }
        let (ledger_id, generation) =
            self.sync_generation(&verified.session().surface, verified.agent_id(), Some(incarnation), false)?;
        let signature = Self::sign_tuple(
            secret,
            &ledger_id,
            incarnation,
            verified.session(),
            &node,
            verified.cwd(),
            issued_at_ms,
            expires_at_ms,
            generation,
        );
        Ok(BridgeCredential {
            session: verified.session().clone(),
            node,
            cwd: verified.cwd().to_string(),
            issued_at_ms,
            expires_at_ms,
            generation,
            signature,
        })
    }

    /// Verify a caller claim, returning a typed [`SessionError`] on failure.
    pub fn verify_session(&self, claim: &CallerClaim, now_ms: Option<i64>) -> Result<VerifiedSession, SessionError> {
        if let (Some(want_node), Some(actual_node)) = (&self.expected_node, &claim.node)
            && want_node != actual_node
        {
            return Err(SessionError::WrongNode { expected: want_node.clone(), actual: actual_node.clone() });
        }
        // The one exception (BRO-3846): an unsigned T3 claim the caller check attributed from the
        // claiming process's own thread variable. `attribution` is never read from arguments.
        let attributed = claim.surface == Surface::T3 && claim.attribution.is_some();
        if self.bridge_secret.is_some()
            && claim.surface != Surface::Direct
            && claim.credential.is_none()
            && claim.peer.is_none()
            && !attributed
        {
            return Err(SessionError::Refused(IdentityRefusal::new(
                RefusalReason::InvalidToken,
                "Unsigned session claim refused: a signed bridge credential or transport peer is required.",
            )));
        }
        if let Some(cred) = &claim.credential {
            if self.bridge_secret.is_none() {
                return Err(SessionError::Refused(IdentityRefusal::new(
                    RefusalReason::InvalidToken,
                    "Bridge secret is not configured on this host.",
                )));
            }
            if cred.session.surface != claim.surface {
                return Err(SessionError::Refused(IdentityRefusal::new(
                    RefusalReason::CrossSurface,
                    format!(
                        "Bridge credential for surface `{}` cannot authenticate `{}`.",
                        cred.session.surface.as_str(),
                        claim.surface.as_str()
                    ),
                )));
            }
            if claim.session_id.as_deref() != Some(cred.session.id.as_str()) {
                return Err(SessionError::Refused(IdentityRefusal::new(
                    RefusalReason::InvalidToken,
                    "Bridge credential session id does not match claim.",
                )));
            }
            if let Some(want_node) = &self.expected_node
                && &cred.node != want_node
            {
                return Err(SessionError::WrongNode { expected: want_node.clone(), actual: cred.node.clone() });
            }
            if let Some(claim_node) = &claim.node
                && &cred.node != claim_node
            {
                return Err(SessionError::WrongNode { expected: cred.node.clone(), actual: claim_node.clone() });
            }
            let Some(ttl) = cred.expires_at_ms.checked_sub(cred.issued_at_ms) else {
                return Err(SessionError::StaleCredential {
                    session_id: cred.session.id.clone(),
                    reason: "timestamp overflow".to_string(),
                });
            };
            if ttl <= 0 || ttl > MAX_BRIDGE_CREDENTIAL_TTL_MS {
                return Err(SessionError::StaleCredential {
                    session_id: cred.session.id.clone(),
                    reason: "lifetime outside 1..=3600000 ms".to_string(),
                });
            }
            let effective_now_ms = now_ms.unwrap_or_else(current_time_ms);
            if effective_now_ms < cred.issued_at_ms || effective_now_ms >= cred.expires_at_ms {
                return Err(SessionError::StaleCredential {
                    session_id: cred.session.id.clone(),
                    reason: format!("now={effective_now_ms} outside [{}, {})", cred.issued_at_ms, cred.expires_at_ms),
                });
            }
        }

        let verified = self.verify_surface(claim)?;
        let Some(incarnation) = verified.incarnation() else {
            return Err(SessionError::Refused(IdentityRefusal::new(
                RefusalReason::InvalidToken,
                "Session record lacks an authoritative incarnation marker.",
            )));
        };
        let (ledger_id, current_gen) =
            self.sync_generation(&claim.surface, verified.agent_id(), Some(incarnation), claim.credential.is_some())?;
        if let Some(cred) = &claim.credential {
            if cred.generation != current_gen {
                return Err(SessionError::IdReused {
                    session_id: cred.session.id.clone(),
                    expected_generation: current_gen,
                    presented_generation: cred.generation,
                });
            }
            let secret = self.bridge_secret.as_deref().unwrap();
            let expected_sig = Self::sign_tuple(
                secret,
                &ledger_id,
                incarnation,
                &cred.session,
                &cred.node,
                &cred.cwd,
                cred.issued_at_ms,
                cred.expires_at_ms,
                cred.generation,
            );
            if Sha256::digest(cred.signature.as_bytes()) != Sha256::digest(expected_sig.as_bytes()) {
                return Err(SessionError::Refused(IdentityRefusal::new(
                    RefusalReason::InvalidToken,
                    "Bridge credential signature is invalid.",
                )));
            }
            if !within(Path::new(&cred.cwd), Path::new(verified.cwd())) {
                return Err(SessionError::Refused(IdentityRefusal::new(
                    RefusalReason::OutsideCwd,
                    "Bridge credential folder does not match registered session folder.",
                )));
            }
        }
        if let Some(presented_gen) = claim.generation
            && presented_gen != current_gen
        {
            return Err(SessionError::IdReused {
                session_id: verified.agent_id().to_string(),
                expected_generation: current_gen,
                presented_generation: presented_gen,
            });
        }
        let node = claim
            .credential
            .as_ref()
            .map(|c| c.node.clone())
            .or_else(|| claim.node.clone())
            .or_else(|| self.expected_node.clone());
        let mut verified = verified.with_node_and_generation(node, current_gen);
        let reader: &dyn ProcessReader = self.processes.as_deref().unwrap_or(&SystemProcesses);
        if verified.worker_pgid().is_none() {
            let attested_pgid =
                claim.peer.and_then(|peer| attribution::attest_worker_pgid(reader, peer.pid)).or_else(|| {
                    (claim.surface == Surface::T3 && claim.attribution.is_some())
                        .then(|| attribution::attest_caller_worker_pgid(reader, std::process::id()))
                        .flatten()
                });
            if let Some(pgid) = attested_pgid {
                verified = verified.with_worker_pgid(pgid);
            }
        }
        if verified.worker_cgroup().is_none() {
            let attested_cg =
                claim.peer.and_then(|peer| attribution::attest_worker_cgroup(reader, peer.pid)).or_else(|| {
                    (claim.surface == Surface::T3 && claim.attribution.is_some())
                        .then(|| attribution::attest_worker_cgroup(reader, std::process::id()))
                        .flatten()
                });
            if let Some(cg) = attested_cg {
                verified = verified.with_worker_cgroup(cg);
            }
        }
        Ok(verified)
    }

    fn verify_surface(&self, claim: &CallerClaim) -> Result<VerifiedSession, SessionError> {
        let reader: &dyn ProcessReader = self.processes.as_deref().unwrap_or(&SystemProcesses);
        match &claim.surface {
            Surface::Paseo => {
                if let Some(id) = claim.session_id.as_deref().filter(|s| !s.is_empty()) {
                    let in_t3 = id.starts_with("mcp:") || self.t3.as_ref().is_some_and(|t3| t3.find(id).is_some());
                    let in_paseo = self.paseo.as_ref().is_some_and(|p| p.find(id).is_some());
                    if in_t3 && !in_paseo {
                        return Err(IdentityRefusal::new(
                            RefusalReason::CrossSurface,
                            format!("No Paseo session has the id {id}: {id} is a T3 thread, not a Paseo session."),
                        )
                        .into());
                    }
                }
                let Some(paseo) = &self.paseo else {
                    return Err(SessionError::RegistryDisconnected {
                        surface: Surface::Paseo,
                        detail: "Paseo registry is not configured on this host".to_string(),
                    });
                };
                paseo.verify_with_reader(claim, reader).map_err(Into::into)
            }
            Surface::T3 => {
                if let Some(id) = claim.session_id.as_deref().filter(|s| !s.is_empty()) {
                    let in_paseo = self.paseo.as_ref().is_some_and(|p| p.find(id).is_some());
                    let in_t3 = self.t3.as_ref().is_some_and(|t3| t3.find(id).is_some());
                    if in_paseo && !in_t3 {
                        return Err(IdentityRefusal::new(
                            RefusalReason::CrossSurface,
                            format!("No T3 thread has the id {id}: {id} is a Paseo session, not a T3 thread."),
                        )
                        .into());
                    }
                }
                let Some(t3) = &self.t3 else {
                    return Err(SessionError::RegistryDisconnected {
                        surface: Surface::T3,
                        detail: "T3 registry is not configured on this host".to_string(),
                    });
                };
                match (&claim.attribution, &claim.credential) {
                    (Some(a), None) => {
                        if claim.session_id.as_deref() != Some(a.thread.as_str()) {
                            return Err(IdentityRefusal::new(
                                RefusalReason::ThreadMismatch,
                                format!("{} names thread {}, not the claimed session.", a.variable, a.thread),
                            )
                            .into());
                        }
                        t3.verify_attributed(&a.thread, claim.node.as_ref()).map_err(Into::into)
                    }
                    _ => t3.verify(claim).map_err(Into::into),
                }
            }
            Surface::Direct => {
                let Some(direct) = &self.direct else {
                    return Err(SessionError::RegistryDisconnected {
                        surface: Surface::Direct,
                        detail: "Direct registry is not configured on this host".to_string(),
                    });
                };
                direct.verify_with_reader(claim, reader).map_err(Into::into)
            }
            Surface::Other(name) => {
                Err(IdentityRefusal::new(RefusalReason::UnsupportedSurface, format!("Unsupported surface `{name}`."))
                    .into())
            }
        }
    }

    /// Verify a caller claim against its surface registry using the current system clock,
    /// refusing cross-surface spoofing, wrong node, stale credential, ID reuse, or disconnected registries.
    pub fn verify_caller(&self, claim: &CallerClaim) -> Result<VerifiedSession, IdentityRefusal> {
        self.verify_session(claim, None).map_err(SessionError::into_refusal)
    }

    /// Verify a caller claim at `now_ms`, checking bridge credential freshness when supplied.
    pub fn verify_caller_at(&self, claim: &CallerClaim, now_ms: i64) -> Result<VerifiedSession, IdentityRefusal> {
        self.verify_session(claim, Some(now_ms)).map_err(SessionError::into_refusal)
    }

    /// Capture a [`SessionSnapshot`] for a verified caller claim.
    pub fn snapshot_session(&self, claim: &CallerClaim, now_ms: Option<i64>) -> Result<SessionSnapshot, SessionError> {
        let verified = self.verify_session(claim, now_ms)?;
        let discovery = match &claim.surface {
            Surface::T3 => self.t3.as_ref().map(T3Registry::discover),
            _ => None,
        };
        Ok(verified.snapshot(discovery))
    }

    /// Compute [`SessionUpdate`] events between two snapshots of a session.
    pub fn diff_snapshots(before: Option<&SessionSnapshot>, after: Option<&SessionSnapshot>) -> Vec<SessionUpdate> {
        let mut updates = Vec::new();
        match (before, after) {
            (None, Some(curr)) => {
                updates.push(SessionUpdate::Snapshot { snapshot: Box::new(curr.clone()) });
            }
            (Some(prev), Some(curr)) => {
                if prev.liveness != curr.liveness {
                    updates.push(SessionUpdate::LivenessChanged {
                        session: curr.session.clone(),
                        liveness: curr.liveness,
                    });
                }
                if prev.pending_permissions != curr.pending_permissions {
                    updates.push(SessionUpdate::PermissionsChanged {
                        session: curr.session.clone(),
                        pending_permissions: curr.pending_permissions.clone(),
                    });
                }
                if let (Some(d1), Some(d2)) = (&prev.discovery, &curr.discovery)
                    && (d1.connected != d2.connected || d1.version != d2.version)
                {
                    updates.push(SessionUpdate::BridgeStateChanged {
                        surface: curr.session.surface.clone(),
                        connected: d2.connected,
                        version: Some(d2.version.clone()),
                    });
                }
            }
            (Some(prev), None) => {
                updates.push(SessionUpdate::Ended { session: prev.session.clone() });
            }
            (None, None) => {}
        }
        updates
    }

    /// Convert all live permission prompts on a verified session into [`Need`] items.
    pub fn needs_for(&self, session: &VerifiedSession, project: Option<&str>, since: Option<&str>) -> Vec<Need> {
        session.needs(project, since)
    }

    /// Enumerate all live permission prompts across configured Paseo, T3, and Direct registries
    /// and convert them into [`Need`] items.
    pub fn live_permission_needs(&self, project: Option<&str>, since: Option<&str>) -> Vec<Need> {
        self.live_permission_report(project, since).needs
    }

    /// [`Self::live_permission_needs`], and what could not be read (BRO-3846): T3 threads whose
    /// payload did not read (their prompts are still listed), snapshot rows that did not read, or
    /// a T3 registry that did not read at all. A view must not show the needs as complete while
    /// `unreadable` holds anything.
    pub fn live_permission_report(&self, project: Option<&str>, since: Option<&str>) -> PermissionNeeds {
        self.live_context_report(project, since).permissions
    }

    /// Single-pass live enumeration across Paseo, T3, and Direct registries for context packets:
    /// returns every live session (with cwd, branch, title, harness, and linked PRs), all pending
    /// permission/question needs, and every unreadable source so callers never read twice or drop
    /// degraded surfaces.
    pub fn live_context_report(&self, project: Option<&str>, since: Option<&str>) -> LiveContextReport {
        // The one boundary (BRO-3846): every configured surface's read failure becomes an unread
        // source here: a registry missing, inaccessible or disconnected, or an entry that does not
        // read. A surface with no registry configured has nothing to read and adds nothing.
        let mut permissions = PermissionNeeds::default();
        let mut sessions = Vec::new();
        let (project, since) = (project.map(str::to_string), since.map(str::to_string));
        let mut questions: Vec<Need> = Vec::new();
        let mut unread: Vec<UnreadSource> = Vec::new();
        let mut unreadable = |surface: Surface, list: Vec<(String, String)>| {
            unread.extend(
                list.into_iter()
                    .map(|(at, reason)| UnreadSource { surface: surface.clone(), error: SourceError { at, reason } }),
            );
        };
        if let Some(paseo) = &self.paseo {
            let (agents, failed) = paseo.list_live_report();
            unreadable(Surface::Paseo, failed);
            for agent in agents {
                let sref = SessionRef { surface: Surface::Paseo, environment: None, id: agent.id.clone() };
                let session_needs: Vec<Need> = agent
                    .pending_permissions
                    .iter()
                    .map(|p| p.to_need(&sref, project.clone(), since.clone()))
                    .collect();
                permissions.needs.extend(session_needs.iter().cloned());
                sessions.push(LiveSession {
                    session: sref,
                    cwd: agent.cwd,
                    harness: agent.provider,
                    status: agent.status,
                    title: None,
                    branch: None,
                    pull_requests: Vec::new(),
                    needs: session_needs,
                });
            }
        }
        if let Some(t3) = &self.t3 {
            let listed = t3.list_live_report();
            unreadable(Surface::T3, listed.unreadable);
            for thread in listed.threads {
                // Waiting AskUserQuestion cards are holds on the owner too (BRO-3936), answered in
                // the thread itself; they list beside its permission prompts.
                let sref = SessionRef {
                    surface: Surface::T3,
                    environment: thread.environment_id.clone(),
                    id: thread.id.clone(),
                };
                let thread_questions: Vec<Need> =
                    thread.pending_questions.iter().map(|q| q.to_need(&sref, project.clone(), since.clone())).collect();
                let thread_perms: Vec<Need> = thread
                    .pending_permissions
                    .iter()
                    .map(|p| p.to_need(&sref, project.clone(), since.clone()))
                    .collect();
                questions.extend(thread_questions.iter().cloned());
                permissions.needs.extend(thread_perms.iter().cloned());
                let mut session_needs = thread_perms;
                session_needs.extend(thread_questions);
                let harness = thread.session_harness().or_else(|| thread.harness()).map(|h| h.as_str().to_string());
                let cwd = thread.worktree_path.clone().unwrap_or(thread.cwd);
                sessions.push(LiveSession {
                    session: sref,
                    cwd,
                    harness,
                    status: thread.status,
                    title: thread.title,
                    branch: thread.branch,
                    pull_requests: thread.pull_requests,
                    needs: session_needs,
                });
            }
        }
        if let Some(direct) = &self.direct {
            let (direct_sessions, failed) = direct.list_live_report();
            unreadable(Surface::Direct, failed);
            for session in direct_sessions {
                let sref = SessionRef { surface: Surface::Direct, environment: None, id: session.id.clone() };
                let session_needs: Vec<Need> = session
                    .pending_permissions
                    .iter()
                    .map(|p| p.to_need(&sref, project.clone(), since.clone()))
                    .collect();
                permissions.needs.extend(session_needs.iter().cloned());
                sessions.push(LiveSession {
                    session: sref,
                    cwd: session.cwd,
                    harness: session.harness.map(|h| h.as_str().to_string()),
                    status: Some("live".to_string()),
                    title: None,
                    branch: None,
                    pull_requests: Vec::new(),
                    needs: session_needs,
                });
            }
        }
        permissions.needs.extend(questions);
        permissions.unreadable = unread;
        LiveContextReport { sessions, permissions }
    }
}

/// Live permission prompts as needs, and the sources that could not be read for them.
#[derive(Debug, Clone, Default)]
pub struct PermissionNeeds {
    pub needs: Vec<Need>,
    pub unreadable: Vec<UnreadSource>,
}

impl PermissionNeeds {
    /// The unread sources as a section's errors.
    pub fn errors(&self) -> Vec<SourceError> {
        self.unreadable.iter().map(|u| u.error.clone()).collect()
    }

    /// Each surface with an unread source, and how many, in surface order: what a view names as
    /// unread so its needs never look complete when they are not.
    pub fn degraded_surfaces(&self) -> Vec<(Surface, usize)> {
        let mut out: Vec<(Surface, usize)> = Vec::new();
        for u in &self.unreadable {
            match out.iter_mut().find(|(s, _)| *s == u.surface) {
                Some((_, n)) => *n += 1,
                None => out.push((u.surface.clone(), 1)),
            }
        }
        out
    }
}

/// A source a permission listing could not read, and the surface it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadSource {
    pub surface: Surface,
    pub error: SourceError,
}

/// One live session enumerated from a surface registry, for peer-collision and PR context.
#[derive(Debug, Clone)]
pub struct LiveSession {
    pub session: SessionRef,
    pub cwd: String,
    pub harness: Option<String>,
    pub status: Option<String>,
    pub title: Option<String>,
    pub branch: Option<String>,
    pub pull_requests: Vec<T3PullRequest>,
    pub needs: Vec<Need>,
}

/// Live sessions, permission/question needs, and unreadable surfaces from a single registry pass.
#[derive(Debug, Clone, Default)]
pub struct LiveContextReport {
    pub sessions: Vec<LiveSession>,
    pub permissions: PermissionNeeds,
}
