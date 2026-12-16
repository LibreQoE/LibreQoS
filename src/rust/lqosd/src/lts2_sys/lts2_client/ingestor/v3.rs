//! Protocol v3 ingest session encoding (`[WIRE_VERSION_V3][CBOR Session]`).
//!
//! The v2 path stays in `message_queue.rs` untouched. This module converts
//! the queued v2 `IngestSession` into the v3 [`Session`], encodes the leading
//! version byte plus CBOR into one deflate/chunk pipeline, and splits rows
//! across sessions when the 4 MiB v3 budget would be exceeded.

use crate::lts2_sys::control_channel::WireEncoding;
use crate::lts2_sys::p3_extras::{P3RttExtras, unique_map};
use crate::lts2_sys::protocol_v3::{
    ActiveCircuit, BlobRow, CakeTin, CircuitRttV3, DeviceTelemetry, DnsLatency, ImpactKpi,
    MAX_SESSION_BYTES, Session, ShaperThroughputV3, SiteRttV3, TwoWayFlowV3, WIRE_VERSION_V3,
};
use crate::lts2_sys::shared_types::{IngestSession, NetworkTree, ShapedDevices};
use anyhow::{bail, Result};
use serde::Serialize;
use tracing::{info, warn};
use uuid::Uuid;

/// One emitted ingest session and the local wire encoding it was built for.
///
/// REV-D4: `EncodedSession` and `chunk_raw` stay in place (v3 here, chunking
/// in `message_queue.rs`) because both the v2 and v3 emit paths share them;
/// moving them into a sibling module would only add import churn.
#[derive(Debug)]
pub(crate) struct EncodedSession {
    pub(crate) encoding: WireEncoding,
    pub(crate) chunks: Vec<Vec<u8>>,
    /// Whether this session is the dedicated device-telemetry snapshot (used
    /// to advance the telemetry emission gate after a successful queue send).
    pub(crate) is_telemetry: bool,
}

/// Local refusal bound on the v3 data session count (and, in
/// `message_queue.rs`, on the combined strict v2 retry). The lts2
/// gateway/ingestor flushes one arena batch when it reaches 60 sessions
/// (`shaper_gateway/src/websocket/handler.rs`, `sealed_batch.len() >= 60`).
/// This is not an atomicity guarantee: S0 concatenates blackboard fragments
/// within one server batch, and prior occupancy or timing may split even a
/// small flush across batches. P2 must replace this pre-existing v2
/// dependency with cross-batch reassembly.
pub(crate) const ARENA_BATCH_SESSION_LIMIT: usize = 60;

/// Genuine v3 capacity refusals: the flush cannot fit the v3 byte budget or
/// the local arena batch session limit. Downcastable through `anyhow::Error`
/// so the caller can restore the unchanged envelope and fall back to a strict
/// v2 flush for this window; serialization, accounting-mismatch, and
/// unexpected final-size invariant errors stay plain `anyhow` errors and
/// propagate without fallback.
#[derive(Debug, thiserror::Error)]
pub(crate) enum V3BudgetError {
    #[error(
        "LTS v3 session budget: identity envelope ({base_len} bytes) exceeds the {max_bytes}-byte session budget"
    )]
    IdentityEnvelope { base_len: usize, max_bytes: usize },
    #[error(
        "LTS v3 session budget: indivisible {field_name} row {row_index} ({row_len} bytes) exceeds the {max_bytes}-byte session budget; refusing partial submission"
    )]
    IndivisibleRow {
        max_bytes: usize,
        field_name: &'static str,
        row_index: usize,
        row_len: usize,
    },
    #[error(
        "LTS v3 flush needs {sessions} ingest sessions, exceeding the {limit}-session arena batch limit; refusing partial submission"
    )]
    ArenaBatchLimit { sessions: usize, limit: usize },
}

/// True when `error` is a genuine v3 capacity refusal that a strict v2 flush
/// may still recover. Never decides from error text.
pub(crate) fn is_budget_refusal(error: &anyhow::Error) -> bool {
    error.downcast_ref::<V3BudgetError>().is_some()
}

/// Warn once on the volume diagnostic target when a genuine v3 capacity
/// refusal routes this flush through the strict v2 fallback.
pub(crate) fn warn_budget_fallback(error: &anyhow::Error) {
    warn!(
        target: "lqos_lts_volume",
        "LTS v3 budget refusal, falling back to protocol=2 for this flush only: {error:#}"
    );
}

fn cbor_array_header_len(len: usize) -> usize {
    if len < 24 {
        1
    } else if len <= u8::MAX as usize {
        2
    } else if len <= u16::MAX as usize {
        3
    } else if len <= u32::MAX as usize {
        5
    } else {
        9
    }
}

fn cbor_byte_string_header_len(len: usize) -> usize {
    cbor_array_header_len(len)
}

/// Increment to the session's CBOR length when appending one row of
/// `row_len` bytes to a field that already holds `existing_rows` rows.
fn array_row_increment(existing_rows: usize, row_len: usize) -> usize {
    cbor_array_header_len(existing_rows + 1) - cbor_array_header_len(existing_rows) + row_len
}

fn cbor_len<T: Serialize>(value: &T) -> Result<usize> {
    Ok(serde_cbor::to_vec(value)?.len())
}

fn serialize_prefixed(session: &Session) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    buffer.push(WIRE_VERSION_V3);
    serde_cbor::to_writer(&mut buffer, session)
        .map_err(|error| anyhow::anyhow!("failed to serialize v3 session: {error}"))?;
    Ok(buffer)
}

/// Convert the queued v2 session into the equivalent v3 envelope, moving every
/// row vector and mapping the two blob families to CBOR byte-string rows.
///
/// Production ingest does not put the board in `message`; it routes
/// `IngestorCommand::BlackboardFragments` separately in `MessageQueue::ingest`
/// (`message_queue.rs`) and emits ordered v2 fragment-only sessions. The
/// `blackboard_json` mapping below is retained for legacy/direct session
/// encoding (for example, the frozen fixture tests) and is not a second board
/// path in production.
pub(crate) fn session_from_ingest(
    message: &mut IngestSession,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    extras: Option<&P3RttExtras>,
) -> Session {
    // `Some(extras)` attaches the inline P3 fields (retransmit counts and p95
    // RTT); `None` is the base-only encoding used for a budget retry.
    let shaper_p95 = extras
        .map(|extras| unique_map(&extras.shaper_p95_ms))
        .unwrap_or_default();
    let circuit_p95 = extras
        .map(|extras| {
            unique_map(
                &extras
                    .circuit_p95_ms
                    .iter()
                    .map(|(timestamp, hash, p95)| ((*timestamp, *hash), *p95))
                    .collect::<Vec<_>>(),
            )
        })
        .unwrap_or_default();
    let site_p95 = extras
        .map(|extras| {
            unique_map(
                &extras
                    .site_p95_ms
                    .iter()
                    .map(|(timestamp, hash, p95)| ((*timestamp, *hash), *p95))
                    .collect::<Vec<_>>(),
            )
        })
        .unwrap_or_default();
    Session {
        license_key: license_uuid,
        node_id: node_id.to_string(),
        node_name: node_name.to_string(),
        shaper_throughput: std::mem::take(&mut message.shaper_throughput)
            .into_iter()
            .map(|row| {
                let mut converted = ShaperThroughputV3::from(row);
                if let Some(p95) = shaper_p95.get(&converted.tick) {
                    converted.p95_rtt = Some(*p95);
                }
                converted
            })
            .collect(),
        shaped_devices: std::mem::take(&mut message.shaped_devices)
            .into_iter()
            .map(|row| BlobRow {
                tick: row.tick,
                blob: row.blob.into(),
            })
            .collect(),
        network_tree: std::mem::take(&mut message.network_tree)
            .into_iter()
            .map(|row| BlobRow {
                tick: row.tick,
                blob: row.blob.into(),
            })
            .collect(),
        circuit_throughput: std::mem::take(&mut message.circuit_throughput),
        circuit_retransmits: std::mem::take(&mut message.circuit_retransmits),
        circuit_rtt: std::mem::take(&mut message.circuit_rtt)
            .into_iter()
            .map(|row| {
                let mut converted = CircuitRttV3::from(row);
                if let Some(p95) = circuit_p95.get(&(converted.timestamp, converted.circuit_hash)) {
                    converted.p95_rtt = Some(*p95);
                }
                converted
            })
            .collect(),
        circuit_cake_drops: std::mem::take(&mut message.circuit_cake_drops),
        circuit_cake_marks: std::mem::take(&mut message.circuit_cake_marks),
        site_cake_drops: std::mem::take(&mut message.site_cake_drops),
        site_cake_marks: std::mem::take(&mut message.site_cake_marks),
        site_retransmits: std::mem::take(&mut message.site_retransmits),
        site_rtt: std::mem::take(&mut message.site_rtt)
            .into_iter()
            .map(|row| {
                let mut converted = SiteRttV3::from(row);
                if let Some(p95) = site_p95.get(&(converted.timestamp, converted.site_hash)) {
                    converted.p95_rtt = Some(*p95);
                }
                converted
            })
            .collect(),
        site_throughput: std::mem::take(&mut message.site_throughput),
        shaper_utilization: std::mem::take(&mut message.shaper_utilization),
        one_way_flows: std::mem::take(&mut message.one_way_flows),
        two_way_flows: std::mem::take(&mut message.two_way_flows).map(|rows| {
            rows.into_iter()
                .map(|row| {
                    let mut converted = TwoWayFlowV3::from(row);
                    if extras.is_some() {
                        // Insight reads only the array length; the legacy
                        // export pads/truncates each array to its counted
                        // total, so the checked array length is the count.
                        converted.retransmit_count_down =
                            retransmit_count(converted.retransmit_times_down.len());
                        converted.retransmit_count_up =
                            retransmit_count(converted.retransmit_times_up.len());
                    }
                    converted
                })
                .collect()
        }),
        allowed_ips: std::mem::take(&mut message.allowed_ips),
        ignored_ips: std::mem::take(&mut message.ignored_ips),
        // Legacy inline board field only; production fragments are emitted
        // separately as ordered v2 fragment sessions by `message_queue.rs`.
        blackboard_json: std::mem::take(&mut message.blackboard_json)
            .map(serde_bytes::ByteBuf::from),
        flow_count: std::mem::take(&mut message.flow_count),
        // The shaper has no device_count producer; keep the family absent.
        device_count: None,
        // P2 device telemetry has no producer in this client yet.
        device_telemetry: None,
        // P3 active memberships ride dedicated optional sessions, not the
        // base data envelope; P4 families have no producer in this client yet.
        active_circuit_hashes: None,
        impact_kpi: None,
        dns_latency: None,
        cake_tin: None,
    }
}

/// Exact inverse of [`session_from_ingest`], restoring every field moved out
/// of the envelope. Called only on a typed [`V3BudgetError`], before any row
/// has been moved or dropped by the encoder, so the v3 encode failure leaves
/// the envelope byte-identical to its pre-call state for the strict v2 retry.
fn session_into_ingest(session: Session, message: &mut IngestSession) {
    let Session {
        // `session_from_ingest` never moved the identity fields out of
        // `message`, so the original identity is retained untouched here.
        license_key: _,
        node_id: _,
        node_name: _,
        shaper_throughput,
        shaped_devices,
        network_tree,
        circuit_throughput,
        circuit_retransmits,
        circuit_rtt,
        circuit_cake_drops,
        circuit_cake_marks,
        site_cake_drops,
        site_cake_marks,
        site_retransmits,
        site_rtt,
        site_throughput,
        shaper_utilization,
        one_way_flows,
        two_way_flows,
        allowed_ips,
        ignored_ips,
        blackboard_json,
        flow_count,
        // `device_count` was never produced by the shaper and has no
        // `IngestSession` field; it remains absent.
        device_count: _,
        // P2 device telemetry is not produced by this client yet.
        device_telemetry: _,
        // The optional P3/P4 families have no v2 envelope counterpart; the
        // v3 encoder only restores a session it built from `message`, where
        // these are absent.
        active_circuit_hashes: _,
        impact_kpi: _,
        dns_latency: _,
        cake_tin: _,
    } = session;
    message.shaper_throughput = shaper_throughput
        .into_iter()
        .map(Into::into)
        .collect();
    message.shaped_devices = shaped_devices
        .into_iter()
        .map(|row| ShapedDevices {
            tick: row.tick,
            blob: row.blob.into_vec(),
        })
        .collect();
    message.network_tree = network_tree
        .into_iter()
        .map(|row| NetworkTree {
            tick: row.tick,
            blob: row.blob.into_vec(),
        })
        .collect();
    message.circuit_throughput = circuit_throughput;
    message.circuit_retransmits = circuit_retransmits;
    message.circuit_rtt = circuit_rtt.into_iter().map(Into::into).collect();
    message.circuit_cake_drops = circuit_cake_drops;
    message.circuit_cake_marks = circuit_cake_marks;
    message.site_cake_drops = site_cake_drops;
    message.site_cake_marks = site_cake_marks;
    message.site_retransmits = site_retransmits;
    message.site_rtt = site_rtt.into_iter().map(Into::into).collect();
    message.site_throughput = site_throughput;
    message.shaper_utilization = shaper_utilization;
    message.one_way_flows = one_way_flows;
    message.two_way_flows =
        two_way_flows.map(|rows| rows.into_iter().map(Into::into).collect());
    message.allowed_ips = allowed_ips;
    message.ignored_ips = ignored_ips;
    message.blackboard_json = blackboard_json.map(|bytes| bytes.into_vec());
    message.flow_count = flow_count;
}

#[derive(Clone, Copy, Default)]
struct SessionCounts {
    one_way: usize,
    two_way: usize,
    shaper_util_rows: usize,
    circuit_throughput_rows: usize,
    site_throughput_rows: usize,
}

impl SessionCounts {
    fn from_session(session: &Session) -> Self {
        Self {
            one_way: session.one_way_flows.as_ref().map_or(0, Vec::len),
            two_way: session.two_way_flows.as_ref().map_or(0, Vec::len),
            shaper_util_rows: session.shaper_utilization.as_ref().map_or(0, Vec::len),
            circuit_throughput_rows: session.circuit_throughput.len(),
            site_throughput_rows: session.site_throughput.len(),
        }
    }
}

/// Single wire-order field list driving both the borrowed sizing pass and the
/// moving pass. The order and kinds mirror `Session`'s encoding exactly.
macro_rules! for_each_v3_field {
    ($handler:ident, $state:ident, $session:ident) => {{
        $handler!($state, $session, 0usize, shaper_throughput, "shaper_throughput", vec);
        $handler!($state, $session, 1usize, shaped_devices, "shaped_devices", vec);
        $handler!($state, $session, 2usize, network_tree, "network_tree", vec);
        $handler!($state, $session, 3usize, circuit_throughput, "circuit_throughput", vec);
        $handler!($state, $session, 4usize, circuit_retransmits, "circuit_retransmits", vec);
        $handler!($state, $session, 5usize, circuit_rtt, "circuit_rtt", vec);
        $handler!($state, $session, 6usize, circuit_cake_drops, "circuit_cake_drops", vec);
        $handler!($state, $session, 7usize, circuit_cake_marks, "circuit_cake_marks", vec);
        $handler!($state, $session, 8usize, site_cake_drops, "site_cake_drops", vec);
        $handler!($state, $session, 9usize, site_cake_marks, "site_cake_marks", vec);
        $handler!($state, $session, 10usize, site_retransmits, "site_retransmits", vec);
        $handler!($state, $session, 11usize, site_rtt, "site_rtt", vec);
        $handler!($state, $session, 12usize, site_throughput, "site_throughput", vec);
        $handler!($state, $session, 13usize, shaper_utilization, "shaper_utilization", option_vec);
        $handler!($state, $session, 14usize, one_way_flows, "one_way_flows", option_vec);
        $handler!($state, $session, 15usize, two_way_flows, "two_way_flows", option_vec);
        $handler!($state, $session, 16usize, allowed_ips, "allowed_ips", option_vec);
        $handler!($state, $session, 17usize, ignored_ips, "ignored_ips", option_vec);
        $handler!($state, $session, 18usize, blackboard_json, "blackboard_json", inline_blob);
        $handler!($state, $session, 19usize, flow_count, "flow_count", option_vec);
        $handler!($state, $session, 20usize, device_count, "device_count", option_vec);
    }};
}

/// Borrowed sizing pass: computes the session cut positions and expected CBOR
/// lengths without moving or copying any row.
macro_rules! size_v3_field {
    ($state:ident, $session:ident, $field_index:expr, $field:ident, $field_name:literal, vec) => {{
        let mut existing = 0usize;
        for (row_index, row) in $session.$field.iter().enumerate() {
            let row_len = cbor_len(row)?;
            let added = array_row_increment(existing, row_len);
            if $state.cur_len + added <= $state.cbor_budget {
                $state.cur_len += added;
                $state.has_data = true;
                existing += 1;
            } else {
                if !$state.has_data {
                    return Err(row_too_large(
                        $state.max_bytes,
                        $field_name,
                        row_index,
                        row_len,
                    )
                    .into());
                }
                $state.cuts.push(SessionCut {
                    field_index: $field_index,
                    row_index,
                    closed_cbor_len: $state.cur_len,
                });
                $state.cur_len = $state.base_len;
                $state.has_data = false;
                let added = array_row_increment(0, row_len);
                if $state.cur_len + added > $state.cbor_budget {
                    return Err(row_too_large(
                        $state.max_bytes,
                        $field_name,
                        row_index,
                        row_len,
                    )
                    .into());
                }
                $state.cur_len += added;
                $state.has_data = true;
                existing = 1;
            }
        }
    }};
    ($state:ident, $session:ident, $field_index:expr, $field:ident, $field_name:literal, option_vec) => {{
        if let Some(rows) = $session.$field.as_ref() {
            let mut existing = 0usize;
            for (row_index, row) in rows.iter().enumerate() {
                let row_len = cbor_len(row)?;
                let added = array_row_increment(existing, row_len);
                if $state.cur_len + added <= $state.cbor_budget {
                    $state.cur_len += added;
                    $state.has_data = true;
                    existing += 1;
                } else {
                    if !$state.has_data {
                        return Err(row_too_large(
                            $state.max_bytes,
                            $field_name,
                            row_index,
                            row_len,
                        )
                        .into());
                    }
                    $state.cuts.push(SessionCut {
                        field_index: $field_index,
                        row_index,
                        closed_cbor_len: $state.cur_len,
                    });
                    $state.cur_len = $state.base_len;
                    $state.has_data = false;
                    let added = array_row_increment(0, row_len);
                    if $state.cur_len + added > $state.cbor_budget {
                        return Err(row_too_large(
                            $state.max_bytes,
                            $field_name,
                            row_index,
                            row_len,
                        )
                        .into());
                    }
                    $state.cur_len += added;
                    $state.has_data = true;
                    existing = 1;
                }
            }
        }
    }};
    ($state:ident, $session:ident, $field_index:expr, $field:ident, $field_name:literal, inline_blob) => {{
        if let Some(bytes) = $session.$field.as_ref() {
            let len = bytes.len();
            if len > 0 {
                // Base has a 1-byte null; replace it with the byte-string
                // header + payload.
                let added = cbor_byte_string_header_len(len) + len - 1;
                if $state.cur_len + added <= $state.cbor_budget {
                    $state.cur_len += added;
                    $state.has_data = true;
                } else {
                    if !$state.has_data {
                        return Err(row_too_large($state.max_bytes, $field_name, 0, len).into());
                    }
                    $state.cuts.push(SessionCut {
                        field_index: $field_index,
                        row_index: 0,
                        closed_cbor_len: $state.cur_len,
                    });
                    $state.cur_len = $state.base_len;
                    $state.has_data = false;
                    if $state.cur_len + added > $state.cbor_budget {
                        return Err(row_too_large($state.max_bytes, $field_name, 0, len).into());
                    }
                    $state.cur_len += added;
                    $state.has_data = true;
                }
            }
        }
    }};
}

/// Moving pass: consumes rows at the planned cut positions, chunks each
/// finished session immediately, and keeps only the compressed output.
macro_rules! move_v3_field {
    ($writer:ident, $session:ident, $field_index:expr, $field:ident, $field_name:literal, vec) => {{
        let rows = std::mem::take(&mut $session.$field);
        for (row_index, row) in rows.into_iter().enumerate() {
            let row_len = cbor_len(&row)?;
            $writer.before_row($field_index, row_index)?;
            let existing = $writer.cur.$field.len();
            let added = array_row_increment(existing, row_len);
            if $writer.cur_len + added > $writer.cbor_budget {
                bail!(
                    "LTS v3 session budget accounting mismatch: planned split cannot fit {} row {row_index}",
                    $field_name
                );
            }
            $writer.cur.$field.push(row);
            $writer.cur_len += added;
        }
    }};
    ($writer:ident, $session:ident, $field_index:expr, $field:ident, $field_name:literal, option_vec) => {{
        if let Some(rows) = std::mem::take(&mut $session.$field) {
            if rows.is_empty() && $writer.cur.$field.is_none() {
                $writer.cur.$field = Some(Vec::new());
            }
            for (row_index, row) in rows.into_iter().enumerate() {
                let row_len = cbor_len(&row)?;
                $writer.before_row($field_index, row_index)?;
                let existing = $writer.cur.$field.as_ref().map_or(0, Vec::len);
                let added = array_row_increment(existing, row_len);
                if $writer.cur_len + added > $writer.cbor_budget {
                    bail!(
                        "LTS v3 session budget accounting mismatch: planned split cannot fit {} row {row_index}",
                        $field_name
                    );
                }
                $writer
                    .cur
                    .$field
                    .get_or_insert_with(Vec::new)
                    .push(row);
                $writer.cur_len += added;
            }
        }
    }};
    ($writer:ident, $session:ident, $field_index:expr, $field:ident, $field_name:literal, inline_blob) => {{
        if let Some(bytes) = std::mem::take(&mut $session.$field) {
            let len = bytes.len();
            if len == 0 {
                if $writer.cur.$field.is_none() {
                    $writer.cur.$field = Some(serde_bytes::ByteBuf::new());
                }
            } else {
                let added = cbor_byte_string_header_len(len) + len - 1;
                $writer.before_row($field_index, 0)?;
                if $writer.cur_len + added > $writer.cbor_budget {
                    bail!(
                        "LTS v3 session budget accounting mismatch: planned split cannot fit {} blob",
                        $field_name
                    );
                }
                $writer.cur.$field = Some(bytes);
                $writer.cur_len += added;
            }
        }
    }};
}

fn identity_session(license_uuid: Uuid, node_id: &str, node_name: &str) -> Session {
    Session {
        license_key: license_uuid,
        node_id: node_id.to_string(),
        node_name: node_name.to_string(),
        ..Default::default()
    }
}

fn row_too_large(
    max_bytes: usize,
    field_name: &'static str,
    row_index: usize,
    row_len: usize,
) -> V3BudgetError {
    V3BudgetError::IndivisibleRow {
        max_bytes,
        field_name,
        row_index,
        row_len,
    }
}

struct SessionCut {
    field_index: usize,
    row_index: usize,
    closed_cbor_len: usize,
}

struct SessionPlan {
    cuts: Vec<SessionCut>,
    final_cbor_len: usize,
}

struct SizingState {
    base_len: usize,
    cbor_budget: usize,
    max_bytes: usize,
    cur_len: usize,
    has_data: bool,
    cuts: Vec<SessionCut>,
}

fn size_v3_sessions(
    session: &Session,
    base_len: usize,
    cbor_budget: usize,
    max_bytes: usize,
) -> Result<SessionPlan> {
    let mut state = SizingState {
        base_len,
        cbor_budget,
        max_bytes,
        cur_len: base_len,
        has_data: false,
        cuts: Vec::new(),
    };
    for_each_v3_field!(size_v3_field, state, session);
    Ok(SessionPlan {
        cuts: state.cuts,
        final_cbor_len: state.cur_len,
    })
}

struct PlannedWriter {
    license_uuid: Uuid,
    node_id: String,
    node_name: String,
    cur: Session,
    cur_len: usize,
    base_len: usize,
    cbor_budget: usize,
    max_bytes: usize,
    cuts: Vec<SessionCut>,
    next_cut: usize,
    total_sessions: usize,
    finalized: usize,
    out: Vec<EncodedSession>,
}

impl PlannedWriter {
    fn new(
        license_uuid: Uuid,
        node_id: &str,
        node_name: &str,
        base_len: usize,
        cbor_budget: usize,
        max_bytes: usize,
        plan: SessionPlan,
    ) -> Self {
        let total_sessions = plan.cuts.len() + 1;
        Self {
            license_uuid,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            cur: identity_session(license_uuid, node_id, node_name),
            cur_len: base_len,
            base_len,
            cbor_budget,
            max_bytes,
            cuts: plan.cuts,
            next_cut: 0,
            total_sessions,
            finalized: 0,
            out: Vec::with_capacity(total_sessions),
        }
    }

    fn before_row(&mut self, field_index: usize, row_index: usize) -> Result<()> {
        let Some(cut) = self.cuts.get(self.next_cut) else {
            return Ok(());
        };
        let cut_position = (cut.field_index, cut.row_index);
        let current = (field_index, row_index);
        if cut_position < current {
            bail!(
                "LTS v3 session plan mismatch: missed planned cut at field {} row {} before field {field_index} row {row_index}",
                cut.field_index,
                cut.row_index
            );
        }
        if cut_position == current {
            let planned_cbor_len = cut.closed_cbor_len;
            self.finish_current(planned_cbor_len)?;
            self.next_cut += 1;
            self.cur = identity_session(self.license_uuid, &self.node_id, &self.node_name);
            self.cur_len = self.base_len;
        }
        Ok(())
    }

    fn finish_current(&mut self, planned_cbor_len: usize) -> Result<()> {
        let raw = serialize_prefixed(&self.cur)?;
        if raw.len() > self.max_bytes {
            bail!(
                "LTS v3 session budget: serialized session ({} bytes) exceeds the {}-byte budget",
                raw.len(),
                self.max_bytes
            );
        }
        let actual_cbor_len = raw.len() - 1;
        if actual_cbor_len != planned_cbor_len || actual_cbor_len != self.cur_len {
            bail!(
                "LTS v3 session budget accounting mismatch: planned {planned_cbor_len} bytes, computed {cur_len} bytes, serialized {actual_cbor_len} bytes",
                cur_len = self.cur_len
            );
        }
        let counts = SessionCounts::from_session(&self.cur);
        let chunks = super::message_queue::chunk_raw(&raw);
        let index = self.finalized + 1;
        log_v3_session(index, self.total_sessions, raw.len(), &chunks, counts);
        self.finalized = index;
        self.out.push(EncodedSession {
            encoding: WireEncoding::V3,
            chunks,
            is_telemetry: false,
        });
        Ok(())
    }

    fn finish_final(mut self, final_cbor_len: usize) -> Result<Vec<EncodedSession>> {
        if self.next_cut != self.cuts.len() {
            bail!(
                "LTS v3 session plan mismatch: {} planned cut(s) were not reached",
                self.cuts.len() - self.next_cut
            );
        }
        self.finish_current(final_cbor_len)?;
        if self.out.len() != self.total_sessions {
            bail!(
                "LTS v3 session count mismatch: planned {} sessions, built {}",
                self.total_sessions,
                self.out.len()
            );
        }
        Ok(self.out)
    }
}

/// Encode the data session rows, splitting populated row vectors in wire
/// order across sessions with the identity repeated in each.
fn encode_data_sessions(
    session: &mut Session,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    max_bytes: usize,
) -> Result<Vec<EncodedSession>> {
    let prefixed = serialize_prefixed(session)?;
    if prefixed.len() <= max_bytes {
        let counts = SessionCounts::from_session(session);
        let chunks = super::message_queue::chunk_raw(&prefixed);
        log_v3_session(1, 1, prefixed.len(), &chunks, counts);
        return Ok(vec![EncodedSession {
            encoding: WireEncoding::V3,
            chunks,
            is_telemetry: false,
        }]);
    }
    drop(prefixed);

    let base_len = cbor_len(&identity_session(license_uuid, node_id, node_name))?;
    let cbor_budget = max_bytes.saturating_sub(1);
    if base_len > cbor_budget {
        return Err(V3BudgetError::IdentityEnvelope {
            base_len,
            max_bytes,
        }
        .into());
    }
    let plan = size_v3_sessions(session, base_len, cbor_budget, max_bytes)?;
    let sessions = plan.cuts.len() + 1;
    if sessions > ARENA_BATCH_SESSION_LIMIT {
        return Err(V3BudgetError::ArenaBatchLimit {
            sessions,
            limit: ARENA_BATCH_SESSION_LIMIT,
        }
        .into());
    }
    let final_cbor_len = plan.final_cbor_len;
    let mut writer = PlannedWriter::new(
        license_uuid,
        node_id,
        node_name,
        base_len,
        cbor_budget,
        max_bytes,
        plan,
    );
    for_each_v3_field!(move_v3_field, writer, session);
    writer.finish_final(final_cbor_len)
}

fn log_v3_session(
    index: usize,
    total: usize,
    raw_len: usize,
    chunks: &[Vec<u8>],
    counts: SessionCounts,
) {
    let compressed_len: usize = chunks.iter().map(Vec::len).sum();
    let n_chunks = chunks.len();
    let flows_total = counts.one_way + counts.two_way;
    info!(
        target: "lqos_lts_volume",
        "LTS2 ingest session {}/{}: protocol={} one_way_flows={} two_way_flows={} flows_total={} \
         shaper_util_rows={} circuit_throughput_rows={} site_throughput_rows={} raw_bytes={} \
         compressed_bytes={} chunks={}",
        index,
        total,
        WIRE_VERSION_V3,
        counts.one_way,
        counts.two_way,
        flows_total,
        counts.shaper_util_rows,
        counts.circuit_throughput_rows,
        counts.site_throughput_rows,
        raw_len,
        compressed_len,
        n_chunks,
    );
}

/// Encode the queued data rows as ordered v3 sessions. Board fragments are not
/// part of the v3 envelope: `message_queue.rs` appends them after these data
/// sessions through the ordinary v2 fragment encoder.
///
/// A typed [`V3BudgetError`] is raised only before any row is moved or
/// dropped; on that error the moved fields are restored into `message` so the
/// caller can retry the same envelope through the strict v2 path.
pub(crate) fn encode_v3_sessions(
    message: &mut IngestSession,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    extras: Option<&P3RttExtras>,
) -> Result<Vec<EncodedSession>> {
    encode_v3_sessions_with_budget(
        message,
        license_uuid,
        node_id,
        node_name,
        MAX_SESSION_BYTES,
        extras,
    )
}

pub(crate) fn encode_v3_sessions_with_budget(
    message: &mut IngestSession,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    max_bytes: usize,
    extras: Option<&P3RttExtras>,
) -> Result<Vec<EncodedSession>> {
    let mut session = session_from_ingest(message, license_uuid, node_id, node_name, extras);
    match encode_data_sessions(&mut session, license_uuid, node_id, node_name, max_bytes) {
        Ok(sessions) => Ok(sessions),
        Err(error) => {
            if is_budget_refusal(&error) {
                session_into_ingest(session, message);
            }
            Err(error)
        }
    }
}

/// Checked P3 retransmit count from an existing retransmit-times array.
/// `Some(0)` is a measured zero when the array is empty; `None` when the
/// length does not fit the wire `u32`.
pub(crate) fn retransmit_count(array_len: usize) -> Option<u32> {
    u32::try_from(array_len).ok()
}

/// One transport-only optional family carried in dedicated v3 session(s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OptionalFamily {
    ActiveCircuitHashes,
    ImpactKpi,
    DnsLatency,
    CakeTin,
}

impl OptionalFamily {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ActiveCircuitHashes => "active_circuit_hashes",
            Self::ImpactKpi => "impact_kpi",
            Self::DnsLatency => "dns_latency",
            Self::CakeTin => "cake_tin",
        }
    }
}

/// Encode rows of one optional family into dedicated identity-bearing v3
/// sessions, splitting rows across sessions at the 4 MiB budget.
///
/// The wire Session omits a `None` optional family entirely, so the first row
/// of EACH fragment is charged the map-entry delta (map-header growth + the
/// encoded field key + the array header) in addition to the row bytes; later
/// rows only grow the array header and add the row. The probe session measures
/// the exact overhead from the live serializer so the accounting cannot drift
/// from the struct's field count. A row that cannot fit alone is a budget
/// refusal and the caller skips the whole family.
fn encode_optional_family_sessions<T, F>(
    family: OptionalFamily,
    build: F,
    rows: Vec<T>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    max_bytes: usize,
) -> Result<Vec<EncodedSession>>
where
    T: Serialize,
    F: Fn(Vec<T>) -> Session,
{
    let family = family.name();
    let base_len = cbor_len(&identity_session(license_uuid, node_id, node_name))?;
    let cbor_budget = max_bytes.saturating_sub(1);
    if base_len > cbor_budget {
        return Err(V3BudgetError::IdentityEnvelope {
            base_len,
            max_bytes,
        }
        .into());
    }
    let probe_len = cbor_len(&build(Vec::new()))?;
    let Some(map_entry_overhead) = probe_len.checked_sub(base_len) else {
        bail!("LTS v3 optional family {family} accounting: probe {probe_len} < base {base_len}");
    };
    let rows_total = rows.len();
    let mut sessions: Vec<EncodedSession> = Vec::new();
    let mut current: Vec<T> = Vec::new();
    let mut cur_len = base_len;
    let raw_bytes = std::cell::Cell::new(0usize);

    let close_session =
        |rows: Vec<T>, planned_len: usize, sessions: &mut Vec<EncodedSession>| -> Result<()> {
            let raw = serialize_prefixed(&build(rows))?;
            if raw.len() > max_bytes {
                bail!(
                    "LTS v3 optional family {family} session accounting: serialized {} bytes exceeds the {max_bytes}-byte budget",
                    raw.len()
                );
            }
            let actual_cbor_len = raw.len() - 1;
            if actual_cbor_len != planned_len {
                bail!(
                    "LTS v3 optional family {family} budget accounting mismatch: planned {planned_len} bytes, serialized {actual_cbor_len} bytes"
                );
            }
            raw_bytes.set(raw_bytes.get() + raw.len());
            let chunks = super::message_queue::chunk_raw(&raw);
            sessions.push(EncodedSession {
                encoding: WireEncoding::V3,
                chunks,
                is_telemetry: false,
            });
            Ok(())
        };

    for (row_index, row) in rows.into_iter().enumerate() {
        let row_len = cbor_len(&row)?;
        let added = if current.is_empty() {
            map_entry_overhead + array_row_increment(0, row_len)
        } else {
            array_row_increment(current.len(), row_len)
        };
        if cur_len + added <= cbor_budget {
            cur_len += added;
            current.push(row);
            continue;
        }
        if current.is_empty() {
            return Err(V3BudgetError::IndivisibleRow {
                max_bytes,
                field_name: family,
                row_index,
                row_len,
            }
            .into());
        }
        close_session(std::mem::take(&mut current), cur_len, &mut sessions)?;
        cur_len = base_len;
        let added = map_entry_overhead + array_row_increment(0, row_len);
        if cur_len + added > cbor_budget {
            return Err(V3BudgetError::IndivisibleRow {
                max_bytes,
                field_name: family,
                row_index,
                row_len,
            }
            .into());
        }
        cur_len += added;
        current.push(row);
    }
    if !current.is_empty() {
        close_session(current, cur_len, &mut sessions)?;
    }
    info!(
        target: "lqos_lts_volume",
        "LTS2 v3 optional family {family} queued: rows={rows_total} sessions={} raw_bytes={}",
        sessions.len(),
        raw_bytes.get()
    );
    Ok(sessions)
}

pub(crate) fn encode_active_circuit_sessions(
    rows: Vec<ActiveCircuit>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    max_bytes: usize,
) -> Result<Vec<EncodedSession>> {
    encode_optional_family_sessions(
        OptionalFamily::ActiveCircuitHashes,
        |rows| Session {
            license_key: license_uuid,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            active_circuit_hashes: Some(rows),
            ..Default::default()
        },
        rows,
        license_uuid,
        node_id,
        node_name,
        max_bytes,
    )
}

pub(crate) fn encode_impact_kpi_sessions(
    rows: Vec<ImpactKpi>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    max_bytes: usize,
) -> Result<Vec<EncodedSession>> {
    encode_optional_family_sessions(
        OptionalFamily::ImpactKpi,
        |rows| Session {
            license_key: license_uuid,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            impact_kpi: Some(rows),
            ..Default::default()
        },
        rows,
        license_uuid,
        node_id,
        node_name,
        max_bytes,
    )
}

pub(crate) fn encode_dns_latency_sessions(
    rows: Vec<DnsLatency>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    max_bytes: usize,
) -> Result<Vec<EncodedSession>> {
    encode_optional_family_sessions(
        OptionalFamily::DnsLatency,
        |rows| Session {
            license_key: license_uuid,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            dns_latency: Some(rows),
            ..Default::default()
        },
        rows,
        license_uuid,
        node_id,
        node_name,
        max_bytes,
    )
}

pub(crate) fn encode_cake_tin_sessions(
    rows: Vec<CakeTin>,
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    max_bytes: usize,
) -> Result<Vec<EncodedSession>> {
    encode_optional_family_sessions(
        OptionalFamily::CakeTin,
        |rows| Session {
            license_key: license_uuid,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            cake_tin: Some(rows),
            ..Default::default()
        },
        rows,
        license_uuid,
        node_id,
        node_name,
        max_bytes,
    )
}

/// Errors from encoding one complete device-telemetry snapshot as a dedicated
/// identity-bearing v3 session. An oversized snapshot is never split.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TelemetrySessionError {
    #[error(
        "device_telemetry snapshot is {snapshot_bytes} bytes (session {session_bytes} bytes), exceeding the {max_bytes}-byte v3 session budget; rejecting the snapshot whole"
    )]
    Oversized {
        snapshot_bytes: usize,
        session_bytes: usize,
        max_bytes: usize,
    },
    #[error("failed to serialize device_telemetry v3 session: {0}")]
    SessionSerialize(String),
}

/// Encode one complete telemetry snapshot as a dedicated identity-bearing v3
/// session with only `device_telemetry` populated.
pub(crate) fn encode_device_telemetry_session(
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    snapshot: &[DeviceTelemetry],
) -> Result<EncodedSession, TelemetrySessionError> {
    encode_device_telemetry_session_with_budget(
        license_uuid,
        node_id,
        node_name,
        snapshot,
        MAX_SESSION_BYTES,
    )
}

pub(crate) fn encode_device_telemetry_session_with_budget(
    license_uuid: Uuid,
    node_id: &str,
    node_name: &str,
    snapshot: &[DeviceTelemetry],
    max_bytes: usize,
) -> Result<EncodedSession, TelemetrySessionError> {
    let session = Session {
        license_key: license_uuid,
        node_id: node_id.to_string(),
        node_name: node_name.to_string(),
        device_telemetry: Some(snapshot.to_vec()),
        ..Session::default()
    };
    let raw = serialize_prefixed(&session)
        .map_err(|error| TelemetrySessionError::SessionSerialize(format!("{error:#}")))?;
    if raw.len() > max_bytes {
        let snapshot_bytes = serde_cbor::to_vec(&snapshot)
            .map(|bytes| bytes.len())
            .unwrap_or(0);
        return Err(TelemetrySessionError::Oversized {
            snapshot_bytes,
            session_bytes: raw.len(),
            max_bytes,
        });
    }
    let chunks = super::message_queue::chunk_raw(&raw);
    Ok(EncodedSession {
        encoding: WireEncoding::V3,
        chunks,
        is_telemetry: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lts2_sys::protocol_v3::Session;
    use crate::lts2_sys::protocol_v3::fixture_data;
    use crate::lts2_sys::shared_types::{
        CircuitRtt, FlowCount, OneWayFlow, ShaperThroughput, ShaperUtilization, SiteRtt,
        TwoWayFlow,
    };
    use uuid::Uuid;

    fn identity() -> (Uuid, &'static str, &'static str) {
        (Uuid::nil(), "node", "Node")
    }

    fn flow_message(count: usize) -> IngestSession {
        let (license_key, node_id, node_name) = identity();
        IngestSession {
            license_key,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            flow_count: Some(
                (0..count)
                    .map(|i| FlowCount {
                        timestamp: 1_700_000_000 + i as u64,
                        count: (i as u64).saturating_mul(17),
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn inflate_chunks(chunks: &[Vec<u8>]) -> Vec<u8> {
        let compressed: Vec<u8> = chunks.iter().flatten().copied().collect();
        miniz_oxide::inflate::decompress_to_vec(&compressed).expect("v3 session inflates")
    }

    #[test]
    fn cbor_array_header_accounting_matches_serde_encoding() {
        for count in [0usize, 1, 23, 24, 255, 256, 65535, 65536] {
            let rows: Vec<u64> = (0..count as u64).collect();
            let encoded = serde_cbor::to_vec(&rows).expect("rows encode");
            let expected = cbor_array_header_len(count)
                + rows
                    .iter()
                    .map(|row| serde_cbor::to_vec(row).expect("row encodes").len())
                    .sum::<usize>();
            assert_eq!(encoded.len(), expected, "array header accounting at {count}");
        }
        for len in [0usize, 1, 23, 24, 255, 256, 65535, 65536] {
            let bytes = vec![0xAAu8; len];
            let encoded = serde_cbor::to_vec(&serde_bytes::ByteBuf::from(bytes)).expect("bytes encode");
            assert_eq!(
                encoded.len(),
                cbor_byte_string_header_len(len) + len,
                "byte string header accounting at {len}"
            );
        }
    }

    #[test]
    fn exact_whole_session_boundary_fits_and_one_byte_less_splits() {
        let expected_flow_counts: Vec<(u64, u64)> = (0..5usize)
            .map(|i| (1_700_000_000 + i as u64, (i as u64).saturating_mul(17)))
            .collect();
        let mut probe = flow_message(5);
        let serialized = serialize_prefixed(&session_from_ingest(
            &mut probe,
            Uuid::nil(),
            "node",
            "Node",
            None,
        ))
        .expect("probe encodes");
        let exact = serialized.len();

        let mut message = flow_message(5);
        let sessions = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            exact,
            None,
        )
        .expect("exact boundary fits");
        assert_eq!(sessions.len(), 1, "exact-budget session stays one session");
        let raw = inflate_chunks(&sessions[0].chunks);
        assert_eq!(
            raw.len(),
            exact,
            "whole session fits exactly at the budget"
        );
        assert_eq!(raw.first().copied(), Some(WIRE_VERSION_V3));
        let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("exact session decodes");
        let rows: Vec<(u64, u64)> = decoded
            .flow_count
            .expect("flow_count present")
            .into_iter()
            .map(|row| (row.timestamp, row.count))
            .collect();
        assert_eq!(
            rows, expected_flow_counts,
            "exact-boundary session keeps every flow_count timestamp/count in order"
        );

        let mut message = flow_message(5);
        let sessions = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            exact - 1,
            None,
        )
        .expect("one byte over boundary splits");
        assert!(sessions.len() >= 2, "one byte under the session size splits");
        let mut rows = Vec::new();
        for session in &sessions {
            let raw = inflate_chunks(&session.chunks);
            assert!(raw.len() < exact, "each split session must fit");
            assert_eq!(raw.first().copied(), Some(WIRE_VERSION_V3));
            let decoded: Session =
                serde_cbor::from_slice(&raw[1..]).expect("split session decodes");
            rows.extend(
                decoded
                    .flow_count
                    .unwrap_or_default()
                    .into_iter()
                    .map(|row| (row.timestamp, row.count)),
            );
        }
        assert_eq!(
            rows, expected_flow_counts,
            "split sessions flatten to every flow_count timestamp/count in order"
        );
    }

    #[test]
    fn indivisible_oversized_row_fails_explicitly_before_any_submission() {
        let mut message = IngestSession {
            flow_count: Some(vec![FlowCount {
                timestamp: 1,
                count: 2,
            }]),
            shaped_devices: vec![ShapedDevices {
                tick: 1,
                blob: vec![0xEE; 2048],
            }],
            ..Default::default()
        };
        let error = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            768,
            None,
        )
        .expect_err("indivisible oversized row must error");
        let message = error.to_string();
        assert!(
            message.contains("indivisible") && message.contains("refusing partial submission"),
            "explicit diagnostic required, got: {message}"
        );
    }

    #[test]
    fn exceeding_arena_batch_session_limit_fails_explicitly() {
        let mut message = flow_message(2_000);
        let error = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            768,
            None,
        )
        .expect_err("more than 60 sessions must error");
        let message = error.to_string();
        assert!(
            message.contains("arena batch limit") && message.contains("refusing partial submission"),
            "explicit batch-limit diagnostic required, got: {message}"
        );
    }

    fn fixed_width_flow_message(count: usize) -> IngestSession {
        let (license_key, node_id, node_name) = identity();
        IngestSession {
            license_key,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            flow_count: Some(
                (0..count)
                    .map(|i| FlowCount {
                        timestamp: 1_700_000_000 + i as u64,
                        count: 1_000_000 + i as u64,
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn arena_batch_allows_sixty_data_sessions_and_restores_on_sixty_one() {
        let mut probe = fixed_width_flow_message(1);
        let one_row_budget = serialize_prefixed(&session_from_ingest(
            &mut probe,
            Uuid::nil(),
            "node",
            "Node",
            None,
        ))
        .expect("probe encodes")
        .len();

        let mut message = fixed_width_flow_message(60);
        let sessions = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            one_row_budget,
            None,
        )
        .expect("sixty one-row sessions fit");
        assert_eq!(sessions.len(), 60, "60 fixed-width rows fit 60 sessions");
        assert!(
            sessions
                .iter()
                .all(|session| session.encoding == WireEncoding::V3)
        );
        let mut rows = Vec::new();
        for session in &sessions {
            let raw = inflate_chunks(&session.chunks);
            assert_eq!(raw.first().copied(), Some(WIRE_VERSION_V3));
            let decoded: Session =
                serde_cbor::from_slice(&raw[1..]).expect("session decodes");
            let flow_rows = decoded.flow_count.expect("flow_count present");
            assert_eq!(
                flow_rows.len(),
                1,
                "a one-row budget holds exactly one row per session"
            );
            rows.extend(flow_rows.into_iter().map(|row| (row.timestamp, row.count)));
        }
        let expected: Vec<(u64, u64)> = (0..60usize)
            .map(|i| (1_700_000_000 + i as u64, 1_000_000 + i as u64))
            .collect();
        assert_eq!(rows, expected, "sixty rows stay ordered across sessions");

        let mut message = fixed_width_flow_message(61);
        let before = serde_cbor::to_vec(&message).expect("61-row envelope serializes");
        let error = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            one_row_budget,
            None,
        )
        .expect_err("sixty-one sessions exceed the local limit");
        match error.downcast_ref::<V3BudgetError>() {
            Some(V3BudgetError::ArenaBatchLimit { sessions, limit }) => {
                assert_eq!((*sessions, *limit), (61, 60));
            }
            other => panic!("expected typed arena batch refusal, got {other:?}: {error:#}"),
        }
        assert!(
            error.to_string().contains("60-session arena batch limit"),
            "explicit arena batch diagnostic required, got: {error}"
        );
        let after = serde_cbor::to_vec(&message).expect("restored envelope serializes");
        assert_eq!(
            after, before,
            "61-session refusal restores the unchanged envelope for retry"
        );
    }

    fn restoration_fixture() -> IngestSession {
        let tick = fixture_data::TICK;
        IngestSession {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            shaper_throughput: vec![ShaperThroughput {
                tick,
                bytes_per_second_down: 1_000,
                bytes_per_second_up: 500,
                shaped_bytes_per_second_down: 900,
                shaped_bytes_per_second_up: 450,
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
            }],
            circuit_rtt: vec![CircuitRtt {
                timestamp: tick + 1,
                circuit_hash: 1002,
                median_rtt: 12.75,
            }],
            site_rtt: vec![SiteRtt {
                timestamp: tick + 2,
                site_hash: 2002,
                median_rtt: 24.5,
            }],
            shaped_devices: vec![ShapedDevices {
                tick,
                blob: fixture_data::shaped_devices_blob(),
            }],
            network_tree: vec![NetworkTree {
                tick,
                blob: fixture_data::network_tree_blob(),
            }],
            shaper_utilization: Some(vec![ShaperUtilization {
                tick,
                average_cpu: 12.5,
                peak_cpu: 50.0,
                memory_percent: 33.0,
            }]),
            one_way_flows: Some(vec![OneWayFlow {
                start_time: tick,
                end_time: tick + 5,
                local_ip: "192.0.2.10".parse().expect("valid local IP"),
                remote_ip: "198.51.100.20".parse().expect("valid remote IP"),
                protocol: 17,
                dst_port: 443,
                src_port: 40001,
                bytes: 64,
                circuit_hash: 1001,
            }]),
            two_way_flows: Some(vec![TwoWayFlow {
                start_time: tick,
                end_time: tick + 5,
                local_ip: "192.0.2.10".parse().expect("valid local IP"),
                remote_ip: "198.51.100.20".parse().expect("valid remote IP"),
                protocol: 6,
                dst_port: 443,
                src_port: 40002,
                bytes_down: 100,
                bytes_up: 50,
                retransmit_times_down: vec![1],
                retransmit_times_up: vec![2],
                rtt: [1.0, 2.0],
                circuit_hash: 1001,
                packets_down: Some(3),
                packets_up: Some(4),
            }]),
            allowed_ips: Some(vec!["10.0.0.0/8".to_string()]),
            ignored_ips: Some(vec!["192.168.0.0/16".to_string()]),
            blackboard_json: Some(fixture_data::blackboard_cbor()),
            flow_count: Some(vec![FlowCount {
                timestamp: tick,
                count: 321,
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn inverse_restores_fixture_envelope_with_blobs_policies_and_optionals() {
        let mut message = restoration_fixture();
        let before = serde_cbor::to_vec(&message).expect("fixture envelope serializes");
        let error = encode_v3_sessions_with_budget(
            &mut message,
            fixture_data::license_key(),
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            8,
            None,
        )
        .expect_err("tiny budget must refuse");
        assert!(is_budget_refusal(&error), "expected typed refusal: {error:#}");
        let after = serde_cbor::to_vec(&message).expect("restored envelope serializes");
        assert_eq!(
            after, before,
            "budget refusal must restore every moved field and inline bytes"
        );
        let shaper = message
            .shaper_throughput
            .first()
            .expect("shaper throughput row restored");
        assert_eq!(shaper.tick, fixture_data::TICK);
        assert_eq!(shaper.bytes_per_second_down, 1_000);
        assert_eq!(shaper.bytes_per_second_up, 500);
        assert_eq!(shaper.median_rtt, Some(5.0));
        let circuit = message
            .circuit_rtt
            .first()
            .expect("circuit RTT row restored");
        assert_eq!(
            (circuit.timestamp, circuit.circuit_hash, circuit.median_rtt),
            (fixture_data::TICK + 1, 1002, 12.75)
        );
        let site = message.site_rtt.first().expect("site RTT row restored");
        assert_eq!(
            (site.timestamp, site.site_hash, site.median_rtt),
            (fixture_data::TICK + 2, 2002, 24.5)
        );
        let two_way = message
            .two_way_flows
            .as_ref()
            .expect("two-way flows restored");
        assert_eq!(two_way.len(), 1);
        assert_eq!(two_way[0].circuit_hash, 1001);
        assert_eq!(two_way[0].bytes_down, 100);
        assert_eq!(two_way[0].bytes_up, 50);
    }

    #[test]
    fn restores_envelope_after_split_then_oversized_later_row() {
        let mut message = IngestSession {
            license_key: Uuid::nil(),
            node_id: "node".to_string(),
            node_name: "Node".to_string(),
            allowed_ips: Some(vec!["a".repeat(48), "b".repeat(48), "c".repeat(48)]),
            ignored_ips: Some(vec!["x".repeat(4096)]),
            ..Default::default()
        };
        let before = serde_cbor::to_vec(&message).expect("envelope serializes");
        let row_len = cbor_len(&message.allowed_ips.as_ref().expect("allowed rows")[0])
            .expect("allowed row encodes");
        let base_len = cbor_len(&identity_session(Uuid::nil(), "node", "Node"))
            .expect("identity encodes");
        // One allowed_ips row fits per session, so the first field records
        // splits before the oversized later ignored_ips row fails.
        let max_bytes = base_len + row_len + 1;
        let error = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            max_bytes,
            None,
        )
        .expect_err("oversized later row must refuse");
        match error.downcast_ref::<V3BudgetError>() {
            Some(V3BudgetError::IndivisibleRow {
                field_name,
                row_index,
                ..
            }) => {
                assert_eq!(*field_name, "ignored_ips");
                assert_eq!(*row_index, 0);
            }
            other => panic!("expected indivisible row refusal, got {other:?}: {error:#}"),
        }
        let after = serde_cbor::to_vec(&message).expect("restored envelope serializes");
        assert_eq!(
            after, before,
            "rows from already-planned sessions must be restored on budget refusal"
        );
    }

    #[test]
    fn oversized_inline_board_restores_message() {
        let license_uuid = fixture_data::license_key();
        let mut message = IngestSession {
            license_key: license_uuid,
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            blackboard_json: Some(fixture_data::blackboard_cbor()),
            ..Default::default()
        };
        let before = serde_cbor::to_vec(&message).expect("envelope serializes");
        let base_len = cbor_len(&identity_session(
            license_uuid,
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
        ))
        .expect("identity session encodes");
        let max_bytes = base_len + 1;
        let error = encode_v3_sessions_with_budget(
            &mut message,
            license_uuid,
            fixture_data::NODE_ID,
            fixture_data::NODE_NAME,
            max_bytes,
            None,
        )
        .expect_err("identity-fitting budget with oversized inline board must refuse");
        match error.downcast_ref::<V3BudgetError>() {
            Some(V3BudgetError::IndivisibleRow {
                field_name,
                row_index,
                ..
            }) => {
                assert_eq!(*field_name, "blackboard_json");
                assert_eq!(*row_index, 0);
            }
            other => panic!("expected typed inline board refusal, got {other:?}: {error:#}"),
        }
        let after = serde_cbor::to_vec(&message).expect("restored envelope serializes");
        assert_eq!(
            after, before,
            "oversized inline board refusal must restore the exact envelope"
        );
    }

    #[test]
    fn is_budget_refusal_ignores_plain_anyhow_budget_wording() {
        let error = anyhow::anyhow!(
            "LTS v3 session budget: serialized session (9 bytes) exceeds the 8-byte budget; refusing partial submission"
        );
        assert!(
            !is_budget_refusal(&error),
            "only the typed budget refusal may trigger fallback"
        );
    }

    #[test]
    fn tiny_budget_below_identity_overhead_is_a_budget_refusal() {
        let mut message = flow_message(1);
        let error = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            8,
            None,
        )
        .expect_err("a budget below the identity envelope must refuse");
        assert!(
            error.downcast_ref::<V3BudgetError>().is_some(),
            "identity envelope refusal must be downcastable: {error:#}"
        );
        assert!(
            error.to_string().contains("identity envelope"),
            "explicit identity diagnostic required, got: {error}"
        );
    }

    fn golden_telemetry_snapshot() -> Vec<DeviceTelemetry> {
        vec![DeviceTelemetry {
            device_id: "device-p2b".to_string(),
            role: Some("client".to_string()),
            is_connected: true,
            cpu_percent: Some(12.5),
            rx_signal: Some(-61),
            tx_signal: Some(-64),
            ..DeviceTelemetry::default()
        }]
    }

    #[test]
    fn telemetry_session_golden_is_dedicated_identity_session() {
        let license = Uuid::from_u128(0x1234_5678_1234_5678_1234_5678_1234_5678);
        let snapshot = golden_telemetry_snapshot();
        let session = encode_device_telemetry_session(
            license,
            "node-p2b",
            "P2B Node",
            &snapshot,
        )
        .expect("telemetry session encodes");
        assert_eq!(session.encoding, WireEncoding::V3);
        assert!(session.is_telemetry);
        let raw = inflate_chunks(&session.chunks);
        assert_eq!(raw.first().copied(), Some(WIRE_VERSION_V3));
        let hex: String = raw.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            hex,
            "03b8196b6c6963656e73655f6b65795012345678123456781234567812345678676e6f64655f6964686e6f64652d703262696e6f64655f6e616d6568503242204e6f6465717368617065725f7468726f756768707574806e7368617065645f64657669636573806c6e6574776f726b5f747265658072636972637569745f7468726f7567687075748073636972637569745f72657472616e736d697473806b636972637569745f7274748072636972637569745f63616b655f64726f70738072636972637569745f63616b655f6d61726b73806f736974655f63616b655f64726f7073806f736974655f63616b655f6d61726b738070736974655f72657472616e736d6974738068736974655f727474806f736974655f7468726f75676870757480727368617065725f7574696c697a6174696f6ef66d6f6e655f7761795f666c6f7773f66d74776f5f7761795f666c6f7773f66b616c6c6f7765645f697073f66b69676e6f7265645f697073f66f626c61636b626f6172645f6a736f6ef66a666c6f775f636f756e74f66c6465766963655f636f756e74f6706465766963655f74656c656d6574727981b81b696465766963655f69646a6465766963652d70326264726f6c6566636c69656e74656d6f64656cf66a6d6f64656c5f6e616d65f66676656e646f72f6646d6f6465f6706669726d776172655f76657273696f6ef66c69735f636f6e6e6563746564f56e757074696d655f7365636f6e6473f66c6f75746167655f73636f7265f66b6370755f70657263656e74f94a406e6d656d6f72795f70657263656e74f67374656d70657261747572655f63656c73697573f66f64697374616e63655f6d6574657273f66d6368616e6e656c5f7769647468f66f75706c696e6b5f6361706163697479f671646f776e6c696e6b5f6361706163697479f66b6e6f6973655f666c6f6f72f670776972656c6573735f6c6174656e6379f66972785f7369676e616c383c6974785f7369676e616c383f6d72785f6d6f64756c6174696f6ef66a6c696e6b5f73636f7265f6696c696e6b5f68696e74f66c646973706c61795f6e616d65f6686c61746974756465f6696c6f6e676974756465f6",
            "telemetry session golden bytes (version prefix 0x03 + CBOR Session)"
        );
        let decoded: Session =
            serde_cbor::from_slice(&raw[1..]).expect("telemetry session decodes");
        assert_eq!(decoded.license_key, license);
        assert_eq!(decoded.node_id, "node-p2b");
        assert_eq!(decoded.node_name, "P2B Node");
        assert_eq!(decoded.device_telemetry.as_deref(), Some(snapshot.as_slice()));
        assert!(decoded.shaper_throughput.is_empty());
        assert!(decoded.shaped_devices.is_empty());
        assert!(decoded.network_tree.is_empty());
        assert!(decoded.circuit_throughput.is_empty());
        assert!(decoded.blackboard_json.is_none());
        assert!(decoded.flow_count.is_none());
    }

    #[test]
    fn telemetry_session_fits_a_fleet_size_fixture() {
        let snapshot: Vec<DeviceTelemetry> = (0..4_000)
            .map(|index| DeviceTelemetry {
                device_id: format!("device-{index:06}"),
                role: Some("client".to_string()),
                model: Some("G5".to_string()),
                model_name: Some("Wave".to_string()),
                vendor: Some("Ubiquiti".to_string()),
                mode: Some("ptp".to_string()),
                firmware_version: Some("8.7.11".to_string()),
                is_connected: index % 5 != 0,
                uptime_seconds: Some(86_400),
                outage_score: Some(0.25),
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
                display_name: Some(format!("Endpoint {index}")),
                latitude: Some(38.9315217),
                longitude: Some(-92.3156245),
            })
            .collect();
        let session = encode_device_telemetry_session(
            Uuid::nil(),
            "fleet-node",
            "Fleet Node",
            &snapshot,
        )
        .expect("fleet-size telemetry snapshot fits one v3 session");
        let raw = inflate_chunks(&session.chunks);
        assert!(raw.len() <= MAX_SESSION_BYTES, "inflated session {} bytes", raw.len());
        let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("session decodes");
        assert_eq!(
            decoded.device_telemetry.as_ref().map(Vec::len),
            Some(snapshot.len())
        );
        assert_eq!(decoded.device_telemetry.as_ref().expect("telemetry")[0].device_id, "device-000000");
        assert_eq!(
            decoded.device_telemetry.as_ref().expect("telemetry")[4_000 - 1].device_id,
            "device-003999"
        );
    }

    #[test]
    fn telemetry_session_oversize_and_empty_snapshot_behavior() {
        let license = Uuid::nil();
        let error = encode_device_telemetry_session_with_budget(
            license,
            "node",
            "Node",
            &golden_telemetry_snapshot(),
            16,
        )
        .expect_err("tiny budget rejects the whole snapshot");
        let detail = error.to_string();
        assert!(detail.contains("device_telemetry snapshot"), "{detail}");
        assert!(detail.contains("rejecting the snapshot whole"), "{detail}");

        let empty = encode_device_telemetry_session(license, "node", "Node", &[])
            .expect("empty snapshot encodes as Some([])");
        let raw = inflate_chunks(&empty.chunks);
        let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("empty session decodes");
        assert_eq!(decoded.device_telemetry, Some(Vec::new()));
    }

    fn p3_message() -> IngestSession {
        p3_message_at(1_700_000_000)
    }

    fn p3_message_at(tick: u64) -> IngestSession {
        IngestSession {
            license_key: Uuid::nil(),
            node_id: "node".to_string(),
            node_name: "Node".to_string(),
            shaper_throughput: vec![ShaperThroughput {
                tick,
                bytes_per_second_down: 1_000,
                bytes_per_second_up: 500,
                shaped_bytes_per_second_down: 900,
                shaped_bytes_per_second_up: 450,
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
            }],
            circuit_rtt: vec![CircuitRtt {
                timestamp: tick,
                circuit_hash: 1001,
                median_rtt: 12.5,
            }],
            site_rtt: vec![SiteRtt {
                timestamp: tick,
                site_hash: 2001,
                median_rtt: 24.5,
            }],
            two_way_flows: Some(vec![TwoWayFlow {
                start_time: tick,
                end_time: tick + 10,
                local_ip: "192.0.2.10".parse().expect("valid local IP"),
                remote_ip: "198.51.100.20".parse().expect("valid remote IP"),
                protocol: 6,
                dst_port: 443,
                src_port: 40002,
                bytes_down: 1_500,
                bytes_up: 250,
                retransmit_times_down: vec![1, 2, 3],
                retransmit_times_up: vec![5, 6],
                rtt: [12.0, 15.0],
                circuit_hash: 1001,
                packets_down: Some(12),
                packets_up: Some(3),
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn p3_inline_p95_and_retransmit_counts_attach_only_with_extras() {
        let tick = 1_700_000_000u64;
        let extras = P3RttExtras {
            shaper_p95_ms: vec![(tick, 11.5)],
            circuit_p95_ms: vec![(tick, 1001, 7.25)],
            site_p95_ms: vec![(tick, 2001, 8.75)],
        };
        let mut message = p3_message();
        let session = session_from_ingest(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            Some(&extras),
        );
        assert_eq!(session.shaper_throughput[0].p95_rtt, Some(11.5));
        assert_eq!(session.circuit_rtt[0].p95_rtt, Some(7.25));
        assert_eq!(session.site_rtt[0].p95_rtt, Some(8.75));
        let flow = &session.two_way_flows.as_ref().expect("flows")[0];
        assert_eq!(
            flow.retransmit_count_down,
            Some(3),
            "count is the checked array length"
        );
        assert_eq!(flow.retransmit_count_up, Some(2));
        assert_eq!(flow.retransmit_times_down, vec![1, 2, 3], "arrays preserved");
        assert_eq!(flow.retransmit_times_up, vec![5, 6]);

        // Base-only encoding (budget retry) adds neither P3 family.
        let mut message = p3_message();
        let session = session_from_ingest(&mut message, Uuid::nil(), "node", "Node", None);
        assert_eq!(session.shaper_throughput[0].p95_rtt, None);
        assert_eq!(session.circuit_rtt[0].p95_rtt, None);
        assert_eq!(session.site_rtt[0].p95_rtt, None);
        let flow = &session.two_way_flows.as_ref().expect("flows")[0];
        assert_eq!(flow.retransmit_count_down, None);
        assert_eq!(flow.retransmit_count_up, None);

        // Multi-tick and reversed extras: each row's own tick selects its p95
        // (a positional zip would attach the neighbour's value).
        let later = tick + 60;
        let mut message = p3_message();
        let mut later_message = p3_message_at(later);
        let later_row = later_message
            .shaper_throughput
            .pop()
            .expect("shaper row present");
        message.shaper_throughput.insert(0, later_row);
        let reversed = P3RttExtras {
            shaper_p95_ms: vec![(later, 21.5), (tick, 11.5)],
            ..Default::default()
        };
        let session = session_from_ingest(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            Some(&reversed),
        );
        let p95_by_tick: Vec<(u64, Option<f32>)> = session
            .shaper_throughput
            .iter()
            .map(|row| (row.tick, row.p95_rtt))
            .collect();
        assert_eq!(p95_by_tick, vec![(later, Some(21.5)), (tick, Some(11.5))]);
    }

    #[test]
    fn duplicate_p3_extra_keys_attach_nothing() {
        let tick = 1_700_000_000u64;
        let extras = P3RttExtras {
            shaper_p95_ms: vec![(tick, 11.5), (tick, 12.5)],
            circuit_p95_ms: vec![(tick, 1001, 7.25), (tick, 1001, 9.0)],
            site_p95_ms: Vec::new(),
        };
        let mut message = p3_message();
        let session = session_from_ingest(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            Some(&extras),
        );
        assert_eq!(
            session.shaper_throughput[0].p95_rtt, None,
            "duplicate tick key is ambiguous"
        );
        assert_eq!(
            session.circuit_rtt[0].p95_rtt, None,
            "duplicate (tick, hash) key is ambiguous"
        );
    }

    #[test]
    fn retransmit_count_is_checked_u32_of_array_length() {
        assert_eq!(retransmit_count(0), Some(0), "measured zero");
        assert_eq!(retransmit_count(3), Some(3));
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(retransmit_count(u32::MAX as usize), Some(u32::MAX));
            assert_eq!(retransmit_count(u32::MAX as usize + 1), None);
        }
    }

    fn impact_session(rows: Vec<ImpactKpi>) -> Session {
        Session {
            license_key: Uuid::nil(),
            node_id: "node".to_string(),
            node_name: "Node".to_string(),
            impact_kpi: Some(rows),
            ..Default::default()
        }
    }

    fn impact_rows(count: usize) -> Vec<ImpactKpi> {
        (0..count)
            .map(|index| ImpactKpi {
                timestamp: 1_700_000_000 + index as u64,
                monitored_circuits: index as u32,
                ..Default::default()
            })
            .collect()
    }

    fn impact_session_len(rows: Vec<ImpactKpi>) -> usize {
        serialize_prefixed(&impact_session(rows)).expect("session encodes").len()
    }

    #[test]
    fn optional_family_split_accounting_handles_23_to_24_rows_and_indivisible() {
        for count in [23usize, 24] {
            let rows = impact_rows(count);
            let exact = impact_session_len(rows.clone());
            let sessions = encode_optional_family_sessions(
                OptionalFamily::ImpactKpi,
                impact_session,
                rows.clone(),
                Uuid::nil(),
                "node",
                "Node",
                exact,
            )
            .expect("exact budget fits one session");
            assert_eq!(sessions.len(), 1, "{count} rows at the exact budget");
            assert!(!sessions[0].is_telemetry);
            let raw = inflate_chunks(&sessions[0].chunks);
            assert_eq!(raw.len(), exact);
            let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("session decodes");
            assert_eq!(decoded.impact_kpi.as_ref().map(Vec::len), Some(count));

            let sessions = encode_optional_family_sessions(
                OptionalFamily::ImpactKpi,
                impact_session,
                rows,
                Uuid::nil(),
                "node",
                "Node",
                exact - 1,
            )
            .expect("one byte less splits");
            assert!(
                sessions.len() >= 2,
                "{count} rows one byte under the session size must split"
            );
            let mut reconstructed = Vec::new();
            for session in &sessions {
                assert!(!session.is_telemetry);
                let raw = inflate_chunks(&session.chunks);
                assert!(raw.len() < exact);
                let decoded: Session =
                    serde_cbor::from_slice(&raw[1..]).expect("split session decodes");
                reconstructed.extend(
                    decoded
                        .impact_kpi
                        .expect("family present")
                        .into_iter()
                        .map(|row| row.timestamp),
                );
            }
            assert_eq!(
                reconstructed,
                (0..count)
                    .map(|index| 1_700_000_000 + index as u64)
                    .collect::<Vec<_>>(),
                "split sessions preserve row order"
            );
        }

        let one_row_len = impact_session_len(impact_rows(1));
        let sessions = encode_optional_family_sessions(
            OptionalFamily::ImpactKpi,
            impact_session,
            impact_rows(1),
            Uuid::nil(),
            "node",
            "Node",
            one_row_len,
        )
        .expect("probe budget must fit the one-row session");
        assert_eq!(sessions.len(), 1);
        let error = encode_optional_family_sessions(
            OptionalFamily::ImpactKpi,
            impact_session,
            impact_rows(1),
            Uuid::nil(),
            "node",
            "Node",
            one_row_len - 1,
        )
        .expect_err("a row below the indivisible floor refuses the family");
        assert!(is_budget_refusal(&error), "typed refusal: {error:#}");
    }

    fn flow_heavy_message() -> IngestSession {
        let tick = 1_700_000_000u64;
        IngestSession {
            license_key: Uuid::nil(),
            node_id: "node".to_string(),
            node_name: "Node".to_string(),
            two_way_flows: Some(vec![TwoWayFlow {
                start_time: tick,
                end_time: tick + 10,
                local_ip: "192.0.2.10".parse().expect("valid local IP"),
                remote_ip: "198.51.100.20".parse().expect("valid remote IP"),
                protocol: 6,
                dst_port: 443,
                src_port: 40002,
                bytes_down: 1_500,
                bytes_up: 250,
                // A large array makes the base-only row fit the budget while
                // the added P3 count keys push the enriched row over it.
                retransmit_times_down: vec![0i64; 200],
                retransmit_times_up: vec![0i64; 10],
                rtt: [12.0, 15.0],
                circuit_hash: 1001,
                packets_down: Some(12),
                packets_up: Some(3),
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn enriched_budget_refusal_restores_and_base_only_retry_fits() {
        let mut message = flow_heavy_message();
        let mut probe = flow_heavy_message();
        let base_exact = serialize_prefixed(&session_from_ingest(
            &mut probe,
            Uuid::nil(),
            "node",
            "Node",
            None,
        ))
        .expect("base probe encodes")
        .len();
        let before = serde_cbor::to_vec(&message).expect("message encodes");
        let error = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            base_exact,
            Some(&P3RttExtras::default()),
        )
        .expect_err("enriched row exceeds the exact base-only budget");
        assert!(is_budget_refusal(&error), "typed refusal: {error:#}");
        assert_eq!(
            serde_cbor::to_vec(&message).expect("restored message encodes"),
            before,
            "refusal restores the envelope unchanged"
        );
        let sessions = encode_v3_sessions_with_budget(
            &mut message,
            Uuid::nil(),
            "node",
            "Node",
            base_exact,
            None,
        )
        .expect("base-only retry fits the same budget");
        assert_eq!(sessions.len(), 1);
        let raw = inflate_chunks(&sessions[0].chunks);
        assert_eq!(raw.len(), base_exact);
        let decoded: Session = serde_cbor::from_slice(&raw[1..]).expect("base session decodes");
        let flow = &decoded.two_way_flows.as_ref().expect("flow")[0];
        assert_eq!(flow.retransmit_times_down.len(), 200, "arrays preserved");
        assert_eq!(
            flow.retransmit_count_down, None,
            "base-only retry carries no P3 counts"
        );
    }
}
