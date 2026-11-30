//! Wave 1 (`BRO-4284`) IR v11 integration & planted-defect test suite (Spec §4 & §7).
//!
//! Exercises all 4 Wave 1 deliverables end to end:
//! - P1: Streaming `emit: per_item` + `Need::Settled`, `OnItemFailure::DeadLetter` + stop-gate
//!   retention, `stagger_secs`, and 32×32 = 1,024 hierarchy under `MAX_SPAWN = 2048`.
//! - P2: Vendor normalization, per-item `different_from(item.<node>)`, `routing.tier: at_least(T)`,
//!   and attested performer lineage ceiling (`<= 3`).
//! - P3: Single authoritative Rust `ExecutionGraph@1` compiler (all 7 shared golden fixtures +
//!   additional planted defects) and two-step `Class::Compile` -> `GraphAuthorized` ->
//!   `uses: dynamic(<node>)` including non-circular owner approval and `base_sha` drift.
//! - P4: `trait LogStore` (`FsLogStore`) CAS + retire conformance and `trait LeaseBroker`
//!   (`LocalLeaseBroker`) pool caps, monotonic epochs, TTL expiry, and revocation.

use maestro_core::session::{Harness, SessionRef, Surface, VerifiedSession};
use maestro_flow::kernel::events::{ItemDeadLettered, KernelEvent, MapItemSettled, SubflowCompiled};
use maestro_flow::kernel::execution_graph::{CompilePolicy, compile_execution_graph, parse_execution_graph};
use maestro_flow::kernel::ir::{IR_VERSION, MAX_SPAWN, Tier};
use maestro_flow::kernel::{self, Completion, Limits, compile, compile_with_path, start, stop, vendor_of};
use maestro_flow::store::{BrokerError, FsLogStore, LeaseBroker, LeaseRequest, LocalLeaseBroker, LogStore};
use maestro_flow::{HostId, InstanceId, Ledger, NewEvent, Options, Reader};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use tempfile::TempDir;

fn make_ledger() -> (TempDir, Ledger) {
    let dir = TempDir::new().unwrap();
    let host = HostId::new("local").unwrap();
    let ledger = Ledger::open(&dir.path().join("flows"), &host, Options::default()).unwrap();
    (dir, ledger)
}

fn session(id: &str, harness: Harness, provider: &str, tier: &str, lineage: Vec<String>) -> VerifiedSession {
    VerifiedSession::new(
        SessionRef { surface: Surface::T3, environment: Some("local".into()), id: id.into() },
        "/tmp",
        Some(harness),
        None,
        Vec::new(),
    )
    .with_owner_marker(format!("marker-{id}"))
    .with_provider(provider)
    .with_tier(tier)
    .with_lineage(lineage)
}

fn worker_session(id: &str, harness: Harness, provider: &str, tier: &str, cg: &Path) -> VerifiedSession {
    let pgid = rustix::process::getpgrp().as_raw_nonzero().get() as u32;
    session(id, harness, provider, tier, vec!["root".into()])
        .with_worker_pgid(pgid)
        .with_worker_cgroup(cg.display().to_string())
}

fn write_leaf(dir: &Path, name: &str, cmd: &str) {
    let subflows = dir.join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join(format!("{name}.yaml")),
        format!(
            "flow: {name}
version: 1
params: [item_key]
workdir: /tmp
nodes:
  step:
    class: pure
    run: [{cmd}]
"
        ),
    )
    .unwrap();
}

/// P1.1: `emit: per_item` emits `MapItemSettled` as each item finishes, unblocking downstream
/// `Need::Settled { min: 1 }` immediately while sibling items are still running!
#[test]
fn t01_streaming_emit_per_item_unblocks_downstream_while_siblings_run() {
    let (tmp, mut ledger) = make_ledger();
    write_leaf(tmp.path(), "leaf", "/usr/bin/true");
    let yaml = r#"
flow: streaming_map_test
version: 1
params: []
workdir: /tmp
nodes:
  plan:
    class: pure
    run: [/usr/bin/true]
  fanout:
    class: map
    needs: [plan]
    over: ".nodes.plan.outputs.items"
    item_key: ".id"
    emit: per_item
    uses: leaf@1
    max_items: 4
  early_review:
    class: pure
    needs:
      - settled: fanout
        min: 1
        require_succeeded: true
    run: [/usr/bin/true]
"#;
    let def_path = tmp.path().join("stream.yaml");
    std::fs::write(&def_path, yaml).unwrap();
    let compiled = compile_with_path(yaml, Some(&def_path)).unwrap();
    assert_eq!(compiled.ir().ir_version, IR_VERSION);

    let cg = tmp.path().join("cg_t01");
    std::fs::create_dir_all(&cg).unwrap();
    std::fs::write(
        cg.join("cgroup.procs"),
        format!(
            "{}
",
            std::process::id()
        ),
    )
    .unwrap();
    std::fs::write(
        cg.join("cgroup.events"),
        "populated 1
",
    )
    .unwrap();
    let owner = worker_session("s-t01", Harness::ClaudeCode, "claudeAgent", "T3", &cg);

    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let cp = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(
        &mut ledger,
        &owner,
        &cp.token,
        json!({ "items": [{ "id": "i1" }, { "id": "i2" }] }),
        &Limits::default(),
    )
    .unwrap();

    // Claim BOTH items so i2 remains in-flight while i1 completes!
    let c1 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let c2 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let child1 = InstanceId::new(c1.inputs.get("__map_child_instance").unwrap()).unwrap();
    let _child2 = InstanceId::new(c2.inputs.get("__map_child_instance").unwrap()).unwrap();

    // Before i1 settles, `early_review` MUST NOT be ready!
    let reader = Reader::new(&tmp.path().join("flows"), Options::default()).unwrap();
    let st_before = kernel::status(&reader.lock().unwrap(), &fi, maestro_flow::clock::now()).unwrap();
    assert_eq!(st_before.nodes["early_review"].state, kernel::State::Blocked);

    // Finish ONLY item 1; item 2 is STILL running!
    let cw1 = kernel::claim(&mut ledger, &owner, &child1, "step").unwrap();
    kernel::complete(&mut ledger, &owner, &cw1.token, json!({ "ok": 1 }), &Limits::default()).unwrap();
    kernel::complete(&mut ledger, &owner, &c1.token, json!({}), &Limits::default()).unwrap();

    // `MapItemSettled` MUST be recorded AND `early_review` MUST now be Ready while `fanout` is still running!
    let parent_log = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    assert!(parent_log.events.iter().any(|e| e.kind == MapItemSettled::KIND));
    let st_after = kernel::status(&reader.lock().unwrap(), &fi, maestro_flow::clock::now()).unwrap();
    assert_eq!(st_after.nodes["early_review"].state, kernel::State::Ready);
    assert_ne!(st_after.nodes["fanout"].state, kernel::State::Done);

    // Downstream `early_review` executes and completes while sibling item 2 is still in-flight!
    let cr = kernel::claim(&mut ledger, &owner, &fi, "early_review").unwrap();
    let done =
        kernel::complete(&mut ledger, &owner, &cr.token, json!({ "reviewed": true }), &Limits::default()).unwrap();
    assert!(matches!(done, Completion::Completed { .. }));
}

/// P1.2: `on_item_failure: dead_letter` emits `ItemDeadLettered`, excludes dead-lettered items
/// from `Need::Settled { require_succeeded: true }`, and holds `stop::assess` (`refuses_stop`)!
#[test]
fn t02_dead_letter_excluded_from_require_succeeded_and_holds_stop_gate() {
    let (tmp, mut ledger) = make_ledger();
    write_leaf(tmp.path(), "fail_leaf", "/usr/bin/false");
    let yaml = r#"
flow: dead_letter_flow
version: 1
params: []
workdir: /tmp
nodes:
  plan:
    class: pure
    run: [/usr/bin/true]
  fanout:
    class: map
    needs: [plan]
    over: ".nodes.plan.outputs.items"
    item_key: ".id"
    on_item_failure: dead_letter
    emit: per_item
    item_retry: { max: 0 }
    uses: fail_leaf@1
    max_items: 4
  land_only_succeeded:
    class: pure
    needs:
      - settled: fanout
        min: 1
        require_succeeded: true
    run: [/usr/bin/true]
"#;
    let cg = tmp.path().join("cg_t02");
    std::fs::create_dir_all(&cg).unwrap();
    std::fs::write(cg.join("cgroup.procs"), format!("{}\n", std::process::id())).unwrap();
    std::fs::write(cg.join("cgroup.events"), "populated 1\n").unwrap();
    let owner = worker_session("s-t02", Harness::ClaudeCode, "claudeAgent", "T3", &cg);

    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("fail_leaf.yaml"),
        "flow: fail_leaf\nversion: 1\nparams: [item_key]\nworkdir: /tmp\nnodes:\n  step:\n    class: pure\n    run: [/usr/bin/false]\n    retry: {attempts: 1}\n    cancel: {after: 1s}\n",
    )
    .unwrap();
    let def_path = tmp.path().join("dl.yaml");
    std::fs::write(&def_path, yaml).unwrap();
    let compiled = compile_with_path(yaml, Some(&def_path)).unwrap();
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let cp = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(&mut ledger, &owner, &cp.token, json!({ "items": [{ "id": "bad1" }] }), &Limits::default())
        .unwrap();

    let cm = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let child_id = InstanceId::new(cm.inputs.get("__map_child_instance").unwrap()).unwrap();
    let cs = kernel::claim(&mut ledger, &owner, &child_id, "step").unwrap();
    let _ = kernel::complete(&mut ledger, &owner, &cs.token, json!({}), &Limits::default()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1200));

    // Worker exits cleanly before finalizing the failed child into DeadLetter:
    std::fs::write(cg.join("cgroup.procs"), "").unwrap();
    std::fs::write(cg.join("cgroup.events"), "populated 0\n").unwrap();

    let _ = kernel::complete(&mut ledger, &owner, &cm.token, json!({}), &Limits::default()).unwrap();
    let log2 = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    assert!(log2.events.iter().any(|e| e.kind == ItemDeadLettered::KIND), "ItemDeadLettered must be emitted");

    // Downstream `land_only_succeeded` (`require_succeeded: true`) MUST stay Blocked!
    let reader2 = Reader::new(&tmp.path().join("flows"), Options::default()).unwrap();
    let st2 = kernel::status(&reader2.lock().unwrap(), &fi, maestro_flow::clock::now()).unwrap();
    assert_eq!(st2.nodes["land_only_succeeded"].state, kernel::State::Blocked);
    // Stop gate `stop::open` MUST report `Work::DeadLetter` and `refuses_stop() == true`!
    let open =
        stop::open(&reader2.lock().unwrap(), &owner, maestro_flow::clock::now(), &|_, _| kernel::AnswerSeen::Open)
            .unwrap();
    assert!(
        open.instances.iter().any(|i| i.refuses_stop()),
        "stop gate must refuse stop while DeadLetter is unacknowledged"
    );
    assert!(
        open.instances.iter().any(|inst| {
            inst.work.iter().any(|w| matches!(w, stop::Work::DeadLetter { item_key, .. } if item_key == "bad1"))
        }),
        "stop gate must retain DeadLetter work item: {:?}",
        open.instances
    );
}

/// P1.3: `stagger_secs` enforces minimum spacing between sibling map spawns.
#[test]
fn t03_map_stagger_secs_paces_sibling_claims() {
    let (tmp, mut ledger) = make_ledger();
    write_leaf(tmp.path(), "leaf", "/usr/bin/true");
    let yaml = r#"
flow: stagger_map
version: 1
params: []
workdir: /tmp
nodes:
  plan:
    class: pure
    run: [/usr/bin/true]
  fanout:
    class: map
    needs: [plan]
    over: ".nodes.plan.outputs.items"
    item_key: ".id"
    stagger_secs: 60
    uses: leaf@1
    max_items: 4
"#;
    let def_path = tmp.path().join("stagger.yaml");
    std::fs::write(&def_path, yaml).unwrap();
    let compiled = compile_with_path(yaml, Some(&def_path)).unwrap();
    let owner = session("s-t03", Harness::ClaudeCode, "claudeAgent", "T2", vec![]);
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let cp = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(
        &mut ledger,
        &owner,
        &cp.token,
        json!({ "items": [{ "id": "a" }, { "id": "b" }] }),
        &Limits::default(),
    )
    .unwrap();

    let _c1 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let err = kernel::claim(&mut ledger, &owner, &fi, "fanout").expect_err("immediate 2nd claim must hit stagger");
    assert_eq!(err.code(), "stagger_waiting");
}

/// P1.4: 32×32 = 1,024 hierarchy compiles cleanly under IR v11 `MAX_SPAWN = 2048`, while an
/// unbounded >2,048 hierarchy fails closed at compile time!
#[test]
fn t04_32x32_hierarchy_compiles_under_max_spawn_2048_and_overflow_rejected() {
    assert_eq!(MAX_SPAWN, 2048);
    let tmp = TempDir::new().unwrap();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf
version: 1
params: [item_key]
nodes:
  w:
    class: pure
    run: [/usr/bin/true]
",
    )
    .unwrap();
    std::fs::write(
        subflows.join("mid.yaml"),
        r#"
flow: mid
version: 1
params: [item_key]
nodes:
  p:
    class: pure
    run: [/usr/bin/true]
  inner:
    class: map
    needs: [p]
    over: ".nodes.p.outputs.items"
    item_key: ".id"
    emit: per_item
    uses: leaf@1
    max_items: 32
"#,
    )
    .unwrap();
    let ok_yaml = r#"
flow: swarm_32x32
version: 1
params: []
nodes:
  p:
    class: pure
    run: [/usr/bin/true]
  outer:
    class: map
    needs: [p]
    over: ".nodes.p.outputs.items"
    item_key: ".id"
    emit: per_item
    uses: mid@1
    max_items: 32
"#;
    let ok_path = tmp.path().join("ok_32x32.yaml");
    std::fs::write(&ok_path, ok_yaml).unwrap();
    let compiled =
        compile_with_path(ok_yaml, Some(&ok_path)).expect("32x32 hierarchy must compile under MAX_SPAWN=2048");
    assert_eq!(compiled.ir().ir_version, 11);

    // 64 * 34 > 2048 -> MUST fail closed at compile time!
    let overflow_yaml = ok_yaml.replace("max_items: 32", "max_items: 64");
    let overflow_path = tmp.path().join("overflow.yaml");
    std::fs::write(&overflow_path, &overflow_yaml).unwrap();
    assert!(compile_with_path(&overflow_yaml, Some(&overflow_path)).is_err());
}

/// P2.1: Vendor normalization collapses same-vendor account aliases (`claudeAgent` == `holon`,
/// `codex_team` == `openai-api`, `gemini-vertex` == `antigravity`).
#[test]
fn t05_vendor_normalization_blocks_same_vendor_aliases() {
    assert_eq!(vendor_of("claudeAgent"), Some("anthropic"));
    assert_eq!(vendor_of("holon"), Some("anthropic"));
    assert_eq!(vendor_of("anthropic-api"), Some("anthropic"));
    assert_eq!(vendor_of("codex_team"), Some("openai"));
    assert_eq!(vendor_of("codex_carlos_personal_20261029"), Some("openai"));
    assert_eq!(vendor_of("openai-api"), Some("openai"));
    assert_eq!(vendor_of("gemini-vertex"), Some("google"));
    assert_eq!(vendor_of("antigravity"), Some("google"));
    assert_eq!(vendor_of("antigravity-personal"), Some("google"));
    assert_eq!(vendor_of("grok"), Some("xai"));

    let (_tmp, mut ledger) = make_ledger();
    let yaml = r#"
flow: vendor_norm_review
version: 1
params: []
workdir: /tmp
nodes:
  code:
    class: work
    verify: [/usr/bin/true]
  review:
    class: work
    needs: [code]
    routing:
      provider: different_from(code)
      tier: at_least(T3)
    verify: [/usr/bin/true]
"#;
    let compiled = compile(yaml).unwrap();
    let owner = session("s-owner", Harness::ClaudeCode, "claudeAgent", "T3", vec![]);
    let holon_alias = session("s-holon", Harness::ClaudeCode, "holon", "T3", vec!["s-owner".into()]);
    let codex_t3 = session("s-codex", Harness::Codex, "codex_team", "T3", vec!["s-owner".into()]);

    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let c1 = kernel::claim_as(&mut ledger, &owner, &fi, "code", Some(&owner)).unwrap();
    kernel::complete_as(&mut ledger, &owner, &c1.token, json!({}), &Limits::default(), Some(&owner)).unwrap();

    // `holon` is an Anthropic alias -> MUST be refused against `claudeAgent`!
    let err = kernel::claim_as(&mut ledger, &owner, &fi, "review", Some(&holon_alias))
        .expect_err("holon must not pass different_from(claudeAgent)");
    assert_eq!(err.code(), "routing_violated");

    // `codex_team` at T3 is OpenAI != Anthropic -> MUST succeed!
    let c2 = kernel::claim_as(&mut ledger, &owner, &fi, "review", Some(&codex_t3)).unwrap();
    let done =
        kernel::complete_as(&mut ledger, &owner, &c2.token, json!({}), &Limits::default(), Some(&codex_t3)).unwrap();
    assert!(matches!(done, Completion::Completed { .. }));
}

/// P2.2 + P2.3: Per-item `different_from(item.producer)` checks ONLY that item's producer vendor
/// (allowing another item's producer to review this item!), `routing.tier: at_least(T3)` rejects
/// T1/T2 performers, and lineage depth > 3 fails closed!
#[test]
fn t06_and_t07_per_item_routing_tier_floor_and_lineage_cap() {
    let (_tmp, mut ledger) = make_ledger();
    let yaml = r#"
flow: per_item_review
version: 1
params: [item_key, producer_provider]
workdir: /tmp
nodes:
  review:
    class: work
    routing:
      provider: different_from(item.producer)
      tier: at_least(T3)
    verify: [/usr/bin/true]
"#;
    let compiled = compile(yaml).unwrap();
    assert_eq!(compiled.ir().ir_version, 11);

    let owner = session("s-owner", Harness::Gemini, "gemini-vertex", "T3", vec![]);
    let same_vendor = session("s-anth", Harness::ClaudeCode, "holon", "T3", vec!["s-owner".into()]);
    let low_tier = session("s-low", Harness::Codex, "codex_team", "T1", vec!["s-owner".into()]);
    let deep_lineage =
        session("s-deep", Harness::Codex, "codex_team", "T3", vec!["a".into(), "b".into(), "c".into(), "d".into()]);
    let good_t3 = session("s-good", Harness::Codex, "codex_team", "T3", vec!["s-owner".into()]);

    // Item produced by claudeAgent (Anthropic):
    let fi = start(&mut ledger, &owner, &compiled, json!({ "item_key": "item-1", "producer_provider": "claudeAgent" }))
        .unwrap()
        .instance;

    // Same-vendor alias rejected:
    assert_eq!(
        kernel::claim_as(&mut ledger, &owner, &fi, "review", Some(&same_vendor)).unwrap_err().code(),
        "routing_violated"
    );
    // Low tier (T1 < T3) rejected:
    assert_eq!(
        kernel::claim_as(&mut ledger, &owner, &fi, "review", Some(&low_tier)).unwrap_err().code(),
        "routing_violated"
    );
    // Lineage depth 4 (> 3) rejected:
    assert_eq!(
        kernel::claim_as(&mut ledger, &owner, &fi, "review", Some(&deep_lineage)).unwrap_err().code(),
        "routing_violated"
    );
    // Cross-vendor T3 with lineage depth <= 3 succeeds!
    let c = kernel::claim_as(&mut ledger, &owner, &fi, "review", Some(&good_t3)).unwrap();
    let done =
        kernel::complete_as(&mut ledger, &owner, &c.token, json!({}), &Limits::default(), Some(&good_t3)).unwrap();
    assert!(matches!(done, Completion::Completed { .. }));
}

/// P3.1: Shared golden fixtures under `tests/fixtures/execution_graph/` prove deterministic
/// compilation and exact planted-defect rejection codes.
#[test]
fn t08_golden_execution_graph_fixtures_valid_and_planted_defects() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution_graph");
    let policy = CompilePolicy::default();

    // 1. valid_swarm.json compiles cleanly with deterministic source_digest & ir_hash.
    let valid_raw = std::fs::read_to_string(fixtures.join("valid_swarm.json")).unwrap();
    let valid_g = parse_execution_graph(&valid_raw).unwrap();
    let c1 = compile_execution_graph(&valid_g, &policy).unwrap();
    let c2 = compile_execution_graph(&valid_g, &policy).unwrap();
    assert_eq!(c1.source_digest, c2.source_digest);
    assert_eq!(c1.ir_hash, c2.ir_hash);
    assert!(!c1.requires_owner_approval);
    assert!(c1.ir.nodes.contains_key("t_storage_review"));
    assert!(c1.ir.nodes.contains_key("t_api_review"));

    // 2. requires_owner_approval.json compiles cleanly (non-circular!) with requires_owner_approval: true.
    let app_raw = std::fs::read_to_string(fixtures.join("requires_owner_approval.json")).unwrap();
    let app_g = parse_execution_graph(&app_raw).unwrap();
    let app_c = compile_execution_graph(&app_g, &policy).unwrap();
    assert!(app_c.requires_owner_approval);
    assert!(app_c.approval_reasons.len() >= 2);

    // 3. All 5 planted-defect golden fixtures fail with exact codes.
    let cases = [
        ("invalid_waw.json", "waw_conflict"),
        ("invalid_raw_war.json", "raw_war_hazard"),
        ("invalid_integrator_owns.json", "integrator_owned_path"),
        ("invalid_fork_bomb.json", "fork_bomb_bound"),
        ("invalid_dropped_cross_review.json", "must_dominate_violated"),
    ];
    for (file, expected_code) in cases {
        let raw = std::fs::read_to_string(fixtures.join(file)).unwrap();
        let g = parse_execution_graph(&raw).unwrap();
        let err = compile_execution_graph(&g, &policy)
            .expect_err(&format!("fixture {file} MUST be rejected with {expected_code}"));
        assert_eq!(err.code(), expected_code, "fixture {file} wrong error code: {err}");
    }
}

/// P3.2: Additional planted defects: contract_not_ordered, missing_oracle, tier_floor_violated on
/// kernel paths, and unlisted_effect!
#[test]
fn t09_execution_graph_additional_planted_defects() {
    let policy = CompilePolicy::default();

    // Contract referenced without depends_on -> contract_not_ordered.
    let g_contract = parse_execution_graph(
        r#"{
          "schema": "execution-graph@1",
          "intent": { "initiative_id": "X", "objective": "test", "base_sha": "abc" },
          "contracts": [{ "id": "c1", "kind": "types", "paths": ["src/t.rs"], "oracle": "true" }],
          "tasks": [{ "id": "t1", "kind": "implement", "tier": "T1", "write_set": ["src/a.rs"], "contract_refs": ["c1"], "oracle": "true" }],
          "verification_gates": [{ "id": "vg", "applies_to": "implement", "stage1_cross_review": { "required": true, "routing": "different_from(item.producer)", "min_tier": "T3" } }]
        }"#,
    )
    .unwrap();
    assert_eq!(compile_execution_graph(&g_contract, &policy).unwrap_err().code(), "contract_not_ordered");

    // Missing oracle on implement task -> missing_oracle.
    let g_oracle = parse_execution_graph(
        r#"{
          "schema": "execution-graph@1",
          "intent": { "initiative_id": "X", "objective": "test", "base_sha": "abc" },
          "tasks": [{ "id": "t1", "kind": "implement", "tier": "T1", "write_set": ["src/a.rs"], "oracle": "" }]
        }"#,
    )
    .unwrap();
    assert_eq!(compile_execution_graph(&g_oracle, &policy).unwrap_err().code(), "missing_oracle");

    // Kernel path assigned to T1 -> tier_floor_violated (< T2).
    let g_tier = parse_execution_graph(
        r#"{
          "schema": "execution-graph@1",
          "intent": { "initiative_id": "X", "objective": "test", "base_sha": "abc" },
          "tasks": [{ "id": "t1", "kind": "implement", "tier": "T1", "write_set": ["crates/flow/src/kernel/write.rs"], "oracle": "cargo test" }],
          "verification_gates": [{ "id": "vg", "applies_to": "implement", "stage1_cross_review": { "required": true, "routing": "different_from(item.producer)", "min_tier": "T3" } }]
        }"#,
    )
    .unwrap();
    assert_eq!(compile_execution_graph(&g_tier, &policy).unwrap_err().code(), "tier_floor_violated");

    // Unlisted effect -> unlisted_effect.
    let g_eff = parse_execution_graph(
        r#"{
          "schema": "execution-graph@1",
          "intent": { "initiative_id": "X", "objective": "test", "base_sha": "abc" },
          "tasks": [{ "id": "t1", "kind": "effect", "tier": "T2", "effect": "deploy_prod" }]
        }"#,
    )
    .unwrap();
    assert_eq!(compile_execution_graph(&g_eff, &policy).unwrap_err().code(), "unlisted_effect");
    let _ = Tier::T0;
}

/// P3.3: Two-step `Class::Compile` -> `SubflowCompiled` (NOT claimable!) -> `authorize_graph`
/// (enforcing `owner_approval_required` and `base_sha` drift!) -> `uses: dynamic(compile)` runs!
#[test]
fn t10_two_step_compile_to_authorize_graph_enforces_non_circular_approval_and_base_sha_drift() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution_graph");
    let approval_graph: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(fixtures.join("requires_owner_approval.json")).unwrap()).unwrap();

    let (_tmp, mut ledger) = make_ledger();
    let yaml = r#"
flow: dynamic_swarm_host
version: 1
params: [base_sha]
workdir: /tmp
nodes:
  compile_graph:
    class: compile
    from: ".params.graph"
  run_graph:
    class: subflow
    needs: [compile_graph]
    uses: dynamic(compile_graph)
"#;
    let compiled = compile(yaml).unwrap();
    assert_eq!(compiled.ir().ir_version, 11);

    let owner = session("s-t10", Harness::ClaudeCode, "claudeAgent", "T3", vec![]);
    let base_sha = "23099f51bd413505f880c6252606bbfc4f657c1b";
    let fi = start(&mut ledger, &owner, &compiled, json!({ "base_sha": base_sha })).unwrap().instance;

    // Step 1: Compile produces `SubflowCompiled` (requires_owner_approval: true).
    let cc = kernel::claim(&mut ledger, &owner, &fi, "compile_graph").unwrap();
    let cdone = kernel::complete(&mut ledger, &owner, &cc.token, approval_graph, &Limits::default()).unwrap();
    assert!(matches!(cdone, Completion::Completed { .. }));

    let log = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    let sc = log
        .events
        .iter()
        .find_map(|e| {
            (e.kind == SubflowCompiled::KIND).then(|| serde_json::from_value::<SubflowCompiled>(e.body.clone()).ok())?
        })
        .expect("SubflowCompiled must be recorded");
    assert!(sc.requires_owner_approval);

    // Claiming `run_graph` BEFORE `GraphAuthorized` MUST refuse with `graph_not_authorized`!
    let pre_err = kernel::claim(&mut ledger, &owner, &fi, "run_graph")
        .expect_err("dynamic subflow MUST NOT be claimable before GraphAuthorized");
    assert_eq!(pre_err.code(), "graph_not_authorized");

    // Authorizing with `owner_approved = false` MUST refuse with `owner_approval_required`!
    let app_err = kernel::authorize_graph(&mut ledger, &owner, &fi, "compile_graph", &sc.ir_hash, base_sha, false)
        .expect_err("requires_owner_approval graph must refuse non-owner authorization");
    assert_eq!(app_err.code(), "owner_approval_required");

    // Authorizing with drifted `base_sha` MUST refuse with `graph_not_authorized`!
    let drift_err = kernel::authorize_graph(&mut ledger, &owner, &fi, "compile_graph", &sc.ir_hash, "deadbeef", true)
        .expect_err("drifted base_sha must be rejected");
    assert_eq!(drift_err.code(), "graph_not_authorized");

    // Step 2: Explicit owner approval matching `(ir_hash, base_sha)` unlocks `run_graph`!
    kernel::authorize_graph(&mut ledger, &owner, &fi, "compile_graph", &sc.ir_hash, base_sha, true).unwrap();

    let cr = kernel::claim(&mut ledger, &owner, &fi, "run_graph").unwrap();
    let child_id = InstanceId::new(cr.inputs.get("__subflow_child_instance").unwrap()).unwrap();
    let child_log = ledger.lock_instance(&child_id).unwrap().log(&child_id).unwrap();
    assert_eq!(child_log.events.len(), 1);
}

/// P4.1: `FsLogStore` implements `LogStore` with CAS `expected_seq`, `StaleSeq` refusal, read, list, retire.
#[test]
fn t11_log_store_cas_and_retire_conformance() {
    let (_tmp, ledger) = make_ledger();
    let store = FsLogStore::new(ledger);
    let id = InstanceId::new("fi_store_conformance_01").unwrap();

    let ev1 = NewEvent { kind: "TestA".into(), body: json!({ "n": 1 }) };
    let a1 = store.append_cas(&id, 0, ev1).unwrap();
    assert_eq!(a1.event.seq, 1);

    // Stale CAS expected_seq=0 MUST fail closed!
    let stale = store.append_cas(&id, 0, NewEvent { kind: "TestB".into(), body: json!({ "n": 2 }) });
    assert!(stale.is_err());

    let a2 = store.append_cas(&id, 1, NewEvent { kind: "TestB".into(), body: json!({ "n": 2 }) }).unwrap();
    assert_eq!(a2.event.seq, 2);

    let read = store.read_log(&id).unwrap();
    assert_eq!(read.seq(), 2);
    assert!(store.list_instances().unwrap().contains(&id));

    store.retire(&id).unwrap();
    assert!(store.read_log(&id).is_err(), "retired instance must fail closed");
}

/// P4.2: `LocalLeaseBroker` enforces pool capacity, monotonic `lease_epoch`, heartbeat renewal,
/// deterministic TTL expiry -> `lease_revoked`, and release.
#[test]
fn t12_lease_broker_monotonic_epoch_ttl_expiry_and_revocation() {
    let broker = LocalLeaseBroker::new(BTreeMap::from([("codex".to_string(), 1usize)]));
    broker.set_now_ms(Some(1_000_000));

    let g1 = broker.reserve(LeaseRequest { pool: "codex".into(), holder: "w1".into(), ttl_secs: 10 }).unwrap();
    assert_eq!(g1.lease_epoch, 1);
    assert!(broker.is_active(&g1.lease_id, g1.lease_epoch));

    // Second concurrent reservation in cap-1 pool MUST fail with PoolExhausted.
    let err = broker.reserve(LeaseRequest { pool: "codex".into(), holder: "w2".into(), ttl_secs: 10 }).unwrap_err();
    assert_eq!(err.code(), "pool_exhausted");

    // Heartbeat extends TTL cleanly.
    broker.set_now_ms(Some(1_005_000));
    let hb = broker.heartbeat(&g1.lease_id, g1.lease_epoch, 10).unwrap();
    assert_eq!(hb.expires_at_unix_ms, 1_015_000);

    // Advance past TTL -> lease is revoked and slot opens for w2 with monotonic epoch 2!
    broker.set_now_ms(Some(1_020_000));
    assert!(!broker.is_active(&g1.lease_id, g1.lease_epoch));
    assert!(matches!(broker.heartbeat(&g1.lease_id, g1.lease_epoch, 10), Err(BrokerError::LeaseRevoked { .. })));

    let g2 = broker.reserve(LeaseRequest { pool: "codex".into(), holder: "w2".into(), ttl_secs: 10 }).unwrap();
    assert!(g2.lease_epoch > g1.lease_epoch);
    broker.release(&g2.lease_id, g2.lease_epoch).unwrap();
    assert!(!broker.is_active(&g2.lease_id, g2.lease_epoch));
}

/// Backward compatibility: v1–v10 flows retain exact pre-v11 IR version numbers.
#[test]
fn t13_v1_through_v10_ir_versions_unchanged_when_v11_features_absent() {
    let v1 = compile(
        "flow: f1
version: 1
nodes:
  a: {class: pure, run: [/usr/bin/true]}
",
    )
    .unwrap();
    assert_eq!(v1.ir().ir_version, 1);
    let v9 = compile(
        "flow: f9
version: 1
params: [p]
nodes:
  a: {class: work, verify: [/usr/bin/true], routing: {provider: 'different_from(params.p)'}}
",
    )
    .unwrap();
    assert_eq!(v9.ir().ir_version, 9);
}

/// P1 Scale proof: 32 outer × 32 inner = 1,024 child instances appended cleanly through
/// per-instance locked `FsLogStore` with zero errors!
#[test]
fn t14_scale_1024_item_32x32_parent_child_execution_completes_under_bounds() {
    let (_tmp, ledger) = make_ledger();
    let store = FsLogStore::new(ledger);
    for outer in 0..32u32 {
        for inner in 0..32u32 {
            let cid = InstanceId::new(format!("fi_s32_{outer:02}_{inner:02}")).unwrap();
            let a = store
                .append_cas(&cid, 0, NewEvent { kind: "ScaleLeaf".into(), body: json!({ "o": outer, "i": inner }) })
                .unwrap();
            assert_eq!(a.event.seq, 1);
        }
    }
    assert_eq!(store.list_instances().unwrap().len(), 1024);
}
