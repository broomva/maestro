//! Verifies War-Room `sessions` block catalog validation and deterministic fail-closed rendering.

use maestro_store::{Paths, Store, TreeSource};
use maestro_view::catalog::validate;
use maestro_view::render::render_sessions_for_url;
use serde_json::json;
use tempfile::TempDir;

#[test]
fn sessions_block_validates_and_fails_closed_when_broker_unreachable() {
    let tmp = TempDir::new().unwrap();
    let store = Store::new(Paths::under(tmp.path()), TreeSource::WorkingTree);
    let spec = json!({
        "root": "s1",
        "blocks": {
            "s1": { "type": "sessions" }
        }
    });
    let validated = validate(&spec).unwrap();
    assert!(validated.drops.is_empty(), "sessions block must validate cleanly: {:?}", validated.drops);
    let rendered = maestro_view::render(&store, &validated);
    assert!(rendered.html.contains("War-Room Sessions"), "missing War-Room Sessions title");

    // Deterministic fail-closed check against a guaranteed-missing Unix socket (independent of host env)
    let missing = tmp.path().join("does-not-exist.sock");
    let html = render_sessions_for_url("s1", &format!("unix://{}", missing.display())).into_string();
    assert!(html.contains(r#"data-kind="sessions""#), "missing sessions kind: {html}");
    assert!(html.contains(r#"data-state="unavailable""#), "missing fail-closed unavailable state: {html}");
    assert!(html.contains(">?<"), "fail-closed sessions card must display '?' count: {html}");
}
