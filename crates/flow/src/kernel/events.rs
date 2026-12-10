//! The kernel's event kinds, each a typed body stored in the storage layer's generic event
//! (`kind` plus a JSON `body`). Replay reads only these kinds; any other kind fails the replay.
//!
//! The kernel writes `Started` (`start`), and in `write`: `Claimed` (`claim`), `Heartbeat`
//! (`heartbeat`), `Completed`, `Refused` and `EffectStarted` (`complete`), `Chosen` (`choose`) and
//! `Guarded` (a repeat's `until` verdict, written when an iteration settles). A verdict is
//! recorded with the digest of the input its guard read, so replay never evaluates one. A human
//! node's ask (`asks`) writes `AskPinned`, `AskLinked`, `AskWithdrawn` and `Answered`. A proposal
//! to adopt or retire the instance (`adoption`) writes `ProposalPinned`, `ProposalLinked` and
//! `ProposalWithdrawn`, which change nothing but the proposal, and, on the owner's approval,
//! `Adopted` or `Retired`. The stop gate (`stop`) writes `StopUnblockable` and `StopUnverified`, which
//! change nothing.
//!
//! A receipt (`Completed`, `Chosen`, and `Answered` for a human node) records in `inputs` the digest of every receipt it consumed:
//! each node it needs or switches on, by node id ([`receipt_digest`]). `status` and `next` name
//! those digests for every node. A receipt whose recorded
//! inputs no longer match is not done.

use super::error::KernelError;
use super::ir::{Ir, Iteration};
use crate::log::NewEvent;
use maestro_core::session::{Audit, SessionRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// A kernel event: its kind and body.
pub trait KernelEvent: Serialize {
    const KIND: &'static str;

    fn to_event(&self) -> Result<NewEvent, KernelError> {
        let body = serde_json::to_value(self).map_err(|e| KernelError::Encode(e.to_string()))?;
        Ok(NewEvent::new(Self::KIND, body))
    }
}

/// The first event of every instance. It pins the whole IR, so the instance keeps the
/// definition it started with whatever happens to the definition later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Started {
    /// `<flow>@<version>`.
    pub flow: String,
    pub ir_hash: String,
    pub ir: Ir,
    pub params: Value,
    /// The session that started the instance, and so the only one that may write it. `None` in
    /// a log written before owners were recorded: such an instance takes no write.
    #[serde(default)]
    pub owner: Option<Owner>,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
    /// Parent linkage when this instance is a child subflow (IR v10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_ref: Option<ParentRef>,
}

/// Parent linkage pinned into a child subflow's `Started` event (IR v10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentRef {
    pub parent_instance: String,
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub retry_attempt: u32,
}

/// An instance's owner: a session and the digest of its owner marker, together. The marker alone
/// is not an identity (Direct sessions sharing a token share a marker), and a replacement session
/// keeps the `SessionRef` with a new marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub session: SessionRef,
    /// [`marker_digest`] of the owner marker; the marker itself is never written.
    pub marker_sha256: String,
}

/// The `sha256:<hex>` digest of an owner marker, as `Started` records it.
pub fn marker_digest(marker: &str) -> String {
    crate::log::line_hash(marker.as_bytes())
}

/// Who performed an attempt (extended in IR v11 P2 with host-attested provider, tier, node, lineage).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Performer {
    pub harness: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lineage: Vec<String>,
}

/// A verify or observe command the kernel ran, and its exit status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyRecord {
    pub argv: Vec<String>,
    pub exit: i32,
    pub stdout_sha256: String,
    pub ran_at: String,
}

/// An attempt taken: a lease on (node, iteration, attempt) until `lease_until` (RFC 3339).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claimed {
    pub node: String,
    pub iteration: Iteration,
    pub attempt: u32,
    pub lease_until: String,
    /// The sha256 of the single-use token handed to the performer; never the token itself.
    pub token_sha256: String,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub performer: Option<Performer>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// When the node's `cancel.after` ends this attempt, heartbeats or not (RFC 3339). The lease
    /// never runs past it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_at: Option<String>,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
    /// Parent `owner_epoch` when a child subflow claim was created (IR v10 adoption fencing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_epoch: Option<u64>,
    /// Dedicated worker process group ID (`pgid > 1`) bound to an IR v10 child subflow claim so
    /// quiescence/reconciliation verifies the worker process group exited (`kill(-pgid, 0) == ESRCH`),
    /// never relying on `audit.process.pid` (which identifies the CLI/MCP process).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_pgid: Option<u32>,
    /// Dedicated OS cgroup v2 directory path (e.g. `/sys/fs/cgroup/.../maestro-worker-<id>`)
    /// providing kernel-enforced process containment (`setsid`/`setpgid` cannot escape a cgroup).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_cgroup: Option<String>,
}

/// The receipt: a node accepted in an iteration, with the verify the kernel ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Completed {
    pub node: String,
    pub iteration: Iteration,
    pub attempt: u32,
    /// Node id to the digest its receipt had ([`receipt_digest`]).
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub outputs: Value,
    #[serde(default)]
    pub verify: Option<VerifyRecord>,
    #[serde(default)]
    pub performer: Option<Performer>,
    /// Union of attested child performers on a completed `map` or `subflow` node (IR v10).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub performers: Vec<Performer>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

/// A completion the kernel refused. The attempt stays open while its lease holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Refused {
    pub node: String,
    pub iteration: Iteration,
    pub attempt: u32,
    pub code: String,
    pub reason: String,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

/// A choice node's edge, accepted because it was declared and its guard held.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chosen {
    pub node: String,
    pub iteration: Iteration,
    pub attempt: u32,
    pub edge: String,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// The digest of the input document the edge's guard held over (see `guard`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_digest: Option<String>,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

/// An effect's command about to run for an attempt, written before it runs. An effect started over
/// some inputs and not completed is never run again over them: the next completion runs its
/// `reconcile`. A `Refused` with code `spawn_failed` for the attempt withdraws it, since the command
/// never started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectStarted {
    pub node: String,
    pub iteration: Iteration,
    pub attempt: u32,
    /// The claim's input digests: an effect is one run over one set of inputs.
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    /// The digest of the input document its preconditions held over; none without preconditions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_digest: Option<String>,
}

/// A lease extended to `lease_until`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub node: String,
    pub iteration: Iteration,
    pub attempt: u32,
    pub lease_until: String,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

/// The recorded verdict of a repeat's `until` for one iteration, evaluated once when the
/// iteration settled. Replay reads verdicts; it never evaluates a guard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Guarded {
    pub repeat: String,
    pub iteration: u32,
    pub holds: bool,
    /// The digest of the input document the `until` was evaluated over (see `guard`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

/// A human node's ask, pinned in the log before it is filed: the id the kernel minted, the ledger
/// it goes to, and the exact body handed to the writer of record (`asked_at` included), with the
/// hash of its comparable part (`asks::comparable_hash`). A filing that crashed is filed again with
/// this same body, so it is linked, never filed twice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskPinned {
    pub node: String,
    pub iteration: Iteration,
    pub ask_id: String,
    pub ledger: String,
    pub body: Value,
    pub body_hash: String,
    /// Node id to the digest its receipt had when this ask was pinned (BRO-3655). Absent in logs
    /// written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<BTreeMap<String, String>>,
    /// The earlier ask id at this node and iteration that this ask replaces when inputs changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    /// Whether this pin amends the current linked ask. Missing in older logs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub amends: bool,
    /// Why this ask supersedes the earlier one (`inputs_changed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

/// The pinned ask, confirmed in the asks ledger's working tree: a row with its id and its hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskLinked {
    pub node: String,
    pub iteration: Iteration,
    pub ask_id: String,
    pub ledger: String,
    pub body_hash: String,
}

/// A pinned ask the writer of record refused, with no row of its id in the working tree: it was
/// not filed, so the pin no longer stands and the next `ask` mints another.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskWithdrawn {
    pub node: String,
    pub iteration: Iteration,
    pub ask_id: String,
    pub code: String,
    pub reason: String,
}

/// The owner's answer to a linked ask, read from the answers ledger, never from an agent: a human
/// node's receipt. `outputs` holds the answer's fields (see `asks`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answered {
    pub node: String,
    pub iteration: Iteration,
    pub ask_id: String,
    pub ledger: String,
    /// Node id to the digest its receipt had, as every receipt records them.
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub outputs: Value,
    /// The revision the answer was read at.
    pub source: String,
    /// The answered row's entry hash (the plugin's `entryHash`), as read.
    pub row_hash: String,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

/// What a proposal asks the owner to decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Proposal {
    /// Hand the instance to the session that proposes it.
    Adoption,
    /// Retire the instance: its log is kept, and it is never written again.
    Retirement,
}

impl Proposal {
    /// The option of the proposal's ask that approves it, exactly (see `adoption`).
    pub fn approve_option(self) -> &'static str {
        match self {
            Proposal::Adoption => "adopt",
            Proposal::Retirement => "retire",
        }
    }
}

/// A proposal's ask, pinned in the log before it is filed, as `AskPinned` pins a human node's:
/// the id the kernel minted, the ledger, the exact body and the hash of its comparable part. `by`
/// is the session that proposes it, `owner` the instance's owner when it was pinned, and `epoch`
/// the ownership it was pinned under: the position of the `Adopted` that made `owner` the owner,
/// 0 for `Started`'s. The owner's approval applies only within that epoch: once the instance
/// changes owner the proposal is stale for good, even if the same owner takes it back. A pin
/// changes no owner, claim, receipt or readiness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalPinned {
    pub proposal: Proposal,
    pub by: Owner,
    pub owner: Owner,
    #[serde(default)]
    pub epoch: u64,
    pub ask_id: String,
    pub ledger: String,
    pub body: Value,
    pub body_hash: String,
}

/// The pinned proposal, confirmed in the asks ledger's working tree by its id and hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalLinked {
    pub ask_id: String,
    pub ledger: String,
    pub body_hash: String,
}

/// A pinned proposal the writer of record refused, with no row of its id: it was not filed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalWithdrawn {
    pub ask_id: String,
    pub code: String,
    pub reason: String,
}

/// The evidence of the owner's approval, read from the answers ledger, never from an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub ask_id: String,
    pub ledger: String,
    /// The answered row's `answer_option`: the proposal's approve option.
    pub answer_option: String,
    /// The revision the answer was read at (`main@<commit>`).
    pub source: String,
    /// The answered row's entry hash, as read.
    pub row_hash: String,
}

/// The instance's new owner, on the owner's approval of an adoption proposal. From here on only
/// `to` writes the instance; the claims taken before it hold nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Adopted {
    pub from: Owner,
    pub to: Owner,
    pub approval: Approval,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

/// The instance retired, on the owner's approval of a retirement proposal. Written last, before
/// the instance moves to `retired/`; no write follows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Retired {
    pub by: Owner,
    pub approval: Approval,
    /// The writer's identity and process facts (BRO-3846): a clue for investigation that replay,
    /// the spine and every check ignore. Absent in logs written before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

/// Why a stop went through while the instance had work its owner could do now (`stop`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unblockable {
    /// The harness ran the stop gate but cannot refuse a stop.
    HarnessCannotBlock,
    /// The gate refused the same session at the same log position [`crate::kernel::stop::MAX_REFUSALS`]
    /// times in a row, so the next stop went through.
    NoProgress,
}

/// A stop the gate could not refuse, recorded on each open instance it left unfinished (flow
/// kernel spec, "L4: gates"). It changes no node, claim, owner or receipt: replay lists it, and
/// `status` reports it. Only the stop gate appends it, as the instance's owner (`stop`). It adds
/// no IR field, so `IR_VERSION` and every IR hash stand; a build from before it replays a log that
/// holds it as `malformed_instance`, unread and never misread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopUnblockable {
    /// The harness whose stop went through: `claude` or `codex`.
    pub harness: String,
    pub session: SessionRef,
    /// Every instance of the session that had work it could do now, this one included.
    pub open_instances: Vec<String>,
    pub reason: Unblockable,
}

/// Why the stop gate could not bind a stop to one thread (BRO-3846): its thread variables
/// disagreed, did not resolve, or T3's registry did not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopUnverified {
    /// The harness whose stop went through: `claude` or `codex`.
    pub harness: String,
    /// `thread_mismatch`, `attribution_unresolved` or `registry_unavailable`, with its detail.
    pub reason: String,
    /// The T3 threads the stop's variables named, each as a canonical session.
    pub candidates: Vec<SessionRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Audit>,
}

impl KernelEvent for StopUnverified {
    const KIND: &'static str = "StopUnverified";
}

impl KernelEvent for StopUnblockable {
    const KIND: &'static str = "StopUnblockable";
}

impl KernelEvent for ProposalPinned {
    const KIND: &'static str = "ProposalPinned";
}
impl KernelEvent for ProposalLinked {
    const KIND: &'static str = "ProposalLinked";
}
impl KernelEvent for ProposalWithdrawn {
    const KIND: &'static str = "ProposalWithdrawn";
}
impl KernelEvent for Adopted {
    const KIND: &'static str = "Adopted";
}
impl KernelEvent for Retired {
    const KIND: &'static str = "Retired";
}

impl KernelEvent for AskPinned {
    const KIND: &'static str = "AskPinned";
}
impl KernelEvent for AskLinked {
    const KIND: &'static str = "AskLinked";
}
impl KernelEvent for AskWithdrawn {
    const KIND: &'static str = "AskWithdrawn";
}
impl KernelEvent for Answered {
    const KIND: &'static str = "Answered";
}

impl KernelEvent for Started {
    const KIND: &'static str = "Started";
}
impl KernelEvent for Claimed {
    const KIND: &'static str = "Claimed";
}
impl KernelEvent for Completed {
    const KIND: &'static str = "Completed";
}
impl KernelEvent for Refused {
    const KIND: &'static str = "Refused";
}
impl KernelEvent for Chosen {
    const KIND: &'static str = "Chosen";
}
impl KernelEvent for Heartbeat {
    const KIND: &'static str = "Heartbeat";
}
impl KernelEvent for Guarded {
    const KIND: &'static str = "Guarded";
}
impl KernelEvent for EffectStarted {
    const KIND: &'static str = "EffectStarted";
}

/// One materialized item inside a `MapExpanded` event (IR v10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MapItemSpec {
    pub key: String,
    pub input_digest: String,
    pub input: Value,
    #[serde(default)]
    pub write_set: Vec<String>,
}

/// Written under the exclusive parent write lock on the first claim of a `map` iteration (IR v10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MapExpanded {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    pub items: Vec<MapItemSpec>,
}

/// Recorded in the parent log when a child subflow instance is launched for a `map` item (IR v10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubflowStarted {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub retry_attempt: u32,
    pub child_instance: String,
    pub child_ir_hash: String,
    #[serde(default)]
    pub write_set: Vec<String>,
    pub owner_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performer: Option<Performer>,
}

/// Recorded in the parent log after verifying the child instance reached a terminal state (IR v10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubflowCompleted {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub child_instance: String,
    pub child_ir_hash: String,
    pub terminal_status: String,
    pub outputs_digest: String,
    #[serde(default)]
    pub outputs: Value,
    #[serde(default)]
    pub performers: Vec<Performer>,
}

/// Recorded in the parent log when a child subflow attempt fails (IR v10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubflowFailed {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub retry_attempt: u32,
    pub child_instance: String,
    pub error: String,
    #[serde(default)]
    pub performers: Vec<Performer>,
}

/// Recorded in the parent log when upstream staleness supersedes a running child (IR v10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Superseded {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub child_instance: String,
    pub superseded_by_epoch: u64,
}

/// Sole permitted write on a `Superseded` child with an open `EffectStarted` (IR v10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectReconciled {
    pub node: String,
    pub iteration: Iteration,
    pub attempt: u32,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub outputs: Value,
}

/// Recorded in the parent log only after confirmed worker termination and zero open effects (IR v10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubflowQuiesced {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub child_instance: String,
    pub termination_receipt: String,
}

impl KernelEvent for MapExpanded {
    const KIND: &'static str = "MapExpanded";
}
impl KernelEvent for SubflowStarted {
    const KIND: &'static str = "SubflowStarted";
}
impl KernelEvent for SubflowCompleted {
    const KIND: &'static str = "SubflowCompleted";
}
impl KernelEvent for SubflowFailed {
    const KIND: &'static str = "SubflowFailed";
}
impl KernelEvent for Superseded {
    const KIND: &'static str = "Superseded";
}
impl KernelEvent for EffectReconciled {
    const KIND: &'static str = "EffectReconciled";
}
impl KernelEvent for SubflowQuiesced {
    const KIND: &'static str = "SubflowQuiesced";
}

/// Emitted per settled item on a streaming map (`emit: per_item`, IR v11 P1) so downstream
/// `Need::Settled` consumers unblock immediately without waiting for the entire map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MapItemSettled {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub child_instance: String,
    /// `"succeeded"` | `"dead_lettered"` | `"failed"`.
    pub status: String,
    #[serde(default)]
    pub outputs: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performer: Option<Performer>,
    /// Full set of attested performers that executed inside this map item (IR v11 P2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub performers: Vec<Performer>,
}

impl KernelEvent for MapItemSettled {
    const KIND: &'static str = "MapItemSettled";
}

/// Emitted when an item exhausts `item_retry_max` under `OnItemFailure::DeadLetter` (IR v11 P1).
/// Excluded from `Need::Settled { require_succeeded: true }` and holds stop-gate open until acknowledged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemDeadLettered {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub child_instance: String,
    pub reason: String,
    pub attempts: u32,
}

impl KernelEvent for ItemDeadLettered {
    const KIND: &'static str = "ItemDeadLettered";
}

/// Acknowledges a dead-lettered map item so it releases its stop-gate hold (IR v11 P1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadLetterAcknowledged {
    pub node: String,
    pub iteration: Iteration,
    pub map_epoch: u64,
    pub item_key: String,
    pub acknowledged_by: String,
    pub reason: String,
}

impl KernelEvent for DeadLetterAcknowledged {
    const KIND: &'static str = "DeadLetterAcknowledged";
}

/// Emitted by `Class::Compile` upon validating & lowering an `ExecutionGraph@1` (IR v11 P3).
/// Non-executable on its own: dynamic consumers (`uses: dynamic(<node>)`) require a matching
/// [`GraphAuthorized`] event before claiming.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubflowCompiled {
    pub node: String,
    pub iteration: Iteration,
    pub source_digest: String,
    pub ir_hash: String,
    pub policy_hash: String,
    pub base_sha: String,
    pub requires_owner_approval: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_spawn_count: Option<usize>,
    pub ir: Ir,
}

impl KernelEvent for SubflowCompiled {
    const KIND: &'static str = "SubflowCompiled";
}

/// Authorization receipt unlocking a compiled dynamic subflow (`uses: dynamic(<node>)`, IR v11 P3).
/// Invalidated automatically if `base_sha` changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphAuthorized {
    pub node: String,
    pub iteration: Iteration,
    pub source_digest: String,
    pub ir_hash: String,
    pub base_sha: String,
    pub authorized_by: String,
    pub owner_approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_ask_id: Option<String>,
}

impl KernelEvent for GraphAuthorized {
    const KIND: &'static str = "GraphAuthorized";
}

/// The digest of a `map` or `subflow` receipt at IR version 10 binding its attested performer union.
pub fn performers_receipt_digest(outputs: &Value, value: Option<&str>, performers: &Value) -> String {
    digest(&serde_json::json!({ "outputs": outputs, "value": value, "performers": performers }))
}

/// Canonicalizes a JSON value for cross-platform deterministic hashing (Wave 0 D3):
/// - Object keys are recursively sorted in lexicographic order.
/// - Negative zero floats (`-0.0`) are normalized to `0.0`.
/// - Non-finite floats are rejected when validated through [`canonical_json_bytes`].
pub fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => value.clone(),
        Value::Number(n) => {
            if let Some(f) = n.as_f64()
                && f == 0.0
                && f.is_sign_negative()
            {
                return serde_json::Number::from_f64(0.0).map_or_else(|| value.clone(), Value::Number);
            }
            value.clone()
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_json(v));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
    }
}

/// Formats a finite `f64` per RFC 8785 §3.2.2.3 (ECMAScript `Number.prototype.toString()`):
/// `-0.0` becomes `"0"`, exact integers in `[-1e21, 1e21)` emit without `.0`, and scientific
/// notation uses `e+`/`e-` with no leading zero in the exponent.
fn write_jcs_f64(out: &mut String, f: f64) -> Result<(), String> {
    if !f.is_finite() {
        return Err("non-finite floating-point value in canonical JSON".to_string());
    }
    if f == 0.0 {
        out.push('0');
        return Ok(());
    }
    let abs = f.abs();
    if !(1e-6..1e21).contains(&abs) {
        // Scientific notation: Rust `{:e}` omits `+` for positive exponents; JCS requires `e+`.
        let raw = format!("{f:e}");
        if let Some((mant, exp)) = raw.split_once('e') {
            out.push_str(mant);
            out.push('e');
            if !exp.starts_with('-') && !exp.starts_with('+') {
                out.push('+');
            }
            out.push_str(exp);
        } else {
            out.push_str(&raw);
        }
        return Ok(());
    }
    // Plain shortest round-trip decimal representation with ECMA-262 ties-to-even
    // (`serde_json` uses Ryū). For `1e-6 <= |f| < 1e21`, ECMA-262 / RFC 8785 §3.2.2.3
    // requires non-exponential form; expand Ryū's scientific notation (which starts at 1e16)
    // using its exact shortest significand digits.
    let raw = serde_json::to_string(&f).map_err(|e| format!("float encode failed: {e}"))?;
    let (sign, unsigned) = raw.strip_prefix('-').map_or(("", raw.as_str()), |rest| ("-", rest));
    if let Some((mant, exp_str)) = unsigned.split_once(['e', 'E']) {
        let exp: i32 = exp_str.parse().map_err(|_| format!("invalid exponent in {raw}"))?;
        let digits: String = mant.chars().filter(|&c| c != '.').collect();
        let int_digits = mant.find('.').unwrap_or(mant.len()) as i32;
        let dec_pos = int_digits + exp;
        out.push_str(sign);
        if dec_pos <= 0 {
            out.push_str("0.");
            for _ in 0..(-dec_pos) {
                out.push('0');
            }
            out.push_str(&digits);
        } else if (dec_pos as usize) >= digits.len() {
            out.push_str(&digits);
            for _ in 0..((dec_pos as usize) - digits.len()) {
                out.push('0');
            }
        } else {
            let split = dec_pos as usize;
            out.push_str(&digits[..split]);
            out.push('.');
            out.push_str(&digits[split..]);
        }
    } else if let Some(int_part) = unsigned.strip_suffix(".0") {
        out.push_str(sign);
        out.push_str(int_part);
    } else {
        out.push_str(&raw);
    }
    Ok(())
}

fn write_jcs_value(out: &mut String, value: &Value) -> Result<(), String> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                write_jcs_f64(out, f)?;
            } else {
                return Err("unrepresentable JSON number".to_string());
            }
        }
        Value::String(s) => {
            let escaped = serde_json::to_string(s).map_err(|e| format!("string encode failed: {e}"))?;
            out.push_str(&escaped);
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_jcs_value(out, item)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            // RFC 8785 §3.2.3 sorts object property names by UTF-16 code units.
            let mut entries: Vec<(&str, &Value)> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                let escaped = serde_json::to_string(k).map_err(|e| format!("key encode failed: {e}"))?;
                out.push_str(&escaped);
                out.push(':');
                write_jcs_value(out, v)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Serializes a JSON value into RFC 8785 JCS canonical UTF-8 bytes (UTF-16 sorted keys,
/// ECMA-262 number serialization, `-0.0` -> `0`, finite floats enforced).
pub fn canonical_json_bytes(value: &Value) -> Result<Vec<u8>, String> {
    let mut out = String::new();
    write_jcs_value(&mut out, value)?;
    Ok(out.into_bytes())
}

/// The canonical `sha256:<hex>` digest of a JSON value (sorted keys, finite floats, `-0.0` -> `0.0`).
/// Used by v11 / `ExecutionGraph@1` canonical hashing without altering legacy v10 receipt identities.
pub fn canonical_digest(value: &Value) -> String {
    let bytes = canonical_json_bytes(value).unwrap_or_else(|_| canonicalize_json(value).to_string().into_bytes());
    crate::log::line_hash(&bytes)
}

/// The legacy v10 `sha256:<hex>` digest of a JSON value (preserved verbatim so existing v10
/// logs with `-0.0` keep identical receipt identities on replay).
pub fn digest(value: &Value) -> String {
    crate::log::line_hash(value.to_string().as_bytes())
}

/// A receipt's digest, as a downstream receipt records it: its outputs and its value (the
/// observed value or the chosen edge). A re-run with the same result keeps downstream receipts.
pub fn receipt_digest(outputs: &Value, value: Option<&str>) -> String {
    digest(&serde_json::json!({ "outputs": outputs, "value": value }))
}

/// The digest of a receipt that records a performer, at IR version 9 (BRO-3828):
/// [`receipt_digest`]'s content and that performer exactly as its event records it, which is the
/// value the guard document and the verify's input show. A consumer binds it like any input, so a
/// re-run by another performer (another provider, or another session of the same one) with the
/// same outputs changes the consumer's inputs, and a claim or completion judged against the old
/// performer is refused (`inputs_changed`), whenever it lands.
pub fn performer_receipt_digest(outputs: &Value, value: Option<&str>, performer: &Value) -> String {
    digest(&serde_json::json!({ "outputs": outputs, "value": value, "performer": performer }))
}

/// An owner ended an instance before its flow completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Abandoned {
    pub reason: String,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
}

impl KernelEvent for Abandoned {
    const KIND: &'static str = "Abandoned";
}
