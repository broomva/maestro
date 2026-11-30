//! Expand/contract content-addressed blob storage for large event outputs (Wave 0 D13).
//!
//! - Outputs whose canonical JSON representation is `<= BLOB_INLINE_THRESHOLD` (32 KiB) stay inline
//!   in `events.jsonl`.
//! - Outputs `> BLOB_INLINE_THRESHOLD` are written atomically to `<flows_root>/blobs/<sha256>.json`
//!   and referenced in the JSONL event body as `{ "$blob": "sha256:<64-hex>", "bytes": <N> }`.
//! - Every read verifies both byte length and SHA-256 digest (fail closed: `blob_missing` or
//!   `blob_corrupt`).
//! - [`repack_inline_blobs`] (backing `maestro flow repack --inline-blobs`) safely inlines every
//!   verified `$blob` reference back into `events.jsonl` and recomputes the hash chain for clean
//!   rollback to pre-Wave-0 readers.

use crate::at::Dir;
use crate::error::{FlowError, Result};
use crate::ids::InstanceId;
use crate::kernel::events::canonical_json_bytes;
use crate::layout::{BLOBS, EVENTS, INSTANCES, SNAPSHOT};
use crate::ledger::Ledger;
use crate::log::{self, Event, Log, NewEvent, line_hash};
use serde::Serialize;
use serde_json::{Value, json};

/// Outputs up to 32 KiB stay inline; anything larger is externalized into `blobs/<sha256>.json`.
pub const BLOB_INLINE_THRESHOLD: usize = 32 << 10;

/// Maximum serialized size of a single content-addressed blob (16 MiB).
pub const MAX_BLOB_BYTES: usize = 16 << 20;

/// Returns `(digest, expected_bytes)` if `val` is a `$blob` reference object.
pub fn is_blob_ref(val: &Value) -> Option<(&str, u64)> {
    let obj = val.as_object()?;
    if obj.len() != 2 {
        return None;
    }
    let digest = obj.get("$blob")?.as_str()?;
    let bytes = obj.get("bytes")?.as_u64()?;
    Some((digest, bytes))
}

fn parse_sha256_hex(digest: &str) -> Result<&str> {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return Err(FlowError::BlobCorrupt {
            digest: digest.to_string(),
            detail: "blob digest must start with sha256:".to_string(),
        });
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(FlowError::BlobCorrupt {
            digest: digest.to_string(),
            detail: "blob digest must carry 64 lowercase hex characters".to_string(),
        });
    }
    Ok(hex)
}

/// Externalizes `value` into `blobs/<sha256>.json` if its canonical serialization exceeds
/// [`BLOB_INLINE_THRESHOLD`]; otherwise returns `value` unchanged.
pub(crate) fn write_blob(root: &Dir, value: &Value) -> Result<Value> {
    let bytes = canonical_json_bytes(value).map_err(|_| FlowError::Invalid {
        what: "blob outputs",
        value: "<json>".to_string(),
        reason: "outputs contain non-finite floats or cannot serialize canonically",
    })?;
    if bytes.len() <= BLOB_INLINE_THRESHOLD {
        return Ok(value.clone());
    }
    if bytes.len() > MAX_BLOB_BYTES {
        return Err(FlowError::TooLarge {
            what: "blob",
            size: bytes.len() as u64,
            limit: MAX_BLOB_BYTES as u64,
        });
    }
    let digest = line_hash(&bytes);
    let hex = parse_sha256_hex(&digest)?;
    let blobs_dir = match root.dir(BLOBS)? {
        Some(d) => d,
        None => {
            root.mkdir(BLOBS)?;
            root.sync();
            root.dir(BLOBS)?.ok_or_else(|| FlowError::LedgerDamaged {
                detail: "blobs directory disappeared right after creation".to_string(),
            })?
        }
    };
    let filename = format!("{hex}.json");
    if !blobs_dir.exists(&filename)? {
        blobs_dir.write_atomic(&filename, &bytes)?;
        blobs_dir.sync();
    }
    Ok(json!({ "$blob": digest, "bytes": bytes.len() as u64 }))
}

/// Reads and integrity-checks a `$blob` reference; passes non-ref values through unchanged.
pub(crate) fn read_blob(root: &Dir, val: &Value) -> Result<Value> {
    let Some((digest, expected_bytes)) = is_blob_ref(val) else {
        return Ok(val.clone());
    };
    let hex = parse_sha256_hex(digest)?;
    let Some(blobs_dir) = root.dir(BLOBS)? else {
        return Err(FlowError::BlobMissing { digest: digest.to_string() });
    };
    let filename = format!("{hex}.json");
    let Some(bytes) = blobs_dir.read_as(&filename, MAX_BLOB_BYTES as u64, "blob")? else {
        return Err(FlowError::BlobMissing { digest: digest.to_string() });
    };
    if bytes.len() as u64 != expected_bytes {
        return Err(FlowError::BlobCorrupt {
            digest: digest.to_string(),
            detail: format!("expected {expected_bytes} bytes, found {}", bytes.len()),
        });
    }
    let actual_digest = line_hash(&bytes);
    if actual_digest != digest {
        return Err(FlowError::BlobCorrupt {
            digest: digest.to_string(),
            detail: format!("sha256 mismatch (computed {actual_digest})"),
        });
    }
    serde_json::from_slice(&bytes).map_err(|e| FlowError::BlobCorrupt {
        digest: digest.to_string(),
        detail: format!("blob JSON did not parse: {e}"),
    })
}

/// Externalizes `body["outputs"]` when an event carries large outputs (> 32 KiB).
pub(crate) fn externalize_event(root: &Dir, event: &mut NewEvent) -> Result<()> {
    if !matches!(event.kind.as_str(), "Completed" | "SubflowCompleted" | "EffectReconciled") {
        return Ok(());
    }
    if let Some(outputs) = event.body.get("outputs").cloned() {
        let maybe_ref = write_blob(root, &outputs)?;
        if let Some(obj) = event.body.as_object_mut() {
            obj.insert("outputs".to_string(), maybe_ref);
        }
    }
    Ok(())
}

/// Hydrates any `$blob` reference inside an event's `outputs` field, failing closed on missing or
/// corrupt blobs.
pub(crate) fn hydrate_event(root: &Dir, event: &mut Event) -> Result<()> {
    if let Some(outputs) = event.body.get("outputs")
        && is_blob_ref(outputs).is_some()
    {
        let hydrated = read_blob(root, outputs)?;
        if let Some(obj) = event.body.as_object_mut() {
            obj.insert("outputs".to_string(), hydrated);
        }
    }
    Ok(())
}

/// Hydrates every `$blob` reference across all events in `log`.
pub(crate) fn hydrate_log(root: &Dir, log: &mut Log) -> Result<()> {
    for ev in &mut log.events {
        hydrate_event(root, ev)?;
    }
    Ok(())
}

/// Per-instance summary returned by [`repack_inline_blobs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepackInstance {
    pub instance: String,
    pub blobs_inlined: usize,
    pub events: u64,
    pub rewritten: bool,
}

/// Result of `maestro flow repack --inline-blobs [--dry-run]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepackReport {
    pub ok: bool,
    pub dry_run: bool,
    pub instances_scanned: usize,
    pub instances_repacked: usize,
    pub blobs_inlined: usize,
    pub instances: Vec<RepackInstance>,
}

/// Rewrites instance logs by replacing verified `$blob` references with their inline JSON payloads
/// and recomputing the `prev_event` hash chain (Wave 0 D13 rollback safety tool).
///
/// With `dry_run == true`, verifies every blob and line bound without modifying any file.
pub fn repack_inline_blobs(
    ledger: &mut Ledger,
    instance_filter: Option<&InstanceId>,
    dry_run: bool,
) -> Result<RepackReport> {
    let guard = ledger.lock()?;
    let root = guard.root_dir();
    let targets: Vec<InstanceId> = match instance_filter {
        Some(id) => vec![id.clone()],
        None => guard.instances()?,
    };
    let inst_root = root.dir(INSTANCES)?.ok_or_else(|| FlowError::LedgerDamaged {
        detail: "the instances directory is missing".to_string(),
    })?;

    let mut report = RepackReport {
        ok: true,
        dry_run,
        instances_scanned: targets.len(),
        instances_repacked: 0,
        blobs_inlined: 0,
        instances: Vec::new(),
    };

    for id in targets {
        let Some(dir) = inst_root.dir(id.as_str())? else {
            return Err(FlowError::UnknownInstance { instance: id.to_string() });
        };
        let Some(raw) = dir.read_as(EVENTS, log::MAX_LOG, "log")? else {
            continue;
        };
        let parsed = log::verify(&id, &raw)?;
        let mut blobs_in_instance = 0usize;
        let mut out_bytes = Vec::with_capacity(raw.len());
        let mut prev_hash: Option<String> = None;

        for (idx, mut ev) in parsed.events.into_iter().enumerate() {
            if let Some(outputs) = ev.body.get("outputs")
                && is_blob_ref(outputs).is_some()
            {
                let hydrated = read_blob(root, outputs)?;
                if let Some(obj) = ev.body.as_object_mut() {
                    obj.insert("outputs".to_string(), hydrated);
                }
                blobs_in_instance += 1;
            }
            ev.prev_event = prev_hash.clone();
            let line = serde_json::to_vec(&ev).map_err(|_| FlowError::Invalid {
                what: "event",
                value: ev.kind.clone(),
                reason: "event serialization failed during repack",
            })?;
            log::fits((line.len() + 1) as u64, out_bytes.len() as u64, idx as u64)?;
            prev_hash = Some(line_hash(&line));
            out_bytes.extend_from_slice(&line);
            out_bytes.push(b'\n');
        }

        if blobs_in_instance == 0 {
            continue;
        }
        // Verify the rebuilt chain before touching disk.
        let verified = log::verify(&id, &out_bytes)?;
        let rewritten = if !dry_run {
            dir.write_atomic(EVENTS, &out_bytes)?;
            dir.sync();
            let _ = dir.unlink(SNAPSHOT);
            true
        } else {
            false
        };
        report.instances_repacked += 1;
        report.blobs_inlined += blobs_in_instance;
        report.instances.push(RepackInstance {
            instance: id.to_string(),
            blobs_inlined: blobs_in_instance,
            events: verified.seq(),
            rewritten,
        });
    }

    if !dry_run && report.instances_repacked > 0 {
        let _ = guard.sync_projection_all();
    }

    Ok(report)
}
