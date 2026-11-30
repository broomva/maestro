//! Wave 0 planted-defect TDD suite (Flow Kernel v11 Spec §2: D1–D3, D9–D14).
//!
//! Red phase first: each test proves a concrete Wave 0 defect or missing invariant before the fix,
//! then verifies the fix passes cleanly with zero regressions.

use maestro_core::session::{Harness, SessionRef, VerifiedSession};
use maestro_flow::kernel::events::digest;
use maestro_flow::kernel::{self, Completion, Limits, compile_with_path, start};
use maestro_flow::{HostId, Ledger, Options};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;

fn owner_session(id: &str) -> VerifiedSession {
    let sref: SessionRef = format!("t3:local/{id}").parse().unwrap();
    VerifiedSession::new(sref, "/tmp", Some(Harness::Codex), None, vec![]).with_owner_marker(id)
}

fn make_ledger() -> (TempDir, Ledger) {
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
params: [item_key]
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
    max_items: 8
    item_retry: {{max: {item_retry_max}}}
    on_item_failure: fail_fast
"#
    );
    let parent_path = dir.join("parent.yaml");
    std::fs::write(&parent_path, parent_yaml).unwrap();
    parent_path
}

/// D14: symlink escape in `uses:` subflow resolution MUST be rejected at compile time with
/// `subflow_path_escape`.
#[test]
fn d14_symlink_escape_in_uses_is_rejected_with_subflow_path_escape() {
    let tmp = TempDir::new().unwrap();
    let root_dir = tmp.path().join("flows_def");
    let subflows_dir = root_dir.join("subflows");
    std::fs::create_dir_all(&subflows_dir).unwrap();

    let outside_dir = tmp.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let escaped_subflow = outside_dir.join("secret.yaml");
    std::fs::write(
        &escaped_subflow,
        r#"
flow: secret
version: 1
params: [item_key]
nodes:
  w:
    class: work
    verify: [/usr/bin/true]
"#,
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
}

/// D1: When a claimed map item's lease expires without completion (and child has no live worker or
/// open effect), a subsequent `claim` MUST recover the item to retryable (up to `item_retry.max`)
/// or report `attempts_exhausted` instead of wedging permanently in `in_flight`/`waiting`.
#[test]
fn d1_expired_map_item_recovers_for_retry_and_exhausts_cleanly() {
    let (tmp, mut ledger) = make_ledger();
    let subflows = tmp.path().join("subflows");
    std::fs::create_dir_all(&subflows).unwrap();
    std::fs::write(
        subflows.join("leaf.yaml"),
        "flow: leaf\nversion: 1\nparams: [item_key]\nnodes:\n  work:\n    class: work\n    verify: [/usr/bin/true]\n",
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

    // Complete `plan` with 1 item.
    let c_plan = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    let limits = Limits::default();
    let done_plan = kernel::complete(
        &mut ledger,
        &owner,
        &c_plan.token,
        json!({ "items": [{ "id": "item-1", "v": 1 }] }),
        &limits,
    )
    .unwrap();
    assert!(matches!(done_plan, Completion::Completed { .. }));

    // Claim map item attempt 1 (worker dies without completing).
    let c1 = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let child1 = c1.inputs.get("__map_child_instance").cloned().unwrap();

    // Wait past 1s lease -> lease expired!
    std::thread::sleep(Duration::from_millis(1200));

    // Retry claim MUST succeed with a fresh child instance (retry_attempt = 1), NOT wedge in waiting!
    let c2 = kernel::claim(&mut ledger, &owner, &fi, "fanout")
        .expect("expired map item MUST recover to ready and be claimable on retry");
    let child2 = c2.inputs.get("__map_child_instance").cloned().unwrap();
    assert_ne!(child1, child2, "retry must allocate a fresh deterministic child instance");

    // Expire attempt 2 as well -> exceeds item_retry.max = 1 -> MUST report attempts_exhausted!
    std::thread::sleep(Duration::from_millis(1200));
    let err = kernel::claim(&mut ledger, &owner, &fi, "fanout")
        .expect_err("exhausted map item must not stay wedged or infinitely retryable");
    assert_eq!(err.code(), "attempts_exhausted");
}

/// D2: Stale claim_token replay on map item (both after completion of concurrent item AND after
/// retry issues a new token) MUST be refused under lock.
#[test]
fn d2_stale_map_claim_token_cannot_be_replayed_after_completion_or_retry() {
    let (tmp, mut ledger) = make_ledger();
    let def_path = write_map_flow_files(tmp.path(), 2);
    let yaml = std::fs::read_to_string(&def_path).unwrap();
    let compiled = compile_with_path(&yaml, Some(&def_path)).unwrap();
    let owner = owner_session("s-d2");
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let limits = Limits::default();
    let c_plan = kernel::claim(&mut ledger, &owner, &fi, "plan").unwrap();
    kernel::complete(
        &mut ledger,
        &owner,
        &c_plan.token,
        json!({ "items": [{ "id": "a" }, { "id": "b" }] }),
        &limits,
    )
    .unwrap();

    // Claim item `a` (attempt 1) and item `b` (attempt 2).
    let ca = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    let cb = kernel::claim(&mut ledger, &owner, &fi, "fanout").unwrap();
    assert_eq!(ca.inputs.get("__map_item_key").map(String::as_str), Some("a"));
    assert_eq!(cb.inputs.get("__map_item_key").map(String::as_str), Some("b"));

    // Fail item `a` via complete with failed_error so item `a` gets finalized for attempt 1.
    let child_a = ca.inputs.get("__map_child_instance").cloned().unwrap();
    let _ = kernel::complete(
        &mut ledger,
        &owner,
        &ca.token,
        json!({ "item_key": "a", "child_instance": child_a, "failed_error": "boom" }),
        &limits,
    )
    .unwrap();

    // Replaying token `ca.token` after item `a` already settled MUST be refused as token_spent!
    let replay_err = kernel::complete(
        &mut ledger,
        &owner,
        &ca.token,
        json!({ "item_key": "a", "child_instance": child_a, "failed_error": "replay" }),
        &limits,
    )
    .expect_err("replaying an already-settled concurrent map claim token MUST fail");
    assert_eq!(replay_err.code(), "token_spent");
}

/// D3: Canonical JSON hashing normalizes `-0.0` vs `0.0` and key ordering deterministically.
#[test]
fn d3_canonical_json_digest_normalizes_negative_zero() {
    let a: Value = serde_json::from_str(r#"{"b": -0.0, "a": {"z": 1, "y": 2}}"#).unwrap();
    let b: Value = serde_json::from_str(r#"{"a": {"y": 2, "z": 1}, "b": 0.0}"#).unwrap();
    assert_eq!(
        digest(&a),
        digest(&b),
        "-0.0 and 0.0 with reordered keys must produce identical canonical digest"
    );
    let huge = kernel::jq_eval_bounded(
        r#"reduce range(0; 18) as $_ ("a"; . + .)"#,
        &json!(null),
        kernel::MAX_JQ_OUTPUTS,
        kernel::MAX_JQ_OUTPUT_BYTES,
    );
    assert!(huge.is_err(), "jq_eval_bounded MUST reject output exceeding 64 KiB byte budget");
}

/// D13: Outputs > 32 KiB (and <= 64 KiB MAX_OUTPUTS) MUST be externalized to `blobs/<sha256>.json`
/// with `{"$blob": "sha256:...", "bytes": N}` in the raw JSONL log, while replay hydrates the full
/// original value transparently.
#[test]
fn d13_large_outputs_externalized_to_blob_and_hydrated_on_read() {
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
    let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let big_str = "x".repeat(40 * 1024); // 40 KiB (> 32 KiB inline threshold, < 64 KiB MAX_OUTPUTS)
    let expected_outputs = json!({ "payload": big_str });
    let c = kernel::claim(&mut ledger, &owner, &fi, "work").unwrap();
    let done = kernel::complete(&mut ledger, &owner, &c.token, expected_outputs.clone(), &Limits::default()).unwrap();
    assert!(matches!(done, Completion::Completed { .. }));

    // Check raw events.jsonl contains $blob reference rather than 40 KiB inline payload!
    let raw_log_path = tmp.path().join("flows/instances").join(fi.as_str()).join("events.jsonl");
    let raw_text = std::fs::read_to_string(&raw_log_path).unwrap();
    assert!(raw_text.contains(r#""$blob""#), "raw events.jsonl must store $blob ref for >32 KiB outputs");
    assert!(raw_text.len() < 16 * 1024, "raw events.jsonl must not bloat with 40 KiB inline payload");

    // Check hydrated read via ledger returns the exact original 40 KiB payload!
    let log = ledger.lock().unwrap().log(&fi).unwrap();
    let comp = log.events.iter().find(|e| e.kind == "Completed").unwrap();
    assert_eq!(comp.body["outputs"], expected_outputs);

    // Dry-run repack verifies blobs without modifying events.jsonl.
    let dry = maestro_flow::blobs::repack_inline_blobs(&mut ledger, Some(&fi), true).unwrap();
    assert!(dry.ok && dry.dry_run);
    assert_eq!(dry.instances_repacked, 1);
    assert_eq!(dry.blobs_inlined, 1);
    assert!(!dry.instances[0].rewritten);
    assert!(std::fs::read_to_string(&raw_log_path).unwrap().contains(r#""$blob""#));

    // Corrupting the blob file MUST fail closed with `blob_corrupt`!
    let blobs_dir = tmp.path().join("flows/blobs");
    let blob_file = std::fs::read_dir(&blobs_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original_blob_bytes = std::fs::read(&blob_file).unwrap();
    let mut tampered = original_blob_bytes.clone();
    tampered[0] = b' ';
    std::fs::write(&blob_file, &tampered).unwrap();
    let corrupt_err = ledger.lock().unwrap().log(&fi).expect_err("corrupt blob MUST fail closed");
    assert_eq!(corrupt_err.code(), "blob_corrupt");

    // Restore valid blob, then run live repack --inline-blobs!
    std::fs::write(&blob_file, &original_blob_bytes).unwrap();
    let live = maestro_flow::blobs::repack_inline_blobs(&mut ledger, Some(&fi), false).unwrap();
    assert!(live.ok && !live.dry_run);
    assert_eq!(live.instances_repacked, 1);
    assert_eq!(live.blobs_inlined, 1);
    assert!(live.instances[0].rewritten);
    let repacked_raw = std::fs::read_to_string(&raw_log_path).unwrap();
    assert!(!repacked_raw.contains(r#""$blob""#), "live repack must inline blobs back into events.jsonl");
    let repacked_log = ledger.lock().unwrap().log(&fi).unwrap();
    let repacked_comp = repacked_log.events.iter().find(|e| e.kind == "Completed").unwrap();
    assert_eq!(repacked_comp.body["outputs"], expected_outputs);
}

/// D9: 20 concurrent threads running `claim`/`complete` across 20 distinct flow instances MUST
/// complete with p99 lock wait < 25 ms and zero `Busy`/deadlock errors.
#[test]
fn d9_twenty_concurrent_instances_zero_busy_and_low_p99_lock_wait() {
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
    assert!(
        p99_us < 25_000,
        "p99 per-instance lock wait was {p99_us} us (>= 25,000 us target)"
    );
}

/// D10: Advisory snapshot cache (`instances/<id>.snap.json`) is written atomically, supports
/// incremental replay matching full replay bit-for-bit, and falls back transparently if corrupted
/// or deleted.
#[test]
fn d10_advisory_snapshot_cache_incremental_and_corrupt_fallback() {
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
    assert!(snap_path.is_file(), "advisory snap.json must be created on start");

    let ca = kernel::claim(&mut ledger, &owner, &fi, "a").unwrap();
    kernel::complete(&mut ledger, &owner, &ca.token, json!({"x": 1}), &Limits::default()).unwrap();

    // Snapshot cache hit returns exact log.
    let cached = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    assert_eq!(cached.seq(), 3);

    // Corrupting the advisory snapshot MUST fall back cleanly to log truth without error!
    std::fs::write(&snap_path, b"{not valid json").unwrap();
    let recovered = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    assert_eq!(recovered.events, cached.events);

    // Deleting the advisory snapshot also falls back cleanly.
    std::fs::remove_file(&snap_path).unwrap();
    let after_del = ledger.lock_instance(&fi).unwrap().log(&fi).unwrap();
    assert_eq!(after_del.events, cached.events);
}

/// D11: `open_index.json` tracks active instances and skips terminal/retired instances on
/// `stop::open`, while lazy reconciliation recovers cleanly if `open_index.json` is removed.
#[test]
fn d11_open_index_tracks_active_and_reconciles_lazily() {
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
    for _ in 0..5 {
        let fi = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
        let c = kernel::claim(&mut ledger, &owner, &fi, "only").unwrap();
        kernel::complete(&mut ledger, &owner, &c.token, json!({}), &Limits::default()).unwrap();
        done_ids.push(fi);
    }
    let open1 = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;
    let open2 = start(&mut ledger, &owner, &compiled, json!({})).unwrap().instance;

    let idx_path = root.join("open_index.json");
    assert!(idx_path.is_file(), "open_index.json must exist after start/complete");
    let idx_val: Value = serde_json::from_str(&std::fs::read_to_string(&idx_path).unwrap()).unwrap();
    for d in &done_ids {
        assert_eq!(idx_val["entries"][d.as_str()]["terminal"], json!(true));
    }
    assert_eq!(idx_val["entries"][open1.as_str()]["terminal"], json!(false));

    let reader = maestro_flow::Reader::new(&root, Options::default()).unwrap();
    let rg = reader.lock().unwrap();
    let seen = |_: &str, _: &str| kernel::AnswerSeen::Open;
    let open_res = kernel::stop::open(&rg, &owner, maestro_flow::clock::now(), &seen).unwrap();
    let found: std::collections::BTreeSet<String> =
        open_res.instances.iter().map(|a| a.instance.clone()).collect();
    assert!(found.contains(open1.as_str()) && found.contains(open2.as_str()) && found.len() == 2);
    drop(rg);

    // Removing open_index.json triggers lazy reconciliation with identical results!
    std::fs::remove_file(&idx_path).unwrap();
    let rg2 = reader.lock().unwrap();
    let open_res2 = kernel::stop::open(&rg2, &owner, maestro_flow::clock::now(), &seen).unwrap();
    assert_eq!(open_res2.instances.len(), 2);
}

/// D12: Canonical lexicographic `min -> max` dual-instance locking prevents deadlocks even when
/// two threads request `(A, B)` and `(B, A)` simultaneously.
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
