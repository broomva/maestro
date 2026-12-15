//! The flow kernel over the storage layer (BRO-3633): definitions, their compiler, the
//! read-only scheduler, and the writers that claim and complete nodes.
//!
//! - **Definitions** are YAML ([`compile`]). The phase 1 constructs: sequence (`needs`), `fork:
//!   all` with a join (needing the fork's id is needing every branch), `switch` on a choice
//!   node's edge or an observe node's `exit_map` value, `repeat` with `max`, `until` and
//!   `on_exhausted`, declared waits (`wait` on work and effect nodes, the `human` class), and
//!   `retry` and `cancel` per node. Subflows, traits and templates are refused as unsupported.
//! - **Guards** are jq, checked at compile time; writers evaluate them in a bounded child process
//!   ([`guard`]) and record the verdicts in the log, with the digest of what they read, and
//!   replay only reads them. **A binary that runs the writers calls [`guard_entry`] first in
//!   `main`**; without it, a write that needs a guard is refused `guard_host_missing`.
//! - **The IR** ([`Ir`]) is what a definition compiles to; it carries a content hash, and
//!   [`ir::validate`] holds its rules: no unknown reference, no loop without a bound, no switch
//!   case its subject does not declare, no effect without `reconcile`, and the class rules.
//! - **The scheduler** ([`start`], [`next`], [`status`]). `start` appends `Started`, pinning the
//!   IR in the instance's log, so a running instance keeps the definition it started with.
//!   `next` and `status` replay the log under the shared lock; nothing is stored but events,
//!   and replay runs no command and no guard (see `replay`'s module docs for the semantics).
//! - **The writers** ([`claim`], [`heartbeat`], [`complete`], [`choose`]). Every write verb,
//!   `start` included, takes the caller's verified session; only the instance's owner (its session
//!   and owner marker, recorded in `Started`) writes it. `complete` runs the node's own command
//!   ([`exec`], bounded in time, output and environment, with the flows lock released) and appends
//!   the receipt or a refusal; an effect's command runs at most once per iteration, and after a
//!   run with no receipt its `reconcile` runs instead. `maestro`, `sh`, `git` and `test` are never
//!   taken from the caller's `PATH`. A work verify reads its outputs on stdin; definitions may
//!   opt in to receipt-aware stdin for verifies and pure and observe runs. A pure node with a
//!   `snapshot` runs in a snapshot of one commit, never in
//!   the working tree (`snapshot`, BRO-3636). `choose` appends a choice node's edge when
//!   its guard holds. Both write a repeat's `until` verdict when their receipt settles an
//!   iteration. See `write`'s module docs for ownership, tokens, leases, retry and cancel.
//! - **Human steps** ([`ask`], BRO-3635). A `human` node's ask is filed through the asks ledger's
//!   writer of record with the flows lock released, linked by id and hash in the working tree, and
//!   answered only once the answer has landed on origin's main, at the commit the remote names;
//!   the answer is the node's receipt. See [`asks`].
//! - **Adoption and retirement** ([`propose_adoption`], [`propose_retirement`], BRO-3635). Owner
//!   decisions: an agent proposes one through a Maestro ask filed and linked as a human node's
//!   is, and the kernel applies it (`Adopted`, or `Retired` and the move to `retired/`) only once
//!   the owner's approval has landed on main. Until then nothing changes. See [`adoption`].
//! - **The accepting spine** ([`spine`], BRO-3636). One record per accepted (node, iteration),
//!   with its edge and verify exit, in log order: what two runs of one flow are compared on
//!   ([`compare`]), since their raw logs legitimately differ. A read, as `status` is.
//! - **The stop gate** ([`stop`], BRO-3636). Whether an instance has work its owner can do now,
//!   the one predicate the Stop-hook gate and the driver skill both read; the open instances a
//!   verified session owns; and `StopUnblockable`, the record of a stop the gate could not refuse.
//! - **Events** ([`events`]) are typed bodies of the storage layer's generic event.

pub mod adoption;
pub mod asks;
#[cfg(test)]
mod clocked;
mod compile;
mod definition;
mod error;
pub mod events;
pub mod exec;
pub mod execution_graph;
pub mod fencing;
pub mod guard;
pub mod ir;
mod jq;
#[cfg(test)]
mod piloted;
mod replay;
mod snapshot;
pub mod spine;
#[cfg(test)]
mod spined;
pub mod statechart;
pub mod stop;
#[cfg(test)]
mod stopped;
pub mod subflow;
mod write;
pub mod writeset;

pub use adoption::{
    MAX_PROPOSALS, PROPOSAL_NOT_FILED, ProposalStatus, Proposed, Proposing, propose_adoption, propose_retirement,
};
pub use asks::{ASK_NOT_FILED, AnswerSeen, Asked, Filing, MAX_AMEND_REASON, amend, ask, landing, seen};
pub use compile::{CompiledFlow, MAX_SOURCE, compile, compile_with_path};
pub use error::{CompileError, KernelError, Refusal};
pub use exec::Limits;
pub use guard::guard_entry;
pub use ir::{Ir, Iteration};
pub use jq::{MAX_JQ_INPUT_BYTES, MAX_JQ_OUTPUT_BYTES, MAX_JQ_OUTPUTS, eval_bounded as jq_eval_bounded};
pub use replay::{
    Begun, Enabled, Next, NodeStatus, Reason, Rejected, RepeatState, RepeatStatus, State, Status, StopRecord, next,
    start, status,
};
pub use spine::{DefinitionMismatch, Difference, Side, Spine, SpineRecord, compare, definition_mismatch, spine};
pub use statechart::project_statechart;
pub use write::{
    Beat, Choosing, Claim, Completion, DEFAULT_LEASE_SECS, MAX_ARGV, MAX_LEASE_SECS, MAX_OUTPUTS, MAX_TOKEN, PROVIDERS,
    Verdict, abandon, acknowledge_dead_letter, authorize_graph, choose, claim, claim_as, complete, complete_as,
    heartbeat, provider_of, vendor_of,
};
