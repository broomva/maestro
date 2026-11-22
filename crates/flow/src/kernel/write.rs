//! The writers that take a node from enabled to done: [`claim`], [`heartbeat`], [`complete`] and
//! [`choose`], and the `until` verdicts they write when a repeat's iteration settles. They fulfil
//! the contract `replay` leaves to them (see its module docs).
//!
//! # Ownership
//!
//! An instance is owned by the session that started it: its `SessionRef` and the digest of its
//! owner marker, together, recorded in `Started`, until the owner approves an adoption (`Adopted`,
//! see `adoption`): the latest accepted `Adopted` names the owner from there on. Every write verb
//! takes the caller's [`VerifiedSession`] and refuses unless both match the current owner: a
//! session with no marker writes nothing (`no_owner_marker`), another session writes nothing
//! (`not_owner`), and neither does a replacement of the owner, which keeps the `SessionRef` with a
//! new marker, nor a former owner. A replacement may start an instance of its own, or propose to
//! adopt this one; no agent transfers an instance, and nothing a session hands another (a claim
//! token included) transfers it. An instance whose log records `Retired` takes no write
//! (`retired`).
//!
//! # Claims, tokens and leases
//!
//! - `claim` takes an enabled node of any class but human at its current iteration and appends
//!   `Claimed`: the attempt, a lease, the input digests `next` names for the node, and the sha256
//!   of a new token. The token goes back to the caller once and is never stored, nor returned by
//!   `next`, `status` or replay. A choice node's claim is finished with `choose`, every other
//!   class's with `complete`; the other verb is refused `wrong_verb`.
//! - The token is a handle, not a capability: every use checks ownership first, so a token in
//!   another session's hands grants nothing, nor in a replacement's (the same `SessionRef` with a
//!   new marker). A claim taken before the instance was adopted holds nothing for its new owner
//!   (`former_owners_claim`): it is not transferred, its lease runs out, and the new owner claims
//!   the node's next attempt. A resumed or restarted session keeps its marker (it survives
//!   turns, provider switches and restarts), so it may heartbeat and complete its own claim until
//!   the lease ends: the lease is the bound on a restart.
//! - A claim holds its node while it is the node's latest claim, its lease has not ended, it is
//!   not spent, its iteration is current and the receipts it was bound to are still the node's
//!   inputs. While one holds, the node cannot be claimed again (`already_claimed`).
//! - `heartbeat` moves the lease end to now plus the node's lease. Once the lease ends, the
//!   token is void: `complete` and `heartbeat` refuse `lease_expired`, the node is released, and
//!   work goes on only through a new claim, the next attempt.
//! - Attempts count claims per node and iteration. A refusal leaves the attempt as it is; the next
//!   claim takes the next number, with checked arithmetic (`attempt_overflow`).
//! - **Retry.** A node with `retry: {attempts: n}` fails once n of its claims in the iteration
//!   have ended without a receipt: replay projects it (`status` says `failed`, `next` does not
//!   enable it), and `claim` refuses `attempts_exhausted`. Without `retry` it takes any number. An
//!   attempt ends when its lease ends, it is cancelled, the inputs it was bound to change or a
//!   later claim takes the node. An effect that started over its current inputs is never
//!   exhausted: only its reconcile runs, and a reconcile takes no attempt.
//! - **Cancel.** A node with `cancel: {after: d}` gives each claim a deadline, `cancel_at`, the
//!   claim's time plus d, recorded in `Claimed`. The lease never runs past it, heartbeats or not,
//!   a command `complete` runs is killed at it, and from it on the token is refused `cancelled`
//!   and the node takes a new claim.
//!
//! # Complete
//!
//! `complete` checks the claim, then that the node is still enabled now (everything it consumes
//! current and fresh) and that the outputs fit, then runs the node's own command: a pure node's
//! `run`, a work node's `verify`, an observe node's `run` (its value is its exit status through
//! `exit_map`; any other status fails closed). By default a work verify reads its outputs as JSON.
//! With `receipt_stdin`, verifies and pure and observe runs read an envelope of outputs and the
//! consumed receipt document (BRO-3827). No command argv or workdir is filled from outputs, so a
//! performer's text is never read as code. A pure node with a `snapshot` runs in a
//! snapshot of that commit, never in the working tree (`snapshot`); a snapshot that cannot be made
//! is refused `snapshot_failed`, and a run that moved the snapshot's HEAD `snapshot_moved`, never
//! as an exit status of the project's command. The commands
//! run as `exec` says: `maestro` is the kernel's own executable, `sh`, `git` and `test` the
//! system's root-owned files, on a fixed `PATH`. The flows lock is not held while the command runs:
//! it is dropped, and after the run everything is checked again under the lock, against the log
//! as it is then and at a fresh read of the clock, before anything is appended. A pass appends
//! `Completed`, the receipt, which spends the token. Anything else about the work appends
//! `Refused` with a code and keeps the token, so the caller can repair and complete again while
//! the lease holds. A completion an agent claims is never a receipt: only the command the kernel
//! ran, and its exit status, make one. Before the command runs, `complete` checks that the
//! receipt it would append fits an event line (the argv as JSON escapes it, the outputs, the
//! inputs), and refuses `receipt_too_large` otherwise, so a node is never wedged on a receipt
//! that can never be written.
//!
//! An observation's receipt is stamped with its run's start (`verify.ran_at`), and replay counts
//! its freshness from there (see `replay`), not from the append that came after the run.
//!
//! # Effects
//!
//! An effect node's command (`run`) acts on the world, so it runs at most once in an iteration.
//! `complete` checks its `preconditions` first: each a jq guard over the recorded state, bounded
//! (`guard`), evaluated with the lock released and the claim checked again after. When they all
//! hold, it appends `EffectStarted` under the lock, with the claim's inputs, then runs the
//! command. Exit 0 appends the receipt; anything else `Refused`. From `EffectStarted` on, the
//! effect is never run again over those inputs in its iteration, whatever happened after it (a
//! crash, a timeout, a failure, a second completion racing the first, which is refused
//! `effect_started`): every later completion, on the same token or a new claim's, runs the node's
//! `reconcile` instead. Reconcile exiting 0 appends the receipt, with the reconcile in `verify`;
//! anything else is refused `effect_unreconciled`. Two exceptions, both certain that the effect
//! did not act over its inputs: over new inputs (an upstream re-run with another value) it is a
//! new effect and runs; and an effect whose own command never started (`spawn_failed`: the
//! program is missing, say) withdraws its start, so the next completion runs it. A reconcile that
//! cannot start is refused `reconcile_spawn_failed`, which withdraws nothing: the effect may have
//! acted, so the next completion reconciles again.
//!
//! # Choose
//!
//! `choose` takes a choice node's claim and an edge. An edge the node does not declare is refused
//! `undeclared_edge`. A declared edge's jq guard is evaluated over the recorded state (the node's
//! inputs, see `replay::guard_input`), bounded, with the lock released; then everything is checked
//! again under the lock, as `complete` does. A guard that holds appends `Chosen`, with the digest
//! of the input it read, which spends the token; a guard that is false, fails or runs past its
//! timeout appends `Refused` (`guard_false`, `guard_error`, `guard_timeout`, and
//! `guard_input_too_large` or `guard_invalid` before it runs) and keeps the token.
//!
//! # Verdicts
//!
//! When a receipt settles a repeat's iteration (every body node done, or never to run), the
//! writer evaluates the repeat's `until` over the body's receipts and the params, bounded, with
//! the lock released, and appends `Guarded` with the verdict and the digest of its input, but
//! only if the repeat still awaits a verdict for that iteration over the same input. A verdict
//! that cannot be had (an error, a timeout) is not written: the repeat keeps awaiting it, and the
//! next write tries again. `complete` and `choose` do this after their receipt, and `claim`
//! before it takes a claim, so a verdict a crash left unwritten is written by the next claim.
//!
//! # The clock
//!
//! The writers take no clock from their caller. Each reads the wall clock ([`crate::clock`]), the
//! one the storage layer stamps every event's `at` with, under the flows lock and right before the
//! checks it serves: lease expiry, write-time freshness and the claim's inputs. A lease ends at
//! that read plus the node's lease. `complete` stamps `verify.ran_at` with a read taken as its
//! command starts, and after the run reads the clock again, under the lock, for every check before
//! the append; it never adds a measured duration to an earlier read (a monotonic clock stops while
//! the machine sleeps, so a run's end would fall behind the wall clock and a lease or an input
//! would be judged before its time). So no caller and no monotonic drift can make an observation
//! or a lease look fresher or less expired than the wall clock says.
//!
//! A wall clock that reads earlier than the instance's last event has stepped back. The write is
//! refused `clock_behind`, with nothing written, and goes on once the clock passes that event.
//! Judging at the last event's time instead would fail closed for the checks, but would stamp a
//! run's start and a lease's end later than the wall clock, making an observation younger and a
//! lease longer than they are; refusing never fails open.

use super::adoption::{Owners, owners};
use super::error::{KernelError, Refusal};
use super::events::{
    Chosen, Claimed, Completed, EffectStarted, Guarded, Heartbeat, KernelEvent, MapItemSpec, Owner, Performer, Refused,
    Started, VerifyRecord, digest, marker_digest,
};
use super::exec::{self, Feed, Limits, Ran, Search};
use super::fencing::{FencedActuator, FencedWriteOutcome, FencingError, FencingStore};
use super::guard::{self, GUARD_TIMEOUT, Judged};
use super::ir::{Class, Ir, Iteration, Node, RouteRef};
use super::replay::{Awaiting, Next, Reason, State, awaiting, guard_input, next_of, pinned, secs};
use super::snapshot;
use super::subflow::{
    check_child_write_fence, child_requires_write_set, child_spawn_owner_epoch, claim_map_item, expand_map,
    finalize_map_item, fold_map_state, parent_current_owner, parent_owner_epoch,
};
use super::writeset::verify_worktree_writes_auto;
use crate::FlowError;
use crate::clock;
use crate::ids::InstanceId;
use crate::ledger::{Appended, Ledger, WriteGuard, random_epoch};
use crate::log::{Log, MAX_LINE, MAX_NESTING, line_hash, nesting};
use jiff::{SignedDuration, Timestamp};
use maestro_core::session::{Audit, VerifiedSession};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// A claim's lease, in seconds, for a node that declares no `wait.heartbeat`.
pub const DEFAULT_LEASE_SECS: u64 = 600;

/// The longest lease, whatever a node's `wait.heartbeat` says.
pub const MAX_LEASE_SECS: u64 = 86_400;

/// The most bytes of outputs `complete` takes, serialized.
pub const MAX_OUTPUTS: usize = 64 << 10;

/// The most bytes a command may have once its params are filled in, all its words together.
pub const MAX_ARGV: usize = 256 << 10;

/// The longest token `complete` and `heartbeat` read. A real one is about 70 bytes.
pub const MAX_TOKEN: usize = 256;

/// A claim taken.
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    /// The single-use handle for `heartbeat` and `complete`. Only its sha256 is in the log.
    pub token: String,
    pub instance: InstanceId,
    pub node: String,
    pub iteration: Iteration,
    pub attempt: u32,
    pub lease_until: Timestamp,
    /// The input digests the claim is bound to.
    pub inputs: BTreeMap<String, String>,
    pub appended: Appended,
}

/// A lease extended.
#[derive(Debug, Clone, PartialEq)]
pub struct Beat {
    pub lease_until: Timestamp,
    pub appended: Appended,
}

/// What `complete` appended: the receipt, or a refusal that keeps the token.
#[derive(Debug, Clone, PartialEq)]
pub enum Completion {
    Completed {
        appended: Appended,
        verify: VerifyRecord,
        /// The command's standard error, for the caller; never written to the log.
        stderr: String,
        /// The `until` verdicts the receipt led to.
        verdicts: Vec<Verdict>,
    },
    Refused {
        appended: Appended,
        code: &'static str,
        reason: String,
        stderr: String,
    },
}

/// What `choose` appended: the edge, or a refusal that keeps the token.
#[derive(Debug, Clone, PartialEq)]
pub enum Choosing {
    Chosen {
        appended: Appended,
        edge: String,
        /// The digest of the input document the edge's guard held over.
        guard_digest: String,
        /// The `until` verdicts the choice led to.
        verdicts: Vec<Verdict>,
    },
    Refused {
        appended: Appended,
        code: &'static str,
        reason: String,
    },
}

/// An `until` verdict a write tried to record.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// `Guarded` appended.
    Recorded { repeat: String, iteration: u32, holds: bool, appended: Appended },
    /// Nothing appended: the repeat (when known) still awaits its verdict, and the next write
    /// tries again.
    Unrecorded { repeat: Option<String>, code: &'static str, reason: String },
}

/// The owner a session would be: its `SessionRef` and the digest of its marker.
pub(crate) fn owner(session: &VerifiedSession) -> Result<Owner, Refusal> {
    let marker = session.owner_marker().filter(|m| !m.is_empty()).ok_or(Refusal::NoOwnerMarker)?;
    Ok(Owner { session: session.session().clone(), marker_sha256: marker_digest(marker) })
}

/// Checks the common terminal write barrier under the flows lock.
pub(crate) fn check_writable(log: &Log, started: &Started) -> Result<(), KernelError> {
    if super::replay::latched(log, started)? {
        return Err(Refusal::InstanceTerminal { instance: log.instance.to_string() }.into());
    }
    Ok(())
}

/// The single append boundary for writes to an existing kernel instance.
pub(crate) fn append_writable(
    guard: &mut WriteGuard,
    instance: &InstanceId,
    seq: u64,
    event: crate::NewEvent,
) -> Result<Appended, KernelError> {
    let log = guard.log(instance)?;
    check_writable(&log, &pinned(&log)?)?;
    Ok(guard.append(instance, seq, event)?)
}

/// Refuses any session but the instance's current owner (`Started`'s, or the latest accepted
/// `Adopted`'s), with the same marker, and any write once the log records `Retired`. Returns who
/// owns the instance, as the log has it.
pub(crate) fn check_owner(
    log: &Log,
    started: &Started,
    instance: &InstanceId,
    session: &VerifiedSession,
) -> Result<Owners, KernelError> {
    check_writable(log, started)?;
    check_owner_only(log, started, instance, session)
}

fn check_owner_only(
    log: &Log,
    started: &Started,
    instance: &InstanceId,
    session: &VerifiedSession,
) -> Result<Owners, KernelError> {
    let me = owner(session)?;
    let owners = owners(log, started)?;
    if owners.retired.is_some() {
        return Err(FlowError::Retired { instance: instance.to_string() }.into());
    }
    let Some(owner) = &owners.owner else {
        return Err(Refusal::NoOwner { instance: instance.to_string() }.into());
    };
    if !same_owner(owner, &me) {
        return Err(Refusal::NotOwner { instance: instance.to_string() }.into());
    }
    Ok(owners)
}

/// Whether the stored owner is `me`: the same marker, and the same session once both are canonical
/// (BRO-3846). `me` was verified by this host's registry, so its T3 environment is this host's, and
/// a stored `t3:local/…` or `t3:-/…` alias of the same thread is the same owner. The marker still
/// has to match, so an alias never stands in for another thread or a recreated one.
pub(crate) fn same_owner(stored: &Owner, me: &Owner) -> bool {
    let host = me.session.environment.as_deref();
    stored.marker_sha256 == me.marker_sha256 && stored.session.canonical(host) == me.session.canonical(host)
}

/// The providers a `different_from` param may name (BRO-3828).
pub const PROVIDERS: [&str; 4] = ["claude", "codex", "gemini", "grok"];

/// The provider a verified harness runs: only a harness whose models are its own vendor's. `agy`
/// and any other harness can run several vendors' models, which no session attests, so they have
/// none and `different_from` refuses them.
pub fn provider_of(harness: &str) -> Option<&'static str> {
    match harness {
        "claude-code" => Some("claude"),
        "codex" => Some("codex"),
        "gemini" => Some("gemini"),
        "grok" => Some("grok"),
        _ => None,
    }
}

/// Normalizes any attested harness, provider account ID, model name, or provider name into its
/// canonical model-family vendor (`anthropic`, `openai`, `google`, `xai`) so different accounts on
/// the same vendor family can never satisfy `different_from(...)` (IR v11 P2).
/// Never assumes a multi-vendor harness (e.g. `holon`) is a single vendor without an attested model.
pub fn vendor_of(raw: &str) -> Option<&'static str> {
    let s = raw.trim().to_ascii_lowercase();
    if matches!(s.as_str(), "claude" | "claude-code" | "claudeagent" | "anthropic" | "anthropic-api")
        || s.starts_with("claude_")
        || s.starts_with("claude-")
        || s.contains("opus")
        || s.contains("sonnet")
        || s.contains("haiku")
    {
        return Some("anthropic");
    }
    if matches!(s.as_str(), "codex" | "openai" | "openai-api")
        || s.starts_with("codex_")
        || s.starts_with("codex-")
        || s.starts_with("gpt-")
        || s.starts_with("o1")
        || s.starts_with("o3")
        || s.starts_with("o4")
    {
        return Some("openai");
    }
    if matches!(s.as_str(), "gemini" | "gemini-vertex" | "antigravity" | "antigravity-personal" | "google")
        || s.starts_with("gemini_")
        || s.starts_with("gemini-")
    {
        return Some("google");
    }
    if matches!(s.as_str(), "grok" | "xai") || s.starts_with("grok_") || s.starts_with("grok-") {
        return Some("xai");
    }
    None
}

fn performer_vendor(perf: &Performer) -> Option<&'static str> {
    perf.provider
        .as_deref()
        .and_then(vendor_of)
        .or_else(|| perf.model.as_deref().and_then(vendor_of))
        .or_else(|| vendor_of(&perf.harness))
}

/// Resolves the live git HEAD commit SHA for a workspace directory if it is a git repository
/// (`.git` directly inside the directory, avoiding accidental walk-up from ephemeral tempdirs).
pub(crate) fn resolve_workspace_git_head(started: &Started, fallback_cwd: Option<&str>) -> Option<String> {
    let candidate = started
        .ir
        .workdir
        .as_deref()
        .and_then(|tpl| {
            let mut out = tpl.to_string();
            if let Some(obj) = started.params.as_object() {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        out = out.replace(&format!("{{{{params.{k}}}}}"), s);
                    }
                }
            }
            if out.contains("{{") { None } else { Some(out) }
        })
        .or_else(|| fallback_cwd.map(str::to_string))?;
    let path = std::path::Path::new(&candidate);
    if !path.is_dir() || !path.join(".git").exists() {
        return None;
    }
    let out = std::process::Command::new("git").args(["-C", &candidate, "rev-parse", "HEAD"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() { None } else { Some(sha) }
}

/// Checks `routing.tier: at_least(T)` strictly against the attested performer (falling back to the
/// claiming session when no explicit `performer_session` was named) and returns
/// [`Refusal::TierFloorViolated`].
fn check_tier_floor(
    started: &Started,
    node: &str,
    who: Option<&Performer>,
    session: &VerifiedSession,
) -> Result<(), Refusal> {
    let Some(required_tier) = started.ir.nodes.get(node).and_then(|n| n.class.launch()).and_then(|l| l.min_tier) else {
        return Ok(());
    };
    let effective = who.cloned().unwrap_or_else(|| performer(session));
    let Some(actual_str) = effective.tier.as_deref() else {
        return Err(Refusal::TierFloorViolated {
            node: node.to_string(),
            required: required_tier.as_str().to_string(),
            actual: "none".to_string(),
        });
    };
    let Some(actual_tier) = super::ir::Tier::parse(actual_str) else {
        return Err(Refusal::TierFloorViolated {
            node: node.to_string(),
            required: required_tier.as_str().to_string(),
            actual: actual_str.to_string(),
        });
    };
    if actual_tier < required_tier {
        return Err(Refusal::TierFloorViolated {
            node: node.to_string(),
            required: required_tier.as_str().to_string(),
            actual: actual_tier.as_str().to_string(),
        });
    }
    Ok(())
}

/// Checks lowered `ExecutionGraph@1` `write_scope` at node completion (P0 #1).
fn check_write_scope(held: &Held, outputs: &Value, cwd: &std::path::Path) -> Result<(), (&'static str, String)> {
    let Some(scope) = held.started.ir.nodes.get(&held.rec.node).and_then(|n| n.write_scope.as_ref()) else {
        return Ok(());
    };
    let mut changed: Vec<(String, bool)> = Vec::new();
    if let Some(arr) = outputs.get("changed_files").and_then(Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str() {
                changed.push((p.to_string(), false));
            }
        }
    }
    if let Some(arr) = outputs.get("deleted_files").and_then(Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str() {
                changed.push((p.to_string(), true));
            }
        }
    }
    if cwd.join(".git").exists() {
        let base_ref = scope.base_sha.as_deref().unwrap_or("HEAD");
        if let Ok(out) =
            std::process::Command::new("git").args(["diff", "--name-status", base_ref]).current_dir(cwd).output()
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let mut parts = line.split_whitespace();
                if let (Some(status), Some(path)) = (parts.next(), parts.next()) {
                    changed.push((path.to_string(), status.starts_with('D')));
                }
            }
        }
        if let Ok(out) =
            std::process::Command::new("git").args(["status", "--porcelain", "-uall"]).current_dir(cwd).output()
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.len() > 3 {
                    let status = &line[..2];
                    let path = line[3..].trim();
                    if !path.is_empty() {
                        changed.push((path.to_string(), status.contains('D')));
                    }
                }
            }
        }
    }
    let mut deleted_count: u32 = 0;
    for (raw_path, is_deleted) in &changed {
        let norm = super::writeset::normalize_pattern(raw_path)
            .map_err(|e| ("write_scope_violated", format!("changed file {raw_path:?} has invalid path: {e}")))?;
        if *is_deleted {
            deleted_count = deleted_count.saturating_add(1);
        }
        if scope.posture == "read_only" {
            return Err(("write_scope_violated", format!("read_only node {} modified file {norm:?}", held.rec.node)));
        }
        let allowed =
            scope.write_set.iter().any(|pat| super::writeset::patterns_intersect(&norm, pat).unwrap_or(false));
        if !allowed {
            return Err((
                "write_scope_violated",
                format!("node {} modified {norm:?} outside declared write_set {:?}", held.rec.node, scope.write_set),
            ));
        }
    }
    if let Some(max_del) = scope.max_deleted_files
        && deleted_count > max_del
    {
        return Err((
            "write_scope_violated",
            format!("node {} deleted {deleted_count} files, exceeding max_deleted_files ({max_del})", held.rec.node),
        ));
    }
    Ok(())
}

/// Checks lowered `ExecutionGraph@1` synthetic review gate (`min_review_score` + `verdict == "APPROVE"`) (P1 #4).
fn check_min_review_score(held: &Held, outputs: &Value) -> Result<(), (&'static str, String)> {
    let Some(min_score) = held.started.ir.nodes.get(&held.rec.node).and_then(|n| n.min_review_score) else {
        return Ok(());
    };
    let verdict = outputs.get("verdict").and_then(Value::as_str);
    if !verdict.is_some_and(|v| v.eq_ignore_ascii_case("APPROVE")) {
        return Err((
            "review_gate_failed",
            format!("review node {} requires outputs.verdict == \"APPROVE\", got {verdict:?}", held.rec.node),
        ));
    }
    let score = outputs.get("score").and_then(Value::as_f64);
    if !score.is_some_and(|s| s.is_finite() && s >= min_score) {
        return Err((
            "review_gate_failed",
            format!("review node {} requires outputs.score >= {min_score}, got {score:?}", held.rec.node),
        ));
    }
    Ok(())
}

/// `routing.provider: different_from(...)` and `routing.tier: at_least(T)` on `node` (BRO-3828 +
/// IR v11 P2), checked for `who`.
fn route(log: &Log, started: &Started, node: &str, who: Option<&Performer>) -> Result<(), String> {
    route_with_parent(log, None, started, node, who)
}

fn route_with_parent(
    log: &Log,
    parent_log: Option<&Log>,
    started: &Started,
    node: &str,
    who: Option<&Performer>,
) -> Result<(), String> {
    let launch = started.ir.nodes.get(node).and_then(|n| n.class.launch());
    let refs = launch.map_or(&[][..], |l| &l.different_from[..]);
    let min_tier = launch.and_then(|l| l.min_tier);

    // Enforce attested lineage ceiling & tier floor whenever `who` is supplied.
    if let Some(w) = who {
        if w.lineage.len() > maestro_core::session::MAX_PERFORMER_LINEAGE {
            return Err(format!(
                "performer lineage length {} exceeds max attested depth {}",
                w.lineage.len(),
                maestro_core::session::MAX_PERFORMER_LINEAGE
            ));
        }
        if let Some(req_tier) = min_tier {
            let actual = w.tier.as_deref().and_then(super::ir::Tier::parse);
            match actual {
                Some(t) if t >= req_tier => {}
                Some(t) => {
                    return Err(format!(
                        "tier_floor_violated: node {node} requires at least {}, got {}",
                        req_tier.as_str(),
                        t.as_str()
                    ));
                }
                None => {
                    return Err(format!(
                        "tier_floor_violated: node {node} requires at least {}, but performer attests no tier",
                        req_tier.as_str()
                    ));
                }
            }
        }
    }

    if refs.is_empty() {
        return Ok(());
    }
    let mut doc = None;
    let mut excluded = Vec::new();
    for r in refs {
        match r {
            RouteRef::Param { name } => {
                // `start` refused any other value (`check_params`), and params never change.
                let Some(p) = started.params.get(name).and_then(Value::as_str) else {
                    return Err(format!("params.{name} names no provider"));
                };
                // P2 #21: fail closed if param names an unknown provider rather than leaving raw.
                let Some(v) = vendor_of(p) else {
                    return Err(format!("params.{name} names unknown provider {p:?}"));
                };
                excluded.push((format!("params.{name}"), v.to_string()));
            }
            RouteRef::Node { node: m } => {
                if doc.is_none() {
                    doc = Some(guard_input(log, started, node).map_err(|e| e.to_string())?);
                }
                let is_map_or_subflow = started
                    .ir
                    .nodes
                    .get(m)
                    .is_some_and(|n| matches!(n.class, Class::Map { .. } | Class::Subflow { .. }));
                if is_map_or_subflow {
                    let Some(arr) = doc.as_ref().and_then(|d| d["nodes"][m.as_str()]["performers"].as_array()) else {
                        return Err(format!("the receipt of {m} records no performers list"));
                    };
                    // Empty map (0 items) excludes no providers; any completed child must be attested.
                    for (idx, perf) in arr.iter().enumerate() {
                        let prov = perf.get("provider").and_then(Value::as_str);
                        let model = perf.get("model").and_then(Value::as_str);
                        let harness = perf.get("harness").and_then(Value::as_str);
                        let Some(v) = prov
                            .and_then(vendor_of)
                            .or_else(|| model.and_then(vendor_of))
                            .or_else(|| harness.and_then(vendor_of))
                        else {
                            return Err(format!(
                                "child performer #{idx} of {m} records no attested provider (harness {harness:?})"
                            ));
                        };
                        excluded.push((format!("{m}[{idx}]"), v.to_string()));
                    }
                } else {
                    let perf = doc.as_ref().map(|d| &d["nodes"][m.as_str()]["performer"]);
                    let prov = perf.and_then(|p| p.get("provider")).and_then(Value::as_str);
                    let model = perf.and_then(|p| p.get("model")).and_then(Value::as_str);
                    let harness = perf.and_then(|p| p.get("harness")).and_then(Value::as_str);
                    let Some(v) = prov
                        .and_then(vendor_of)
                        .or_else(|| model.and_then(vendor_of))
                        .or_else(|| harness.and_then(vendor_of))
                    else {
                        return Err(format!("the receipt of {m} records no attested provider (harness {harness:?})"));
                    };
                    excluded.push((m.clone(), v.to_string()));
                }
            }
            RouteRef::Item { node: producer } => {
                // P1 #9: Per-item producer attribution resolves EXCLUSIVELY from attested kernel
                // receipts (`MapItemSettled`, `SubflowCompleted`, `SubflowFailed`, or node
                // `Completed` in this log or the parent map log) — NEVER from unattested flow
                // params! Excludes ALL attested performers recorded for that item.
                let item_key = started
                    .parent_ref
                    .as_ref()
                    .map(|pr| pr.item_key.as_str())
                    .or_else(|| started.params.get("item_key").and_then(Value::as_str));
                let mut found_performers: Vec<Performer> = Vec::new();
                for src_log in std::iter::once(log).chain(parent_log) {
                    for ev in &src_log.events {
                        if ev.kind == super::events::MapItemSettled::KIND
                            && let Ok(ms) = serde_json::from_value::<super::events::MapItemSettled>(ev.body.clone())
                            && ms.node == *producer
                            && item_key.is_none_or(|ik| ms.item_key == ik)
                        {
                            if !ms.performers.is_empty() {
                                found_performers.extend(ms.performers);
                            } else if let Some(p) = ms.performer {
                                found_performers.push(p);
                            }
                        } else if ev.kind == super::events::SubflowCompleted::KIND
                            && let Ok(sc) = serde_json::from_value::<super::events::SubflowCompleted>(ev.body.clone())
                            && sc.node == *producer
                            && item_key.is_none_or(|ik| sc.item_key == ik)
                        {
                            found_performers.extend(sc.performers);
                        } else if ev.kind == super::events::SubflowFailed::KIND
                            && let Ok(sf) = serde_json::from_value::<super::events::SubflowFailed>(ev.body.clone())
                            && sf.node == *producer
                            && item_key.is_none_or(|ik| sf.item_key == ik)
                        {
                            found_performers.extend(sf.performers);
                        }
                    }
                    // Fallback to direct `Completed` receipt on `producer` ONLY when `producer` is
                    // a node inside the same instance (never matching an unrelated item).
                    if found_performers.is_empty()
                        && std::ptr::eq(src_log, log)
                        && started.ir.nodes.contains_key(producer)
                    {
                        for ev in src_log.events.iter().rev() {
                            if ev.kind == Completed::KIND
                                && let Ok(c) = serde_json::from_value::<Completed>(ev.body.clone())
                                && c.node == *producer
                            {
                                if !c.performers.is_empty() {
                                    found_performers.extend(c.performers);
                                } else if let Some(p) = c.performer {
                                    found_performers.push(p);
                                }
                                break;
                            }
                        }
                    }
                    if !found_performers.is_empty() {
                        break;
                    }
                }
                if found_performers.is_empty() {
                    return Err(format!("item.{producer} records no attested producer provider"));
                }
                for p in &found_performers {
                    let Some(v) = performer_vendor(p) else {
                        return Err(format!("item.{producer} performer {} records no attested provider", p.harness));
                    };
                    excluded.push((format!("item.{producer}"), v.to_string()));
                }
            }
        }
    }
    let Some(who) = who else { return Ok(()) };
    let Some(mine) = performer_vendor(who) else {
        return Err(format!("the performer's harness {} has no attested provider", who.harness));
    };
    if let Some((from, _)) = excluded.iter().find(|(_, p)| p == mine) {
        return Err(format!("the performer's vendor {mine} matches the vendor of {from}"));
    }
    Ok(())
}

fn performer(session: &VerifiedSession) -> Performer {
    Performer {
        harness: session.harness().map_or("unknown", |h| h.as_str()).to_string(),
        model: session.model().map(str::to_string),
        session: Some(session.session().to_string()),
        provider: session.provider().map(str::to_string),
        tier: session.tier().map(str::to_string),
        node: session.node().map(|n| n.as_str().to_string()),
        lineage: session.lineage().to_vec(),
    }
}

/// A node's lease: its `wait.heartbeat`, or [`DEFAULT_LEASE_SECS`], at most [`MAX_LEASE_SECS`].
fn lease(node: &Node) -> SignedDuration {
    secs(node.class.wait().map_or(DEFAULT_LEASE_SECS, |w| w.heartbeat).min(MAX_LEASE_SECS))
}

fn until(now: Timestamp, lease: SignedDuration) -> Result<Timestamp, Refusal> {
    now.checked_add(lease).map_err(|_| Refusal::ClockOutOfRange)
}

/// A lease's end, never past the claim's cancel deadline.
fn capped(lease_until: Timestamp, cancel_at: Option<Timestamp>) -> Timestamp {
    cancel_at.map_or(lease_until, |at| lease_until.min(at))
}

/// The instance a token names, and the digest the log keeps of it.
fn parse_token(token: &str) -> Result<(InstanceId, String), Refusal> {
    if token.len() > MAX_TOKEN {
        return Err(Refusal::TokenMalformed);
    }
    let (instance, _) = token.rsplit_once('.').ok_or(Refusal::TokenMalformed)?;
    let instance = InstanceId::new(instance).map_err(|_| Refusal::TokenMalformed)?;
    Ok((instance, line_hash(token.as_bytes())))
}

/// A claim as the log has it now.
#[derive(Debug, Clone)]
struct ClaimRec {
    /// The `Claimed` event's position in the log.
    seq: u64,
    node: String,
    iteration: Iteration,
    attempt: u32,
    lease_until: Timestamp,
    /// When `cancel.after` ends the attempt.
    cancel_at: Option<Timestamp>,
    inputs: BTreeMap<String, String>,
    spent: bool,
    /// Parent `owner_epoch` recorded at child claim time (IR v10).
    owner_epoch: Option<u64>,
}

/// Every claim in an instance's log, folded in log order.
struct Claims {
    /// By token digest.
    recs: BTreeMap<String, ClaimRec>,
    /// The latest claim's token digest for each node and iteration.
    latest: BTreeMap<(String, Iteration), String>,
    /// Exact `(node, iteration, attempt)` -> token digest for monotonic attempt/token checks (D2).
    by_attempt: BTreeMap<(String, Iteration, u32), String>,
    /// Latest claim's token digest for each map item `(node, iteration, item_key)` (D2).
    latest_by_item: BTreeMap<(String, Iteration, String), String>,
    /// The effects started and not withdrawn, by node, iteration and inputs, with their attempt.
    effects: BTreeMap<(String, Iteration, BTreeMap<String, String>), u32>,
}

fn parse<T: DeserializeOwned>(log: &Log, seq: u64, kind: &str, body: &Value) -> Result<T, KernelError> {
    serde_json::from_value(body.clone()).map_err(|e| KernelError::Malformed {
        instance: log.instance.to_string(),
        seq,
        detail: format!("a {kind} body that does not parse ({e})"),
    })
}

fn stamp(log: &Log, seq: u64, text: &str) -> Result<Timestamp, KernelError> {
    text.parse().map_err(|_| KernelError::Malformed {
        instance: log.instance.to_string(),
        seq,
        detail: format!("{text} is not a timestamp"),
    })
}

/// The wall clock, read now, for the checks a write makes against `log`: refused `clock_behind`
/// when it reads earlier than the log's last event (see the module docs).
pub(crate) fn wall(log: &Log) -> Result<Timestamp, KernelError> {
    let now = clock::now();
    let Some(last) = log.events.last() else { return Ok(now) };
    let at = stamp(log, last.seq, &last.at)?;
    if now < at {
        return Err(Refusal::ClockBehind { now: now.to_string(), at: last.at.clone() }.into());
    }
    Ok(now)
}

impl Claims {
    /// A `Claimed` counts only with an attempt above its node's last one. A `Heartbeat` moves
    /// the lease of the latest claim of its node and iteration, and a `Completed` or `Chosen`
    /// spends that claim, each only when it is for the claim's attempt. An `EffectStarted` stands
    /// for its node, iteration and inputs unless a `Refused` with code `spawn_failed` for its
    /// attempt withdraws it (the command never started). A receipt need not clear it: a done node
    /// is claimed again only over new inputs, which no start stands for.
    fn fold(log: &Log) -> Result<Claims, KernelError> {
        let mut claims = Claims {
            recs: BTreeMap::new(),
            latest: BTreeMap::new(),
            by_attempt: BTreeMap::new(),
            latest_by_item: BTreeMap::new(),
            effects: BTreeMap::new(),
        };
        for e in &log.events {
            match e.kind.as_str() {
                Claimed::KIND => {
                    let c: Claimed = parse(log, e.seq, &e.kind, &e.body)?;
                    let key = (c.node.clone(), c.iteration.clone());
                    let last = claims.latest_of(&key).map_or(0, |r| r.attempt);
                    if c.attempt <= last {
                        continue;
                    }
                    let lease_until = stamp(log, e.seq, &c.lease_until)?;
                    let cancel_at = c.cancel_at.as_deref().map(|at| stamp(log, e.seq, at)).transpose()?;
                    if let Some(ik) = c.inputs.get("__map_item_key") {
                        claims
                            .latest_by_item
                            .insert((c.node.clone(), c.iteration.clone(), ik.clone()), c.token_sha256.clone());
                    }
                    claims.by_attempt.insert((c.node.clone(), c.iteration.clone(), c.attempt), c.token_sha256.clone());
                    let rec = ClaimRec {
                        seq: e.seq,
                        node: c.node,
                        iteration: c.iteration,
                        attempt: c.attempt,
                        lease_until,
                        cancel_at,
                        inputs: c.inputs,
                        spent: false,
                        owner_epoch: c.owner_epoch,
                    };
                    claims.latest.insert(key, c.token_sha256.clone());
                    claims.recs.insert(c.token_sha256, rec);
                }
                Heartbeat::KIND => {
                    let h: Heartbeat = parse(log, e.seq, &e.kind, &e.body)?;
                    let lease_until = stamp(log, e.seq, &h.lease_until)?;
                    if let Some(sha) = claims.by_attempt.get(&(h.node, h.iteration, h.attempt)).cloned()
                        && let Some(rec) = claims.recs.get_mut(&sha)
                    {
                        rec.lease_until = lease_until;
                    }
                }
                Completed::KIND => {
                    let c: Completed = parse(log, e.seq, &e.kind, &e.body)?;
                    if let Some(sha) = claims.by_attempt.get(&(c.node, c.iteration, c.attempt)).cloned()
                        && let Some(rec) = claims.recs.get_mut(&sha)
                    {
                        rec.spent = true;
                    }
                }
                Chosen::KIND => {
                    let c: Chosen = parse(log, e.seq, &e.kind, &e.body)?;
                    if let Some(sha) = claims.by_attempt.get(&(c.node, c.iteration, c.attempt)).cloned()
                        && let Some(rec) = claims.recs.get_mut(&sha)
                    {
                        rec.spent = true;
                    }
                }
                super::events::SubflowCompleted::KIND => {
                    let sc: super::events::SubflowCompleted = parse(log, e.seq, &e.kind, &e.body)?;
                    for rec in claims.recs.values_mut() {
                        let map_match = rec.inputs.get("__map_item_key").map(String::as_str)
                            == Some(sc.item_key.as_str())
                            && rec.inputs.get("__map_child_instance").map(String::as_str)
                                == Some(sc.child_instance.as_str());
                        let subflow_match = rec.inputs.get("__subflow_child_instance").map(String::as_str)
                            == Some(sc.child_instance.as_str());
                        if rec.node == sc.node && rec.iteration == sc.iteration && (map_match || subflow_match) {
                            rec.spent = true;
                        }
                    }
                }
                super::events::SubflowFailed::KIND => {
                    let sf: super::events::SubflowFailed = parse(log, e.seq, &e.kind, &e.body)?;
                    for rec in claims.recs.values_mut() {
                        let map_match = rec.inputs.get("__map_item_key").map(String::as_str)
                            == Some(sf.item_key.as_str())
                            && rec.inputs.get("__map_child_instance").map(String::as_str)
                                == Some(sf.child_instance.as_str());
                        let subflow_match = rec.inputs.get("__subflow_child_instance").map(String::as_str)
                            == Some(sf.child_instance.as_str());
                        if rec.node == sf.node && rec.iteration == sf.iteration && (map_match || subflow_match) {
                            rec.spent = true;
                        }
                    }
                }
                super::events::Superseded::KIND => {
                    let sup: super::events::Superseded = parse(log, e.seq, &e.kind, &e.body)?;
                    for rec in claims.recs.values_mut() {
                        if rec.node == sup.node
                            && rec.iteration == sup.iteration
                            && rec.inputs.get("__map_item_key").map(String::as_str) == Some(sup.item_key.as_str())
                            && rec.inputs.get("__map_child_instance").map(String::as_str)
                                == Some(sup.child_instance.as_str())
                        {
                            rec.spent = true;
                        }
                    }
                }
                EffectStarted::KIND => {
                    let started: EffectStarted = parse(log, e.seq, &e.kind, &e.body)?;
                    claims.effects.insert((started.node, started.iteration, started.inputs), started.attempt);
                }
                Refused::KIND => {
                    let r: Refused = parse(log, e.seq, &e.kind, &e.body)?;
                    if r.code == "spawn_failed" {
                        claims.effects.retain(|(node, iteration, _), attempt| {
                            !(*node == r.node && *iteration == r.iteration && *attempt == r.attempt)
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(claims)
    }
    fn latest_of(&self, key: &(String, Iteration)) -> Option<&ClaimRec> {
        self.latest.get(key).and_then(|sha| self.recs.get(sha))
    }
}

/// A claim that holds its node at `now`, as [`claim`] judges `already_claimed`: the latest claim of
/// its node and iteration, not spent, its lease not ended.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Live {
    pub node: String,
    pub iteration: Iteration,
    /// Its `Claimed` event's position: a claim before the owner's epoch is a former owner's.
    pub seq: u64,
    pub lease_until: Timestamp,
    pub inputs: BTreeMap<String, String>,
}

/// Every claim that holds its node at `now` (see [`Live`]).
pub(crate) fn live_claims(log: &Log, now: Timestamp) -> Result<Vec<Live>, KernelError> {
    let claims = Claims::fold(log)?;
    let live =
        claims.latest.values().filter_map(|sha| claims.recs.get(sha)).filter(|r| !r.spent && now < r.lease_until);
    Ok(live
        .map(|r| Live {
            node: r.node.clone(),
            iteration: r.iteration.clone(),
            seq: r.seq,
            lease_until: r.lease_until,
            inputs: r
                .inputs
                .iter()
                .filter(|(k, _)| !is_internal_claim_key(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        })
        .collect())
}

/// A node's current iteration and inputs as `next` reports them, and its state when it is not
/// enabled. `None` when the node is done.
fn current<'n>(next: &'n Next, node: &str) -> Option<(&'n Iteration, &'n BTreeMap<String, String>, Option<State>)> {
    if let Some(e) = next.enabled.iter().find(|e| e.node == node) {
        return Some((&e.iteration, &e.inputs, None));
    }
    next.pending.get(node).map(|s| (&s.iteration, &s.inputs, Some(s.state)))
}

fn state_name(state: Option<State>) -> String {
    let name = state.and_then(|s| serde_json::to_value(s).ok()).and_then(|v| v.as_str().map(str::to_string));
    name.unwrap_or_else(|| "done".to_string())
}

/// Takes a claim on `node` of `instance`, owned by `session`. See the module docs.
///
/// **Needs a guard host**: a write that evaluates a guard (a choice's edge, an effect's
/// preconditions, an `until` verdict) is refused `guard_host_missing` unless the process called
/// [`guard_entry`](super::guard_entry) first in `main` (see `guard`).
pub fn claim(
    ledger: &mut Ledger,
    session: &VerifiedSession,
    instance: &InstanceId,
    node: &str,
) -> Result<Claim, KernelError> {
    claim_as(ledger, session, instance, node, None)
}

/// Returns `true` ONLY for the 3 exact internal claim metadata keys bound by the kernel for
/// `Class::Map` and `Class::Subflow` claims (Round 5 Finding #1: never prefix-strip user node names
/// like `__subflow_seed`).
pub(crate) fn is_internal_claim_key(k: &str) -> bool {
    matches!(k, "__map_item_key" | "__map_child_instance" | "__subflow_child_instance")
}

/// Walks the `parent_ref` chain upward from `instance` (bounded by `MAX_SUBFLOW_DEPTH + 1` hops),
/// failing closed on any lock timeout, retirement, or read error so transient contention can never
/// truncate the ancestor lock set (Round 6 Finding #5).
fn collect_ancestor_chain(ledger: &Ledger, instance: &InstanceId) -> Result<Vec<InstanceId>, KernelError> {
    let mut ancestors = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    seen.insert(instance.as_str().to_string());
    let mut cursor = instance.clone();
    for _ in 0..=super::ir::MAX_SUBFLOW_DEPTH + 1 {
        let g = ledger.lock_instance(&cursor)?;
        let log = g.log(&cursor)?;
        let started = pinned(&log)?;
        drop(g);
        let Some(pr) = started.parent_ref else {
            break;
        };
        let pid = InstanceId::new(&pr.parent_instance).map_err(|_| Refusal::ChildFenced {
            child: instance.to_string(),
            code: "invalid_parent_ref",
            detail: format!("invalid parent instance id {:?}", pr.parent_instance),
        })?;
        if !seen.insert(pid.as_str().to_string()) {
            return Err(Refusal::ChildFenced {
                child: instance.to_string(),
                code: "invalid_parent_ref",
                detail: format!("cyclic parent_ref chain through {pid}"),
            }
            .into());
        }
        ancestors.push(pid.clone());
        cursor = pid;
    }
    Ok(ancestors)
}

/// Locks `instance`, every ancestor in its `parent_ref` chain, and an optional `child` instance
/// atomically in strict canonical lexicographic order (Wave 0 D9 + D12 + Round 6 Finding #5).
fn lock_instance_with_ancestors<'a>(
    ledger: &'a Ledger,
    instance: &InstanceId,
    extra_child: Option<&InstanceId>,
) -> Result<WriteGuard<'a>, KernelError> {
    let ancestors = collect_ancestor_chain(ledger, instance)?;
    if ancestors.is_empty() && extra_child.is_none() {
        return Ok(ledger.lock_instance(instance)?);
    }
    let mut refs: Vec<&InstanceId> = Vec::with_capacity(ancestors.len() + 2);
    refs.push(instance);
    for a in &ancestors {
        refs.push(a);
    }
    if let Some(c) = extra_child {
        refs.push(c);
    }
    Ok(ledger.lock_instances(&refs)?)
}

/// Locks `instance` and every ancestor in its `parent_ref` chain in canonical lexicographic order.
fn lock_instance_or_parent<'a>(ledger: &'a Ledger, instance: &InstanceId) -> Result<WriteGuard<'a>, KernelError> {
    lock_instance_with_ancestors(ledger, instance, None)
}

/// Refreshes `open_index.json` when an instance reaches terminal state (MUST be called AFTER
/// releasing any per-instance lock AND after `settled()` has run, verifying zero pending repeat
/// `until` verdicts so repeats awaiting a verdict are never hidden — Finding #9).
fn maybe_mark_terminal_in_open_index(ledger: &Ledger, instance: &InstanceId) {
    let Ok(guard) = ledger.lock_instance(instance) else {
        return;
    };
    let Ok(log) = guard.log(instance) else {
        return;
    };
    let Ok(started) = pinned(&log) else {
        return;
    };
    let Ok(now) = wall(&log) else {
        return;
    };
    let no_pending_verdicts = awaiting(&log, &started).is_ok_and(|v| v.is_empty());
    let no_dead_letters = !super::stop::has_unacknowledged_dead_letters(&log);
    let terminal = no_pending_verdicts
        && no_dead_letters
        && next_of(&log, &started, now).is_ok_and(|next| {
            next.enabled.is_empty()
                && next.pending.values().all(|n| {
                    matches!(
                        n.state,
                        super::replay::State::Done | super::replay::State::Exhausted | super::replay::State::Failed
                    )
                })
        });
    let owners = super::adoption::owners(&log, &started).ok();
    let owner_session = owners.as_ref().and_then(|o| o.owner.as_ref().map(|ow| ow.session.to_string()));
    let owner_marker = owners.as_ref().and_then(|o| o.owner.as_ref().map(|ow| ow.marker_sha256.clone()));
    drop(guard);
    if terminal {
        ledger.open_index_upsert(instance, owner_session, owner_marker, true, false);
    }
}

/// [`claim`], naming the session that will do the work (BRO-3828): `performer`, which the caller
/// has resolved as the owner's attested child (`SurfaceRegistry::performer`). The claim records it,
/// and a node that routes by `different_from` refuses it here, `routing_violated`: an early check,
/// not a binding, since the completion names its performer again. With none, the claim records
/// the owner, and such a node checks only that its arguments resolve.
pub fn claim_as(
    ledger: &mut Ledger,
    session: &VerifiedSession,
    instance: &InstanceId,
    node: &str,
    performer_session: Option<&VerifiedSession>,
) -> Result<Claim, KernelError> {
    // A verdict a crash left unwritten is written first, so what waits on it can be claimed.
    let verdicts = settle(ledger, session, instance)?;
    let mut guard = lock_instance_or_parent(ledger, instance)?;
    let log = guard.log(instance)?;
    let started = pinned(&log)?;
    if verdicts.iter().any(|v| matches!(v, Verdict::Recorded { .. })) {
        check_writable(&log, &started)?;
        if started.parent_ref.is_none() {
            check_owner_only(&log, &started, instance, session)?;
        }
    } else if started.parent_ref.is_none() {
        check_owner(&log, &started, instance, session)?;
    } else {
        check_writable(&log, &started)?;
    }
    let child_claim_epoch = check_child_fence_in_guard(&guard, &log, &started, session, None, false)?;
    let now = wall(&log)?;
    let Some(n) = started.ir.nodes.get(node) else {
        return Err(Refusal::UnknownNode { node: node.to_string() }.into());
    };
    if matches!(n.class, Class::Human { .. }) {
        return Err(Refusal::NotClaimable { node: node.to_string(), class: n.class.name().to_string() }.into());
    }
    let next = next_of(&log, &started, now)?;
    let Some(enabled) = next.enabled.iter().find(|e| e.node == node) else {
        // Replay projects a node whose attempts all ended without a receipt as failed.
        let exhausted = next.pending.get(node).and_then(|s| {
            s.unmet.iter().find_map(|r| match r {
                Reason::AttemptsExhausted { attempts } => Some(*attempts),
                _ => None,
            })
        });
        if let Some(attempts) = exhausted {
            return Err(Refusal::AttemptsExhausted { node: node.to_string(), attempts }.into());
        }
        let state = state_name(next.pending.get(node).map(|s| s.state));
        return Err(Refusal::NotEnabled { node: node.to_string(), state }.into());
    };
    let who = performer_session.map(performer);
    check_tier_floor(&started, node, who.as_ref(), session)?;
    if let Err(detail) = route(&log, &started, node, who.as_ref()) {
        return Err(Refusal::RoutingViolated { node: node.to_string(), detail }.into());
    }
    if let Some(pr) = &started.parent_ref
        && let Ok(pid) = InstanceId::new(&pr.parent_instance)
        && let Ok(plog) = guard.log(&pid)
        && let Err(detail) = route_with_parent(&log, Some(&plog), &started, node, who.as_ref())
    {
        return Err(Refusal::RoutingViolated { node: node.to_string(), detail }.into());
    }

    // Item #13 + Round 5 Finding #1: For non-Map nodes (including standalone `Class::Subflow`),
    // refuse a duplicate live claim BEFORE touching/spawning any child, stripping ONLY the 3 exact
    // kernel-internal metadata keys!
    if !matches!(&n.class, Class::Map { .. }) {
        let pre_claims = Claims::fold(&log)?;
        if let Some(p) = pre_claims.latest_of(&(node.to_string(), enabled.iteration.clone())) {
            let prior_inputs_clean: BTreeMap<String, String> = p
                .inputs
                .iter()
                .filter(|(k, _)| !is_internal_claim_key(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !p.spent && now < p.lease_until && prior_inputs_clean == enabled.inputs {
                return Err(
                    Refusal::AlreadyClaimed { node: node.to_string(), lease_until: p.lease_until.to_string() }.into()
                );
            }
        }
    }

    let lock_with_ancestor = |child: &InstanceId| -> Result<WriteGuard<'_>, KernelError> {
        lock_instance_with_ancestors(ledger, instance, Some(child))
    };

    // Wire `Class::Subflow` directly into normal kernel `claim_as` (Spec §D1 Wave 0 D1 + Item #13 +
    // Round 5 Finding #2): hold full ancestor chain + `(instance, child)` atomically, re-verify
    // ancestor fence AND enabled/live-claim/retry state AFTER lock handoff before spawning child!
    // Never spawn a second unfenced child after a parent lease expires: resume the existing
    // in-flight child idempotently, and refuse new retry children until any prior failed or
    // superseded child is quiesced.
    let mut subflow_child_meta: Option<String> = None;
    if matches!(&n.class, Class::Subflow { .. }) {
        let caller_owner = owner(session)?;
        let perf = who.clone().unwrap_or_else(|| performer(session));
        let pre_sf = super::subflow::fold_map_state(&log, node, &enabled.iteration);
        if !pre_sf.failed_unquiesced.is_empty() || !pre_sf.superseded_unquiesced.is_empty() {
            return Err(Refusal::ChildFenced {
                child: instance.to_string(),
                code: "quiescence_required",
                detail: format!("standalone subflow {node:?} has an unquiesced prior child"),
            }
            .into());
        }
        let retry_attempt = if let Some(active) = pre_sf.in_flight.get("__subflow__") {
            active.retry_attempt
        } else {
            pre_sf.failed_attempts.get("__subflow__").map_or(0, Vec::len) as u32
        };
        let target_child =
            super::subflow::child_instance_id(instance, node, &enabled.iteration, 0, "__subflow__", retry_attempt)
                .map_err(|e| Refusal::ChildFenced {
                    child: instance.to_string(),
                    code: e.code(),
                    detail: e.to_string(),
                })?;
        drop(guard);
        guard = lock_with_ancestor(&target_child)?;
        let post_log = guard.log(instance)?;
        check_child_fence_in_guard(&guard, &post_log, &started, session, None, false)?;
        let post_now = wall(&post_log)?;
        let post_next = next_of(&post_log, &started, post_now)?;
        let Some(post_en) = post_next.enabled.iter().find(|e| e.node == node) else {
            let state = state_name(post_next.pending.get(node).map(|s| s.state));
            return Err(Refusal::NotEnabled { node: node.to_string(), state }.into());
        };
        if post_en.iteration != enabled.iteration || post_en.inputs != enabled.inputs {
            return Err(Refusal::InputsChanged { node: node.to_string() }.into());
        }
        let post_claims = Claims::fold(&post_log)?;
        if let Some(p) = post_claims.latest_of(&(node.to_string(), enabled.iteration.clone())) {
            let clean: BTreeMap<String, String> = p
                .inputs
                .iter()
                .filter(|(k, _)| !is_internal_claim_key(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !p.spent && post_now < p.lease_until && clean == enabled.inputs {
                return Err(
                    Refusal::AlreadyClaimed { node: node.to_string(), lease_until: p.lease_until.to_string() }.into()
                );
            }
        }
        let post_sf = super::subflow::fold_map_state(&post_log, node, &enabled.iteration);
        if !post_sf.failed_unquiesced.is_empty() || !post_sf.superseded_unquiesced.is_empty() {
            return Err(Refusal::ChildFenced {
                child: instance.to_string(),
                code: "quiescence_required",
                detail: format!("standalone subflow {node:?} has an unquiesced prior child"),
            }
            .into());
        }
        let post_retry = if let Some(active) = post_sf.in_flight.get("__subflow__") {
            active.retry_attempt
        } else {
            post_sf.failed_attempts.get("__subflow__").map_or(0, Vec::len) as u32
        };
        if post_retry != retry_attempt {
            return Err(Refusal::NotEnabled { node: node.to_string(), state: "waiting".to_string() }.into());
        }
        let (cid, _epoch) = super::subflow::claim_subflow(
            &mut guard,
            instance,
            node,
            enabled.iteration.clone(),
            retry_attempt,
            Some(perf),
            &caller_owner,
        )
        .map_err(|e| Refusal::ChildFenced {
            child: instance.to_string(),
            code: e.code(),
            detail: e.to_string(),
        })?;
        subflow_child_meta = Some(cid.to_string());
    }

    // Wire `Class::Map` directly into normal kernel `claim_as`: expand `over:` on first claim (and
    // re-expand via `supersede_stale_items` whenever upstream input digests drift — Round 5
    // Finding #3!), reap expired/cancelled in-flight items under transitive ancestor lock with
    // fence re-verification, adopt Crash-Point-B orphans (after FailFast check), pick the next
    // eligible item in preserved `item_order`, acquire transitive lock with TOCTOU + fence
    // re-verification, and bind!
    let mut map_claim_meta: Option<(String, String)> = None;
    if let Class::Map {
        over, item_key: item_key_expr, item_retry_max, on_item_failure, ready_when, stagger_secs, ..
    } = &n.class
    {
        let caller_owner = owner(session)?;
        let cur_state = fold_map_state(&log, node, &enabled.iteration);
        // Wave 1 P1: Enforce `stagger_secs` between sibling map spawns!
        if let Some(stagger) = stagger_secs
            && *stagger > 0
            && let Some(last_at) = &cur_state.last_started_at
            && let Ok(last_ts) = last_at.parse::<Timestamp>()
        {
            let elapsed = now.duration_since(last_ts).as_secs();
            if elapsed < *stagger as i64 {
                let remaining = (*stagger as i64 - elapsed).max(1) as u64;
                return Err(Refusal::StaggerWaiting { node: node.to_string(), retry_after_secs: remaining }.into());
            }
        }
        if cur_state.latest_epoch.is_none() {
            let doc = guard_input(&log, &started, node)?;
            let specs = extract_map_items(&doc, over, item_key_expr).map_err(|detail| Refusal::ChildFenced {
                child: instance.to_string(),
                code: "invalid_map_expansion",
                detail,
            })?;
            expand_map(
                &mut guard,
                instance,
                node,
                enabled.iteration.clone(),
                specs,
                enabled.inputs.clone(),
                &caller_owner,
            )
            .map_err(|e| Refusal::ChildFenced {
                child: instance.to_string(),
                code: e.code(),
                detail: e.to_string(),
            })?;
        } else if cur_state.expanded_inputs != enabled.inputs {
            // Round 5 Finding #3: Upstream inputs changed since the last MapExpanded epoch —
            // re-expand cleanly via `supersede_stale_items`, preserving unchanged completed items
            // and superseding stale/removed active items under the new `map_epoch` + `inputs`!
            let doc = guard_input(&log, &started, node)?;
            let specs = extract_map_items(&doc, over, item_key_expr).map_err(|detail| Refusal::ChildFenced {
                child: instance.to_string(),
                code: "invalid_map_expansion",
                detail,
            })?;
            super::subflow::supersede_stale_items(
                &mut guard,
                instance,
                node,
                enabled.iteration.clone(),
                specs,
                enabled.inputs.clone(),
                &caller_owner,
            )
            .map_err(|e| Refusal::ChildFenced {
                child: instance.to_string(),
                code: e.code(),
                detail: e.to_string(),
            })?;
        }
        // D1 + Finding #3 + Round 4 nested fencing: Reap expired/cancelled in-flight items while
        // holding `(ancestor?, instance, child)` atomically and re-verifying ancestor fence!
        {
            let pre_log = guard.log(instance)?;
            let pre_claims = Claims::fold(&pre_log)?;
            let pre_st = fold_map_state(&pre_log, node, &enabled.iteration);
            let expired_items: Vec<(String, String, &'static str)> = pre_st
                .in_flight
                .iter()
                .filter_map(|(k, started_ev)| {
                    let latest_sha =
                        pre_claims.latest_by_item.get(&(node.to_string(), enabled.iteration.clone(), k.clone()))?;
                    let rec = pre_claims.recs.get(latest_sha)?;
                    if !rec.spent && rec.cancel_at.is_some_and(|at| now >= at) {
                        Some((k.clone(), started_ev.child_instance.clone(), "claim_cancelled"))
                    } else if !rec.spent && now >= rec.lease_until {
                        Some((k.clone(), started_ev.child_instance.clone(), "claim_lease_expired"))
                    } else {
                        None
                    }
                })
                .collect();
            for (ik, cid_str, reason) in expired_items {
                if let Ok(cid) = InstanceId::new(&cid_str) {
                    drop(guard);
                    let mut pair_guard = lock_with_ancestor(&cid)?;
                    let pair_log = pair_guard.log(instance)?;
                    check_child_fence_in_guard(&pair_guard, &pair_log, &started, session, None, false)?;
                    let _ = super::subflow::reap_expired_map_item(
                        &mut pair_guard,
                        instance,
                        node,
                        enabled.iteration.clone(),
                        &ik,
                        &cid,
                        reason,
                        enabled.inputs.clone(),
                        &caller_owner,
                    );
                    drop(pair_guard);
                    guard = lock_instance_or_parent(ledger, instance)?;
                    let post_reap_fence_log = guard.log(instance)?;
                    check_child_fence_in_guard(&guard, &post_reap_fence_log, &started, session, None, false)?;
                }
            }
        }
        // Check if reaping settled the map node (e.g., last finished child or CollectAll aggregate!).
        {
            let after_reap_log = guard.log(instance)?;
            let after_reap_next = next_of(&after_reap_log, &started, now)?;
            if !after_reap_next.enabled.iter().any(|e| e.node == node) {
                let state = state_name(after_reap_next.pending.get(node).map(|s| s.state));
                return Err(Refusal::NotEnabled { node: node.to_string(), state }.into());
            }
            // Item #4: Under FailFast, if reaping already exhausted any item, refuse immediately
            // BEFORE adopting any Crash-Point-B orphan sibling!
            let post_reap_claims = Claims::fold(&after_reap_log)?;
            let post_reap_st = fold_map_state(&after_reap_log, node, &enabled.iteration);
            if matches!(on_item_failure, super::ir::OnItemFailure::FailFast)
                && post_reap_st.items.keys().any(|ik| {
                    !post_reap_st.completed.contains_key(ik)
                        && post_reap_st.failed_attempts.get(ik).map_or(0, Vec::len) as u32 > *item_retry_max
                })
            {
                return Err(Refusal::AttemptsExhausted { node: node.to_string(), attempts: *item_retry_max }.into());
            }
            // Additional #4 + P1 #13 (crash recovery): If a crash happened between `SubflowQuiesced`
            // and `CollectAll`/`DeadLetter` aggregate `Completed`, settle it now!
            if matches!(on_item_failure, super::ir::OnItemFailure::CollectAll | super::ir::OnItemFailure::DeadLetter)
                && post_reap_st.in_flight.is_empty()
                && post_reap_st.failed_unquiesced.is_empty()
                && post_reap_st.superseded_unquiesced.is_empty()
                && super::subflow::maybe_settle_map_aggregate(
                    &mut guard,
                    instance,
                    node,
                    enabled.iteration.clone(),
                    enabled.inputs.clone(),
                )
                .unwrap_or(false)
            {
                return Err(Refusal::NotEnabled { node: node.to_string(), state: "done".to_string() }.into());
            }
            // Additional #1: Adopt Crash-Point-B orphan (`in_flight` item with NO parent `Claimed`
            // record in `latest_by_item`, caused by a crash between `SubflowStarted` and `Claimed`).
            for k in &post_reap_st.item_order {
                if let Some(started_ev) = post_reap_st.in_flight.get(k) {
                    let has_live_claim = post_reap_claims
                        .latest_by_item
                        .get(&(node.to_string(), enabled.iteration.clone(), k.clone()))
                        .and_then(|sha| post_reap_claims.recs.get(sha))
                        .is_some_and(|rec| {
                            !rec.spent
                                && rec.inputs.get("__map_child_instance").map(String::as_str)
                                    == Some(started_ev.child_instance.as_str())
                        });
                    if !has_live_claim {
                        map_claim_meta = Some((k.clone(), started_ev.child_instance.clone()));
                        break;
                    }
                }
            }
        }
        let perf = who.clone().unwrap_or_else(|| performer(session));
        let mut last_err: Option<super::subflow::SubflowError> = None;
        let mut attempts_loop = 0usize;
        // Finding #4 + #6 + #10: Indexed pre-filter in preserved `item_order` + TOCTOU re-verify
        // loop under canonical pair lock.
        while map_claim_meta.is_none() {
            attempts_loop += 1;
            let refreshed_log = guard.log(instance)?;
            let st = fold_map_state(&refreshed_log, node, &enabled.iteration);
            if st.items.is_empty() {
                return Err(Refusal::NotEnabled { node: node.to_string(), state: "done".to_string() }.into());
            }
            let mut any_exhausted = false;
            for k in &st.item_order {
                if !st.completed.contains_key(k)
                    && st.failed_attempts.get(k).map_or(0, Vec::len) as u32 > *item_retry_max
                {
                    any_exhausted = true;
                }
            }
            if matches!(on_item_failure, super::ir::OnItemFailure::FailFast) && any_exhausted {
                return Err(Refusal::AttemptsExhausted { node: node.to_string(), attempts: *item_retry_max }.into());
            }

            let map_epoch = st.latest_epoch.unwrap_or(0);
            let mut chosen: Option<(String, u32, InstanceId)> = None;
            let mut skipped_by_conflict = false;
            for k in &st.item_order {
                let Some(item_spec) = st.items.get(k) else {
                    continue;
                };
                if st.completed.contains_key(k) || st.in_flight.contains_key(k) {
                    continue;
                }
                let fails = st.failed_attempts.get(k).map_or(0, Vec::len) as u32;
                if fails > *item_retry_max {
                    continue;
                }
                if st.failed_unquiesced.values().any(|f| f.item_key == *k) {
                    skipped_by_conflict = true;
                    continue;
                }
                if matches!(ready_when, Some(super::ir::ReadyWhen::DisjointWrites)) && !item_spec.write_set.is_empty() {
                    let conflict = st.in_flight.values().any(|a| {
                        super::writeset::write_sets_intersect(&item_spec.write_set, &a.write_set).unwrap_or(true)
                    }) || st.superseded_unquiesced.keys().any(|cid| {
                        st.started_by_child.get(cid).is_some_and(|o| {
                            super::writeset::write_sets_intersect(&item_spec.write_set, &o.write_set).unwrap_or(true)
                        })
                    }) || st.failed_unquiesced.keys().any(|cid| {
                        st.started_by_child.get(cid).is_some_and(|o| {
                            super::writeset::write_sets_intersect(&item_spec.write_set, &o.write_set).unwrap_or(true)
                        })
                    });
                    if conflict {
                        skipped_by_conflict = true;
                        continue;
                    }
                }
                let target_child =
                    super::subflow::child_instance_id(instance, node, &enabled.iteration, map_epoch, k, fails)
                        .map_err(|e| Refusal::ChildFenced {
                            child: instance.to_string(),
                            code: e.code(),
                            detail: e.to_string(),
                        })?;
                chosen = Some((k.clone(), fails, target_child));
                break;
            }

            let Some((k, expected_fails, target_child)) = chosen else {
                if let Some(e) = last_err {
                    return Err(Refusal::ChildFenced {
                        child: instance.to_string(),
                        code: e.code(),
                        detail: e.to_string(),
                    }
                    .into());
                }
                if any_exhausted
                    && st.in_flight.is_empty()
                    && st.failed_unquiesced.is_empty()
                    && st.superseded_unquiesced.is_empty()
                {
                    if matches!(
                        on_item_failure,
                        super::ir::OnItemFailure::CollectAll | super::ir::OnItemFailure::DeadLetter
                    ) && super::subflow::maybe_settle_map_aggregate(
                        &mut guard,
                        instance,
                        node,
                        enabled.iteration.clone(),
                        enabled.inputs.clone(),
                    )
                    .unwrap_or(false)
                    {
                        return Err(Refusal::NotEnabled { node: node.to_string(), state: "done".to_string() }.into());
                    }
                    return Err(Refusal::AttemptsExhausted { node: node.to_string(), attempts: *item_retry_max }.into());
                }
                let _ = skipped_by_conflict;
                return Err(Refusal::NotEnabled { node: node.to_string(), state: "waiting".to_string() }.into());
            };

            // D12 + Round 2 #4 + Round 4 nested fencing + Round 6 Additional #1: Re-acquire
            // `(ancestors..., instance, target_child)` atomically and RE-VERIFY ancestor fence,
            // current scheduler inputs (upstream refresh!), item state, FailFast exhaustion, and
            // failed_unquiesced before calling `claim_map_item`!
            drop(guard);
            guard = lock_with_ancestor(&target_child)?;
            let post_log = guard.log(instance)?;
            check_child_fence_in_guard(&guard, &post_log, &started, session, None, false)?;
            let post_now = wall(&post_log)?;
            let post_next = next_of(&post_log, &started, post_now)?;
            let Some(post_en) = post_next.enabled.iter().find(|e| e.node == node) else {
                let state = state_name(post_next.pending.get(node).map(|s| s.state));
                return Err(Refusal::NotEnabled { node: node.to_string(), state }.into());
            };
            if post_en.iteration != enabled.iteration || post_en.inputs != enabled.inputs {
                return Err(Refusal::InputsChanged { node: node.to_string() }.into());
            }
            let post_st = fold_map_state(&post_log, node, &enabled.iteration);
            if matches!(on_item_failure, super::ir::OnItemFailure::FailFast)
                && post_st.items.keys().any(|ik| {
                    !post_st.completed.contains_key(ik)
                        && post_st.failed_attempts.get(ik).map_or(0, Vec::len) as u32 > *item_retry_max
                })
            {
                return Err(Refusal::AttemptsExhausted { node: node.to_string(), attempts: *item_retry_max }.into());
            }
            let post_fails = post_st.failed_attempts.get(&k).map_or(0, Vec::len) as u32;
            if post_st.latest_epoch != Some(map_epoch)
                || post_st.completed.contains_key(&k)
                || post_st.in_flight.contains_key(&k)
                || post_st.failed_unquiesced.values().any(|f| f.item_key == k)
                || post_fails != expected_fails
            {
                if attempts_loop < 32 {
                    continue;
                }
                return Err(Refusal::NotEnabled { node: node.to_string(), state: "waiting".to_string() }.into());
            }

            match claim_map_item(
                &mut guard,
                instance,
                node,
                enabled.iteration.clone(),
                &k,
                Some(perf.clone()),
                &caller_owner,
            ) {
                Ok((cid, _epoch)) => {
                    map_claim_meta = Some((k, cid.to_string()));
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempts_loop >= 32 {
                        break;
                    }
                    return Err(Refusal::ChildFenced {
                        child: instance.to_string(),
                        code: last_err.as_ref().map_or("claim_failed", |err| err.code()),
                        detail: last_err.map_or_else(String::new, |err| err.to_string()),
                    }
                    .into());
                }
            }
        }
        if map_claim_meta.is_none() {
            if let Some(e) = last_err {
                return Err(Refusal::ChildFenced {
                    child: instance.to_string(),
                    code: e.code(),
                    detail: e.to_string(),
                }
                .into());
            }
            return Err(Refusal::NotEnabled { node: node.to_string(), state: "waiting".to_string() }.into());
        }
    }

    let (log, now) = if matches!(&n.class, Class::Subflow { .. } | Class::Map { .. }) {
        // Round 6 Finding #2: Refresh log & wall clock post-handoff before computing lease/cancel.
        // Non-Subflow/non-Map nodes never drop `guard` or append prior events, so they keep the
        // initial `wall(&log)?` reading intact (preserving the clock_behind guard).
        let refreshed = guard.log(instance)?;
        let refreshed_now = wall(&refreshed)?;
        (refreshed, refreshed_now)
    } else {
        (log, now)
    };
    let claims = Claims::fold(&log)?;
    let prior = claims.latest_of(&(node.to_string(), enabled.iteration.clone()));
    if map_claim_meta.is_none()
        && let Some(p) = prior
    {
        let prior_inputs_clean: BTreeMap<String, String> =
            p.inputs.iter().filter(|(k, _)| !is_internal_claim_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !p.spent && now < p.lease_until && prior_inputs_clean == enabled.inputs {
            return Err(
                Refusal::AlreadyClaimed { node: node.to_string(), lease_until: p.lease_until.to_string() }.into()
            );
        }
    }
    let last = prior.map_or(0, |p| p.attempt);
    let attempt = last.checked_add(1).ok_or_else(|| Refusal::AttemptOverflow { node: node.to_string() })?;
    let cancel_at = n.cancel_after.map(|after| until(now, secs(after))).transpose()?;
    let lease_until = capped(until(now, lease(n))?, cancel_at);
    let token = format!("{instance}.{}", random_epoch()?);
    let mut claim_inputs = enabled.inputs.clone();
    if let Some((ik, cid)) = map_claim_meta {
        claim_inputs.insert("__map_item_key".to_string(), ik);
        claim_inputs.insert("__map_child_instance".to_string(), cid);
    }
    if let Some(cid) = subflow_child_meta {
        claim_inputs.insert("__subflow_child_instance".to_string(), cid);
    }
    let worker_pgid = session.worker_pgid();
    let worker_cgroup = session.worker_cgroup().map(str::to_string);
    if started.parent_ref.is_some() {
        let Some(pgid) = worker_pgid.filter(|&p| p > 1) else {
            return Err(Refusal::ChildFenced {
                child: instance.to_string(),
                code: "missing_worker_pgid",
                detail: "child subflow claim requires a host-attested worker process group ID (worker_pgid > 1)".into(),
            }
            .into());
        };
        let Ok(pgid_i32) = i32::try_from(pgid) else {
            return Err(Refusal::ChildFenced {
                child: instance.to_string(),
                code: "missing_worker_pgid",
                detail: format!("invalid worker_pgid {pgid}"),
            }
            .into());
        };
        let Some(pid_handle) = rustix::process::Pid::from_raw(pgid_i32) else {
            return Err(Refusal::ChildFenced {
                child: instance.to_string(),
                code: "missing_worker_pgid",
                detail: format!("invalid zero worker_pgid {pgid}"),
            }
            .into());
        };
        if let Err(err) = rustix::process::test_kill_process_group(pid_handle) {
            return Err(Refusal::ChildFenced {
                child: instance.to_string(),
                code: "dead_worker_pgid",
                detail: format!("host-attested worker process group pgid={pgid} is not live at claim time ({err})"),
            }
            .into());
        }
        let Some(cg) = worker_cgroup.as_deref() else {
            return Err(Refusal::ChildFenced {
                child: instance.to_string(),
                code: "missing_worker_cgroup",
                detail: "child subflow claim requires host-attested OS cgroup containment (worker_cgroup); PGID alone cannot rule out setsid/setpgid escape".into(),
            }
            .into());
        };
        if let Err(detail) = super::subflow::verify_cgroup_live(cg) {
            return Err(Refusal::ChildFenced { child: instance.to_string(), code: "dead_worker_cgroup", detail }.into());
        }
    }
    let claimed = Claimed {
        node: node.to_string(),
        iteration: enabled.iteration.clone(),
        attempt,
        lease_until: lease_until.to_string(),
        token_sha256: line_hash(token.as_bytes()),
        inputs: claim_inputs,
        performer: Some(who.unwrap_or_else(|| performer(session))),
        tool_use_id: None,
        cancel_at: cancel_at.map(|at| at.to_string()),
        audit: session.audit().cloned(),
        owner_epoch: child_claim_epoch,
        worker_pgid,
        worker_cgroup,
    };
    let appended = append_writable(&mut guard, instance, log.seq(), claimed.to_event()?)?;
    Ok(Claim {
        token,
        instance: instance.clone(),
        node: claimed.node,
        iteration: claimed.iteration,
        attempt,
        lease_until,
        inputs: claimed.inputs,
        appended,
    })
}

/// A claim that holds at `now`, with the log and the scheduler's view it was checked against.
struct Held {
    log: Log,
    started: Started,
    rec: ClaimRec,
    next: Next,
    /// The node is an effect started in this iteration and not completed (`EffectStarted`).
    effect_started: bool,
    /// The writer's audit facts, for the events this write appends.
    audit: Option<Audit>,
    /// Who did the work (BRO-3828): the performer `complete` names, else the claim's.
    who: Performer,
}

impl Held {
    fn node(&self) -> Result<&Node, Refusal> {
        self.started.ir.nodes.get(&self.rec.node).ok_or_else(|| Refusal::UnknownNode { node: self.rec.node.clone() })
    }
}

/// Checks, in order, the owner, the token, and that its claim still holds the node at `now`, the
/// wall clock read for `log` (by [`wall`], under the lock that read `log`).
fn hold(
    log: Log,
    session: &VerifiedSession,
    instance: &InstanceId,
    sha: &str,
    now: Timestamp,
) -> Result<Held, KernelError> {
    let started = pinned(&log)?;
    let owners = if started.parent_ref.is_some() {
        check_writable(&log, &started)?;
        None
    } else {
        Some(check_owner(&log, &started, instance, session)?)
    };
    let claims = Claims::fold(&log)?;
    let Some(rec) = claims.recs.get(sha).cloned() else {
        return Err(Refusal::UnknownToken { instance: instance.to_string() }.into());
    };
    // A claim the former owner took holds nothing for the new one: it runs out on its lease.
    if let Some(owners) = owners
        && rec.seq < owners.since
    {
        return Err(Refusal::FormerOwnersClaim { node: rec.node }.into());
    }
    if rec.spent {
        return Err(Refusal::TokenSpent { node: rec.node }.into());
    }
    let key = (rec.node.clone(), rec.iteration.clone());
    let latest = claims.latest.get(&key).map(String::as_str);
    let is_map_node = started.ir.nodes.get(&rec.node).is_some_and(|n| matches!(n.class, Class::Map { .. }));
    let is_latest_token = if is_map_node && let Some(ik) = rec.inputs.get("__map_item_key") {
        let item_key = (rec.node.clone(), rec.iteration.clone(), ik.clone());
        claims
            .latest_by_item
            .get(&item_key)
            .is_some_and(|lsha| lsha == sha && claims.recs.get(lsha).is_some_and(|l| l.attempt == rec.attempt))
    } else {
        latest == Some(sha) && claims.latest_of(&key).is_some_and(|l| l.attempt == rec.attempt)
    };
    if let Some(cancel_at) = rec.cancel_at.filter(|at| is_latest_token && now >= *at) {
        return Err(Refusal::Cancelled { node: rec.node, cancel_at: cancel_at.to_string() }.into());
    }
    if !is_latest_token || now >= rec.lease_until {
        return Err(Refusal::LeaseExpired { node: rec.node, lease_until: rec.lease_until.to_string() }.into());
    }
    let next = next_of(&log, &started, now)?;
    let Some((iteration, inputs, state)) = current(&next, &rec.node) else {
        return Err(Refusal::NotEnabled { node: rec.node, state: state_name(None) }.into());
    };
    if *iteration != rec.iteration || state == Some(State::Exhausted) {
        return Err(Refusal::NotCurrentIteration { node: rec.node }.into());
    }
    let rec_inputs_clean: BTreeMap<String, String> =
        rec.inputs.iter().filter(|(k, _)| !is_internal_claim_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
    if *inputs != rec_inputs_clean {
        return Err(Refusal::InputsChanged { node: rec.node }.into());
    }
    let effect_started = claims.effects.contains_key(&(rec.node.clone(), rec.iteration.clone(), rec.inputs.clone()));
    // The completing session, as it is now; `complete_as` replaces it with the performer it names.
    // A performer named at claim is not carried over: its attestation was of that moment
    // (BRO-3828, P20 round 3), so a completion names its performer again.
    let who = performer(session);
    Ok(Held { log, started, rec, next, effect_started, audit: session.audit().cloned(), who })
}

/// Authorizes a compiled dynamic `ExecutionGraph@1` (`SubflowCompiled` -> `GraphAuthorized`,
/// IR v11 P3) so downstream `uses: dynamic(<compile_node>)` nodes become claimable.
///
/// ## Non-Circular Approval Boundary (P0 #2)
/// There is no caller-supplied `owner_approved: bool`. When `SubflowCompiled.requires_owner_approval`
/// is `true`, authorization succeeds **only** when the flow log carries a current, non-stale
/// [`super::events::Answered`] receipt on a `Class::Human` gate node (written exclusively via
/// Maestro's owner-only answers-remote path) bound via `inputs` to `compile_node`'s current
/// `Completed` receipt and explicitly approving the graph!
pub fn authorize_graph(
    ledger: &mut Ledger,
    session: &VerifiedSession,
    instance: &InstanceId,
    compile_node: &str,
    expected_ir_hash: &str,
    expected_base_sha: &str,
    approval_node: Option<&str>,
) -> Result<Appended, KernelError> {
    let mut guard = lock_instance_or_parent(ledger, instance)?;
    let log = guard.log(instance)?;
    let started = pinned(&log)?;
    if started.parent_ref.is_some() {
        check_child_fence_in_guard(&guard, &log, &started, session, None, false)?;
    } else {
        check_owner(&log, &started, instance, session)?;
    }
    let _now = wall(&log)?;

    // P2 #17: Require a matching `Completed` receipt on `compile_node` so orphaned
    // `SubflowCompiled` events from interrupted/failed compiles can never be authorized.
    let latest_completed = log
        .events
        .iter()
        .rev()
        .find_map(|ev| {
            if ev.kind == Completed::KIND
                && let Ok(c) = serde_json::from_value::<Completed>(ev.body.clone())
                && c.node == compile_node
            {
                Some(c)
            } else {
                None
            }
        })
        .ok_or_else(|| Refusal::GraphNotAuthorized {
            node: compile_node.to_string(),
            detail: format!("compile node {compile_node:?} has no Completed receipt"),
        })?;
    let completed_ir_hash = latest_completed.outputs.get("ir_hash").and_then(Value::as_str);

    let compiled = log
        .events
        .iter()
        .rev()
        .find_map(|ev| {
            if ev.kind == super::events::SubflowCompiled::KIND
                && let Ok(c) = serde_json::from_value::<super::events::SubflowCompiled>(ev.body.clone())
                && c.node == compile_node
                && c.iteration == latest_completed.iteration
                && completed_ir_hash.is_none_or(|h| h == c.ir_hash)
            {
                Some(c)
            } else {
                None
            }
        })
        .ok_or_else(|| Refusal::GraphNotAuthorized {
            node: compile_node.to_string(),
            detail: format!("no SubflowCompiled receipt matching Completed on compile node {compile_node:?}"),
        })?;
    if compiled.ir_hash != expected_ir_hash {
        return Err(Refusal::GraphNotAuthorized {
            node: compile_node.to_string(),
            detail: format!("ir_hash mismatch: expected {expected_ir_hash}, compiled {}", compiled.ir_hash),
        }
        .into());
    }
    if compiled.base_sha != expected_base_sha {
        return Err(Refusal::BaseShaDrift {
            node: compile_node.to_string(),
            compiled: compiled.base_sha,
            actual: expected_base_sha.to_string(),
        }
        .into());
    }
    if let Some(current_base) = started.params.get("base_sha").and_then(Value::as_str)
        && current_base != compiled.base_sha
    {
        return Err(Refusal::BaseShaDrift {
            node: compile_node.to_string(),
            compiled: compiled.base_sha,
            actual: current_base.to_string(),
        }
        .into());
    }
    // P1 #6: Verify against live repository HEAD when running inside a git workspace.
    if let Some(live_head) = resolve_workspace_git_head(&started, Some(session.cwd()))
        && live_head != compiled.base_sha
    {
        return Err(Refusal::BaseShaDrift {
            node: compile_node.to_string(),
            compiled: compiled.base_sha,
            actual: live_head,
        }
        .into());
    }

    // P1 #15 + Round 2: Enforce global `MAX_SPAWN` across ALL already-authorized dynamic
    // authorizations in this instance PLUS any dynamic `Class::Map` / `Class::Subflow` consumer
    // referencing `dynamic(<compile_node>)`!
    let compiled_spawn = compiled.estimated_spawn_count.unwrap_or_else(|| compiled.ir.nodes.len().max(1));
    let mut effective_spawns: BTreeMap<String, usize> = BTreeMap::new();
    // Collect latest `SubflowCompiled` estimated spawn count per (node, ir_hash).
    let mut compiled_spawns_by_hash: BTreeMap<(String, String), usize> = BTreeMap::new();
    for ev in &log.events {
        if ev.kind == super::events::SubflowCompiled::KIND
            && let Ok(sc) = serde_json::from_value::<super::events::SubflowCompiled>(ev.body.clone())
        {
            let cnt = sc.estimated_spawn_count.unwrap_or_else(|| sc.ir.nodes.len().max(1));
            compiled_spawns_by_hash.insert((sc.node, sc.ir_hash), cnt);
        }
    }
    for ev in &log.events {
        if ev.kind == super::events::GraphAuthorized::KIND
            && let Ok(ga) = serde_json::from_value::<super::events::GraphAuthorized>(ev.body.clone())
            && ga.node != compile_node
            && let Some(&cnt) = compiled_spawns_by_hash.get(&(ga.node.clone(), ga.ir_hash.clone()))
        {
            effective_spawns.insert(ga.node, cnt);
        }
    }
    effective_spawns.insert(compile_node.to_string(), compiled_spawn);

    let mut dynamic_total: usize = started.ir.nodes.len();
    for n in started.ir.nodes.values() {
        let (uses_str, mult) = match &n.class {
            Class::Map { uses, max_items, .. } => (uses.as_str(), (*max_items as usize).max(1)),
            Class::Subflow { uses, .. } => (uses.as_str(), 1usize),
            _ => continue,
        };
        let Some(ref_compile) = super::ir::parse_dynamic_uses(uses_str) else {
            continue;
        };
        let Some(&spawn_cnt) = effective_spawns.get(ref_compile) else {
            continue;
        };
        let added = spawn_cnt.checked_mul(mult).ok_or_else(|| Refusal::CompileFailed {
            node: compile_node.to_string(),
            code: "fork_bomb_bound",
            detail: "dynamic fan-out spawn count overflows".into(),
        })?;
        dynamic_total = dynamic_total.checked_add(added).ok_or_else(|| Refusal::CompileFailed {
            node: compile_node.to_string(),
            code: "fork_bomb_bound",
            detail: "dynamic fan-out total spawn count overflows".into(),
        })?;
        if dynamic_total > super::ir::MAX_SPAWN {
            return Err(Refusal::CompileFailed {
                node: compile_node.to_string(),
                code: "fork_bomb_bound",
                detail: format!(
                    "dynamic fan-out combined spawn count {dynamic_total} ({spawn_cnt} * {mult}) exceeds MAX_SPAWN ({})",
                    super::ir::MAX_SPAWN
                ),
            }
            .into());
        }
    }

    // P0 #2 + Round 2: Non-circular owner approval via attested `Answered` on a `Class::Human`
    // gate! Recognizes the real `asks.rs` output contract (`answer_option`, `answer`,
    // `answer_note`, `defaulted_at`) and strictly rejects defaulted answers.
    let mut approved_node_name: Option<String> = None;
    let mut approved_ask_id: Option<String> = None;
    if compiled.requires_owner_approval {
        let compile_digest = super::events::receipt_digest(&latest_completed.outputs, None);
        let compile_perf_digest = latest_completed
            .performer
            .as_ref()
            .map(|p| super::events::performer_receipt_digest(&latest_completed.outputs, None, &serde_json::json!(p)));
        let found = log.events.iter().rev().find_map(|ev| {
            if ev.kind != super::events::Answered::KIND {
                return None;
            }
            let ans = serde_json::from_value::<super::events::Answered>(ev.body.clone()).ok()?;
            if let Some(want) = approval_node
                && ans.node != want
            {
                return None;
            }
            let h_node = started.ir.nodes.get(&ans.node)?;
            if !matches!(h_node.class, Class::Human { .. }) {
                return None;
            }
            // A defaulted ask answer can NEVER authorize an owner-approval-required graph.
            if ans.outputs.get("defaulted_at").is_some_and(|v| !v.is_null()) {
                return None;
            }
            let bound = ans
                .inputs
                .get(compile_node)
                .is_some_and(|d| d == &compile_digest || compile_perf_digest.as_deref() == Some(d.as_str()));
            if !bound {
                return None;
            }
            let opt_str = ans
                .outputs
                .get("answer_option")
                .or_else(|| ans.outputs.get("option"))
                .or_else(|| ans.outputs.get("decision"))
                .and_then(Value::as_str)
                .map(str::trim);
            let ans_str = ans
                .outputs
                .get("answer")
                .or_else(|| ans.outputs.get("answer_note"))
                .or_else(|| ans.outputs.get("value"))
                .and_then(Value::as_str)
                .or_else(|| ans.outputs.as_str())
                .map(str::trim)
                .unwrap_or("");
            let opt_approve = opt_str.is_some_and(|o| o.eq_ignore_ascii_case("approve"));
            let text_approve = ans_str.eq_ignore_ascii_case("approve") || ans_str.contains(expected_ir_hash);
            let is_decline_word = |s: &str| {
                s.eq_ignore_ascii_case("decline") || s.eq_ignore_ascii_case("reject") || s.eq_ignore_ascii_case("deny")
            };
            let declined = opt_str.is_some_and(is_decline_word) || is_decline_word(ans_str);
            if (opt_approve || text_approve) && !declined { Some((ans.node, ans.ask_id)) } else { None }
        });
        let Some((h_node, ask_id)) = found else {
            return Err(Refusal::OwnerApprovalRequired {
                node: compile_node.to_string(),
                detail: format!(
                    "compiled graph {expected_ir_hash} requires an attested owner `Answered` approval receipt on a Class::Human gate bound to {compile_node:?}"
                ),
            }
            .into());
        };
        approved_node_name = Some(h_node);
        approved_ask_id = Some(ask_id);
    }

    let auth = super::events::GraphAuthorized {
        node: compile_node.to_string(),
        iteration: compiled.iteration,
        source_digest: compiled.source_digest,
        ir_hash: compiled.ir_hash,
        base_sha: compiled.base_sha,
        authorized_by: approved_ask_id
            .as_ref()
            .map(|id| format!("owner-ask:{id}"))
            .unwrap_or_else(|| session.session().to_string()),
        owner_approved: compiled.requires_owner_approval,
        approval_node: approved_node_name,
        approval_ask_id: approved_ask_id,
    };
    let ev = auth.to_event()?;
    let seq = log.seq();
    Ok(guard.append(instance, seq, ev)?)
}

/// Acknowledges a dead-lettered map item in the current active epoch so its stop-gate hold clears
/// (IR v11 P1, Finding #14).
pub fn acknowledge_dead_letter(
    ledger: &mut Ledger,
    session: &VerifiedSession,
    instance: &InstanceId,
    node: &str,
    item_key: &str,
    reason: &str,
) -> Result<Appended, KernelError> {
    let mut guard = lock_instance_or_parent(ledger, instance)?;
    let log = guard.log(instance)?;
    let started = pinned(&log)?;
    if started.parent_ref.is_some() {
        check_child_fence_in_guard(&guard, &log, &started, session, None, false)?;
    } else {
        check_owner(&log, &started, instance, session)?;
    }
    let _now = wall(&log)?;

    let mut active_epoch: BTreeMap<Iteration, u64> = BTreeMap::new();
    let mut acknowledged: std::collections::BTreeSet<(Iteration, u64)> = std::collections::BTreeSet::new();
    let mut latest_dl: Option<super::events::ItemDeadLettered> = None;
    for ev in &log.events {
        if ev.kind == super::events::MapExpanded::KIND
            && let Ok(me) = serde_json::from_value::<super::events::MapExpanded>(ev.body.clone())
            && me.node == node
        {
            let e = active_epoch.entry(me.iteration).or_insert(0);
            if me.map_epoch > *e {
                *e = me.map_epoch;
            }
        } else if ev.kind == super::events::DeadLetterAcknowledged::KIND
            && let Ok(ack) = serde_json::from_value::<super::events::DeadLetterAcknowledged>(ev.body.clone())
            && ack.node == node
            && ack.item_key == item_key
        {
            acknowledged.insert((ack.iteration, ack.map_epoch));
        } else if ev.kind == super::events::ItemDeadLettered::KIND
            && let Ok(dl) = serde_json::from_value::<super::events::ItemDeadLettered>(ev.body.clone())
            && dl.node == node
            && dl.item_key == item_key
        {
            latest_dl = Some(dl);
        }
    }
    let Some(dl) = latest_dl else {
        return Err(Refusal::DeadLetterNotFound { node: node.to_string(), item_key: item_key.to_string() }.into());
    };
    let cur_epoch = active_epoch.get(&dl.iteration).copied().unwrap_or(dl.map_epoch);
    if dl.map_epoch != cur_epoch || acknowledged.contains(&(dl.iteration.clone(), dl.map_epoch)) {
        return Err(Refusal::DeadLetterNotFound { node: node.to_string(), item_key: item_key.to_string() }.into());
    }
    let ack = super::events::DeadLetterAcknowledged {
        node: node.to_string(),
        iteration: dl.iteration,
        map_epoch: dl.map_epoch,
        item_key: item_key.to_string(),
        acknowledged_by: session.session().to_string(),
        reason: if reason.trim().is_empty() { "acknowledged".to_string() } else { reason.to_string() },
    };
    let ev = ack.to_event()?;
    let seq = log.seq();
    let appended = guard.append(instance, seq, ev)?;
    drop(guard);
    maybe_mark_terminal_in_open_index(ledger, instance);
    Ok(appended)
}

/// Extends the lease of the claim `token` names. See the module docs.
pub fn heartbeat(ledger: &mut Ledger, session: &VerifiedSession, token: &str) -> Result<Beat, KernelError> {
    let (instance, sha) = parse_token(token)?;
    let mut guard = lock_instance_or_parent(ledger, &instance)?;
    let log = guard.log(&instance)?;
    let now = wall(&log)?;
    let held = hold(log, session, &instance, &sha, now)?;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    let lease_until = capped(until(now, lease(held.node()?))?, held.rec.cancel_at);
    let beat = Heartbeat {
        node: held.rec.node.clone(),
        iteration: held.rec.iteration.clone(),
        attempt: held.rec.attempt,
        lease_until: lease_until.to_string(),
        audit: held.audit.clone(),
    };
    let appended = append_writable(&mut guard, &instance, held.log.seq(), beat.to_event()?)?;
    Ok(Beat { lease_until, appended })
}

/// A command ready to run.
struct Plan {
    argv: Vec<String>,
    cwd: PathBuf,
    step: Step,
    /// JSON stdin according to the pinned definition's contract.
    stdin: Option<Vec<u8>>,
    /// A pure node's `snapshot`, filled: the commit its command runs in a snapshot of.
    snapshot: Option<String>,
}

/// What the command is to the node.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    /// A pure or observe node's `run`, or a work node's `verify`.
    Command,
    /// An effect's `run`, once its preconditions hold; it has not started in this iteration.
    Effect { preconditions: Vec<String> },
    /// An effect's `reconcile`: it started in this iteration and has no receipt.
    Reconcile,
}

/// Why the work is refused: a code and a reason, appended as `Refused`.
type Unfit = (&'static str, String);

/// Checks the work against the node as the log has it now: enabled (so everything it consumes is
/// current and fresh), outputs that fit, and a command that can run.
fn prepare(held: &Held, outputs: &Value) -> Result<Plan, Unfit> {
    check_outputs(outputs)?;
    enabled(held)?;
    let ir = &held.started.ir;
    let node = held.started.ir.nodes.get(&held.rec.node);
    // Commands receive data on stdin only; their words are functions of pinned IR and params.
    let (words, step, judges) = match node.map(|n| &n.class) {
        Some(Class::Pure { run }) | Some(Class::Observe { run, .. }) => (run, Step::Command, false),
        Some(Class::Work { verify, .. }) => (verify, Step::Command, true),
        Some(Class::Effect { reconcile, .. }) if held.effect_started => (reconcile, Step::Reconcile, false),
        Some(Class::Effect { run, preconditions, .. }) if !run.is_empty() => {
            (run, Step::Effect { preconditions: preconditions.clone() }, false)
        }
        _ => return Err(("not_claimable", format!("node {} has no command the kernel runs", held.rec.node))),
    };
    let params = &held.started.params;
    // The words share one budget, so a command is never built past MAX_ARGV.
    let mut argv = Vec::with_capacity(words.len());
    let mut left = MAX_ARGV;
    for word in words {
        let filled = fill(ir, params, word, left).map_err(|e| ("template_invalid", e))?;
        left -= filled.len();
        argv.push(filled);
    }
    let Some(dir) = &ir.workdir else {
        return Err(("workdir_invalid", "the flow declares no workdir".to_string()));
    };
    let cwd = PathBuf::from(fill(ir, params, dir, MAX_ARGV).map_err(|e| ("workdir_invalid", e))?);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(("workdir_invalid", "the workdir is not an absolute path to a directory".to_string()));
    }
    let stdin = if ir.receipt_stdin
        && matches!(node.map(|n| &n.class), Some(Class::Pure { .. } | Class::Observe { .. } | Class::Work { .. }))
    {
        let inputs =
            guard_input(&held.log, &held.started, &held.rec.node).map_err(|e| ("input_invalid", e.to_string()))?;
        let own = if judges { outputs.clone() } else { Value::Null };
        let mut envelope = serde_json::json!({ "outputs": own, "inputs": inputs });
        if ir.ir_version >= 9 {
            // The completing performer's record as its receipt will record it, and its provider.
            let who = &held.who;
            let mut performer = serde_json::to_value(who).unwrap_or(Value::Null);
            performer["provider"] = serde_json::json!(provider_of(&who.harness));
            envelope["performer"] = performer;
        }
        Some(serde_json::to_vec(&envelope).unwrap_or_default())
    } else {
        judges.then(|| serde_json::to_vec(outputs).unwrap_or_default())
    };
    let snapshot = match node.and_then(|n| n.snapshot.as_deref()) {
        Some(rev) => {
            let commit = fill(ir, params, rev, MAX_ARGV).map_err(|e| ("snapshot_invalid", e))?;
            if !snapshot::is_object_id(&commit) {
                let detail = format!("the snapshot's commit {commit:?} is not a full object id");
                return Err(("snapshot_invalid", detail));
            }
            Some(commit)
        }
        None => None,
    };
    Ok(Plan { argv, cwd, step, stdin, snapshot })
}

/// The node is enabled now, so everything it consumes is current and fresh: write-time freshness.
fn enabled(held: &Held) -> Result<(), Unfit> {
    if !held.next.enabled.iter().any(|e| e.node == held.rec.node) {
        let state = state_name(held.next.pending.get(&held.rec.node).map(|s| s.state));
        return Err((
            "input_stale",
            format!("node {} is {state} now: something it consumes is not fresh", held.rec.node),
        ));
    }
    Ok(())
}

/// Refuses the verb the node's class does not take: a choice is chosen, the rest completed.
fn check_verb(held: &Held, choosing: bool) -> Result<(), Refusal> {
    let class = held.node()?.class.name();
    if (class == "choice") != choosing {
        let verb = if choosing { "complete" } else { "choose" };
        return Err(Refusal::WrongVerb { node: held.rec.node.clone(), class: class.to_string(), verb });
    }
    Ok(())
}

/// Outputs are a JSON object (or null), at most [`MAX_OUTPUTS`] bytes, shallow enough that the
/// `Completed` body carrying them reads back.
fn check_outputs(outputs: &Value) -> Result<(), Unfit> {
    let refuse = |detail: String| ("outputs_invalid", detail);
    if !(outputs.is_object() || outputs.is_null()) {
        return Err(refuse("outputs must be a JSON object".to_string()));
    }
    let bytes = serde_json::to_vec(outputs).map(|b| b.len()).unwrap_or(usize::MAX);
    if bytes > MAX_OUTPUTS {
        return Err(refuse(format!("outputs are {bytes} bytes, more than {MAX_OUTPUTS}")));
    }
    // `Completed` carries the outputs one level inside its body.
    let depth = nesting(outputs);
    if depth >= MAX_NESTING {
        return Err(refuse(format!("outputs nest {depth} levels deep, more than {}", MAX_NESTING - 1)));
    }
    Ok(())
}

/// Fills each `{{params.<name>}}` in `text` with the param's value: a string as it is, a number
/// or boolean as written, an absent or null optional param as nothing. Anything else in braces,
/// an undeclared param or a param that is an array or object is refused, and so is a result
/// over `budget` bytes, as soon as it is (one param at most past it, never a whole command).
pub(super) fn fill(ir: &Ir, params: &Value, text: &str, budget: usize) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = Some(text);
    while let Some(text) = rest {
        let (literal, after) = match text.split_once("{{") {
            Some((literal, after)) => (literal, Some(after)),
            None => (text, None),
        };
        out.push_str(literal);
        rest = None;
        if let Some(after) = after {
            let (inner, tail) = after.split_once("}}").ok_or_else(|| "a {{ with no }}".to_string())?;
            let name = inner
                .strip_prefix("params.")
                .filter(|name| ir.params.contains_key(*name))
                .ok_or_else(|| format!("{{{{{inner}}}}} names no param of this flow"))?;
            match params.get(name) {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) => out.push_str(s),
                Some(v @ (Value::Number(_) | Value::Bool(_))) => out.push_str(&v.to_string()),
                Some(_) => return Err(format!("param {name} is not a string, number or boolean")),
            }
            rest = Some(tail);
        }
        if out.len() > budget {
            return Err(format!("the command fills past {MAX_ARGV} bytes"));
        }
    }
    Ok(out)
}

/// Room a `Completed` line takes beyond the body `complete` measures before the run: the
/// envelope (`seq`, `prev_event`, `at`, `kind`) and the body's `ran_at`, set only at the append.
const RECEIPT_ROOM: usize = 256;

/// The receipt for the held claim.
fn receipt(held: &Held, session: &VerifiedSession, outputs: Value, verify: VerifyRecord) -> Completed {
    Completed {
        node: held.rec.node.clone(),
        iteration: held.rec.iteration.clone(),
        attempt: held.rec.attempt,
        inputs: held.rec.inputs.clone(),
        outputs,
        verify: Some(verify),
        performer: Some(held.who.clone()),
        performers: Vec::new(),
        tool_use_id: None,
        audit: session.audit().cloned(),
    }
}

/// Refuses work whose receipt could never be appended: its body, with the widest exit status and
/// an empty `ran_at`, plus [`RECEIPT_ROOM`], must fit `log::MAX_LINE`. Checked before the command
/// runs, since nothing after the run could make the receipt smaller.
fn check_receipt(held: &Held, session: &VerifiedSession, outputs: &Value, argv: &[String]) -> Result<(), Unfit> {
    let verify =
        VerifyRecord { argv: argv.to_vec(), exit: i32::MIN, stdout_sha256: line_hash(b""), ran_at: String::new() };
    let body = serde_json::to_vec(&receipt(held, session, outputs.clone(), verify)).map(|b| b.len());
    let size = body.unwrap_or(usize::MAX).saturating_add(RECEIPT_ROOM);
    if size > MAX_LINE as usize {
        let detail = format!("the receipt would take about {size} bytes, more than an event line's {MAX_LINE}");
        return Err(("receipt_too_large", detail));
    }
    Ok(())
}

/// Appends `Refused` for the held claim; the token stays good.
fn refuse(
    guard: &mut WriteGuard,
    held: &Held,
    (code, reason): Unfit,
    stderr: &[u8],
) -> Result<Completion, KernelError> {
    let appended = refused(guard, held, code, &reason)?;
    Ok(Completion::Refused { appended, code, reason, stderr: String::from_utf8_lossy(stderr).into_owned() })
}

fn refused(guard: &mut WriteGuard, held: &Held, code: &'static str, reason: &str) -> Result<Appended, KernelError> {
    let refused = Refused {
        node: held.rec.node.clone(),
        iteration: held.rec.iteration.clone(),
        attempt: held.rec.attempt,
        code: code.to_string(),
        reason: reason.to_string(),
        audit: held.audit.clone(),
    };
    append_writable(guard, &held.log.instance, held.log.seq(), refused.to_event()?)
}

/// Completes the claim `token` names: runs the node's command and appends the receipt, or a
/// refusal. See the module docs.
///
/// **Needs a guard host**: a write that evaluates a guard (a choice's edge, an effect's
/// preconditions, an `until` verdict) is refused `guard_host_missing` unless the process called
/// [`guard_entry`](super::guard_entry) first in `main` (see `guard`).
pub fn complete(
    ledger: &mut Ledger,
    session: &VerifiedSession,
    token: &str,
    outputs: Value,
    limits: &Limits,
) -> Result<Completion, KernelError> {
    complete_as(ledger, session, token, outputs, limits, None)
}

/// [`complete`], naming the session that did the work (BRO-3828), resolved by the caller as the
/// owner's attested child; with none, the completing session. A node that routes by
/// `different_from` refuses the work, `routing_violated`, unless that performer's provider is
/// attested and differs from each the route names. It is checked before the command runs; after
/// it, `hold` refuses any change to the receipts the route read (`inputs_changed`), and the params
/// and the performer cannot change, so the verdict stands.
pub fn complete_as(
    ledger: &mut Ledger,
    session: &VerifiedSession,
    token: &str,
    outputs: Value,
    limits: &Limits,
    performer_session: Option<&VerifiedSession>,
) -> Result<Completion, KernelError> {
    let named = performer_session.map(performer);
    let name = |mut held: Held| {
        if let Some(who) = &named {
            held.who = who.clone();
        }
        held
    };
    limits.check().map_err(|detail| Refusal::InvalidLimits { detail })?;
    let (instance, sha) = parse_token(token)?;
    let fence_db_path = ledger.layout.root.join("fencing_epochs.sqlite");
    let mut guard = lock_instance_or_parent(ledger, &instance)?;
    let log = guard.log(&instance)?;
    let now = wall(&log)?;
    let mut held = name(hold(log, session, &instance, &sha, now)?);
    check_verb(&held, false)?;
    if let Err(detail) = route(&held.log, &held.started, &held.rec.node, Some(&held.who)) {
        if let Err(Refusal::TierFloorViolated { .. }) =
            check_tier_floor(&held.started, &held.rec.node, Some(&held.who), session)
        {
            return refuse(&mut guard, &held, ("tier_floor_violated", detail), &[]);
        }
        return refuse(&mut guard, &held, ("routing_violated", detail), &[]);
    }
    if let Some(pr) = &held.started.parent_ref
        && let Ok(pid) = InstanceId::new(&pr.parent_instance)
        && let Ok(plog) = guard.log(&pid)
        && let Err(detail) = route_with_parent(&held.log, Some(&plog), &held.started, &held.rec.node, Some(&held.who))
    {
        return refuse(&mut guard, &held, ("routing_violated", detail), &[]);
    }

    // Wire `Class::Subflow` directly into normal kernel `complete_as` (Spec §D1 Wave 0 D1/D14 +
    // Round 2 Item #13 + Additional #2): enforce ancestor fence FIRST while parent lock is held,
    // bind strictly to the token's `__subflow_child_instance`, reject caller `failed_error`, and
    // derive completion or refusal exclusively from the child's terminal log under pair lock!
    if matches!(held.node()?.class, Class::Subflow { .. }) {
        check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
        let caller_owner = owner(session)?;
        if outputs.get("failed_error").is_some() {
            return refuse(
                &mut guard,
                &held,
                (
                    "caller_failed_error_forbidden",
                    "SubflowFailed is derived exclusively from the child's terminal log; caller outputs.failed_error is forbidden".to_string(),
                ),
                &[],
            );
        }
        let token_child =
            held.rec.inputs.get("__subflow_child_instance").cloned().ok_or_else(|| Refusal::ChildFenced {
                child: instance.to_string(),
                code: "invalid_child",
                detail: "subflow claim token missing __subflow_child_instance".to_string(),
            })?;
        if let Some(req_child) = outputs.get("child_instance").and_then(Value::as_str)
            && req_child != token_child
        {
            return refuse(
                &mut guard,
                &held,
                ("invalid_child", format!("token bound to child {token_child}, cannot complete {req_child}")),
                &[],
            );
        }
        let child_id = InstanceId::new(&token_child).map_err(|e| Refusal::ChildFenced {
            child: token_child.clone(),
            code: "invalid_child",
            detail: e.to_string(),
        })?;
        // Additional #2 + Round 5 Finding #5: Hold full ancestor chain + `(instance, child)`
        // atomically in canonical sorted order and re-verify transitive fence UNDER that guard!
        drop(guard);
        let mut guard = lock_instance_with_ancestors(ledger, &instance, Some(&child_id))?;
        let log = guard.log(&instance)?;
        let now = wall(&log)?;
        let held = name(hold(log, session, &instance, &sha, now)?);
        check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
        let clean_inputs: BTreeMap<String, String> = held
            .rec
            .inputs
            .iter()
            .filter(|(k, _)| !is_internal_claim_key(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        match super::subflow::finalize_subflow(
            &mut guard,
            &instance,
            &held.rec.node,
            held.rec.iteration.clone(),
            held.rec.attempt,
            &child_id,
            clean_inputs,
            &caller_owner,
        ) {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                let mut held_refreshed = held;
                held_refreshed.log = guard.log(&instance)?;
                let res = refuse(&mut guard, &held_refreshed, ("subflow_failed", reason), &[])?;
                drop(guard);
                maybe_mark_terminal_in_open_index(ledger, &instance);
                return Ok(res);
            }
            Err(err) => {
                return refuse(&mut guard, &held, (err.code(), err.to_string()), &[]);
            }
        }
        let log_after = guard.log(&instance)?;
        let last_ev = log_after
            .events
            .last()
            .cloned()
            .ok_or_else(|| KernelError::Encode("empty log after subflow finalize".into()))?;
        let appended = Appended { event: last_ev, cache: crate::ledger::CacheWrite::Updated };
        let verify = VerifyRecord {
            argv: vec!["maestro-subflow-finalize".to_string(), token_child],
            exit: 0,
            stdout_sha256: line_hash(b""),
            ran_at: clock::now().to_string(),
        };
        drop(guard);
        let verdicts = settled(ledger, session, &instance);
        maybe_mark_terminal_in_open_index(ledger, &instance);
        return Ok(Completion::Completed { appended, verify, stderr: String::new(), verdicts });
    }

    // Wire `Class::Compile` directly into `complete_as` (IR v11 P3): validate and lower the
    // `ExecutionGraph@1` payload via the single authoritative Rust compiler, emitting non-executable
    // `SubflowCompiled` + `Completed`. Dynamic consumers (`uses: dynamic(<node>)`) stay unclaimable
    // until a separate `authorize_graph(...)` records a matching `GraphAuthorized` receipt!
    if let Class::Compile { from: from_expr, policy: policy_raw, .. } = &held.node()?.class {
        let from_expr = from_expr.clone();
        let policy_raw = policy_raw.clone();
        let graph_val = if !from_expr.trim().is_empty() {
            // P1 #7: Honor `from:` — extract the graph JSON from the referenced upstream node's
            // recorded `Completed` receipt (e.g. `architect` or `architect.outputs.graph`),
            // never letting the compile claimant substitute an arbitrary unrelated payload!
            let (src_node, field_path) = if let Some((n, rest)) = from_expr.trim().split_once('.') {
                let field = rest.strip_prefix("outputs.").unwrap_or(rest);
                (n, Some(field))
            } else {
                (from_expr.trim(), None)
            };
            let upstream = held.log.events.iter().rev().find_map(|ev| {
                if ev.kind == Completed::KIND
                    && let Ok(c) = serde_json::from_value::<Completed>(ev.body.clone())
                    && c.node == src_node
                {
                    Some(c.outputs)
                } else {
                    None
                }
            });
            let Some(up_out) = upstream else {
                return refuse(
                    &mut guard,
                    &held,
                    ("invalid_graph", format!("compile source node {src_node:?} has no Completed receipt")),
                    &[],
                );
            };
            let extracted = match field_path {
                Some(fp) => {
                    let mut cur = &up_out;
                    let mut ok = true;
                    for seg in fp.split('.') {
                        if let Some(next) = cur.get(seg) {
                            cur = next;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if ok { Some(cur.clone()) } else { None }
                }
                None => {
                    if up_out.get("schema").is_some() {
                        Some(up_out)
                    } else {
                        up_out.get("graph").or_else(|| up_out.get("execution_graph")).cloned()
                    }
                }
            };
            match extracted {
                Some(v) => v,
                None => {
                    return refuse(
                        &mut guard,
                        &held,
                        (
                            "invalid_graph",
                            format!("compile source {from_expr:?} did not resolve to an ExecutionGraph@1 object"),
                        ),
                        &[],
                    );
                }
            }
        } else if outputs.get("schema").is_some() {
            outputs.clone()
        } else if let Some(g) = outputs.get("graph") {
            g.clone()
        } else {
            return refuse(
                &mut guard,
                &held,
                ("invalid_graph", "compile outputs must carry an ExecutionGraph@1 object (or outputs.graph)".into()),
                &[],
            );
        };
        let compile_policy = match policy_raw.as_deref() {
            Some(raw) if !raw.trim().is_empty() => match super::execution_graph::parse_compile_policy(raw) {
                Ok(p) => p,
                Err(e) => return refuse(&mut guard, &held, (e.code(), e.to_string()), &[]),
            },
            _ => super::execution_graph::CompilePolicy::default(),
        };
        let compiled = match super::execution_graph::compile_execution_graph_value(&graph_val, &compile_policy) {
            Ok(c) => c,
            Err(e) => return refuse(&mut guard, &held, (e.code(), e.to_string()), &[]),
        };
        if let Some(live_head) = resolve_workspace_git_head(&held.started, Some(session.cwd()))
            && live_head != compiled.base_sha
        {
            return refuse(
                &mut guard,
                &held,
                (
                    "base_sha_drift",
                    format!("graph base_sha {} does not match live repository HEAD {}", compiled.base_sha, live_head),
                ),
                &[],
            );
        }
        let sc = super::events::SubflowCompiled {
            node: held.rec.node.clone(),
            iteration: held.rec.iteration.clone(),
            source_digest: compiled.source_digest.clone(),
            ir_hash: compiled.ir_hash.clone(),
            policy_hash: compiled.policy_hash.clone(),
            base_sha: compiled.base_sha.clone(),
            requires_owner_approval: compiled.requires_owner_approval,
            estimated_spawn_count: Some(compiled.estimated_spawn_count),
            ir: compiled.ir.clone(),
        };
        let sc_ev = sc.to_event()?;
        let seq = guard.log(&instance)?.seq();
        guard.append(&instance, seq, sc_ev)?;

        let out_val = serde_json::json!({
            "source_digest": compiled.source_digest,
            "policy_hash": compiled.policy_hash,
            "ir_hash": compiled.ir_hash,
            "base_sha": compiled.base_sha,
            "requires_owner_approval": compiled.requires_owner_approval,
            "approval_reasons": compiled.approval_reasons,
            "estimated_spawn_count": compiled.estimated_spawn_count,
        });
        let comp = Completed {
            node: held.rec.node.clone(),
            iteration: held.rec.iteration.clone(),
            attempt: held.rec.attempt,
            inputs: held.rec.inputs.clone(),
            outputs: out_val,
            verify: None,
            tool_use_id: None,
            performer: Some(held.who.clone()),
            performers: Vec::new(),
            audit: held.audit.clone(),
        };
        let comp_ev = comp.to_event()?;
        let seq2 = guard.log(&instance)?.seq();
        let appended = guard.append(&instance, seq2, comp_ev)?;
        let verify = VerifyRecord {
            argv: vec!["maestro-compile-graph".to_string(), compiled.ir_hash],
            exit: 0,
            stdout_sha256: line_hash(b""),
            ran_at: clock::now().to_string(),
        };
        drop(guard);
        let verdicts = settled(ledger, session, &instance);
        maybe_mark_terminal_in_open_index(ledger, &instance);
        return Ok(Completion::Completed { appended, verify, stderr: String::new(), verdicts });
    }

    // Wire `Class::Map` directly into normal kernel `complete_as`: enforce ancestor fence FIRST
    // while parent lock is held (Additional #2), bind strictly to the token's `(__map_item_key,
    // __map_child_instance)`, reject caller `outputs.failed_error`, and derive `SubflowCompleted`
    // or `SubflowFailed` exclusively from the child's terminal log under canonical pair lock (D12).
    if matches!(held.node()?.class, Class::Map { .. }) {
        check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
        let caller_owner = owner(session)?;
        if outputs.get("failed_error").is_some() {
            return refuse(
                &mut guard,
                &held,
                (
                    "caller_failed_error_forbidden",
                    "SubflowFailed is derived exclusively from the child's terminal log; caller outputs.failed_error is forbidden".to_string(),
                ),
                &[],
            );
        }
        let token_item_key = held.rec.inputs.get("__map_item_key").cloned().ok_or_else(|| Refusal::ChildFenced {
            child: instance.to_string(),
            code: "invalid_child",
            detail: "map claim token missing __map_item_key".to_string(),
        })?;
        let token_child = held.rec.inputs.get("__map_child_instance").cloned().ok_or_else(|| Refusal::ChildFenced {
            child: instance.to_string(),
            code: "invalid_child",
            detail: "map claim token missing __map_child_instance".to_string(),
        })?;
        if let Some(req_item) = outputs.get("item_key").and_then(Value::as_str)
            && req_item != token_item_key
        {
            return refuse(
                &mut guard,
                &held,
                ("invalid_child", format!("token bound to item {token_item_key:?}, cannot complete {req_item:?}")),
                &[],
            );
        }
        if let Some(req_child) = outputs.get("child_instance").and_then(Value::as_str)
            && req_child != token_child
        {
            return refuse(
                &mut guard,
                &held,
                ("invalid_child", format!("token bound to child {token_child}, cannot complete {req_child}")),
                &[],
            );
        }
        let item_key = token_item_key;
        let child_str = token_child;
        let child_id = InstanceId::new(&child_str).map_err(|e| Refusal::ChildFenced {
            child: child_str.clone(),
            code: "invalid_child",
            detail: e.to_string(),
        })?;
        // D12 + Additional #2 + Round 5 Finding #5: Hold full ancestor chain + `(instance, child)`
        // atomically in canonical sorted order and re-verify transitive fence UNDER that guard!
        drop(guard);
        let mut guard = lock_instance_with_ancestors(ledger, &instance, Some(&child_id))?;
        let log = guard.log(&instance)?;
        let now = wall(&log)?;
        let held = name(hold(log, session, &instance, &sha, now)?);
        check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
        let child_log = guard.log(&child_id)?;
        // Spec §D1 D14: Derive SubflowFailed exclusively from child terminal log!
        let derived_failure = super::subflow::child_terminal_failure_reason(&child_log);
        let clean_inputs: BTreeMap<String, String> = held
            .rec
            .inputs
            .iter()
            .filter(|(k, _)| !is_internal_claim_key(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Err(err) = finalize_map_item(
            &mut guard,
            &instance,
            &held.rec.node,
            held.rec.iteration.clone(),
            &item_key,
            &child_id,
            derived_failure.as_deref(),
            clean_inputs,
            &caller_owner,
        ) {
            return refuse(&mut guard, &held, (err.code(), err.to_string()), &[]);
        }
        let log_after = guard.log(&instance)?;
        let last_ev = log_after
            .events
            .last()
            .cloned()
            .ok_or_else(|| KernelError::Encode("empty log after map finalize".into()))?;
        let appended = Appended { event: last_ev, cache: crate::ledger::CacheWrite::Updated };
        let verify = VerifyRecord {
            argv: vec!["maestro-map-finalize".to_string(), item_key, child_str],
            exit: 0,
            stdout_sha256: line_hash(b""),
            ran_at: clock::now().to_string(),
        };
        drop(guard);
        let verdicts = settled(ledger, session, &instance);
        maybe_mark_terminal_in_open_index(ledger, &instance);
        return Ok(Completion::Completed { appended, verify, stderr: String::new(), verdicts });
    }

    let mut plan = match prepare(&held, &outputs) {
        Ok(plan) => plan,
        Err(unfit) => return refuse(&mut guard, &held, unfit, &[]),
    };
    let is_reconcile = plan.step == Step::Reconcile;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, is_reconcile)?;
    let mut effect_fence_cfg: Option<(String, Option<u64>, PathBuf, String, FencedActuator)> = None;
    if is_reconcile {
        // Real crash recovery path: `EffectStarted` is already in the flow log, so `prepare()`
        // selected `Step::Reconcile`. If this node is a fenced built-in kernel actuator, route
        // directly into the actuator's atomic WAL reconciliation instead of the shell `reconcile`
        // command so crash-pending rows (`fenced_git_refs.state = 'pending'`) and Crash Point 4
        // already-committed ops reconcile cleanly end-to-end.
        let explicit_fencing =
            held.started.params.get("fencing_resource").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        if let Some(Class::Effect { run, .. }) = held.started.ir.nodes.get(&held.rec.node).map(|n| &n.class)
            && !run.is_empty()
        {
            let mut effect_argv = Vec::with_capacity(run.len());
            let mut rem = MAX_ARGV;
            for word in run {
                match fill(&held.started.ir, &held.started.params, word, rem) {
                    Ok(filled) => {
                        rem -= filled.len();
                        effect_argv.push(filled);
                    }
                    Err(e) => return refuse(&mut guard, &held, ("template_invalid", e), &[]),
                }
            }
            let builtin_actuator = match FencedActuator::parse(&effect_argv) {
                Ok(act) => act,
                Err(detail) => return refuse(&mut guard, &held, ("invalid_fenced_actuator", detail), &[]),
            };
            if let Some(actuator) = builtin_actuator {
                if !explicit_fencing {
                    return refuse(
                        &mut guard,
                        &held,
                        (
                            "unfenced_child_effect",
                            "fenced/child Class::Effect requires explicit fencing_resource with a built-in kernel atomic actuator".to_string(),
                        ),
                        &[],
                    );
                }
                let fence_resource = effect_fencing_resource(&held.started, &held.rec.node, &held.rec.inputs);
                let pinned_epoch = held.started.params.get("fencing_epoch").and_then(Value::as_u64);
                let op_id = effect_op_id(&instance, &held.rec.node, &held.rec.iteration);
                plan.argv = effect_argv;
                effect_fence_cfg = Some((fence_resource, pinned_epoch, fence_db_path.clone(), op_id, actuator));
            }
        }
    }
    if let Err(unfit) = check_write_scope(&held, &outputs, &plan.cwd) {
        return refuse(&mut guard, &held, unfit, &[]);
    }
    if let Err(unfit) = check_min_review_score(&held, &outputs) {
        return refuse(&mut guard, &held, unfit, &[]);
    }
    if let Err(unfit) = check_receipt(&held, session, &outputs, &plan.argv) {
        return refuse(&mut guard, &held, unfit, &[]);
    }
    if let Step::Effect { preconditions } = &plan.step {
        // The preconditions run with the lock released; then everything again under it.
        let input = guard_input(&held.log, &held.started, &held.rec.node)?;
        drop(guard);
        let judged = all_hold(preconditions, &input);
        pause!("preconditions_judged");
        guard = lock_instance_or_parent(ledger, &instance)?;
        let log = guard.log(&instance)?;
        let judged_at = wall(&log)?;
        held = name(hold(log, session, &instance, &sha, judged_at)?);
        check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
        // Another completion of this claim started the effect meanwhile: it is never run twice.
        if held.effect_started {
            let reason = "another completion started this effect; complete again to reconcile it";
            return refuse(&mut guard, &held, ("effect_started", reason.to_string()), &[]);
        }
        if let Err(unfit) = prepare(&held, &outputs) {
            return refuse(&mut guard, &held, unfit, &[]);
        }
        let guard_digest = match judged {
            Ok(digest) => digest,
            Err(unfit) => return refuse(&mut guard, &held, unfit, &[]),
        };
        let fence_db = fence_db_path.clone();
        let is_child_subflow = held.started.parent_ref.is_some();
        let explicit_fencing =
            held.started.params.get("fencing_resource").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        let builtin_actuator = match FencedActuator::parse(&plan.argv) {
            Ok(act) => act,
            Err(detail) => return refuse(&mut guard, &held, ("invalid_fenced_actuator", detail), &[]),
        };
        // ALL IR v10 child subflow effects and any explicitly fenced effect MUST execute a
        // built-in kernel atomic actuator (`maestro:fenced-sqlite-kv` or `maestro:fenced-git-ref-cas`)
        // directly in Rust (zero external shell, zero mutable wrapper delegation, zero TOCTOU).
        // Arbitrary external shell commands cannot claim target-side atomic fencing and must use
        // D6 option (b) post-termination reconciliation (`reconcile_superseded_effect`).
        if is_child_subflow || explicit_fencing || builtin_actuator.is_some() {
            if !explicit_fencing {
                return refuse(
                    &mut guard,
                    &held,
                    (
                        "unfenced_child_effect",
                        "fenced/child Class::Effect requires explicit fencing_resource with a built-in kernel atomic actuator".to_string(),
                    ),
                    &[],
                );
            }
            let Some(actuator) = builtin_actuator else {
                return refuse(
                    &mut guard,
                    &held,
                    (
                        "unfenced_external_effect_requires_reconcile",
                        format!(
                            "external command {:?} cannot run on the fenced atomic path; use a built-in kernel actuator (maestro:fenced-sqlite-kv / maestro:fenced-git-ref-cas) or post-termination reconciliation",
                            plan.argv.first().map(String::as_str).unwrap_or("")
                        ),
                    ),
                    &[],
                );
            };
            let fence_resource = effect_fencing_resource(&held.started, &held.rec.node, &held.rec.inputs);
            let pinned_epoch = held.started.params.get("fencing_epoch").and_then(Value::as_u64);
            let op_id = effect_op_id(&instance, &held.rec.node, &held.rec.iteration);
            effect_fence_cfg = Some((fence_resource, pinned_epoch, fence_db, op_id, actuator));
        }
        let intent = EffectStarted {
            node: held.rec.node.clone(),
            iteration: held.rec.iteration.clone(),
            attempt: held.rec.attempt,
            inputs: held.rec.inputs.clone(),
            guard_digest,
        };
        append_writable(&mut guard, &instance, held.log.seq(), intent.to_event()?)?;
    }
    // A claim's cancel deadline ends its command too: the run is no longer than what is left.
    let limits = &cancel_capped(limits, held.rec.cancel_at);
    // Drop the ledger lock BEFORE acquiring the per-resource fencing lock (disjoint lock order:
    // never nested, zero deadlock).
    drop(guard);
    let ran_at = clock::now();
    let feed = Feed { search: Search::Trusted, stdin: plan.stdin.as_deref(), extra_env: &[] };
    let (ran, fence_commit_err) = match effect_fence_cfg {
        Some(cfg) => run_fenced_effect(&plan, limits, cfg, &outputs)?,
        None => (
            match &plan.snapshot {
                Some(commit) => snapshot::run_in(&plan.cwd, commit, &plan.argv, limits, plan.stdin.as_deref()),
                None => exec::run(&plan.argv, &plan.cwd, limits, feed),
            },
            None,
        ),
    };
    pause!("command_ran");

    // Everything again, under the lock, against the log as it is now and the clock read again.
    let mut guard = lock_instance_or_parent(ledger, &instance)?;
    let log = guard.log(&instance)?;
    let after = wall(&log)?;
    let held = name(hold(log, session, &instance, &sha, after)?);
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, is_reconcile)?;
    // The command and its input are bound to the pinned IR, params and claim inputs.
    if let Err(unfit) = prepare(&held, &outputs) {
        return refuse(&mut guard, &held, unfit, &[]);
    }
    let (code, stdout, stderr) = match ran {
        Ran::Exited { code, stdout, stderr } => (code, stdout, stderr),
        Ran::Failed { code, detail, stderr } => {
            // Only the effect's own command failing to start withdraws its start; a reconcile that
            // cannot start says so under its own code, and the effect stays started.
            let code =
                if plan.step == Step::Reconcile && code == "spawn_failed" { "reconcile_spawn_failed" } else { code };
            return refuse(&mut guard, &held, (code, detail), &stderr);
        }
    };
    let Some(exit) = code else {
        return refuse(&mut guard, &held, ("verify_failed", "a signal ended the command".into()), &stderr);
    };
    let verify = VerifyRecord { argv: plan.argv, exit, stdout_sha256: line_hash(&stdout), ran_at: ran_at.to_string() };
    let unfit = match &held.node()?.class {
        Class::Observe { exit_map, .. } => (!exit_map.iter().any(|m| m.exit == exit))
            .then(|| ("exit_unmapped", format!("exit status {exit} is not in the node's exit_map"))),
        Class::Effect { .. } if plan.step == Step::Reconcile => (exit != 0).then(|| {
            let reason = format!("reconcile exited {exit}: the effect is not confirmed, and it is not run again");
            ("effect_unreconciled", reason)
        }),
        Class::Effect { .. } => {
            (exit != 0).then(|| ("effect_failed", format!("the effect exited {exit}; complete again to reconcile it")))
        }
        _ => (exit != 0).then(|| ("verify_failed", format!("the command exited {exit}"))),
    };
    if let Some(unfit) = unfit {
        return refuse(&mut guard, &held, unfit, &stderr);
    }
    if let Some((code, err)) = fence_commit_err {
        return refuse(&mut guard, &held, (code, err), &stderr);
    }
    // Fail-closed 6-surface post-write isolation check for child subflow Work/Effect nodes:
    // NEVER skips when disjoint_writes or non-empty write_set applies!
    if let Some(parent_ref) = &held.started.parent_ref
        && matches!(held.node()?.class, Class::Work { .. } | Class::Effect { .. })
    {
        let parent_id = InstanceId::new(&parent_ref.parent_instance).map_err(|_| Refusal::ChildFenced {
            child: instance.to_string(),
            code: "invalid_parent_ref",
            detail: format!("invalid parent instance id {:?}", parent_ref.parent_instance),
        })?;
        let parent_log = guard.log(&parent_id)?;
        let (required, ws) = child_requires_write_set(&parent_log, parent_ref);
        if required {
            if ws.is_empty() {
                return refuse(
                    &mut guard,
                    &held,
                    ("write_set_violation", "empty write_set under disjoint_writes".to_string()),
                    &stderr,
                );
            }
            if !plan.cwd.is_dir() || !plan.cwd.join(".git").exists() {
                return refuse(
                    &mut guard,
                    &held,
                    (
                        "write_set_verification_failed",
                        format!("child workdir is not a git worktree: {}", plan.cwd.display()),
                    ),
                    &stderr,
                );
            }
            let cwd_str = plan.cwd.to_string_lossy();
            let alloc_wt = held.started.params.get("child_worktree").and_then(Value::as_str);
            if alloc_wt != Some(cwd_str.as_ref()) {
                return refuse(
                    &mut guard,
                    &held,
                    (
                        "write_set_violation",
                        format!(
                            "child workdir {cwd_str:?} does not match unique allocated child_worktree {alloc_wt:?}"
                        ),
                    ),
                    &stderr,
                );
            }
            if held.started.params.get("parent_repo").and_then(Value::as_str) == Some(cwd_str.as_ref()) {
                return refuse(
                    &mut guard,
                    &held,
                    ("write_set_violation", format!("child shares parent repository checkout: {cwd_str:?}")),
                    &stderr,
                );
            }
            let base_sha = held.started.params.get("base_sha").and_then(Value::as_str);
            match verify_worktree_writes_auto(&plan.cwd, base_sha, &ws) {
                Ok(ver) if !ver.is_ok() => {
                    return refuse(
                        &mut guard,
                        &held,
                        (
                            "write_set_violation",
                            format!("worktree wrote outside declared write_set: {:?}", ver.violations),
                        ),
                        &stderr,
                    );
                }
                Err(e) => {
                    return refuse(&mut guard, &held, ("write_set_verification_failed", e), &stderr);
                }
                Ok(_) => {}
            }
        }
    }
    let completed = receipt(&held, session, outputs, verify.clone());
    let appended = append_writable(&mut guard, &instance, held.log.seq(), completed.to_event()?)?;
    drop(guard);
    let verdicts = settled(ledger, session, &instance);
    maybe_mark_terminal_in_open_index(ledger, &instance);
    Ok(Completion::Completed { appended, verify, stderr: String::from_utf8_lossy(&stderr).into_owned(), verdicts })
}

/// Enforces transitive parent-delegated ownership, `owner_epoch` adoption fencing, and `Superseded`
/// fencing across the ENTIRE ancestor chain (up to `MAX_SUBFLOW_DEPTH` hops — Round 5 Finding #5)
/// on every normal write verb (`claim_as`, `complete_as`, `choose`) for nested subflow instances.
fn check_child_fence_in_guard(
    guard: &WriteGuard,
    child_log: &Log,
    child_started: &Started,
    session: &VerifiedSession,
    claim_epoch: Option<u64>,
    reconcile_only: bool,
) -> Result<Option<u64>, KernelError> {
    if child_started.parent_ref.is_none() {
        return Ok(None);
    }
    let caller_owner = owner(session)?;
    let mut immediate_epoch: Option<u64> = None;
    let mut cur_log = child_log.clone();
    let mut cur_started = child_started.clone();
    let mut hop = 0usize;

    while let Some(parent_ref) = &cur_started.parent_ref {
        if hop > super::ir::MAX_SUBFLOW_DEPTH as usize + 1 {
            return Err(Refusal::ChildFenced {
                child: child_log.instance.to_string(),
                code: "invalid_parent_ref",
                detail: "ancestor chain exceeds MAX_SUBFLOW_DEPTH".to_string(),
            }
            .into());
        }
        let parent_id = InstanceId::new(&parent_ref.parent_instance).map_err(|_| Refusal::ChildFenced {
            child: child_log.instance.to_string(),
            code: "invalid_parent_ref",
            detail: format!("invalid parent instance id {:?}", parent_ref.parent_instance),
        })?;
        if !guard.covers(&parent_id) {
            return Err(Refusal::ChildFenced {
                child: child_log.instance.to_string(),
                code: "ancestor_not_locked",
                detail: format!("ancestor {parent_id} is not held by the current write lock guard"),
            }
            .into());
        }
        let parent_log = guard.log(&parent_id)?;
        let current_epoch = parent_owner_epoch(&parent_log);
        if parent_current_owner(&parent_log).as_ref() != Some(&caller_owner) {
            return Err(Refusal::ChildFenced {
                child: child_log.instance.to_string(),
                code: "not_owner",
                detail: format!("caller is not the current owner of ancestor {parent_id}"),
            }
            .into());
        }
        let effective_epoch = if hop == 0 {
            immediate_epoch = Some(current_epoch);
            match claim_epoch {
                Some(ep) => ep,
                None => {
                    if child_spawn_owner_epoch(&parent_log, cur_log.instance.as_str()).is_none() {
                        return Err(Refusal::ChildFenced {
                            child: child_log.instance.to_string(),
                            code: "unregistered_child",
                            detail: format!(
                                "parent {} has no SubflowStarted record for child {}",
                                parent_id, cur_log.instance
                            ),
                        }
                        .into());
                    }
                    current_epoch
                }
            }
        } else {
            // Higher ancestor hop: confirm the intermediate child is registered and NOT superseded,
            // quiesced, or retired!
            if child_spawn_owner_epoch(&parent_log, cur_log.instance.as_str()).is_none() {
                return Err(Refusal::ChildFenced {
                    child: child_log.instance.to_string(),
                    code: "unregistered_child",
                    detail: format!(
                        "ancestor {} has no SubflowStarted record for intermediate child {}",
                        parent_id, cur_log.instance
                    ),
                }
                .into());
            }
            current_epoch
        };
        check_child_write_fence(&parent_log, &cur_log, &caller_owner, effective_epoch, reconcile_only).map_err(
            |err| {
                KernelError::from(Refusal::ChildFenced {
                    child: child_log.instance.to_string(),
                    code: err.code(),
                    detail: err.to_string(),
                })
            },
        )?;
        cur_started = pinned(&parent_log)?;
        cur_log = parent_log;
        hop += 1;
    }
    Ok(immediate_epoch)
}

fn extract_map_items(doc: &Value, over_expr: &str, item_key_expr: &str) -> Result<Vec<MapItemSpec>, String> {
    // Spec §D1 D3: Evaluate `over:` through real sandboxed jq (guard::eval_json) and preserve
    // evaluated array order (Finding #6).
    let over_vals = guard::eval_json(over_expr, doc, GUARD_TIMEOUT)
        .map_err(|(code, detail)| format!("over expression {over_expr:?} failed ({code}): {detail}"))?;
    let arr = over_vals
        .first()
        .and_then(Value::as_array)
        .ok_or_else(|| format!("over expression {over_expr:?} did not evaluate to a JSON array"))?;
    let mut specs = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let _ = super::events::canonical_json_bytes(item)?;
        let key_vals = guard::eval_json(item_key_expr, item, GUARD_TIMEOUT)
            .map_err(|(code, detail)| format!("item[{idx}] item_key {item_key_expr:?} failed ({code}): {detail}"))?;
        let key_val =
            key_vals.first().ok_or_else(|| format!("item[{idx}] key {item_key_expr:?} produced no output"))?;
        let key = key_val
            .as_str()
            .map(String::from)
            .or_else(|| key_val.as_i64().map(|n| n.to_string()))
            .or_else(|| key_val.as_u64().map(|n| n.to_string()))
            .or_else(|| {
                key_val.as_f64().filter(|f| f.is_finite()).map(|f| {
                    let norm = if f == 0.0 { 0.0 } else { f };
                    norm.to_string()
                })
            })
            .ok_or_else(|| format!("item[{idx}] key {item_key_expr:?} is not a string or finite number"))?;
        let write_set: Vec<String> = item
            .get("write_set")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
            .unwrap_or_default();
        specs.push(MapItemSpec { key, input_digest: digest(item), input: item.clone(), write_set });
    }
    Ok(specs)
}

type FencedRunOutcome = (Ran, Option<(&'static str, String)>);

/// Canonical idempotency `op_id` for a fenced effect, keyed by `(instance, node, iteration)`
/// rather than `attempt` so retries after claim lease expiry still match the crashed attempt's
/// durable WAL entry.
fn effect_op_id(instance: &InstanceId, node: &str, iteration: &Iteration) -> String {
    let iter = serde_json::to_string(iteration).unwrap_or_else(|_| "{}".to_string());
    format!("{}:{}:{}", instance.as_str(), node, iter)
}

/// Executes a built-in kernel-owned atomic fenced actuator (`FencedActuator::SqliteKvPut` or
/// `FencedActuator::GitRefCas`) directly in Rust under the per-resource lock (zero external shell,
/// zero wrapper scripts, zero hash-to-exec TOCTOU window).
fn run_fenced_effect(
    plan: &Plan,
    _limits: &Limits,
    (fence_resource, pinned_epoch, fence_db, op_id, actuator): (String, Option<u64>, PathBuf, String, FencedActuator),
    outputs: &Value,
) -> Result<FencedRunOutcome, KernelError> {
    let is_reconcile = plan.step == Step::Reconcile;
    let fence_store =
        FencingStore::open(&fence_db).map_err(|e| KernelError::Encode(format!("fencing store open failed: {e}")))?;
    let rlock = fence_store
        .acquire_resource_lock(&fence_resource)
        .map_err(|e| KernelError::Encode(format!("fencing lock failed: {e}")))?;
    let payload_digest = digest(outputs);
    let result_json = serde_json::to_string(outputs).unwrap_or_else(|_| "null".to_string());
    let (expected_kind, expected_target) = match &actuator {
        FencedActuator::SqliteKvPut { key, .. } => ("sqlite_kv", key.as_str()),
        FencedActuator::GitRefCas { ref_name, .. } => ("git_ref_cas", ref_name.as_str()),
    };

    // Consult the durable per-operation ledger (`fenced_ops`) BEFORE touching epochs so an
    // already-committed op recovers idempotently even after later ops have overwritten
    // `resource_epochs.last_op_id`, and an unpinned `Step::Reconcile` with no durable record
    // fails closed instead of granting a fresh epoch that could overwrite a newer writer.
    let recorded_op = fence_store
        .lookup_fenced_op(&fence_resource, &op_id)
        .map_err(|e| KernelError::Encode(format!("fencing op lookup failed: {e}")))?;
    if let Some(rec) = &recorded_op {
        match rec.state.as_str() {
            "committed" => {
                let epoch_ok = pinned_epoch.is_none_or(|ep| ep == rec.epoch);
                if epoch_ok
                    && rec.payload_digest == payload_digest
                    && rec.actuator_kind == expected_kind
                    && rec.target_key == expected_target
                {
                    drop(rlock);
                    let receipt = serde_json::json!({
                        "resource": fence_resource,
                        "epoch": rec.epoch,
                        "op_id": op_id,
                    });
                    return Ok((
                        Ran::Exited { code: Some(0), stdout: receipt.to_string().into_bytes(), stderr: Vec::new() },
                        None,
                    ));
                }
                drop(rlock);
                return Ok((
                    Ran::Failed {
                        code: "stale_fencing_epoch",
                        detail: format!(
                            "fenced op {op_id} on {fence_resource} already committed at epoch={} with different metadata",
                            rec.epoch
                        ),
                        stderr: Vec::new(),
                    },
                    None,
                ));
            }
            "aborted" => {
                drop(rlock);
                return Ok((
                    Ran::Failed {
                        code: "stale_fencing_epoch",
                        detail: format!("fenced op {op_id} on {fence_resource} was aborted at epoch={}", rec.epoch),
                        stderr: Vec::new(),
                    },
                    None,
                ));
            }
            "pending" => {
                if let Some(ep) = pinned_epoch
                    && ep != rec.epoch
                {
                    drop(rlock);
                    return Ok((
                        Ran::Failed {
                            code: "stale_fencing_epoch",
                            detail: format!(
                                "pending fenced op {op_id} on {fence_resource} has epoch={} != pinned {ep}",
                                rec.epoch
                            ),
                            stderr: Vec::new(),
                        },
                        None,
                    ));
                }
            }
            other => {
                drop(rlock);
                return Ok((
                    Ran::Failed {
                        code: "fencing_commit_failed",
                        detail: format!("unexpected fenced_ops state {other:?} for ({fence_resource}, {op_id})"),
                        stderr: Vec::new(),
                    },
                    None,
                ));
            }
        }
    } else if is_reconcile && pinned_epoch.is_none() {
        // Unpinned `Step::Reconcile` with NO durable `fenced_ops` evidence: cannot distinguish
        // pre-write crash from a concurrent newer writer without risking overwriting newer state.
        // Fail closed instead of granting a fresh epoch.
        drop(rlock);
        return Ok((
            Ran::Failed {
                code: "effect_unreconciled",
                detail: format!(
                    "reconcile found no durable fenced_ops evidence for unpinned started effect ({fence_resource}, {op_id}); refusing to grant a fresh epoch"
                ),
                stderr: Vec::new(),
            },
            None,
        ));
    }

    let epoch = match pinned_epoch {
        Some(ep) => ep,
        None => {
            let pending_ep = match &actuator {
                FencedActuator::GitRefCas { ref_name, expected_old_oid, new_oid } => fence_store
                    .pending_git_ref_epoch(
                        &fence_resource,
                        ref_name,
                        expected_old_oid,
                        new_oid,
                        &op_id,
                        &payload_digest,
                    )
                    .map_err(|e| KernelError::Encode(format!("fencing pending lookup failed: {e}")))?,
                FencedActuator::SqliteKvPut { .. } => None,
            };
            match pending_ep {
                Some(ep) => ep,
                None => fence_store
                    .grant_epoch_locked(&rlock, &fence_resource)
                    .map_err(|e| KernelError::Encode(format!("fencing grant failed: {e}")))?,
            }
        }
    };
    let outcome = match actuator {
        FencedActuator::SqliteKvPut { key, value } => fence_store.execute_atomic_sqlite_kv(
            &fence_resource,
            epoch,
            &op_id,
            &payload_digest,
            &result_json,
            &key,
            &value,
        ),
        FencedActuator::GitRefCas { ref_name, expected_old_oid, new_oid } => fence_store.execute_atomic_git_ref_cas(
            &rlock,
            &plan.cwd,
            &fence_resource,
            epoch,
            &op_id,
            &payload_digest,
            &result_json,
            &ref_name,
            &expected_old_oid,
            &new_oid,
        ),
    };
    drop(rlock);
    match outcome {
        Ok(FencedWriteOutcome::Committed { epoch: ep })
        | Ok(FencedWriteOutcome::IdempotentReplay { epoch: ep, .. }) => {
            let receipt = serde_json::json!({
                "resource": fence_resource,
                "epoch": ep,
                "op_id": op_id,
            })
            .to_string();
            Ok((Ran::Exited { code: Some(0), stdout: receipt.into_bytes(), stderr: Vec::new() }, None))
        }
        Err(e) => {
            let code = match e {
                FencingError::StaleEpoch { .. } | FencingError::EpochAlreadyConsumed { .. } => "stale_fencing_epoch",
                FencingError::Storage(_) => "fenced_actuator_failed",
            };
            Ok((Ran::Failed { code, detail: e.to_string(), stderr: Vec::new() }, None))
        }
    }
}

/// Computes the resource key fenced by `FencingStore` for a `Class::Effect` node.
fn effect_fencing_resource(started: &Started, node: &str, inputs: &BTreeMap<String, String>) -> String {
    if let Some(res) = started.params.get("fencing_resource").and_then(Value::as_str)
        && !res.is_empty()
    {
        return res.to_string();
    }
    format!("effect:{}:{}:{}", started.ir.flow, node, digest(&serde_json::json!(inputs)))
}

/// `limits`, with the timeout no longer than what is left before `cancel_at` (at least 1 ms, the
/// shortest a run may have; the check after the run refuses a claim past its deadline).
fn cancel_capped(limits: &Limits, cancel_at: Option<Timestamp>) -> Limits {
    let Some(at) = cancel_at else { return limits.clone() };
    let left = std::time::Duration::try_from(at.duration_since(clock::now())).unwrap_or_default();
    Limits { timeout: limits.timeout.min(left).max(std::time::Duration::from_millis(1)), ..limits.clone() }
}

/// Every precondition holds over `input`, evaluated in order, bounded: the digest of the input
/// they held over, or none when there are none. The first that does not hold is the refusal.
fn all_hold(preconditions: &[String], input: &Value) -> Result<Option<String>, Unfit> {
    if preconditions.is_empty() {
        return Ok(None);
    }
    for (i, code) in preconditions.iter().enumerate() {
        let Judged { holds, digest } = guard::judge(code, input, GUARD_TIMEOUT)?;
        if !holds {
            return Err(("precondition_false", format!("precondition {i} is false over the input {digest}")));
        }
    }
    Ok(Some(digest(input)))
}

/// Takes the edge `edge` of the choice node the claim `token` names. See the module docs.
///
/// **Needs a guard host**: a write that evaluates a guard (a choice's edge, an effect's
/// preconditions, an `until` verdict) is refused `guard_host_missing` unless the process called
/// [`guard_entry`](super::guard_entry) first in `main` (see `guard`).
pub fn choose(
    ledger: &mut Ledger,
    session: &VerifiedSession,
    token: &str,
    edge: &str,
) -> Result<Choosing, KernelError> {
    let (instance, sha) = parse_token(token)?;
    let mut guard = lock_instance_or_parent(ledger, &instance)?;
    let log = guard.log(&instance)?;
    let now = wall(&log)?;
    let held = hold(log, session, &instance, &sha, now)?;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    check_verb(&held, true)?;
    let reject = |guard: &mut WriteGuard, held: &Held, (code, reason): Unfit| {
        refused(guard, held, code, &reason).map(|appended| Choosing::Refused { appended, code, reason })
    };
    let code = match &held.node()?.class {
        Class::Choice { edges, .. } => edges.get(edge).cloned(),
        _ => None,
    };
    let Some(code) = code else {
        let reason = format!("node {} declares no such edge", held.rec.node);
        return reject(&mut guard, &held, ("undeclared_edge", reason));
    };
    // The guard runs with the lock released; then everything is checked under it, freshness
    // included. Its input is a function of the claim's inputs and the params, so a claim that
    // still holds read the same.
    let input = guard_input(&held.log, &held.started, &held.rec.node)?;
    drop(guard);
    let judged = guard::judge(&code, &input, GUARD_TIMEOUT);
    let mut guard = lock_instance_or_parent(ledger, &instance)?;
    let log = guard.log(&instance)?;
    let judged_at = wall(&log)?;
    let held = hold(log, session, &instance, &sha, judged_at)?;
    check_child_fence_in_guard(&guard, &held.log, &held.started, session, held.rec.owner_epoch, false)?;
    if let Err(unfit) = enabled(&held) {
        return reject(&mut guard, &held, unfit);
    }
    let Judged { holds, digest } = match judged {
        Ok(judged) => judged,
        Err(unfit) => return reject(&mut guard, &held, unfit),
    };
    if !holds {
        return reject(
            &mut guard,
            &held,
            ("guard_false", format!("the guard of edge {edge} is false over the input {digest}")),
        );
    }
    let chosen = Chosen {
        node: held.rec.node.clone(),
        iteration: held.rec.iteration.clone(),
        attempt: held.rec.attempt,
        edge: edge.to_string(),
        inputs: held.rec.inputs.clone(),
        tool_use_id: None,
        guard_digest: Some(digest.clone()),
        audit: held.audit.clone(),
    };
    let appended = append_writable(&mut guard, &instance, held.log.seq(), chosen.to_event()?)?;
    drop(guard);
    let verdicts = settled(ledger, session, &instance);
    maybe_mark_terminal_in_open_index(ledger, &instance);
    Ok(Choosing::Chosen { appended, edge: edge.to_string(), guard_digest: digest, verdicts })
}

/// [`settle`] after a receipt is written: its errors become a verdict left unrecorded, since the
/// receipt stands either way.
fn settled(ledger: &mut Ledger, session: &VerifiedSession, instance: &InstanceId) -> Vec<Verdict> {
    settle(ledger, session, instance)
        .unwrap_or_else(|e| vec![Verdict::Unrecorded { repeat: None, code: e.code(), reason: e.to_string() }])
}

/// Writes the `until` verdict of each repeat that awaits one (see the module docs). The repeats
/// awaiting a verdict are read once, so a write with none costs one replay; each is then
/// evaluated with the lock released and appended by [`record`] only if it still applies. A
/// verdict that cannot be had, or whose input changed while it ran, is reported and left to the
/// next write, and so is a repeat that a verdict written here lets settle.
fn settle(ledger: &mut Ledger, session: &VerifiedSession, instance: &InstanceId) -> Result<Vec<Verdict>, KernelError> {
    let (started, pending) = {
        let guard = ledger.lock_instance(instance)?;
        let log = guard.log(instance)?;
        let started = pinned(&log)?;
        if started.ir.repeats.values().all(|r| r.until.is_none()) {
            return Ok(Vec::new());
        }
        let pending = awaiting(&log, &started)?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        check_owner(&log, &started, instance, session)?;
        (started, pending)
    };
    let mut out = Vec::new();
    for next in pending {
        let judged = guard::judge(&next.until, &next.input, GUARD_TIMEOUT);
        // The clock is judged where the verdict is written: after the until ran, under the lock.
        let mut guard = ledger.lock_instance(instance)?;
        let log = guard.log(instance)?;
        // The instance may have changed owner while the until ran.
        check_owner(&log, &started, instance, session)?;
        wall(&log)?;
        let verdict = match judged {
            Err((code, reason)) => Verdict::Unrecorded { repeat: Some(next.repeat), code, reason },
            Ok(judged) => match record(&mut guard, &log, &started, &next, &judged)? {
                Some(appended) => {
                    let (repeat, iteration, holds) = (next.repeat, next.iteration, judged.holds);
                    Verdict::Recorded { repeat, iteration, holds, appended }
                }
                None => {
                    let reason = "the repeat's body changed while its until ran".to_string();
                    Verdict::Unrecorded { repeat: Some(next.repeat), code: "verdict_stale", reason }
                }
            },
        };
        out.push(verdict);
    }
    Ok(out)
}

/// Appends `judged`, the verdict on `awaited`, if the log as it is now still awaits a verdict for
/// that repeat and iteration over an input with the digest it was evaluated over.
pub(super) fn record(
    guard: &mut WriteGuard,
    log: &Log,
    started: &Started,
    awaited: &Awaiting,
    judged: &Judged,
) -> Result<Option<Appended>, KernelError> {
    let still = awaiting(log, started)?
        .into_iter()
        .any(|a| a.repeat == awaited.repeat && a.iteration == awaited.iteration && digest(&a.input) == judged.digest);
    if !still {
        return Ok(None);
    }
    let verdict = Guarded {
        repeat: awaited.repeat.clone(),
        iteration: awaited.iteration,
        holds: judged.holds,
        digest: Some(judged.digest.clone()),
    };
    Ok(Some(append_writable(guard, &log.instance, log.seq(), verdict.to_event()?)?))
}

/// End an instance on an authenticated owner action. No agent session may take this verb.
pub fn abandon(
    ledger: &mut Ledger,
    principal: &maestro_core::authority::Principal,
    instance: &InstanceId,
    reason: &str,
    action_id: &str,
) -> Result<Option<Appended>, KernelError> {
    if !principal.permits(maestro_core::authority::Authority::OwnerAction) {
        return Err(Refusal::OwnerActionRequired.into());
    }
    let via = match principal {
        maestro_core::authority::Principal::Owner { via } => via.clone(),
        _ => String::new(),
    };
    let mut guard = ledger.lock()?;
    let log = guard.log(instance)?;
    let event =
        super::events::Abandoned { reason: reason.to_string(), by: via, action_id: Some(action_id.to_string()) };
    if let Some(last) = log.events.last().filter(|e| e.kind == super::events::Abandoned::KIND) {
        let previous: super::events::Abandoned = super::replay::body(&log, last)?;
        if previous == event {
            return Ok(None);
        }
    }
    check_writable(&log, &pinned(&log)?)?;
    append_writable(&mut guard, instance, log.seq(), event.to_event()?).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::compile;

    #[test]
    fn params_fill_a_command_and_nothing_else_does() {
        let flow = compile("flow: f\nversion: 1\nparams: [a, n?, o?]\nnodes:\n  x: {class: pure, run: [x]}\n").unwrap();
        let ir = flow.ir();
        let params = serde_json::json!({ "a": "A b", "n": 3, "o": [1] });
        let all = usize::MAX;
        assert_eq!(fill(ir, &params, "<{{params.a}}|{{params.n}}>", all).unwrap(), "<A b|3>");
        assert_eq!(fill(ir, &serde_json::json!({ "a": "x" }), "[{{params.n}}]", all).unwrap(), "[]");
        assert_eq!(fill(ir, &params, "no braces", all).unwrap(), "no braces");
        for bad in ["{{params.zz}}", "{{a}}", "{{params.a", "{{params.o}}"] {
            assert!(fill(ir, &params, bad, all).is_err(), "{bad}");
        }
        // The budget holds for literal text and for params, to the byte.
        assert_eq!(fill(ir, &params, "abc", 3).unwrap(), "abc");
        assert!(fill(ir, &params, "abcd", 3).is_err());
        assert_eq!(fill(ir, &params, "{{params.a}}", 3).unwrap(), "A b");
        assert!(fill(ir, &params, "x{{params.a}}", 3).is_err());
    }

    #[test]
    fn outputs_are_an_object_within_their_bounds() {
        let nested = |levels: usize| (1..levels).fold(serde_json::json!({}), |v, _| serde_json::json!({ "k": v }));
        assert!(check_outputs(&Value::Null).is_ok());
        assert!(check_outputs(&serde_json::json!({ "a": 1 })).is_ok());
        assert_eq!(check_outputs(&serde_json::json!([1])).unwrap_err().0, "outputs_invalid");
        assert!(check_outputs(&nested(MAX_NESTING - 1)).is_ok());
        assert_eq!(check_outputs(&nested(MAX_NESTING)).unwrap_err().0, "outputs_invalid");
        let fits = serde_json::json!({ "s": "x".repeat(MAX_OUTPUTS - 8) });
        assert_eq!(serde_json::to_vec(&fits).unwrap().len(), MAX_OUTPUTS);
        assert!(check_outputs(&fits).is_ok());
        let over = serde_json::json!({ "s": "x".repeat(MAX_OUTPUTS - 7) });
        assert_eq!(check_outputs(&over).unwrap_err().0, "outputs_invalid");
    }
}
