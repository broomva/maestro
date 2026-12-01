//! Expand/contract content-addressed blob storage for large event payloads (Spec §D1 Wave 0 D13).
//!
//! - **Rollout gate (`MAESTRO_BLOB_REFS`):** Defaults to `0` (writes stay 100% legacy v10 inline
//!   JSON for rolling-upgrade safety). The reader ALWAYS operates in dual-format mode, accepting
//!   both legacy inline JSON and explicit `{"$blob_ref": {sha256, bytes, rel_path}}` references.
//! - When `MAESTRO_BLOB_REFS=1`, payloads (`Completed`/`SubflowCompleted`/`EffectReconciled`
//!   `outputs`, and `MapExpanded` item `input`) exceeding [`BLOB_INLINE_THRESHOLD`] (16 KiB) are
//!   written atomically (`tmp + fsync + rename`) to `<flows_root>/blobs/<sha256>.json` BEFORE log
//!   append, and referenced via `{ "$blob_ref": { "sha256": "<64-hex>", "bytes": <N>, "rel_path": "blobs/<64-hex>.json" } }`.
//! - Deduplication verifies existing blob bytes + SHA-256 through the no-follow reader before
//!   committing any reference.
//! - [`repack_inline_blobs`] (backing `maestro flow inline-blobs` and `maestro flow repack
//!   --inline-blobs`) converts mixed logs back to legacy inline JSON, checking that every complete
//!   serialized JSONL event line stays `<= V10_MAX_LINE` and failing closed with
//!   `event_line_exceeds_v10_limit` otherwise.

use crate::at::Dir;
use crate::error::{FlowError, Result};
use crate::ids::InstanceId;
use crate::layout::{BLOBS, EVENTS, INSTANCES, SNAPSHOT};
use crate::ledger::Ledger;
use crate::log::{self, Event, Log, NewEvent, line_hash};
use serde::Serialize;
use serde_json::{Value, json};

/// Payloads up to 16 KiB stay inline; larger payloads externalize when `MAESTRO_BLOB_REFS=1`
/// (Spec §D1 Wave 0 D13).
pub const BLOB_INLINE_THRESHOLD: usize = 16 << 10;

/// Maximum serialized size of a single content-addressed blob (16 MiB).
pub const MAX_BLOB_BYTES: usize = 16 << 20;

/// Maximum cumulative hydrated blob payload bytes across a single instance's log (64 MiB),
/// matching `MAX_LOG_BYTES` so repeated references to large blobs cannot cause unbounded memory
/// amplification on log load.
pub const MAX_HYDRATED_LOG_BYTES: usize = 64 << 20;

static BLOB_REFS_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Sets a process-local override for [`blob_refs_enabled`] without `unsafe` environment mutation
/// (`None` restores reading `MAESTRO_BLOB_REFS` from the environment).
pub fn set_blob_refs_override(enabled: Option<bool>) {
    let v = match enabled {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    BLOB_REFS_OVERRIDE.store(v, std::sync::atomic::Ordering::SeqCst);
}

/// Returns `true` iff `MAESTRO_BLOB_REFS=1` is set in the environment (default-off rollout gate).
pub fn blob_refs_enabled() -> bool {
    match BLOB_REFS_OVERRIDE.load(std::sync::atomic::Ordering::SeqCst) {
        1 => false,
        2 => true,
        _ => std::env::var("MAESTRO_BLOB_REFS").ok().as_deref() == Some("1"),
    }
}

/// Parsed `$blob_ref` metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRef<'a> {
    pub sha256: &'a str,
    pub bytes: u64,
    pub rel_path: &'a str,
}

/// Returns parsed [`BlobRef`] iff `val` has the exact explicit storage wrapper shape
/// `{ "$blob_ref": { "sha256": "<64-hex>", "bytes": <u64>, "rel_path": "blobs/<64-hex>.json" } }`.
pub fn parse_blob_ref(val: &Value) -> Option<BlobRef<'_>> {
    let outer = val.as_object()?;
    if outer.len() != 1 {
        return None;
    }
    let inner = outer.get("$blob_ref")?.as_object()?;
    if inner.len() != 3 {
        return None;
    }
    let sha256 = inner.get("sha256")?.as_str()?;
    let bytes = inner.get("bytes")?.as_u64()?;
    let rel_path = inner.get("rel_path")?.as_str()?;
    Some(BlobRef { sha256, bytes, rel_path })
}

fn validate_blob_ref<'a>(bref: &BlobRef<'a>) -> Result<&'a str> {
    let hex = bref.sha256;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(FlowError::BlobCorrupt {
            digest: format!("sha256:{hex}"),
            detail: "blob sha256 must be 64 lowercase hex characters".to_string(),
        });
    }
    let expected_rel = format!("blobs/{hex}.json");
    if bref.rel_path != expected_rel {
        return Err(FlowError::BlobCorrupt {
            digest: format!("sha256:{hex}"),
            detail: format!("blob rel_path {:?} does not match {:?}", bref.rel_path, expected_rel),
        });
    }
    Ok(hex)
}

fn open_or_create_blobs_dir(root: &Dir) -> Result<Dir> {
    if let Some(d) = root.dir(BLOBS)? {
        return Ok(d);
    }
    match root.mkdir(BLOBS) {
        Ok(()) => root.sync(),
        Err(FlowError::Io { source, .. }) if source.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    root.dir(BLOBS)?.ok_or_else(|| FlowError::LedgerDamaged {
        detail: "blobs directory disappeared right after creation".to_string(),
    })
}

/// Externalizes `value` into `blobs/<sha256>.json` if its serialized bytes exceed
/// [`BLOB_INLINE_THRESHOLD`]; otherwise returns `value` unchanged. Preserves exact JSON
/// representation (including legacy `-0.0`) so hydrated values match inline values bit-for-bit.
pub(crate) fn write_blob(root: &Dir, value: &Value) -> Result<Value> {
    let bytes = serde_json::to_vec(value).map_err(|_| FlowError::Invalid {
        what: "blob payload",
        value: "<json>".to_string(),
        reason: "payload failed JSON serialization",
    })?;
    if bytes.len() <= BLOB_INLINE_THRESHOLD {
        return Ok(value.clone());
    }
    if bytes.len() > MAX_BLOB_BYTES {
        return Err(FlowError::TooLarge { what: "blob", size: bytes.len() as u64, limit: MAX_BLOB_BYTES as u64 });
    }
    let digest = line_hash(&bytes);
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    let blobs_dir = open_or_create_blobs_dir(root)?;
    let filename = format!("{hex}.json");
    // Deduplication: if an entry already exists, verify its exact bytes + SHA-256 through the
    // no-follow reader BEFORE referencing it; never commit an unverified reference (Finding #11).
    match blobs_dir.read_as(&filename, MAX_BLOB_BYTES as u64, "blob") {
        Ok(Some(existing)) => {
            if existing.len() != bytes.len() || line_hash(&existing) != digest {
                return Err(FlowError::BlobCorrupt {
                    digest: digest.clone(),
                    detail: "existing blob file on disk failed integrity verification before dedup".to_string(),
                });
            }
        }
        Ok(None) => {
            blobs_dir.write_atomic(&filename, &bytes)?;
            blobs_dir.sync();
        }
        Err(e) => return Err(e),
    }
    Ok(json!({
        "$blob_ref": {
            "sha256": hex,
            "bytes": bytes.len() as u64,
            "rel_path": format!("blobs/{hex}.json"),
        }
    }))
}

/// Reads and integrity-checks a `$blob_ref`; passes non-ref values through unchanged.
pub(crate) fn read_blob(root: &Dir, val: &Value) -> Result<Value> {
    let Some(bref) = parse_blob_ref(val) else {
        return Ok(val.clone());
    };
    let hex = validate_blob_ref(&bref)?;
    let digest = format!("sha256:{hex}");
    let Some(blobs_dir) = root.dir(BLOBS)? else {
        return Err(FlowError::BlobMissing { digest });
    };
    let filename = format!("{hex}.json");
    let Some(bytes) = blobs_dir.read_as(&filename, MAX_BLOB_BYTES as u64, "blob")? else {
        return Err(FlowError::BlobMissing { digest });
    };
    if bytes.len() as u64 != bref.bytes {
        return Err(FlowError::BlobCorrupt {
            digest,
            detail: format!("expected {} bytes, found {}", bref.bytes, bytes.len()),
        });
    }
    let actual_digest = line_hash(&bytes);
    if actual_digest != digest {
        return Err(FlowError::BlobCorrupt { digest, detail: format!("sha256 mismatch (computed {actual_digest})") });
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| FlowError::BlobCorrupt { digest, detail: format!("blob JSON did not parse: {e}") })
}

/// Externalizes large payloads (> 16 KiB) when `MAESTRO_BLOB_REFS=1` is enabled (default-off).
/// Returns the exact list of field pointers (`"outputs"` or `"items[<i>].input"`) that were
/// replaced with `$blob_ref` so hydration and repack ONLY resolve kernel-externalized fields and
/// never misinterpret user data shaped like `$blob_ref` even in mixed `MapExpanded` events.
pub(crate) fn externalize_event(root: &Dir, event: &mut NewEvent) -> Result<Vec<String>> {
    if !blob_refs_enabled() {
        return Ok(Vec::new());
    }
    let mut fields = Vec::new();
    match event.kind.as_str() {
        "Completed" | "SubflowCompleted" | "EffectReconciled" => {
            if let Some(outputs) = event.body.get("outputs").cloned()
                && parse_blob_ref(&outputs).is_none()
            {
                let maybe_ref = write_blob(root, &outputs)?;
                if parse_blob_ref(&maybe_ref).is_some() {
                    fields.push("outputs".to_string());
                    if let Some(obj) = event.body.as_object_mut() {
                        obj.insert("outputs".to_string(), maybe_ref);
                    }
                }
            }
        }
        "MapExpanded" => {
            if let Some(items) = event.body.get_mut("items").and_then(Value::as_array_mut) {
                for (idx, item) in items.iter_mut().enumerate() {
                    if let Some(input) = item.get("input").cloned()
                        && parse_blob_ref(&input).is_none()
                    {
                        let maybe_ref = write_blob(root, &input)?;
                        if parse_blob_ref(&maybe_ref).is_some() {
                            fields.push(format!("items[{idx}].input"));
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("input".to_string(), maybe_ref);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(fields)
}

fn parse_item_input_field(field: &str) -> Option<usize> {
    let inner = field.strip_prefix("items[")?.strip_suffix("].input")?;
    inner.parse::<usize>().ok()
}

/// Returns the declared byte total of externalized blob references on `event`.
pub(crate) fn event_blob_bytes(event: &Event) -> u64 {
    if event.externalized_fields.is_empty() {
        return 0;
    }
    let mut total = 0u64;
    for field in &event.externalized_fields {
        if field == "outputs" {
            if let Some(outputs) = event.body.get("outputs")
                && let Some(bref) = parse_blob_ref(outputs)
            {
                total = total.saturating_add(bref.bytes);
            }
        } else if let Some(idx) = parse_item_input_field(field)
            && let Some(item) = event.body.get("items").and_then(Value::as_array).and_then(|a| a.get(idx))
            && let Some(input) = item.get("input")
            && let Some(bref) = parse_blob_ref(input)
        {
            total = total.saturating_add(bref.bytes);
        }
    }
    total
}

/// Hydrates ONLY the exact fields listed in `event.externalized_fields`, failing closed on missing
/// or corrupt blobs or if cumulative hydrated payload bytes exceed [`MAX_HYDRATED_LOG_BYTES`].
/// Legacy, gate-off, and non-externalized literal user values pass through verbatim.
fn hydrate_event_bounded(root: &Dir, event: &mut Event, used: &mut usize) -> Result<()> {
    if event.externalized_fields.is_empty() {
        return Ok(());
    }
    for field in &event.externalized_fields {
        if field == "outputs" {
            if let Some(outputs) = event.body.get("outputs")
                && let Some(bref) = parse_blob_ref(outputs)
            {
                let next = (*used as u64).saturating_add(bref.bytes);
                if next > MAX_HYDRATED_LOG_BYTES as u64 {
                    return Err(FlowError::TooLarge {
                        what: "hydrated log",
                        size: next,
                        limit: MAX_HYDRATED_LOG_BYTES as u64,
                    });
                }
                let hydrated = read_blob(root, outputs)?;
                *used = next as usize;
                if let Some(obj) = event.body.as_object_mut() {
                    obj.insert("outputs".to_string(), hydrated);
                }
            }
        } else if let Some(idx) = parse_item_input_field(field)
            && let Some(item) = event.body.get_mut("items").and_then(Value::as_array_mut).and_then(|a| a.get_mut(idx))
            && let Some(input) = item.get("input")
            && let Some(bref) = parse_blob_ref(input)
        {
            let next = (*used as u64).saturating_add(bref.bytes);
            if next > MAX_HYDRATED_LOG_BYTES as u64 {
                return Err(FlowError::TooLarge {
                    what: "hydrated log",
                    size: next,
                    limit: MAX_HYDRATED_LOG_BYTES as u64,
                });
            }
            let hydrated = read_blob(root, input)?;
            *used = next as usize;
            if let Some(obj) = item.as_object_mut() {
                obj.insert("input".to_string(), hydrated);
            }
        }
    }
    Ok(())
}

/// Hydrates every `$blob_ref` across all events in `log`, enforcing the cumulative
/// [`MAX_HYDRATED_LOG_BYTES`] payload budget across the whole log.
pub(crate) fn hydrate_log(root: &Dir, log: &mut Log) -> Result<()> {
    let mut used = 0usize;
    for ev in &mut log.events {
        hydrate_event_bounded(root, ev, &mut used)?;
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

/// Result of `maestro flow inline-blobs` / `maestro flow repack --inline-blobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepackReport {
    pub ok: bool,
    pub dry_run: bool,
    pub instances_scanned: usize,
    pub instances_repacked: usize,
    pub blobs_inlined: usize,
    pub instances: Vec<RepackInstance>,
}

/// Rewrites instance logs by replacing verified `$blob_ref` references with their inline JSON
/// payloads and recomputing the `prev_event` hash chain (Wave 0 D13 rollback safety tool).
///
/// Fails closed with [`FlowError::EventLineExceedsV10Limit`] (`event_line_exceeds_v10_limit`) if
/// any complete serialized JSONL event line exceeds `log::MAX_LINE`. With `dry_run == true`,
/// verifies every blob and line bound without modifying any file.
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
    let inst_root = root
        .dir(INSTANCES)?
        .ok_or_else(|| FlowError::LedgerDamaged { detail: "the instances directory is missing".to_string() })?;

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
            if !ev.externalized_fields.is_empty() {
                let fields = std::mem::take(&mut ev.externalized_fields);
                for field in fields {
                    if field == "outputs" {
                        if let Some(outputs) = ev.body.get("outputs")
                            && parse_blob_ref(outputs).is_some()
                        {
                            let hydrated = read_blob(root, outputs)?;
                            if let Some(obj) = ev.body.as_object_mut() {
                                obj.insert("outputs".to_string(), hydrated);
                            }
                            blobs_in_instance += 1;
                        }
                    } else if let Some(item_idx) = parse_item_input_field(&field)
                        && let Some(item) =
                            ev.body.get_mut("items").and_then(Value::as_array_mut).and_then(|a| a.get_mut(item_idx))
                        && let Some(input) = item.get("input")
                        && parse_blob_ref(input).is_some()
                    {
                        let hydrated = read_blob(root, input)?;
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("input".to_string(), hydrated);
                        }
                        blobs_in_instance += 1;
                    }
                }
            }
            ev.prev_event = prev_hash.clone();
            let line = serde_json::to_vec(&ev).map_err(|_| FlowError::Invalid {
                what: "event",
                value: ev.kind.clone(),
                reason: "event serialization failed during repack",
            })?;
            let line_len = (line.len() + 1) as u64;
            if line_len > log::MAX_LINE {
                return Err(FlowError::EventLineExceedsV10Limit {
                    instance: id.to_string(),
                    seq: ev.seq,
                    size: line_len,
                    limit: log::MAX_LINE,
                });
            }
            log::fits(line_len, out_bytes.len() as u64, idx as u64)?;
            prev_hash = Some(line_hash(&line));
            out_bytes.extend_from_slice(&line);
            out_bytes.push(0x0a);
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
            crate::ledger::invalidate_cached_log(&id);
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
