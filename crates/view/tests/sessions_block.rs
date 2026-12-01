//! Verifies War-Room `sessions` block catalog validation and fail-closed rendering in `maestro-view`.

use maestro_store::{Paths, Store, TreeSource};
use maestro_view::catalog::validate;
use serde_json::json;
use tempfile::TempDir;

#[test]
fn sessions_block_validates_and_renders_fail_closed_card() {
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
    assert!(
        rendered.html.contains(r#"data-kind="sessions""#),
        "rendered HTML must include War-Room sessions card: {}",
        rendered.html
    );
    assert!(
        rendered.html.contains("War-Room Sessions"),
        "rendered HTML must include War-Room Sessions title: {}",
        rendered.html
    );
}
