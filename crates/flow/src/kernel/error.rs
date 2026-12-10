//! Refusals from the flow kernel, each with a stable machine code ([`KernelError::code`],
//! [`CompileError::code`]). Callers match on the code, never on the message.

use crate::error::FlowError;

/// Why a definition does not compile. Nothing is written for a definition that fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompileError {
    #[error("The definition path does not match the supplied definition.")]
    DefinitionPathMismatch,
    #[error("An agents root requires an absolute definition path.")]
    AgentsRootNeedsPath,
    #[error("Agent name {name} conflicts with a builtin.")]
    AgentNameConflict { name: String },
    /// The YAML does not parse or does not fit the definition schema.
    #[error("The definition is not valid: {detail}.")]
    Invalid { detail: String },
    /// A phase 2 feature: subflows, traits and templates.
    #[error("{feature} is not supported in phase 1.")]
    Unsupported { feature: String },
    /// Two entries share an id, after forks and repeats are counted with the nodes.
    #[error("The {kind} id {id} is used more than once.")]
    DuplicateId { kind: &'static str, id: String },
    /// A reference names nothing the definition declares.
    #[error("{from} names {name}, which the definition does not declare.")]
    UnknownReference { from: String, name: String },
    /// A loop with no bound: a repeat without a usable `max`, or a cycle through `needs`.
    #[error("The definition has a loop with no bound: {detail}.")]
    UnboundedLoop { detail: String },
    /// A switch case that its subject does not declare: an edge a choice node lacks, or a value
    /// an observe node's `exit_map` lacks.
    #[error("Node {node} switches on {on} = {value}, which {on} does not declare.")]
    UndeclaredEdge { node: String, on: String, value: String },
    /// An effect must declare how it is reconciled after a crash, since it is never replayed.
    #[error("Effect node {node} has no reconcile command.")]
    EffectWithoutReconcile { node: String },
    /// A jq guard that does not parse, or that uses a filter the kernel does not allow.
    #[error("The guard at {at} is not valid: {detail}.")]
    InvalidGuard { at: String, detail: String },
    /// A performer `agent:<name>` with no source `agents/<name>.agent.yaml` in this build
    /// (`crate::agents`), so nothing could launch the node.
    #[error("Node {node}'s performer is agent:{agent}, which has no source agents/{agent}.agent.yaml.")]
    UnknownAgent { node: String, agent: String },
    /// A subflow `uses:` reference escaped the canonical flow root (e.g. via `..` or symlink).
    #[error("Subflow reference {uses:?} resolves outside canonical root ({path}).")]
    SubflowPathEscape { uses: String, path: String },
}

impl CompileError {
    pub fn code(&self) -> &'static str {
        match self {
            CompileError::DefinitionPathMismatch => "definition_path_mismatch",
            CompileError::AgentsRootNeedsPath => "agents_root_needs_path",
            CompileError::AgentNameConflict { .. } => "agent_name_conflict",
            CompileError::Invalid { .. } => "definition_invalid",
            CompileError::Unsupported { .. } => "unsupported",
            CompileError::DuplicateId { .. } => "duplicate_id",
            CompileError::UnknownReference { .. } => "unknown_reference",
            CompileError::UnboundedLoop { .. } => "unbounded_loop",
            CompileError::UndeclaredEdge { .. } => "undeclared_edge",
            CompileError::EffectWithoutReconcile { .. } => "effect_without_reconcile",
            CompileError::InvalidGuard { .. } => "invalid_guard",
            CompileError::UnknownAgent { .. } => "unknown_agent",
            CompileError::SubflowPathEscape { .. } => "subflow_path_escape",
        }
    }

    pub(crate) fn invalid(detail: impl Into<String>) -> Self {
        CompileError::Invalid { detail: detail.into() }
    }
}

/// Why a kernel call did nothing.
#[derive(Debug, thiserror::Error)]
pub enum KernelError {
    #[error(transparent)]
    Compile(#[from] CompileError),
    #[error(transparent)]
    Flow(#[from] FlowError),
    /// The params passed to `start` do not fit the flow's declared params.
    #[error("The params do not fit flow {flow}: {detail}, so no instance was started.")]
    InvalidParams { flow: String, detail: String },
    #[error("Param {name} does not match its declared type.")]
    ParamInvalid { name: String },
    /// The instance's log verified but its events do not replay as a flow. Never read as empty.
    #[error("Instance {instance} does not replay at event {seq}: {detail}.")]
    Malformed { instance: String, seq: u64, detail: String },
    /// An event body that does not serialize.
    #[error("An event does not serialize: {0}.")]
    Encode(String),
    /// A write verb refused before anything was run or written.
    #[error(transparent)]
    Refused(#[from] Refusal),
}

/// Why a write verb (`start`, `claim`, `heartbeat`, `complete`, `choose`, `ask`,
/// `propose_adoption`, `propose_retirement`) wrote nothing. A refusal
/// is a normal result: the code says why, and the caller decides what to do next.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Only an owner principal may abandon an instance.
    #[error("Only the owner may abandon a flow instance.")]
    OwnerActionRequired,
    /// A terminal instance takes no further writes.
    #[error("Instance {instance} is terminal, so nothing was recorded.")]
    InstanceTerminal { instance: String },
    /// The session carries no owner marker (or an empty one), so it can own and write no flow.
    #[error("The session has no owner marker, so it writes no flow.")]
    NoOwnerMarker,
    /// The instance's `Started` records no owner, so no session may write it.
    #[error("Instance {instance} records no owner, so no session writes it.")]
    NoOwner { instance: String },
    /// Another session, or a replacement of the owner with a new marker.
    #[error("This session does not own instance {instance}; it may start an instance of its own.")]
    NotOwner { instance: String },
    #[error("The token is not a flow token.")]
    TokenMalformed,
    #[error("No claim on instance {instance} has this token.")]
    UnknownToken { instance: String },
    /// The claim's attempt was completed; its token is spent.
    #[error("The claim on node {node} was completed, so its token is spent.")]
    TokenSpent { node: String },
    /// The lease ended (or a later claim took the node): the node is released, and work goes on
    /// only through a new claim.
    #[error("The claim on node {node} lost its lease at {lease_until}; claim the node again.")]
    LeaseExpired { node: String, lease_until: String },
    /// The claim's iteration is no longer the node's current one.
    #[error("The claim on node {node} is for an iteration that is no longer current.")]
    NotCurrentIteration { node: String },
    /// A receipt the claim was bound to has changed, so the claim no longer holds the node.
    #[error("A receipt node {node} consumes has changed since it was claimed; claim it again.")]
    InputsChanged { node: String },
    /// `routing.provider: different_from(...)` refuses this performer (BRO-3828).
    #[error("Node {node} cannot be performed by this performer: {detail}")]
    RoutingViolated { node: String, detail: String },
    #[error("Node {node} is held by a claim until {lease_until}.")]
    AlreadyClaimed { node: String, lease_until: String },
    #[error("The flow declares no node {node}.")]
    UnknownNode { node: String },
    /// A human node waits for the owner's answer; nothing claims it. Its ask is filed with `ask`.
    #[error("Node {node} is a {class} node, which is not claimed with claim and complete; file its ask with ask.")]
    NotClaimable { node: String, class: String },
    /// `choose` takes a choice node's claim, and `complete` every other class's.
    #[error("Node {node} is a {class} node: use {verb} for it.")]
    WrongVerb { node: String, class: String, verb: &'static str },
    /// The node's `retry.attempts` have all ended without a receipt, so it takes no more claims.
    #[error("Node {node} has used its {attempts} attempt(s) without a receipt.")]
    AttemptsExhausted { node: String, attempts: u32 },
    /// The attempt ran past its node's `cancel.after`: it is ended, heartbeats or not.
    #[error("The claim on node {node} was cancelled at {cancel_at}; claim the node again.")]
    Cancelled { node: String, cancel_at: String },
    /// Out of order, or something it consumes is not current and fresh now.
    #[error("Node {node} is not enabled now ({state}).")]
    NotEnabled { node: String, state: String },
    /// One more attempt would overflow the attempt counter.
    #[error("Node {node} has no attempt number left.")]
    AttemptOverflow { node: String },
    #[error("The command limits are not allowed: {detail}.")]
    InvalidLimits { detail: String },
    /// The clock plus a lease is past the last time there is.
    #[error("The clock is out of range.")]
    ClockOutOfRange,
    /// The wall clock reads earlier than the instance's last event: it stepped back. Nothing is
    /// written until it passes that event.
    #[error("The clock ({now}) is earlier than the instance's last event ({at}); try again once it is past it.")]
    ClockBehind { now: String, at: String },
    // A human node's ask (`asks`): one code per step, so no two failures that call for different
    // next steps share one.
    /// The ledger or the ask body the agent gave is not one the kernel files: no ledger name, a
    /// body that is not an object, too large or deep, or holding a key the kernel or the owner
    /// writes (`id`, `uid`, `ask`, `asked_at`, an answer, a status, an origin).
    #[error("The ask is not filed: {detail}.")]
    AskBodyInvalid { detail: String },
    /// The ledger's working tree could not be read to mint an id, so nothing was pinned or filed.
    #[error("The asks ledger {ledger} could not be read to mint an ask id ({detail}); nothing was filed.")]
    AskLedgerUnread { ledger: String, detail: String },
    /// No id was free after every mint.
    #[error("No free ask id was found in {ledger} after {tries} tries; nothing was filed.")]
    AskIdExhausted { ledger: String, tries: u32 },
    /// The ask ledger's lock stayed busy past the kernel's deadline. The ask is pinned and not
    /// filed; this is not the owner's wait. Calling `ask` again files it again.
    #[error(
        "The asks ledger {ledger} stayed locked until the kernel's deadline ({holder}); the ask is pinned, not filed. Call ask again."
    )]
    AskRefusedBusy { ledger: String, holder: String },
    /// The working tree has a row with the pinned id and another body (a hash miss): the pinned
    /// ask is not that row, so it is never linked.
    #[error(
        "The asks ledger {ledger} holds an ask {ask_id} whose body is not the one pinned (hash {found}, not {pinned}); it is not linked."
    )]
    AskRefused { ledger: String, ask_id: String, pinned: String, found: String },
    /// The filing's outcome could not be confirmed: the working tree could not be read, or holds
    /// no row of the pinned id though the writer did not refuse it. Nothing was recorded; calling
    /// `ask` again files the same pinned ask again, which links it if it is there.
    #[error("The ask {ask_id} could not be confirmed in {ledger} ({detail}); call ask again.")]
    AskUnconfirmed { ledger: String, ask_id: String, detail: String },
    /// More than one row of a ledger is addressed by the pinned id (an `id` or a `uid`).
    #[error("More than one ask in {ledger} at {at} is addressed as {ask_id}, so none is taken.")]
    AskAmbiguous { ledger: String, ask_id: String, at: String },
    /// An answers source that exists could not be read, and none that was read holds the answer.
    #[error("The answers ledger could not be read at {at} ({detail}), so the ask's answer is unknown.")]
    AnswersUnread { at: String, detail: String },
    /// A branch answer lacks a valid owner proof.
    #[error("The answer to {ask_id} at {at} has no valid owner proof ({detail}).")]
    AnswerUnproven { ask_id: String, at: String, detail: String },
    /// An answer already exists or is waiting to land.
    #[error("The ask {ask_id} has an answer and cannot be amended.")]
    AskAmendAnswered { ask_id: String },
    /// The answer source could not be read.
    #[error("The answer to {ask_id} could not be read; it cannot be amended.")]
    AskAmendUnread { ask_id: String },
    /// The ask is closed on main without an answer (archived or withdrawn by the owner).
    #[error("The ask {ask_id} is closed on main and cannot be amended.")]
    AskAmendClosed { ask_id: String },
    /// The answers ledger holds the ask answered with a body that is not the one linked.
    #[error(
        "The answer to {ask_id} at {at} is to a body that is not the one linked (hash {found}, not {linked}); it is not taken."
    )]
    AnswerMismatch { ask_id: String, at: String, linked: String, found: String },
    /// The node's ask changed between reading it and recording the next step (another call of the
    /// owner's moved it on). Nothing was recorded; call ask again.
    #[error("The ask of node {node} changed meanwhile; nothing was recorded. Call ask again.")]
    AskChanged { node: String },
    /// `ask` names a node that is not a human node; it is claimed instead.
    #[error("Node {node} is a {class} node, and ask takes a human node only; claim it instead.")]
    NotHuman { node: String, class: String },
    /// The answer's fields are over the outputs bound.
    #[error("The answer to {ask_id} is {size} bytes, over {limit}; it is not taken.")]
    AnswerTooLarge { ask_id: String, size: usize, limit: usize },
    // Adoption and retirement (`adoption`).
    /// The claim was taken before the instance was adopted: it is not the new owner's, and runs out
    /// on its lease.
    #[error(
        "The claim on node {node} was taken before the instance changed owner; claim the node again once its lease ends."
    )]
    FormerOwnersClaim { node: String },
    /// The session already owns the instance, so it has nothing to adopt.
    #[error("This session already owns instance {instance}.")]
    AlreadyOwner { instance: String },
    /// The instance has changed owner since the proposal named its owner, so the owner's answer to
    /// it is not applied. A new proposal names the owner as it is now.
    #[error(
        "Instance {instance} has changed owner since proposal {ask_id} named it, so its answer is not applied; propose again."
    )]
    ProposalStale { instance: String, ask_id: String },
    /// The proposal changed between reading it and recording the next step. Nothing was recorded.
    #[error("The proposal {ask_id} changed meanwhile; nothing was recorded. Call again.")]
    ProposalChanged { ask_id: String },
    /// The session has pinned as many proposals on the instance as one session may.
    #[error(
        "This session has pinned {limit} proposals on instance {instance}, as many as one session may; nothing was pinned."
    )]
    ProposalsExhausted { instance: String, limit: usize },
    /// A child subflow instance was fenced off by its parent's owner, epoch, or supersession state.
    #[error("Child instance {child} is fenced ({code}): {detail}.")]
    ChildFenced { child: String, code: &'static str, detail: String },
    /// A dynamic subflow (`uses: dynamic(<compile_node>)`) has no matching `GraphAuthorized` receipt
    /// for its compiled `(ir_hash, base_sha)` (IR v11 P3).
    #[error("Dynamic graph for node {node} is not authorized: {detail}.")]
    GraphNotAuthorized { node: String, detail: String },
    /// Authorizing a compiled graph with `requires_owner_approval: true` requires explicit owner approval.
    #[error("Compiled graph on node {node} requires explicit owner approval ({detail}).")]
    OwnerApprovalRequired { node: String, detail: String },
    /// Performer intelligence tier is below `routing.tier: at_least(T)` (IR v11 P2).
    #[error("Node {node} requires at least tier {required}, got {actual}.")]
    TierFloorViolated { node: String, required: String, actual: String },
    /// Map claim blocked by `stagger_secs` spacing between sibling spawns (IR v11 P1).
    #[error("Map node {node} is waiting for stagger interval ({retry_after_secs}s remaining).")]
    StaggerWaiting { node: String, retry_after_secs: u64 },
    /// `Class::Compile` rejected an invalid `ExecutionGraph@1` (IR v11 P3).
    #[error("Compile node {node} rejected ExecutionGraph ({code}): {detail}.")]
    CompileFailed { node: String, code: &'static str, detail: String },
    /// Completed node touched paths outside its lowered `write_scope` or exceeded `max_deleted_files` (IR v11 P3).
    #[error("Node {node} violated its declared write scope: {detail}.")]
    WriteScopeViolated { node: String, detail: String },
    /// Live repository HEAD or flow `base_sha` drifted from the compiled graph's `base_sha` (IR v11 P3).
    #[error("Compiled graph on node {node} drifted from base_sha (compiled {compiled}, actual {actual}).")]
    BaseShaDrift { node: String, compiled: String, actual: String },
    /// Synthetic cross-review node did not meet its `min_review_score` or `verdict == "APPROVE"` (IR v11 P3).
    #[error("Review node {node} did not meet its review gate: {detail}.")]
    ReviewGateFailed { node: String, detail: String },
    /// No unacknowledged dead-lettered item matched `(node, item_key)` in the active epoch (IR v11 P1).
    #[error("No unacknowledged dead-letter exists for map node {node} item {item_key}.")]
    DeadLetterNotFound { node: String, item_key: String },
}

impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::OwnerActionRequired => "owner_action_required",
            Refusal::InstanceTerminal { .. } => "instance_terminal",
            Refusal::NoOwnerMarker => "no_owner_marker",
            Refusal::NoOwner { .. } => "no_owner",
            Refusal::NotOwner { .. } => "not_owner",
            Refusal::TokenMalformed => "token_malformed",
            Refusal::UnknownToken { .. } => "unknown_token",
            Refusal::TokenSpent { .. } => "token_spent",
            Refusal::LeaseExpired { .. } => "lease_expired",
            Refusal::NotCurrentIteration { .. } => "not_current_iteration",
            Refusal::InputsChanged { .. } => "inputs_changed",
            Refusal::RoutingViolated { .. } => "routing_violated",
            Refusal::AlreadyClaimed { .. } => "already_claimed",
            Refusal::UnknownNode { .. } => "unknown_node",
            Refusal::NotClaimable { .. } => "not_claimable",
            Refusal::WrongVerb { .. } => "wrong_verb",
            Refusal::AttemptsExhausted { .. } => "attempts_exhausted",
            Refusal::Cancelled { .. } => "cancelled",
            Refusal::NotEnabled { .. } => "not_enabled",
            Refusal::AttemptOverflow { .. } => "attempt_overflow",
            Refusal::InvalidLimits { .. } => "invalid_limits",
            Refusal::ClockOutOfRange => "clock_out_of_range",
            Refusal::ClockBehind { .. } => "clock_behind",
            Refusal::AskBodyInvalid { .. } => "ask_body_invalid",
            Refusal::AskLedgerUnread { .. } => "ask_ledger_unread",
            Refusal::AskIdExhausted { .. } => "ask_id_exhausted",
            Refusal::AskRefusedBusy { .. } => "ask_refused_busy",
            Refusal::AskRefused { .. } => "ask_refused",
            Refusal::AskUnconfirmed { .. } => "ask_unconfirmed",
            Refusal::AskAmbiguous { .. } => "ask_ambiguous",
            Refusal::AnswersUnread { .. } => "answers_unread",
            Refusal::AnswerUnproven { .. } => "answer_unproven",
            Refusal::AskAmendAnswered { .. } => "ask_amend_answered",
            Refusal::AskAmendUnread { .. } => "ask_amend_unread",
            Refusal::AskAmendClosed { .. } => "ask_amend_closed",
            Refusal::AnswerMismatch { .. } => "answer_mismatch",
            Refusal::AnswerTooLarge { .. } => "answer_too_large",
            Refusal::AskChanged { .. } => "ask_changed",
            Refusal::NotHuman { .. } => "not_human",
            Refusal::FormerOwnersClaim { .. } => "former_owners_claim",
            Refusal::AlreadyOwner { .. } => "already_owner",
            Refusal::ProposalStale { .. } => "proposal_stale",
            Refusal::ProposalChanged { .. } => "proposal_changed",
            Refusal::ProposalsExhausted { .. } => "proposals_exhausted",
            Refusal::ChildFenced { code, .. } => code,
            Refusal::GraphNotAuthorized { .. } => "graph_not_authorized",
            Refusal::OwnerApprovalRequired { .. } => "owner_approval_required",
            Refusal::TierFloorViolated { .. } => "tier_floor_violated",
            Refusal::StaggerWaiting { .. } => "stagger_waiting",
            Refusal::CompileFailed { code, .. } => code,
            Refusal::WriteScopeViolated { .. } => "write_scope_violated",
            Refusal::BaseShaDrift { .. } => "base_sha_drift",
            Refusal::ReviewGateFailed { .. } => "review_gate_failed",
            Refusal::DeadLetterNotFound { .. } => "dead_letter_not_found",
        }
    }
}

impl KernelError {
    pub fn code(&self) -> &'static str {
        match self {
            KernelError::Compile(e) => e.code(),
            KernelError::Flow(e) => e.code(),
            KernelError::InvalidParams { .. } => "invalid_params",
            KernelError::ParamInvalid { .. } => "param_invalid",
            KernelError::Malformed { .. } => "malformed_instance",
            KernelError::Encode(_) => "encode",
            KernelError::Refused(r) => r.code(),
        }
    }
}
