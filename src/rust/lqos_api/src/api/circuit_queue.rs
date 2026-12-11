//! `/circuit/{circuit_id}/queue`: the daemon's cached bridge queue sample for
//! one circuit.
//!
//! This is the REST home for the per-circuit qdisc gauges and per-tin counters
//! the circuit page reads over the web UI's socket. The source is the daemon's
//! in-process bridge-analytics cache (`BusRequest::GetRawQueueData`), so the
//! endpoint reports exactly what the bridge last collected: no poll of its own,
//! no second sampler, and no synthesized zero for a value the bridge did not
//! measure.

use axum::{Json, extract::Path, http::StatusCode};
use lqos_bus::{
    BusRequest, BusResponse, LibreqosBusClient, QueueSampleDirection, QueueSampleSnapshot,
    QueueStoreTransit,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// One circuit's queue sample, as `/circuit/{circuit_id}/queue` reports it.
///
/// `available: false` means the bus answered `RawQueueData(None)`: no bridge
/// sample is cached for this circuit, or the circuit is unknown to the bridge.
/// The bus cannot tell those two apart, so neither does this endpoint; every
/// sample field is `null` and both directions are `null`. The endpoint never
/// zero-fills an unavailable sample, and never answers `404` for one.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq)]
pub struct CircuitQueueResponse {
    /// The circuit ID the sample was requested for.
    pub circuit_id: String,
    /// Whether a bridge queue sample exists for this circuit.
    pub available: bool,
    /// Wall-clock time the bridge collector took the sample, in Unix ms.
    pub sampled_at_unix_ms: Option<u64>,
    /// Wall-clock time the daemon answered the request, in Unix ms.
    pub now_unix_ms: Option<u64>,
    /// Age of the sample at `now_unix_ms`, in ms. `null` when it could not be
    /// measured, or when the clock stepped backwards inside the window.
    pub sample_age_ms: Option<u64>,
    /// Age of the collector's cache entry, in ms. `null` when it could not be
    /// measured, or on a backward clock step.
    pub cache_age_ms: Option<u64>,
    /// The collector's monotonic fold-to-fold interval, in ms. This is the
    /// sample's own window, not the client's poll interval.
    pub elapsed_ms: Option<u64>,
    /// The collector's sample cadence, in ms.
    pub cadence_ms: Option<u64>,
    /// Whether the sample is older than the collector's staleness bound.
    pub stale: Option<bool>,
    /// Whether the sample's window was discarded because the clock stepped.
    pub clock_step: Option<bool>,
    /// Whether the sample's window was discarded as invalid.
    pub invalid_window: Option<bool>,
    /// Whether the direction counters restarted inside the window.
    pub counter_reset: Option<bool>,
    /// Whether this queue wire reports drops and marks per direction rather
    /// than per tin. This flag covers drops/marks attribution only: per-tin
    /// `sent_bytes`, `backlog_bytes` and `sojourn_p99_ns` remain valid when
    /// the direction reports `tins_available`.
    pub per_direction: Option<bool>,
    /// Download-direction sample, or `null` when no sample exists.
    pub download: Option<CircuitQueueDirection>,
    /// Upload-direction sample, or `null` when no sample exists.
    pub upload: Option<CircuitQueueDirection>,
    /// ACM Phase-0 detector view, or `null` when the detector is off / no
    /// sample. Visibility only; never an action input.
    #[serde(default)]
    pub acm: Option<CircuitAcm>,
}

/// ACM Phase-0 classification (mirrors the bridge).
#[derive(Serialize, Deserialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CircuitAcmClass {
    #[default]
    Unclassified,
    Local,
    Shared,
    Ambiguous,
    AppLimited,
    OwnQueue,
}

/// ACM Phase-0 per-direction values.
#[derive(Serialize, Deserialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct CircuitAcmDirection {
    pub samples: u32,
    pub flows: u32,
    pub inflated_flows: u32,
    pub base_rtt_us: u32,
    pub p50_rtt_us: u32,
    pub p90_rtt_us: u32,
    pub fastest_flow_p50_us: u32,
    pub slowest_flow_p50_us: u32,
    pub fastest_flow_bps: u64,
    pub slowest_flow_bps: u64,
    pub local_sojourn_p99_us: u32,
    pub delivered_bytes: u64,
    pub offered_bytes: u64,
    pub delivered_bps: u64,
    pub offered_bps: u64,
    pub retransmits: u64,
    pub cake_active_flows: u64,
    pub flow_buckets: u64,
    pub way_directs: u64,
    pub way_hits: u64,
    pub way_misses: u64,
    pub way_collisions: u64,
    pub leaf_memory_bytes: u64,
}

/// ACM v2 virtual-lane controller state (mirrors the bridge).
#[derive(Serialize, Deserialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CircuitAcmVirtualLaneState {
    #[default]
    Entry,
    Drain,
    Hold,
    Probe,
    BlindHold,
    Dissolving,
}

/// ACM v2 live virtual-lane performance snapshot for a circuit.
#[derive(Serialize, Deserialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct CircuitAcmVirtualLane {
    pub lane_epoch: u64,
    #[serde(default)]
    pub state: CircuitAcmVirtualLaneState,
    pub lane_rate_bps: u64,
    pub plan_rate_bps: u64,
    pub achieved_bps: u64,
    pub base_rtt_us: u32,
    pub delta_rtt_us: u32,
    pub member_flows: u16,
    pub member_ipv6_hosts: u16,
    pub queued_pkts: u32,
    pub aqm_marks: u64,
    pub aqm_drops: u64,
    pub overflow_drops: u64,
    pub deq_bytes: u64,
    pub drain_pulses: u32,
    pub probe_steps: u32,
}

/// The circuit's ACM Phase-0 / v2 detector row (both directions).
#[derive(Serialize, Deserialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct CircuitAcm {
    pub class: CircuitAcmClass,
    pub confidence: u8,
    pub download: CircuitAcmDirection,
    pub upload: CircuitAcmDirection,
    #[serde(default)]
    pub virtual_lane: Option<CircuitAcmVirtualLane>,
}

impl From<lqos_bus::AcmClass> for CircuitAcmClass {
    fn from(value: lqos_bus::AcmClass) -> Self {
        use lqos_bus::AcmClass as From;
        match value {
            From::Local => Self::Local,
            From::Shared => Self::Shared,
            From::Ambiguous => Self::Ambiguous,
            From::AppLimited => Self::AppLimited,
            From::OwnQueue => Self::OwnQueue,
            From::Unclassified => Self::Unclassified,
        }
    }
}

impl From<lqos_bus::AcmDirectionSample> for CircuitAcmDirection {
    fn from(value: lqos_bus::AcmDirectionSample) -> Self {
        Self {
            samples: value.samples,
            flows: value.flows,
            inflated_flows: value.inflated_flows,
            base_rtt_us: value.base_rtt_us,
            p50_rtt_us: value.p50_rtt_us,
            p90_rtt_us: value.p90_rtt_us,
            fastest_flow_p50_us: value.fastest_flow_p50_us,
            slowest_flow_p50_us: value.slowest_flow_p50_us,
            fastest_flow_bps: value.fastest_flow_bps,
            slowest_flow_bps: value.slowest_flow_bps,
            local_sojourn_p99_us: value.local_sojourn_p99_us,
            delivered_bytes: value.delivered_bytes,
            offered_bytes: value.offered_bytes,
            delivered_bps: value.delivered_bps,
            offered_bps: value.offered_bps,
            retransmits: value.retransmits,
            cake_active_flows: value.cake_active_flows,
            flow_buckets: value.flow_buckets,
            way_directs: value.way_directs,
            way_hits: value.way_hits,
            way_misses: value.way_misses,
            way_collisions: value.way_collisions,
            leaf_memory_bytes: value.leaf_memory_bytes,
        }
    }
}

impl From<lqos_bus::AcmVirtualLaneState> for CircuitAcmVirtualLaneState {
    fn from(value: lqos_bus::AcmVirtualLaneState) -> Self {
        use lqos_bus::AcmVirtualLaneState as From;
        match value {
            From::Entry => Self::Entry,
            From::Drain => Self::Drain,
            From::Hold => Self::Hold,
            From::Probe => Self::Probe,
            From::BlindHold => Self::BlindHold,
            From::Dissolving => Self::Dissolving,
        }
    }
}

impl From<lqos_bus::AcmVirtualLaneSample> for CircuitAcmVirtualLane {
    fn from(value: lqos_bus::AcmVirtualLaneSample) -> Self {
        Self {
            lane_epoch: value.lane_epoch,
            state: value.state.into(),
            lane_rate_bps: value.lane_rate_bps,
            plan_rate_bps: value.plan_rate_bps,
            achieved_bps: value.achieved_bps,
            base_rtt_us: value.base_rtt_us,
            delta_rtt_us: value.delta_rtt_us,
            member_flows: value.member_flows,
            member_ipv6_hosts: value.member_ipv6_hosts,
            queued_pkts: value.queued_pkts,
            aqm_marks: value.aqm_marks,
            aqm_drops: value.aqm_drops,
            overflow_drops: value.overflow_drops,
            deq_bytes: value.deq_bytes,
            drain_pulses: value.drain_pulses,
            probe_steps: value.probe_steps,
        }
    }
}

impl From<lqos_bus::AcmCircuitSample> for CircuitAcm {
    fn from(value: lqos_bus::AcmCircuitSample) -> Self {
        Self {
            class: value.class.into(),
            confidence: value.confidence,
            download: value.download.into(),
            upload: value.upload.into(),
            virtual_lane: value.virtual_lane.map(CircuitAcmVirtualLane::from),
        }
    }
}

/// One direction of a circuit's queue sample.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq)]
pub struct CircuitQueueDirection {
    /// Queue kind for this direction (for example `cake` or `fq_codel`).
    pub kind: String,
    /// Whether the per-tin rows are usable for this direction.
    pub tins_available: bool,
    /// Whether the cumulative counters are usable. When `false`,
    /// `sent_bytes`, `drop_pkts` and `aqm_marks` are `null`: a non-CAKE or
    /// unavailable direction is never presented as a zero rate.
    pub counters_available: bool,
    /// Cumulative bytes sent, or `null` when `counters_available` is `false`.
    pub sent_bytes: Option<u64>,
    /// Cumulative packets dropped, or `null` when `counters_available` is
    /// `false`.
    pub drop_pkts: Option<u64>,
    /// Cumulative AQM/ECN marks, or `null` when `counters_available` is
    /// `false`.
    pub aqm_marks: Option<u64>,
    /// Current backlog in bytes (a gauge, not a rate).
    pub backlog_bytes: u64,
    /// Current queue depth in packets (a gauge).
    pub queue_depth_pkts: u64,
    /// Current qdisc memory use in bytes (a gauge).
    pub memory_used: u64,
    /// One row per CAKE tin; empty when `tins_available` is `false`.
    pub tins: Vec<CircuitQueueTin>,
}

/// One CAKE tin's counters and gauges.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq)]
pub struct CircuitQueueTin {
    /// Cumulative bytes sent through this tin.
    pub sent_bytes: u64,
    /// Current backlog in bytes for this tin.
    pub backlog_bytes: u64,
    /// Current 99th-percentile sojourn time for this tin, in nanoseconds.
    pub sojourn_p99_ns: u64,
}

impl From<QueueSampleDirection> for CircuitQueueDirection {
    fn from(value: QueueSampleDirection) -> Self {
        let counters = value.counters_available;
        let tins_available = value.tins_available;
        Self {
            kind: value.kind,
            tins_available,
            counters_available: counters,
            // The availability flag is authoritative: a direction the bridge
            // marked unavailable keeps its counters `null` even if the wire
            // carried a stale number.
            sent_bytes: counters.then_some(value.sent_bytes).flatten(),
            drop_pkts: counters.then_some(value.drop_pkts).flatten(),
            aqm_marks: counters.then_some(value.aqm_marks).flatten(),
            backlog_bytes: value.backlog_bytes,
            queue_depth_pkts: value.queue_depth_pkts,
            memory_used: value.memory_used,
            // Likewise for the tin rows: a direction the bridge marked
            // tin-less never exposes rows, even if the wire carried them.
            tins: if tins_available {
                value
                    .tins
                    .into_iter()
                    .map(|tin| CircuitQueueTin {
                        sent_bytes: tin.sent_bytes,
                        backlog_bytes: tin.backlog_bytes,
                        sojourn_p99_ns: tin.sojourn_p99_ns,
                    })
                    .collect()
            } else {
                Vec::new()
            },
        }
    }
}

impl CircuitQueueResponse {
    /// Maps one daemon cache entry to the payload.
    ///
    /// `store` is the bus answer: `None` is "no sample cached for this
    /// circuit", and a store whose `snapshot` is `None` is "this queue wire
    /// has no bridge sample" (kernel or observe path). Both are the honest
    /// `available: false`; neither is an error.
    pub fn from_bus(circuit_id: String, store: Option<QueueStoreTransit>) -> Self {
        let Some(QueueStoreTransit {
            snapshot,
            per_direction,
            acm,
            ..
        }) = store
        else {
            return Self::unavailable(circuit_id);
        };
        let Some(QueueSampleSnapshot {
            sampled_at_unix_ms,
            now_unix_ms,
            sample_age_ms,
            cache_age_ms,
            clock_step,
            invalid_window,
            elapsed_ms,
            cadence_ms,
            stale,
            counter_reset,
            download,
            upload,
            ..
        }) = snapshot
        else {
            return Self::unavailable(circuit_id);
        };

        Self {
            circuit_id,
            available: true,
            sampled_at_unix_ms: Some(sampled_at_unix_ms),
            now_unix_ms: Some(now_unix_ms),
            sample_age_ms,
            cache_age_ms,
            elapsed_ms,
            cadence_ms: Some(cadence_ms),
            stale: Some(stale),
            clock_step: Some(clock_step),
            invalid_window: Some(invalid_window),
            counter_reset: Some(counter_reset),
            per_direction: Some(per_direction),
            download: Some(download.into()),
            upload: Some(upload.into()),
            acm: acm.map(CircuitAcm::from),
        }
    }

    /// The honest "no sample" payload: every sample field `null`.
    fn unavailable(circuit_id: String) -> Self {
        Self {
            circuit_id,
            available: false,
            sampled_at_unix_ms: None,
            now_unix_ms: None,
            sample_age_ms: None,
            cache_age_ms: None,
            elapsed_ms: None,
            cadence_ms: None,
            stale: None,
            clock_step: None,
            invalid_window: None,
            counter_reset: None,
            per_direction: None,
            download: None,
            upload: None,
            acm: None,
        }
    }
}

async fn fetch_circuit_queue(
    circuit_id: &str,
) -> Result<CircuitQueueResponse, (StatusCode, String)> {
    let mut client = LibreqosBusClient::new().await.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to connect to bus. Is LibreQoS Running?".to_string(),
        )
    })?;

    let responses = client
        .request(vec![BusRequest::GetRawQueueData(circuit_id.to_string())])
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to communicate with bus: {}", e),
            )
        })?;

    for response in responses {
        if let BusResponse::RawQueueData(store) = response {
            return Ok(CircuitQueueResponse::from_bus(
                circuit_id.to_string(),
                store.map(|store| *store),
            ));
        }
    }

    Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Unexpected response from bus.".to_string(),
    ))
}

/// Return the daemon's cached bridge queue sample for one circuit.
///
/// This is a read of the daemon's cache, not a poll: the sample's own age is
/// carried in the payload so a client can decide whether it is fresh enough.
#[utoipa::path(
    get,
    path = "/circuit/{circuit_id}/queue",
    summary = "Cached queue sample for a circuit",
    description = "Return the daemon's cached bridge queue sample for one circuit: per-direction backlog, queue depth, memory, counters and per-tin sojourn p99. A circuit with no cached sample answers 200 with available=false and null directions; the endpoint does not manufacture a 404.",
    responses(
        (status = 200, description = "The cached queue sample, or an explicit unavailable payload when the bridge has no sample for this circuit.", body = CircuitQueueResponse),
        (status = 401, description = "Return 401 Unauthorized if the x-bearer API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error if the lqosd bus is not available or answers with an unexpected payload.", body = String),
    ),
    tag = "Monitoring",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("circuit_id" = String, Path, description = "Circuit ID to query.", example = "circuit123"),
    ),
)]
pub async fn get_circuit_queue(
    Path(circuit_id): Path<String>,
) -> Result<(StatusCode, Json<CircuitQueueResponse>), (StatusCode, String)> {
    let queue = fetch_circuit_queue(&circuit_id).await?;
    Ok((StatusCode::OK, Json(queue)))
}
