//! Attributed session identity (BRO-3846): the thread variables a claiming process carries, what
//! they resolve to in T3's registry, and the audit facts a flow event records about the process.
//!
//! The variables are read once, by [`crate::SurfaceRegistry::from_env`], from the environment of
//! the process making the claim (the CLI, or the `maestro mcp` server of a stdio harness), and
//! carried in the registry. No verifier reads them with an ad-hoc `std::env::var`, so a test that
//! builds its own registry is hermetic even when it runs inside a T3 shell.

use maestro_core::session::{Ancestor, Attribution, IdentityRefusal, ProcessFacts, RefusalReason};
use std::collections::BTreeMap;
use std::fmt;

/// `T3CODE_THREAD_ID`: the T3 thread id, set by T3 for Claude threads (MCP server, shells, hooks).
pub const T3CODE_THREAD_ID: &str = "T3CODE_THREAD_ID";
/// `CODEX_THREAD_ID`: Codex's native thread id, set in Codex shells; resolved through T3's active
/// provider row.
pub const CODEX_THREAD_ID: &str = "CODEX_THREAD_ID";
/// The variable name a Codex Stop hook's stdin `session_id` is recorded under.
pub const STDIN_SESSION_ID: &str = "stdin:session_id";

/// How `MAESTRO_IDENTITY` configures the verifier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IdentityMode {
    /// Exactly the credential rules that held before BRO-3846: thread variables are ignored.
    Strict,
    /// The default: an unsigned T3 flow write is attributed by its thread variable, and a variable
    /// that contradicts a credentialed claim is refused.
    #[default]
    Attributed,
}

impl IdentityMode {
    /// `strict` or `attributed`; unset or empty is attributed. Any other value is strict, the
    /// mode that adds no path: a typo never widens what is accepted.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") | Some("attributed") => Self::Attributed,
            _ => Self::Strict,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Attributed => "attributed",
        }
    }
}

/// One thread variable: its name, value, and whether it names a provider's native thread
/// (resolved through the active provider row) or a T3 thread row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadVar {
    pub name: String,
    pub value: String,
    pub native: bool,
}

/// The thread variables of the claiming process, captured once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadVars(Vec<ThreadVar>);

impl ThreadVars {
    /// From this process's environment: `T3CODE_THREAD_ID` and `CODEX_THREAD_ID`, when set and
    /// not empty.
    pub fn from_env() -> Self {
        Self::from_pairs(
            [T3CODE_THREAD_ID, CODEX_THREAD_ID].into_iter().filter_map(|k| std::env::var(k).ok().map(|v| (k, v))),
        )
    }

    /// From `(name, value)` pairs, as tests and the Stop gate build them. An empty value is no
    /// variable. `T3CODE_THREAD_ID` names a thread row; any other name a native thread.
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, String)>) -> Self {
        Self(
            pairs
                .into_iter()
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, v)| ThreadVar { name: k.to_string(), value: v, native: k != T3CODE_THREAD_ID })
                .collect(),
        )
    }

    /// These variables plus a native one (a Codex Stop hook's stdin `session_id`).
    pub fn with_native(mut self, name: &str, value: Option<&str>) -> Self {
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            self.0.push(ThreadVar { name: name.to_string(), value: v.to_string(), native: true });
        }
        self
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ThreadVar> {
        self.0.iter()
    }

    /// The names present, for the audit facts.
    pub fn names(&self) -> Vec<String> {
        self.0.iter().map(|v| v.name.clone()).collect()
    }
}

/// What one variable resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VarOutcome {
    /// One live thread: its id and this host's environment id.
    Thread { id: String, environment: Option<String> },
    /// No thread, several, or an archived or deleted one.
    Unresolved(String),
    /// A native id that no provider row of any thread carries (see `t3::Resolution::Unnamed`);
    /// combined exactly as `Unresolved` is.
    Unnamed(String),
    /// The registry did not read.
    Unreadable(String),
}

/// What the variables together say about the caller, by the spec's precedence:
/// `registry_unavailable`, then `attribution_unresolved`, then `thread_mismatch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attributed {
    /// No variable at all.
    Absent,
    /// Every variable resolved, to one thread.
    Resolved {
        attribution: Attribution,
        environment: Option<String>,
    },
    Refused(IdentityRefusal),
}

/// Combines each variable's outcome (see [`Attributed`]).
pub fn combine(each: &[(ThreadVar, VarOutcome)]) -> Attributed {
    if each.is_empty() {
        return Attributed::Absent;
    }
    if let Some((v, VarOutcome::Unreadable(why))) = each.iter().find(|(_, o)| matches!(o, VarOutcome::Unreadable(_))) {
        return Attributed::Refused(IdentityRefusal::new(
            RefusalReason::RegistryUnavailable,
            format!("{} could not be resolved: T3's registry did not read ({why}).", v.name),
        ));
    }
    if let Some((v, VarOutcome::Unresolved(why) | VarOutcome::Unnamed(why))) =
        each.iter().find(|(_, o)| matches!(o, VarOutcome::Unresolved(_) | VarOutcome::Unnamed(_)))
    {
        return Attributed::Refused(IdentityRefusal::new(
            RefusalReason::AttributionUnresolved,
            format!("{} does not name one live T3 thread: {why}.", v.name),
        ));
    }
    let threads: Vec<(&ThreadVar, &String, &Option<String>)> = each
        .iter()
        .filter_map(|(v, o)| match o {
            VarOutcome::Thread { id, environment } => Some((v, id, environment)),
            _ => None,
        })
        .collect();
    let Some((first, id, environment)) = threads.first() else { return Attributed::Absent };
    if let Some((other, other_id, _)) = threads.iter().find(|(_, t, _)| t != id) {
        return Attributed::Refused(IdentityRefusal::new(
            RefusalReason::ThreadMismatch,
            format!("{} names thread {id}, but {} names thread {other_id}.", first.name, other.name),
        ));
    }
    Attributed::Resolved {
        attribution: Attribution { variable: first.name.clone(), thread: (*id).clone() },
        environment: (*environment).clone(),
    }
}

/// What the claiming process's facts are read from: `/proc` on Linux, `ps(1)` elsewhere (macOS
/// reads `kinfo_proc` through `sysctl` inside `ps`; the workspace forbids `unsafe`, so Maestro does
/// not call `sysctl` itself). Tests inject their own.
pub trait ProcessReader: fmt::Debug + Send + Sync {
    /// One process: its parent, command name, start time (RFC 3339) and real uid.
    fn read(&self, pid: u32) -> Result<ProcStat, String>;

    /// The OS process group ID (`pgid`) of `pid`, when readable (`/proc/<pid>/stat` field 5 on
    /// Linux, `ps -o pgid= -p <pid>` on macOS). Default returns unread for minimal test readers.
    fn pgid(&self, _pid: u32) -> Result<u32, String> {
        Err("pgid unread".to_string())
    }

    /// The OS cgroup v2 directory path containing `pid`, when running in a dedicated worker cgroup
    /// (Linux `/proc/<pid>/cgroup` unified `0::<rel>` mapped under `/sys/fs/cgroup`). Default
    /// returns unread for hosts/mocks without cgroup containment.
    fn cgroup(&self, _pid: u32) -> Result<String, String> {
        Err("cgroup unread".to_string())
    }
}

/// Attests the real OS process group ID (`pgid > 1`) of a known worker process `pid` via `reader`.
pub fn attest_worker_pgid(reader: &dyn ProcessReader, pid: u32) -> Option<u32> {
    if pid <= 1 {
        return None;
    }
    reader.pgid(pid).ok().filter(|&pgid| pgid > 1)
}

/// Attests a dedicated worker OS cgroup v2 directory path for `pid` via `reader`, rejecting empty,
/// relative, root (`/` or `/sys/fs/cgroup`), or shared login-session cgroups so `setsid()`/`setpgid()`
/// cannot escape containment.
pub fn attest_worker_cgroup(reader: &dyn ProcessReader, pid: u32) -> Option<String> {
    if pid <= 1 {
        return None;
    }
    let raw = reader.cgroup(pid).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed == "/"
        || trimmed == "/sys/fs/cgroup"
        || trimmed == "/sys/fs/cgroup/"
        || trimmed.contains("..")
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Attests the worker process group ID for a live calling process (`caller_pid`):
/// - If `caller_pid` inherited a process group (`pgid > 1 && pgid != caller_pid`), returns that
///   inherited `pgid` (e.g. a short-lived CLI invoked by an agent in the agent's process group).
/// - If `caller_pid` is its own process-group leader (`pgid == caller_pid`), walks its ancestors
///   via `reader.read` to find the enclosing worker process group (`pgid > 1 && pgid != caller_pid`),
///   falling back to `caller_pgid` only when no distinct enclosing process group exists (e.g. a
///   long-lived MCP/daemon worker process that is its own group leader).
pub fn attest_caller_worker_pgid(reader: &dyn ProcessReader, caller_pid: u32) -> Option<u32> {
    if caller_pid <= 1 {
        return None;
    }
    let self_pgid = reader.pgid(caller_pid).ok().filter(|&p| p > 1)?;
    if self_pgid != caller_pid {
        return Some(self_pgid);
    }
    let mut next = reader.read(caller_pid).ok().map(|s| s.ppid).unwrap_or(0);
    let mut hops = 0usize;
    while next > 1 && hops < MAX_ANCESTORS {
        if let Ok(anc_pgid) = reader.pgid(next)
            && anc_pgid > 1
            && anc_pgid != caller_pid
        {
            return Some(anc_pgid);
        }
        next = match reader.read(next) {
            Ok(stat) if stat.ppid != next => stat.ppid,
            _ => 0,
        };
        hops += 1;
    }
    Some(self_pgid)
}

/// One process, as a [`ProcessReader`] reads it. A part that did not read is `Err` with why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcStat {
    pub ppid: u32,
    pub command: String,
    pub start_time: Result<String, String>,
    pub uid: Result<u32, String>,
}

/// The most ancestors the audit facts name.
pub const MAX_ANCESTORS: usize = 8;

/// The audit facts of process `pid`: its start time and uid, up to [`MAX_ANCESTORS`] ancestors
/// with their command names, and the names of the thread variables present. An unread fact is
/// `null`, and `unread` says why.
pub fn process_facts(reader: &dyn ProcessReader, pid: u32, variables: Vec<String>) -> ProcessFacts {
    let mut unread = BTreeMap::new();
    let mut facts =
        ProcessFacts { pid, start_time: None, uid: None, ancestors: None, variables, unread: BTreeMap::new() };
    let me = match reader.read(pid) {
        Ok(me) => me,
        Err(why) => {
            for fact in ["start_time", "uid", "ancestors"] {
                unread.insert(fact.to_string(), why.clone());
            }
            facts.unread = unread;
            return facts;
        }
    };
    match me.start_time {
        Ok(t) => facts.start_time = Some(t),
        Err(why) => {
            unread.insert("start_time".to_string(), why);
        }
    }
    match me.uid {
        Ok(u) => facts.uid = Some(u),
        Err(why) => {
            unread.insert("uid".to_string(), why);
        }
    }
    let mut ancestors = Vec::new();
    let mut next = me.ppid;
    while next != 0 && ancestors.len() < MAX_ANCESTORS {
        match reader.read(next) {
            Ok(stat) => {
                ancestors.push(Ancestor { pid: next, command: Some(stat.command) });
                next = if stat.ppid == next { 0 } else { stat.ppid };
            }
            Err(why) => {
                ancestors.push(Ancestor { pid: next, command: None });
                unread.insert("ancestors".to_string(), format!("process {next}: {why}"));
                break;
            }
        }
    }
    facts.ancestors = Some(ancestors);
    facts.unread = unread;
    facts
}

/// The running system's processes (see [`ProcessReader`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProcesses;

impl ProcessReader for SystemProcesses {
    fn read(&self, pid: u32) -> Result<ProcStat, String> {
        if std::path::Path::new("/proc/self/stat").exists() { read_proc(pid) } else { read_ps(pid) }
    }

    fn pgid(&self, pid: u32) -> Result<u32, String> {
        if std::path::Path::new("/proc/self/stat").exists() { read_proc_pgid(pid) } else { read_ps_pgid(pid) }
    }

    fn cgroup(&self, pid: u32) -> Result<String, String> {
        if std::path::Path::new("/proc/self/cgroup").exists() {
            read_proc_cgroup(pid)
        } else {
            Err("cgroup v2 unavailable on this OS".to_string())
        }
    }
}

/// Dedicated per-worker or container cgroup v2 leaf prefixes accepted as containment.
/// Includes explicit worker scopes (`maestro-worker-*`, `paseo-worker-*`, `t3-worker-*`),
/// container runtime leaves (`docker-*`, `libpod-*`, `containerd-*`), and T3 Code's Linux ACP
/// leaf (`t3-acp-<digits>-<hex>`). Excludes shared daemon/session cgroups such as
/// `t3code.service`, `session-*.scope`, `user@*.service`, `run-*.scope`, and `/`.
const DEDICATED_CGROUP_PREFIXES: &[&str] =
    &["maestro-worker-", "paseo-worker-", "t3-worker-", "docker-", "libpod-", "containerd-"];

/// Validates T3 Code's Linux per-worker ACP leaf shape: `t3-acp-<digits>-<hex_or_uuid>`.
fn is_t3_acp_leaf(leaf: &str) -> bool {
    let Some(rest) = leaf.strip_prefix("t3-acp-") else {
        return false;
    };
    let Some((pid_part, id_part)) = rest.split_once('-') else {
        return false;
    };
    !pid_part.is_empty()
        && pid_part.bytes().all(|b| b.is_ascii_digit())
        && id_part.len() >= 8
        && !id_part.starts_with('-')
        && !id_part.ends_with('-')
        && id_part.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// Parses `/proc/<pid>/cgroup` text and returns the validated unified v2 relative path (`/...`)
/// when the leaf is a dedicated worker/container cgroup.
fn parse_dedicated_cgroup_v2_rel(text: &str) -> Result<String, String> {
    for line in text.lines() {
        if let Some(rel) = line.strip_prefix("0::") {
            let rel = rel.trim();
            if !rel.starts_with('/') || rel == "/" || rel.ends_with('/') || rel.contains("..") {
                return Err(format!("cgroup {rel:?} is root or malformed (not contained)"));
            }
            let leaf = rel.rsplit('/').next().unwrap_or("");
            let is_dedicated = is_t3_acp_leaf(leaf)
                || DEDICATED_CGROUP_PREFIXES
                    .iter()
                    .any(|prefix| leaf.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty()));
            if !is_dedicated {
                return Err(format!("cgroup {rel:?} is not a dedicated worker cgroup"));
            }
            return Ok(rel.to_string());
        }
    }
    Err("cgroup file has no unified v2 entry".to_string())
}

/// Parses `/proc/<pid>/status` `Uid:`, `Gid:`, `Groups:`, `CapEff:`, and `CapPrm:` lines into
/// `(uids, gids, cap_eff_or_prm)`. Missing `CapEff` or `CapPrm` fails closed (returns `Err`).
fn parse_proc_status_ids(status: &str) -> Result<(Vec<u32>, Vec<u32>, u64), String> {
    let mut uids = Vec::new();
    let mut gids = Vec::new();
    let mut cap_eff: Option<u64> = None;
    let mut cap_prm: Option<u64> = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            for tok in rest.split_whitespace() {
                uids.push(tok.parse::<u32>().map_err(|_| format!("invalid Uid token {tok:?}"))?);
            }
        } else if let Some(rest) = line.strip_prefix("Gid:") {
            for tok in rest.split_whitespace() {
                gids.push(tok.parse::<u32>().map_err(|_| format!("invalid Gid token {tok:?}"))?);
            }
        } else if let Some(rest) = line.strip_prefix("Groups:") {
            for tok in rest.split_whitespace() {
                gids.push(tok.parse::<u32>().map_err(|_| format!("invalid Groups token {tok:?}"))?);
            }
        } else if let Some(rest) = line.strip_prefix("CapEff:") {
            let hex = rest.trim();
            cap_eff = Some(u64::from_str_radix(hex, 16).map_err(|_| format!("invalid CapEff {hex:?}"))?);
        } else if let Some(rest) = line.strip_prefix("CapPrm:") {
            let hex = rest.trim();
            cap_prm = Some(u64::from_str_radix(hex, 16).map_err(|_| format!("invalid CapPrm {hex:?}"))?);
        }
    }
    if uids.is_empty() || gids.is_empty() {
        return Err("proc status missing Uid or Gid".to_string());
    }
    let cap_eff = cap_eff.ok_or_else(|| "proc status missing CapEff".to_string())?;
    let cap_prm = cap_prm.ok_or_else(|| "proc status missing CapPrm".to_string())?;
    Ok((uids, gids, cap_eff | cap_prm))
}

/// Linux capability bits that allow bypassing cgroup.procs DAC ownership/permissions or
/// mutating file permissions/credentials to escape a cgroup leaf:
/// CAP_CHOWN (0), CAP_DAC_OVERRIDE (1), CAP_FOWNER (3), CAP_SETGID (6), CAP_SETUID (7),
/// CAP_SYS_ADMIN (21).
const CGROUP_ESCAPE_CAPS: u64 = (1 << 0) | (1 << 1) | (1 << 3) | (1 << 6) | (1 << 7) | (1 << 21);

/// Enforces Linux cgroup v2's common-ancestor confinement rule on ONE strict ancestor `A` of the
/// worker's leaf `C`: to migrate out of `C` to any destination `D` outside `C`, the kernel
/// requires write permission on `LCA(C, D)/cgroup.procs`, and `LCA(C, D)` is always a strict
/// ancestor of `C`. Checking EVERY strict ancestor from `parent(C)` through `/sys/fs/cgroup` with
/// this rule guarantees no escape to parent, sibling, cousin, or higher ancestor:
/// - Worker must be non-root and hold none of [`CGROUP_ESCAPE_CAPS`] in `CapEff | CapPrm`.
/// - `A/cgroup.procs` must NOT be owned by any worker UID (even at mode `0444`, the owner can
///   `chmod u+w` it back).
/// - `A/cgroup.procs` must NOT be world-writable (`0o002`) or group-writable (`0o020`) by any of
///   the worker's GIDs/supplementary groups.
fn check_ancestor_procs_confining(
    ancestor_uid: u32,
    ancestor_gid: u32,
    ancestor_mode: u32,
    proc_uids: &[u32],
    proc_gids: &[u32],
    cap_eff_or_prm: u64,
) -> Result<(), String> {
    if proc_uids.is_empty() || proc_uids.contains(&0) {
        return Err("root worker process is not confined by DAC cgroup.procs permissions".to_string());
    }
    if cap_eff_or_prm & CGROUP_ESCAPE_CAPS != 0 {
        return Err(format!(
            "worker process holds privileged escape capability (mask 0x{:x})",
            cap_eff_or_prm & CGROUP_ESCAPE_CAPS
        ));
    }
    if proc_uids.contains(&ancestor_uid) {
        return Err(format!(
            "ancestor cgroup.procs is owned by worker uid {ancestor_uid} (worker can chmod/write and migrate out of leaf)"
        ));
    }
    if ancestor_mode & 0o002 != 0 {
        return Err(format!("ancestor cgroup.procs is world-writable (mode {:o})", ancestor_mode & 0o777));
    }
    if ancestor_mode & 0o020 != 0 && proc_gids.contains(&ancestor_gid) {
        return Err(format!(
            "ancestor cgroup.procs is group-writable by worker gid {ancestor_gid} (worker can migrate out of leaf)"
        ));
    }
    Ok(())
}

/// Validates leaf directory + `cgroup.procs` and walks EVERY strict ancestor from `parent(leaf)`
/// up through `cgroup_root` (inclusive), enforcing [`check_ancestor_procs_confining`] on each
/// ancestor's `cgroup.procs` and ensuring no ancestor is a symlink.
fn verify_cgroup_tree_confining(
    cgroup_root: &std::path::Path,
    rel: &str,
    proc_uids: &[u32],
    proc_gids: &[u32],
    cap_eff_or_prm: u64,
) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let rel_trimmed = rel.strip_prefix('/').ok_or_else(|| format!("cgroup {rel:?} must start with '/'"))?;
    let full_path = cgroup_root.join(rel_trimmed);
    let leaf_meta = std::fs::symlink_metadata(&full_path).map_err(|e| format!("stat {}: {e}", full_path.display()))?;
    if !leaf_meta.file_type().is_dir() {
        return Err(format!("cgroup path {} is not a real directory", full_path.display()));
    }
    let procs_path = full_path.join("cgroup.procs");
    let procs_meta =
        std::fs::symlink_metadata(&procs_path).map_err(|e| format!("stat {}: {e}", procs_path.display()))?;
    if !procs_meta.file_type().is_file() {
        return Err(format!("cgroup path {} has no readable regular cgroup.procs", full_path.display()));
    }
    let mut cur = full_path.parent();
    let mut checked_ancestors = 0usize;
    let mut reached_root = false;
    while let Some(anc) = cur {
        if !anc.starts_with(cgroup_root) {
            break;
        }
        let anc_meta = std::fs::symlink_metadata(anc).map_err(|e| format!("stat {}: {e}", anc.display()))?;
        if !anc_meta.file_type().is_dir() {
            return Err(format!("ancestor {} is not a real directory", anc.display()));
        }
        let anc_procs = anc.join("cgroup.procs");
        let anc_procs_meta =
            std::fs::symlink_metadata(&anc_procs).map_err(|e| format!("stat {}: {e}", anc_procs.display()))?;
        if !anc_procs_meta.file_type().is_file() {
            return Err(format!("ancestor {} is not a regular file", anc_procs.display()));
        }
        check_ancestor_procs_confining(
            anc_procs_meta.uid(),
            anc_procs_meta.gid(),
            anc_procs_meta.mode(),
            proc_uids,
            proc_gids,
            cap_eff_or_prm,
        )
        .map_err(|e| format!("ancestor {}: {e}", anc.display()))?;
        checked_ancestors += 1;
        if anc == cgroup_root {
            reached_root = true;
            break;
        }
        cur = anc.parent();
    }
    if checked_ancestors == 0 || !reached_root {
        return Err(format!("cgroup path {} did not reach cgroup root {}", full_path.display(), cgroup_root.display()));
    }
    Ok(full_path.to_string_lossy().into_owned())
}

/// Linux unified cgroup v2: parses `0::<rel_path>` from `/proc/<pid>/cgroup`, maps it under
/// `/sys/fs/cgroup`, and verifies BOTH dedicated leaf naming AND kernel common-ancestor
/// confinement across every strict ancestor from `parent(leaf)` through `/sys/fs/cgroup`.
fn read_proc_cgroup(pid: u32) -> Result<String, String> {
    let text =
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|e| format!("/proc/{pid}/cgroup: {e}"))?;
    let rel = parse_dedicated_cgroup_v2_rel(&text).map_err(|e| format!("pid {pid}: {e}"))?;
    let status =
        std::fs::read_to_string(format!("/proc/{pid}/status")).map_err(|e| format!("/proc/{pid}/status: {e}"))?;
    let (proc_uids, proc_gids, cap_eff_or_prm) =
        parse_proc_status_ids(&status).map_err(|e| format!("pid {pid}: {e}"))?;
    verify_cgroup_tree_confining(std::path::Path::new("/sys/fs/cgroup"), &rel, &proc_uids, &proc_gids, cap_eff_or_prm)
        .map_err(|e| format!("pid {pid} cgroup {rel:?}: {e}"))
}

/// Linux: `/proc/<pid>/stat` field 5 (`pgrp`, index 2 after `)`).
fn read_proc_pgid(pid: u32) -> Result<u32, String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|e| format!("/proc/{pid}/stat: {e}"))?;
    let close = stat.rfind(')').ok_or("stat has no command")?;
    let rest: Vec<&str> = stat.get(close + 1..).unwrap_or_default().split_whitespace().collect();
    // After the command: state (0), ppid (1), pgrp (2).
    rest.get(2).and_then(|p| p.parse().ok()).ok_or_else(|| "stat has no pgrp".to_string())
}

/// Elsewhere (macOS): `ps -o pgid= -p <pid>` in the C locale.
fn read_ps_pgid(pid: u32) -> Result<u32, String> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("ps: {e}"))?;
    if !out.status.success() {
        return Err(format!("ps found no process {pid}"));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim().parse::<u32>().map_err(|_| format!("ps pgid {:?}", text.trim()))
}

/// Linux: `/proc/<pid>/stat` (comm, ppid, start ticks since boot), `/proc/<pid>/status` (real
/// uid), `/proc/stat` (`btime`), and the clock tick rate.
fn read_proc(pid: u32) -> Result<ProcStat, String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|e| format!("/proc/{pid}/stat: {e}"))?;
    let open = stat.find('(').ok_or("stat has no command")?;
    let close = stat.rfind(')').ok_or("stat has no command")?;
    let command = stat.get(open + 1..close).unwrap_or_default().to_string();
    let rest: Vec<&str> = stat.get(close + 1..).unwrap_or_default().split_whitespace().collect();
    // After the command: state (0), ppid (1), ... starttime is field 22 of stat, index 19 here.
    let ppid = rest.get(1).and_then(|p| p.parse().ok()).ok_or("stat has no ppid")?;
    let start_time =
        rest.get(19).and_then(|t| t.parse::<u64>().ok()).ok_or_else(|| "stat has no start time".to_string()).and_then(
            |ticks| {
                let btime = std::fs::read_to_string("/proc/stat")
                    .map_err(|e| format!("/proc/stat: {e}"))?
                    .lines()
                    .find_map(|l| l.strip_prefix("btime ").and_then(|b| b.trim().parse::<u64>().ok()))
                    .ok_or("/proc/stat has no btime")?;
                let hz = rustix::param::clock_ticks_per_second();
                if hz == 0 {
                    return Err("the clock tick rate is 0".to_string());
                }
                Ok(rfc3339(btime + ticks / hz))
            },
        );
    let uid = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|e| format!("/proc/{pid}/status: {e}"))
        .and_then(|status| {
            status
                .lines()
                .find_map(|l| l.strip_prefix("Uid:").and_then(|u| u.split_whitespace().next()?.parse().ok()))
                .ok_or_else(|| "status has no Uid".to_string())
        });
    Ok(ProcStat { ppid, command, start_time, uid })
}

/// Elsewhere (macOS): `ps -o ppid=,uid=,lstart=,comm= -p <pid>` in the C locale.
fn read_ps(pid: u32) -> Result<ProcStat, String> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "ppid=,uid=,lstart=,comm=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("ps: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let words: Vec<&str> = text.split_whitespace().collect();
    // ppid uid Www Mmm dd hh:mm:ss yyyy comm...
    if !out.status.success() || words.len() < 8 {
        return Err(format!("ps found no process {pid}"));
    }
    let ppid = words[0].parse().map_err(|_| format!("ps ppid {:?}", words[0]))?;
    let uid = words[1].parse().map_err(|_| format!("ps uid {:?}", words[1]));
    let start_time = Ok(words[2..7].join(" "));
    let command = words[7..].join(" ");
    let command = command.rsplit('/').next().unwrap_or_default().to_string();
    Ok(ProcStat { ppid, command, start_time, uid })
}

/// `secs` since the epoch as RFC 3339 UTC, without a date library in this crate.
fn rfc3339(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    // Civil from days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_763_420_400), "2025-11-17T23:00:00Z");
    }

    #[test]
    fn this_process_reads_its_own_facts() {
        let facts = process_facts(&SystemProcesses, std::process::id(), vec![]);
        assert!(facts.uid.is_some() && facts.start_time.is_some(), "{facts:?}");
        assert!(facts.ancestors.as_ref().is_some_and(|a| !a.is_empty()), "{facts:?}");
    }

    #[test]
    fn dedicated_cgroup_v2_accepts_t3_acp_and_worker_leaves_and_rejects_shared_or_root() {
        let t3_acp = "0::/user.slice/user-1001.slice/user@1001.service/app.slice/t3code.service/t3-acp-1149622-d1e4a1b81ea84f30a5a60c4513ac76e0\n";
        assert_eq!(
            parse_dedicated_cgroup_v2_rel(t3_acp).unwrap(),
            "/user.slice/user-1001.slice/user@1001.service/app.slice/t3code.service/t3-acp-1149622-d1e4a1b81ea84f30a5a60c4513ac76e0"
        );
        let maestro_scope = "0::/user.slice/user-1001.slice/user@1001.service/app.slice/maestro-worker-dogfood.scope\n";
        assert_eq!(
            parse_dedicated_cgroup_v2_rel(maestro_scope).unwrap(),
            "/user.slice/user-1001.slice/user@1001.service/app.slice/maestro-worker-dogfood.scope"
        );
        for rejected in [
            "0::/\n",
            "0::\n",
            "0::relative/t3-acp-123-abcdef12\n",
            "0::/user.slice/t3-acp-123-abcdef12/\n",
            "0::/user.slice/../t3-acp-123-abcdef12\n",
            "0::/user.slice/t3-acp-\n",
            "0::/user.slice/t3-acp-notapid-abcdef12\n",
            "0::/user.slice/t3-acp-123-short\n",
            "0::/user.slice/t3-acp-123-zzzzzzzz\n",
            "0::/user.slice/user-1001.slice/user@1001.service/app.slice/t3code.service\n",
            "0::/user.slice/user-1001.slice/session-1.scope\n",
            "0::/user.slice/user-1001.slice/user@1001.service/app.slice/run-r34296176.scope\n",
            "1:name=systemd:/t3-acp-123-abcdef12\n",
        ] {
            assert!(
                parse_dedicated_cgroup_v2_rel(rejected).is_err(),
                "expected rejection for cgroup input {rejected:?}"
            );
        }
    }

    #[test]
    fn ancestor_cgroup_procs_confinement_rejects_owner_chmod_higher_ancestor_and_caps() {
        let (uids, gids, cap_eff) = parse_proc_status_ids(
            "Name:\tsleep\nUid:\t1001\t1001\t1001\t1001\nGid:\t1001\t1001\t1001\t1001\nGroups:\t27 1001\nCapPrm:\t0000000000000000\nCapEff:\t0000000000000000\n",
        )
        .unwrap();
        assert_eq!(uids, vec![1001, 1001, 1001, 1001]);
        assert!(gids.contains(&27) && gids.contains(&1001));
        assert_eq!(cap_eff, 0);
        let (_, _, prm_cap) = parse_proc_status_ids(
            "Uid:\t1001\t1001\t1001\t1001\nGid:\t1001\t1001\t1001\t1001\nCapPrm:\t0000000000000002\nCapEff:\t0000000000000000\n",
        )
        .unwrap();
        assert!(check_ancestor_procs_confining(0, 0, 0o100644, &uids, &gids, prm_cap).is_err());

        // Root-owned ancestor cgroup.procs (0644) confines non-root worker uid 1001 without escape caps.
        assert!(check_ancestor_procs_confining(0, 0, 0o100644, &uids, &gids, cap_eff).is_ok());

        // Owner-owned ancestor MUST be rejected EVEN AT MODE 0444 (owner can chmod u+w and migrate out!).
        assert!(check_ancestor_procs_confining(1001, 1001, 0o100444, &uids, &gids, 0).is_err());
        assert!(check_ancestor_procs_confining(1001, 1001, 0o100644, &uids, &gids, 0).is_err());
        // Group-writable ancestor matching supplementary group 27 MUST be rejected!
        assert!(check_ancestor_procs_confining(0, 27, 0o100664, &uids, &gids, 0).is_err());
        // World-writable ancestor MUST be rejected!
        assert!(check_ancestor_procs_confining(0, 0, 0o100646, &uids, &gids, 0).is_err());
        // Root worker process MUST be rejected even on a non-root 0444 ancestor!
        assert!(check_ancestor_procs_confining(1001, 1001, 0o100444, &[0], &[0], 0).is_err());
        // CAP_FOWNER / CAP_CHOWN / CAP_SYS_ADMIN / CAP_DAC_OVERRIDE MUST be rejected!
        for bit in [0u64, 1, 3, 6, 7, 21] {
            assert!(check_ancestor_procs_confining(0, 0, 0o100644, &uids, &gids, 1 << bit).is_err());
        }

        // Full strict-ancestor tree walk: a writable HIGHER ancestor (grandparent) MUST cause rejection
        // even when the immediate parent is 0444!
        use std::os::unix::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        let grand = root.join("app.slice");
        let parent = grand.join("t3code.service");
        let leaf = parent.join("t3-acp-123-abcdef1234567890");
        std::fs::create_dir_all(&leaf).unwrap();
        for dir in [root, &grand, &parent, &leaf] {
            std::fs::write(dir.join("cgroup.procs"), "").unwrap();
            std::fs::set_permissions(dir.join("cgroup.procs"), std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        // Use a synthetic non-owner worker uid (different from current test process uid) so the
        // owner check passes on all ancestors, then test higher-ancestor world-writable rejection!
        let my_uid = rustix::process::getuid().as_raw();
        let other_uid = if my_uid == 65000 { 65001 } else { 65000 };
        let rel = "/app.slice/t3code.service/t3-acp-123-abcdef1234567890";
        assert!(
            verify_cgroup_tree_confining(root, rel, &[other_uid], &[other_uid], 0).is_ok(),
            "all ancestors non-owned 0444 must pass"
        );
        // Same-uid worker (my_uid owns all ancestors at 0444) MUST FAIL CLOSED!
        assert!(
            verify_cgroup_tree_confining(root, rel, &[my_uid], &[other_uid], 0).is_err(),
            "owner-owned 0444 ancestor must fail closed"
        );
        // Grandparent (higher ancestor) world-writable while immediate parent stays 0444 MUST FAIL CLOSED!
        std::fs::set_permissions(grand.join("cgroup.procs"), std::fs::Permissions::from_mode(0o646)).unwrap();
        assert!(
            verify_cgroup_tree_confining(root, rel, &[other_uid], &[other_uid], 0).is_err(),
            "writable higher ancestor must fail closed even when immediate parent is 0444"
        );
    }
}
