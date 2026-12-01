//! The Stop-hook gate (BRO-3636; flow kernel spec, "L4: gates"): Claude Code's and Codex's block
//! format, the loop bound, fail-open on each error class, `StopUnblockable` and the fleet alert,
//! `maestro_flow_open`, and the install check. Each guard is mutation-checked in
//! `scripts/mutation-check.sh`. The kernel half (the predicate itself) is `maestro_flow`'s
//! `kernel::stopped`.

use maestro_hosts::{DirectRegistry, DirectSession, SessionLiveness, SurfaceRegistry};
use maestro_mcp::flow::{CLAIM, COMPLETE, NEXT, OPEN, START, STATUS};
use maestro_mcp::stop::{self, Gate, Harness, Outcome};
use maestro_mcp::{Ambient, call_with_hosts};
use maestro_store::{Paths, Store, TreeSource};
use serde_json::{Value, json};
use std::path::PathBuf;

#[test]
fn guard_process_entry() {
    maestro_flow::kernel::guard_entry();
}

/// The Direct sessions the fixture registers, with their launch tokens. `spec-check`'s name reads
/// as a spec word to the asks validator.
const SESSIONS: [(&str, &str); 3] = [("d1", "tok-1"), ("d2", "tok-2"), ("spec-check", "tok-3")];

/// `one`, then `two`, in the work folder.
const RELAY: &str = r#"
flow: relay
version: 1
params: [dir]
workdir: "{{params.dir}}"
nodes:
  one: {class: work, verify: [sh, -c, 'test -f ok']}
  two: {class: pure, run: ['true'], needs: [one]}
"#;

fn git(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap()
}

/// A scratch machine: a workspace with `.broomva/` and an asks ledger whose writer of record is
/// the stub, a work folder, and a Direct registry with two live sessions there.
struct Fx {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    paths: Paths,
    store: Store,
    work: PathBuf,
    hosts: SurfaceRegistry,
}

fn fx() -> Fx {
    maestro_flow::kernel::guard_entry();
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(ws.join(".broomva/asks")).unwrap();
    std::fs::create_dir_all(ws.join("scripts")).unwrap();
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/requests");
    std::fs::copy(fixtures.join("ledger.yaml"), ws.join(".broomva/asks/ledger.yaml")).unwrap();
    std::fs::copy(fixtures.join("ask_ledger_stub.py"), ws.join("scripts/ask_ledger.py")).unwrap();
    for args in [&["init", "-q", "-b", "main"][..], &["add", "."][..], &["commit", "-qm", "seed"][..]] {
        let out = git(&ws, args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let origin = root.join("origin.git");
    assert!(git(&root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]).status.success());
    assert!(git(&ws, &["remote", "add", "origin", origin.to_str().unwrap()]).status.success());
    assert!(git(&ws, &["push", "-q", "origin", "main"]).status.success());
    assert!(git(&ws, &["fetch", "-q", "origin"]).status.success());
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let direct = DirectRegistry::new();
    for (id, token) in SESSIONS {
        direct.register(DirectSession {
            id: id.into(),
            cwd: work.to_string_lossy().into_owned(),
            token: token.into(),
            liveness: SessionLiveness::Live,
            harness: None,
            pending_permissions: vec![],
            parent_id: None,
            pid: None,
            model: None,
            tier: None,
        });
    }
    let mut paths = Paths::under(&root);
    paths.ask_locks = root.join("ask-locks");
    let store = Store::new(paths.clone(), TreeSource::WorkingTree);
    Fx { _tmp: tmp, root, paths, store, work, hosts: SurfaceRegistry::new(None, None, Some(direct)) }
}

fn claude_stop() -> Vec<u8> {
    json!({
        "session_id": "abc123", "transcript_path": "/tmp/t.jsonl", "cwd": "/tmp", "permission_mode": "default",
        "hook_event_name": "Stop", "stop_hook_active": false, "last_assistant_message": "Done.",
    })
    .to_string()
    .into_bytes()
}

/// Codex 0.164's `stop.command.input`, every required field.
fn codex_stop() -> Vec<u8> {
    json!({
        "cwd": "/tmp", "hook_event_name": "Stop", "last_assistant_message": "Done.", "model": "gpt",
        "permission_mode": "bypassPermissions", "session_id": "01a1", "stop_hook_active": false,
        "transcript_path": null, "turn_id": "01a2",
    })
    .to_string()
    .into_bytes()
}

impl Fx {
    fn call(&self, tool: &str, args: Value) -> Value {
        call_with_hosts(&self.store, &self.hosts, tool, args).unwrap_or_else(|e| panic!("{tool}: {}", e.message))
    }

    fn claim_of(&self, id: &str) -> Value {
        let token = SESSIONS.iter().find(|(s, _)| *s == id).map_or("", |(_, t)| t);
        json!({ "token": token, "cwd": self.work })
    }

    fn as_(&self, id: &str, mut args: Value) -> Value {
        args["session"] = json!(format!("direct:-/{id}"));
        for (k, v) in self.claim_of(id).as_object().unwrap() {
            args[k] = v.clone();
        }
        args
    }

    fn begin(&self, id: &str) -> String {
        let v = self.call(START, self.as_(id, json!({ "definition": RELAY, "params": { "dir": self.work } })));
        assert_eq!(v["ok"], true, "{v}");
        v["instance"].as_str().unwrap().to_string()
    }

    fn gate_as(&self, id: &str, harness: Harness, input: &[u8]) -> Outcome {
        self.gate_with(id, harness, false, input)
    }

    fn gate_with(&self, id: &str, harness: Harness, cannot_block: bool, input: &[u8]) -> Outcome {
        self.gate_into(id, harness, cannot_block, "ledger.yaml", input)
    }

    fn gate_into(&self, id: &str, harness: Harness, cannot_block: bool, ledger: &str, input: &[u8]) -> Outcome {
        let gate = Gate { harness, cannot_block, session: Some(format!("direct:-/{id}")), alert_ledger: ledger.into() };
        stop::gate(&self.paths, &self.hosts, Ambient::Shared, &self.claim_of(id), &gate, input)
    }

    fn events(&self, fi: &str) -> Vec<Value> {
        let log = self.root.join("workspace/.broomva/flows/instances").join(fi).join("events.jsonl");
        std::fs::read_to_string(log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn ledger(&self) -> String {
        let ws = self.root.join("workspace");
        let result = git(&ws, &["show", "refs/remotes/origin/maestro/ledger:.broomva/asks/ledger.yaml"]);
        if result.status.success() {
            String::from_utf8(result.stdout).unwrap()
        } else {
            std::fs::read_to_string(ws.join(".broomva/asks/ledger.yaml")).unwrap()
        }
    }
}

fn kinds(events: &[Value]) -> Vec<String> {
    events.iter().map(|e| e["kind"].as_str().unwrap().to_string()).collect()
}

/// The refusal a harness reads: exactly `decision` and `reason`.
fn refusal(out: &Outcome) -> String {
    assert!(out.blocked, "{out:?}");
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["decision", "reason"], "{v}");
    assert_eq!(v["decision"], "block");
    v["reason"].as_str().unwrap().to_string()
}

fn allowed(out: &Outcome) {
    assert!(!out.blocked, "{out:?}");
    assert_eq!(out.stdout, "{}");
}

#[test]
fn a_claude_stop_over_work_is_refused_with_the_next_step() {
    let f = fx();
    let fi = f.begin("d1");
    let reason = refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    assert!(reason.contains(&format!("Instance {fi} (relay@1)")), "{reason}");
    assert!(
        reason.contains(&format!(
            "node one is enabled: claim it with `maestro flow claim --instance {fi} --node-id one`"
        )),
        "{reason}"
    );
}

#[test]
fn a_codex_stop_over_work_is_refused_in_codexs_format() {
    let f = fx();
    let fi = f.begin("d1");
    let reason = refusal(&f.gate_as("d1", Harness::Codex, &codex_stop()));
    assert!(reason.contains(&fi), "{reason}");
}

#[test]
fn a_stop_with_no_work_of_its_own_goes_through() {
    let f = fx();
    // Another session's instance is not this one's to finish.
    let theirs = f.begin("d2");
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    // A finished instance holds nothing either.
    std::fs::write(f.work.join("ok"), "").unwrap();
    for node in ["one", "two"] {
        let c = f.call(CLAIM, f.as_("d2", json!({ "instance": theirs, "node_id": node })));
        let done = f.call(COMPLETE, f.as_("d2", json!({ "claim_token": c["claim_token"] })));
        assert_eq!(done["ok"], true, "{done}");
    }
    allowed(&f.gate_as("d2", Harness::Claude, &claude_stop()));
}

#[test]
fn the_fourth_stop_at_one_position_goes_through_recorded_and_alerted() {
    let f = fx();
    let fi = f.begin("d1");
    for n in 1..=3 {
        assert!(f.gate_as("d1", Harness::Claude, &claude_stop()).blocked, "refusal {n}");
    }
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    allowed(&out);
    let events = f.events(&fi);
    assert_eq!(kinds(&events), ["Started", "StopUnblockable"]);
    let body = &events[1]["body"];
    assert_eq!(
        (&body["reason"], &body["harness"], &body["open_instances"]),
        (&json!("no_progress"), &json!("claude"), &json!([fi]))
    );
    assert_eq!(out.recorded, [(fi.clone(), 2)]);
    // The alert is an ask in the owner's ledger, filed once.
    assert_eq!(out.alerts.len(), 1, "{out:?}");
    let id = &out.alerts[0];
    assert!(id.starts_with("stop-gate-"), "{id}");
    let ledger = f.ledger();
    assert!(ledger.contains(&format!("id: \"{id}\"")), "{ledger}");
    assert!(ledger.contains(stop::LEFT_WORK), "{ledger}");
    // `status` reports it.
    let status = f.call(STATUS, json!({ "instance": fi }));
    assert_eq!(status["status"]["stop_unblockable"].as_array().unwrap().len(), 1, "{status}");
    // The gate's own record does not re-arm it.
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    assert_eq!(f.events(&fi).len(), 2);
}

#[test]
fn released_instance_stays_released_and_other_work_is_reported() {
    let f = fx();
    let first = f.begin("d1");
    for _ in 0..3 {
        refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    }
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    let second = f.begin("d1");
    let reason = refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    assert!(reason.contains(&second), "{reason}");
    assert!(!reason.contains(&first), "{reason}");
}

#[test]
fn released_instance_rearms_after_a_new_event() {
    let f = fx();
    let fi = f.begin("d1");
    for _ in 0..3 {
        refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    }
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    let claim = f.call(CLAIM, f.as_("d1", json!({ "instance": fi, "node_id": "one" })));
    assert_eq!(claim["ok"], true, "{claim}");
    let reason = refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    assert!(reason.contains(&fi), "{reason}");
}

#[test]
fn progress_starts_the_count_again() {
    let f = fx();
    let fi = f.begin("d1");
    for _ in 0..3 {
        assert!(f.gate_as("d1", Harness::Claude, &claude_stop()).blocked);
    }
    // A claim moves the instance: the next stops are refused again, three times.
    f.call(CLAIM, f.as_("d1", json!({ "instance": fi, "node_id": "one" })));
    for n in 1..=3 {
        let reason = refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
        assert!(reason.contains("you hold a live claim on node one"), "{n}: {reason}");
    }
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
}

#[test]
fn a_harness_that_cannot_block_records_once_and_alerts_once() {
    let f = fx();
    let fi = f.begin("d1");
    let out = f.gate_with("d1", Harness::Codex, true, &codex_stop());
    allowed(&out);
    assert_eq!(kinds(&f.events(&fi)), ["Started", "StopUnblockable"]);
    assert_eq!(f.events(&fi)[1]["body"]["reason"], "harness_cannot_block");
    assert_eq!(out.alerts.len(), 1);
    // Nothing moved since: no second record, and the same alert, filed before, not a second one.
    let again = f.gate_with("d1", Harness::Codex, true, &codex_stop());
    allowed(&again);
    assert!(again.recorded.is_empty(), "{again:?}");
    assert_eq!(again.alerts, out.alerts);
    assert!(again.notes.iter().any(|n| n.contains("was filed before")), "{again:?}");
    assert_eq!(f.events(&fi).len(), 2);
    assert_eq!(f.ledger().matches(&format!("id: \"{}\"", out.alerts[0])).count(), 1);
}

/// A record whose alert was not filed (its ledger did not take it) is alerted by the next stop at
/// the same position, which finds the record already there.
#[test]
fn an_alert_that_failed_after_its_record_is_filed_by_the_next_stop() {
    let f = fx();
    let fi = f.begin("d1");
    let out = f.gate_into("d1", Harness::Codex, true, "missing.yaml", &codex_stop());
    allowed(&out);
    assert_eq!(out.recorded, [(fi.clone(), 2)]);
    assert!(out.alerts.is_empty() && out.notes.iter().any(|n| n.contains("the alert was not filed")), "{out:?}");
    let again = f.gate_with("d1", Harness::Codex, true, &codex_stop());
    allowed(&again);
    assert!(again.recorded.is_empty(), "only new records are recorded: {again:?}");
    assert_eq!(again.alerts.len(), 1, "{again:?}");
    let ledger = f.ledger();
    assert!(ledger.contains(&format!("id: \"{}\"", again.alerts[0])), "{ledger}");
    assert!(ledger.contains(&format!("{fi} (event 2)")), "{ledger}");
    assert_eq!(f.events(&fi).len(), 2);
}

/// A record that could not be appended still lets the stop through, and the alert names it.
#[test]
fn a_record_that_failed_is_still_alerted() {
    let f = fx();
    let fi = f.begin("d1");
    let log = f.root.join("workspace/.broomva/flows/instances").join(&fi).join("events.jsonl");
    std::fs::set_permissions(&log, std::os::unix::fs::PermissionsExt::from_mode(0o444)).unwrap();
    let out = f.gate_with("d1", Harness::Codex, true, &codex_stop());
    std::fs::set_permissions(&log, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    allowed(&out);
    assert!(out.recorded.is_empty(), "{out:?}");
    assert_eq!(f.events(&fi).len(), 1, "nothing was appended");
    assert_eq!(out.alerts.len(), 1, "{out:?}");
    assert!(
        out.notes
            .iter()
            .any(|n| n.starts_with(&format!("maestro stop-gate: StopUnblockable was not recorded on {fi} (io:"))),
        "{out:?}"
    );
    let ledger = f.ledger();
    assert!(ledger.contains(&format!("StopUnblockable could not be recorded on: {fi} (io)")), "{ledger}");
}

/// Each error class lets the stop through, says why, and files the alert when it can.
#[test]
fn the_gate_fails_open() {
    // Standard input that is not a Stop hook's.
    let f = fx();
    f.begin("d1");
    for input in [&b"not json"[..], br#"{"hook_event_name": "PreToolUse"}"#, b"[]"] {
        let out = f.gate_as("d1", Harness::Claude, input);
        allowed(&out);
        assert!(out.notes.iter().any(|n| n.contains("input_malformed") && n.contains("fails open")), "{out:?}");
    }
    let out = f.gate_as("d1", Harness::Claude, b"{}");
    assert_eq!(out.alerts.len(), 1, "the alert is filed once a day: {out:?}");
    assert!(out.notes.iter().any(|n| n.contains("was filed before")), "{out:?}");
    assert!(f.ledger().contains(stop::UNCHECKED));

    // A session that does not verify.
    let gate = Gate {
        harness: Harness::Claude,
        cannot_block: false,
        session: Some("direct:-/d1".into()),
        alert_ledger: "ledger.yaml".into(),
    };
    let wrong = json!({ "token": "tok-2", "cwd": f.work });
    let out = stop::gate(&f.paths, &f.hosts, Ambient::Shared, &wrong, &gate, &claude_stop());
    allowed(&out);
    assert!(out.notes.iter().any(|n| n.contains("caller_refused")), "{out:?}");

    // An instance whose log does not read.
    let f = fx();
    let fi = f.begin("d2");
    let log = f.root.join("workspace/.broomva/flows/instances").join(&fi).join("events.jsonl");
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str("{\"torn\n");
    std::fs::write(&log, text).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    allowed(&out);
    assert!(out.notes.iter().any(|n| n.contains("instances_unread") && n.contains("fails open")), "{out:?}");
    assert!(out.notes.iter().any(|n| n.contains(&format!("{fi} (chain_broken)"))), "{out:?}");
    assert_eq!(out.alerts.len(), 1, "{out:?}");

    // A ledger that does not open.
    let f = fx();
    f.begin("d1");
    std::fs::remove_file(f.root.join("workspace/.broomva/flows/EPOCH")).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    allowed(&out);
    assert!(out.notes.iter().any(|n| n.contains("fails open")), "{out:?}");

    // Refusal counts that do not read: the session's count file is a folder.
    let f = fx();
    f.begin("d1");
    let counts = f.root.join("workspace/.broomva/flows/stop-gate");
    assert!(f.gate_as("d1", Harness::Claude, &claude_stop()).blocked);
    let file = std::fs::read_dir(&counts).unwrap().next().unwrap().unwrap().path();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    let reason = refusal(&out);
    assert!(reason.contains("unreadable") && reason.contains("stop-gate"), "{reason}");
    assert!(out.notes.iter().any(|n| n.contains("saved as")), "{out:?}");

    // Refusal counts that cannot be written: their folder takes no new file (the count and its lock
    // were made by a first stop, so they still open).
    let f = fx();
    f.begin("d1");
    let counts = f.root.join("workspace/.broomva/flows/stop-gate");
    assert!(f.gate_as("d1", Harness::Claude, &claude_stop()).blocked);
    std::fs::set_permissions(&counts, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    std::fs::set_permissions(&counts, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    allowed(&out);
    assert!(out.notes.iter().any(|n| n.starts_with("maestro stop-gate: refusals_unwritten:")), "{out:?}");
}

#[test]
fn stdin_past_its_bound_is_not_read_as_a_stop() {
    let f = fx();
    f.begin("d1");
    let mut input = br#"{"hook_event_name": "Stop"}"#.to_vec();
    assert!(f.gate_as("d1", Harness::Claude, &input).blocked);
    input.resize(stop::MAX_INPUT + 1, b' ');
    let out = f.gate_as("d1", Harness::Claude, &input);
    allowed(&out);
    assert!(out.notes.iter().any(|n| n.contains("input_malformed")), "{out:?}");
}

#[test]
fn no_session_and_no_ledger_are_no_flow_at_all() {
    let f = fx();
    let gate =
        Gate { harness: Harness::Claude, cannot_block: false, session: None, alert_ledger: "ledger.yaml".into() };
    let out = stop::gate(&f.paths, &f.hosts, Ambient::Shared, &json!({}), &gate, &claude_stop());
    allowed(&out);
    assert!(out.alerts.is_empty());
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    allowed(&out);
    assert!(out.alerts.is_empty() && out.notes.iter().any(|n| n.contains("no flow ledger")), "{out:?}");
}

#[test]
fn open_and_next_carry_the_gates_own_judgment() {
    let f = fx();
    let fi = f.begin("d1");
    let open = f.call(OPEN, f.as_("d1", json!({})));
    assert_eq!((&open["ok"], &open["refuses_stop"]), (&json!(true), &json!(true)), "{open}");
    let listed = &open["open"]["instances"][0];
    assert_eq!(listed["instance"], json!(fi));
    let next = f.call(NEXT, json!({ "instance": fi }));
    assert_eq!(next["work"], listed["work"], "{next}");
    assert_eq!(next["waiting"], listed["waiting"]);
    assert_eq!(
        next["work"][0],
        json!({ "kind": "node", "node": "one", "class": "work", "iteration": {}, "held": false })
    );
    let status = f.call(STATUS, json!({ "instance": fi }));
    assert_eq!(status["work"], listed["work"]);
    // Another session owns none of it; an unverified one is refused.
    let theirs = f.call(OPEN, f.as_("d2", json!({})));
    assert_eq!((&theirs["refuses_stop"], &theirs["open"]["instances"]), (&json!(false), &json!([])));
    let unverified = f.call(OPEN, json!({ "session": "paseo:-/nobody" }));
    assert_eq!(unverified["code"], "caller_unverified", "{unverified}");
    // An unsigned T3 claim from a process with no thread variable (BRO-3846, attributed mode).
    let unattributed = f.call(OPEN, json!({ "session": "t3:-/nobody" }));
    assert_eq!(unattributed["code"], "attribution_missing", "{unattributed}");
}

#[test]
fn the_install_check_reads_the_harness_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let hook = |command: &str| json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": command, "timeout": 60 }] }] } });
    let path = tmp.path().join("settings.json");
    let write = |v: Value| std::fs::write(&path, v.to_string()).unwrap();

    write(hook("/usr/local/bin/maestro flow stop-gate --harness claude"));
    let i = stop::check_install(Harness::Claude, &path);
    assert!(i.wired, "{i:?}");
    assert_eq!(i.commands, ["/usr/local/bin/maestro flow stop-gate --harness claude"]);
    write(hook("'/tmp/a directory/maestro' flow stop-gate --harness claude | tee -a '/tmp/a directory/hook'"));
    assert!(stop::check_install(Harness::Claude, &path).wired);
    write(hook("'/tmp/an'\"'\"'other directory/maestro' flow stop-gate --harness claude"));
    assert!(stop::check_install(Harness::Claude, &path).wired);
    write(hook("$HOME/.local/bin/maestro flow stop-gate --harness claude"));
    assert!(stop::check_install(Harness::Claude, &path).wired);
    write(hook("${HOME}/.local/bin/maestro flow stop-gate --harness claude"));
    assert!(stop::check_install(Harness::Claude, &path).wired);
    write(hook("env FOO_1=bar _BAR=2 maestro flow stop-gate --harness claude"));
    assert!(stop::check_install(Harness::Claude, &path).wired);
    write(hook("'/tmp/a directory/maestro flow stop-gate --harness claude"));
    assert!(!stop::check_install(Harness::Claude, &path).wired);
    write(hook("maestro flow stop-gate --harness claude '"));
    assert!(!stop::check_install(Harness::Claude, &path).wired);
    write(hook("/usr/local/bin/maestro flow stop-gate --harness claude"));
    // Wired for Claude is not wired for Codex.
    assert!(!stop::check_install(Harness::Codex, &path).wired);
    write(hook("maestro flow stop-gate --harness=codex"));
    let i = stop::check_install(Harness::Codex, &path);
    assert!(i.wired && i.detail.contains("trusted"), "{i:?}");
    for not in [
        "maestro flow next --harness claude",
        "echo maestro flow stop-gate --harness claude",
        "maestro --help | echo flow stop-gate --harness claude",
        "maestro flow stop-gate --harness claude | true",
        "maestro --help || echo flow stop-gate --harness claude",
        "maestro --help & echo flow stop-gate --harness claude",
        "maestro --help && echo flow stop-gate --harness claude",
        "maestro version; echo flow stop-gate --harness claude",
        "maestro --help\necho flow stop-gate --harness claude",
        "maestro flow stop-gate --harness claude > /tmp/x",
        "maestro flow stop-gate --harness claude < /tmp/x",
        "maestro$(true) flow stop-gate --harness claude",
        "$((1)) maestro flow stop-gate --harness claude",
        "maestro flow stop-gate --harness claude $(true)",
        "maestro flow stop-gate --harness claude $1",
        "maestro flow stop-gate --harness claude `true`",
        "(maestro flow stop-gate --harness claude)",
        "maestro flow stop-gate --harness claude (true)",
        "'FOO=bar baz' maestro flow stop-gate --harness claude",
        "1FOO=bar maestro flow stop-gate --harness claude",
        "FOO-BAR=bar maestro flow stop-gate --harness claude",
        "maestro flow stop-gate --check-install --harness claude",
        "maestro flow stop-gate --check-install=true --harness claude",
        "maestro flow stop-gate --check-install=false --harness claude",
    ] {
        write(hook(not));
        assert!(!stop::check_install(Harness::Claude, &path).wired, "{not}");
    }
    write(
        json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "prompt", "command": "maestro flow stop-gate --harness claude" }] }] } }),
    );
    assert!(!stop::check_install(Harness::Claude, &path).wired);
    assert!(!stop::check_install(Harness::Claude, &tmp.path().join("none.json")).wired);
}

#[test]
fn an_alert_is_an_ask_the_validator_of_record_takes() {
    let ask = stop::alert_ask("stop-gate-0123456789ab", stop::LEFT_WORK, "words");
    for headline in [stop::LEFT_WORK, stop::UNCHECKED] {
        assert!(headline.ends_with('?') && headline.chars().count() <= 100, "{headline}");
    }
    let options = ask["options"].as_array().unwrap();
    assert_eq!(options.iter().filter(|o| o["recommended"] == true).count(), 1);
    for rung in ask["exhausted"].as_array().unwrap() {
        let label = rung.as_str().unwrap().split(':').next().unwrap();
        assert!(["read", "preauth", "delegate", "reroute", "loop", "default"].contains(&label), "{rung}");
    }
    for key in [
        "id",
        "ask",
        "class",
        "gates",
        "exhausted",
        "blocking",
        "preanswerable",
        "headline",
        "stakes",
        "why_you",
        "default",
    ] {
        assert!(ask.contains_key(key), "{key}");
    }
    assert_eq!(stop::alert_id("x"), stop::alert_id("x"));
    assert_ne!(stop::alert_id("x"), stop::alert_id("y"));
}

/// An instance that does not read is reported even when another has work: the gate refuses the
/// stop over the work, names the unread instance in its reason, notes it and alerts it.
#[test]
fn an_unread_instance_beside_work_is_still_reported() {
    let f = fx();
    let mine = f.begin("d1");
    let broken = f.begin("d2");
    let log = f.root.join("workspace/.broomva/flows/instances").join(&broken).join("events.jsonl");
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str("{\"torn\n");
    std::fs::write(&log, text).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    let reason = refusal(&out);
    assert!(reason.contains(&format!("Instance {mine}")), "{reason}");
    assert!(reason.contains(&format!("Maestro could not read {broken} (chain_broken)")), "{reason}");
    assert!(out.notes.iter().any(|n| n.contains("instances_unread") && n.contains(&broken)), "{out:?}");
    assert_eq!(out.alerts.len(), 1, "{out:?}");
    assert!(f.ledger().contains(&broken), "the alert names it");
}

/// The ledger's write lock held past the gate's wait, while counts are taken, lets the stop
/// through, noted and alerted. The root directory's own lock is what a writer takes after the lock
/// file, so holding it leaves the reads free and stops only the count.
#[test]
fn a_count_lock_held_too_long_fails_open() {
    let f = fx();
    f.begin("d1");
    let root = std::fs::File::open(f.root.join("workspace/.broomva/flows")).unwrap();
    root.lock().unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    root.unlock().unwrap();
    allowed(&out);
    assert!(
        out.notes.iter().any(|n| n.starts_with("maestro stop-gate: refusals_busy:") && n.contains("fails open")),
        "{out:?}"
    );
    assert_eq!(out.alerts.len(), 1, "{out:?}");
}

/// Counts are written only through this host's writer: a ledger bound to another host is refused
/// before anything is written, and the stop goes through, alerted.
#[test]
fn a_ledger_of_another_host_is_not_written() {
    let f = fx();
    f.begin("d1");
    let flows = f.root.join("workspace/.broomva/flows");
    std::fs::write(flows.join("HOST"), "elsewhere\n").unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    allowed(&out);
    assert!(out.notes.iter().any(|n| n.contains("foreign_host") && n.contains("fails open")), "{out:?}");
    assert_eq!(out.alerts.len(), 1, "{out:?}");
    assert!(!flows.join("stop-gate").exists());
    assert!(!f.root.join("workspace/.broomva/flows.stop-gate").exists());
}

/// A ledger moved or archived is not "no ledger": the gate cannot read it, so the stop goes
/// through, noted and alerted.
#[test]
fn a_moved_or_archived_ledger_fails_open_alerted() {
    let f = fx();
    f.begin("d1");
    let broomva = f.root.join("workspace/.broomva");
    std::fs::rename(broomva.join("flows"), broomva.join("flows.moved")).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    allowed(&out);
    assert!(out.notes.iter().any(|n| n.contains("root_moved") && n.contains("fails open")), "{out:?}");
    assert_eq!(out.alerts.len(), 1, "{out:?}");

    let f = fx();
    f.begin("d1");
    let broomva = f.root.join("workspace/.broomva");
    let opts = maestro_flow::Options::default();
    maestro_flow::operator::archive(&broomva.join("flows"), &f.root.join("archive"), &opts).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    allowed(&out);
    // The ledger reads an archived root as moved (its marker stands where it was).
    assert!(out.notes.iter().any(|n| n.contains("root_moved") && n.contains("fails open")), "{out:?}");
    assert_eq!(out.alerts.len(), 1, "{out:?}");
}

/// An alert about a session whose name reads as a spec word still files: it carries a summary,
/// which the asks validator requires then.
#[test]
fn an_alert_whose_words_read_as_a_spec_still_files() {
    let f = fx();
    let fi = f.begin("spec-check");
    let out = f.gate_with("spec-check", Harness::Codex, true, &codex_stop());
    allowed(&out);
    assert_eq!(out.recorded, [(fi, 2)]);
    assert_eq!(out.alerts.len(), 1, "{out:?}");
    assert!(f.ledger().contains("direct:-/spec-check"));
}

#[test]
fn an_alerts_id_does_not_depend_on_the_order_its_records_were_found() {
    let (a, b) = (("fi_a".to_string(), 3), ("fi_b".to_string(), 7));
    assert_eq!(stop::unblockable_key(&[a.clone(), b.clone()]), stop::unblockable_key(&[b, a]));
}

#[test]
fn a_settings_file_past_its_bound_is_not_read() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("settings.json");
    let hook = json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "maestro flow stop-gate --harness claude" }] }] } });
    let mut text = hook.to_string();
    assert!(stop::check_install(Harness::Claude, &path).detail.contains("does not read"));
    std::fs::write(&path, &text).unwrap();
    assert!(stop::check_install(Harness::Claude, &path).wired);
    text.push_str(&" ".repeat(stop::MAX_INPUT));
    std::fs::write(&path, &text).unwrap();
    let i = stop::check_install(Harness::Claude, &path);
    assert!(!i.wired && i.detail.contains("over"), "{i:?}");
}

/// A stop with no readable work clears the session's counts even when an instance beside it does
/// not read, so that instance, read again with work at the same position, takes three fresh
/// refusals before its stop goes through.
#[test]
fn an_unread_only_stop_clears_the_counts() {
    let f = fx();
    let fi = f.begin("d1");
    for n in 1..=2 {
        assert!(f.gate_as("d1", Harness::Claude, &claude_stop()).blocked, "refusal {n}");
    }
    let log = f.root.join("workspace/.broomva/flows/instances").join(&fi).join("events.jsonl");
    let whole = std::fs::read_to_string(&log).unwrap();
    std::fs::write(&log, format!("{whole}{{\"torn\n")).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    allowed(&out);
    assert!(out.notes.iter().any(|n| n.contains("instances_unread") && n.contains("fails open")), "{out:?}");
    assert_eq!(out.alerts.len(), 1, "the unread instance is still alerted: {out:?}");
    std::fs::write(&log, whole).unwrap();
    for n in 1..=3 {
        assert!(f.gate_as("d1", Harness::Claude, &claude_stop()).blocked, "fresh refusal {n}");
    }
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
}

#[test]
fn flow_open_matches_status_for_missing_roots() {
    let f = fx();
    let check = |expected: &str| {
        let open = f.call(OPEN, f.as_("d1", json!({})));
        let status = f.call(STATUS, json!({ "instance": "fi_x" }));
        assert_eq!(open["code"], expected, "{open}");
        assert_eq!(status["code"], expected, "{status}");
    };
    check("no_ledger");
    f.begin("d1");
    let parent = f.root.join("workspace/.broomva");
    std::fs::rename(parent.join("flows"), parent.join("flows.moved")).unwrap();
    check("root_moved");
    let epoch = std::fs::read_to_string(parent.join("flows.moved/EPOCH")).unwrap();
    std::fs::rename(parent.join("flows.moved"), parent.join(format!(".flows.genesis-{}", epoch.trim()))).unwrap();
    check("genesis_incomplete");
}

#[test]
fn a_shared_lock_held_too_long_fails_open_with_refusals_busy() {
    let f = fx();
    f.begin("d1");
    let lock =
        std::fs::OpenOptions::new().read(true).write(true).open(f.root.join("workspace/.broomva/flows.lock")).unwrap();
    lock.lock().unwrap();
    let start = std::time::Instant::now();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    let elapsed = start.elapsed();
    lock.unlock().unwrap();
    allowed(&out);
    assert!(
        out.notes.iter().any(|n| n.starts_with("maestro stop-gate: refusals_busy:") && n.contains("fails open")),
        "{out:?}"
    );
    assert_eq!(out.alerts.len(), 1, "{out:?}");
    assert!(elapsed < std::time::Duration::from_secs(8), "waited {elapsed:?}");
}

#[test]
fn corrupt_and_truncated_counts_are_quarantined_and_bounded() {
    for bad in ["not json", "{\"session\":"] {
        let f = fx();
        f.begin("d1");
        refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
        let dir = f.root.join("workspace/.broomva/flows/stop-gate");
        let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        std::fs::write(&file, bad).unwrap();
        let out = f.gate_as("d1", Harness::Claude, &claude_stop());
        let reason = refusal(&out);
        assert!(
            reason.contains("unreadable") && reason.contains("stop-gate/") && reason.contains("saved aside"),
            "{reason}"
        );
        assert!(out.notes.iter().any(|n| n.contains("corrupt") && n.contains("saved as")), "{out:?}");
        assert_eq!(out.alerts.len(), 1);
        assert!(
            std::fs::read_dir(&dir).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains(".corrupt."))
        );
        for _ in 0..2 {
            refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
        }
        allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    }
}

#[test]
fn unreadable_count_variants_are_quarantined_and_bounded() {
    for kind in ["directory", "symlink", "too_large"] {
        let f = fx();
        f.begin("d1");
        refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
        let dir = f.root.join("workspace/.broomva/flows/stop-gate");
        let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        std::fs::remove_file(&file).unwrap();
        match kind {
            "directory" => std::fs::create_dir(&file).unwrap(),
            "symlink" => std::os::unix::fs::symlink("missing", &file).unwrap(),
            _ => std::fs::write(&file, vec![b'x'; (1 << 20) + 1]).unwrap(),
        }
        let out = f.gate_as("d1", Harness::Claude, &claude_stop());
        assert!(refusal(&out).contains("saved aside"), "{kind}: {out:?}");
        assert_eq!(out.alerts.len(), 1, "{kind}");
        for _ in 0..2 {
            refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
        }
        allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    }
}

#[test]
fn quarantine_failure_fails_open_and_alerts() {
    use std::os::unix::fs::PermissionsExt;
    if std::process::Command::new("id").arg("-u").output().unwrap().stdout == b"0\n" {
        return;
    }
    let f = fx();
    f.begin("d1");
    refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    let dir = f.root.join("workspace/.broomva/flows/stop-gate");
    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    std::fs::write(&file, "broken").unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let out = f.gate_as("d1", Harness::Claude, &claude_stop());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    allowed(&out);
    assert!(
        out.notes
            .iter()
            .any(|n| n.contains("quarantine failed") && n.contains(file.file_name().unwrap().to_str().unwrap())),
        "{out:?}"
    );
    assert_eq!(out.alerts.len(), 1, "{out:?}");
}

#[test]
fn repeated_quarantines_are_bounded_and_share_an_alert() {
    let f = fx();
    f.begin("d1");
    refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    let dir = f.root.join("workspace/.broomva/flows/stop-gate");
    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let mut alert = None;
    let mut oldest = None;
    for n in 0..6 {
        std::fs::write(&file, format!("broken {n}")).unwrap();
        let out = f.gate_as("d1", Harness::Claude, &claude_stop());
        refusal(&out);
        assert_eq!(out.alerts.len(), 1, "{out:?}");
        if let Some(id) = &alert {
            assert_eq!(id, &out.alerts[0]);
        }
        alert = Some(out.alerts[0].clone());
        let count = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".corrupt."))
            .count();
        assert_eq!(count, (n + 1).min(maestro_flow::kernel::stop::MAX_QUARANTINED), "round {n}");
        if n == 0 {
            let path = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.to_string_lossy().contains(".corrupt."))
                .unwrap();
            let times = std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH);
            std::fs::File::open(&path).unwrap().set_times(times).unwrap();
            oldest = Some(path);
        }
        if n == maestro_flow::kernel::stop::MAX_QUARANTINED {
            assert!(!oldest.as_ref().unwrap().exists(), "oldest quarantine remains");
        }
    }
}

#[test]
fn release_is_pruned_when_instance_finishes() {
    let f = fx();
    let fi = f.begin("d1");
    for _ in 0..3 {
        refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    }
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    let dir = f.root.join("workspace/.broomva/flows/stop-gate");
    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    assert!(std::fs::read_to_string(&file).unwrap().contains(&fi));
    std::fs::write(f.work.join("ok"), "").unwrap();
    for node in ["one", "two"] {
        let c = f.call(CLAIM, f.as_("d1", json!({ "instance": fi, "node_id": node })));
        let done = f.call(COMPLETE, f.as_("d1", json!({ "claim_token": c["claim_token"] })));
        assert_eq!(done["ok"], true, "{done}");
    }
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    assert!(!std::fs::read_to_string(&file).unwrap().contains(&fi));
}

#[test]
fn release_is_pruned_while_other_work_remains() {
    let f = fx();
    let fi = f.begin("d1");
    for _ in 0..3 {
        refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    }
    allowed(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    let dir = f.root.join("workspace/.broomva/flows/stop-gate");
    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    std::fs::write(f.work.join("ok"), "").unwrap();
    for node in ["one", "two"] {
        let c = f.call(CLAIM, f.as_("d1", json!({ "instance": fi, "node_id": node })));
        let done = f.call(COMPLETE, f.as_("d1", json!({ "claim_token": c["claim_token"] })));
        assert_eq!(done["ok"], true, "{done}");
    }
    let other = f.begin("d1");
    let reason = refusal(&f.gate_as("d1", Harness::Claude, &claude_stop()));
    assert!(reason.contains(&other));
    let counts = std::fs::read_to_string(&file).unwrap();
    assert!(!counts.contains(&fi) && counts.contains(&other), "{counts}");
}
