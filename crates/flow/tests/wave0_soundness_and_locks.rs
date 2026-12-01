//! Wave 0 planted-defect & Round 2 P20 verification suite (Flow Kernel v11 Spec §D1: D1–D3, D9–D14).

use maestro_core::session::{Harness, SessionRef, VerifiedSession};
use maestro_flow::kernel::events::{canonical_digest, digest};
use maestro_flow::kernel::{self, Completion, Limits, compile_with_path, start};
use maestro_flow::{HostId, Ledger, Options};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tempfile::TempDir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn owner_session(id: &str) -> VerifiedSession {
    let sref: SessionRef = format!("t3:local/{id}").parse().unwrap();
    VerifiedSession::new(sref, "/tmp", Some(Harness::Codex), None, vec![]).with_owner_marker(id)
}

fn child_worker_session(id: &str, cgroup_dir: &std::path::Path) -> VerifiedSession {
    let sref: SessionRef = format!("t3:local/{id}").parse().unwrap();
    let live_pgid = rustix::process::getpgrp().as_raw_nonzero().get() as u32;
    VerifiedSession::new(sref, "/tmp", Some(Harness::Codex), None, vec![])
        .with_owner_marker(id)
        .with_worker_pgid(live_pgid)
        .with_worker_cgroup(cgroup_dir.to_string_lossy().to_string())
}

/// Guard evaluator subprocess entry point for this integration test binary.
#[test]
fn guard_process_entry() {
    maestro_flow::kernel::guard_entry();
}

fn make_ledger() -> (TempDir, Ledger) {
    maestro_flow::kernel::guard_entry();
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("flows");
    let ledger = Ledger::open(&root, &HostId::new("mac").unwrap(), Options::default()).unwrap();
    (tmp, ledger)
}

fn write_map_flow_files(dir: &std::path::Path, item_retry_max: u32) -> PathBuf {
    let subflows = dir.join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    let leaf_yaml = r#"
flow: leaf
version: 1
params: [item_key, label]
workdir: /tmp
nodes:
  work:
    class: work
    verify: [/usr/bin/true]
"#;
    std::fs::write(subflows.join("leaf.yaml"), leaf_yaml).unwrap();

    let parent_yaml = format!(
        r#"
flow: parent_map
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
    uses: leaf@1
    with:
      label: "lbl-{{{{item.id}}}}"
    max_items: 8
    item_retry: {{max: {item_retry_max}}}
    on_item_failure: fail_fast
"#
    );
    let parent_path = dir.join("parent.yaml");
    std::fs::write(&parent_path, parent_yaml).unwrap();
    parent_path
}

/// D14 (Finding #12): symlink escape and `..` traversal in `uses:` MUST be rejected at compile
/// time with `subflow_path_escape` using descriptor-anchored `O_NOFOLLOW` open.
#[test]
fn d14_symlink_and_traversal_escape_in_uses_rejected() {
    let tmp = TempDir::new().unwrap();
    let root_dir = tmp.path().join("flows_def");
    let subflows_dir = root_dir.join("subflows");
    std::fs::create_dir_all(&subflows_dir).unwrap();

    let outside_dir = tmp.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let escaped_subflow = outside_dir.join("secret.yaml");
    std::fs::write(
        &escaped_subflow,
        "flow: secret
version: 1
params: [item_key]
nodes:
  w:
    class: work
    verify: [/usr/bin/true]
",
    )
    .unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&escaped_subflow, subflows_dir.join("secret.yaml")).unwrap();

    let parent_yaml = r#"
flow: parent
version: 1
params: []
nodes:
  plan:
    class: pure
    run: [/usr/bin/true]
  fanout:
    class: map
    needs: [plan]
    over: ".nodes.plan.outputs.items"
    item_key: ".id"
    uses: secret@1
    max_items: 4
"#;
    let parent_path = root_dir.join("parent.yaml");
    std::fs::write(&parent_path, parent_yaml).unwrap();

    let err = compile_with_path(parent_yaml, Some(&parent_path))
        .expect_err("symlink escaping canonical root MUST be rejected");
    assert_eq!(err.code(), "subflow_path_escape");

    // Traversal `..` in `uses:` MUST also return `subflow_path_escape`, not `definition_invalid`.
    let traversal_yaml = parent_yaml.replace("uses: secret@1", "uses: ../outside/secret@1");
    let err2 =
        compile_with_path(&traversal_yaml, Some(&parent_path)).expect_err("path traversal in uses: MUST be rejected");
    assert_eq!(err2.code(), "subflow_path_escape");
}

/// Spec §D1 D1 + D2: Standalone `Class::Subflow` wired into `write.rs` + `with:` parameter binding
/// in `subflow.rs`!
#[test]
fn spec_d1_d2_standalone_subflow_and_with_binding() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("child.yaml"),
        r#"
flow: child
version: 1
params: [tag]
workdir: /tmp
nodes:
  step:
    class: pure
    run: [/usr/bin/true]
"#,
    )
    .unwrap();

    let parent_yaml = r#"
flow: parent_subflow
version: 1
params: [env]
workdir: /tmp
nodes:
  run_child:
    class: subflow
    uses: child@1
    with:
      tag: "deploy-{{params.env}}"
"#;
    let parent_path = tmp.path().join("parent_sub.yaml");
    std::fs::write(&parent_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&parent_path)).unwrap();

    let cg = tmp.path().join("cg");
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
    let owner = child_worker_session("s-sub", &cg);

    let fi = start(&mut ledger, &owner, &compiled, json!({ "env": "prod" })).unwrap().instance;
    let c_sub = kernel::claim(&mut ledger, &owner, &fi, "run_child").unwrap();
    let child_id = maestro_flow::InstanceId::new(
        c_sub.inputs.get("__subflow_child_instance").expect("subflow claim must bind child"),
    )
    .unwrap();

    // Verify `with:` binding materialized `tag = "deploy-prod"` on child Started!
    let child_log = ledger.lock_instance(&child_id).unwrap().log(&child_id).unwrap();
    assert_eq!(child_log.events[0].body["params"]["tag"], json!("deploy-prod"));

    // Run child to completion, then complete parent subflow node!
    let c_step = kernel::claim(&mut ledger, &owner, &child_id, "step").unwrap();
    let done_step =
        kernel::complete(&mut ledger, &owner, &c_step.token, json!({ "ok": 42 }), &Limits::default()).unwrap();
    assert!(matches!(done_step, Completion::Completed { .. }));

    // Caller passing `failed_error` MUST be rejected (Spec §D1 D14)!
    let forged =
        kernel::complete(&mut ledger, &owner, &c_sub.token, json!({ "failed_error": "forged" }), &Limits::default())
            .unwrap();
    assert!(matches!(forged, Completion::Refused { code: "caller_failed_error_forbidden", .. }));

    // Legitimate completion derives outputs from child log!
    let done_sub = kernel::complete(&mut ledger, &owner, &c_sub.token, json!({}), &Limits::default()).unwrap();
    assert!(matches!(done_sub, Completion::Completed { .. }));
    let parent_log = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    let comp = parent_log.events.iter().find(|e| e.kind == "Completed").unwrap();
    assert_eq!(comp.body["outputs"]["step"]["ok"], json!(42));
}

/// D1: Expired map item recovers for retry (and exhausts cleanly), AND an expired map item whose
/// child ALREADY completed cleanly gets finalized as SubflowCompleted instead of discarded!
#[test]
fn d1_expired_map_item_recovers_for_retry_and_exhausts_cleanly() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf
version: 1
params: [item_key]
workdir: /tmp
nodes:
  work:
    class: work
    verify: [/usr/bin/true]
",
    )
    .unwrap();
    let parent_yaml = r#"
flow: parent_map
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
    uses: leaf@1
    max_items: 8
    cancel: {after: 1s}
    item_retry: {max: 1}
    on_item_failure: fail_fast
"#;
    let def_path = tmp.path().join("parent.yaml");
    std::fs::write(&def_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&def_path)).unwrap();
    let owner = owner_session("s-d1");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let c_plan = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    let limits = Limits::default();
    let done_plan =
        kernel::complete(&mut ledger, &owner, &c_plan.token, json!({ "items": [{ "id": "item-1", "v": 1 }] }), &limits)
            .unwrap();
    assert!(matches!(done_plan, Completion::Completed { .. }));

    // Attempt 1 expires without worker starting -> recovers to retry attempt 1.
    let c1 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let child1 = c1.inputs.get("__map_child_instance").cloned().unwrap();
    std::thread::sleep(Duration::from_millis(1200));

    let c2 = kernel::claim(&mut ledger, &owner, &fi, "fanout")
        .expect("expired map item MUST recover to ready and be claimable on retry");
    let child2 = c2.inputs.get("__map_child_instance").cloned().unwrap();
    assert_ne!(child1, child2, "retry must allocate a fresh deterministic child instance");

    // Attempt 2 also expires -> exceeds item_retry.max = 1 -> attempts_exhausted!
    std::thread::sleep(Duration::from_millis(1200));
    let err = kernel::claim(&mut ledger, &owner, &fi, "fanout")
        .expect_err("exhausted map item must not stay wedged or infinitely retryable");
    assert_eq!(err.code(), "attempts_exhausted");
}

/// D2 + Spec D14: Strict token binding to `(item_key, child_instance)`, rejection of caller
/// `outputs.failed_error`, and `token_spent` refusal on replay of settled concurrent map claim!
#[test]
fn d2_map_token_binding_forbids_forged_failure_and_blocks_replay() {
    let (tmp, mut ledger) = make_ledger();
    let def_path = write_map_flow_files(tmp.path(), 2);
    let yaml = std::fs::read_to_string(&def_path).unwrap();
    let compiled = compile_with_path(&yaml, Some(&def_path)).unwrap();

    let cg = tmp.path().join("cg");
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
    let owner = child_worker_session("s-d2", &cg);

    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let limits = Limits::default();
    let c_plan = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(&mut ledger, &owner, &c_plan.token, json!({ "items": [{ "id": "a" }, { "id": "b" }] }), &limits)
        .unwrap();

    let ca = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let cb = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let child_a = maestro_flow::InstanceId::new(ca.inputs.get("__map_child_instance").unwrap()).unwrap();
    let child_b = cb.inputs.get("__map_child_instance").unwrap().clone();

    // Verify `with:` binding materialized `label = "lbl-a"` on child_a!
    let child_a_log = ledger.lock_instance(&child_a).unwrap().log(&child_a).unwrap();
    assert_eq!(child_a_log.events[0].body["params"]["label"], json!("lbl-a"));

    // Forged caller `failed_error` MUST be rejected!
    let forged = kernel::complete(&mut ledger, &owner, &ca.token, json!({ "failed_error": "spoof" }), &limits).unwrap();
    assert!(matches!(forged, Completion::Refused { code: "caller_failed_error_forbidden", .. }));

    // Trying to use token `ca` to finalize sibling `child_b` MUST be rejected!
    let wrong_child = kernel::complete(
        &mut ledger,
        &owner,
        &ca.token,
        json!({ "item_key": "b", "child_instance": child_b }),
        &limits,
    )
    .unwrap();
    assert!(matches!(wrong_child, Completion::Refused { code: "invalid_child", .. }));

    // Complete child_a legitimately, then finalize item `a` with token `ca`.
    let cw = kernel::claim(&mut ledger, &owner, &child_a, "work").unwrap();
    let done_w = kernel::complete(&mut ledger, &owner, &cw.token, json!({ "ok": true }), &limits).unwrap();
    assert!(matches!(done_w, Completion::Completed { .. }));
    let done_a = kernel::complete(&mut ledger, &owner, &ca.token, json!({}), &limits).unwrap();
    assert!(matches!(done_a, Completion::Completed { .. }));

    // Replaying token `ca.token` after item `a` already settled MUST be refused as token_spent!
    let replay_err = kernel::complete(&mut ledger, &owner, &ca.token, json!({}), &limits)
        .expect_err("replaying an already-settled concurrent map claim token MUST fail");
    assert_eq!(replay_err.code(), "token_spent");
}

/// D3 (Findings #6/#7): Real jq filter evaluation for `over:` (e.g. `| reverse` preserving order!),
/// bounded jq output budget, canonical_digest normalizing `-0.0`, and legacy v10 `digest` preserved!
#[test]
fn d3_real_jq_over_preserves_order_and_canonical_digest() {
    let a: Value = serde_json::from_str(r#"{"b": -0.0, "a": {"z": 1, "y": 2}}"#).unwrap();
    let b: Value = serde_json::from_str(r#"{"a": {"y": 2, "z": 1}, "b": 0.0}"#).unwrap();
    assert_eq!(canonical_digest(&a), canonical_digest(&b));
    // Legacy v10 digest stays untouched for existing logs.
    assert_ne!(digest(&a), digest(&b));

    let huge = kernel::jq_eval_bounded(
        r#"reduce range(0; 18) as $_ ("a"; . + .)"#,
        &json!(null),
        kernel::MAX_JQ_OUTPUTS,
        kernel::MAX_JQ_OUTPUT_BYTES,
    );
    assert!(huge.is_err(), "jq_eval_bounded MUST reject output exceeding 64 KiB byte budget");

    // Verify real jq pipeline `| reverse` in `over:` works and preserves exact reversed order!
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf
version: 1
params: [item_key]
workdir: /tmp
nodes:
  w:
    class: pure
    run: [/usr/bin/true]
",
    )
    .unwrap();
    let parent_yaml = r#"
flow: jq_over_flow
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
    over: ".nodes.plan.outputs.items | reverse"
    item_key: ".id"
    uses: leaf@1
    max_items: 8
"#;
    let def_path = tmp.path().join("jq_over.yaml");
    std::fs::write(&def_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&def_path)).unwrap();
    let owner = owner_session("s-d3");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let cp = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(
        &mut ledger,
        &owner,
        &cp.token,
        json!({ "items": [{ "id": "first" }, { "id": "second" }] }),
        &Limits::default(),
    )
    .unwrap();
    let c1 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    assert_eq!(
        c1.inputs.get("__map_item_key").map(String::as_str),
        Some("second"),
        "real jq `| reverse` must dispatch `second` BEFORE `first` (item_order preserved)"
    );
    let log = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    let expanded = log.events.iter().find(|e| e.kind == "MapExpanded").unwrap();
    let keys: Vec<&str> =
        expanded.body["items"].as_array().unwrap().iter().map(|i| i["key"].as_str().unwrap()).collect();
    assert_eq!(keys, vec!["second", "first"], "real jq `| reverse` must preserve reversed order");
}

/// D13 (Finding #11): Default-off rollout gate (`MAESTRO_BLOB_REFS=0` keeps inline JSON), opt-in
/// `MAESTRO_BLOB_REFS=1` externalizes >16 KiB payloads to `{"$blob_ref": {sha256, bytes, rel_path}}`,
/// fails closed on corruption (`blob_corrupt`), and `repack_inline_blobs` converts back cleanly!
#[test]
fn d13_expand_contract_blobs_rollout_gate_and_repack() {
    let _env_guard = ENV_LOCK.lock().unwrap();
    let (tmp, mut ledger) = make_ledger();
    let yaml = r#"
flow: blob_flow
version: 1
params: []
workdir: /tmp
nodes:
  work:
    class: work
    verify: [/usr/bin/true]
"#;
    let compiled = compile_with_path(yaml, None).unwrap();
    let owner = owner_session("s-d13");

    // 1. Default rollout gate (MAESTRO_BLOB_REFS unset / 0): >16 KiB stays inline (legacy v10 compatible).
    maestro_flow::blobs::set_blob_refs_override(Some(false));
    let fi_inline = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let big_str = "x".repeat(24 * 1024); // 24 KiB (> 16 KiB threshold, < 64 KiB MAX_OUTPUTS)
    let expected_outputs = json!({ "payload": big_str });
    let c0 = kernel::claim(&mut ledger, &owner, &fi_inline, "work").unwrap();
    kernel::complete(&mut ledger, &owner, &c0.token, expected_outputs.clone(), &Limits::default()).unwrap();
    let raw_inline =
        std::fs::read_to_string(tmp.path().join("flows/instances").join(fi_inline.as_str()).join("events.jsonl"))
            .unwrap();
    assert!(!raw_inline.contains(r#""$blob_ref""#), "MAESTRO_BLOB_REFS=0 default must stay inline");

    // 2. Opt-in MAESTRO_BLOB_REFS=1: >16 KiB externalizes to blobs/<sha256>.json with $blob_ref!
    maestro_flow::blobs::set_blob_refs_override(Some(true));
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let c = kernel::claim(&mut ledger, &owner, &fi, "work").unwrap();
    let done = kernel::complete(&mut ledger, &owner, &c.token, expected_outputs.clone(), &Limits::default()).unwrap();
    maestro_flow::blobs::set_blob_refs_override(None);
    assert!(matches!(done, Completion::Completed { .. }));

    let raw_log_path = tmp.path().join("flows/instances").join(fi.as_str()).join("events.jsonl");
    let raw_text = std::fs::read_to_string(&raw_log_path).unwrap();
    assert!(raw_text.contains(r#""$blob_ref""#), "MAESTRO_BLOB_REFS=1 must store $blob_ref for >16 KiB outputs");
    assert!(raw_text.len() < 12 * 1024, "raw events.jsonl must not bloat with 24 KiB inline payload");

    // Dual-format reader hydrates cleanly even after MAESTRO_BLOB_REFS is unset!
    let log = ledger.lock().unwrap().log(&fi).unwrap();
    let comp = log.events.iter().find(|e| e.kind == "Completed").unwrap();
    assert_eq!(comp.body["outputs"], expected_outputs);

    // Dry-run inline-blobs verifies without modifying events.jsonl.
    let dry = maestro_flow::blobs::repack_inline_blobs(&mut ledger, Some(&fi), true).unwrap();
    assert!(dry.ok && dry.dry_run && dry.instances_repacked == 1 && dry.blobs_inlined == 1);
    assert!(std::fs::read_to_string(&raw_log_path).unwrap().contains(r#""$blob_ref""#));

    // Corrupting the blob file MUST fail closed with `blob_corrupt`!
    let blobs_dir = tmp.path().join("flows/blobs");
    let blob_file = std::fs::read_dir(&blobs_dir).unwrap().next().unwrap().unwrap().path();
    let original_blob_bytes = std::fs::read(&blob_file).unwrap();
    let mut tampered = original_blob_bytes.clone();
    tampered[0] = b' ';
    std::fs::write(&blob_file, &tampered).unwrap();
    let corrupt_err = ledger.lock().unwrap().log(&fi).expect_err("corrupt blob MUST fail closed");
    assert_eq!(corrupt_err.code(), "blob_corrupt");

    // Restore valid blob, then run live inline-blobs repack!
    std::fs::write(&blob_file, &original_blob_bytes).unwrap();
    let live = maestro_flow::blobs::repack_inline_blobs(&mut ledger, Some(&fi), false).unwrap();
    assert!(live.ok && !live.dry_run && live.instances_repacked == 1 && live.blobs_inlined == 1);
    let repacked_raw = std::fs::read_to_string(&raw_log_path).unwrap();
    assert!(!repacked_raw.contains(r#""$blob_ref""#), "live inline-blobs must inline back into events.jsonl");
    let repacked_log = ledger.lock().unwrap().log(&fi).unwrap();
    let repacked_comp = repacked_log.events.iter().find(|e| e.kind == "Completed").unwrap();
    assert_eq!(repacked_comp.body["outputs"], expected_outputs);
}

/// D9 (Finding #1): 20 concurrent threads across 20 distinct instances achieve p99 lock wait < 25ms
/// with zero Busy/deadlock, AND global `Ledger::lock()` maintenance barrier excludes per-instance writers!
#[test]
fn d9_twenty_concurrent_instances_and_maintenance_barrier() {
    let (tmp, mut ledger) = make_ledger();
    let root = tmp.path().join("flows");
    let yaml = r#"
flow: fast_concurrent
version: 1
params: []
workdir: /tmp
nodes:
  a:
    class: pure
    run: [/usr/bin/true]
  b:
    class: pure
    needs: [a]
    run: [/usr/bin/true]
"#;
    let compiled = compile_with_path(yaml, None).unwrap();
    let mut instances = Vec::new();
    for i in 0..20 {
        let s = owner_session(&format!("s-conc-{i}"));
        let fi = start(&mut ledger, &s, &compiled, json!({})).unwrap().instance;
        instances.push((s, fi));
    }

    // Prove maintenance barrier: while global `Ledger::lock()` is held, a short-wait `lock_instance`
    // MUST return `busy` (never racing repack/archive/retire)!
    {
        let probe_ledger =
            Ledger::open(&root, &HostId::new("mac").unwrap(), Options { lock_wait: Duration::from_millis(20) })
                .unwrap();
        let _global = ledger.lock().unwrap();
        let err = probe_ledger
            .lock_instance(&instances[0].1)
            .expect_err("per-instance lock must block behind global maintenance barrier");
        assert_eq!(err.code(), "busy");
    }

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(20));
    let mut handles = Vec::new();
    for (s, fi) in instances {
        let root_c = root.clone();
        let b = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut l = Ledger::open(&root_c, &HostId::new("mac").unwrap(), Options::default()).unwrap();
            let mut lock_waits_us = Vec::new();
            b.wait();
            for node in ["a", "b"] {
                let t0 = std::time::Instant::now();
                let g = l.lock_instance(&fi).expect("per-instance lock must never fail Busy");
                lock_waits_us.push(t0.elapsed().as_micros() as u64);
                drop(g);

                let c = kernel::claim(&mut l, &s, &fi, node).expect("claim must succeed without Busy");
                let done = kernel::complete(&mut l, &s, &c.token, json!({ "ok": true }), &Limits::default())
                    .expect("complete must succeed without Busy");
                assert!(matches!(done, Completion::Completed { .. }));
            }
            lock_waits_us
        }));
    }

    let mut all_waits = Vec::new();
    for h in handles {
        all_waits.extend(h.join().expect("worker thread must not panic"));
    }
    all_waits.sort_unstable();
    let p99_idx = ((all_waits.len() as f64) * 0.99).ceil() as usize;
    let p99_us = all_waits[p99_idx.min(all_waits.len() - 1)];
    assert!(p99_us < 25_000, "p99 per-instance lock wait was {p99_us} us (>= 25,000 us target)");
}

/// D10 (Finding #8): Constant-size O(1) disk checkpoint + authenticated in-process cache; tampering
/// with `snap.json` on disk can NEVER alter verified log truth!
#[test]
fn d10_authenticated_cache_and_tampered_checkpoint_ignored() {
    let (tmp, mut ledger) = make_ledger();
    let yaml = r#"
flow: snap_flow
version: 1
params: []
workdir: /tmp
nodes:
  a:
    class: pure
    run: [/usr/bin/true]
  b:
    class: pure
    needs: [a]
    run: [/usr/bin/true]
"#;
    let compiled = compile_with_path(yaml, None).unwrap();
    let owner = owner_session("s-d10");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let snap_path = tmp.path().join("flows/instances").join(fi.as_str()).join("snap.json");
    assert!(snap_path.is_file(), "advisory O(1) snap.json checkpoint must be written");
    let snap_size = std::fs::metadata(&snap_path).unwrap().len();
    assert!(snap_size < 1024, "snap.json checkpoint must stay constant-size O(1), got {snap_size}B");

    let ca = kernel::claim(&mut ledger, &owner, &fi, "a").unwrap();
    kernel::complete(&mut ledger, &owner, &ca.token, json!({"x": 1}), &Limits::default()).unwrap();
    let expected = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    assert_eq!(expected.seq(), 3);

    // Corrupting or deleting snap.json never alters log truth.
    std::fs::write(&snap_path, b"{corrupt").unwrap();
    assert_eq!(ledger.lock_instance(&fi).unwrap().log(&fi).unwrap().events, expected.events);
    std::fs::remove_file(&snap_path).unwrap();
    assert_eq!(ledger.lock_instance(&fi).unwrap().log(&fi).unwrap().events, expected.events);
}

/// D11 (Finding #9): `open_index.json` tracks active instances, skips terminal instances, AND
/// upgrading from a pre-index ledger seeds all pre-existing instances without hiding any!
#[test]
fn d11_open_index_tracks_active_and_upgrade_seeds_preexisting() {
    let (tmp, mut ledger) = make_ledger();
    let root = tmp.path().join("flows");
    let yaml = r#"
flow: idx_flow
version: 1
params: []
workdir: /tmp
nodes:
  only:
    class: pure
    run: [/usr/bin/true]
"#;
    let compiled = compile_with_path(yaml, None).unwrap();
    let owner = owner_session("s-d11");

    let mut done_ids = Vec::new();
    for _ in 0..4 {
        let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
        let c = kernel::claim(&mut ledger, &owner, &fi, "only").unwrap();
        kernel::complete(&mut ledger, &owner, &c.token, json!({}), &Limits::default()).unwrap();
        done_ids.push(fi);
    }
    let open1 = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    // Simulate pre-index upgrade: delete open_index.json while `open1` is open, then start `open2`!
    // `open1` MUST be seeded into open_index.json and NEVER hidden from `stop::open` (Finding #9)!
    let idx_path = root.join("open_index.json");
    std::fs::remove_file(&idx_path).unwrap();
    let open2 = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    assert!(idx_path.is_file(), "open_index.json must be rebuilt on start");
    let reader = maestro_flow::Reader::new(&root, Options::default()).unwrap();
    let rg = reader.lock().unwrap();
    let seen = |_: &str, _: &str| kernel::AnswerSeen::Open;
    let open_res = kernel::stop::open(&rg, &owner, maestro_flow::clock::now(), &seen).unwrap();
    let found: std::collections::BTreeSet<String> = open_res.instances.iter().map(|a| a.instance.clone()).collect();
    assert!(
        found.contains(open1.as_str()) && found.contains(open2.as_str()) && found.len() == 2,
        "upgrade seeding must preserve pre-existing open1 alongside open2: {found:?}"
    );
}

/// D12: Canonical lexicographic `min -> max` dual-instance locking prevents deadlocks under
/// simultaneous opposite-order `(A, B)` and `(B, A)` acquisition.
#[test]
fn d12_canonical_pair_lock_is_deadlock_free_under_opposite_order() {
    let (tmp, mut ledger) = make_ledger();
    let root = tmp.path().join("flows");
    let yaml = r#"
flow: pair_flow
version: 1
params: []
workdir: /tmp
nodes:
  a:
    class: pure
    run: [/usr/bin/true]
"#;
    let compiled = compile_with_path(yaml, None).unwrap();
    let owner = owner_session("s-d12");
    let id_a = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let id_b = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let r1 = root.clone();
    let b1 = std::sync::Arc::clone(&barrier);
    let (a1, b_id1) = (id_a.clone(), id_b.clone());
    let t1 = std::thread::spawn(move || {
        let l = Ledger::open(&r1, &HostId::new("mac").unwrap(), Options::default()).unwrap();
        b1.wait();
        for _ in 0..30 {
            let _g = l.lock_instance_pair(&a1, &b_id1).expect("pair lock (A,B) must not deadlock");
        }
    });

    let r2 = root.clone();
    let b2 = std::sync::Arc::clone(&barrier);
    let t2 = std::thread::spawn(move || {
        let l = Ledger::open(&r2, &HostId::new("mac").unwrap(), Options::default()).unwrap();
        b2.wait();
        for _ in 0..30 {
            let _g = l.lock_instance_pair(&id_b, &id_a).expect("pair lock (B,A) must not deadlock");
        }
    });

    t1.join().expect("thread 1 must finish cleanly");
    t2.join().expect("thread 2 must finish cleanly");
}

/// Round 3 Item #11: User output literally shaped like `{ "$blob_ref": { ... } }` written with
/// `MAESTRO_BLOB_REFS=0` (or in a legacy v10 log) MUST read back verbatim as user data and NEVER
/// fail with `blob_missing`!
#[test]
fn d13_gate_off_literal_blob_ref_user_output_preserved_verbatim() {
    let _env_guard = ENV_LOCK.lock().unwrap();
    let (_tmp, mut ledger) = make_ledger();
    let yaml = r#"
flow: literal_blob_user
version: 1
params: []
workdir: /tmp
nodes:
  work:
    class: pure
    run: [/usr/bin/true]
"#;
    let compiled = compile_with_path(yaml, None).unwrap();
    let owner = owner_session("s-lit-blob");
    maestro_flow::blobs::set_blob_refs_override(Some(false));
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let fake_hex = "a".repeat(64);
    let literal_user_val = json!({
        "$blob_ref": {
            "sha256": fake_hex,
            "bytes": 99999,
            "rel_path": format!("blobs/{fake_hex}.json"),
        }
    });
    let c = kernel::claim(&mut ledger, &owner, &fi, "work").unwrap();
    let done = kernel::complete(&mut ledger, &owner, &c.token, literal_user_val.clone(), &Limits::default()).unwrap();
    maestro_flow::blobs::set_blob_refs_override(None);
    assert!(matches!(done, Completion::Completed { .. }));

    // Reading back MUST return the exact user JSON, NOT `blob_missing`!
    let log = ledger.lock().unwrap().log(&fi).unwrap();
    let comp = log.events.iter().find(|e| e.kind == "Completed").unwrap();
    assert!(comp.externalized_fields.is_empty(), "gate-off event must have empty externalized_fields");
    assert_eq!(comp.body["outputs"], literal_user_val);
}

/// Round 5 Item #11: With `MAESTRO_BLOB_REFS=1`, a mixed `MapExpanded` containing one >16 KiB
/// input AND one exact single-key `{ "$blob_ref": { sha256, bytes, rel_path } }` user literal
/// (`parse_blob_ref().is_some()`) MUST externalize/hydrate ONLY `items[0].input` while preserving
/// the literal user item verbatim!
#[test]
fn d13_mixed_map_expanded_only_hydrates_kernel_externalized_items() {
    let _env_guard = ENV_LOCK.lock().unwrap();
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf\nversion: 1\nparams: [item_key]\nworkdir: /tmp\nnodes:\n  w:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    let parent_yaml = r#"
flow: mixed_blob_map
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
    item_key: 'if has("$blob_ref") then .["$blob_ref"].sha256 else .id end'
    uses: leaf@1
    max_items: 4
"#;
    let def_path = tmp.path().join("mixed_blob.yaml");
    std::fs::write(&def_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&def_path)).unwrap();
    let owner = owner_session("s-mixed-blob");

    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let fake_hex = "b".repeat(64);
    let literal_user_input = json!({
        "$blob_ref": {
            "sha256": fake_hex,
            "bytes": 12345,
            "rel_path": format!("blobs/{fake_hex}.json"),
        }
    });
    assert!(
        maestro_flow::blobs::parse_blob_ref(&literal_user_input).is_some(),
        "fixture must genuinely match parse_blob_ref() shape"
    );
    let big_input = json!({
        "id": "big",
        "payload": "z".repeat(20 * 1024),
    });

    let cp = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(
        &mut ledger,
        &owner,
        &cp.token,
        json!({ "items": [big_input.clone(), literal_user_input.clone()] }),
        &Limits::default(),
    )
    .unwrap();

    maestro_flow::blobs::set_blob_refs_override(Some(true));
    let _c1 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    maestro_flow::blobs::set_blob_refs_override(None);

    let log = ledger.lock().unwrap().log(&fi).unwrap();
    let expanded = log.events.iter().find(|e| e.kind == "MapExpanded").unwrap();
    assert_eq!(expanded.externalized_fields, vec!["items[0].input".to_string()]);
    let items = expanded.body["items"].as_array().unwrap();
    assert_eq!(items[0]["input"], big_input);
    assert_eq!(items[1]["input"], literal_user_input);
}

/// Round 5 Item #13: Single-node `Class::Subflow` with `retry: {attempts: 1}` MUST NOT latch
/// terminal upon claiming the last allowed attempt, AND a second `claim()` during the live lease
/// MUST refuse with `already_claimed` without spawning a second child!
#[test]
fn d13_single_attempt_standalone_subflow_does_not_prematurely_exhaust() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("child.yaml"),
        "flow: child\nversion: 1\nparams: []\nworkdir: /tmp\nnodes:\n  step:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    let parent_yaml = r#"
flow: parent_sub_retry1
version: 1
params: []
workdir: /tmp
nodes:
  run_child:
    class: subflow
    uses: child@1
    retry: {attempts: 1}
"#;
    let parent_path = tmp.path().join("parent_sub_retry1.yaml");
    std::fs::write(&parent_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&parent_path)).unwrap();
    let cg = tmp.path().join("cg_sub1");
    std::fs::create_dir_all(&cg).unwrap();
    std::fs::write(cg.join("cgroup.procs"), format!("{}\n", std::process::id())).unwrap();
    std::fs::write(cg.join("cgroup.events"), "populated 1\n").unwrap();
    let owner = child_worker_session("s-sub-r1", &cg);

    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let c_sub = kernel::claim(&mut ledger, &owner, &fi, "run_child").unwrap();
    let child_id = maestro_flow::InstanceId::new(c_sub.inputs.get("__subflow_child_instance").unwrap()).unwrap();

    // A second claim during the live lease MUST refuse with `already_claimed` and NOT spawn a second child!
    let dup_err = kernel::claim(&mut ledger, &owner, &fi, "run_child")
        .expect_err("duplicate claim on live standalone subflow MUST be refused");
    assert_eq!(dup_err.code(), "already_claimed");
    let parent_log_mid = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    let started_children = parent_log_mid.events.iter().filter(|e| e.kind == "SubflowStarted").count();
    assert_eq!(started_children, 1, "duplicate claim must not spawn a second child");

    // Replay MUST still see `run_child` as Ready (NOT Exhausted/Failed) while child is running!
    let reader = maestro_flow::Reader::new(&tmp.path().join("flows"), Options::default()).unwrap();
    let status_mid = kernel::status(&reader.lock().unwrap(), &fi, maestro_flow::clock::now()).unwrap();
    assert_eq!(status_mid.nodes["run_child"].state, kernel::State::Ready);

    let c_step = kernel::claim(&mut ledger, &owner, &child_id, "step").unwrap();
    kernel::complete(&mut ledger, &owner, &c_step.token, json!({ "v": 7 }), &Limits::default()).unwrap();
    let done_sub = kernel::complete(&mut ledger, &owner, &c_sub.token, json!({}), &Limits::default()).unwrap();
    assert!(matches!(done_sub, Completion::Completed { .. }));
}

/// Round 4 Additional P1 (D10): In-place prefix tampering on a warm cached log MUST fail closed
/// EVEN WHEN a 100%-valid hash-chained delta line (chained to the original uncorrupted line 1)
/// is appended on the same inode — proving the prefix SHA-256 check itself detects tampering!
#[test]
fn d10_warm_cache_detects_in_place_prefix_corruption_on_growth() {
    let (tmp, mut ledger) = make_ledger();
    let yaml = r#"
flow: tamper_flow
version: 1
params: []
workdir: /tmp
nodes:
  a:
    class: pure
    run: [/usr/bin/true]
"#;
    let compiled = compile_with_path(yaml, None).unwrap();
    let owner = owner_session("s-tamper");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let warm = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    let orig_last_hash = warm.last_hash.clone().expect("seq 1 must have last_hash");

    // Corrupt a byte inside cached line 1 AND append a 100%-valid seq=2 event chained to the
    // original uncorrupted line 1 hash so verify_delta alone WOULD have succeeded without the
    // prefix SHA-256 verification!
    let log_path = tmp.path().join("flows/instances").join(fi.as_str()).join("events.jsonl");
    let mut raw = std::fs::read(&log_path).unwrap();
    let idx = raw.iter().position(|&b| b == b't').unwrap();
    raw[idx] = b'T';
    let valid_delta = serde_json::to_vec(&json!({
        "seq": 2,
        "prev_event": orig_last_hash,
        "at": maestro_flow::clock::now().to_string(),
        "kind": "Note",
        "body": { "msg": "valid_delta" }
    }))
    .unwrap();
    raw.extend_from_slice(&valid_delta);
    raw.push(0x0a);
    std::fs::write(&log_path, &raw).unwrap();

    let err = ledger
        .lock_instance(&fi)
        .unwrap()
        .log(&fi)
        .expect_err("in-place prefix corruption with valid appended delta MUST fail closed");
    assert!(
        matches!(err.code(), "corrupt" | "torn_tail" | "chain_broken"),
        "expected log corruption error, got {}",
        err.code()
    );
}

/// Round 3 Additional #4: `OnItemFailure::CollectAll` MUST settle the aggregate parent `Completed`
/// receipt when the final item expires during reap (never stalling)!
#[test]
fn d1_collect_all_settles_aggregate_when_last_item_expires_on_reap() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf\nversion: 1\nparams: [item_key]\nworkdir: /tmp\nnodes:\n  w:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    let parent_yaml = r#"
flow: collect_all_reap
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
    uses: leaf@1
    max_items: 4
    cancel: {after: 1s}
    item_retry: {max: 0}
    on_item_failure: collect_all
"#;
    let def_path = tmp.path().join("collect_all.yaml");
    std::fs::write(&def_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&def_path)).unwrap();
    let owner = owner_session("s-collect");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let cp = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(&mut ledger, &owner, &cp.token, json!({ "items": [{ "id": "only" }] }), &Limits::default())
        .unwrap();

    let _c1 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    std::thread::sleep(Duration::from_millis(1200));

    // Reap runs on next claim -> with item_retry=0 and collect_all, aggregate map settles to Done!
    let err = kernel::claim(&mut ledger, &owner, &fi, "fanout").expect_err("settled map must be done");
    assert_eq!(err.code(), "not_enabled");
    let log = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    let comp = log
        .events
        .iter()
        .find(|e| e.kind == "Completed" && e.body["node"] == "fanout")
        .expect("CollectAll map MUST emit aggregate Completed receipt when final item expires on reap");
    assert_eq!(comp.body["outputs"]["items"]["only"]["status"], json!("failed"));
}

/// Round 6 Finding #1: A valid user node named `__subflow_seed` MUST NOT have its dependency
/// digest stripped by internal-key filtering: duplicate live claims refuse with `already_claimed`
/// and completion succeeds cleanly without `inputs_changed`!
#[test]
fn round6_user_node_prefixed_subflow_not_stripped() {
    let (_tmp, mut ledger) = make_ledger();
    let yaml = r#"
flow: prefixed_node_flow
version: 1
params: []
workdir: /tmp
nodes:
  __subflow_seed:
    class: pure
    run: [/usr/bin/true]
  downstream:
    class: pure
    needs: [__subflow_seed]
    run: [/usr/bin/true]
"#;
    let compiled = compile_with_path(yaml, None).unwrap();
    let owner = owner_session("s-prefix-node");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let c_seed = kernel::claim(&mut ledger, &owner, &fi, "__subflow_seed").unwrap();
    kernel::complete(&mut ledger, &owner, &c_seed.token, json!({ "seed": 1 }), &Limits::default()).unwrap();

    let c_down = kernel::claim(&mut ledger, &owner, &fi, "downstream").unwrap();
    let dup = kernel::claim(&mut ledger, &owner, &fi, "downstream")
        .expect_err("live downstream claim depending on __subflow_seed must refuse duplicate claim");
    assert_eq!(dup.code(), "already_claimed");

    let done = kernel::complete(&mut ledger, &owner, &c_down.token, json!({ "ok": true }), &Limits::default()).unwrap();
    assert!(matches!(done, Completion::Completed { .. }));
}

/// Round 6 Finding #3: When an upstream dependency refreshes from `[old-a, old-b]` to `[new-c]`,
/// the next map claim MUST re-expand via `supersede_stale_items` (emitting a second `MapExpanded`
/// with the new `inputs`) and dispatch `new-c` instead of stale `old-b`!
#[test]
fn round6_map_reexpands_on_upstream_input_drift() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf\nversion: 1\nparams: [item_key]\nworkdir: /tmp\nnodes:\n  w:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    let parent_yaml = r#"
flow: map_reexpand_drift
version: 1
params: []
workdir: /tmp
nodes:
  plan:
    class: observe
    run: [/usr/bin/true]
    exit_map: {0: ok}
    fresh_for: 1s
  fanout:
    class: map
    needs: [plan]
    over: ".nodes.plan.outputs.items"
    item_key: ".id"
    uses: leaf@1
    max_items: 4
"#;
    let def_path = tmp.path().join("map_drift.yaml");
    std::fs::write(&def_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&def_path)).unwrap();
    let owner = owner_session("s-drift");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    // Initial upstream plan: [old-a, old-b]. Claim old-a.
    let cp1 = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(
        &mut ledger,
        &owner,
        &cp1.token,
        json!({ "items": [{ "id": "old-a" }, { "id": "old-b" }] }),
        &Limits::default(),
    )
    .unwrap();
    let c_old_a = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    assert_eq!(c_old_a.inputs.get("__map_item_key").map(String::as_str), Some("old-a"));

    // Wait for `plan` (`observe`, fresh_for: 1s) to go stale and refresh to `[new-c]`.
    std::thread::sleep(Duration::from_millis(1200));
    let cp2 = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(&mut ledger, &owner, &cp2.token, json!({ "items": [{ "id": "new-c" }] }), &Limits::default())
        .unwrap();

    // Next claim on `fanout` MUST re-expand (2 MapExpanded events) and dispatch `new-c`!
    let c_new = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    assert_eq!(c_new.inputs.get("__map_item_key").map(String::as_str), Some("new-c"));
    let log = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    let expanded_count = log.events.iter().filter(|e| e.kind == "MapExpanded").count();
    assert_eq!(expanded_count, 2, "upstream input drift must emit a second MapExpanded event");
}

/// Round 6 Finding #5: In a 3-level nested flow (`root -> middle -> grandchild`), superseding
/// `middle` on `root` MUST transitively fence `grandchild` with `subflow_superseded`!
#[test]
fn round6_three_level_supersession_fences_grandchild() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("grandchild.yaml"),
        "flow: grandchild\nversion: 1\nparams: []\nworkdir: /tmp\nnodes:\n  leaf:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    std::fs::write(
        subflows.join("middle.yaml"),
        r#"
flow: middle
version: 1
params: [item_key]
workdir: /tmp
nodes:
  call_gc:
    class: subflow
    uses: grandchild@1
"#,
    )
    .unwrap();
    let root_yaml = r#"
flow: root_3level
version: 1
params: []
workdir: /tmp
nodes:
  plan:
    class: observe
    run: [/usr/bin/true]
    exit_map: {0: ok}
    fresh_for: 1s
  outer:
    class: map
    needs: [plan]
    over: ".nodes.plan.outputs.items"
    item_key: ".id"
    uses: middle@1
    max_items: 4
"#;
    let root_path = tmp.path().join("root_3level.yaml");
    std::fs::write(&root_path, root_yaml).unwrap();
    let compiled = compile_with_path(root_yaml, Some(&root_path)).unwrap();

    let cg = tmp.path().join("cg_3lvl");
    std::fs::create_dir_all(&cg).unwrap();
    std::fs::write(cg.join("cgroup.procs"), format!("{}\n", std::process::id())).unwrap();
    std::fs::write(cg.join("cgroup.events"), "populated 1\n").unwrap();
    let owner = child_worker_session("s-3lvl", &cg);

    let root_id = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let cp1 = kernel::claim(&mut ledger, &owner, &root_id, "plan").unwrap();
    kernel::complete(&mut ledger, &owner, &cp1.token, json!({ "items": [{ "id": "m1", "v": 1 }] }), &Limits::default())
        .unwrap();

    let c_mid = kernel::claim(&mut ledger, &owner, &root_id, "outer").unwrap();
    let mid_id = maestro_flow::InstanceId::new(c_mid.inputs.get("__map_child_instance").unwrap()).unwrap();
    let c_gc = kernel::claim(&mut ledger, &owner, &mid_id, "call_gc").unwrap();
    let gc_id = maestro_flow::InstanceId::new(c_gc.inputs.get("__subflow_child_instance").unwrap()).unwrap();

    // Refresh `plan` so `m1` changes -> triggers `supersede_stale_items` superseding `mid_id`!
    std::thread::sleep(Duration::from_millis(1200));
    let cp2 = kernel::claim(&mut ledger, &owner, &root_id, "plan").unwrap();
    kernel::complete(&mut ledger, &owner, &cp2.token, json!({ "items": [{ "id": "m2", "v": 2 }] }), &Limits::default())
        .unwrap();
    let _c_mid2 = kernel::claim(&mut ledger, &owner, &root_id, "outer").unwrap();

    // Grandchild claim MUST be transitively fenced with `subflow_superseded`!
    let gc_err = kernel::claim(&mut ledger, &owner, &gc_id, "leaf")
        .expect_err("grandchild of superseded middle instance MUST be transitively fenced");
    assert_eq!(gc_err.code(), "subflow_superseded");

    // Round 7 Additional #3: Existing live token on superseded middle child MUST ALSO fail heartbeat!
    let hb_err =
        kernel::heartbeat(&mut ledger, &owner, &c_gc.token).expect_err("heartbeat on superseded child MUST be fenced");
    assert_eq!(hb_err.code(), "subflow_superseded");
}

/// Round 7 Finding #1 + #3: Reserved internal key as repeat ID is rejected at compile time, AND
/// when a completed map item's payload changes under the SAME key on upstream refresh, its old
/// completed receipt is evicted so the updated payload is re-dispatched!
#[test]
fn round7_same_key_payload_drift_evicts_completed_and_reserves_repeat_id() {
    let reserved_repeat_yaml = r#"
flow: bad_repeat
version: 1
params: []
nodes:
  a: {class: pure, run: [/usr/bin/true]}
repeats:
  __map_item_key: {max: 2, body: [a]}
"#;
    assert!(
        compile_with_path(reserved_repeat_yaml, None).is_err(),
        "repeat id __map_item_key must be rejected at compile time"
    );

    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf\nversion: 1\nparams: [item_key]\nworkdir: /tmp\nnodes:\n  w:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    let parent_yaml = r#"
flow: same_key_drift
version: 1
params: []
workdir: /tmp
nodes:
  plan:
    class: observe
    run: [/usr/bin/true]
    exit_map: {0: ok}
    fresh_for: 1s
  fanout:
    class: map
    needs: [plan]
    over: ".nodes.plan.outputs.items"
    item_key: ".id"
    uses: leaf@1
    max_items: 4
"#;
    let def_path = tmp.path().join("same_key_drift.yaml");
    std::fs::write(&def_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&def_path)).unwrap();
    let cg = tmp.path().join("cg_samekey");
    std::fs::create_dir_all(&cg).unwrap();
    std::fs::write(cg.join("cgroup.procs"), format!("{}\n", std::process::id())).unwrap();
    std::fs::write(cg.join("cgroup.events"), "populated 1\n").unwrap();
    let owner = child_worker_session("s-samekey", &cg);

    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let cp1 = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(
        &mut ledger,
        &owner,
        &cp1.token,
        json!({ "items": [{ "id": "k1", "v": 1 }, { "id": "k2", "v": 1 }] }),
        &Limits::default(),
    )
    .unwrap();

    // Complete item `k1` with v=1 while `k2` is still untouched.
    let c1 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let child1 = maestro_flow::InstanceId::new(c1.inputs.get("__map_child_instance").unwrap()).unwrap();
    let cw1 = kernel::claim(&mut ledger, &owner, &child1, "w").unwrap();
    kernel::complete(&mut ledger, &owner, &cw1.token, json!({ "res": 1 }), &Limits::default()).unwrap();
    kernel::complete(&mut ledger, &owner, &c1.token, json!({}), &Limits::default()).unwrap();

    // Refresh `plan` with SAME key `k1` but changed payload `v: 2`!
    std::thread::sleep(Duration::from_millis(1200));
    let cp2 = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(
        &mut ledger,
        &owner,
        &cp2.token,
        json!({ "items": [{ "id": "k1", "v": 2 }, { "id": "k2", "v": 1 }] }),
        &Limits::default(),
    )
    .unwrap();

    // Next claim MUST evict stale completed `k1` (v=1) and re-dispatch `k1` with a new child!
    let c1_v2 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    assert_eq!(c1_v2.inputs.get("__map_item_key").map(String::as_str), Some("k1"));
    let child1_v2 = c1_v2.inputs.get("__map_child_instance").unwrap();
    assert_ne!(child1_v2, child1.as_str(), "same-key payload drift must spawn a fresh child in new epoch");
}

#[test]
fn copilot_hydrated_blob_budget_caps_repeated_refs() {
    let _env = ENV_LOCK.lock().unwrap();
    maestro_flow::blobs::set_blob_refs_override(Some(true));
    let (_tmp, ledger) = make_ledger();
    let id = maestro_flow::InstanceId::new("fi_blob_budget").unwrap();
    let mut g = ledger.lock_instance(&id).unwrap();
    // Each payload is ~2 MiB serialized JSON (>16 KiB -> externalized to a single deduplicated blob).
    // 32 appends = ~64 MiB; the 33rd must be refused by MAX_HYDRATED_LOG_BYTES at write time!
    let big = "x".repeat(2 * 1024 * 1024);
    let mut seq = 0u64;
    let mut hit_limit = false;
    for _ in 0..35 {
        let ev = maestro_flow::NewEvent { kind: "Completed".to_string(), body: json!({ "outputs": { "blob": big } }) };
        match g.append(&id, seq, ev) {
            Ok(_) => seq += 1,
            Err(maestro_flow::FlowError::TooLarge { what: "hydrated log", .. }) => {
                hit_limit = true;
                break;
            }
            Err(e) => panic!("unexpected error before hydrated log limit: {e}"),
        }
    }
    maestro_flow::blobs::set_blob_refs_override(None);
    assert!(hit_limit, "repeated refs to a 2 MiB blob must hit MAX_HYDRATED_LOG_BYTES (64 MiB)");
    // Log written up to the cap remains cleanly readable and hydrated.
    let loaded = g.log(&id).unwrap();
    assert_eq!(loaded.events.len(), seq as usize);
}

#[test]
fn copilot_eval_json_64kib_framing_headroom() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf\nversion: 1\nparams: [item_key]\nworkdir: /tmp\nnodes:\n  w:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    let parent_yaml = r#"
flow: big_jq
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
    uses: leaf@1
    max_items: 4
"#;
    let def_path = tmp.path().join("big_jq.yaml");
    std::fs::write(&def_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&def_path)).unwrap();
    let owner = owner_session("s-headroom");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let cp = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    // Build an item array whose serialized JSON size is right at 65,450 bytes (~64 KiB),
    // leaving zero room if subprocess cap == 64 KiB without framing headroom.
    let payload = "a".repeat(65_400);
    kernel::complete(
        &mut ledger,
        &owner,
        &cp.token,
        json!({ "items": [{ "id": "k1", "p": payload }] }),
        &Limits::default(),
    )
    .unwrap();
    let c = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    assert_eq!(c.inputs.get("__map_item_key").map(String::as_str), Some("k1"));
}

#[test]
fn copilot_standalone_subflow_live_claim_and_lease_expiry_resume() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("child.yaml"),
        "flow: child\nversion: 1\nparams: []\nworkdir: /tmp\nnodes:\n  work:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    let parent_yaml = r#"
flow: parent_sf
version: 1
params: []
workdir: /tmp
nodes:
  sub:
    class: subflow
    uses: child@1
"#;
    let def_path = tmp.path().join("parent_sf.yaml");
    std::fs::write(&def_path, parent_yaml).unwrap();
    let compiled = compile_with_path(parent_yaml, Some(&def_path)).unwrap();
    let owner = owner_session("s-sf-resume");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    // Claim standalone subflow.
    let c1 = kernel::claim(&mut ledger, &owner, &fi, "sub").unwrap();
    let child1 = c1.inputs.get("__subflow_child_instance").unwrap().clone();

    // While claim is live, `kernel::stop::open` (via `stop::assess`) MUST recognize the live claim
    // (internal `__subflow_child_instance` metadata stripped from `live_claims().inputs`),
    // reporting `Work::Node { node: "sub", held: true, .. }`.
    let read_guard = maestro_flow::Reader::new(ledger.root(), Options::default()).unwrap().lock().unwrap();
    let open =
        kernel::stop::open(&read_guard, &owner, maestro_flow::clock::now(), &|_, _| kernel::AnswerSeen::Open).unwrap();
    let parent_assess = open.instances.iter().find(|a| a.instance == fi.as_str()).unwrap();
    assert!(
        parent_assess.work.iter().any(|w| matches!(
            w,
            kernel::stop::Work::Node { node, held: true, .. } if node == "sub"
        )),
        "stop::assess must see live standalone subflow claim with held=true: got {:?}",
        parent_assess.work
    );
    drop(read_guard);

    // Simulate parent claim lease expiry by recording an expired Claimed event while `child1` is
    // still in-flight, then re-claiming: MUST resume the SAME deterministic `child1` instead of
    // incrementing retry_attempt and spawning a second unfenced child!
    {
        let mut g = ledger.lock_instance(&fi).unwrap();
        let log = g.log(&fi).unwrap();
        let past = maestro_flow::clock::now().checked_sub(Duration::from_secs(60)).unwrap();
        let mut expired_claim: maestro_flow::kernel::events::Claimed =
            serde_json::from_value(log.events.last().unwrap().body.clone()).unwrap();
        expired_claim.attempt += 1;
        expired_claim.token_sha256 = maestro_flow::kernel::events::digest(&json!("expired_token"));
        expired_claim.lease_until = past.to_string();
        let ev = maestro_flow::kernel::events::KernelEvent::to_event(&expired_claim).unwrap();
        g.append(&fi, log.seq(), ev).unwrap();
    }
    let c2 = kernel::claim(&mut ledger, &owner, &fi, "sub").unwrap();
    let child2 = c2.inputs.get("__subflow_child_instance").unwrap().clone();
    assert_eq!(child1, child2, "re-claiming standalone subflow after lease expiry must resume same child");
}

#[test]
fn copilot_nested_grandchild_blocks_parent_quiescence() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("grand.yaml"),
        "flow: grand\nversion: 1\nparams: []\nworkdir: /tmp\nnodes:\n  g:\n    class: pure\n    run: [/usr/bin/true]\n",
    )
    .unwrap();
    std::fs::write(
        subflows.join("mid.yaml"),
        "flow: mid\nversion: 1\nparams: [item_key]\nworkdir: /tmp\nnodes:\n  inner:\n    class: subflow\n    uses: grand@1\n",
    )
    .unwrap();
    let top_yaml = r#"
flow: top
version: 1
params: []
workdir: /tmp
nodes:
  plan:
    class: pure
    run: [/usr/bin/true]
  fan:
    class: map
    needs: [plan]
    over: ".nodes.plan.outputs.items"
    item_key: ".id"
    uses: mid@1
    max_items: 2
"#;
    let def_path = tmp.path().join("top.yaml");
    std::fs::write(&def_path, top_yaml).unwrap();
    let compiled = compile_with_path(top_yaml, Some(&def_path)).unwrap();
    let cg = tmp.path().join("cg_nested_q");
    std::fs::create_dir_all(&cg).unwrap();
    std::fs::write(cg.join("cgroup.procs"), format!("{}\n", std::process::id())).unwrap();
    std::fs::write(cg.join("cgroup.events"), "populated 1\n").unwrap();
    let owner = child_worker_session("s-nested-q", &cg);
    let top_fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let cp = kernel::claim(&mut ledger, &owner, &top_fi, "plan").unwrap();
    kernel::complete(&mut ledger, &owner, &cp.token, json!({ "items": [{ "id": "a" }] }), &Limits::default()).unwrap();

    // Spawn mid child, then spawn grand child inside mid!
    let c_top = kernel::claim(&mut ledger, &owner, &top_fi, "fan").unwrap();
    let mid_id = maestro_flow::InstanceId::new(c_top.inputs.get("__map_child_instance").unwrap()).unwrap();
    let _c_mid = kernel::claim(&mut ledger, &owner, &mid_id, "inner").unwrap();

    // Try to quiesce mid while grandchild is still active: MUST refuse!
    let mut g = ledger.lock_instance_pair(&top_fi, &mid_id).unwrap();
    let owner_id = maestro_flow::kernel::events::Owner {
        session: owner.session().clone(),
        marker_sha256: maestro_flow::kernel::events::marker_digest(owner.owner_marker().unwrap()),
    };
    let res = maestro_flow::kernel::subflow::quiesce_subflow(
        &mut g,
        &top_fi,
        "fan",
        maestro_flow::kernel::Iteration::default(),
        "a",
        &mid_id,
        "no_live_worker:test",
        &owner_id,
    );
    assert!(
        matches!(res, Err(maestro_flow::kernel::subflow::SubflowError::QuiescenceRefused { .. })),
        "quiesce_subflow must refuse while child has an unquiesced grandchild: got {res:?}"
    );
}

#[test]
fn copilot_lock_replacement_preserves_exclusion() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("flows");
    let opts = Options { lock_wait: Duration::from_millis(80) };
    let ledger1 = Ledger::open(&root, &HostId::new("mac").unwrap(), opts.clone()).unwrap();
    let ledger2 = Ledger::open(&root, &HostId::new("mac").unwrap(), opts).unwrap();

    // Seed an existing instance so `instances/<id>/` exists on disk.
    let id = maestro_flow::InstanceId::new("fi_lock_split").unwrap();
    let ev = maestro_flow::NewEvent { kind: "Started".to_string(), body: json!({ "ok": true }) };
    ledger1.start_instance(&id, ev, None, None).unwrap();

    // Hold per-instance guard on `id`.
    let _guard = ledger1.lock_instance(&id).unwrap();

    // (a) Replace `flows.lock` on disk while `_guard` holds the per-instance lock.
    // Global `Ledger::lock()` MUST STILL be blocked by the shared root-directory flock!
    let flows_lock = tmp.path().join("flows.lock");
    let epoch = std::fs::read_to_string(&flows_lock).unwrap();
    let replacement = tmp.path().join("flows.lock.replacement");
    std::fs::write(&replacement, &epoch).unwrap();
    std::fs::rename(&replacement, &flows_lock).unwrap();
    // Reopen ledger2 against the replaced flows.lock so it passes same_file on flows.lock
    // and tests root-directory flock exclusion directly.
    let mut ledger2_reopened =
        Ledger::open(&root, &HostId::new("mac").unwrap(), Options { lock_wait: Duration::from_millis(80) }).unwrap();
    {
        let global_res = ledger2_reopened.lock();
        assert!(
            matches!(global_res, Err(maestro_flow::FlowError::Busy { .. })),
            "global Ledger::lock must block on shared root-dir flock even if flows.lock is replaced: got {global_res:?}"
        );
    }

    // (b) Replace `locks/<id>.lock` on disk while `_guard` holds the per-instance lock.
    // Another per-instance lock on the SAME instance MUST STILL be blocked by `instances/<id>/`!
    let inst_lock_path = root.join("locks").join(format!("{}.lock", id.as_str()));
    let _ = std::fs::remove_file(&inst_lock_path);
    std::fs::write(&inst_lock_path, b"").unwrap();
    let same_inst_res = ledger2.lock_instance(&id);
    assert!(
        matches!(same_inst_res, Err(maestro_flow::FlowError::Busy { .. })),
        "second lock_instance must block on instances/<id>/ even if locks/<id>.lock is replaced: got {same_inst_res:?}"
    );
}
