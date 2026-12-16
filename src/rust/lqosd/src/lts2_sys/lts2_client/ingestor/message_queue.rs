mod circuit_cake_drops;
mod circuit_cake_marks;
mod circuit_retransmits;
mod circuit_rtt;
mod circuit_throughput;
mod general;
mod site_cake_drops;
mod site_cake_marks;
mod site_retransmits;
mod site_rtt;
mod site_throughput;

use crate::lts2_sys::control_channel::{
    WireEncoding, WireProtocolSnapshot, wire_protocol_snapshot,
};
use crate::lts2_sys::lts2_client::ingestor::commands::IngestorCommand;
use crate::lts2_sys::lts2_client::ingestor::v3::{self, EncodedSession};
use crate::lts2_sys::lts2_client::ingestor::{
    TelemetryGate, TelemetryPlan, TelemetryScope,
};
use crate::lts2_sys::p3_extras::P3RttExtras;
use crate::lts2_sys::protocol_v3::{
    ActiveCircuit, CakeTin, DnsLatency, ImpactKpi, MAX_SESSION_BYTES, WIRE_VERSION_V3,
};
use crate::lts2_sys::shared_types::{
    CircuitCakeDrops, CircuitCakeMarks, CircuitRetransmits, CircuitRtt, CircuitThroughput,
    IngestSession, SiteCakeDrops, SiteCakeMarks, SiteRetransmits, SiteRtt, SiteThroughput,
};
use anyhow::Result;
use lqos_config::load_config;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tracing::{info, warn};
use uuid::Uuid;

/// `lqos-74t.2.1` per-field attribution helper: the serialized CBOR length of
/// ONE `IngestSession` field (the exact wire contribution, since the session
/// uses the default serde encoding). Cold path only (once per collation
/// window); removal gate 2026-12-31 (DRIVER-owned).
fn cbor_len<T: serde::Serialize>(value: &T) -> usize {
    serde_cbor::to_vec(value).map_or(0, |bytes| bytes.len())
}

/// `lqos-74t.2.1` STEP 3: the **permanent** LTS per-session DECOMPRESSED-CBOR
/// byte budget. The ingestor inflates ONE session per `unique_id` with a 16 MiB
/// limit; we split well below it. Named predecessor (complexity ratchet): the
/// unbounded single-session `build_chunks`. Permanent product policy — NOT a
/// 2026-12-31 diagnostic.
pub(crate) const LTS_SESSION_BUDGET_BYTES: usize = 12 * 1024 * 1024;

/// Conservative per-field map-key + header margin for the packer estimate.
const SESSION_FIELD_OVERHEAD_BYTES: usize = 64;

/// `.2.2` Shape A: the operational board-fragment size (bytes).
///
/// A fragment travels as `IngestSession.blackboard_json: Option<Vec<u8>>`, which
/// `serde_cbor` encodes as a CBOR **array of unsigned integers** — each payload
/// byte costs 1 B (< 0x18) or 2 B (≥ 0x18), so the session field is at most
/// `2 × fragment`. The formula bound is
/// `floor((LTS_SESSION_BUDGET_BYTES − base_len − SESSION_FIELD_OVERHEAD_BYTES) / 2.0)`
/// `≈ 6,291,360 B` (r = 2.0 is the content-independent ceiling); this operational
/// value keeps a ~0.55 MiB/session margin. `emit_blackboard_fragments` still
/// shrinks defensively if a session ever exceeds the budget.
pub(crate) const BLACKBOARD_FRAGMENT_MAX_BYTES: usize = 6_000_000;

/// Cumulative whole-field trims (the STEP-3 accounted-drop counter). Exposed to
/// the crate (and carried in the per-session log) so an operator can see the
/// visible product loss.
static LTS_SESSION_TRIMS: AtomicU64 = AtomicU64::new(0);

/// The cumulative LTS session trim count (STEP-3 accounted drops).
pub(crate) fn lts_session_trim_count() -> u64 {
    LTS_SESSION_TRIMS.load(Ordering::Relaxed)
}

/// One packable `IngestSession` field (WHOLE-FIELD granularity: NO row
/// sub-slicing; the server merge semantics for a partial row list are
/// unverified).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionField {
    ShaperThroughput,
    ShapedDevices,
    NetworkTree,
    CircuitThroughput,
    CircuitRetransmits,
    CircuitRtt,
    CircuitCakeDrops,
    CircuitCakeMarks,
    SiteCakeDrops,
    SiteCakeMarks,
    SiteRetransmits,
    SiteRtt,
    SiteThroughput,
    ShaperUtilization,
    OneWayFlows,
    TwoWayFlows,
    AllowedIps,
    IgnoredIps,
    FlowCount,
    /// The one ATOMIC field (a single opaque CBOR blob).
    BlackboardJson,
}

/// Deterministic pack order (stable sort ties keep this order). `BlackboardJson`
/// LAST so the core fields pack together and the atomic blob is decoupled.
const SESSION_FIELDS: [SessionField; 20] = [
    SessionField::ShaperThroughput,
    SessionField::ShapedDevices,
    SessionField::NetworkTree,
    SessionField::CircuitThroughput,
    SessionField::CircuitRetransmits,
    SessionField::CircuitRtt,
    SessionField::CircuitCakeDrops,
    SessionField::CircuitCakeMarks,
    SessionField::SiteCakeDrops,
    SessionField::SiteCakeMarks,
    SessionField::SiteRetransmits,
    SessionField::SiteRtt,
    SessionField::SiteThroughput,
    SessionField::ShaperUtilization,
    SessionField::OneWayFlows,
    SessionField::TwoWayFlows,
    SessionField::AllowedIps,
    SessionField::IgnoredIps,
    SessionField::FlowCount,
    SessionField::BlackboardJson,
];

/// The `IngestSession` field's wire name (for the trim `warn!`).
fn field_name(field: SessionField) -> &'static str {
    match field {
        SessionField::ShaperThroughput => "shaper_throughput",
        SessionField::ShapedDevices => "shaped_devices",
        SessionField::NetworkTree => "network_tree",
        SessionField::CircuitThroughput => "circuit_throughput",
        SessionField::CircuitRetransmits => "circuit_retransmits",
        SessionField::CircuitRtt => "circuit_rtt",
        SessionField::CircuitCakeDrops => "circuit_cake_drops",
        SessionField::CircuitCakeMarks => "circuit_cake_marks",
        SessionField::SiteCakeDrops => "site_cake_drops",
        SessionField::SiteCakeMarks => "site_cake_marks",
        SessionField::SiteRetransmits => "site_retransmits",
        SessionField::SiteRtt => "site_rtt",
        SessionField::SiteThroughput => "site_throughput",
        SessionField::ShaperUtilization => "shaper_utilization",
        SessionField::OneWayFlows => "one_way_flows",
        SessionField::TwoWayFlows => "two_way_flows",
        SessionField::AllowedIps => "allowed_ips",
        SessionField::IgnoredIps => "ignored_ips",
        SessionField::FlowCount => "flow_count",
        SessionField::BlackboardJson => "blackboard_json",
    }
}

/// The field's serialized CBOR length (its wire contribution).
fn field_bytes(message: &IngestSession, field: SessionField) -> usize {
    match field {
        SessionField::ShaperThroughput => cbor_len(&message.shaper_throughput),
        SessionField::ShapedDevices => cbor_len(&message.shaped_devices),
        SessionField::NetworkTree => cbor_len(&message.network_tree),
        SessionField::CircuitThroughput => cbor_len(&message.circuit_throughput),
        SessionField::CircuitRetransmits => cbor_len(&message.circuit_retransmits),
        SessionField::CircuitRtt => cbor_len(&message.circuit_rtt),
        SessionField::CircuitCakeDrops => cbor_len(&message.circuit_cake_drops),
        SessionField::CircuitCakeMarks => cbor_len(&message.circuit_cake_marks),
        SessionField::SiteCakeDrops => cbor_len(&message.site_cake_drops),
        SessionField::SiteCakeMarks => cbor_len(&message.site_cake_marks),
        SessionField::SiteRetransmits => cbor_len(&message.site_retransmits),
        SessionField::SiteRtt => cbor_len(&message.site_rtt),
        SessionField::SiteThroughput => cbor_len(&message.site_throughput),
        SessionField::ShaperUtilization => cbor_len(&message.shaper_utilization),
        SessionField::OneWayFlows => cbor_len(&message.one_way_flows),
        SessionField::TwoWayFlows => cbor_len(&message.two_way_flows),
        SessionField::AllowedIps => cbor_len(&message.allowed_ips),
        SessionField::IgnoredIps => cbor_len(&message.ignored_ips),
        SessionField::FlowCount => cbor_len(&message.flow_count),
        SessionField::BlackboardJson => cbor_len(&message.blackboard_json),
    }
}

/// Move ONE whole field from `src` into `dst` (each field is assigned exactly
/// once by the packer).
fn take_field(dst: &mut IngestSession, src: &mut IngestSession, field: SessionField) {
    match field {
        SessionField::ShaperThroughput => {
            dst.shaper_throughput = std::mem::take(&mut src.shaper_throughput);
        }
        SessionField::ShapedDevices => {
            dst.shaped_devices = std::mem::take(&mut src.shaped_devices);
        }
        SessionField::NetworkTree => {
            dst.network_tree = std::mem::take(&mut src.network_tree);
        }
        SessionField::CircuitThroughput => {
            dst.circuit_throughput = std::mem::take(&mut src.circuit_throughput);
        }
        SessionField::CircuitRetransmits => {
            dst.circuit_retransmits = std::mem::take(&mut src.circuit_retransmits);
        }
        SessionField::CircuitRtt => {
            dst.circuit_rtt = std::mem::take(&mut src.circuit_rtt);
        }
        SessionField::CircuitCakeDrops => {
            dst.circuit_cake_drops = std::mem::take(&mut src.circuit_cake_drops);
        }
        SessionField::CircuitCakeMarks => {
            dst.circuit_cake_marks = std::mem::take(&mut src.circuit_cake_marks);
        }
        SessionField::SiteCakeDrops => {
            dst.site_cake_drops = std::mem::take(&mut src.site_cake_drops);
        }
        SessionField::SiteCakeMarks => {
            dst.site_cake_marks = std::mem::take(&mut src.site_cake_marks);
        }
        SessionField::SiteRetransmits => {
            dst.site_retransmits = std::mem::take(&mut src.site_retransmits);
        }
        SessionField::SiteRtt => {
            dst.site_rtt = std::mem::take(&mut src.site_rtt);
        }
        SessionField::SiteThroughput => {
            dst.site_throughput = std::mem::take(&mut src.site_throughput);
        }
        SessionField::ShaperUtilization => {
            dst.shaper_utilization = std::mem::take(&mut src.shaper_utilization);
        }
        SessionField::OneWayFlows => {
            dst.one_way_flows = std::mem::take(&mut src.one_way_flows);
        }
        SessionField::TwoWayFlows => {
            dst.two_way_flows = std::mem::take(&mut src.two_way_flows);
        }
        SessionField::AllowedIps => {
            dst.allowed_ips = std::mem::take(&mut src.allowed_ips);
        }
        SessionField::IgnoredIps => {
            dst.ignored_ips = std::mem::take(&mut src.ignored_ips);
        }
        SessionField::FlowCount => {
            dst.flow_count = std::mem::take(&mut src.flow_count);
        }
        SessionField::BlackboardJson => {
            dst.blackboard_json = std::mem::take(&mut src.blackboard_json);
        }
    }
}

fn serialize_or_warn(message: &IngestSession) -> Option<Vec<u8>> {
    match serde_cbor::to_vec(message) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            warn!("Failed to serialize LTS session: {error}");
            None
        }
    }
}

/// Compress (deflate) + chunk a serialized session. Chunk size is 60 KiB.
///
/// REV-D4: shared by the ordinary v2 emit path here and the v3 encoder in
/// `v3.rs`; kept in place (as is `EncodedSession`) instead of moving to a
/// sibling module that would only add import churn.
pub(super) fn chunk_raw(raw_bytes: &[u8]) -> Vec<Vec<u8>> {
    const CHUNK_SIZE: usize = 60 * 1024;
    miniz_oxide::deflate::compress_to_vec(raw_bytes, 10)
        .chunks(CHUNK_SIZE)
        .map(|chunk| chunk.to_vec())
        .collect()
}

/// `lqos-74t.2.1` per-session size + per-field attribution (keep with the
/// STEP-3 guardrail; the size log is the oracle read).
fn log_session(
    message: &IngestSession,
    raw_len: usize,
    chunks: &[Vec<u8>],
    index: usize,
    total: usize,
) {
    let compressed_len: usize = chunks.iter().map(Vec::len).sum();
    let n_chunks = chunks.len();
    const INGEST_DECOMPRESSED_LIMIT_BYTES: usize = 16 * 1024 * 1024;
    let one_way = message.one_way_flows.as_ref().map_or(0, Vec::len);
    let two_way = message.two_way_flows.as_ref().map_or(0, Vec::len);
    info!(target: "lqos_lts_volume",
        "LTS2 ingest session {}/{}: protocol=2 one_way_flows={} two_way_flows={} flows_total={} \
         shaper_util_rows={} circuit_throughput_rows={} site_throughput_rows={} \
         raw_bytes={} compressed_bytes={} chunks={} decompressed_limit_bytes={} over_limit={} \
         cumulative_trims={}",
        index,
        total,
        one_way,
        two_way,
        one_way + two_way,
        message.shaper_utilization.as_ref().map_or(0, Vec::len),
        message.circuit_throughput.len(),
        message.site_throughput.len(),
        raw_len,
        compressed_len,
        n_chunks,
        INGEST_DECOMPRESSED_LIMIT_BYTES,
        raw_len > INGEST_DECOMPRESSED_LIMIT_BYTES,
        lts_session_trim_count(),
    );
    let flows_total = one_way + two_way;
    let one_way_bytes = cbor_len(&message.one_way_flows);
    let two_way_bytes = cbor_len(&message.two_way_flows);
    let flows_avg_bytes = (one_way_bytes + two_way_bytes)
        .checked_div(flows_total)
        .unwrap_or(0);
    info!(target: "lqos_lts_volume",
        "LTS2 ingest session bytes by field {}/{}: protocol=2 raw_bytes={} license_key={} node_id={} node_name={} \
         shaper_throughput={} shaped_devices={} \
         network_tree={} circuit_throughput={} circuit_retransmits={} circuit_rtt={} \
         circuit_cake_drops={} circuit_cake_marks={} site_cake_drops={} site_cake_marks={} \
         site_retransmits={} site_rtt={} site_throughput={} shaper_utilization={} \
         one_way_flow_bytes={} two_way_flow_bytes={} blackboard_json={} allowed_ips={} ignored_ips={} \
         flow_count={} device_count={} flows_total={} flows_avg_bytes={}",
        index,
        total,
        raw_len,
        cbor_len(&message.license_key),
        cbor_len(&message.node_id),
        cbor_len(&message.node_name),
        cbor_len(&message.shaper_throughput),
        cbor_len(&message.shaped_devices),
        cbor_len(&message.network_tree),
        cbor_len(&message.circuit_throughput),
        cbor_len(&message.circuit_retransmits),
        cbor_len(&message.circuit_rtt),
        cbor_len(&message.circuit_cake_drops),
        cbor_len(&message.circuit_cake_marks),
        cbor_len(&message.site_cake_drops),
        cbor_len(&message.site_cake_marks),
        cbor_len(&message.site_retransmits),
        cbor_len(&message.site_rtt),
        cbor_len(&message.site_throughput),
        cbor_len(&message.shaper_utilization),
        one_way_bytes,
        two_way_bytes,
        cbor_len(&message.blackboard_json),
        cbor_len(&message.allowed_ips),
        cbor_len(&message.ignored_ips),
        cbor_len(&message.flow_count),
        message.shaped_devices.len(),
        flows_total,
        flows_avg_bytes,
    );
}

/// `lqos-74t.2.1` STEP 3 whole-field packer. Returns one `IngestSession` per
/// emitted session plus the list of fields that alone exceed the budget (the
/// terminal accounted TRIMs). `base` (identity-only) already carries every map
/// key + its default value, so `base_len + Σ(field + margin)` is a safe UPPER
/// bound on each session's serialized size. A row-`Vec` larger than the budget
/// is trimmed WHOLE — never sub-sliced, so a snapshot list is never partial.
fn pack_sessions(
    message: &mut IngestSession,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    budget: usize,
) -> (Vec<IngestSession>, Vec<(SessionField, usize)>) {
    let identity = || IngestSession {
        license_key: license_uuid,
        node_id: node_id.to_string(),
        node_name: node_name.to_string(),
        ..Default::default()
    };
    let base_len = cbor_len(&identity());
    let mut sessions: Vec<IngestSession> = Vec::new();
    let mut trimmed: Vec<(SessionField, usize)> = Vec::new();
    let mut cur = identity();
    let mut cur_len = base_len;
    let mut cur_count = 0usize;
    for field in SESSION_FIELDS {
        let bytes = field_bytes(message, field);
        let charged = bytes.saturating_add(SESSION_FIELD_OVERHEAD_BYTES);
        if base_len.saturating_add(charged) > budget {
            // A single whole field alone cannot fit ⇒ terminal accounted trim.
            trimmed.push((field, bytes));
            continue;
        }
        if cur_len.saturating_add(charged) > budget {
            if cur_count > 0 {
                sessions.push(std::mem::replace(&mut cur, identity()));
            }
            cur_len = base_len;
            cur_count = 0;
        }
        take_field(&mut cur, message, field);
        cur_len = cur_len.saturating_add(charged);
        cur_count += 1;
    }
    if cur_count > 0 {
        sessions.push(cur);
    }
    (sessions, trimmed)
}

/// STEP-3 emit: FAST path (full session ≤ budget ⇒ ONE session, byte-identical
/// to the old `build_chunks`) or WHOLE-FIELD packing into multiple sessions.
/// A whole field that alone exceeds the budget is a **terminal accounted trim**
/// (dropped + counter + `warn!`; until STEP 2 lands the blackboard trim is a
/// visible product loss). Returns one chunk list per session; the caller sends
/// each with its own consecutive `serial`.
fn emit_sessions(
    message: &mut IngestSession,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    budget: usize,
) -> Result<Vec<Vec<Vec<u8>>>> {
    emit_sessions_with_strict(message, license_uuid, node_id, node_name, budget, false)
}

/// Strict v2 emit used only by the v3-budget fallback: any trim, serialization
/// failure, or over-budget skip is an error instead of a silent partial emit.
fn emit_sessions_strict(
    message: &mut IngestSession,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    budget: usize,
) -> Result<Vec<Vec<Vec<u8>>>> {
    emit_sessions_with_strict(message, license_uuid, node_id, node_name, budget, true)
}

fn emit_sessions_with_strict(
    message: &mut IngestSession,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    budget: usize,
    strict: bool,
) -> Result<Vec<Vec<Vec<u8>>>> {
    let raw_bytes = if strict {
        serde_cbor::to_vec(message).map_err(|error| {
            anyhow::anyhow!("LTS v2 fallback cannot serialize the session completely: {error}")
        })?
    } else {
        let Some(raw_bytes) = serialize_or_warn(message) else {
            return Ok(vec![]);
        };
        raw_bytes
    };
    if raw_bytes.len() <= budget {
        let chunks = chunk_raw(&raw_bytes);
        log_session(message, raw_bytes.len(), &chunks, 1, 1);
        return Ok(vec![chunks]);
    }

    let (sessions, trimmed) = pack_sessions(message, license_uuid, node_id, node_name, budget);
    if !trimmed.is_empty() {
        let total: usize = trimmed.iter().map(|(_, bytes)| *bytes).sum();
        if strict {
            let fields: Vec<String> = trimmed
                .iter()
                .map(|(field, bytes)| format!("{} ({} bytes)", field_name(*field), bytes))
                .collect();
            return Err(anyhow::anyhow!(
                "LTS v2 fallback would trim {} field(s), {} bytes of {} raw over the {} MiB budget: {}; refusing partial fallback",
                trimmed.len(),
                total,
                raw_bytes.len(),
                budget / (1024 * 1024),
                fields.join(", "),
            ));
        }
        let cumulative = LTS_SESSION_TRIMS
            .fetch_add(trimmed.len() as u64, Ordering::Relaxed)
            .saturating_add(trimmed.len() as u64);
        for (field, bytes) in &trimmed {
            warn!(
                "LTS session budget: TRIMMED field {} ({} bytes) — permanent accounted drop (visible product loss until STEP 2); cumulative_trims={}",
                field_name(*field),
                bytes,
                cumulative,
            );
        }
        info!(target: "lqos_lts_volume",
            "LTS session budget: {} session(s); trimmed {} field(s), {} bytes of {} raw (over the {} MiB budget)",
            sessions.len().max(1),
            trimmed.len(),
            total,
            raw_bytes.len(),
            budget / (1024 * 1024),
        );
    }

    let total_sessions = sessions.len().max(1);
    let mut out = Vec::with_capacity(sessions.len());
    for (index, session) in sessions.iter().enumerate() {
        let raw = if strict {
            serde_cbor::to_vec(session).map_err(|error| {
                anyhow::anyhow!(
                    "LTS v2 fallback cannot serialize session {}/{}: {error}",
                    index + 1,
                    total_sessions
                )
            })?
        } else {
            let Some(raw) = serialize_or_warn(session) else {
                continue;
            };
            raw
        };
        if raw.len() > budget {
            if strict {
                return Err(anyhow::anyhow!(
                    "LTS v2 fallback session {}/{} raw_bytes={} EXCEEDS the {} MiB budget; refusing partial fallback",
                    index + 1,
                    total_sessions,
                    raw.len(),
                    budget / (1024 * 1024),
                ));
            }
            // Estimate invariant violated: NEVER ship an over-budget session
            // (it would reproduce the ingest failure). Drop + account it.
            let cumulative = LTS_SESSION_TRIMS.fetch_add(1, Ordering::Relaxed) + 1;
            warn!(
                "LTS session budget: session {}/{} raw_bytes={} EXCEEDS the {} MiB budget; DROPPED (estimate invariant violated); cumulative_trims={cumulative}",
                index + 1,
                total_sessions,
                raw.len(),
                budget / (1024 * 1024),
            );
            continue;
        }
        let chunks = chunk_raw(&raw);
        log_session(session, raw.len(), &chunks, index + 1, total_sessions);
        out.push(chunks);
    }
    Ok(out)
}

/// `.2.2` Shape A: emit ONE fragment-only `IngestSession` per ordered blackboard
/// fragment. `blackboard.rs` splits the board at [`BLACKBOARD_FRAGMENT_MAX_BYTES`];
/// each fragment is re-checked here and, if its serialized session somehow
/// exceeds `budget`, halved and retried (shrink guard) — `emit_sessions` DROPS an
/// over-budget session, and losing a fragment would corrupt the server's bytewise
/// concatenation. Each session carries ONLY `blackboard_json` + the identity
/// envelope, so the server merge `extend`s every once-consumed field exactly once.
fn emit_blackboard_fragments(
    fragments: Vec<Vec<u8>>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    budget: usize,
) -> Vec<Vec<Vec<u8>>> {
    emit_blackboard_fragments_with_strict(
        fragments,
        license_uuid,
        node_id,
        node_name,
        budget,
        false,
    )
    .expect("non-strict blackboard fragment emit is infallible")
}

/// Strict v2 fragment emit used only by the v3-budget fallback: every ordered
/// fragment must be emitted, so a serialization failure or an unsplittable
/// over-budget fragment is an error. Successful halving is retained.
fn emit_blackboard_fragments_strict(
    fragments: Vec<Vec<u8>>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    budget: usize,
) -> Result<Vec<Vec<Vec<u8>>>> {
    emit_blackboard_fragments_with_strict(
        fragments,
        license_uuid,
        node_id,
        node_name,
        budget,
        true,
    )
}

fn emit_blackboard_fragments_with_strict(
    fragments: Vec<Vec<u8>>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    budget: usize,
    strict: bool,
) -> Result<Vec<Vec<Vec<u8>>>> {
    if fragments.is_empty() {
        return Ok(Vec::new());
    }
    let requested = fragments.len();
    let mut pending: VecDeque<Vec<u8>> = fragments.into();
    let mut out = Vec::new();
    let mut emitted = 0usize;
    while let Some(fragment) = pending.pop_front() {
        let fragment_bytes = fragment.len();
        let mut session = IngestSession {
            license_key: license_uuid,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            blackboard_json: Some(fragment),
            ..Default::default()
        };
        let raw = if strict {
            serde_cbor::to_vec(&session).map_err(|error| {
                anyhow::anyhow!(
                    "LTS v2 fallback cannot serialize a blackboard fragment session: {error}"
                )
            })?
        } else {
            let Some(raw) = serialize_or_warn(&session) else {
                continue;
            };
            raw
        };
        if raw.len() > budget {
            if session.blackboard_json.as_ref().is_some_and(|f| f.len() > 1) {
                let mut fragment = session.blackboard_json.take().expect("checked above");
                let tail = fragment.split_off(fragment.len() / 2);
                pending.push_front(tail);
                pending.push_front(fragment);
                continue;
            }
            if strict {
                return Err(anyhow::anyhow!(
                    "LTS v2 fallback blackboard fragment session raw_bytes={} EXCEEDS the {} MiB budget and cannot be split further; refusing partial fallback",
                    raw.len(),
                    budget / (1024 * 1024),
                ));
            }
            let cumulative = LTS_SESSION_TRIMS.fetch_add(1, Ordering::Relaxed) + 1;
            warn!(
                "LTS session budget: blackboard fragment session raw_bytes={} EXCEEDS the {} MiB budget; DROPPED (shrink exhausted); cumulative_trims={cumulative}",
                raw.len(),
                budget / (1024 * 1024),
            );
            continue;
        }
        let chunks = chunk_raw(&raw);
        emitted += 1;
        info!(target: "lqos_lts_volume",
            "LTS2 blackboard fragment session {emitted}: protocol=2 raw_bytes={} fragment_bytes={} chunks={} (requested {requested} fragment(s))",
            raw.len(),
            fragment_bytes,
            chunks.len(),
        );
        out.push(chunks);
    }
    Ok(out)
}

/// Append the pending blackboard fragments as ordered v2 fragment sessions
/// after the data sessions. Ordinary v2 uses the best-effort fragment emitter;
/// v3 builds and the strict v2 retry require every ordered fragment to be
/// emitted without a terminal trim.
///
/// S0 concatenates `blackboard_json` fragments within one server batch; prior
/// batch occupancy or timing may split even a small flush across batches, so
/// this append is not an atomicity guarantee. P2 must replace this pre-existing
/// v2 dependency with cross-batch reassembly.
fn append_v2_board_sessions(
    mut sessions: Vec<EncodedSession>,
    fragments: Vec<Vec<u8>>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    strict: bool,
) -> Result<Vec<EncodedSession>> {
    let fragment_sessions = if strict {
        emit_blackboard_fragments_strict(
            fragments,
            license_uuid,
            node_id,
            node_name,
            LTS_SESSION_BUDGET_BYTES,
        )?
    } else {
        emit_blackboard_fragments(
            fragments,
            license_uuid,
            node_id,
            node_name,
            LTS_SESSION_BUDGET_BYTES,
        )
    };
    sessions.extend(fragment_sessions.into_iter().map(|chunks| EncodedSession {
        encoding: WireEncoding::V2,
        chunks,
        is_telemetry: false,
    }));
    if strict && sessions.len() > v3::ARENA_BATCH_SESSION_LIMIT {
        let total = sessions.len();
        anyhow::bail!(
            "strict flush needs {total} ingest sessions, exceeding the {}-session arena batch limit; refusing partial submission",
            v3::ARENA_BATCH_SESSION_LIMIT
        );
    }
    Ok(sessions)
}

/// Include the v3 refusal cause when a strict v2 fallback fails.
fn v2_fallback_error(
    error: anyhow::Error,
    original_cause: Option<&anyhow::Error>,
) -> anyhow::Error {
    match original_cause {
        Some(cause) => error.context(format!(
            "v2 fallback after v3 budget refusal failed (original cause: {cause:#})"
        )),
        None => error,
    }
}

/// Provides holders for messages that have been received from the ingestor,
/// and not yet submitted to the LTS2 server. It divides many message types by
/// the type, to maximize batching.
pub(crate) struct MessageQueue {
    /// All messages of type `IngestorCommand::General` that have been received,
    /// that haven't been categorized for batching.
    general_queue: Vec<IngestorCommand>,
    circuit_throughput: Vec<CircuitThroughput>,
    circuit_retransmits: Vec<CircuitRetransmits>,
    circuit_rtt: Vec<CircuitRtt>,
    circuit_cake_drops: Vec<CircuitCakeDrops>,
    circuit_cake_marks: Vec<CircuitCakeMarks>,
    site_throughput: Vec<SiteThroughput>,
    site_retransmits: Vec<SiteRetransmits>,
    site_cake_drops: Vec<SiteCakeDrops>,
    site_cake_marks: Vec<SiteCakeMarks>,
    site_rtt: Vec<SiteRtt>,
    /// `.2.2` Shape A: ordered blackboard fragments received this window (each
    /// becomes its own fragment-only session).
    blackboard_fragments: Vec<Vec<u8>>,
    /// Inline P3 RTT p95 extras collected for this window (attached to the
    /// matching shaper/circuit/site rows while converting to v3).
    pending_p3_rtt: P3RttExtras,
    /// P4a Impact/KPI rows queued for the next v3 flush (latest replaces).
    pending_impact_kpi: Option<Vec<ImpactKpi>>,
    /// P4b DNS latency rows queued for the next v3 flush (latest replaces).
    pending_dns_latency: Option<Vec<DnsLatency>>,
    /// P4c CAKE tin rows queued for the next v3 flush (latest replaces).
    pending_cake_tin: Option<Vec<CakeTin>>,
}

/// Derive P3 active memberships from the collected circuit throughput rows:
/// one membership per (timestamp, circuit_hash), sorted and distinct, including
/// rows with zero throughput.
fn active_memberships(rows: &[CircuitThroughput]) -> Vec<ActiveCircuit> {
    let mut memberships: Vec<ActiveCircuit> = rows
        .iter()
        .map(|row| ActiveCircuit {
            timestamp: row.timestamp,
            circuit_hash: row.circuit_hash,
        })
        .collect();
    memberships.sort_by_key(|row| (row.timestamp, row.circuit_hash));
    memberships.dedup();
    memberships
}

/// Append one optional family's split sessions to the flush only when the whole
/// family fits within the combined arena batch limit. An oversized, indivisible
/// or otherwise unencodable family is skipped whole with a diagnostic; base,
/// P2 and board sessions are never displaced and never fail because a
/// transport-only family could not be built.
fn append_optional_family<T>(
    sessions: &mut Vec<EncodedSession>,
    family: &'static str,
    rows: Vec<T>,
    encode: impl FnOnce(Vec<T>) -> Result<Vec<EncodedSession>>,
) {
    if rows.is_empty() {
        return;
    }
    match encode(rows) {
        Ok(family_sessions) => {
            let limit = v3::ARENA_BATCH_SESSION_LIMIT;
            if sessions.len() + family_sessions.len() > limit {
                warn!(
                    "LTS2 v3 optional family {family} skipped: combined flush would need {} sessions ({} existing + {} family), exceeding the {limit}-session arena batch limit",
                    sessions.len() + family_sessions.len(),
                    sessions.len(),
                    family_sessions.len()
                );
                return;
            }
            sessions.extend(family_sessions);
        }
        Err(error) if v3::is_budget_refusal(&error) => {
            warn!("LTS2 v3 optional family {family} skipped whole: {error:#}");
        }
        Err(error) => {
            warn!("LTS2 v3 optional family {family} skipped whole after an encode error: {error:#}");
        }
    }
}

fn append_telemetry_within_limit(
    sessions: &mut Vec<EncodedSession>,
    session: EncodedSession,
    limit: usize,
) -> bool {
    if sessions.len() + 1 > limit {
        false
    } else {
        sessions.push(session);
        true
    }
}

fn ingest_session_has_data(message: &IngestSession) -> bool {
    !message.shaper_throughput.is_empty()
        || !message.shaped_devices.is_empty()
        || !message.network_tree.is_empty()
        || !message.circuit_throughput.is_empty()
        || !message.circuit_retransmits.is_empty()
        || !message.circuit_rtt.is_empty()
        || !message.circuit_cake_drops.is_empty()
        || !message.circuit_cake_marks.is_empty()
        || !message.site_throughput.is_empty()
        || !message.site_retransmits.is_empty()
        || !message.site_cake_drops.is_empty()
        || !message.site_cake_marks.is_empty()
        || !message.site_rtt.is_empty()
        || message
            .shaper_utilization
            .as_ref()
            .is_some_and(|rows| !rows.is_empty())
        || message
            .one_way_flows
            .as_ref()
            .is_some_and(|rows| !rows.is_empty())
        || message
            .two_way_flows
            .as_ref()
            .is_some_and(|rows| !rows.is_empty())
        || message
            .allowed_ips
            .as_ref()
            .is_some_and(|rows| !rows.is_empty())
        || message
            .ignored_ips
            .as_ref()
            .is_some_and(|rows| !rows.is_empty())
        || message
            .blackboard_json
            .as_ref()
            .is_some_and(|bytes| !bytes.is_empty())
        || message
            .flow_count
            .as_ref()
            .is_some_and(|rows| !rows.is_empty())
}

impl MessageQueue {
    pub(crate) fn new() -> Self {
        Self {
            general_queue: Vec::new(),
            circuit_throughput: Vec::new(),
            circuit_retransmits: Vec::new(),
            circuit_rtt: Vec::new(),
            circuit_cake_drops: Vec::new(),
            circuit_cake_marks: Vec::new(),
            site_throughput: Vec::new(),
            site_retransmits: Vec::new(),
            site_cake_drops: Vec::new(),
            site_cake_marks: Vec::new(),
            site_rtt: Vec::new(),
            blackboard_fragments: Vec::new(),
            pending_p3_rtt: P3RttExtras::default(),
            pending_impact_kpi: None,
            pending_dns_latency: None,
            pending_cake_tin: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.general_queue.is_empty()
            && self.circuit_throughput.is_empty()
            && self.circuit_retransmits.is_empty()
            && self.circuit_rtt.is_empty()
            && self.circuit_cake_drops.is_empty()
            && self.circuit_cake_marks.is_empty()
            && self.site_throughput.is_empty()
            && self.site_retransmits.is_empty()
            && self.site_cake_drops.is_empty()
            && self.site_cake_marks.is_empty()
            && self.site_rtt.is_empty()
            && self.blackboard_fragments.is_empty()
            && self.pending_p3_rtt.is_empty()
            && self.pending_impact_kpi.is_none()
            && self.pending_dns_latency.is_none()
            && self.pending_cake_tin.is_none()
    }

    /// `lqos-74t.2.1` instrument: the pending per-window flow-command counts
    /// (one-way + two-way) in the general queue, available even when the box
    /// cannot submit (no license) — the per-window emitted-flow measure the
    /// pre-code `#12` requires vs v2's 50k–466k flows / 20 min. Cold path (one
    /// call per collation flush; default 60 s). Removal gate 2026-12-31
    /// (DRIVER-owned).
    pub(crate) fn pending_flow_counts(&self) -> (usize, usize) {
        let mut one_way = 0usize;
        let mut two_way = 0usize;
        for command in &self.general_queue {
            match command {
                IngestorCommand::OneWayFlow { .. } => one_way += 1,
                IngestorCommand::TwoWayFlow { .. } => two_way += 1,
                _ => {}
            }
        }
        (one_way, two_way)
    }

    pub(crate) fn ingest(&mut self, command: IngestorCommand) {
        match command {
            IngestorCommand::IngestBatchComplete { .. } => {
                tracing::error!("IngestBatchComplete Should Never Reach Here");
            }
            IngestorCommand::CircuitThroughputBatch(batch) => {
                self.circuit_throughput.extend(batch);
            }
            IngestorCommand::CircuitRetransmitsBatch(batch) => {
                self.circuit_retransmits.extend(batch);
            }
            IngestorCommand::CircuitRttBatch(batch) => {
                self.circuit_rtt.extend(batch);
            }
            IngestorCommand::CircuitCakeDropsBatch(batch) => {
                self.circuit_cake_drops.extend(batch);
            }
            IngestorCommand::CircuitCakeMarksBatch(batch) => {
                self.circuit_cake_marks.extend(batch);
            }
            IngestorCommand::SiteThroughputBatch(batch) => {
                self.site_throughput.extend(batch);
            }
            IngestorCommand::SiteRetransmitsBatch(batch) => {
                self.site_retransmits.extend(batch);
            }
            IngestorCommand::SiteCakeDropsBatch(batch) => {
                self.site_cake_drops.extend(batch);
            }
            IngestorCommand::SiteCakeMarksBatch(batch) => {
                self.site_cake_marks.extend(batch);
            }
            IngestorCommand::SiteRttBatch(batch) => {
                self.site_rtt.extend(batch);
            }
            IngestorCommand::BlackboardFragments(fragments) => {
                // `.2.2`: the server byte-concatenates every session's
                // `blackboard_json` within a batch, so two boards in one window
                // would concatenate to invalid CBOR (`trailing data`) and BOTH
                // would be dropped. Keep ONLY the newest board — the pre-.2.2
                // path overwrote `message.blackboard_json` (last wins). A stall
                // (bailed flush) can carry a board into the next window.
                //
                // REV-D3: production ingest routes board fragments HERE,
                // separately from the data-row collection in `collect_message`,
                // so data sessions carry `blackboard_json = None`; the legacy
                // `IngestSession.blackboard_json` field is not populated.
                if !self.blackboard_fragments.is_empty() {
                    warn!(
                        "LTS blackboard: a new board arrived while {} fragment(s) were pending; replacing the older board to avoid a corrupt concatenation",
                        self.blackboard_fragments.len(),
                    );
                    self.blackboard_fragments.clear();
                }
                self.blackboard_fragments.extend(fragments);
            }
            // `insight-g9` REV-C1: the policy emit runs once per submission,
            // ABOVE both spike guards, so a suppressed submission would enqueue
            // policy commands that nothing drains (`general_queue` is drained
            // only by `build_sessions`, after `flush_lts_batch`). Collapse exact
            // repeats at THIS enqueue too, so a refused submission cannot grow
            // the queue. The message-build dedupe still covers items carried
            // across batches.
            IngestorCommand::AllowSubnet(subnet) => {
                if !self.general_queue.iter().any(|queued| {
                    matches!(queued, IngestorCommand::AllowSubnet(existing) if existing == &subnet)
                }) {
                    self.general_queue.push(IngestorCommand::AllowSubnet(subnet));
                }
            }
            IngestorCommand::IgnoreSubnet(subnet) => {
                if !self.general_queue.iter().any(|queued| {
                    matches!(queued, IngestorCommand::IgnoreSubnet(existing) if existing == &subnet)
                }) {
                    self.general_queue.push(IngestorCommand::IgnoreSubnet(subnet));
                }
            }
            IngestorCommand::P3RttExtras(extras) => {
                self.pending_p3_rtt.extend(extras);
            }
            IngestorCommand::ImpactKpiBatch(rows) => {
                if self.pending_impact_kpi.replace(rows).is_some() {
                    warn!(
                        "LTS2 v3 impact_kpi: a new batch arrived before the pending one flushed; replacing it"
                    );
                }
            }
            IngestorCommand::DnsLatencyBatch(rows) => {
                if self.pending_dns_latency.replace(rows).is_some() {
                    warn!(
                        "LTS2 v3 dns_latency: a new batch arrived before the pending one flushed; replacing it"
                    );
                }
            }
            IngestorCommand::CakeTinBatch(rows) => {
                if self.pending_cake_tin.replace(rows).is_some() {
                    warn!(
                        "LTS2 v3 cake_tin: a new batch arrived before the pending one flushed; replacing it"
                    );
                }
            }
            IngestorCommand::DeviceTelemetry(_) => {
                tracing::warn!(
                    "DeviceTelemetry reached MessageQueue::ingest; the ingestor loop owns telemetry state"
                );
            }
            _ => self.general_queue.push(command),
        }
    }

    /// Collect every queued row family into one `IngestSession` envelope and
    /// drain this queue. The board is NOT applied here: production ingest
    /// routes `BlackboardFragments` separately (see [`Self::ingest`] and
    /// REV-D3), so the data sessions carry `blackboard_json = None`.
    fn collect_message(
        &mut self,
        license_uuid: Uuid,
        node_id: &str,
        node_name: &str,
    ) -> IngestSession {
        let mut message = IngestSession {
            license_key: license_uuid,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            ..Default::default()
        };
        general::add_general(&mut message, &mut self.general_queue);
        circuit_throughput::add_circuit_throughput(&mut message, &mut self.circuit_throughput);
        circuit_retransmits::add_circuit_retransmits(&mut message, &mut self.circuit_retransmits);
        circuit_rtt::add_circuit_rtt(&mut message, &mut self.circuit_rtt);
        circuit_cake_drops::add_circuit_cake_drops(&mut message, &mut self.circuit_cake_drops);
        circuit_cake_marks::add_circuit_cake_marks(&mut message, &mut self.circuit_cake_marks);
        site_cake_drops::add_site_cake_drops(&mut message, &mut self.site_cake_drops);
        site_cake_marks::add_site_cake_marks(&mut message, &mut self.site_cake_marks);
        site_retransmits::add_site_retransmits(&mut message, &mut self.site_retransmits);
        site_rtt::add_site_rtt(&mut message, &mut self.site_rtt);
        site_throughput::add_site_throughput(&mut message, &mut self.site_throughput);
        message
    }

    /// `lqos-74t.2.1` STEP 3: build and emit the LTS sessions — the FAST path
    /// (one session when the CBOR fits `LTS_SESSION_BUDGET_BYTES`) or WHOLE-FIELD
    /// packing into multiple sessions; see [`emit_sessions`]. Negotiated v3
    /// uses the separate row-splitting encoder in `v3`.
    pub(crate) fn build_sessions(
        &mut self,
        telemetry: &mut TelemetryGate,
        now: Instant,
    ) -> Result<Vec<EncodedSession>> {
        if !crate::lts2_sys::can_submit_long_term_stats() {
            self.clear();
            telemetry.reset_all();
            return Ok(vec![]);
        }

        // Gather the license info for bundling
        let (license_key, node_id, node_name) = {
            let Ok(lock) = load_config() else {
                warn!("Failed to load config");
                return Ok(vec![]);
            };
            (
                lock.long_term_stats
                    .license_key
                    .clone()
                    .unwrap_or("".to_string()),
                lock.node_id.clone(),
                lock.node_name.clone(),
            )
        };
        let Ok(license_uuid) = Uuid::parse_str(&license_key.replace("-", "")) else {
            return Ok(vec![]);
        };
        self.build_sessions_with_snapshot(
            license_uuid,
            &node_id,
            &node_name,
            telemetry,
            now,
            wire_protocol_snapshot,
        )
    }

    /// Build all ingest sessions for one flush from already validated identity
    /// inputs using the live negotiated protocol snapshot and a fresh
    /// telemetry gate (test convenience).
    #[cfg(test)]
    fn build_sessions_for(
        &mut self,
        license_uuid: Uuid,
        node_id: &str,
        node_name: &str,
    ) -> Result<Vec<EncodedSession>> {
        let mut telemetry = TelemetryGate::new();
        self.build_sessions_with_snapshot(
            license_uuid,
            node_id,
            node_name,
            &mut telemetry,
            Instant::now(),
            wire_protocol_snapshot,
        )
    }

    /// Build all ingest sessions for one flush with validated identity inputs
    /// and a supplied protocol-snapshot provider. The provider is invoked
    /// exactly once before collection and is never reread on the v2 fallback.
    fn build_sessions_with_snapshot(
        &mut self,
        license_uuid: Uuid,
        node_id: &str,
        node_name: &str,
        telemetry: &mut TelemetryGate,
        now: Instant,
        snapshot: impl FnOnce() -> WireProtocolSnapshot,
    ) -> Result<Vec<EncodedSession>> {
        // One protocol snapshot per build: the whole flush is encoded for and
        // tagged with the same negotiated protocol.
        let negotiation = snapshot();
        let scope = TelemetryScope::new(license_uuid, node_id, node_name);
        let telemetry_plan = telemetry.plan(&scope, now, negotiation);

        // `.2.2` Shape A: the board was NOT applied to the data message (it was
        // routed to `blackboard_fragments` in `ingest`), so the packed field
        // sessions carry `blackboard_json = None`. Protocol v3 suppresses the
        // v2 board tail in favor of the dedicated P2 telemetry snapshot. Take
        // the ordered fragments and collect the envelope once; the same
        // envelope backs the flush-only strict v2 retry on a v3 capacity
        // refusal.
        let is_v3 = negotiation.protocol == Some(WIRE_VERSION_V3);
        let raw_fragments = std::mem::take(&mut self.blackboard_fragments);
        let fragments = if is_v3 { Vec::new() } else { raw_fragments };
        let mut message = self.collect_message(license_uuid, node_id, node_name);
        if is_v3 {
            message.blackboard_json = None;
        }
        let has_fragments = !fragments.is_empty();
        let data_has_rows = ingest_session_has_data(&message);
        let include_data_envelope = data_has_rows || has_fragments;

        if is_v3 {
            // P3 inline extras ride every v3 build so p95 RTT and retransmit
            // counts are derived even when no p95 entry exists.
            let p3_extras = Some(std::mem::take(&mut self.pending_p3_rtt));
            let active_rows = active_memberships(&message.circuit_throughput);
            let impact_rows = std::mem::take(&mut self.pending_impact_kpi).unwrap_or_default();
            let dns_rows = std::mem::take(&mut self.pending_dns_latency).unwrap_or_default();
            let cake_rows = std::mem::take(&mut self.pending_cake_tin).unwrap_or_default();

            let mut sessions = if include_data_envelope {
                match v3::encode_v3_sessions(
                    &mut message,
                    license_uuid,
                    node_id,
                    node_name,
                    p3_extras.as_ref(),
                ) {
                    Ok(data_sessions) => data_sessions,
                    Err(error) if v3::is_budget_refusal(&error) && p3_extras.is_some() => {
                        info!(
                            target: "lqos_lts_volume",
                            "LTS2 v3 enriched session refused, retrying base-only v3 without P3 extras: {error:#}"
                        );
                        match v3::encode_v3_sessions(
                            &mut message,
                            license_uuid,
                            node_id,
                            node_name,
                            None,
                        ) {
                            Ok(data_sessions) => data_sessions,
                            Err(error) if v3::is_budget_refusal(&error) => {
                                v3::warn_budget_fallback(&error);
                                return Self::emit_v2_flush(
                                    message,
                                    license_uuid,
                                    node_id,
                                    node_name,
                                    fragments,
                                    true,
                                    Some(&error),
                                );
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Err(error) if v3::is_budget_refusal(&error) => {
                        v3::warn_budget_fallback(&error);
                        return Self::emit_v2_flush(
                            message,
                            license_uuid,
                            node_id,
                            node_name,
                            fragments,
                            true,
                            Some(&error),
                        );
                    }
                    Err(error) => return Err(error),
                }
            } else {
                Vec::new()
            };
            if matches!(telemetry_plan, TelemetryPlan::Due { .. })
                && let Some(snapshot) = telemetry.latest_snapshot()
            {
                match v3::encode_device_telemetry_session(
                    license_uuid,
                    node_id,
                    node_name,
                    snapshot,
                ) {
                    Ok(session) => {
                        if !append_telemetry_within_limit(
                            &mut sessions,
                            session,
                            v3::ARENA_BATCH_SESSION_LIMIT,
                        ) {
                            warn!(
                                "device_telemetry snapshot skipped: combined flush would need {} sessions, exceeding the {}-session arena batch limit; retaining snapshot for retry",
                                sessions.len() + 1,
                                v3::ARENA_BATCH_SESSION_LIMIT
                            );
                        }
                    }
                    Err(error) => {
                        warn!(
                            "device_telemetry snapshot not sent and retained for retry: {error}"
                        );
                    }
                }
            }
            // Optional families are appended only after the base and telemetry
            // sessions are reserved, and only when the whole family fits the
            // combined session limit. One family per dedicated session set.
            append_optional_family(
                &mut sessions,
                "active_circuit_hashes",
                active_rows,
                |rows| {
                    v3::encode_active_circuit_sessions(
                        rows,
                        license_uuid,
                        node_id,
                        node_name,
                        MAX_SESSION_BYTES,
                    )
                },
            );
            append_optional_family(&mut sessions, "impact_kpi", impact_rows, |rows| {
                v3::encode_impact_kpi_sessions(
                    rows,
                    license_uuid,
                    node_id,
                    node_name,
                    MAX_SESSION_BYTES,
                )
            });
            append_optional_family(&mut sessions, "dns_latency", dns_rows, |rows| {
                v3::encode_dns_latency_sessions(
                    rows,
                    license_uuid,
                    node_id,
                    node_name,
                    MAX_SESSION_BYTES,
                )
            });
            append_optional_family(&mut sessions, "cake_tin", cake_rows, |rows| {
                v3::encode_cake_tin_sessions(
                    rows,
                    license_uuid,
                    node_id,
                    node_name,
                    MAX_SESSION_BYTES,
                )
            });
            Ok(sessions)
        } else {
            if !include_data_envelope {
                return Ok(vec![]);
            }
            Self::emit_v2_flush(
                message,
                license_uuid,
                node_id,
                node_name,
                fragments,
                false,
                None,
            )
        }
    }

    /// Emit the v2 session set for one flush from the already-collected
    /// envelope. Ordinary FRESH/Some(2) uses the best-effort emit; the v3-budget
    /// retry (`strict`) requires complete output and the local combined
    /// data-plus-board 60-session limit. Sticky negotiation state is never
    /// touched here.
    fn emit_v2_flush(
        mut message: IngestSession,
        license_uuid: Uuid,
        node_id: &str,
        node_name: &str,
        fragments: Vec<Vec<u8>>,
        strict: bool,
        original_cause: Option<&anyhow::Error>,
    ) -> Result<Vec<EncodedSession>> {
        let data_sessions = if strict {
            emit_sessions_strict(
                &mut message,
                license_uuid,
                node_id,
                node_name,
                LTS_SESSION_BUDGET_BYTES,
            )
        } else {
            emit_sessions(
                &mut message,
                license_uuid,
                node_id,
                node_name,
                LTS_SESSION_BUDGET_BYTES,
            )
        };
        let data_sessions = match data_sessions {
            Ok(sessions) => sessions,
            Err(error) => return Err(v2_fallback_error(error, original_cause)),
        };
        let data_sessions = data_sessions
            .into_iter()
            .map(|chunks| EncodedSession {
                encoding: WireEncoding::V2,
                chunks,
                is_telemetry: false,
            })
            .collect();
        let encoded = append_v2_board_sessions(
            data_sessions,
            fragments,
            license_uuid,
            node_id,
            node_name,
            strict,
        );
        let encoded = match encoded {
            Ok(sessions) => sessions,
            Err(error) => return Err(v2_fallback_error(error, original_cause)),
        };
        Ok(encoded)
    }

    pub(crate) fn clear(&mut self) {
        self.general_queue.clear();
        self.circuit_throughput.clear();
        self.circuit_retransmits.clear();
        self.circuit_rtt.clear();
        self.circuit_cake_drops.clear();
        self.circuit_cake_marks.clear();
        self.site_throughput.clear();
        self.site_retransmits.clear();
        self.site_cake_drops.clear();
        self.site_cake_marks.clear();
        self.site_rtt.clear();
        self.blackboard_fragments.clear();
        self.pending_p3_rtt = P3RttExtras::default();
        self.pending_impact_kpi = None;
        self.pending_dns_latency = None;
        self.pending_cake_tin = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lts2_sys::protocol_v3::fixture_data;
    use crate::lts2_sys::shared_types::{
        CircuitRtt, CircuitThroughput, FlowCount, NetworkTree, OneWayFlow, ShapedDevices,
        ShaperThroughput, ShaperUtilization, SiteRtt, TwoWayFlow,
    };
    use std::net::{IpAddr, Ipv4Addr};

    fn local_ip() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))
    }

    fn remote_ip() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 20))
    }

    fn two_way(port: u16) -> TwoWayFlow {
        TwoWayFlow {
            start_time: 1_700_000_000,
            end_time: 1_700_000_010,
            local_ip: local_ip(),
            remote_ip: remote_ip(),
            protocol: 6,
            dst_port: 443,
            src_port: port,
            bytes_down: 1_000_000,
            bytes_up: 250_000,
            retransmit_times_down: Vec::new(),
            retransmit_times_up: Vec::new(),
            rtt: [12_000.0, 15_000.0],
            circuit_hash: 42,
            packets_down: Some(1_000),
            packets_up: Some(250),
        }
    }

    fn one_way(port: u16) -> OneWayFlow {
        OneWayFlow {
            start_time: 1_700_000_000,
            end_time: 1_700_000_010,
            local_ip: local_ip(),
            remote_ip: remote_ip(),
            protocol: 17,
            dst_port: 443,
            src_port: port,
            bytes: 512,
            circuit_hash: 42,
        }
    }

    /// `lqos-74t.2.1` arithmetic: the per-ENTRY CBOR cost grounds the 16 MiB
    /// flow threshold. The ingestor inflates ONE `IngestSession`; a session
    /// with N flow entries (one-way + two-way) is ~N × `per_entry`. Measured
    /// here so the live instrument's `raw_bytes` can be read against the limit
    /// reproducibly.
    #[test]
    fn ingest_session_size_per_flow_grounds_the_16mib_threshold() {
        let n = 1_000usize;
        let empty = serde_cbor::to_vec(&IngestSession::default())
            .expect("empty session serializes")
            .len();
        let message = IngestSession {
            two_way_flows: Some((0..n).map(|i| two_way(1_000 + i as u16)).collect()),
            one_way_flows: Some((0..n).map(|i| one_way(2_000 + i as u16)).collect()),
            ..Default::default()
        };
        let raw = serde_cbor::to_vec(&message)
            .expect("session serializes")
            .len();
        // 2*n flow ENTRIES (n two-way + n one-way); `per_entry` is per flow row.
        let entries = 2 * n;
        let per_entry = (raw - empty) / entries;
        assert!(raw > empty, "flows must add bytes");
        // Sanity bound: a flow entry is well under 400 B ⇒ 16 MiB holds
        // > ~40k flow entries before the ingest limit is reached.
        assert!(
            per_entry < 400,
            "per-entry CBOR unexpectedly large: {per_entry} B"
        );
        let threshold_entries = (16 * 1024 * 1024) / per_entry;
        assert!(
            threshold_entries > 10_000,
            "16 MiB entry threshold unexpectedly small: {threshold_entries}"
        );
        println!(
            "ingest session size: empty={empty}B raw({entries} entries)={raw}B per_entry={per_entry}B 16MiB_entries~{threshold_entries}"
        );
    }

    fn session_two_way(n: usize) -> IngestSession {
        IngestSession {
            license_key: Uuid::nil(),
            node_id: "node".to_string(),
            node_name: "Node".to_string(),
            two_way_flows: Some(
                (0..n)
                    .map(|i| two_way(1_000 + (i % 50_000) as u16))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    /// Deterministic 3.0.18 v2 `IngestSession` used to freeze
    /// `protocol_v3/fixtures/v2-3.0.18.cbor`. Fixed literal inner blobs and
    /// ordered-map blackboard bytes avoid randomized `HashMap` ordering.
    fn fixture_p1_v2_session() -> IngestSession {
        let tick = fixture_data::TICK;
        IngestSession {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            shaper_throughput: vec![ShaperThroughput {
                tick,
                bytes_per_second_down: 125_000,
                bytes_per_second_up: 45_000,
                shaped_bytes_per_second_down: 100_000,
                shaped_bytes_per_second_up: 40_000,
                packets_down: 1_200,
                packets_up: 900,
                tcp_packets_down: 800,
                tcp_packets_up: 600,
                udp_packets_down: 300,
                udp_packets_up: 250,
                icmp_packets_down: 20,
                icmp_packets_up: 10,
                max_rtt: Some(18.5),
                min_rtt: Some(4.25),
                median_rtt: Some(9.75),
                tcp_retransmits_down: 3,
                tcp_retransmits_up: 2,
                cake_marks_down: 7,
                cake_marks_up: 5,
                cake_drops_down: 4,
                cake_drops_up: 1,
            }],
            shaped_devices: vec![ShapedDevices {
                tick,
                blob: fixture_data::shaped_devices_blob(),
            }],
            network_tree: vec![NetworkTree {
                tick,
                blob: fixture_data::network_tree_blob(),
            }],
            circuit_throughput: vec![CircuitThroughput {
                timestamp: tick,
                circuit_hash: 1001,
                download_bytes: 900_000,
                upload_bytes: 120_000,
                packets_down: 800,
                packets_up: 500,
                tcp_packets_down: 600,
                tcp_packets_up: 400,
                udp_packets_down: 150,
                udp_packets_up: 90,
                icmp_packets_down: 50,
                icmp_packets_up: 10,
            }],
            circuit_retransmits: vec![CircuitRetransmits {
                timestamp: tick,
                circuit_hash: 1001,
                tcp_retransmits_down: 11,
                tcp_retransmits_up: 4,
            }],
            circuit_rtt: vec![CircuitRtt {
                timestamp: tick,
                circuit_hash: 1001,
                median_rtt: 14.5,
            }],
            circuit_cake_drops: vec![CircuitCakeDrops {
                timestamp: tick,
                circuit_hash: 1001,
                cake_drops_down: 3,
                cake_drops_up: 2,
            }],
            circuit_cake_marks: vec![CircuitCakeMarks {
                timestamp: tick,
                circuit_hash: 1001,
                cake_marks_down: 6,
                cake_marks_up: 5,
            }],
            site_cake_drops: vec![SiteCakeDrops {
                timestamp: tick,
                site_hash: 2001,
                cake_drops_down: 8,
                cake_drops_up: 7,
            }],
            site_cake_marks: vec![SiteCakeMarks {
                timestamp: tick,
                site_hash: 2001,
                cake_marks_down: 12,
                cake_marks_up: 10,
            }],
            site_retransmits: vec![SiteRetransmits {
                timestamp: tick,
                site_hash: 2001,
                tcp_retransmits_down: 21,
                tcp_retransmits_up: 8,
            }],
            site_rtt: vec![SiteRtt {
                timestamp: tick,
                site_hash: 2001,
                median_rtt: 22.25,
            }],
            site_throughput: vec![SiteThroughput {
                timestamp: tick,
                site_hash: 2001,
                download_bytes: 1_200_000,
                upload_bytes: 300_000,
                packets_down: 1_000,
                packets_up: 700,
                packets_tcp_down: 700,
                packets_tcp_up: 500,
                packets_udp_down: 200,
                packets_udp_up: 150,
                packets_icmp_down: 60,
                packets_icmp_up: 25,
            }],
            shaper_utilization: Some(vec![ShaperUtilization {
                tick,
                average_cpu: 23.5,
                peak_cpu: 61.25,
                memory_percent: 42.75,
            }]),
            one_way_flows: Some(vec![OneWayFlow {
                start_time: tick,
                end_time: tick + 15,
                local_ip: "192.0.2.10".parse().expect("valid fixture IP address"),
                remote_ip: "198.51.100.20".parse().expect("valid fixture IP address"),
                protocol: 17,
                dst_port: 53,
                src_port: 40001,
                bytes: 512,
                circuit_hash: 1001,
            }]),
            two_way_flows: Some(vec![TwoWayFlow {
                start_time: tick,
                end_time: tick + 10,
                local_ip: "192.0.2.10".parse().expect("valid fixture IP address"),
                remote_ip: "198.51.100.20".parse().expect("valid fixture IP address"),
                protocol: 6,
                dst_port: 443,
                src_port: 40002,
                bytes_down: 1_500_000,
                bytes_up: 250_000,
                retransmit_times_down: vec![1_000, 2_000, 3_000],
                retransmit_times_up: vec![500, 1_500],
                rtt: [12_000.0, 15_000.0],
                circuit_hash: 1001,
                packets_down: Some(1_200),
                packets_up: Some(300),
            }]),
            allowed_ips: Some(vec!["10.0.0.0/8".to_string(), "192.168.0.0/16".to_string()]),
            ignored_ips: None,
            blackboard_json: Some(fixture_data::blackboard_cbor()),
            flow_count: Some(vec![FlowCount {
                timestamp: tick,
                count: 321,
            }]),
        }
    }

    /// Frozen v2 wire fixture from shaper 3.0.18 (producer revision
    /// b060340bb0722fb40bd3460f95f2a3ca1bd6bb99): current serialization must
    /// match the pinned bytes and hash, and the fixture is never regenerated.
    #[test]
    fn frozen_v2_fixture_matches_current_serialization() {
        const FROZEN_V2_SHA256: &str =
            "07d523b4b596f4b13295b4159c45b156d1b1456f3bcefee64837d60db97aea85";
        const FROZEN_V2: &[u8] =
            include_bytes!("../../protocol_v3/fixtures/v2-3.0.18.cbor");

        let raw = serialize_or_warn(&fixture_p1_v2_session()).expect("fixture serializes");
        assert_eq!(raw, FROZEN_V2);
        use sha2::{Digest as _, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(FROZEN_V2);
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(digest, FROZEN_V2_SHA256);
    }

    /// STEP 3 FAST path: a session within the budget packs to ONE session with
    /// NO trims (the pre-guardrail behaviour).
    #[test]
    fn step3_under_budget_packs_one_session_without_trims() {
        let mut message = session_two_way(10);
        let original = message.two_way_flows.as_ref().map_or(0, Vec::len);
        let (sessions, trimmed) =
            pack_sessions(&mut message, Uuid::nil(), "node", "Node", 64 * 1024 * 1024);
        assert_eq!(sessions.len(), 1, "under budget must be one session");
        assert!(
            trimmed.is_empty(),
            "no field should be trimmed: {trimmed:?}"
        );
        let retained = sessions[0].two_way_flows.as_ref().map_or(0, Vec::len);
        assert_eq!(retained, original, "whole-field packing is lossless");
    }

    /// STEP 3 SPLIT: when MULTIPLE whole fields together exceed the budget but
    /// each fits alone, the packer emits ≥2 sessions, each VERIFIED under the
    /// budget, and the union of every field's rows is the original (lossless —
    /// whole-field granularity, NO row sub-slicing).
    #[test]
    fn step3_over_budget_splits_losslessly_and_bounds_each_session() {
        let mut message = IngestSession {
            license_key: Uuid::nil(),
            node_id: "node".to_string(),
            node_name: "Node".to_string(),
            one_way_flows: Some((0..300).map(|i| one_way(1_000 + i as u16)).collect()),
            two_way_flows: Some((0..300).map(|i| two_way(1_000 + i as u16)).collect()),
            ..Default::default()
        };
        let original_one = message.one_way_flows.as_ref().map_or(0, Vec::len);
        let original_two = message.two_way_flows.as_ref().map_or(0, Vec::len);
        // A budget that fits EACH whole field alone but NOT both together ⇒ the
        // packer must split (no row sub-slicing).
        let base = IngestSession {
            license_key: Uuid::nil(),
            node_id: "node".to_string(),
            node_name: "Node".to_string(),
            ..Default::default()
        };
        let base_len = cbor_len(&base);
        let one_sz = cbor_len(&message.one_way_flows) + SESSION_FIELD_OVERHEAD_BYTES;
        let two_sz = cbor_len(&message.two_way_flows) + SESSION_FIELD_OVERHEAD_BYTES;
        let budget = base_len + one_sz.max(two_sz) + 64;
        let (sessions, trimmed) = pack_sessions(&mut message, Uuid::nil(), "node", "Node", budget);
        assert!(
            sessions.len() >= 2,
            "two whole fields over the budget must split: {} session(s)",
            sessions.len()
        );
        assert!(
            trimmed.is_empty(),
            "no single field is oversized here: {trimmed:?}"
        );
        let mut retained_one = 0usize;
        let mut retained_two = 0usize;
        for session in &sessions {
            let raw = serde_cbor::to_vec(session).expect("session serializes");
            assert!(
                raw.len() < budget,
                "session raw {} >= budget {budget}",
                raw.len()
            );
            retained_one += session.one_way_flows.as_ref().map_or(0, Vec::len);
            retained_two += session.two_way_flows.as_ref().map_or(0, Vec::len);
        }
        assert_eq!(
            retained_one, original_one,
            "the split preserves every one-way row"
        );
        assert_eq!(
            retained_two, original_two,
            "the split preserves every two-way row"
        );
    }

    /// STEP 3 TRIM: an atomic whole field that alone exceeds the budget is a
    /// terminal accounted drop (returned in `trimmed`, never shipped).
    #[test]
    fn step3_oversized_atomic_field_is_trimmed_not_shipped() {
        let mut message = IngestSession {
            license_key: Uuid::nil(),
            node_id: "node".to_string(),
            node_name: "Node".to_string(),
            blackboard_json: Some(vec![7u8; 200_000]),
            two_way_flows: Some(vec![two_way(1_000)]),
            ..Default::default()
        };
        let budget = 8 * 1024;
        let (sessions, trimmed) = pack_sessions(&mut message, Uuid::nil(), "node", "Node", budget);
        assert!(
            trimmed
                .iter()
                .any(|(field, _)| *field == SessionField::BlackboardJson),
            "the oversized blackboard must be trimmed: {trimmed:?}"
        );
        for session in &sessions {
            assert!(
                session.blackboard_json.is_none(),
                "a trimmed field must never ship"
            );
            let raw = serde_cbor::to_vec(session).expect("session serializes");
            assert!(
                raw.len() < budget,
                "session raw {} >= budget {budget}",
                raw.len()
            );
        }
    }

    /// `.2.2` Shape A oracle: a board split into fragments emits fragment-only
    /// sessions (one per fragment), each within the budget, whose
    /// `blackboard_json` byte-concatenates back to the original board — exactly
    /// the server's `merge_ingest_sessions` semantics. No trim may increment.
    #[test]
    fn blackboard_fragments_emit_in_budget_sessions_that_reassemble() {
        // Deterministic pseudo-random board spanning > 2 fragments.
        let board: Vec<u8> = (0..(BLACKBOARD_FRAGMENT_MAX_BYTES * 2 + 1234))
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        let fragments: Vec<Vec<u8>> = board
            .chunks(BLACKBOARD_FRAGMENT_MAX_BYTES)
            .map(<[u8]>::to_vec)
            .collect();
        assert_eq!(fragments.len(), 3);

        let before = LTS_SESSION_TRIMS.load(Ordering::Relaxed);
        let sessions = emit_blackboard_fragments(
            fragments,
            Uuid::nil(),
            "node",
            "Node",
            LTS_SESSION_BUDGET_BYTES,
        );
        assert_eq!(sessions.len(), 3, "one session per ordered fragment");
        assert_eq!(
            LTS_SESSION_TRIMS.load(Ordering::Relaxed),
            before,
            "no fragment session may be trimmed"
        );

        let mut rebuilt = Vec::new();
        for chunks in &sessions {
            let compressed: Vec<u8> = chunks.iter().flatten().copied().collect();
            let raw =
                miniz_oxide::inflate::decompress_to_vec(&compressed).expect("session inflates");
            assert!(
                raw.len() <= LTS_SESSION_BUDGET_BYTES,
                "fragment session raw {} must fit the budget",
                raw.len()
            );
            let session: IngestSession = serde_cbor::from_slice(&raw).expect("session decodes");
            rebuilt.extend(session.blackboard_json.expect("fragment present"));
        }
        assert_eq!(rebuilt, board, "fragments must reassemble in order");
    }

    /// `.2.2` oracle: two boards in one window must NOT concatenate (the server
    /// byte-concatenates sessions, so board1||board2 would decode as invalid
    /// CBOR / trailing data). The newest board replaces the pending one — the
    /// pre-.2.2 last-wins overwrite — and the emit path reassembles ONLY the
    /// last board.
    #[test]
    fn a_second_board_in_one_window_replaces_the_pending_board() {
        let mut queue = MessageQueue::new();
        queue.ingest(IngestorCommand::BlackboardFragments(vec![
            vec![1u8; 4],
            vec![2u8; 4],
        ]));
        assert_eq!(
            queue.blackboard_fragments,
            vec![vec![1u8; 4], vec![2u8; 4]]
        );

        let latest = vec![vec![9u8; 3], vec![8u8; 5]];
        queue.ingest(IngestorCommand::BlackboardFragments(latest.clone()));
        assert_eq!(
            queue.blackboard_fragments, latest,
            "the newest board replaces (never concatenates) the pending one"
        );

        // The emit path must reassemble ONLY the last board.
        let sessions = emit_blackboard_fragments(
            std::mem::take(&mut queue.blackboard_fragments),
            Uuid::nil(),
            "node",
            "Node",
            LTS_SESSION_BUDGET_BYTES,
        );
        let mut rebuilt = Vec::new();
        for chunks in &sessions {
            let compressed: Vec<u8> = chunks.iter().flatten().copied().collect();
            let raw =
                miniz_oxide::inflate::decompress_to_vec(&compressed).expect("session inflates");
            let session: IngestSession = serde_cbor::from_slice(&raw).expect("session decodes");
            rebuilt.extend(session.blackboard_json.expect("fragment present"));
        }
        let expected: Vec<u8> = latest.into_iter().flatten().collect();
        assert_eq!(rebuilt, expected, "only the last board is emitted");
    }

    /// `insight-g9`: the policy lists are re-emitted on every submission, so one
    /// batch can carry the same subnets repeatedly. The general arms keep the
    /// FIRST occurrence only (in the order they consume it), and a single emit
    /// is unchanged.
    ///
    /// REV-T3: the order pinned below is DRAIN order — `add_general` drains with
    /// `pop()`, so the fixture is written reversed. Production payload order is
    /// therefore reverse-of-config, a PRE-EXISTING property of that drain; this
    /// test neither changes nor endorses it.
    #[test]
    fn repeated_policy_commands_keep_one_entry_per_subnet() {
        // Written in reverse of `expected_*` because the drain is `pop()`.
        fn policy_queue() -> Vec<IngestorCommand> {
            vec![
                IngestorCommand::IgnoreSubnet("198.51.100.0/24".to_string()),
                IngestorCommand::IgnoreSubnet("192.168.0.0/16".to_string()),
                IngestorCommand::AllowSubnet("100.64.0.0/10".to_string()),
                IngestorCommand::AllowSubnet("10.0.0.0/8".to_string()),
            ]
        }

        let expected_allowed = Some(vec!["10.0.0.0/8".to_string(), "100.64.0.0/10".to_string()]);
        let expected_ignored = Some(vec![
            "192.168.0.0/16".to_string(),
            "198.51.100.0/24".to_string(),
        ]);

        let mut message = IngestSession::default();
        let mut first_tick = policy_queue();
        super::general::add_general(&mut message, &mut first_tick);
        assert_eq!(
            message.allowed_ips, expected_allowed,
            "a single emit is unchanged"
        );
        assert_eq!(
            message.ignored_ips, expected_ignored,
            "a single emit is unchanged"
        );

        let mut second_tick = policy_queue();
        super::general::add_general(&mut message, &mut second_tick);
        assert_eq!(
            message.allowed_ips, expected_allowed,
            "a repeated emit adds no entries and keeps first-seen order"
        );
        assert_eq!(
            message.ignored_ips, expected_ignored,
            "a repeated emit adds no entries and keeps first-seen order"
        );
    }

    /// `insight-g9` REV-T2: `build_sessions` drains `general_queue` through
    /// `add_general`, so the enqueue-level collapse is the bound the packer
    /// actually sees. Two identical allow and two identical ignore commands
    /// through `ingest` leave exactly one of each queued.
    #[test]
    fn ingest_collapses_repeated_policy_commands() {
        let mut queue = MessageQueue::new();
        for _ in 0..2 {
            queue.ingest(IngestorCommand::AllowSubnet("10.0.0.0/8".to_string()));
            queue.ingest(IngestorCommand::AllowSubnet("172.16.0.0/12".to_string()));
            queue.ingest(IngestorCommand::IgnoreSubnet("192.168.0.0/16".to_string()));
            queue.ingest(IngestorCommand::IgnoreSubnet("10.99.0.0/16".to_string()));
            // The same CIDR on BOTH variants: an ignore must not suppress the
            // allow of equal value, and vice versa.
            queue.ingest(IngestorCommand::AllowSubnet("203.0.113.0/24".to_string()));
            queue.ingest(IngestorCommand::IgnoreSubnet("203.0.113.0/24".to_string()));
        }

        let mut allowed = Vec::new();
        let mut ignored = Vec::new();
        for command in &queue.general_queue {
            match command {
                IngestorCommand::AllowSubnet(subnet) => allowed.push(subnet.as_str()),
                IngestorCommand::IgnoreSubnet(subnet) => ignored.push(subnet.as_str()),
                _ => {}
            }
        }
        assert_eq!(
            allowed,
            vec!["10.0.0.0/8", "172.16.0.0/12", "203.0.113.0/24"],
            "one push per distinct allow VALUE, in push order"
        );
        assert_eq!(
            ignored,
            vec!["192.168.0.0/16", "10.99.0.0/16", "203.0.113.0/24"],
            "one push per distinct ignore VALUE, in push order"
        );
    }

    const V3_EXISTING_FIXTURE: &[u8] =
        include_bytes!("../../protocol_v3/fixtures/v3-existing.cbor");

    fn inflate_v3_chunks(chunks: &[Vec<u8>]) -> Vec<u8> {
        let compressed: Vec<u8> = chunks.iter().flatten().copied().collect();
        miniz_oxide::inflate::decompress_to_vec(&compressed).expect("v3 session inflates")
    }

    /// Fallback: the unchanged v2 emit path inflates to the frozen 3.0.18
    /// fixture bytes exactly.
    #[test]
    fn v2_fallback_emit_sessions_matches_frozen_fixture_bytes() {
        const FROZEN_V2: &[u8] =
            include_bytes!("../../protocol_v3/fixtures/v2-3.0.18.cbor");
        let mut message = fixture_p1_v2_session();
        let sessions = emit_sessions(
            &mut message,
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            LTS_SESSION_BUDGET_BYTES,
        )
        .expect("v2 fixture encodes");
        assert_eq!(sessions.len(), 1);
        let raw = inflate_v3_chunks(&sessions[0]);
        assert_eq!(raw, FROZEN_V2, "fallback bytes must equal the frozen v2 fixture");
    }

    /// v3 golden: the data path encodes `[0x03] + CBOR(Session)` and the
    /// inflated bytes equal the frozen `v3-existing.cbor` fixture body.
    #[test]
    fn v3_encoding_matches_frozen_v3_fixture_bytes() {
        use crate::lts2_sys::control_channel::WireEncoding;
        let mut message = fixture_p1_v2_session();
        let sessions = v3::encode_v3_sessions(
            &mut message,
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            None,
        )
        .expect("v3 fixture encodes");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].encoding, WireEncoding::V3);
        let raw = inflate_v3_chunks(&sessions[0].chunks);
        let mut expected = vec![WIRE_VERSION_V3];
        expected.extend_from_slice(V3_EXISTING_FIXTURE);
        assert_eq!(
            raw, expected,
            "v3 golden bytes must equal [0x03] + frozen fixture"
        );
    }

    /// Large flow windows split row-wise across 4 MiB sessions without losing
    /// rows, order, or any other family.
    #[test]
    fn v3_large_flows_split_lossless_within_budget() {
        use crate::lts2_sys::control_channel::WireEncoding;
        use crate::lts2_sys::protocol_v3::{MAX_SESSION_BYTES, Session};
        use crate::lts2_sys::shared_types::ShapedDevices;

        let two_way_count = 66_000usize;
        let one_way_count = 10usize;
        let mut two_way_rows = Vec::with_capacity(two_way_count);
        for i in 0..two_way_count {
            let mut row = two_way(1_000 + (i % 50_000) as u16);
            row.bytes_down = i as u64;
            row.start_time = 1_700_000_000 + i as u64;
            two_way_rows.push(row);
        }
        let mut one_way_rows = Vec::with_capacity(one_way_count);
        for i in 0..one_way_count {
            let mut row = one_way(2_000 + i as u16);
            row.bytes = 100 + i as u64;
            one_way_rows.push(row);
        }
        let board = fixture_data::blackboard_cbor();
        let shaped_blob = fixture_data::shaped_devices_blob();
        let tree_blob = fixture_data::network_tree_blob();
        let mut message = IngestSession {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            shaped_devices: vec![ShapedDevices {
                tick: fixture_data::TICK,
                blob: shaped_blob.clone(),
            }],
            network_tree: vec![NetworkTree {
                tick: fixture_data::TICK,
                blob: tree_blob.clone(),
            }],
            one_way_flows: Some(one_way_rows),
            two_way_flows: Some(two_way_rows),
            allowed_ips: Some(vec!["10.0.0.0/8".to_string()]),
            ignored_ips: Some(vec!["172.16.0.0/12".to_string()]),
            shaper_utilization: Some(vec![ShaperUtilization {
                tick: fixture_data::TICK,
                average_cpu: 1.0,
                peak_cpu: 2.0,
                memory_percent: 3.0,
            }]),
            blackboard_json: Some(board.clone()),
            flow_count: Some(vec![FlowCount {
                timestamp: fixture_data::TICK,
                count: 66_000,
            }]),
            ..Default::default()
        };

        let sessions = v3::encode_v3_sessions(
            &mut message,
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            None,
        )
        .expect("large flow session splits");
        assert!(
            sessions.len() >= 2 && sessions.len() <= v3::ARENA_BATCH_SESSION_LIMIT,
            "expected a bounded split, got {} session(s)",
            sessions.len()
        );

        let mut decoded_two_way = Vec::new();
        let mut decoded_one_way = Vec::new();
        let mut shaped_rows = 0usize;
        let mut tree_rows = 0usize;
        let mut flow_count_rows = 0usize;
        let mut util_rows = 0usize;
        let mut allowed = Vec::new();
        let mut ignored = Vec::new();
        let mut rebuilt_board = Vec::new();
        for session in &sessions {
            assert_eq!(session.encoding, WireEncoding::V3);
            let raw = inflate_v3_chunks(&session.chunks);
            assert!(
                raw.len() <= MAX_SESSION_BYTES,
                "session raw {} exceeds budget",
                raw.len()
            );
            assert_eq!(raw.first().copied(), Some(WIRE_VERSION_V3));
            let decoded: Session =
                serde_cbor::from_slice(&raw[1..]).expect("split session decodes");
            assert_eq!(decoded.license_key, fixture_data::license_key());
            assert_eq!(decoded.node_id, fixture_data::NODE_ID);
            assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
            shaped_rows += decoded.shaped_devices.len();
            tree_rows += decoded.network_tree.len();
            flow_count_rows += decoded.flow_count.as_ref().map_or(0, Vec::len);
            util_rows += decoded.shaper_utilization.as_ref().map_or(0, Vec::len);
            for row in decoded.shaped_devices {
                assert_eq!(row.tick, fixture_data::TICK);
                assert_eq!(row.blob.as_slice(), shaped_blob.as_slice());
            }
            for row in decoded.network_tree {
                assert_eq!(row.tick, fixture_data::TICK);
                assert_eq!(row.blob.as_slice(), tree_blob.as_slice());
            }
            allowed.extend(decoded.allowed_ips.unwrap_or_default());
            ignored.extend(decoded.ignored_ips.unwrap_or_default());
            if let Some(board) = decoded.blackboard_json {
                rebuilt_board.extend(board);
            }
            decoded_two_way.extend(decoded.two_way_flows.unwrap_or_default());
            decoded_one_way.extend(decoded.one_way_flows.unwrap_or_default());
        }
        assert_eq!(decoded_two_way.len(), two_way_count, "no two-way row lost");
        assert_eq!(decoded_one_way.len(), one_way_count, "no one-way row lost");
        assert_eq!(
            decoded_two_way
                .iter()
                .map(|row| row.bytes_down)
                .collect::<Vec<_>>(),
            (0..two_way_count as u64).collect::<Vec<_>>(),
            "two-way row order is preserved across split sessions"
        );
        assert_eq!(
            decoded_one_way
                .iter()
                .map(|row| row.bytes)
                .collect::<Vec<_>>(),
            (0..one_way_count as u64).map(|i| 100 + i).collect::<Vec<_>>(),
            "one-way row order is preserved"
        );
        assert_eq!(shaped_rows, 1);
        assert_eq!(tree_rows, 1);
        assert_eq!(flow_count_rows, 1);
        assert_eq!(util_rows, 1);
        assert_eq!(allowed, vec!["10.0.0.0/8".to_string()]);
        assert_eq!(ignored, vec!["172.16.0.0/12".to_string()]);
        assert_eq!(rebuilt_board, board, "blackboard survives data splits");
    }

    /// A v3 queue built before a downgrade is diagnosed and rejected by the
    /// send guard; queued v2 remains compatible with every connection.
    #[test]
    fn v3_queued_downgrade_is_rejected_while_v2_stays_compatible() {
        use crate::lts2_sys::control_channel::{
            WireEncoding, WireProtocolSnapshot, chunks_permitted_on_connection,
        };
        let mut message = session_two_way(2);
        let sessions = v3::encode_v3_sessions(&mut message, Uuid::nil(), "node", "Node", None)
            .expect("v3 sessions encode");
        assert_eq!(sessions[0].encoding, WireEncoding::V3);
        let v2_snapshot = WireProtocolSnapshot { protocol: Some(2) };
        assert!(
            !chunks_permitted_on_connection(sessions[0].encoding, v2_snapshot),
            "stale v3 must never be transmitted on a v2 connection"
        );
        let v3_snapshot = WireProtocolSnapshot { protocol: Some(3) };
        assert!(chunks_permitted_on_connection(
            WireEncoding::V3,
            v3_snapshot
        ));
        for snapshot in [WireProtocolSnapshot::FRESH, v2_snapshot, v3_snapshot] {
            assert!(chunks_permitted_on_connection(
                WireEncoding::V2,
                snapshot
            ));
        }
    }

    fn flush_sample_queue() -> MessageQueue {
        let mut queue = MessageQueue::new();
        // Ingested in reverse of the expected drain order because `add_general`
        // drains with `pop()` (see `repeated_policy_commands_keep_one_entry_per_subnet`).
        queue.ingest(IngestorCommand::ShapedDevices {
            timestamp: 1_700_000_060,
            devices: b"devices-second".to_vec(),
        });
        queue.ingest(IngestorCommand::ShapedDevices {
            timestamp: 1_700_000_000,
            devices: b"devices-first".to_vec(),
        });
        queue.ingest(IngestorCommand::AllowSubnet("10.0.0.0/8".to_string()));
        queue.ingest(IngestorCommand::IgnoreSubnet("172.16.0.0/12".to_string()));
        queue.ingest(IngestorCommand::BlackboardFragments(vec![
            b"board-alpha|".to_vec(),
            b"board-beta".to_vec(),
        ]));
        queue
    }

    fn oversized_flush_queue(big_blob: Vec<u8>) -> MessageQueue {
        oversized_flush_queue_with_fragments(
            big_blob,
            vec![b"board-alpha|".to_vec(), b"board-beta".to_vec()],
        )
    }

    fn oversized_flush_queue_with_fragments(
        big_blob: Vec<u8>,
        fragments: Vec<Vec<u8>>,
    ) -> MessageQueue {
        let mut queue = MessageQueue::new();
        // Ingested in reverse of the expected drain order because `add_general`
        // drains with `pop()`.
        queue.ingest(IngestorCommand::ShapedDevices {
            timestamp: 1_700_000_060,
            devices: b"companion-devices".to_vec(),
        });
        queue.ingest(IngestorCommand::ShapedDevices {
            timestamp: 1_700_000_000,
            devices: big_blob,
        });
        queue.ingest(IngestorCommand::FlowCount {
            timestamp: 1_700_000_000,
            flow_count: 7,
        });
        queue.ingest(IngestorCommand::AllowSubnet("10.0.0.0/8".to_string()));
        queue.ingest(IngestorCommand::BlackboardFragments(fragments));
        queue
    }

    fn build_with_counted_snapshot(
        queue: &mut MessageQueue,
        snapshot: crate::lts2_sys::control_channel::WireProtocolSnapshot,
    ) -> (Result<Vec<EncodedSession>>, usize) {
        let mut telemetry = TelemetryGate::new();
        build_with_counted_snapshot_and_telemetry(
            queue,
            &mut telemetry,
            Instant::now(),
            snapshot,
        )
    }

    fn build_with_counted_snapshot_and_telemetry(
        queue: &mut MessageQueue,
        telemetry: &mut TelemetryGate,
        now: Instant,
        snapshot: crate::lts2_sys::control_channel::WireProtocolSnapshot,
    ) -> (Result<Vec<EncodedSession>>, usize) {
        let calls = std::cell::Cell::new(0usize);
        let result = queue.build_sessions_with_snapshot(
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            telemetry,
            now,
            || {
                calls.set(calls.get() + 1);
                snapshot
            },
        );
        (result, calls.get())
    }

    #[test]
    fn real_queue_builds_one_snapshot_v2_with_board_tail_and_v3_suppresses_board() {
        use crate::lts2_sys::control_channel::WireEncoding;
        use crate::lts2_sys::control_channel::WireProtocolSnapshot;
        use crate::lts2_sys::protocol_v3::Session;

        let v2_snapshot = WireProtocolSnapshot { protocol: Some(2) };
        let v3_snapshot = WireProtocolSnapshot { protocol: Some(3) };
        let fragments = vec![b"board-alpha|".to_vec(), b"board-beta".to_vec()];
        let ordinary_fragment_bytes: Vec<Vec<u8>> = emit_blackboard_fragments(
            fragments.clone(),
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            LTS_SESSION_BUDGET_BYTES,
        )
        .iter()
        .map(|chunks| inflate_v3_chunks(chunks))
        .collect();
        let mut fresh_inflated: Option<Vec<(WireEncoding, Vec<u8>)>> = None;

        for (snapshot, negotiated_v3) in [
            (WireProtocolSnapshot::FRESH, false),
            (v2_snapshot, false),
            (v3_snapshot, true),
        ] {
            let mut queue = flush_sample_queue();
            let (result, calls) = build_with_counted_snapshot(&mut queue, snapshot);
            let sessions = result.expect("queue builds");
            assert_eq!(calls, 1, "one snapshot per flush");
            assert!(queue.is_empty(), "queue drained on success");
            if negotiated_v3 {
                assert_eq!(
                    sessions.len(),
                    1,
                    "v3 suppresses the board tail and emits one data session"
                );
                assert_eq!(sessions[0].encoding, WireEncoding::V3);
                assert!(!sessions[0].is_telemetry);
            } else {
                assert_eq!(
                    sessions.len(),
                    3,
                    "one data session plus two board fragment sessions"
                );
                assert!(
                    sessions
                        .iter()
                        .all(|session| session.encoding == WireEncoding::V2)
                );
            }

            let mut shaped_rows = Vec::new();
            let mut allowed = Vec::new();
            let mut ignored = Vec::new();
            let mut board = Vec::new();
            let mut inflated = Vec::new();
            let mut v3_data_sessions = 0usize;
            for session in &sessions {
                let raw = inflate_v3_chunks(&session.chunks);
                inflated.push((session.encoding, raw.clone()));
                match session.encoding {
                    WireEncoding::V2 => {
                        let decoded: IngestSession =
                            serde_cbor::from_slice(&raw).expect("v2 session decodes");
                        assert_eq!(decoded.license_key, fixture_data::license_key());
                        assert_eq!(decoded.node_id, fixture_data::NODE_ID);
                        assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
                        shaped_rows.extend(
                            decoded
                                .shaped_devices
                                .into_iter()
                                .map(|row| (row.tick, row.blob)),
                        );
                        allowed.extend(decoded.allowed_ips.unwrap_or_default());
                        ignored.extend(decoded.ignored_ips.unwrap_or_default());
                        if let Some(bytes) = decoded.blackboard_json {
                            board.extend(bytes);
                        }
                    }
                    WireEncoding::V3 => {
                        assert!(negotiated_v3, "V3 sessions require negotiated v3");
                        v3_data_sessions += 1;
                        assert_eq!(raw.first().copied(), Some(WIRE_VERSION_V3));
                        let decoded: Session =
                            serde_cbor::from_slice(&raw[1..]).expect("v3 session decodes");
                        assert_eq!(decoded.license_key, fixture_data::license_key());
                        assert_eq!(decoded.node_id, fixture_data::NODE_ID);
                        assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
                        assert!(
                            decoded.blackboard_json.is_none(),
                            "v3 data sessions must not carry board fragments"
                        );
                        shaped_rows.extend(decoded.shaped_devices.into_iter().map(|row| {
                            (row.tick, row.blob.as_slice().to_vec())
                        }));
                        allowed.extend(decoded.allowed_ips.unwrap_or_default());
                        ignored.extend(decoded.ignored_ips.unwrap_or_default());
                    }
                }
            }
            let expected_shaped_rows = vec![
                (1_700_000_000u64, b"devices-first".to_vec()),
                (1_700_000_060u64, b"devices-second".to_vec()),
            ];
            if negotiated_v3 {
                assert_eq!(v3_data_sessions, 1, "one v3 data session");
                assert!(
                    board.is_empty(),
                    "no v2 board fragment is sent on a v3 connection"
                );
            } else {
                let tail_bytes: Vec<Vec<u8>> = sessions[1..]
                    .iter()
                    .map(|session| inflate_v3_chunks(&session.chunks))
                    .collect();
                assert_eq!(
                    tail_bytes, ordinary_fragment_bytes,
                    "V2 board tail equals ordinary v2 fragment bytes in order"
                );
                assert_eq!(
                    board,
                    b"board-alpha|board-beta".to_vec(),
                    "board fragments join in order"
                );
            }
            assert_eq!(
                shaped_rows, expected_shaped_rows,
                "shaped rows keep their order"
            );
            assert_eq!(allowed, vec!["10.0.0.0/8".to_string()]);
            assert_eq!(ignored, vec!["172.16.0.0/12".to_string()]);
            if !negotiated_v3 {
                if let Some(fresh) = &fresh_inflated {
                    assert_eq!(&inflated, fresh, "FRESH and Some(2) encode identical bytes");
                } else {
                    fresh_inflated = Some(inflated);
                }
            }
        }
        assert!(fresh_inflated.is_some());
    }

    /// Board-only queue: ordered board fragments stay V2 tail sessions on
    /// FRESH/Some(2) and are suppressed entirely on protocol v3.
    #[test]
    fn board_only_queue_emits_ordered_v2_board_tail_on_v2_and_suppresses_on_v3() {
        use crate::lts2_sys::control_channel::{WireEncoding, WireProtocolSnapshot};

        let fragments = vec![
            b"only-first|".to_vec(),
            b"only-second|".to_vec(),
            b"only-third".to_vec(),
        ];
        let ordinary_tail: Vec<Vec<u8>> = emit_blackboard_fragments(
            fragments.clone(),
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            LTS_SESSION_BUDGET_BYTES,
        )
        .iter()
        .map(|chunks| inflate_v3_chunks(chunks))
        .collect();
        let v3_snapshot = WireProtocolSnapshot { protocol: Some(3) };

        for (snapshot, negotiated_v3) in [
            (WireProtocolSnapshot::FRESH, false),
            (WireProtocolSnapshot { protocol: Some(2) }, false),
            (v3_snapshot, true),
        ] {
            let mut queue = MessageQueue::new();
            queue.ingest(IngestorCommand::BlackboardFragments(fragments.clone()));
            let (result, calls) = build_with_counted_snapshot(&mut queue, snapshot);
            let sessions = result.expect("board-only flush builds");
            assert_eq!(calls, 1, "one snapshot per flush");
            assert!(queue.is_empty(), "queue drained on success");
            if negotiated_v3 {
                assert!(
                    sessions.is_empty(),
                    "protocol v3 suppresses board-only v2 fragments"
                );
                continue;
            }
            assert_eq!(
                sessions.len(),
                1 + fragments.len(),
                "one data envelope session plus one session per ordered fragment"
            );
            assert!(
                sessions[1..]
                    .iter()
                    .all(|session| session.encoding == WireEncoding::V2),
                "board sessions are always V2"
            );
            let tail_bytes: Vec<Vec<u8>> = sessions[1..]
                .iter()
                .map(|session| inflate_v3_chunks(&session.chunks))
                .collect();
            assert_eq!(
                tail_bytes, ordinary_tail,
                "board tail equals ordinary v2 fragment bytes in order"
            );
            let mut board = Vec::new();
            for session in &sessions[1..] {
                let raw = inflate_v3_chunks(&session.chunks);
                let decoded: IngestSession =
                    serde_cbor::from_slice(&raw).expect("board session decodes");
                board.extend(decoded.blackboard_json.expect("fragment present"));
            }
            let expected: Vec<u8> = fragments.iter().flatten().copied().collect();
            assert_eq!(board, expected, "joined board bytes stay exact");

            let first_raw = inflate_v3_chunks(&sessions[0].chunks);
            assert_eq!(sessions[0].encoding, WireEncoding::V2);
            let decoded: IngestSession =
                serde_cbor::from_slice(&first_raw).expect("v2 data decodes");
            assert!(
                decoded.blackboard_json.is_none(),
                "ordinary v2 data session has no board"
            );
        }
    }

    #[test]
    fn v3_budget_refusal_falls_back_to_complete_v2_using_original_rows() {
        use crate::lts2_sys::control_channel::WireEncoding;
        use crate::lts2_sys::control_channel::WireProtocolSnapshot;

        let big_blob = vec![0u8; 5 * 1024 * 1024];

        // Prove the direct v3 encoder reports a downcastable capacity refusal.
        let mut probe = IngestSession {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            shaped_devices: vec![ShapedDevices {
                tick: 1_700_000_000,
                blob: big_blob.clone(),
            }],
            ..Default::default()
        };
        let error = v3::encode_v3_sessions(
            &mut probe,
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            None,
        )
        .expect_err("5 MiB indivisible blob must refuse v3");
        assert!(
            error.downcast_ref::<v3::V3BudgetError>().is_some(),
            "direct v3 failure must be a budget refusal: {error:#}"
        );

        let v3_snapshot = WireProtocolSnapshot { protocol: Some(3) };
        let v2_snapshot = WireProtocolSnapshot { protocol: Some(2) };

        let mut fallback_queue = oversized_flush_queue(big_blob.clone());
        let (result, calls) = build_with_counted_snapshot(&mut fallback_queue, v3_snapshot);
        let fallback = result.expect("budget refusal must fall back to complete v2");
        assert_eq!(
            calls, 1,
            "the snapshot provider is called once for the whole flush"
        );
        assert!(fallback_queue.is_empty(), "fallback flush drains the queue");
        assert_eq!(
            fallback.len(),
            1,
            "v3 board suppression leaves one fallback data session"
        );
        assert!(
            fallback
                .iter()
                .all(|session| session.encoding == WireEncoding::V2),
            "fallback must emit only V2 sessions"
        );

        let mut baseline_queue = oversized_flush_queue(big_blob.clone());
        let (baseline_result, baseline_calls) =
            build_with_counted_snapshot(&mut baseline_queue, v2_snapshot);
        let baseline = baseline_result.expect("ordinary v2 build succeeds");
        assert_eq!(baseline_calls, 1);
        assert_eq!(
            baseline.len(),
            3,
            "ordinary v2 keeps the data session plus two board fragments"
        );
        assert_eq!(
            inflate_v3_chunks(&fallback[0].chunks),
            inflate_v3_chunks(&baseline[0].chunks),
            "fallback data bytes must match an independent ordinary v2 build after inflate"
        );

        let mut shaped_rows = Vec::new();
        let mut allowed = Vec::new();
        let mut flow_counts = Vec::new();
        let mut board = Vec::new();
        for session in &fallback {
            let raw = inflate_v3_chunks(&session.chunks);
            let decoded: IngestSession =
                serde_cbor::from_slice(&raw).expect("v2 session decodes");
            assert_eq!(decoded.license_key, fixture_data::license_key());
            assert_eq!(decoded.node_id, fixture_data::NODE_ID);
            assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
            shaped_rows.extend(decoded.shaped_devices);
            allowed.extend(decoded.allowed_ips.unwrap_or_default());
            flow_counts.extend(decoded.flow_count.unwrap_or_default());
            if let Some(bytes) = decoded.blackboard_json {
                board.extend(bytes);
            }
        }
        assert_eq!(
            shaped_rows.len(),
            2,
            "the exact blob and companion data each appear once"
        );
        assert_eq!(shaped_rows[0].tick, 1_700_000_000);
        assert_eq!(
            shaped_rows[0].blob, big_blob,
            "the 5 MiB zero blob survives fallback exactly"
        );
        assert_eq!(shaped_rows[1].tick, 1_700_000_060);
        assert_eq!(shaped_rows[1].blob, b"companion-devices".to_vec());
        assert_eq!(allowed, vec!["10.0.0.0/8".to_string()]);
        assert_eq!(flow_counts.len(), 1, "companion flow_count row appears once");
        assert_eq!(flow_counts[0].count, 7);
        assert!(
            board.is_empty(),
            "v3 fallback keeps the v2 board fragments suppressed"
        );

        let mut small_queue = flush_sample_queue();
        let (small_result, small_calls) =
            build_with_counted_snapshot(&mut small_queue, v3_snapshot);
        let small = small_result.expect("next small flush builds");
        assert_eq!(small_calls, 1);
        assert_eq!(
            small.len(),
            1,
            "the next v3 flush emits data only and suppresses the board tail"
        );
        assert_eq!(
            small[0].encoding,
            WireEncoding::V3,
            "the next flush still uses v3 for data; fallback is flush-only"
        );
    }

    #[test]
    fn strict_v2_fallback_enforces_combined_board_limit_with_original_cause() {
        use crate::lts2_sys::control_channel::WireEncoding;

        let small_message = || IngestSession {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            flow_count: Some(vec![FlowCount {
                timestamp: fixture_data::TICK,
                count: 1,
            }]),
            ..Default::default()
        };
        let tiny_distinct_fragments = |count: usize| -> Vec<Vec<u8>> {
            (0..count)
                .map(|index| format!("tiny-fragment-{index:03}").into_bytes())
                .collect()
        };

        // One data session + 59 ordered board fragments = 60 sessions.
        let fragments_59 = tiny_distinct_fragments(59);
        let sixty = MessageQueue::emit_v2_flush(
            small_message(),
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            fragments_59.clone(),
            true,
            None,
        )
        .expect("60 combined v2 sessions must be complete");
        assert_eq!(sixty.len(), 60, "one data session plus 59 fragments");
        assert!(
            sixty.iter().all(|session| session.encoding == WireEncoding::V2),
            "fallback produces only V2 sessions"
        );
        let data_raw = inflate_v3_chunks(&sixty[0].chunks);
        let data_session: IngestSession =
            serde_cbor::from_slice(&data_raw).expect("v2 data session decodes");
        assert_eq!(
            data_session.flow_count.as_ref().map(|rows| rows[0].count),
            Some(1)
        );
        assert!(data_session.blackboard_json.is_none());
        let mut board = Vec::new();
        for (index, fragment) in fragments_59.iter().enumerate() {
            let raw = inflate_v3_chunks(&sixty[index + 1].chunks);
            let decoded: IngestSession =
                serde_cbor::from_slice(&raw).expect("v2 fragment session decodes");
            let bytes = decoded.blackboard_json.expect("fragment present");
            assert_eq!(&bytes, fragment, "fragment {index} keeps its order");
            board.extend(bytes);
        }
        let expected_board: Vec<u8> = fragments_59.iter().flatten().copied().collect();
        assert_eq!(board, expected_board, "board joins in exact order at 60");

        // One data session + 60 ordered board fragments = 61 sessions.
        let fragments_60 = tiny_distinct_fragments(60);
        let cause = anyhow::anyhow!("simulated v3 budget refusal");
        let error = MessageQueue::emit_v2_flush(
            small_message(),
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            fragments_60,
            true,
            Some(&cause),
        )
        .expect_err("61 combined sessions must be refused");
        let detail = format!("{error:#}");
        assert!(
            detail.contains("v3 budget refusal") && detail.contains("original cause"),
            "original v3 cause must be preserved: {detail}"
        );
        assert!(
            detail.contains("needs 61 ingest sessions"),
            "the actual combined session count must be reported: {detail}"
        );
        assert!(
            detail.contains("60-session arena batch limit"),
            "the local limit must be named: {detail}"
        );
    }

    #[test]
    fn v3_queue_suppresses_board_fragments_even_when_v2_limit_would_be_exceeded() {
        use crate::lts2_sys::control_channel::{WireEncoding, WireProtocolSnapshot};
        use crate::lts2_sys::protocol_v3::Session;

        let v3_snapshot = WireProtocolSnapshot { protocol: Some(3) };
        let mut queue = MessageQueue::new();
        queue.ingest(IngestorCommand::FlowCount {
            timestamp: 1_700_000_000,
            flow_count: 7,
        });
        queue.ingest(IngestorCommand::BlackboardFragments(
            (0..60)
                .map(|index| format!("tiny-fragment-{index:03}").into_bytes())
                .collect(),
        ));
        let (result, calls) = build_with_counted_snapshot(&mut queue, v3_snapshot);
        assert_eq!(calls, 1);
        let sessions = result.expect("v3 suppresses board fragments before the combined limit");
        assert_eq!(sessions.len(), 1, "only the v3 data session is emitted");
        assert_eq!(sessions[0].encoding, WireEncoding::V3);
        assert!(queue.is_empty(), "queue drained on success");
        let raw = inflate_v3_chunks(&sessions[0].chunks);
        let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("v3 data decodes");
        assert_eq!(
            decoded.flow_count.as_ref().map(|rows| rows[0].count),
            Some(7)
        );
        assert!(decoded.blackboard_json.is_none());
    }

    #[test]
    fn append_v2_board_sessions_enforces_combined_limit() {
        use crate::lts2_sys::control_channel::WireEncoding;

        let mut tiny_message = IngestSession {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            flow_count: Some(vec![FlowCount {
                timestamp: fixture_data::TICK,
                count: 1,
            }]),
            ..Default::default()
        };
        let sample = v3::encode_v3_sessions(
            &mut tiny_message,
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            None,
        )
        .expect("tiny v3 sample encodes");
        assert_eq!(sample.len(), 1);
        assert_eq!(sample[0].encoding, WireEncoding::V3);
        let sample_raw = inflate_v3_chunks(&sample[0].chunks);
        let make_v3_sessions = || -> Vec<EncodedSession> {
            (0..59)
                .map(|_| EncodedSession {
                    encoding: sample[0].encoding,
                    chunks: sample[0].chunks.clone(),
                    is_telemetry: false,
                })
                .collect()
        };
        let tiny_distinct_fragments = |count: usize| -> Vec<Vec<u8>> {
            (0..count)
                .map(|index| format!("tiny-fragment-{index:03}").into_bytes())
                .collect()
        };

        let fragments_1 = tiny_distinct_fragments(1);
        let sixty = append_v2_board_sessions(
            make_v3_sessions(),
            fragments_1.clone(),
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            true,
        )
        .expect("59 V3 entries plus one V2 board session fit the limit");
        assert_eq!(sixty.len(), 60);
        for (index, session) in sixty[..59].iter().enumerate() {
            assert_eq!(session.encoding, WireEncoding::V3);
            assert_eq!(
                inflate_v3_chunks(&session.chunks),
                sample_raw,
                "V3 entry {index} stays in order"
            );
        }
        assert_eq!(
            sixty[59].encoding,
            WireEncoding::V2,
            "the appended board tail is V2 at position 60"
        );
        let tail_raw = inflate_v3_chunks(&sixty[59].chunks);
        let tail: IngestSession =
            serde_cbor::from_slice(&tail_raw).expect("V2 board tail decodes");
        assert_eq!(
            tail.blackboard_json.as_deref(),
            Some(fragments_1[0].as_slice())
        );

        let error = append_v2_board_sessions(
            make_v3_sessions(),
            tiny_distinct_fragments(2),
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            true,
        )
        .expect_err("59 V3 entries plus two V2 board sessions exceed the limit");
        let detail = format!("{error:#}");
        assert!(
            detail.contains("needs 61 ingest sessions"),
            "actual combined count must be reported: {detail}"
        );
        assert!(
            detail.contains("60-session arena batch limit"),
            "the local limit must be named: {detail}"
        );
        assert!(
            detail.contains("refusing partial submission"),
            "the refusal wording must be retained: {detail}"
        );
    }

    #[test]
    fn strict_board_refuses_unsplittable_byte() {
        let fragment = vec![b'x'];
        let encoded_len = serde_cbor::to_vec(&IngestSession {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            blackboard_json: Some(fragment.clone()),
            ..Default::default()
        })
        .expect("fragment session encodes")
        .len();
        let error = emit_blackboard_fragments_strict(
            vec![fragment],
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            encoded_len - 1,
        )
        .expect_err("a one-byte fragment cannot be split further under budget");
        let detail = format!("{error:#}");
        assert!(
            detail.contains("cannot be split further"),
            "the strict board refusal must be explicit: {detail}"
        );
        assert!(
            detail.contains("refusing partial fallback"),
            "the strict board refusal must retain refusal wording: {detail}"
        );
    }

    #[test]
    fn production_dispatch_uses_wire_snapshot() {
        use crate::lts2_sys::control_channel::{
            WireEncoding, WireProtocolSnapshot, override_wire_protocol_snapshot_for_test,
        };
        use crate::lts2_sys::protocol_v3::Session;

        let fragments = vec![b"board-alpha|".to_vec(), b"board-beta".to_vec()];
        let ordinary_tail: Vec<Vec<u8>> = emit_blackboard_fragments(
            fragments,
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            LTS_SESSION_BUDGET_BYTES,
        )
        .iter()
        .map(|chunks| inflate_v3_chunks(chunks))
        .collect();

        for (snapshot, expected_data_encoding) in [
            (WireProtocolSnapshot::FRESH, WireEncoding::V2),
            (WireProtocolSnapshot { protocol: Some(2) }, WireEncoding::V2),
            (WireProtocolSnapshot { protocol: Some(3) }, WireEncoding::V3),
        ] {
            let _guard = override_wire_protocol_snapshot_for_test(snapshot);
            let mut queue = flush_sample_queue();
            let sessions = queue
                .build_sessions_for(
                    fixture_data::license_key(),
                    fixture_data::NODE_ID,
                    fixture_data::NODE_NAME,
                )
                .expect("production dispatch builds");
            assert!(queue.is_empty(), "queue drained on success");
            if expected_data_encoding == WireEncoding::V3 {
                assert_eq!(
                    sessions.len(),
                    1,
                    "protocol v3 suppresses the board tail and emits one data session"
                );
            } else {
                assert_eq!(
                    sessions.len(),
                    3,
                    "one data session plus two ordered board tail sessions"
                );
                assert!(
                    sessions[1..]
                        .iter()
                        .all(|session| session.encoding == WireEncoding::V2),
                    "board tail stays V2"
                );
            }
            assert_eq!(
                sessions[0].encoding, expected_data_encoding,
                "production dispatch data tag for {snapshot:?}"
            );

            let data_raw = inflate_v3_chunks(&sessions[0].chunks);
            match expected_data_encoding {
                WireEncoding::V2 => {
                    let decoded: IngestSession =
                        serde_cbor::from_slice(&data_raw).expect("V2 data decodes");
                    assert_eq!(decoded.license_key, fixture_data::license_key());
                    assert_eq!(decoded.node_id, fixture_data::NODE_ID);
                    assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
                    assert_eq!(decoded.shaped_devices.len(), 2);
                    assert_eq!(decoded.allowed_ips, Some(vec!["10.0.0.0/8".to_string()]));
                }
                WireEncoding::V3 => {
                    assert_eq!(data_raw.first().copied(), Some(WIRE_VERSION_V3));
                    let decoded: Session =
                        serde_cbor::from_slice(&data_raw[1..]).expect("V3 data decodes");
                    assert_eq!(decoded.license_key, fixture_data::license_key());
                    assert_eq!(decoded.node_id, fixture_data::NODE_ID);
                    assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
                    assert_eq!(decoded.shaped_devices.len(), 2);
                    assert_eq!(decoded.allowed_ips, Some(vec!["10.0.0.0/8".to_string()]));
                }
            }

            if expected_data_encoding == WireEncoding::V2 {
                let tail_bytes: Vec<Vec<u8>> = sessions[1..]
                    .iter()
                    .map(|session| inflate_v3_chunks(&session.chunks))
                    .collect();
                assert_eq!(
                    tail_bytes, ordinary_tail,
                    "ordered V2 board tail bytes for {snapshot:?}"
                );
                let mut board = Vec::new();
                for raw in &tail_bytes {
                    let decoded: IngestSession =
                        serde_cbor::from_slice(raw).expect("V2 board tail decodes");
                    board.extend(decoded.blackboard_json.expect("fragment present"));
                }
                assert_eq!(board, b"board-alpha|board-beta".to_vec());
            }
        }
    }

    #[test]
    fn v2_unfit_field_fails_strict_fallback_without_partial_result() {
        use crate::lts2_sys::control_channel::WireProtocolSnapshot;

        let v3_snapshot = WireProtocolSnapshot { protocol: Some(3) };
        let mut queue = oversized_flush_queue(vec![0u8; LTS_SESSION_BUDGET_BYTES + 1]);
        let (result, calls) = build_with_counted_snapshot(&mut queue, v3_snapshot);
        let error = result.expect_err("a field v2 must trim cannot produce a complete fallback");
        assert_eq!(calls, 1);
        let detail = format!("{error:#}");
        assert!(
            detail.contains("v3 budget refusal"),
            "original v3 cause must be preserved: {detail}"
        );
        assert!(
            detail.contains("trim"),
            "the v2 trim refusal must be reported: {detail}"
        );
    }

    fn telemetry_test_snapshot() -> Vec<crate::lts2_sys::protocol_v3::DeviceTelemetry> {
        use crate::lts2_sys::protocol_v3::DeviceTelemetry;
        vec![
            DeviceTelemetry {
                device_id: "device-a".to_string(),
                role: Some("client".to_string()),
                model: Some("G5".to_string()),
                model_name: Some("Wave".to_string()),
                vendor: Some("Ubiquiti".to_string()),
                mode: Some("ptp".to_string()),
                firmware_version: Some("8.7.11".to_string()),
                is_connected: true,
                uptime_seconds: Some(86_400),
                outage_score: Some(1.5),
                cpu_percent: Some(12.5),
                memory_percent: Some(42.25),
                temperature_celsius: Some(48.5),
                distance_meters: Some(1_250),
                channel_width: Some(80.0),
                uplink_capacity: Some(1_000_000_000),
                downlink_capacity: Some(500_000_000),
                noise_floor: Some(-96.0),
                wireless_latency: Some(7),
                rx_signal: Some(-61),
                tx_signal: Some(-64),
                rx_modulation: Some("256QAM".to_string()),
                link_score: Some(0.75),
                link_hint: Some("good".to_string()),
                display_name: Some("Endpoint".to_string()),
                latitude: Some(38.9315217),
                longitude: Some(-92.3156245),
            },
            DeviceTelemetry {
                device_id: "device-b".to_string(),
                ..DeviceTelemetry::default()
            },
        ]
    }

    fn v3_snapshot() -> crate::lts2_sys::control_channel::WireProtocolSnapshot {
        crate::lts2_sys::control_channel::WireProtocolSnapshot { protocol: Some(3) }
    }

    fn fixture_scope() -> TelemetryScope {
        TelemetryScope::new(
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
        )
    }

    fn assert_dedicated_telemetry_session(
        session: &EncodedSession,
        snapshot: &[crate::lts2_sys::protocol_v3::DeviceTelemetry],
    ) {
        use crate::lts2_sys::protocol_v3::Session;
        assert_eq!(session.encoding, WireEncoding::V3);
        assert!(session.is_telemetry);
        let raw = inflate_v3_chunks(&session.chunks);
        assert_eq!(raw.first().copied(), Some(WIRE_VERSION_V3));
        let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("telemetry session decodes");
        assert_eq!(decoded.license_key, fixture_data::license_key());
        assert_eq!(decoded.node_id, fixture_data::NODE_ID);
        assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
        assert_eq!(decoded.device_telemetry.as_deref(), Some(snapshot));
        let expected = Session {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            device_telemetry: Some(snapshot.to_vec()),
            ..Session::default()
        };
        assert_eq!(
            &raw[1..],
            serde_cbor::to_vec(&expected).expect("expected telemetry session encodes").as_slice(),
            "telemetry session carries only identity and device_telemetry"
        );
    }

    #[test]
    fn v3_suppresses_board_and_emits_dedicated_telemetry_session() {
        use crate::lts2_sys::protocol_v3::Session;
        let snapshot = telemetry_test_snapshot();
        let mut gate = TelemetryGate::new();
        gate.record_snapshot(snapshot.clone());
        let now = Instant::now();
        let mut queue = flush_sample_queue();
        let (result, calls) =
            build_with_counted_snapshot_and_telemetry(&mut queue, &mut gate, now, v3_snapshot());
        let sessions = result.expect("v3 telemetry build succeeds");
        assert_eq!(calls, 1, "one protocol snapshot read per flush");
        assert!(queue.is_empty(), "queue drained");
        assert_eq!(sessions.len(), 2, "data session plus dedicated telemetry session");
        assert!(
            sessions
                .iter()
                .all(|session| session.encoding == WireEncoding::V3),
            "no v2 board tail on v3"
        );
        assert!(!sessions[0].is_telemetry);
        assert_dedicated_telemetry_session(&sessions[1], &snapshot);
        let data_raw = inflate_v3_chunks(&sessions[0].chunks);
        let data: Session = serde_cbor::from_slice(&data_raw[1..]).expect("data session decodes");
        assert!(data.device_telemetry.is_none());
        assert!(data.blackboard_json.is_none());
        assert_eq!(data.shaped_devices.len(), 2);
        assert_eq!(data.allowed_ips, Some(vec!["10.0.0.0/8".to_string()]));

        assert!(
            gate.mark_queued(),
            "successful telemetry submission advances the gate"
        );
        assert_eq!(
            gate.plan(&fixture_scope(), now, v3_snapshot()),
            TelemetryPlan::NotDue
        );
    }

    #[test]
    fn v3_suppresses_board_only_and_telemetry_only_emits_one_session() {
        let mut gate = TelemetryGate::new();
        let now = Instant::now();
        let mut board_only = MessageQueue::new();
        board_only.ingest(IngestorCommand::BlackboardFragments(vec![
            b"board-alpha".to_vec(),
            b"board-beta".to_vec(),
        ]));
        let (result, calls) = build_with_counted_snapshot_and_telemetry(
            &mut board_only,
            &mut gate,
            now,
            v3_snapshot(),
        );
        assert_eq!(calls, 1);
        assert!(
            result.expect("board-only suppression builds").is_empty(),
            "board-only flush emits no session on v3"
        );
        assert!(board_only.is_empty());

        let snapshot = telemetry_test_snapshot();
        gate.record_snapshot(snapshot.clone());
        let mut telemetry_only = MessageQueue::new();
        let (result, calls) = build_with_counted_snapshot_and_telemetry(
            &mut telemetry_only,
            &mut gate,
            now,
            v3_snapshot(),
        );
        assert_eq!(calls, 1);
        let sessions = result.expect("telemetry-only flush builds");
        assert_eq!(
            sessions.len(),
            1,
            "telemetry-only work emits only the dedicated telemetry session"
        );
        assert_dedicated_telemetry_session(&sessions[0], &snapshot);
    }

    #[test]
    fn v3_sends_empty_snapshot_to_clear_locations() {
        let mut gate = TelemetryGate::new();
        gate.record_snapshot(Vec::new());
        let now = Instant::now();
        let mut queue = MessageQueue::new();
        let (result, calls) =
            build_with_counted_snapshot_and_telemetry(&mut queue, &mut gate, now, v3_snapshot());
        assert_eq!(calls, 1);
        let sessions = result.expect("empty snapshot builds");
        assert_eq!(sessions.len(), 1);
        assert_dedicated_telemetry_session(&sessions[0], &[]);
    }

    #[test]
    fn v2_fresh_keep_v2_board_tail_and_never_send_telemetry() {
        use crate::lts2_sys::control_channel::WireProtocolSnapshot;
        let snapshots = [
            WireProtocolSnapshot::FRESH,
            WireProtocolSnapshot { protocol: Some(2) },
        ];
        for snapshot in snapshots {
            let mut gate = TelemetryGate::new();
            gate.record_snapshot(telemetry_test_snapshot());
            let now = Instant::now();
            let mut queue = flush_sample_queue();
            let (result, calls) =
                build_with_counted_snapshot_and_telemetry(&mut queue, &mut gate, now, snapshot);
            let sessions = result.expect("v2/fresh build succeeds");
            assert_eq!(calls, 1);
            assert_eq!(
                sessions.len(),
                3,
                "one data session plus two ordered board tail sessions for {snapshot:?}"
            );
            assert!(
                sessions
                    .iter()
                    .all(|session| session.encoding == WireEncoding::V2),
                "v2/fresh fallback emits all v2"
            );
            for session in &sessions {
                assert!(!session.is_telemetry);
                let raw = inflate_v3_chunks(&session.chunks);
                let _decoded: IngestSession =
                    serde_cbor::from_slice(&raw).expect("v2 session decodes");
            }
            let board: Vec<u8> = sessions
                .iter()
                .map(|session| inflate_v3_chunks(&session.chunks))
                .flat_map(|raw| {
                    serde_cbor::from_slice::<IngestSession>(&raw)
                        .expect("v2 session decodes")
                        .blackboard_json
                })
                .flatten()
                .collect();
            assert_eq!(board, b"board-alpha|board-beta".to_vec());
            assert_eq!(
                gate.plan(&fixture_scope(), now, snapshot),
                TelemetryPlan::Disabled,
                "no telemetry is emitted or pending-advanced on v2/fresh"
            );
        }
    }

    #[test]
    fn v2_fallback_resets_telemetry_gate_and_v3_renegotiation_refreshes() {
        use crate::lts2_sys::control_channel::WireProtocolSnapshot;
        let snapshot = telemetry_test_snapshot();
        let mut gate = TelemetryGate::new();
        gate.record_snapshot(snapshot.clone());
        let base = Instant::now();

        let mut queue = flush_sample_queue();
        let (result, _) =
            build_with_counted_snapshot_and_telemetry(&mut queue, &mut gate, base, v3_snapshot());
        let sessions = result.expect("first v3 telemetry flush builds");
        assert_eq!(sessions.len(), 2);
        assert!(gate.mark_queued());

        // Unchanged successful poll before heartbeat: no telemetry, board
        // still suppressed on v3.
        gate.record_snapshot(snapshot.clone());
        let mut queue = flush_sample_queue();
        let (result, _) = build_with_counted_snapshot_and_telemetry(
            &mut queue,
            &mut gate,
            base + std::time::Duration::from_secs(60),
            v3_snapshot(),
        );
        let sessions = result.expect("unchanged flush builds");
        assert_eq!(sessions.len(), 1, "data only; board suppressed and no heartbeat");

        // v3 -> v2 fallback resets the gate, restores the v2 board tail and
        // emits no telemetry.
        let v2_snapshot = WireProtocolSnapshot { protocol: Some(2) };
        let mut queue = flush_sample_queue();
        let (result, _) = build_with_counted_snapshot_and_telemetry(
            &mut queue,
            &mut gate,
            base + std::time::Duration::from_secs(61),
            v2_snapshot,
        );
        let sessions = result.expect("v2 fallback flush builds");
        assert_eq!(sessions.len(), 3, "data v2 + two v2 board tail sessions");
        assert!(
            sessions
                .iter()
                .all(|session| session.encoding == WireEncoding::V2)
        );
        assert!(
            sessions.iter().all(|session| !session.is_telemetry),
            "v2 fallback emits no telemetry"
        );

        // Returning to v3 forces a refresh of the latest snapshot even without
        // a new producer poll, and board is suppressed again.
        let mut queue = flush_sample_queue();
        let (result, _) = build_with_counted_snapshot_and_telemetry(
            &mut queue,
            &mut gate,
            base + std::time::Duration::from_secs(62),
            v3_snapshot(),
        );
        let sessions = result.expect("refreshed v3 telemetry flush builds");
        assert_eq!(sessions.len(), 2);
        assert_dedicated_telemetry_session(&sessions[1], &snapshot);
        assert!(gate.mark_queued());
        assert_eq!(
            gate.plan(
                &fixture_scope(),
                base + std::time::Duration::from_secs(62),
                v3_snapshot()
            ),
            TelemetryPlan::NotDue
        );
    }

    #[test]
    fn oversized_telemetry_snapshot_is_rejected_whole_and_retained_for_retry() {
        use crate::lts2_sys::protocol_v3::{DeviceTelemetry, Session};
        let small_error = v3::encode_device_telemetry_session_with_budget(
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            &[DeviceTelemetry {
                device_id: "device-a".to_string(),
                ..DeviceTelemetry::default()
            }],
            16,
        )
        .expect_err("tiny budget rejects the whole telemetry session");
        let detail = small_error.to_string();
        assert!(detail.contains("device_telemetry snapshot"), "{detail}");
        assert!(detail.contains("v3 session budget"), "{detail}");
        assert!(detail.contains("rejecting the snapshot whole"), "{detail}");

        let big_snapshot = vec![DeviceTelemetry {
            device_id: "x".repeat(4 * 1024 * 1024 + 1024),
            ..DeviceTelemetry::default()
        }];
        let mut gate = TelemetryGate::new();
        gate.record_snapshot(big_snapshot);
        let now = Instant::now();
        let mut queue = MessageQueue::new();
        queue.ingest(IngestorCommand::FlowCount {
            timestamp: 1_700_000_000,
            flow_count: 7,
        });
        let (result, _) =
            build_with_counted_snapshot_and_telemetry(&mut queue, &mut gate, now, v3_snapshot());
        let sessions = result.expect("data flush still succeeds without oversized telemetry");
        assert_eq!(sessions.len(), 1, "no partial telemetry session is emitted");
        assert!(!sessions[0].is_telemetry);
        let raw = inflate_v3_chunks(&sessions[0].chunks);
        let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("data session decodes");
        assert!(decoded.device_telemetry.is_none());
        assert!(
            matches!(
                gate.plan(&fixture_scope(), now, v3_snapshot()),
                TelemetryPlan::Due { .. }
            ),
            "oversized snapshot stays retained for retry"
        );
    }

    #[test]
    fn combined_arena_limit_counts_the_telemetry_session() {
        let dummy = || EncodedSession {
            encoding: WireEncoding::V3,
            chunks: vec![vec![0x03, 0x00]],
            is_telemetry: true,
        };
        let mut sessions: Vec<EncodedSession> = (0..59).map(|_| dummy()).collect();
        assert!(
            append_telemetry_within_limit(&mut sessions, dummy(), 60),
            "59 data sessions plus telemetry fit the 60-session limit"
        );
        assert_eq!(sessions.len(), 60);
        assert!(
            !append_telemetry_within_limit(&mut sessions, dummy(), 60),
            "a 61st combined session is refused"
        );
        assert_eq!(sessions.len(), 60);
    }

    fn circuit_throughput_rows() -> Vec<CircuitThroughput> {
        let tick = 1_700_000_000u64;
        let row = |circuit_hash: i64| CircuitThroughput {
            timestamp: tick,
            circuit_hash,
            download_bytes: 0,
            upload_bytes: 0,
            packets_down: 0,
            packets_up: 0,
            tcp_packets_down: 0,
            tcp_packets_up: 0,
            udp_packets_down: 0,
            udp_packets_up: 0,
            icmp_packets_down: 0,
            icmp_packets_up: 0,
        };
        // Deliberately unsorted with a duplicate and zero-throughput rows.
        vec![row(1002), row(1001), row(1002)]
    }

    fn dns_row(scope: crate::lts2_sys::protocol_v3::DnsScope) -> crate::lts2_sys::protocol_v3::DnsLatency {
        let mut histogram = vec![0u64; 50];
        histogram[0] = 2;
        crate::lts2_sys::protocol_v3::DnsLatency {
            timestamp: 1_700_000_000,
            scope,
            samples: 2,
            p50_ms: Some(5.0),
            p90_ms: Some(10.0),
            histogram,
            resolvers: vec![crate::lts2_sys::protocol_v3::DnsResolver {
                resolver_ip: "8.8.8.8".parse().expect("valid resolver IP"),
                samples: 2,
                median_us: 5_000,
            }],
        }
    }

    fn cake_row(circuit_hash: i64) -> crate::lts2_sys::protocol_v3::CakeTin {
        crate::lts2_sys::protocol_v3::CakeTin {
            timestamp: 1_700_000_000,
            circuit_hash,
            direction: crate::lts2_sys::protocol_v3::Direction::Download,
            tin_index: 0,
            sent_bytes: 10,
            backlog_bytes: 1,
            sojourn_p50_ns: None,
            sojourn_p99_ns: None,
            drops: None,
            marks: None,
            sparse_flows: None,
            bulk_flows: None,
            unresponsive_flows: None,
        }
    }

    /// A queue carrying base rows and every optional family.
    fn optional_families_queue() -> MessageQueue {
        use crate::lts2_sys::protocol_v3::ImpactKpi;
        let mut queue = MessageQueue::new();
        queue.ingest(IngestorCommand::CircuitThroughputBatch(circuit_throughput_rows()));
        queue.ingest(IngestorCommand::ImpactKpiBatch(vec![
            ImpactKpi {
                timestamp: 1_700_000_000,
                monitored_circuits: 1,
                ..Default::default()
            },
            ImpactKpi {
                timestamp: 1_700_000_060,
                monitored_circuits: 2,
                ..Default::default()
            },
        ]));
        queue.ingest(IngestorCommand::DnsLatencyBatch(vec![dns_row(
            crate::lts2_sys::protocol_v3::DnsScope::Network,
        )]));
        queue.ingest(IngestorCommand::CakeTinBatch(vec![cake_row(1001)]));
        queue
    }

    #[test]
    fn active_memberships_are_sorted_distinct_and_include_zero_rows() {
        let memberships = active_memberships(&circuit_throughput_rows());
        assert_eq!(
            memberships
                .iter()
                .map(|row| row.circuit_hash)
                .collect::<Vec<_>>(),
            vec![1001, 1002],
            "sorted distinct, duplicate suppressed"
        );
        assert!(memberships.iter().all(|row| row.timestamp == 1_700_000_000));
        assert!(active_memberships(&[]).is_empty());
    }

    #[test]
    fn v3_protocol_alone_emits_each_optional_family_in_isolated_sessions() {
        use crate::lts2_sys::protocol_v3::Session;
        let mut queue = optional_families_queue();
        let (result, _) = build_with_counted_snapshot(&mut queue, v3_snapshot());
        let sessions = result.expect("v3 build succeeds");
        assert_eq!(
            sessions.len(),
            5,
            "one base plus one dedicated session per optional family"
        );
        assert!(
            sessions
                .iter()
                .all(|session| session.encoding == WireEncoding::V3 && !session.is_telemetry)
        );
        let mut base_sessions = 0usize;
        let mut active = Vec::new();
        let mut impact = Vec::new();
        let mut dns = Vec::new();
        let mut cake = Vec::new();
        for session in &sessions {
            let raw = inflate_v3_chunks(&session.chunks);
            let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("v3 session decodes");
            let populated = [
                decoded.active_circuit_hashes.is_some(),
                decoded.impact_kpi.is_some(),
                decoded.dns_latency.is_some(),
                decoded.cake_tin.is_some(),
            ];
            let family_count = populated.iter().filter(|&&present| present).count();
            if family_count == 0 {
                base_sessions += 1;
                assert_eq!(decoded.circuit_throughput.len(), 3);
                assert!(decoded.shaper_throughput.is_empty());
                assert!(decoded.device_telemetry.is_none());
            } else {
                assert_eq!(
                    family_count, 1,
                    "an optional session carries exactly one family"
                );
                assert!(decoded.shaper_throughput.is_empty());
                assert!(decoded.circuit_throughput.is_empty());
                assert!(decoded.device_telemetry.is_none());
                assert!(decoded.blackboard_json.is_none());
            }
            active.extend(decoded.active_circuit_hashes.unwrap_or_default());
            impact.extend(decoded.impact_kpi.unwrap_or_default());
            dns.extend(decoded.dns_latency.unwrap_or_default());
            cake.extend(decoded.cake_tin.unwrap_or_default());
        }
        assert_eq!(base_sessions, 1, "one base data session");
        assert_eq!(
            active
                .iter()
                .map(|row| row.circuit_hash)
                .collect::<Vec<_>>(),
            vec![1001, 1002],
            "active memberships are emitted in order"
        );
        assert_eq!(
            impact.iter().map(|row| row.timestamp).collect::<Vec<_>>(),
            vec![1_700_000_000, 1_700_000_060],
            "impact rows keep their order"
        );
        assert_eq!(dns.len(), 1);
        assert_eq!(
            dns[0].scope,
            crate::lts2_sys::protocol_v3::DnsScope::Network
        );
        assert_eq!(cake.len(), 1);
        assert_eq!(cake[0].circuit_hash, 1001);

        // Protocol v2 suppresses all v3-only families.
        use crate::lts2_sys::control_channel::WireProtocolSnapshot;
        let mut queue = optional_families_queue();
        let (result, _) =
            build_with_counted_snapshot(&mut queue, WireProtocolSnapshot { protocol: Some(2) });
        let sessions = result.expect("v2 build succeeds");
        assert_eq!(sessions.len(), 1, "ordinary v2 data session only");
        assert!(
            sessions
                .iter()
                .all(|session| session.encoding == WireEncoding::V2 && !session.is_telemetry)
        );
    }

    /// A `TotalThroughput` command with only the values this test asserts.
    fn total_throughput_command(timestamp: u64) -> IngestorCommand {
        IngestorCommand::TotalThroughput {
            timestamp,
            download_bytes: 1_000,
            upload_bytes: 500,
            shaped_download_bytes: 900,
            shaped_upload_bytes: 450,
            packets_down: 10,
            packets_up: 5,
            tcp_packets_down: 8,
            tcp_packets_up: 4,
            udp_packets_down: 2,
            udp_packets_up: 1,
            icmp_packets_down: 0,
            icmp_packets_up: 0,
            max_rtt: Some(20.0),
            min_rtt: Some(2.0),
            median_rtt: Some(5.0),
            tcp_retransmits_down: 1,
            tcp_retransmits_up: 0,
            cake_marks_down: 2,
            cake_marks_up: 1,
            cake_drops_down: 0,
            cake_drops_up: 0,
        }
    }

    fn two_way_command(timestamp: u64) -> IngestorCommand {
        IngestorCommand::TwoWayFlow {
            start_time: timestamp,
            end_time: timestamp + 10,
            local_ip: local_ip(),
            remote_ip: remote_ip(),
            protocol: 6,
            dst_port: 443,
            src_port: 40002,
            bytes_down: 1_500,
            bytes_up: 250,
            packets_down: 12,
            packets_up: 3,
            retransmit_times_down: vec![1, 2, 3],
            retransmit_times_up: vec![4, 5],
            rtt1: 12.0,
            rtt2: 15.0,
            circuit_hash: 1001,
        }
    }

    #[test]
    fn v3_inline_p3_extras_attach_and_active_memberships_emit_with_protocol_alone() {
        use crate::lts2_sys::control_channel::WireProtocolSnapshot;
        use crate::lts2_sys::protocol_v3::Session;
        let tick = 1_700_000_000u64;
        let mut queue = MessageQueue::new();
        queue.ingest(total_throughput_command(tick));
        queue.ingest(IngestorCommand::CircuitRttBatch(vec![CircuitRtt {
            timestamp: tick,
            circuit_hash: 1001,
            median_rtt: 5.0,
        }]));
        queue.ingest(IngestorCommand::SiteRttBatch(vec![SiteRtt {
            timestamp: tick,
            site_hash: 2001,
            median_rtt: 6.0,
        }]));
        queue.ingest(two_way_command(tick));
        queue.ingest(IngestorCommand::CircuitThroughputBatch(circuit_throughput_rows()));
        queue.ingest(IngestorCommand::P3RttExtras(P3RttExtras {
            shaper_p95_ms: vec![(tick, 11.5)],
            circuit_p95_ms: vec![(tick, 1001, 7.25)],
            site_p95_ms: vec![(tick, 2001, 8.75)],
        }));

        let (result, _) = build_with_counted_snapshot(&mut queue, v3_snapshot());
        let sessions = result.expect("v3 build");
        let mut base_decoded: Option<Session> = None;
        let mut active_rows = None;
        for session in &sessions {
            assert_eq!(session.encoding, WireEncoding::V3);
            assert!(!session.is_telemetry);
            let raw = inflate_v3_chunks(&session.chunks);
            let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("session decodes");
            if !decoded.shaper_throughput.is_empty() {
                assert!(base_decoded.is_none(), "one base session");
                base_decoded = Some(decoded);
            } else if let Some(rows) = decoded.active_circuit_hashes {
                active_rows = Some(rows);
            }
        }
        let decoded = base_decoded.expect("base session");
        assert_eq!(decoded.shaper_throughput[0].p95_rtt, Some(11.5));
        assert_eq!(decoded.circuit_rtt[0].p95_rtt, Some(7.25));
        assert_eq!(decoded.site_rtt[0].p95_rtt, Some(8.75));
        let flow = &decoded.two_way_flows.as_ref().expect("flows")[0];
        assert_eq!(flow.retransmit_count_down, Some(3));
        assert_eq!(flow.retransmit_count_up, Some(2));
        assert_eq!(flow.retransmit_times_down, vec![1, 2, 3]);
        let active_rows = active_rows.expect("active membership session");
        assert_eq!(
            active_rows
                .iter()
                .map(|row| row.circuit_hash)
                .collect::<Vec<_>>(),
            vec![1001, 1002]
        );

        // Protocol v2 suppresses the v3-only inline extras and active session.
        let mut queue = MessageQueue::new();
        queue.ingest(total_throughput_command(tick));
        queue.ingest(two_way_command(tick));
        queue.ingest(IngestorCommand::CircuitThroughputBatch(vec![CircuitThroughput {
            timestamp: tick,
            circuit_hash: 1001,
            download_bytes: 0,
            upload_bytes: 0,
            packets_down: 0,
            packets_up: 0,
            tcp_packets_down: 0,
            tcp_packets_up: 0,
            udp_packets_down: 0,
            udp_packets_up: 0,
            icmp_packets_down: 0,
            icmp_packets_up: 0,
        }]));
        queue.ingest(IngestorCommand::P3RttExtras(P3RttExtras {
            shaper_p95_ms: vec![(tick, 11.5)],
            circuit_p95_ms: Vec::new(),
            site_p95_ms: Vec::new(),
        }));
        let (result, _) =
            build_with_counted_snapshot(&mut queue, WireProtocolSnapshot { protocol: Some(2) });
        let sessions = result.expect("v2 build");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].encoding, WireEncoding::V2);
        assert!(!sessions[0].is_telemetry);
    }

    fn all_families_queue() -> MessageQueue {
        let tick = 1_700_000_000u64;
        let mut queue = MessageQueue::new();
        queue.ingest(total_throughput_command(tick));
        queue.ingest(IngestorCommand::ShapedDevices {
            timestamp: tick,
            devices: b"shaped-devices".to_vec(),
        });
        queue.ingest(IngestorCommand::NetworkTree {
            timestamp: tick,
            tree: b"network-tree".to_vec(),
        });
        queue.ingest(IngestorCommand::CircuitThroughputBatch(
            circuit_throughput_rows(),
        ));
        queue.ingest(IngestorCommand::CircuitRetransmitsBatch(vec![
            CircuitRetransmits {
                timestamp: tick,
                circuit_hash: 1001,
                tcp_retransmits_down: 3,
                tcp_retransmits_up: 2,
            },
        ]));
        queue.ingest(IngestorCommand::CircuitRttBatch(vec![CircuitRtt {
            timestamp: tick,
            circuit_hash: 1001,
            median_rtt: 12.5,
        }]));
        queue.ingest(IngestorCommand::CircuitCakeDropsBatch(vec![
            CircuitCakeDrops {
                timestamp: tick,
                circuit_hash: 1001,
                cake_drops_down: 3,
                cake_drops_up: 2,
            },
        ]));
        queue.ingest(IngestorCommand::CircuitCakeMarksBatch(vec![
            CircuitCakeMarks {
                timestamp: tick,
                circuit_hash: 1001,
                cake_marks_down: 6,
                cake_marks_up: 5,
            },
        ]));
        queue.ingest(IngestorCommand::SiteCakeDropsBatch(vec![SiteCakeDrops {
            timestamp: tick,
            site_hash: 2001,
            cake_drops_down: 8,
            cake_drops_up: 7,
        }]));
        queue.ingest(IngestorCommand::SiteCakeMarksBatch(vec![SiteCakeMarks {
            timestamp: tick,
            site_hash: 2001,
            cake_marks_down: 12,
            cake_marks_up: 10,
        }]));
        queue.ingest(IngestorCommand::SiteRetransmitsBatch(vec![
            SiteRetransmits {
                timestamp: tick,
                site_hash: 2001,
                tcp_retransmits_down: 21,
                tcp_retransmits_up: 8,
            },
        ]));
        queue.ingest(IngestorCommand::SiteRttBatch(vec![SiteRtt {
            timestamp: tick,
            site_hash: 2001,
            median_rtt: 22.25,
        }]));
        queue.ingest(IngestorCommand::SiteThroughputBatch(vec![SiteThroughput {
            timestamp: tick,
            site_hash: 2001,
            download_bytes: 1_200_000,
            upload_bytes: 300_000,
            packets_down: 1_000,
            packets_up: 700,
            packets_tcp_down: 700,
            packets_tcp_up: 500,
            packets_udp_down: 200,
            packets_udp_up: 150,
            packets_icmp_down: 60,
            packets_icmp_up: 25,
        }]));
        queue.ingest(IngestorCommand::ShaperUtilization {
            tick,
            average_cpu: 23.5,
            peak_cpu: 61.25,
            memory_percent: 42.75,
        });
        queue.ingest(IngestorCommand::OneWayFlow {
            start_time: tick,
            end_time: tick + 15,
            local_ip: local_ip(),
            remote_ip: remote_ip(),
            protocol: 17,
            dst_port: 53,
            src_port: 40001,
            bytes: 512,
            circuit_hash: 1001,
        });
        queue.ingest(two_way_command(tick));
        queue.ingest(IngestorCommand::AllowSubnet("10.0.0.0/8".to_string()));
        queue.ingest(IngestorCommand::IgnoreSubnet("192.168.0.0/16".to_string()));
        queue.ingest(IngestorCommand::FlowCount {
            timestamp: tick,
            flow_count: 321,
        });
        queue.ingest(IngestorCommand::BlackboardFragments(vec![
            b"board-suppressed".to_vec(),
        ]));
        queue.ingest(IngestorCommand::P3RttExtras(P3RttExtras {
            shaper_p95_ms: vec![(tick, 14.25)],
            circuit_p95_ms: vec![(tick, 1001, 21.75)],
            site_p95_ms: vec![(tick, 2001, 31.5)],
        }));
        queue.ingest(IngestorCommand::ImpactKpiBatch(vec![ImpactKpi {
            timestamp: tick,
            monitored_circuits: 1,
            ..Default::default()
        }]));
        queue.ingest(IngestorCommand::DnsLatencyBatch(vec![dns_row(
            crate::lts2_sys::protocol_v3::DnsScope::Network,
        )]));
        queue.ingest(IngestorCommand::CakeTinBatch(vec![cake_row(1001)]));
        queue
    }

    #[test]
    fn v3_protocol_alone_emits_every_base_telemetry_p3_and_p4_family() {
        use crate::lts2_sys::protocol_v3::Session;
        let snapshot = telemetry_test_snapshot();
        let mut gate = TelemetryGate::new();
        gate.record_snapshot(snapshot.clone());
        let now = Instant::now();
        let mut queue = all_families_queue();
        let (result, calls) =
            build_with_counted_snapshot_and_telemetry(&mut queue, &mut gate, now, v3_snapshot());
        let sessions = result.expect("complete v3 build succeeds");
        assert_eq!(calls, 1);
        assert!(
            queue.is_empty(),
            "queue drained including the suppressed v2 board fragments"
        );
        assert!(
            sessions
                .iter()
                .all(|session| session.encoding == WireEncoding::V3),
            "protocol v3 alone emits no v2 sessions"
        );
        assert_eq!(
            sessions.len(),
            6,
            "one base, one telemetry, and one session per optional family"
        );

        let mut base: Option<Session> = None;
        let mut telemetry_sessions = 0usize;
        let mut active = Vec::new();
        let mut impact = Vec::new();
        let mut dns = Vec::new();
        let mut cake = Vec::new();
        for session in &sessions {
            let raw = inflate_v3_chunks(&session.chunks);
            let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("v3 session decodes");
            if session.is_telemetry {
                telemetry_sessions += 1;
                assert_eq!(
                    decoded.device_telemetry.as_deref(),
                    Some(snapshot.as_slice())
                );
                assert!(decoded.shaper_throughput.is_empty());
                assert!(decoded.blackboard_json.is_none());
                continue;
            }
            if !decoded.shaper_throughput.is_empty() {
                assert!(base.is_none(), "one base session");
                base = Some(decoded);
                continue;
            }
            let populated = [
                decoded.active_circuit_hashes.is_some(),
                decoded.impact_kpi.is_some(),
                decoded.dns_latency.is_some(),
                decoded.cake_tin.is_some(),
            ];
            assert_eq!(
                populated.iter().filter(|&&present| present).count(),
                1,
                "an optional session carries exactly one family"
            );
            assert!(decoded.device_telemetry.is_none());
            assert!(decoded.blackboard_json.is_none());
            active.extend(decoded.active_circuit_hashes.unwrap_or_default());
            impact.extend(decoded.impact_kpi.unwrap_or_default());
            dns.extend(decoded.dns_latency.unwrap_or_default());
            cake.extend(decoded.cake_tin.unwrap_or_default());
        }
        let base = base.expect("base data session");
        assert_eq!(base.shaper_throughput.len(), 1);
        assert_eq!(base.shaper_throughput[0].p95_rtt, Some(14.25));
        assert_eq!(base.shaped_devices.len(), 1);
        assert_eq!(base.network_tree.len(), 1);
        assert_eq!(base.circuit_throughput.len(), 3);
        assert_eq!(base.circuit_retransmits.len(), 1);
        assert_eq!(base.circuit_rtt.len(), 1);
        assert_eq!(base.circuit_rtt[0].p95_rtt, Some(21.75));
        assert_eq!(base.circuit_cake_drops.len(), 1);
        assert_eq!(base.circuit_cake_marks.len(), 1);
        assert_eq!(base.site_cake_drops.len(), 1);
        assert_eq!(base.site_cake_marks.len(), 1);
        assert_eq!(base.site_retransmits.len(), 1);
        assert_eq!(base.site_rtt.len(), 1);
        assert_eq!(base.site_rtt[0].p95_rtt, Some(31.5));
        assert_eq!(base.site_throughput.len(), 1);
        assert_eq!(base.shaper_utilization.as_ref().map(Vec::len), Some(1));
        assert_eq!(base.one_way_flows.as_ref().map(Vec::len), Some(1));
        assert_eq!(base.two_way_flows.as_ref().map(Vec::len), Some(1));
        let flow = &base.two_way_flows.as_ref().expect("two-way flows")[0];
        assert_eq!(flow.retransmit_count_down, Some(3));
        assert_eq!(flow.retransmit_count_up, Some(2));
        assert_eq!(base.allowed_ips, Some(vec!["10.0.0.0/8".to_string()]));
        assert_eq!(base.ignored_ips, Some(vec!["192.168.0.0/16".to_string()]));
        assert_eq!(base.flow_count.as_ref().map(Vec::len), Some(1));
        assert!(base.device_count.is_none());
        assert!(
            base.blackboard_json.is_none(),
            "protocol v3 suppresses the v2 blackboard blobs"
        );
        assert!(base.device_telemetry.is_none());
        assert!(base.active_circuit_hashes.is_none());
        assert!(base.impact_kpi.is_none());
        assert!(base.dns_latency.is_none());
        assert!(base.cake_tin.is_none());

        assert_eq!(telemetry_sessions, 1);
        assert_eq!(
            active
                .iter()
                .map(|row| row.circuit_hash)
                .collect::<Vec<_>>(),
            vec![1001, 1002]
        );
        assert_eq!(
            impact.iter().map(|row| row.timestamp).collect::<Vec<_>>(),
            vec![1_700_000_000]
        );
        assert_eq!(dns.len(), 1);
        assert_eq!(cake.len(), 1);
    }
}
