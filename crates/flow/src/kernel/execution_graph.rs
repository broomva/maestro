//! Single authoritative validator & IR v11 lowerer for `ExecutionGraph@1` (Spec §D2, Wave 1 P3).
//!
//! Both in-kernel `Class::Compile` nodes and workspace flows (`maestro flow compile-graph`) invoke
//! this exact module so there is never drift between runtime validation and offline checks.
//!
//! ## Non-Circular Compile → Authorize Rule
//! Any valid graph containing an `irreversible` task, a governance-class path, or
//! `budget_usd_cap > policy.auto_approve_usd` **compiles cleanly** with
//! `requires_owner_approval: true` (never rejecting before `ir_hash` exists) so the owner can
//! inspect and approve the exact `(source_digest, ir_hash, base_sha)` tuple.

use super::events::canonicalize_json;
use super::ir::{self, Class, IR_VERSION, Ir, Launch, MAX_SPAWN, Need, Node, RouteRef, Tier, content_hash, validate};
use super::writeset::{normalize_pattern, patterns_intersect};
use crate::log::line_hash;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Supported `ExecutionGraph` schema tag.
pub const EXECUTION_GRAPH_SCHEMA: &str = "execution-graph@1";

/// Maximum permitted recursive task decomposition depth (`decomposition.max_depth <= 2`).
pub const MAX_DECOMPOSITION_DEPTH: u32 = 2;

/// Default maximum USD budget that may be auto-authorized without explicit owner approval.
pub const DEFAULT_AUTO_APPROVE_USD: f64 = 25.0;

/// Top-level `ExecutionGraph@1` document emitted by an Architect (`T3`) node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionGraph {
    pub schema: String,
    pub intent: Intent,
    #[serde(default)]
    pub contracts: Vec<Contract>,
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub verification_gates: Vec<VerificationGate>,
    #[serde(default)]
    pub merge_units: Vec<MergeUnit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Intent {
    pub initiative_id: String,
    pub objective: String,
    pub base_sha: String,
    #[serde(default)]
    pub regime: Regime,
    #[serde(default)]
    pub budget_usd_cap: f64,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_approval_meta: Option<OwnerApprovalMeta>,
}

fn default_max_parallel() -> u32 {
    4
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Regime {
    FastPath,
    Explore,
    #[default]
    Swarm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerApprovalMeta {
    pub summary: String,
    #[serde(default)]
    pub irreversible_nodes: Vec<String>,
    #[serde(default)]
    pub tier_counts: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contract {
    pub id: String,
    pub kind: String,
    pub paths: Vec<String>,
    pub oracle: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub kind: TaskKind,
    pub tier: Tier,
    #[serde(default)]
    pub posture: Posture,
    #[serde(default)]
    pub write_set: Vec<String>,
    #[serde(default)]
    pub read_set: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<Dependency>,
    #[serde(default)]
    pub contract_refs: Vec<String>,
    #[serde(default)]
    pub oracle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_oracle_ref: Option<String>,
    #[serde(default)]
    pub reversibility_class: ReversibilityClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_deleted_files: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turn_tokens: Option<TokenLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation_policy: Option<EscalationPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decomposition: Option<Decomposition>,
    /// Optional explicit effect command (only permitted when allowlisted by `CompilePolicy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Contract,
    Implement,
    Test,
    Integrate,
    Explore,
    Effect,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Posture {
    ReadOnly,
    #[default]
    Execute,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReversibilityClass {
    #[default]
    Reversible,
    Guarded,
    Irreversible,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    #[serde(rename = "ref")]
    pub target: String,
    #[serde(default = "default_dep_kind")]
    pub kind: String,
}

fn default_dep_kind() -> String {
    "order".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenLimits {
    pub input: u64,
    pub output: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalationPolicy {
    #[serde(default)]
    pub ladder: Vec<String>,
    #[serde(default = "default_one")]
    pub max_attempts_per_tier: u32,
}

fn default_one() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decomposition {
    #[serde(default)]
    pub allowed: bool,
    #[serde(default)]
    pub max_depth: u32,
    #[serde(default = "default_one")]
    pub max_children: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationGate {
    pub id: String,
    pub applies_to: TaskKind,
    #[serde(default)]
    pub stage0_oracle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage1_cross_review: Option<CrossReviewGate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossReviewGate {
    pub required: bool,
    pub routing: String,
    pub min_tier: Tier,
    #[serde(default = "default_min_score")]
    pub min_score: u32,
}

fn default_min_score() -> u32 {
    7
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeUnit {
    pub id: String,
    pub strategy: String,
    #[serde(default)]
    pub members: Vec<String>,
    #[serde(default)]
    pub integrator_owns: Vec<String>,
}

/// Parent-pinned policy evaluated by `Class::Compile` and `maestro flow compile-graph`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompilePolicy {
    /// Maximum USD cap eligible for automatic authorization (`> cap` sets `requires_owner_approval = true`).
    #[serde(default = "default_auto_approve_usd")]
    pub auto_approve_usd: f64,
    /// Required dominating verification stages (default: `["cross_review"]` for `implement` tasks).
    #[serde(default = "default_must_dominate")]
    pub must_dominate: Vec<String>,
    /// Explicitly allowlisted effect identifiers (empty by default: unlisted effects are rejected).
    #[serde(default)]
    pub allowed_effects: Vec<String>,
    /// Governance-class path prefixes requiring `requires_owner_approval = true` and `tier >= T2`.
    #[serde(default = "default_governance_prefixes")]
    pub governance_paths: Vec<String>,
    /// Security / kernel path prefixes enforcing mechanical `tier >= T2`.
    #[serde(default = "default_kernel_security_prefixes")]
    pub security_kernel_paths: Vec<String>,
    /// Hard spawn ceiling (capped at [`MAX_SPAWN`]).
    #[serde(default = "default_max_spawn")]
    pub max_spawn: usize,
}

fn default_auto_approve_usd() -> f64 {
    DEFAULT_AUTO_APPROVE_USD
}

fn default_must_dominate() -> Vec<String> {
    vec!["cross_review".to_string()]
}

fn default_governance_prefixes() -> Vec<String> {
    vec![
        format!("{}/", maestro_store::broomva_paths::REPO_DIR),
        format!("{}/", maestro_store::broomva_paths::REPO_LEGACY_DIR),
        "AGENTS.md".into(),
        "CLAUDE.md".into(),
        "METALAYER.md".into(),
    ]
}

fn default_kernel_security_prefixes() -> Vec<String> {
    vec![
        "crates/flow/src/kernel/".into(),
        "crates/hosts/".into(),
        format!("{}/", maestro_store::broomva_paths::REPO_DIR),
        format!("{}/", maestro_store::broomva_paths::REPO_LEGACY_DIR),
        "security/".into(),
    ]
}

fn default_max_spawn() -> usize {
    MAX_SPAWN
}

impl Default for CompilePolicy {
    fn default() -> Self {
        Self {
            auto_approve_usd: default_auto_approve_usd(),
            must_dominate: default_must_dominate(),
            allowed_effects: Vec::new(),
            governance_paths: default_governance_prefixes(),
            security_kernel_paths: default_kernel_security_prefixes(),
            max_spawn: default_max_spawn(),
        }
    }
}

/// Deterministic output of compiling an [`ExecutionGraph`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledGraph {
    pub source_digest: String,
    pub policy_hash: String,
    pub ir_hash: String,
    pub base_sha: String,
    pub requires_owner_approval: bool,
    pub approval_reasons: Vec<String>,
    pub estimated_spawn_count: usize,
    pub ir: Ir,
}

/// Deterministic validation / lowering errors for `ExecutionGraph@1`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GraphCompileError {
    #[error("unsupported schema {schema:?}; expected {EXECUTION_GRAPH_SCHEMA:?}")]
    InvalidSchema { schema: String },
    #[error("invalid execution graph: {detail}")]
    Invalid { detail: String },
    #[error("duplicate id {id:?}")]
    DuplicateId { id: String },
    #[error("unknown reference {target:?} from {from:?}")]
    UnknownReference { from: String, target: String },
    #[error("dependency cycle detected involving {node:?}")]
    Cycle { node: String },
    #[error("invalid or unsafe path {path:?} in {context}: {detail}")]
    InvalidPath { context: String, path: String, detail: String },
    #[error(
        "waw_conflict: tasks {a:?} and {b:?} have overlapping write_set ({path_a:?} vs {path_b:?}) without transitive ordering"
    )]
    WawConflict { a: String, b: String, path_a: String, path_b: String },
    #[error(
        "raw_war_hazard: task {reader:?} reads {read_path:?} overlapping task {writer:?} write {write_path:?} without ordering"
    )]
    RawWarHazard { reader: String, writer: String, read_path: String, write_path: String },
    #[error("integrator_owned_path: task {task:?} writes {path:?} owned by merge_unit {merge_unit:?}")]
    IntegratorOwnedPath { task: String, merge_unit: String, path: String },
    #[error("contract_not_ordered: task {task:?} references contract {contract:?} without transitive depends_on")]
    ContractNotOrdered { task: String, contract: String },
    #[error("missing_oracle: {context} requires a non-empty oracle command")]
    MissingOracle { context: String },
    #[error("tier_floor_violated: {context} requires at least {required:?}, got {actual:?}")]
    TierFloorViolated { context: String, required: Tier, actual: Tier },
    #[error("fork_bomb_bound: {detail}")]
    ForkBombBound { detail: String },
    #[error("must_dominate_violated: policy requires {gate:?} gate covering all implement tasks")]
    MustDominateViolated { gate: String },
    #[error("unlisted_effect: task {task:?} declares effect {effect:?} not allowlisted by policy")]
    UnlistedEffect { task: String, effect: String },
}

impl GraphCompileError {
    pub fn code(&self) -> &'static str {
        match self {
            GraphCompileError::InvalidSchema { .. } => "invalid_schema",
            GraphCompileError::Invalid { .. } => "invalid_graph",
            GraphCompileError::DuplicateId { .. } => "duplicate_id",
            GraphCompileError::UnknownReference { .. } => "unknown_reference",
            GraphCompileError::Cycle { .. } => "cycle",
            GraphCompileError::InvalidPath { .. } => "invalid_path",
            GraphCompileError::WawConflict { .. } => "waw_conflict",
            GraphCompileError::RawWarHazard { .. } => "raw_war_hazard",
            GraphCompileError::IntegratorOwnedPath { .. } => "integrator_owned_path",
            GraphCompileError::ContractNotOrdered { .. } => "contract_not_ordered",
            GraphCompileError::MissingOracle { .. } => "missing_oracle",
            GraphCompileError::TierFloorViolated { .. } => "tier_floor_violated",
            GraphCompileError::ForkBombBound { .. } => "fork_bomb_bound",
            GraphCompileError::MustDominateViolated { .. } => "must_dominate_violated",
            GraphCompileError::UnlistedEffect { .. } => "unlisted_effect",
        }
    }
}

/// Computes the deterministic RFC 8785-compatible canonical JSON SHA-256 digest of `value`.
pub fn canonical_digest(value: &Value) -> Result<String, GraphCompileError> {
    let canon = canonicalize_json(value);
    let bytes = serde_json::to_vec(&canon).map_err(|e| GraphCompileError::Invalid { detail: e.to_string() })?;
    Ok(line_hash(&bytes))
}

fn normalize_path(raw: &str) -> Result<String, String> {
    normalize_pattern(raw)
}

fn patterns_overlap(a: &str, b: &str) -> bool {
    patterns_intersect(a, b).unwrap_or(false)
}

fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    let norm_pref = prefix.trim_end_matches('/');
    path == norm_pref || path.starts_with(&format!("{norm_pref}/")) || patterns_overlap(path, prefix)
}

/// Validates `graph` against `policy` and lowers it deterministically to a validated IR v11 [`Ir`].
pub fn compile_execution_graph(
    graph: &ExecutionGraph,
    policy: &CompilePolicy,
) -> Result<CompiledGraph, GraphCompileError> {
    if graph.schema != EXECUTION_GRAPH_SCHEMA {
        return Err(GraphCompileError::InvalidSchema { schema: graph.schema.clone() });
    }
    if graph.intent.initiative_id.trim().is_empty() || graph.intent.objective.trim().is_empty() {
        return Err(GraphCompileError::Invalid {
            detail: "intent.initiative_id and intent.objective must be non-empty".into(),
        });
    }
    if graph.intent.base_sha.trim().is_empty() {
        return Err(GraphCompileError::Invalid { detail: "intent.base_sha must be non-empty".into() });
    }
    if !graph.intent.budget_usd_cap.is_finite() || graph.intent.budget_usd_cap < 0.0 {
        return Err(GraphCompileError::Invalid { detail: "intent.budget_usd_cap must be finite and >= 0".into() });
    }
    if graph.tasks.is_empty() && graph.contracts.is_empty() {
        return Err(GraphCompileError::Invalid { detail: "execution graph has no contracts or tasks".into() });
    }

    // 1. Canonical source_digest & policy_hash.
    let source_val = serde_json::to_value(graph).map_err(|e| GraphCompileError::Invalid { detail: e.to_string() })?;
    let source_digest = canonical_digest(&source_val)?;
    let policy_val = serde_json::to_value(policy).map_err(|e| GraphCompileError::Invalid { detail: e.to_string() })?;
    let policy_hash = canonical_digest(&policy_val)?;

    // 2. Collect unique IDs and validate normalized paths + oracles on contracts & tasks.
    let mut all_ids: BTreeSet<String> = BTreeSet::new();
    let mut contract_ids: BTreeSet<String> = BTreeSet::new();
    let mut contract_paths: BTreeSet<String> = BTreeSet::new();
    let mut contract_norm_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for c in &graph.contracts {
        if c.id.trim().is_empty() || super::write::is_internal_claim_key(&c.id) {
            return Err(GraphCompileError::Invalid { detail: format!("invalid contract id {:?}", c.id) });
        }
        if !all_ids.insert(c.id.clone()) {
            return Err(GraphCompileError::DuplicateId { id: c.id.clone() });
        }
        contract_ids.insert(c.id.clone());
        if c.oracle.trim().is_empty() {
            return Err(GraphCompileError::MissingOracle { context: format!("contract {}", c.id) });
        }
        if c.paths.is_empty() {
            return Err(GraphCompileError::Invalid { detail: format!("contract {} must declare paths", c.id) });
        }
        let mut norm = Vec::with_capacity(c.paths.len());
        for p in &c.paths {
            let np = normalize_path(p).map_err(|detail| GraphCompileError::InvalidPath {
                context: format!("contract {}", c.id),
                path: p.clone(),
                detail,
            })?;
            contract_paths.insert(np.clone());
            norm.push(np);
        }
        contract_norm_paths.insert(c.id.clone(), norm);
    }

    let mut task_write_sets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut task_read_sets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in &graph.contracts {
        edges.insert(c.id.clone(), Vec::new());
    }

    for t in &graph.tasks {
        if t.id.trim().is_empty() || super::write::is_internal_claim_key(&t.id) {
            return Err(GraphCompileError::Invalid { detail: format!("invalid task id {:?}", t.id) });
        }
        if !all_ids.insert(t.id.clone()) {
            return Err(GraphCompileError::DuplicateId { id: t.id.clone() });
        }
        if matches!(t.kind, TaskKind::Contract | TaskKind::Implement | TaskKind::Test | TaskKind::Integrate)
            && t.oracle.trim().is_empty()
        {
            return Err(GraphCompileError::MissingOracle { context: format!("task {}", t.id) });
        }
        let mut ws = Vec::with_capacity(t.write_set.len());
        for p in &t.write_set {
            let np = normalize_path(p).map_err(|detail| GraphCompileError::InvalidPath {
                context: format!("task {} write_set", t.id),
                path: p.clone(),
                detail,
            })?;
            ws.push(np);
        }
        let mut rs = Vec::with_capacity(t.read_set.len());
        for p in &t.read_set {
            let np = normalize_path(p).map_err(|detail| GraphCompileError::InvalidPath {
                context: format!("task {} read_set", t.id),
                path: p.clone(),
                detail,
            })?;
            rs.push(np);
        }
        if matches!(t.posture, Posture::ReadOnly) && !ws.is_empty() {
            return Err(GraphCompileError::Invalid {
                detail: format!("read_only task {} may not declare non-empty write_set", t.id),
            });
        }
        // Unlisted effect check.
        if let Some(eff) = &t.effect
            && !policy.allowed_effects.iter().any(|allowed| allowed == eff)
        {
            return Err(GraphCompileError::UnlistedEffect { task: t.id.clone(), effect: eff.clone() });
        }
        if matches!(t.kind, TaskKind::Effect) && t.effect.is_none() {
            return Err(GraphCompileError::UnlistedEffect { task: t.id.clone(), effect: "<unspecified>".into() });
        }
        task_write_sets.insert(t.id.clone(), ws);
        task_read_sets.insert(t.id.clone(), rs);
        edges.insert(t.id.clone(), Vec::new());
    }

    // 3. Validate dependency references + build adjacency & check acyclicity (Kahn's topo sort).
    let mut deps_direct: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut indegree: BTreeMap<String, usize> = all_ids.iter().map(|id| (id.clone(), 0)).collect();
    for t in &graph.tasks {
        let mut dlist = Vec::new();
        for dep in &t.depends_on {
            if !all_ids.contains(&dep.target) {
                return Err(GraphCompileError::UnknownReference {
                    from: format!("task {}.depends_on", t.id),
                    target: dep.target.clone(),
                });
            }
            if dep.target == t.id {
                return Err(GraphCompileError::Cycle { node: t.id.clone() });
            }
            dlist.push(dep.target.clone());
            edges.entry(dep.target.clone()).or_default().push(t.id.clone());
            *indegree.entry(t.id.clone()).or_insert(0) += 1;
        }
        deps_direct.insert(t.id.clone(), dlist);
    }

    let mut q: VecDeque<String> = indegree.iter().filter(|(_, d)| **d == 0).map(|(k, _)| k.clone()).collect();
    let mut visited = 0usize;
    let mut topo_order = Vec::with_capacity(all_ids.len());
    while let Some(u) = q.pop_front() {
        visited += 1;
        topo_order.push(u.clone());
        if let Some(nexts) = edges.get(&u) {
            for v in nexts {
                if let Some(deg) = indegree.get_mut(v) {
                    *deg -= 1;
                    if *deg == 0 {
                        q.push_back(v.clone());
                    }
                }
            }
        }
    }
    if visited != all_ids.len() {
        let cyc = indegree.into_iter().find(|(_, d)| *d > 0).map(|(k, _)| k).unwrap_or_default();
        return Err(GraphCompileError::Cycle { node: cyc });
    }

    // Compute transitive ancestor map: ancestors[id] = all transitive dependencies of id.
    let mut ancestors: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for id in &topo_order {
        let mut set = BTreeSet::new();
        if let Some(direct) = deps_direct.get(id) {
            for dep in direct {
                set.insert(dep.clone());
                if let Some(dep_anc) = ancestors.get(dep) {
                    set.extend(dep_anc.iter().cloned());
                }
            }
        }
        ancestors.insert(id.clone(), set);
    }
    let is_ordered = |a: &str, b: &str| -> bool {
        ancestors.get(a).is_some_and(|s| s.contains(b)) || ancestors.get(b).is_some_and(|s| s.contains(a))
    };

    // 4. Contract-before-implementation ordering.
    for t in &graph.tasks {
        for cref in &t.contract_refs {
            if !contract_ids.contains(cref) {
                return Err(GraphCompileError::UnknownReference {
                    from: format!("task {}.contract_refs", t.id),
                    target: cref.clone(),
                });
            }
            if !ancestors.get(&t.id).is_some_and(|s| s.contains(cref)) {
                return Err(GraphCompileError::ContractNotOrdered { task: t.id.clone(), contract: cref.clone() });
            }
        }
    }

    // 5. Merge unit integrator_owns validation & worker overlap check.
    let mut integrator_owned: Vec<(String, String)> = Vec::new();
    for mu in &graph.merge_units {
        for m in &mu.members {
            if !all_ids.contains(m) {
                return Err(GraphCompileError::UnknownReference {
                    from: format!("merge_unit {}.members", mu.id),
                    target: m.clone(),
                });
            }
        }
        for p in &mu.integrator_owns {
            let np = normalize_path(p).map_err(|detail| GraphCompileError::InvalidPath {
                context: format!("merge_unit {}.integrator_owns", mu.id),
                path: p.clone(),
                detail,
            })?;
            integrator_owned.push((mu.id.clone(), np));
        }
    }
    for t in &graph.tasks {
        if matches!(t.kind, TaskKind::Integrate) {
            continue;
        }
        if let Some(ws) = task_write_sets.get(&t.id) {
            for w in ws {
                for (mu_id, owned) in &integrator_owned {
                    if patterns_overlap(w, owned) {
                        return Err(GraphCompileError::IntegratorOwnedPath {
                            task: t.id.clone(),
                            merge_unit: mu_id.clone(),
                            path: w.clone(),
                        });
                    }
                }
            }
        }
    }

    // 6. WAW and RAW/WAR hazard checks across all unordered task pairs.
    for (i, ta) in graph.tasks.iter().enumerate() {
        let ws_a = &task_write_sets[&ta.id];
        let rs_a = &task_read_sets[&ta.id];
        for tb in graph.tasks.iter().skip(i + 1) {
            if is_ordered(&ta.id, &tb.id) {
                continue;
            }
            let ws_b = &task_write_sets[&tb.id];
            let rs_b = &task_read_sets[&tb.id];
            for pa in ws_a {
                for pb in ws_b {
                    if patterns_overlap(pa, pb) {
                        return Err(GraphCompileError::WawConflict {
                            a: ta.id.clone(),
                            b: tb.id.clone(),
                            path_a: pa.clone(),
                            path_b: pb.clone(),
                        });
                    }
                }
            }
            // RAW/WAR: reading a path written by an unordered peer (unless it's a frozen ContractArtifact path).
            for ra in rs_a {
                if contract_paths.iter().any(|cp| patterns_overlap(ra, cp)) {
                    continue;
                }
                for wb in ws_b {
                    if patterns_overlap(ra, wb) {
                        return Err(GraphCompileError::RawWarHazard {
                            reader: ta.id.clone(),
                            writer: tb.id.clone(),
                            read_path: ra.clone(),
                            write_path: wb.clone(),
                        });
                    }
                }
            }
            for rb in rs_b {
                if contract_paths.iter().any(|cp| patterns_overlap(rb, cp)) {
                    continue;
                }
                for wa in ws_a {
                    if patterns_overlap(rb, wa) {
                        return Err(GraphCompileError::RawWarHazard {
                            reader: tb.id.clone(),
                            writer: ta.id.clone(),
                            read_path: rb.clone(),
                            write_path: wa.clone(),
                        });
                    }
                }
            }
        }
    }

    // 7. Tier floor enforcement + fork-bomb bounds + policy must_dominate + non-circular approval reasons.
    let mut approval_reasons = Vec::new();
    if graph.intent.budget_usd_cap > policy.auto_approve_usd {
        approval_reasons.push(format!(
            "budget_usd_cap ({:.2}) exceeds policy.auto_approve_usd ({:.2})",
            graph.intent.budget_usd_cap, policy.auto_approve_usd
        ));
    }

    let spawn_cap = policy.max_spawn.min(MAX_SPAWN);
    let mut estimated_spawn_count: usize = graph.contracts.len();
    let mut has_implement_task = false;

    for t in &graph.tasks {
        if matches!(t.kind, TaskKind::Implement) {
            has_implement_task = true;
        }
        let ws = &task_write_sets[&t.id];
        let touches_security_or_kernel =
            ws.iter().any(|p| policy.security_kernel_paths.iter().any(|pref| path_matches_prefix(p, pref)));
        let touches_governance =
            ws.iter().any(|p| policy.governance_paths.iter().any(|pref| path_matches_prefix(p, pref)));

        if (touches_security_or_kernel || touches_governance) && t.tier < Tier::T2 {
            return Err(GraphCompileError::TierFloorViolated {
                context: format!("task {} touching security/kernel/governance path", t.id),
                required: Tier::T2,
                actual: t.tier,
            });
        }
        if matches!(t.reversibility_class, ReversibilityClass::Irreversible) {
            approval_reasons.push(format!("task {} is irreversible", t.id));
        }
        if touches_governance {
            approval_reasons.push(format!("task {} writes governance path", t.id));
        }

        // Fork-bomb check on recursive decomposition.
        let task_spawn = if let Some(dec) = &t.decomposition
            && dec.allowed
        {
            if dec.max_depth > MAX_DECOMPOSITION_DEPTH {
                return Err(GraphCompileError::ForkBombBound {
                    detail: format!(
                        "task {} decomposition.max_depth {} exceeds hard ceiling {}",
                        t.id, dec.max_depth, MAX_DECOMPOSITION_DEPTH
                    ),
                });
            }
            let children = dec.max_children.max(1) as usize;
            let mut acc = 1usize;
            for _ in 0..dec.max_depth {
                acc = acc.checked_mul(children).ok_or_else(|| GraphCompileError::ForkBombBound {
                    detail: format!("task {} recursive spawn count overflows", t.id),
                })?;
                if acc > spawn_cap {
                    return Err(GraphCompileError::ForkBombBound {
                        detail: format!("task {} expanded spawn count {} exceeds cap {}", t.id, acc, spawn_cap),
                    });
                }
            }
            acc
        } else {
            1
        };
        estimated_spawn_count = estimated_spawn_count
            .checked_add(task_spawn)
            .ok_or_else(|| GraphCompileError::ForkBombBound { detail: "total graph spawn count overflows".into() })?;
        if estimated_spawn_count > spawn_cap {
            return Err(GraphCompileError::ForkBombBound {
                detail: format!("total expanded spawn count {estimated_spawn_count} exceeds cap {spawn_cap}"),
            });
        }
    }

    // Policy must_dominate check (e.g. cross_review for implement tasks at >= T3).
    if has_implement_task && policy.must_dominate.iter().any(|g| g == "cross_review") {
        let implement_gate = graph.verification_gates.iter().find(|g| {
            matches!(g.applies_to, TaskKind::Implement) && g.stage1_cross_review.as_ref().is_some_and(|cr| cr.required)
        });
        let Some(gate) = implement_gate else {
            return Err(GraphCompileError::MustDominateViolated { gate: "cross_review".into() });
        };
        if let Some(cr) = &gate.stage1_cross_review
            && cr.min_tier < Tier::T3
        {
            return Err(GraphCompileError::TierFloorViolated {
                context: format!("verification_gate {}.stage1_cross_review", gate.id),
                required: Tier::T3,
                actual: cr.min_tier,
            });
        }
    }

    // Also check any declared cross-review gate's tier floor.
    for g in &graph.verification_gates {
        if let Some(cr) = &g.stage1_cross_review
            && cr.required
            && cr.min_tier < Tier::T3
        {
            return Err(GraphCompileError::TierFloorViolated {
                context: format!("verification_gate {}.stage1_cross_review", g.id),
                required: Tier::T3,
                actual: cr.min_tier,
            });
        }
    }

    // 8. Lower deterministically to a validated IR v11 `Ir`.
    let ir = lower_to_ir(graph)?;
    validate(&ir).map_err(|e| GraphCompileError::Invalid { detail: format!("lowered IR invalid: {e}") })?;
    let ir_hash = content_hash(&ir).map_err(|e| GraphCompileError::Invalid { detail: e.to_string() })?;

    Ok(CompiledGraph {
        source_digest,
        policy_hash,
        ir_hash,
        base_sha: graph.intent.base_sha.clone(),
        requires_owner_approval: !approval_reasons.is_empty(),
        approval_reasons,
        estimated_spawn_count,
        ir,
    })
}

fn lower_to_ir(graph: &ExecutionGraph) -> Result<Ir, GraphCompileError> {
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    let cross_review_implement = graph.verification_gates.iter().find(|g| {
        matches!(g.applies_to, TaskKind::Implement) && g.stage1_cross_review.as_ref().is_some_and(|cr| cr.required)
    });

    for c in &graph.contracts {
        nodes.insert(
            c.id.clone(),
            Node {
                class: Class::Work {
                    verify: vec!["sh".into(), "-c".into(), c.oracle.clone()],
                    launch: Launch { min_tier: Some(Tier::T3), ..Launch::default() },
                    wait: None,
                },
                needs: Vec::new(),
                switch: None,
                retry: Some(1),
                cancel_after: None,
                snapshot: None,
            },
        );
    }

    for t in &graph.tasks {
        let needs: Vec<Need> = t.depends_on.iter().map(|d| Need::Node { node: d.target.clone() }).collect();
        let verify_cmd = if t.oracle.trim().is_empty() {
            vec!["/usr/bin/true".into()]
        } else {
            vec!["sh".into(), "-c".into(), t.oracle.clone()]
        };
        let mut launch = Launch { min_tier: Some(t.tier), ..Launch::default() };
        launch.routing.insert("tier".into(), format!("at_least({})", t.tier.as_str()));
        let class = Class::Work { verify: verify_cmd, launch, wait: None };
        let attempts = t.escalation_policy.as_ref().map_or(1, |e| e.max_attempts_per_tier.max(1));
        nodes.insert(
            t.id.clone(),
            Node { class, needs, switch: None, retry: Some(attempts), cancel_after: t.timeout_secs, snapshot: None },
        );

        // Attach dominating Stage-1 cross-review node for implement tasks when required.
        if matches!(t.kind, TaskKind::Implement)
            && let Some(gate) = cross_review_implement
            && let Some(cr) = &gate.stage1_cross_review
        {
            let review_id = format!("{}_review", t.id);
            let mut rlaunch = Launch {
                min_tier: Some(cr.min_tier),
                different_from: vec![RouteRef::Node { node: t.id.clone() }],
                ..Launch::default()
            };
            rlaunch.routing.insert("provider".into(), format!("different_from({})", t.id));
            rlaunch.routing.insert("tier".into(), format!("at_least({})", cr.min_tier.as_str()));
            nodes.insert(
                review_id,
                Node {
                    class: Class::Work { verify: vec!["/usr/bin/true".into()], launch: rlaunch, wait: None },
                    needs: vec![Need::Node { node: t.id.clone() }],
                    switch: None,
                    retry: Some(1),
                    cancel_after: None,
                    snapshot: None,
                },
            );
        }
    }

    let mut params = BTreeMap::new();
    params.insert("base_sha".to_string(), false);
    let mut ir = Ir {
        ir_version: IR_VERSION,
        flow: format!("eg_{}", sanitize_flow_name(&graph.intent.initiative_id)),
        version: 1,
        params,
        types: BTreeMap::new(),
        workdir: None,
        receipt_stdin: false,
        nodes,
        repeats: BTreeMap::new(),
        subflows: BTreeMap::new(),
    };
    ir.ir_version = ir::version_for(&ir);
    Ok(ir)
}

fn sanitize_flow_name(raw: &str) -> String {
    let s: String =
        raw.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    if s.is_empty() { "swarm".to_string() } else { s }
}

/// Parses either JSON or YAML text into an [`ExecutionGraph`].
pub fn parse_execution_graph(raw: &str) -> Result<ExecutionGraph, GraphCompileError> {
    if let Ok(g) = serde_json::from_str::<ExecutionGraph>(raw) {
        return Ok(g);
    }
    serde_yaml::from_str::<ExecutionGraph>(raw).map_err(|e| GraphCompileError::Invalid { detail: e.to_string() })
}

/// Parses a [`CompilePolicy`] from JSON or YAML text.
pub fn parse_compile_policy(raw: &str) -> Result<CompilePolicy, GraphCompileError> {
    if let Ok(p) = serde_json::from_str::<CompilePolicy>(raw) {
        return Ok(p);
    }
    serde_yaml::from_str::<CompilePolicy>(raw).map_err(|e| GraphCompileError::Invalid { detail: e.to_string() })
}

/// Helper for extracting a JSON summary of [`CompiledGraph`] for CLI / MCP output.
pub fn compiled_summary_json(cg: &CompiledGraph) -> Value {
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(true));
    m.insert("source_digest".into(), Value::String(cg.source_digest.clone()));
    m.insert("policy_hash".into(), Value::String(cg.policy_hash.clone()));
    m.insert("ir_hash".into(), Value::String(cg.ir_hash.clone()));
    m.insert("base_sha".into(), Value::String(cg.base_sha.clone()));
    m.insert("requires_owner_approval".into(), Value::Bool(cg.requires_owner_approval));
    m.insert("approval_reasons".into(), Value::Array(cg.approval_reasons.iter().cloned().map(Value::String).collect()));
    m.insert("estimated_spawn_count".into(), Value::from(cg.estimated_spawn_count as u64));
    m.insert("ir_version".into(), Value::from(cg.ir.ir_version));
    m.insert("node_count".into(), Value::from(cg.ir.nodes.len() as u64));
    Value::Object(m)
}
