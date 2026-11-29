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
/// Includes T3 Code's real Linux per-worker ACP leaf (`t3-acp-<pid>-<uuid>` under `t3code.service`),
/// explicit worker scopes (`maestro-worker-*`, `paseo-worker-*`, `t3-worker-*`), and container
/// runtime leaves (`docker-*`, `libpod-*`, `containerd-*`). Excludes shared daemon/session cgroups
/// such as `t3code.service`, `session-*.scope`, `user@*.service`, `run-*.scope`, and `/`.
const DEDICATED_CGROUP_PREFIXES: &[&str] =
    &["maestro-worker-", "paseo-worker-", "t3-worker-", "t3-acp-", "docker-", "libpod-", "containerd-"];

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
            let is_dedicated = DEDICATED_CGROUP_PREFIXES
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

/// Linux unified cgroup v2: parses `0::<rel_path>` from `/proc/<pid>/cgroup` and maps it under
/// `/sys/fs/cgroup`. Rejects root (`/`) and generic/shared slices (`t3code.service`,
/// `session-*.scope`, `run-*.scope`) so only a dedicated worker or container leaf is attested.
fn read_proc_cgroup(pid: u32) -> Result<String, String> {
    let text =
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|e| format!("/proc/{pid}/cgroup: {e}"))?;
    let rel = parse_dedicated_cgroup_v2_rel(&text).map_err(|e| format!("pid {pid}: {e}"))?;
    let full = format!("/sys/fs/cgroup{rel}");
    if std::path::Path::new(&full).join("cgroup.procs").is_file() {
        return Ok(full);
    }
    Err(format!("cgroup path {full} has no readable cgroup.procs"))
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
            "0::relative/t3-acp-123\n",
            "0::/user.slice/t3-acp-123/\n",
            "0::/user.slice/../t3-acp-123\n",
            "0::/user.slice/t3-acp-\n",
            "0::/user.slice/user-1001.slice/user@1001.service/app.slice/t3code.service\n",
            "0::/user.slice/user-1001.slice/session-1.scope\n",
            "0::/user.slice/user-1001.slice/user@1001.service/app.slice/run-r34296176.scope\n",
            "1:name=systemd:/t3-acp-123\n",
        ] {
            assert!(
                parse_dedicated_cgroup_v2_rel(rejected).is_err(),
                "expected rejection for cgroup input {rejected:?}"
            );
        }
    }
}
