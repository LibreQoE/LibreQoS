// SPDX-FileCopyrightText: 2025 LibreQoE support@libreqos.io
// SPDX-License-Identifier: AGPL-3.0-or-later WITH LicenseRef-LibreQoS-Exception

use allocative::Allocative;
use serde::{Deserialize, Serialize};

/// Type used for *displaying* the queue store data. It deliberately
/// doesn't include data that we aren't going to display in a GUI.
#[allow(missing_docs)]
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, Allocative)]
pub struct QueueStoreTransit {
    pub history: Vec<(CakeDiffTransit, CakeDiffTransit)>,
    pub history_head: usize,
    //pub prev_download: Option<CakeTransit>,
    //pub prev_upload: Option<CakeTransit>,
    pub current_download: CakeTransit,
    pub current_upload: CakeTransit,
    /// Queue kind for downlink (e.g., "cake" or "fq_codel")
    pub kind_down: String,
    /// Queue kind for uplink (e.g., "cake" or "fq_codel")
    pub kind_up: String,
    /// Bridge mode (K2 slice 2 §7 / rev 729a): the bridge wire carries drops
    /// and marks per DIRECTION, not per tin. When true the marks/drops graphs
    /// render one down + one up aggregate series from
    /// [`CakeDiffTransit::drops`] / [`CakeDiffTransit::marks`] with the
    /// honest "per-direction" label, instead of the per-tin fields. Kernel
    /// payloads leave this false (per-tin data available).
    #[serde(default)]
    pub per_direction: bool,
    /// `.115` (`docs/74t115_design.md`): the bridge-analytics sample this
    /// response represents. `None` = no bridge sample (kernel/observe/old
    /// bridge/unavailable): clients must render unavailable, never synthesize.
    #[serde(default)]
    pub snapshot: Option<QueueSampleSnapshot>,
    /// `.115`: entries in `history` (0 on the snapshot path).
    #[serde(default)]
    pub history_len: usize,
    /// `.115`: no watch lease on the snapshot path (deferred v2 adapter).
    #[serde(default)]
    pub watch_expires_at_unix_ms: Option<u64>,
    /// ACM Phase-0 detector view for this circuit. `None` = the detector is
    /// off, the bridge did not attach a row, or the circuit has no telemetry.
    /// Visibility only; never an action input on this surface.
    #[serde(default)]
    pub acm: Option<AcmCircuitSample>,
}

/// ACM Phase-0 classification, mirrored from the bridge. `Unclassified` is
/// the honest low-coverage case (no/too few TCP RTT samples).
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Allocative)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum AcmClass {
    #[default]
    Unclassified,
    Local,
    Shared,
    Ambiguous,
    AppLimited,
    OwnQueue,
}

/// ACM Phase-0 per-direction detector values (µs RTT/sojourn, bps/bytes).
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Allocative)]
#[allow(missing_docs)]
pub struct AcmDirectionSample {
    /// Per-direction detector class. Additive: an old bridge omits it and the
    /// default `Unclassified` is the fail-safe.
    #[serde(default)]
    pub class: AcmClass,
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

/// Traffic direction for an ACM v2 virtual lane or shared-node signal.
#[derive(
    Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default,
    Allocative,
)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum AcmDirection {
    #[default]
    Download,
    Upload,
}

/// ACM v2 virtual-lane rate-controller state, mirrored from the bridge.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Allocative)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum AcmVirtualLaneState {
    #[default]
    Entry,
    Drain,
    Hold,
    Probe,
    BlindHold,
    Dissolving,
}

/// ACM v2 per-circuit live virtual-lane snapshot (`None` when idle or off).
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Allocative)]
#[allow(missing_docs)]
pub struct AcmVirtualLaneSample {
    #[serde(default)]
    pub direction: AcmDirection,
    pub lane_epoch: u64,
    #[serde(default)]
    pub state: AcmVirtualLaneState,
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
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Allocative)]
#[allow(missing_docs)]
pub struct AcmCircuitSample {
    pub class: AcmClass,
    pub confidence: u8,
    pub download: AcmDirectionSample,
    pub upload: AcmDirectionSample,
    #[serde(default)]
    pub virtual_lane: Option<AcmVirtualLaneSample>,
    #[serde(default)]
    pub virtual_lane_upload: Option<AcmVirtualLaneSample>,
}

/// `.115`: one bridge collector sample of a circuit's qdisc state.
///
/// Cumulative counters vs point-in-time gauges are explicit; availability is
/// explicit (`counters_available`/`tins_available`) so a non-CAKE direction is
/// never presented as a zero rate. `sample_age_ms`/`cache_age_ms` are checked
/// (None on a backward clock step); `elapsed_ms` is the actor's MONOTONIC
/// fold-to-fold interval, not the client's poll window.
#[allow(missing_docs)]
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, Allocative)]
pub struct QueueSampleSnapshot {
    pub sampled_at_unix_ms: u64,
    pub now_unix_ms: u64,
    pub sample_age_ms: Option<u64>,
    pub cache_age_ms: Option<u64>,
    pub clock_step: bool,
    pub invalid_window: bool,
    pub elapsed_ms: Option<u64>,
    pub cadence_ms: u64,
    pub stale_after_ms: u64,
    pub sample_epoch_unix_ms: u64,
    pub sample_seq: u64,
    pub actor_gap: bool,
    pub stale: bool,
    pub counter_reset: bool,
    pub download: QueueSampleDirection,
    pub upload: QueueSampleDirection,
}

/// `.115`: one direction's sample. `sent_bytes`/`drop_pkts`/`aqm_marks` are
/// cumulative and `None` when `counters_available=false` (non-CAKE/unavailable);
/// `backlog_bytes`/`queue_depth_pkts`/`memory_used` are gauges.
/// CAKE diffserv mode carried on the bus queue sample. Additive enum; old
/// daemons omit it (`Unknown`) and use the legacy positional tin rows.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Allocative)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum QueueDiffservMode {
    #[default]
    Unknown,
    Diffserv4,
    Diffserv8,
}

#[allow(missing_docs)]
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, Allocative)]
pub struct QueueSampleDirection {
    pub kind: String,
    pub tins_available: bool,
    pub counters_available: bool,
    #[serde(default)]
    pub diffserv_mode: QueueDiffservMode,
    #[serde(default)]
    pub tin_count: u8,
    #[serde(default)]
    pub sojourn_window_ms: u64,
    /// Whether each tin row carries per-tin drops/marks (new bridge wire).
    /// When false the rows are legacy and drops/marks stay direction-level.
    #[serde(default)]
    pub per_tin_counters: bool,
    pub sent_bytes: Option<u64>,
    pub drop_pkts: Option<u64>,
    pub aqm_marks: Option<u64>,
    pub backlog_bytes: u64,
    pub queue_depth_pkts: u64,
    pub memory_used: u64,
    pub tins: Vec<QueueSampleTin>,
}

/// `.115`: one CAKE tin's cumulative sent bytes + gauges (only present when
/// `tins_available`).
#[allow(missing_docs)]
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, Allocative)]
pub struct QueueSampleTin {
    #[serde(default)]
    pub tin: u8,
    pub sent_bytes: u64,
    pub backlog_bytes: u64,
    /// Representative estimate in ns when the bridge supplied a window; the
    /// legacy upper-edge value for old bridges.
    pub sojourn_p99_ns: u64,
    /// Window sample count; `None` on a legacy bridge without the capability.
    #[serde(default)]
    pub sojourn_samples: Option<u64>,
    /// Per-tin cumulative drops; `None` on a legacy bridge.
    #[serde(default)]
    pub drop_pkts: Option<u64>,
    /// Per-tin cumulative AQM/ECN marks; `None` on a legacy bridge.
    #[serde(default)]
    pub aqm_marks: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, Allocative)]
#[allow(missing_docs)]
pub struct CakeDiffTransit {
    pub bytes: u64,
    pub packets: u64,
    pub qlen: u64,
    pub tins: Vec<CakeDiffTinTransit>,
    /// Bridge mode: direction-aggregate drop count for this interval (the
    /// bridge wire has no per-tin drops). Kernel payloads leave it 0.
    #[serde(default)]
    pub drops: u64,
    /// Bridge mode: direction-aggregate ECN/aqm mark count for this interval.
    #[serde(default)]
    pub marks: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, Allocative)]
#[allow(missing_docs)]
pub struct CakeDiffTinTransit {
    pub sent_bytes: u64,
    pub backlog_bytes: u64,
    pub drops: u64,
    pub marks: u64,
    pub base_delay_us: u64,
    pub sent_packets: Option<u64>,
    pub peak_delay_us: Option<u64>,
    pub avg_delay_us: Option<u64>,
    pub way_indirect_hits: Option<u64>,
    pub way_misses: Option<u64>,
    pub way_collisions: Option<u64>,
    pub sparse_flows: Option<u64>,
    pub bulk_flows: Option<u64>,
    pub unresponsive_flows: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, Allocative)]
#[allow(missing_docs)]
pub struct CakeTransit {
    //pub handle: TcHandle,
    //pub parent: TcHandle,
    //pub bytes: u64,
    //pub packets: u64,
    //pub overlimits: u64,
    //pub requeues: u64,
    //pub backlog: u64,
    //pub qlen: u64,
    pub memory_used: u64,
    //pub memory_limit: u64,
    //pub capacity_estimate: u64,
    //pub min_network_size: u64,
    //pub max_network_size: u64,
    //pub min_adj_size: u64,
    //pub max_adj_size: u64,
    //pub avg_hdr_offset: u64,
    //pub tins: Vec<CakeTinTransit>,
    //pub drops: u64,
}

/*
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[allow(missing_docs)]
pub struct CakeOptionsTransit {
    pub rtt: u64,
    pub bandwidth: u8,
    pub diffserv: u8,
    pub flowmode: u8,
    pub ack_filter: u8,
    pub nat: bool,
    pub wash: bool,
    pub ingress: bool,
    pub split_gso: bool,
    pub raw: bool,
    pub overhead: u16,
    pub fwmark: TcHandle,
}


// Commented out data is collected but not used
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[allow(missing_docs)]
pub struct CakeTinTransit {
    //pub threshold_rate: u64,
    //pub sent_bytes: u64,
    //pub backlog_bytes: u64,
    //pub target_us: u64,
    //pub interval_us: u64,
    //pub peak_delay_us: u64,
    //pub avg_delay_us: u64,
    //pub base_delay_us: u64,
    //pub sent_packets: u64,
    //pub way_indirect_hits: u64,
    //pub way_misses: u64,
    //pub way_collisions: u64,
    //pub drops: u64,
    //pub ecn_marks: u64,
    //pub ack_drops: u64,
    //pub sparse_flows: u64,
    //pub bulk_flows: u64,
    //pub unresponsive_flows: u64,
    //pub max_pkt_len: u64,
    //pub flow_quantum: u64,
}
*/

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize)]
    struct LegacyCakeDiffTinTransit {
        sent_bytes: u64,
        backlog_bytes: u32,
        drops: u32,
        marks: u32,
        base_delay_us: u32,
    }

    #[test]
    fn cake_diff_tin_transit_accepts_legacy_payloads() {
        let legacy = LegacyCakeDiffTinTransit {
            sent_bytes: 100,
            backlog_bytes: 10,
            drops: 2,
            marks: 3,
            base_delay_us: 42,
        };
        let bytes = serde_cbor::to_vec(&legacy).expect("legacy tin should serialize");
        let decoded: CakeDiffTinTransit =
            serde_cbor::from_slice(&bytes).expect("legacy tin should deserialize");

        assert_eq!(decoded.sent_bytes, 100);
        assert_eq!(decoded.backlog_bytes, 10);
        assert_eq!(decoded.drops, 2);
        assert_eq!(decoded.marks, 3);
        assert_eq!(decoded.base_delay_us, 42);
        assert_eq!(decoded.sent_packets, None);
        assert_eq!(decoded.peak_delay_us, None);
        assert_eq!(decoded.avg_delay_us, None);
        assert_eq!(decoded.way_indirect_hits, None);
        assert_eq!(decoded.way_misses, None);
        assert_eq!(decoded.way_collisions, None);
        assert_eq!(decoded.sparse_flows, None);
        assert_eq!(decoded.bulk_flows, None);
        assert_eq!(decoded.unresponsive_flows, None);
    }

    #[test]
    fn cake_diff_tin_transit_round_trips_extended_payloads() {
        let tin = CakeDiffTinTransit {
            sent_bytes: 100,
            backlog_bytes: 10,
            drops: 2,
            marks: 3,
            base_delay_us: 42,
            sent_packets: Some(5_000_000_000),
            peak_delay_us: Some(101),
            avg_delay_us: Some(51),
            way_indirect_hits: Some(70_000),
            way_misses: Some(80_000),
            way_collisions: Some(90_000),
            sparse_flows: Some(11),
            bulk_flows: Some(12),
            unresponsive_flows: Some(13),
        };

        let bytes = serde_cbor::to_vec(&tin).expect("extended tin should serialize");
        let decoded: CakeDiffTinTransit =
            serde_cbor::from_slice(&bytes).expect("extended tin should deserialize");

        assert_eq!(decoded, tin);
    }

    /// ACM U3a-2: the per-direction class is additive on the bus wire. A new
    /// producer round-trips it; a legacy frame omits it and decodes to the
    /// fail-safe `Unclassified`.
    #[test]
    fn acm_direction_class_round_trips_and_legacy_frames_default() {
        let direction = AcmDirectionSample {
            class: AcmClass::Shared,
            samples: 7,
            ..Default::default()
        };
        let bytes = serde_cbor::to_vec(&direction).expect("acm direction should serialize");
        let decoded: AcmDirectionSample =
            serde_cbor::from_slice(&bytes).expect("acm direction should deserialize");
        assert_eq!(decoded, direction);

        let mut legacy =
            serde_cbor::value::to_value(direction).expect("acm direction should convert");
        if let serde_cbor::Value::Map(map) = &mut legacy {
            map.remove(&serde_cbor::Value::Text("class".to_string()));
        }
        let bytes = serde_cbor::to_vec(&legacy).expect("legacy acm direction should serialize");
        let decoded: AcmDirectionSample =
            serde_cbor::from_slice(&bytes).expect("legacy acm direction should deserialize");
        assert_eq!(decoded.class, AcmClass::Unclassified);
        assert_eq!(decoded.samples, 7);
    }
}
