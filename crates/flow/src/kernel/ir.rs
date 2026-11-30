//! The intermediate representation a definition compiles to, and the rules every IR must pass.
//!
//! The IR is plain data: maps keyed by id, in a fixed order, so its JSON is a function of its
//! content and [`content_hash`] is stable. `Started` pins a copy of it in the instance's log, and
//! replay runs [`validate`] on that copy again before it trusts it. `validate` holds the rules of
//! the IR version it is given and refuses any other version, so a later version's stricter rules
//! never reject an instance started under an earlier one. Guards are checked by the compiler, not
//! here: replay never touches jq.

use super::error::CompileError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The newest IR version: 2 added workdir, 3 effect runs, 4 snapshots, 5 parameter types,
/// 6 human ask templating and required fields, 7 receipt-aware stdin, 8 pinned agents, 9
/// enforced routing (`different_from`, BRO-3828), 10 bounded dynamic `map` + version-pinned
/// `subflow` (`uses:`, `disjoint_writes`, `reserve_providers`), and 11 streaming `emit: per_item`,
/// `Need::Settled`, `OnItemFailure::DeadLetter`, `stagger_secs`, `MAX_SPAWN = 2048`,
/// `RouteRef::Item`, `routing.tier`, and two-step `Class::Compile` -> `GraphAuthorized`.
pub const IR_VERSION: u32 = 11;

/// Global statically bounded spawn ceiling for IR v11 32x32 hierarchies (Wave 1 P1).
pub const MAX_SPAWN: usize = 2048;

/// The lowest IR version that expresses all features in this definition. Older shapes retain
/// their original version and hash, and continue to replay under their pinned rules.
pub fn version_for(ir: &Ir) -> u32 {
    let runs_effect = ir.nodes.values().any(|n| matches!(&n.class, Class::Effect { run, .. } if !run.is_empty()));
    let uses_v11 = ir.nodes.values().any(|n| {
        n.needs.iter().any(|need| matches!(need, Need::Settled { .. }))
            || matches!(&n.class, Class::Compile { .. })
            || matches!(
                &n.class,
                Class::Map { emit: EmitMode::PerItem, .. }
                    | Class::Map { on_item_failure: OnItemFailure::DeadLetter, .. }
                    | Class::Map { stagger_secs: Some(_), .. }
            )
            || matches!(&n.class, Class::Subflow { uses, .. } | Class::Map { uses, .. } if parse_dynamic_uses(uses).is_some())
            || n.write_scope.is_some()
            || n.min_review_score.is_some()
            || n.max_turn_tokens.is_some()
            || n.holdout_oracle_ref.is_some()
            || n.class.launch().is_some_and(|l| {
                l.min_tier.is_some() || l.different_from.iter().any(|r| matches!(r, RouteRef::Item { .. }))
            })
    });
    let uses_v10 = !ir.subflows.is_empty()
        || ir.nodes.values().any(|n| matches!(&n.class, Class::Map { .. } | Class::Subflow { .. }));
    if uses_v11 {
        11
    } else if uses_v10 {
        10
    } else if ir.nodes.values().any(|n| n.class.launch().is_some_and(|l| !l.different_from.is_empty())) {
        9
    } else if ir.nodes.values().any(|n| n.class.launch().is_some_and(|l| l.pinned_agent.is_some())) {
        8
    } else if ir.receipt_stdin {
        7
    } else if ir.nodes.values().any(|n| matches!(&n.class, Class::Human { fill_ask, required_body_fields, .. } if *fill_ask || !required_body_fields.is_empty())) {
        6
    } else if !ir.types.is_empty() {
        5
    } else if ir.nodes.values().any(|n| n.snapshot.is_some()) {
        4
    } else if runs_effect {
        3
    } else if ir.workdir.is_some() {
        2
    } else {
        1
    }
}

/// The most items a single `map` node may expand (compile-time hard ceiling, IR v10).
pub const MAX_MAP_ITEMS: u32 = 32;

/// The maximum nesting depth of version-pinned `uses:` subflows (IR v10).
pub const MAX_SUBFLOW_DEPTH: u32 = 2;

/// The maximum statically bounded expanded node count across parent + subflows (IR v10).
pub const MAX_EXPANDED_NODES: usize = 256;

/// The most iterations a repeat may declare. Replay walks a repeat's iterations, so a bound keeps
/// a replay's work bounded by the definition.
pub const MAX_REPEAT: u32 = 1000;

// The size bounds below are set from the flows the kernel is for, with room to spare: the
// verifier (4 nodes, depth 4, fan-in 2), a three-stratum review over five rounds (about a dozen
// nodes) and the fleet tick (13 steps, fan-in at most 13). Replay's cost per event is bounded by
// what one node reads, and its total by that times the events (`log::MAX_EVENTS`).

/// The most nodes a definition may declare: about twice the largest real flow. With
/// [`MAX_FAN_IN`] it bounds the work of re-evaluating a whole flow, which a log that keeps
/// changing an observation everything depends on asks for at every other event.
pub const MAX_NODES: usize = 64;

/// The most distinct nodes one node's evaluation may read: its needs, its switch, and the whole
/// body of every repeat it waits on (needing it, or needing a node in its body from outside),
/// each counted once. Above the tick's 13.
pub const MAX_FAN_IN: usize = 16;

/// The longest chain of dependencies (needs, switches, repeat bodies) a definition may have,
/// counted in nodes and repeats. Replay follows a chain by recursion, so this bounds its stack;
/// a 13-step tick in sequence is 13 deep.
pub const MAX_DEPTH: usize = 64;

/// The most bytes a compiled IR may serialize to. `Started` carries the whole IR and the params
/// ([`MAX_PARAMS`]) in one event line, which `log::MAX_LINE` (1 MiB) bounds, so anything that
/// compiles can start.
pub const MAX_IR: usize = 256 << 10;

/// The most bytes of params `start` takes, serialized.
pub const MAX_PARAMS: usize = 64 << 10;

/// A repeat's iteration index for each repeat enclosing a node; `{}` outside any repeat.
pub type Iteration = BTreeMap<String, u32>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ir {
    pub ir_version: u32,
    pub flow: String,
    pub version: u32,
    /// Param name to whether it is required.
    pub params: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub types: BTreeMap<String, ParamType>,
    pub nodes: BTreeMap<String, Node>,
    pub repeats: BTreeMap<String, Repeat>,
    /// The directory the flow's commands run in, `{{params.<name>}}` filled in when they run. A
    /// flow that declares none has its commands refused `workdir_invalid`. New in IR version 2
    /// ([`version_for`]); left out of the JSON when absent, so the IR of a flow without one is a
    /// version 1 IR and hashes as it did before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// Opt in to receipt-aware stdin (IR version 7).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub receipt_stdin: bool,
    /// Pinned child subflow IRs referenced by `Class::Subflow` or `Class::Map` (`uses: name@ver`).
    /// New in IR version 10; omitted when empty so IR v1-v9 hashes stay identical.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subflows: BTreeMap<String, Ir>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    String,
    Sha256,
}

/// Declared file scope lowered from `ExecutionGraph@1` and enforced on `complete()` (IR v11 P3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteScope {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_set: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_set: Vec<String>,
    pub posture: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_deleted_files: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub class: Class,
    /// Everything that must hold before the node is ready. Fork ids are already expanded into
    /// their branches.
    pub needs: Vec<Need>,
    pub switch: Option<Case>,
    /// Attempts allowed before the node fails; unlimited when absent.
    pub retry: Option<u32>,
    /// Seconds an attempt may run, heartbeats or not, before it counts as ended.
    pub cancel_after: Option<u64>,
    /// A pure node's: the commit (`{{params.<name>}}` filled in) of the workdir's repository its
    /// `run` runs in a snapshot of, never in the working tree (`kernel::snapshot`). New in IR
    /// version 4 and left out of the JSON when absent, so earlier IRs keep their hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// Lowered file scope from `ExecutionGraph@1`, enforced at completion (IR v11 P3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scope: Option<WriteScope>,
    /// Minimum required review score for synthetic cross-review gates (IR v11 P3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_review_score: Option<f64>,
    /// Token ceiling hint lowered from `ExecutionGraph@1` (IR v11 P3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turn_tokens: Option<u64>,
    /// Holdout oracle reference lowered from `ExecutionGraph@1` (IR v11 P3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_oracle_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "on", rename_all = "snake_case")]
pub enum Need {
    /// The node is done (in the matching iteration, see `replay`).
    Node { node: String },
    /// The repeat finished because its `until` held.
    Repeat { repeat: String },
    /// The repeat ran out of iterations: the `on_exhausted` route.
    Exhausted { repeat: String },
    /// Streaming settlement dependency on a `Class::Map` node (IR v11 P1): satisfied once at
    /// least `min` items (or `quorum_bps / 10_000` fraction of items) have settled. When
    /// `require_succeeded` is `true`, `DeadLettered` items are excluded.
    Settled {
        node: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<u32>,
        /// Basis points (1..=10000, where 10000 == 1.00) so `Need` remains `Eq` with zero floats.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quorum_bps: Option<u32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        require_succeeded: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Case {
    pub on: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Class {
    /// A command the kernel runs; its output is a function of its inputs.
    Pure { run: Vec<String> },
    /// A command the kernel runs to observe the world. Stale after `fresh_for` seconds, or when a
    /// declared input changed. `exit_map` names its exit statuses.
    Observe { run: Vec<String>, fresh_for: Option<u64>, inputs: Vec<Input>, exit_map: Vec<Exit> },
    /// Done by a performer, accepted when `verify` (run by the kernel) passes.
    Work { verify: Vec<String>, launch: Launch, wait: Option<Wait> },
    /// A performer proposes one of `edges` (name to jq guard).
    Choice { edges: BTreeMap<String, String>, launch: Launch },
    /// An action on the world: `run`, which the kernel runs once its `preconditions` (jq guards)
    /// hold. Never run twice in an iteration: after a run with no receipt, the kernel runs
    /// `reconcile` to learn its outcome instead. `run` is new in IR version 3 and left out of the
    /// JSON when empty, so an earlier IR's effects keep their hash (and are never run).
    Effect {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        run: Vec<String>,
        preconditions: Vec<String>,
        reconcile: Vec<String>,
        launch: Launch,
        wait: Option<Wait>,
    },
    /// Waits for the owner's answer to `ask`, through the asks ledger.
    Human {
        ask: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fill_ask: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        required_body_fields: Vec<String>,
    },
    /// Version-pinned single child subflow (`uses: <flow>@<version>`, IR v10).
    Subflow {
        uses: String,
        subflow_ir_hash: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        with: BTreeMap<String, String>,
    },
    /// Bounded dynamic fan-out over a verified upstream receipt (`class: map`, IR v10).
    Map {
        over: String,
        item_key: String,
        max_items: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrency_param: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ready_when: Option<ReadyWhen>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reserve_providers: Option<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        provider_pool: Vec<String>,
        #[serde(default)]
        on_item_failure: OnItemFailure,
        #[serde(default)]
        item_retry_max: u32,
        #[serde(default, skip_serializing_if = "EmitMode::is_default")]
        emit: EmitMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stagger_secs: Option<u64>,
        uses: String,
        subflow_ir_hash: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        with: BTreeMap<String, String>,
    },
    /// Deterministic in-kernel `ExecutionGraph@1` compiler node (IR v11 P3). Emits non-executable
    /// `SubflowCompiled`; a separate `GraphAuthorized` receipt is required before any dynamic
    /// consumer (`uses: dynamic(<node>)`) can claim it.
    Compile {
        from: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<Launch>,
    },
}

/// Intelligence tier ladder enforced by `routing.tier: at_least(T)` (IR v11 P2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Tier {
    T0,
    T1,
    T2,
    T3,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::T0 => "T0",
            Tier::T1 => "T1",
            Tier::T2 => "T2",
            Tier::T3 => "T3",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "T0" => Some(Tier::T0),
            "T1" => Some(Tier::T1),
            "T2" => Some(Tier::T2),
            "T3" => Some(Tier::T3),
            _ => None,
        }
    }
}

/// Map output emission mode (IR v11 P1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmitMode {
    #[default]
    All,
    PerItem,
}

impl EmitMode {
    pub fn is_default(&self) -> bool {
        matches!(self, EmitMode::All)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadyWhen {
    DisjointWrites,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnItemFailure {
    #[default]
    FailFast,
    CollectAll,
    /// Emit `ItemDeadLettered` on retry exhaustion; excluded from `require_succeeded: true`
    /// landing while holding the stop-gate open until acknowledged (IR v11 P1).
    DeadLetter,
}

impl Class {
    pub fn name(&self) -> &'static str {
        match self {
            Class::Pure { .. } => "pure",
            Class::Observe { .. } => "observe",
            Class::Work { .. } => "work",
            Class::Choice { .. } => "choice",
            Class::Effect { .. } => "effect",
            Class::Human { .. } => "human",
            Class::Subflow { .. } => "subflow",
            Class::Map { .. } => "map",
            Class::Compile { .. } => "compile",
        }
    }

    pub fn launch(&self) -> Option<&Launch> {
        match self {
            Class::Work { launch, .. } | Class::Choice { launch, .. } | Class::Effect { launch, .. } => Some(launch),
            Class::Compile { launch, .. } => launch.as_ref(),
            _ => None,
        }
    }

    pub fn wait(&self) -> Option<&Wait> {
        match self {
            Class::Work { wait, .. } | Class::Effect { wait, .. } => wait.as_ref(),
            _ => None,
        }
    }
}

/// One `exit_map` entry: an exit status and the value it names. Listed by exit status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exit {
    pub exit: i32,
    pub value: String,
}

/// A declared input of an observation: a param (fixed for the instance, so the observation
/// never goes stale by it) or a node it also needs (whose receipt digest it consumes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum Input {
    Param { name: String },
    Node { node: String },
}

/// Who performs a node and how to start them: the hint `next` returns. The kernel launches nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_agent: Option<crate::agents::AgentLaunch>,
    pub performer: Option<String>,
    pub skill: Option<String>,
    pub routing: BTreeMap<String, String>,
    /// `routing.provider: different_from(...)`, parsed (IR version 9): the providers the node's
    /// performer must differ from. The kernel enforces it at claim and complete (BRO-3828); the
    /// `routing` text stays the hint `next` returns. Empty, and left out of the JSON, otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub different_from: Vec<RouteRef>,
    /// `routing.tier: at_least(T)`, parsed (IR version 11 P2): minimum intelligence tier required
    /// for the attested performer. Left out of JSON when absent so v1-v10 hashes stay identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_tier: Option<Tier>,
}

/// One argument of `different_from`: a node whose receipt records the performer to differ from
/// (a work node the referencing node needs), a param naming a provider, or a per-item producer
/// reference (`different_from(item.<node>)`, IR v11 P2).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum RouteRef {
    Node { node: String },
    Param { name: String },
    Item { node: String },
}

/// A declared external wait: what the node waits on, and how often its claim must heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    pub external: String,
    pub heartbeat: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Repeat {
    pub body: Vec<String>,
    /// 0 means the definition gave none, which [`validate`] refuses.
    pub max: u32,
    pub until: Option<String>,
    pub on_exhausted: Option<String>,
}

/// `sha256:<hex>` of the IR's JSON.
pub fn content_hash(ir: &Ir) -> Result<String, CompileError> {
    let bytes = serde_json::to_vec(ir).map_err(|e| CompileError::invalid(format!("the IR does not serialize: {e}")))?;
    Ok(crate::log::line_hash(&bytes))
}

/// The rules of `different_from` (IR version 9, BRO-3828): only a work node routes by it; each
/// argument is a declared param, or a work node this node needs directly, so the performer it
/// names is recorded in a receipt the node consumes and fixed at the node's log position; the
/// list is non-empty and has no repeats.
fn check_route(ir: &Ir, id: &str, n: &Node, refs: &[RouteRef]) -> Result<(), CompileError> {
    if !matches!(n.class, Class::Work { .. }) {
        return Err(CompileError::invalid(format!("node {id} routes by different_from, which only a work node does")));
    }
    if refs.is_empty() {
        return Err(CompileError::invalid(format!("node {id} names nothing in different_from")));
    }
    let mut seen = BTreeSet::new();
    for r in refs {
        if !seen.insert(r) {
            return Err(CompileError::invalid(format!("node {id} names {r:?} twice in different_from")));
        }
        match r {
            RouteRef::Param { name } => {
                if !ir.params.contains_key(name) {
                    return Err(unknown(format!("node {id} different_from"), &format!("params.{name}")));
                }
            }
            RouteRef::Node { node: m } => {
                let Some(target) = ir.nodes.get(m) else {
                    return Err(unknown(format!("node {id} different_from"), m));
                };
                match &target.class {
                    Class::Work { .. } | Class::Subflow { .. } => {}
                    Class::Map { reserve_providers, provider_pool, .. } => {
                        let providers = super::write::PROVIDERS;
                        let has_reserve = reserve_providers.is_some_and(|r| r >= 1 && (r as usize) < providers.len());
                        let has_strict_pool = !provider_pool.is_empty()
                            && provider_pool.len() < providers.len()
                            && provider_pool.iter().all(|p| providers.contains(&p.as_str()));
                        if !has_reserve && !has_strict_pool {
                            return Err(CompileError::invalid(format!(
                                "node {id} routes different_from({m}), so map node {m} must declare reserve_providers >= 1 or a strict-subset provider_pool"
                            )));
                        }
                    }
                    _ => {
                        return Err(CompileError::invalid(format!(
                            "node {id} differs from {m}, which is a {} node, not a work, map, or subflow node",
                            target.class.name()
                        )));
                    }
                }
                if !n.needs.contains(&Need::Node { node: m.clone() }) {
                    return Err(CompileError::invalid(format!("node {id} differs from {m} without needing it")));
                }
            }
            RouteRef::Item { node: m } => {
                if m.trim().is_empty() || !m.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                    return Err(CompileError::invalid(format!(
                        "node {id} has invalid item reference {m:?} in different_from"
                    )));
                }
                if let Some(target) = ir.nodes.get(m) {
                    if !matches!(target.class, Class::Work { .. } | Class::Map { .. } | Class::Subflow { .. }) {
                        return Err(CompileError::invalid(format!(
                            "node {id} differs from item.{m}, which is a {} node",
                            target.class.name()
                        )));
                    }
                    let depends = n.needs.iter().any(|need| match need {
                        Need::Node { node } | Need::Settled { node, .. } => node == m,
                        _ => false,
                    });
                    if !depends {
                        return Err(CompileError::invalid(format!(
                            "node {id} differs from item.{m} without needing {m}"
                        )));
                    }
                } else if !ir.params.contains_key("item_key") {
                    // References to an upstream map node from inside a map child subflow are only
                    // valid when the flow accepts an `item_key` parameter; standalone flows must
                    // declare the referenced producer node.
                    return Err(unknown(format!("node {id} different_from(item.{m})"), m));
                }
            }
        }
    }
    Ok(())
}

fn unknown(from: impl Into<String>, name: &str) -> CompileError {
    CompileError::UnknownReference { from: from.into(), name: name.to_string() }
}

/// The rules every IR passes, at compile time and again on the copy a `Started` event pins.
/// Its version must be the lowest version expressing its features ([`version_for`]).
pub fn validate(ir: &Ir) -> Result<(), CompileError> {
    let want = version_for(ir);
    if ir.ir_version != want {
        return Err(CompileError::invalid(format!(
            "IR version {} is not {want}, the version of its shape",
            ir.ir_version
        )));
    }
    if ir.nodes.len() > MAX_NODES {
        return Err(CompileError::invalid(format!("{} nodes is more than {MAX_NODES}", ir.nodes.len())));
    }
    let node = |from: &str, name: &str| ir.nodes.get(name).ok_or_else(|| unknown(from, name));
    let repeat = |from: &str, name: &str| ir.repeats.get(name).ok_or_else(|| unknown(from, name));
    let param = |from: &str, name: &str| ir.params.contains_key(name).then_some(()).ok_or_else(|| unknown(from, name));

    for name in ir.types.keys() {
        param("types", name)?;
    }

    let body = |r: &str| ir.repeats.get(r).map(|r| r.body.iter().map(String::as_str)).into_iter().flatten();
    let member: BTreeMap<&str, &str> =
        ir.repeats.iter().flat_map(|(rid, r)| r.body.iter().map(move |b| (b.as_str(), rid.as_str()))).collect();
    for (id, n) in &ir.nodes {
        let mut read: BTreeSet<&str> = BTreeSet::new();
        let on = n.needs.iter().map(|need| match need {
            Need::Node { node } | Need::Settled { node, .. } => node.as_str(),
            Need::Repeat { repeat } | Need::Exhausted { repeat } => repeat.as_str(),
        });
        for m in on.chain(n.switch.as_ref().map(|c| c.on.as_str())) {
            match member.get(m) {
                Some(r) if member.get(id.as_str()) != Some(r) => {
                    read.insert(m);
                    read.extend(body(r));
                }
                _ if ir.repeats.contains_key(m) => read.extend(body(m)),
                _ => {
                    read.insert(m);
                }
            }
        }
        let reads = read.len();
        if reads > MAX_FAN_IN {
            return Err(CompileError::invalid(format!("node {id} reads {reads} nodes, more than {MAX_FAN_IN}")));
        }
    }

    let mut membership = BTreeMap::new();
    for (rid, r) in &ir.repeats {
        let from = format!("repeat {rid}");
        if r.max == 0 || r.max > MAX_REPEAT {
            return Err(CompileError::UnboundedLoop {
                detail: format!("repeat {rid} needs a max from 1 to {MAX_REPEAT}"),
            });
        }
        if r.body.is_empty() {
            return Err(CompileError::invalid(format!("repeat {rid} has an empty body")));
        }
        for b in &r.body {
            node(&from, b)?;
            if let Some(other) = membership.insert(b.as_str(), rid.as_str()) {
                return Err(CompileError::invalid(format!("node {b} is in the bodies of repeats {other} and {rid}")));
            }
        }
        if let Some(target) = &r.on_exhausted {
            node(&from, target)?;
            if r.body.contains(target) {
                return Err(CompileError::invalid(format!(
                    "repeat {rid} routes exhaustion to {target}, inside its own body"
                )));
            }
        }
    }

    for (id, n) in &ir.nodes {
        let from = format!("node {id}");
        for need in &n.needs {
            match need {
                Need::Node { node: m } | Need::Settled { node: m, .. } => {
                    node(&from, m)?;
                }
                Need::Repeat { repeat: r } | Need::Exhausted { repeat: r } => {
                    repeat(&from, r)?;
                }
            }
        }
        if n.retry == Some(0) {
            return Err(CompileError::invalid(format!("node {id} allows 0 attempts")));
        }
        if let Some(launch) = n.class.launch().filter(|l| !l.different_from.is_empty()) {
            check_route(ir, id, n, &launch.different_from)?;
        }
        if n.snapshot.is_some() && !matches!(n.class, Class::Pure { .. }) {
            return Err(CompileError::invalid(format!("node {id} runs in a snapshot, which only a pure node does")));
        }
        if let Some(case) = &n.switch {
            let declared = match &node(&from, &case.on)?.class {
                Class::Choice { edges, .. } => edges.contains_key(&case.value),
                Class::Observe { exit_map, .. } => exit_map.iter().any(|e| e.value == case.value),
                _ => false,
            };
            if !declared {
                return Err(CompileError::UndeclaredEdge {
                    node: id.clone(),
                    on: case.on.clone(),
                    value: case.value.clone(),
                });
            }
        }
        let command = |what: &str, argv: &[String]| {
            if argv.is_empty() {
                Err(CompileError::invalid(format!("node {id} needs a non-empty {what} command")))
            } else {
                Ok(())
            }
        };
        match &n.class {
            Class::Pure { run } => command("run", run)?,
            Class::Observe { run, fresh_for, inputs, exit_map } => {
                command("run", run)?;
                if fresh_for.is_none() && inputs.is_empty() {
                    return Err(CompileError::invalid(format!("observe node {id} needs fresh_for or inputs")));
                }
                if exit_map.is_empty() {
                    return Err(CompileError::invalid(format!("observe node {id} needs an exit_map")));
                }
                for input in inputs {
                    match input {
                        Input::Param { name } => param(&from, name)?,
                        Input::Node { node: m } => {
                            node(&from, m)?;
                            if !n.needs.contains(&Need::Node { node: m.clone() }) {
                                return Err(CompileError::invalid(format!(
                                    "observe node {id} reads {m} without needing it"
                                )));
                            }
                        }
                    }
                }
            }
            Class::Work { verify, .. } => command("verify", verify)?,
            Class::Choice { edges, .. } => {
                if edges.is_empty() {
                    return Err(CompileError::invalid(format!("choice node {id} declares no edges")));
                }
            }
            Class::Effect { run, reconcile, .. } => {
                if reconcile.is_empty() {
                    return Err(CompileError::EffectWithoutReconcile { node: id.clone() });
                }
                if ir.ir_version >= 3 {
                    command("run", run)?;
                }
            }
            Class::Human { ask, .. } => {
                if ask.trim().is_empty() {
                    return Err(CompileError::invalid(format!("human node {id} needs an ask")));
                }
            }
            Class::Subflow { uses, subflow_ir_hash, .. } => {
                if let Some(compile_node) = parse_dynamic_uses(uses) {
                    let target = node(&from, compile_node)?;
                    if !matches!(target.class, Class::Compile { .. }) {
                        return Err(CompileError::invalid(format!(
                            "subflow node {id} uses dynamic({compile_node}), which is not a compile node"
                        )));
                    }
                    if !n.needs.contains(&Need::Node { node: compile_node.to_string() }) {
                        return Err(CompileError::invalid(format!(
                            "subflow node {id} uses dynamic({compile_node}) without needing it"
                        )));
                    }
                } else {
                    check_pinned_subflow(ir, id, uses, subflow_ir_hash)?;
                }
            }
            Class::Compile { from: expr, .. } => {
                if expr.trim().is_empty() {
                    return Err(CompileError::invalid(format!("compile node {id} needs a non-empty from expression")));
                }
            }
            Class::Map {
                over,
                item_key,
                max_items,
                max_concurrency_param,
                reserve_providers,
                provider_pool,
                uses,
                subflow_ir_hash,
                ..
            } => {
                if *max_items == 0 || *max_items > MAX_MAP_ITEMS {
                    return Err(CompileError::invalid(format!(
                        "map node {id} needs max_items from 1 to {MAX_MAP_ITEMS}, got {max_items}"
                    )));
                }
                if over.trim().is_empty() {
                    return Err(CompileError::invalid(format!("map node {id} needs a non-empty over expression")));
                }
                if item_key.trim().is_empty() {
                    return Err(CompileError::invalid(format!("map node {id} needs a non-empty item_key expression")));
                }
                let referenced = over_referenced_nodes(over);
                if referenced.is_empty() {
                    return Err(CompileError::invalid(format!(
                        "map node {id} over expression must reference a node in needs (.nodes.<id>...)"
                    )));
                }
                for m in referenced {
                    node(&from, &m)?;
                    let needed = n.needs.iter().any(|need| match need {
                        Need::Node { node } | Need::Settled { node, .. } => node == &m,
                        _ => false,
                    });
                    if !needed {
                        return Err(CompileError::invalid(format!(
                            "map node {id} over expression reads {m} without needing it"
                        )));
                    }
                }
                if let Some(p) = max_concurrency_param {
                    param(&from, p)?;
                }
                let providers = super::write::PROVIDERS;
                if let Some(r) = reserve_providers
                    && (*r == 0 || (*r as usize) >= providers.len())
                {
                    return Err(CompileError::invalid(format!(
                        "map node {id} reserve_providers must be from 1 to {}",
                        providers.len().saturating_sub(1)
                    )));
                }
                if !provider_pool.is_empty() {
                    let mut seen = BTreeSet::new();
                    for p in provider_pool {
                        if !providers.contains(&p.as_str()) {
                            return Err(CompileError::invalid(format!(
                                "map node {id} provider_pool names unknown provider {p:?}"
                            )));
                        }
                        if !seen.insert(p.as_str()) {
                            return Err(CompileError::invalid(format!(
                                "map node {id} provider_pool lists {p:?} more than once"
                            )));
                        }
                    }
                }
                if let Some(compile_node) = parse_dynamic_uses(uses) {
                    let target = node(&from, compile_node)?;
                    if !matches!(target.class, Class::Compile { .. }) {
                        return Err(CompileError::invalid(format!(
                            "map node {id} uses dynamic({compile_node}), which is not a compile node"
                        )));
                    }
                    if !n.needs.contains(&Need::Node { node: compile_node.to_string() }) {
                        return Err(CompileError::invalid(format!(
                            "map node {id} uses dynamic({compile_node}) without needing it"
                        )));
                    }
                } else {
                    check_pinned_subflow(ir, id, uses, subflow_ir_hash)?;
                }
            }
        }
        // Validate Need::Settled targets a Class::Map node with a valid threshold.
        for need in &n.needs {
            if let Need::Settled { node: target_id, min, quorum_bps, .. } = need {
                let target = node(&from, target_id)?;
                let Class::Map { max_items, .. } = &target.class else {
                    return Err(CompileError::invalid(format!(
                        "node {id} has settled need on {target_id}, which is not a map node"
                    )));
                };
                if min.is_none() && quorum_bps.is_none() {
                    return Err(CompileError::invalid(format!(
                        "node {id} settled need on {target_id} requires min or quorum"
                    )));
                }
                if let Some(m) = min {
                    if *m == 0 {
                        return Err(CompileError::invalid(format!(
                            "node {id} settled need min on {target_id} must be >= 1"
                        )));
                    }
                    if *m > *max_items {
                        return Err(CompileError::invalid(format!(
                            "node {id} settled need min ({m}) on {target_id} exceeds map max_items ({max_items})"
                        )));
                    }
                }
                if let Some(bps) = quorum_bps
                    && (*bps == 0 || *bps > 10_000)
                {
                    return Err(CompileError::invalid(format!(
                        "node {id} settled need quorum_bps on {target_id} must be in 1..=10000"
                    )));
                }
            }
        }
    }
    let has_dynamic = ir.nodes.values().any(|n| match &n.class {
        Class::Subflow { uses, .. } | Class::Map { uses, .. } => parse_dynamic_uses(uses).is_some(),
        _ => false,
    });
    if !ir.subflows.is_empty() || has_dynamic {
        let mut visiting = BTreeSet::new();
        visiting.insert(format!("{}@{}", ir.flow, ir.version));
        let limit = if ir.ir_version >= 11 { MAX_SPAWN } else { MAX_EXPANDED_NODES };
        let expanded = check_subflow_bounds(ir, 0, limit, &mut visiting)?;
        if expanded > limit {
            return Err(CompileError::invalid(format!(
                "statically bounded expanded node count {expanded} exceeds {limit}"
            )));
        }
    }
    topology(ir)
}

/// Parses `dynamic(<compile_node>)` (IR v11 P3).
pub fn parse_dynamic_uses(uses: &str) -> Option<&str> {
    let inner = uses.strip_prefix("dynamic(")?.strip_suffix(')')?;
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return None;
    }
    Some(inner)
}

/// Extracts node ids referenced as `.nodes.<id>` in a jq `over:` expression.
pub fn over_referenced_nodes(expr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = expr.as_bytes();
    let needle = b".nodes.";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let start = i + needle.len();
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > start {
                let id = expr[start..end].to_string();
                if !out.contains(&id) {
                    out.push(id);
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

/// Parses `<name>@<version>` (pinned subflow reference).
pub fn parse_pinned_uses(uses: &str) -> Option<(&str, u32)> {
    let (name, ver) = uses.rsplit_once('@')?;
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return None;
    }
    let version: u32 = ver.parse().ok()?;
    if version == 0 {
        return None;
    }
    Some((name, version))
}

fn check_pinned_subflow(ir: &Ir, node_id: &str, uses: &str, expected_hash: &str) -> Result<(), CompileError> {
    let Some((name, ver)) = parse_pinned_uses(uses) else {
        return Err(CompileError::invalid(format!(
            "node {node_id} uses {uses:?}, which must be version-pinned as <flow>@<version>"
        )));
    };
    let Some(child) = ir.subflows.get(uses) else {
        return Err(CompileError::UnknownReference { from: format!("node {node_id} uses"), name: uses.to_string() });
    };
    if child.flow != name || child.version != ver {
        return Err(CompileError::invalid(format!(
            "node {node_id} pins {uses} but subflow IR is {}@{}",
            child.flow, child.version
        )));
    }
    let actual_hash = content_hash(child)?;
    if actual_hash != expected_hash {
        return Err(CompileError::invalid(format!(
            "node {node_id} subflow_ir_hash {expected_hash} does not match pinned IR {actual_hash}"
        )));
    }
    Ok(())
}

fn check_subflow_bounds(
    ir: &Ir,
    depth: u32,
    limit: usize,
    visiting: &mut BTreeSet<String>,
) -> Result<usize, CompileError> {
    if depth > MAX_SUBFLOW_DEPTH {
        return Err(CompileError::invalid(format!(
            "subflow nesting depth {depth} exceeds MAX_SUBFLOW_DEPTH ({MAX_SUBFLOW_DEPTH})"
        )));
    }
    let mut total = ir.nodes.len();
    for (nid, n) in &ir.nodes {
        let (uses, mult) = match &n.class {
            Class::Subflow { uses, .. } => (uses.as_str(), 1usize),
            Class::Map { uses, max_items, .. } => (uses.as_str(), *max_items as usize),
            _ => continue,
        };
        if parse_dynamic_uses(uses).is_some() {
            total = total.saturating_add(mult);
            continue;
        }
        if !visiting.insert(uses.to_string()) {
            return Err(CompileError::UnboundedLoop {
                detail: format!("node {nid} creates a cyclic subflow reference through {uses}"),
            });
        }
        let child = ir.subflows.get(uses).ok_or_else(|| CompileError::UnknownReference {
            from: format!("node {nid} uses"),
            name: uses.to_string(),
        })?;
        validate(child)?;
        let child_nodes = check_subflow_bounds(child, depth + 1, limit, visiting)?;
        visiting.remove(uses);
        total = total.saturating_add(child_nodes.saturating_mul(mult));
        if total > limit {
            return Err(CompileError::invalid(format!(
                "statically bounded expanded node count {total} exceeds {limit}"
            )));
        }
    }
    Ok(total)
}

/// Refuses a cycle through `needs`, switches and repeat bodies (the only loops are repeats) and
/// a chain longer than [`MAX_DEPTH`], in one topological pass.
fn topology(ir: &Ir) -> Result<(), CompileError> {
    let member: BTreeMap<&str, &str> =
        ir.repeats.iter().flat_map(|(rid, r)| r.body.iter().map(move |b| (b.as_str(), rid.as_str()))).collect();
    // Vertices: `n:<node>` and `r:<repeat>`. An edge points from a vertex to what it waits on;
    // waiting on a body node from outside its repeat waits on the whole repeat too.
    let mut deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (id, n) in &ir.nodes {
        let set = deps.entry(format!("n:{id}")).or_default();
        let on = n.needs.iter().filter_map(|need| match need {
            Need::Node { node } | Need::Settled { node, .. } => Some(node.as_str()),
            Need::Repeat { repeat } | Need::Exhausted { repeat } => {
                set.insert(format!("r:{repeat}"));
                None
            }
        });
        let on: Vec<&str> = on.chain(n.switch.as_ref().map(|c| c.on.as_str())).collect();
        for m in on {
            set.insert(format!("n:{m}"));
            if let Some(r) = member.get(m)
                && member.get(id.as_str()) != Some(r)
            {
                set.insert(format!("r:{r}"));
            }
        }
    }
    for (rid, r) in &ir.repeats {
        deps.entry(format!("r:{rid}")).or_default().extend(r.body.iter().map(|b| format!("n:{b}")));
    }
    let mut waiting: BTreeMap<&str, usize> = deps.iter().map(|(v, ds)| (v.as_str(), ds.len())).collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (v, ds) in &deps {
        for d in ds {
            dependents.entry(d.as_str()).or_default().push(v.as_str());
        }
    }
    let mut depth: BTreeMap<&str, usize> = BTreeMap::new();
    let mut free: Vec<&str> = waiting.iter().filter(|(_, n)| **n == 0).map(|(v, _)| *v).collect();
    let mut finished = 0;
    while let Some(v) = free.pop() {
        finished += 1;
        let d = depth.get(v).copied().unwrap_or(0) + 1;
        if d > MAX_DEPTH {
            return Err(CompileError::invalid(format!("a chain of dependencies is deeper than {MAX_DEPTH}")));
        }
        for w in dependents.get(v).map(Vec::as_slice).unwrap_or_default() {
            let at = depth.entry(w).or_default();
            *at = (*at).max(d);
            if let Some(n) = waiting.get_mut(w) {
                *n -= 1;
                if *n == 0 {
                    free.push(w);
                }
            }
        }
    }
    if finished == deps.len() {
        return Ok(());
    }
    let v = waiting.iter().find(|(_, n)| **n > 0).map_or("", |(v, _)| *v);
    let what = match v.strip_prefix("n:") {
        Some(id) => format!("node {id}"),
        None => format!("repeat {}", v.strip_prefix("r:").unwrap_or(v)),
    };
    Err(CompileError::UnboundedLoop {
        detail: format!("{what} waits on a cycle through needs (only a repeat may loop)"),
    })
}
