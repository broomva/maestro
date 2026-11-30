//! Advisory open-instance index (`open_index.json`) guarded by `index.lock` (Wave 0 D11).
//!
//! Avoids scanning and replaying every historical `instances/*/events.jsonl` on `stop::open` /
//! `list_open`. Updated atomically under `index.lock` (<1 ms) on `start`, `Adopted`, `Retired`,
//! and terminal completion; reconciled lazily on read whenever missing, corrupt, or stale
//! relative to the `instances/` directory's stat key.

use crate::at::Dir;
use crate::clock;
use crate::error::Result;
use crate::ids::InstanceId;
use crate::layout::{INDEX_LOCK, INSTANCES, OPEN_INDEX};
use crate::lock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

pub(crate) const OPEN_INDEX_VERSION: u32 = 1;
const MAX_OPEN_INDEX_BYTES: u64 = 16 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_marker_sha256: Option<String>,
    pub terminal: bool,
    pub retired: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenIndex {
    pub version: u32,
    pub dir_stat: String,
    pub entries: BTreeMap<String, OpenEntry>,
}

impl OpenIndex {
    pub(crate) fn empty(dir_stat: String) -> Self {
        Self { version: OPEN_INDEX_VERSION, dir_stat, entries: BTreeMap::new() }
    }
}

/// Reads `open_index.json` without taking any write lock. Returns `None` if missing, corrupt,
/// version-mismatched, or stale relative to `instances/`'s current `stat_key` (triggering lazy
/// reconciliation by the caller).
pub(crate) fn read_fresh(root: &Dir) -> Option<OpenIndex> {
    let cur_stat = root.stat_key(INSTANCES);
    let bytes = root.read_as(OPEN_INDEX, MAX_OPEN_INDEX_BYTES, "open_index").ok()??;
    let index: OpenIndex = serde_json::from_slice(&bytes).ok()?;
    if index.version != OPEN_INDEX_VERSION || index.dir_stat != cur_stat {
        return None;
    }
    Some(index)
}

/// Reads `open_index.json` under shared `index.lock` (strictly advisory).
pub(crate) fn read_raw(root: &Dir) -> Option<OpenIndex> {
    let bytes = root.read_as(OPEN_INDEX, MAX_OPEN_INDEX_BYTES, "open_index").ok()??;
    let index: OpenIndex = serde_json::from_slice(&bytes).ok()?;
    if index.version != OPEN_INDEX_VERSION {
        return None;
    }
    Some(index)
}

/// Ensures `index` contains every live directory currently under `instances/` when upgrading from
/// a pre-index ledger or recovering from an out-of-band/crashed write, returning the `dir_stat`
/// sampled BEFORE enumerating `subdirs()` (Item #9: any concurrent child spawn after sampling
/// advances `instances/` mtime/ctime, making the stamped `dir_stat` visibly stale so readers
/// never omit the concurrent child).
pub(crate) fn seed_if_stale(root: &Dir, index: &mut OpenIndex) -> String {
    let sampled_stat = root.stat_key(INSTANCES);
    if index.dir_stat == sampled_stat && !index.entries.is_empty() {
        return sampled_stat;
    }
    let Ok(Some(inst_dir)) = root.dir(INSTANCES) else {
        return sampled_stat;
    };
    let Ok(names) = inst_dir.subdirs() else {
        return sampled_stat;
    };
    let live: std::collections::BTreeSet<String> = names.into_iter().collect();
    index.entries.retain(|k, _| live.contains(k));
    let now = clock::now().to_string();
    for id in live {
        index.entries.entry(id).or_insert_with(|| OpenEntry {
            owner_session: None,
            owner_marker_sha256: None,
            terminal: false,
            retired: false,
            updated_at: now.clone(),
        });
    }
    sampled_stat
}

/// Updates one instance's entry in `open_index.json` atomically under `index.lock` (<1 ms).
/// Lock-order invariant (Spec §2 D9): `flows.lock (Shared|Exclusive)` -> `index.lock` ->
/// `locks/<id>.lock`. Callers MUST NEVER acquire `index.lock` while holding any per-instance lock.
pub(crate) fn upsert_entry(
    root: &Dir,
    id: &InstanceId,
    owner_session: Option<String>,
    owner_marker_sha256: Option<String>,
    terminal: bool,
    retired: bool,
    wait: Duration,
) -> Result<()> {
    let _index_lock = lock::acquire_named(root, INDEX_LOCK, true, wait)?;
    let mut index = read_raw(root).unwrap_or_else(|| OpenIndex::empty(String::new()));
    let sampled_stat = seed_if_stale(root, &mut index);
    if retired {
        index.entries.remove(id.as_str());
    } else {
        index.entries.insert(
            id.as_str().to_string(),
            OpenEntry {
                owner_session,
                owner_marker_sha256,
                terminal,
                retired: false,
                updated_at: clock::now().to_string(),
            },
        );
    }
    index.dir_stat = sampled_stat;
    let bytes = serde_json::to_vec(&index).map_err(|_| crate::error::FlowError::Invalid {
        what: "open_index",
        value: id.to_string(),
        reason: "open_index serialization failed",
    })?;
    root.write_atomic(OPEN_INDEX, &bytes)?;
    Ok(())
}
