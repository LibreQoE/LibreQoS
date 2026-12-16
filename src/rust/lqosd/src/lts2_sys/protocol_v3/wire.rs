//! Wire types for the Insight ingest protocol v3 payload envelope.
//!
//! The v3 session payload is the single version byte followed by CBOR encoding
//! of [`Session`]. Role names and field order for the unchanged v2 families
//! match the v2 `IngestSession` exactly so the two envelopes carry equivalent
//! telemetry; blobs are CBOR byte strings (`serde_bytes::ByteBuf`) rather than
//! integer arrays.
//!
//! P3 row families (`shaper_throughput`, `circuit_rtt`, `site_rtt`,
//! `two_way_flows`) use explicit flat v3 structs in original serialization
//! order plus optional P3 fields, with lossless move conversions to and from
//! the host's v2 row types through `wire_rows`. P3 extras and the P4 families
//! (`active_circuit_hashes`, `impact_kpi`, `dns_latency`, `cake_tin`) are
//! transport-to-ingestor only in this phase: the ingestor decodes, validates,
//! counts and discards them.
//!
//! Every new optional key uses `#[serde(default)]` and
//! `skip_serializing_if = "Option::is_none"`, so absent data is omitted from
//! the wire and old v3 payloads without those keys decode as `None`. A present
//! `Some(0)` is a measured zero, never treated as absent. All P3/P4 observation
//! timestamps are UTC Unix seconds at observation.

use super::super::wire_rows::{
    CircuitCakeDrops, CircuitCakeMarks, CircuitRetransmits, CircuitThroughput, FlowCount,
    OneWayFlow, ShaperUtilization, SiteCakeDrops, SiteCakeMarks, SiteRetransmits, SiteThroughput,
};
use super::device_telemetry::DeviceTelemetry;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use uuid::Uuid;

/// One tick-stamped opaque CBOR blob (shaped devices or network tree).
#[derive(Serialize, Deserialize)]
pub struct BlobRow {
    pub tick: u64,
    pub blob: serde_bytes::ByteBuf,
}

/// One device-count sample. P1 carries the v2 shape; the shaper does not
/// produce this family yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCount {
    pub timestamp: u64,
    pub count: u64,
}

/// One two-way flow row with optional explicit retransmit totals.
///
/// The v2 `retransmit_times_down`/`up` arrays are kept with their original
/// meaning and order. `retransmit_count_down`/`up` carry the cumulative
/// retransmit totals when measured; when present each count equals the length
/// of its padded/truncated array (`Some(0)` is a measured zero, `None` is
/// absent). All times are UTC Unix seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TwoWayFlowV3 {
    pub start_time: u64,
    pub end_time: u64,
    pub local_ip: IpAddr,
    pub remote_ip: IpAddr,
    pub protocol: u8,
    pub dst_port: u16,
    pub src_port: u16,
    pub bytes_down: u64,
    pub bytes_up: u64,
    pub retransmit_times_down: Vec<i64>,
    pub retransmit_times_up: Vec<i64>,
    pub rtt: [f32; 2],
    pub circuit_hash: i64,
    pub packets_down: Option<i64>,
    pub packets_up: Option<i64>,
    /// Cumulative down retransmit count; `None` when not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retransmit_count_down: Option<u32>,
    /// Cumulative up retransmit count; `None` when not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retransmit_count_up: Option<u32>,
}

/// One shaper throughput tick with optional p95 RTT.
///
/// Throughput/counter fields keep the v2 shapes and units. `p95_rtt` is in
/// milliseconds from the pooled per-leg fresh RTT sample population (nearest
/// rank); `None` when no fresh samples were available. The legacy max/min/
/// median RTT fields are unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShaperThroughputV3 {
    pub tick: u64,
    pub bytes_per_second_down: i64,
    pub bytes_per_second_up: i64,
    pub shaped_bytes_per_second_down: i64,
    pub shaped_bytes_per_second_up: i64,
    pub packets_down: i64,
    pub packets_up: i64,
    pub tcp_packets_down: i64,
    pub tcp_packets_up: i64,
    pub udp_packets_down: i64,
    pub udp_packets_up: i64,
    pub icmp_packets_down: i64,
    pub icmp_packets_up: i64,
    pub max_rtt: Option<f32>,
    pub min_rtt: Option<f32>,
    pub median_rtt: Option<f32>,
    pub tcp_retransmits_down: i32,
    pub tcp_retransmits_up: i32,
    pub cake_marks_down: i32,
    pub cake_marks_up: i32,
    pub cake_drops_down: i32,
    pub cake_drops_up: i32,
    /// Pooled per-leg p95 RTT in milliseconds; `None` when not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_rtt: Option<f32>,
}

/// One circuit RTT sample with optional p95 RTT.
///
/// `median_rtt` keeps the legacy population; `p95_rtt` is in milliseconds from
/// the circuit's pooled per-leg fresh RTT samples (nearest rank) and `None`
/// when no fresh samples were available. Timestamps are UTC Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CircuitRttV3 {
    pub timestamp: u64,
    pub circuit_hash: i64,
    pub median_rtt: f32,
    /// Pooled per-leg p95 RTT in milliseconds; `None` when not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_rtt: Option<f32>,
}

/// One site RTT sample with optional p95 RTT.
///
/// `median_rtt` keeps the legacy population; `p95_rtt` is in milliseconds from
/// the pooled fresh samples of contributing circuits and effective ancestors
/// (nearest rank) and `None` when no fresh samples were available. Timestamps
/// are UTC Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SiteRttV3 {
    pub timestamp: u64,
    pub site_hash: i64,
    pub median_rtt: f32,
    /// Pooled p95 RTT in milliseconds; `None` when not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_rtt: Option<f32>,
}

/// One per-tick active-circuit membership.
///
/// `timestamp` is UTC Unix seconds at observation. There is one membership per
/// active circuit per tick so split fragments and multi-tick batches are
/// unambiguous.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveCircuit {
    pub timestamp: u64,
    pub circuit_hash: i64,
}

/// One DiffServ4 tin row inside [`ImpactKpi`].
///
/// `bytes_per_sec` is bits per second (8 × bytes/sec); `traffic_share_pct` is
/// a 0–100 percentage; `sojourn_p50_us`/`sojourn_p95_us` are microseconds and
/// `None` when not measured; `backlog_bytes` is instantaneous bytes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImpactTin {
    pub tin_key: String,
    pub bytes_per_sec: u64,
    pub traffic_share_pct: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sojourn_p50_us: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sojourn_p95_us: Option<u32>,
    pub backlog_bytes: u64,
    pub active_circuits: u32,
}

/// Fleet-wide QoO tier distribution inside [`ImpactKpi`].
///
/// Counts are circuits; `healthy_pct` and `busy_healthy_pct_24h` are 0–100
/// percentages and `None` when the denominator is zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImpactQoo {
    pub excellent: u32,
    pub good: u32,
    pub fair: u32,
    pub poor: u32,
    pub unscored: u32,
    pub scored_total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthy_pct: Option<f32>,
    pub busy_circuits_now: u32,
    pub busy_healthy_now: u32,
    pub busy_circuits_24h: u32,
    pub busy_healthy_24h: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_healthy_pct_24h: Option<f32>,
}

/// Fleet-wide ACM bottleneck attribution inside [`ImpactKpi`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactCongestion {
    pub local_wifi: u32,
    pub shared_ap: u32,
    pub plan_limit: u32,
    pub healthy: u32,
    pub ambiguous: u32,
    pub unclassified: u32,
}

/// StormGuard summary inside [`ImpactKpi`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactStormguard {
    pub enabled: bool,
    pub monitored_sites: u32,
    pub clamped_sites_now: u32,
    pub interventions_24h: u32,
}

/// One 60 s fleet Impact/KPI summary row.
///
/// `timestamp` is UTC Unix seconds at observation. Throughput fields are bits
/// per second; `*_per_sec` counters are per-second rates and `*_24h` fields are
/// rolling 24-hour totals; percentages are 0–100. Fleet RTT and DNS latencies
/// are milliseconds, sojourn latencies are microseconds, and every scalar that
/// has no measurement is `None` instead of a sentinel zero. Subscriber rows,
/// history lists, virtual lanes and ethernet caps are intentionally not on the
/// wire.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImpactKpi {
    pub timestamp: u64,
    pub observe_mode: bool,
    pub stale: bool,
    pub monitored_circuits: u32,
    pub active_flows: u64,
    pub throughput_down_bps: u64,
    pub throughput_up_bps: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_rtt_p50_ms: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_rtt_p90_ms: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_p50_ms: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_p90_ms: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cake_sojourn_p50_us: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cake_sojourn_p95_us: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_sojourn_p95_us: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_sojourn_p95_us: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_video_sojourn_p95_us: Option<u32>,
    pub cake_active_circuits_now: u32,
    pub cake_paced_circuits_24h: u32,
    pub total_protected_circuits_24h: u32,
    pub ecn_marks_per_sec: u64,
    pub codel_drops_per_sec: u64,
    pub overflow_drops_per_sec: u64,
    pub ecn_marks_24h: u64,
    pub codel_drops_24h: u64,
    pub overflow_drops_24h: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_loss_ecn_pct_24h: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_free_pct_24h: Option<f32>,
    pub tins: Vec<ImpactTin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qoo: Option<ImpactQoo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub congestion_attribution: Option<ImpactCongestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stormguard: Option<ImpactStormguard>,
    pub history_uptime_secs: u64,
}

/// Histogram/latency scope for one [`DnsLatency`] row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DnsScope {
    Network,
    Circuit(i64),
    Site(i64),
}

/// One answering resolver's share of a DNS latency row.
///
/// `samples` is a positive count of samples answered by this resolver;
/// `median_us` is the upper-median resolution latency in microseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsResolver {
    pub resolver_ip: IpAddr,
    pub samples: u64,
    pub median_us: u32,
}

/// One 60 s DNS latency row for a network, circuit or site scope.
///
/// `timestamp` is UTC Unix seconds at observation. `samples` is the nonzero
/// sample count; `p50_ms` is the exact upper-median in milliseconds and
/// `p90_ms` is the histogram rank's bucket lower bound in milliseconds (which
/// can be below the exact `p50_ms`), each `None` when not provided.
/// `histogram` has 50 × 10 ms bins with the last bin including overflow; its
/// checked sum equals `samples`. `resolvers` holds at most 10 unique resolver
/// IPs with positive sample counts whose checked subtotal is ≤ `samples`.
/// Unsampled scopes are omitted; every scope is emitted independently.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DnsLatency {
    pub timestamp: u64,
    pub scope: DnsScope,
    pub samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p90_ms: Option<f64>,
    pub histogram: Vec<u64>,
    pub resolvers: Vec<DnsResolver>,
}

/// Direction of a [`CakeTin`] row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Direction {
    Download,
    Upload,
}

/// One 60 s per-circuit, per-direction, per-tin CAKE sample.
///
/// `timestamp` is UTC Unix seconds at observation; `tin_index` is the native
/// zero-based CAKE tin index (0–3); `sent_bytes` is the cumulative sent byte
/// counter; `backlog_bytes` is instantaneous queued bytes. Sojourn latencies
/// are nanoseconds, `drops`/`marks` are packet counters, and the flow fields
/// are instantaneous flow gauges; every unavailable value is `None` rather
/// than a placeholder zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CakeTin {
    pub timestamp: u64,
    pub circuit_hash: i64,
    pub direction: Direction,
    pub tin_index: u8,
    pub sent_bytes: u64,
    pub backlog_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sojourn_p50_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sojourn_p99_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drops: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sparse_flows: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bulk_flows: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresponsive_flows: Option<u64>,
}

/// Protocol v3 session payload body (after the version byte).
#[derive(Serialize, Deserialize, Default)]
pub struct Session {
    pub license_key: Uuid,
    pub node_id: String,
    pub node_name: String,
    pub shaper_throughput: Vec<ShaperThroughputV3>,
    pub shaped_devices: Vec<BlobRow>,
    pub network_tree: Vec<BlobRow>,
    pub circuit_throughput: Vec<CircuitThroughput>,
    pub circuit_retransmits: Vec<CircuitRetransmits>,
    pub circuit_rtt: Vec<CircuitRttV3>,
    pub circuit_cake_drops: Vec<CircuitCakeDrops>,
    pub circuit_cake_marks: Vec<CircuitCakeMarks>,
    pub site_cake_drops: Vec<SiteCakeDrops>,
    pub site_cake_marks: Vec<SiteCakeMarks>,
    pub site_retransmits: Vec<SiteRetransmits>,
    pub site_rtt: Vec<SiteRttV3>,
    pub site_throughput: Vec<SiteThroughput>,
    pub shaper_utilization: Option<Vec<ShaperUtilization>>,
    pub one_way_flows: Option<Vec<OneWayFlow>>,
    pub two_way_flows: Option<Vec<TwoWayFlowV3>>,
    pub allowed_ips: Option<Vec<String>>,
    pub ignored_ips: Option<Vec<String>>,
    pub blackboard_json: Option<serde_bytes::ByteBuf>,
    pub flow_count: Option<Vec<FlowCount>>,
    pub device_count: Option<Vec<DeviceCount>>,
    /// Complete shaped-device telemetry snapshot. `None` leaves the server's
    /// stored state alone; `Some([])` clears the location snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_telemetry: Option<Vec<DeviceTelemetry>>,
    /// Active circuit memberships, typically in dedicated optional sessions.
    /// `None` means the shaper did not supply the active set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_circuit_hashes: Option<Vec<ActiveCircuit>>,
    /// Fleet Impact/KPI summary rows. Transport-only in this phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impact_kpi: Option<Vec<ImpactKpi>>,
    /// Per-scope DNS latency rows. Transport-only in this phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_latency: Option<Vec<DnsLatency>>,
    /// Per-circuit/tin CAKE rows. Transport-only in this phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cake_tin: Option<Vec<CakeTin>>,
}

impl From<super::super::wire_rows::ShaperThroughput> for ShaperThroughputV3 {
    fn from(row: super::super::wire_rows::ShaperThroughput) -> Self {
        Self {
            tick: row.tick,
            bytes_per_second_down: row.bytes_per_second_down,
            bytes_per_second_up: row.bytes_per_second_up,
            shaped_bytes_per_second_down: row.shaped_bytes_per_second_down,
            shaped_bytes_per_second_up: row.shaped_bytes_per_second_up,
            packets_down: row.packets_down,
            packets_up: row.packets_up,
            tcp_packets_down: row.tcp_packets_down,
            tcp_packets_up: row.tcp_packets_up,
            udp_packets_down: row.udp_packets_down,
            udp_packets_up: row.udp_packets_up,
            icmp_packets_down: row.icmp_packets_down,
            icmp_packets_up: row.icmp_packets_up,
            max_rtt: row.max_rtt,
            min_rtt: row.min_rtt,
            median_rtt: row.median_rtt,
            p95_rtt: None,
            tcp_retransmits_down: row.tcp_retransmits_down,
            tcp_retransmits_up: row.tcp_retransmits_up,
            cake_marks_down: row.cake_marks_down,
            cake_marks_up: row.cake_marks_up,
            cake_drops_down: row.cake_drops_down,
            cake_drops_up: row.cake_drops_up,
        }
    }
}

impl From<ShaperThroughputV3> for super::super::wire_rows::ShaperThroughput {
    fn from(row: ShaperThroughputV3) -> Self {
        Self {
            tick: row.tick,
            bytes_per_second_down: row.bytes_per_second_down,
            bytes_per_second_up: row.bytes_per_second_up,
            shaped_bytes_per_second_down: row.shaped_bytes_per_second_down,
            shaped_bytes_per_second_up: row.shaped_bytes_per_second_up,
            packets_down: row.packets_down,
            packets_up: row.packets_up,
            tcp_packets_down: row.tcp_packets_down,
            tcp_packets_up: row.tcp_packets_up,
            udp_packets_down: row.udp_packets_down,
            udp_packets_up: row.udp_packets_up,
            icmp_packets_down: row.icmp_packets_down,
            icmp_packets_up: row.icmp_packets_up,
            max_rtt: row.max_rtt,
            min_rtt: row.min_rtt,
            median_rtt: row.median_rtt,
            tcp_retransmits_down: row.tcp_retransmits_down,
            tcp_retransmits_up: row.tcp_retransmits_up,
            cake_marks_down: row.cake_marks_down,
            cake_marks_up: row.cake_marks_up,
            cake_drops_down: row.cake_drops_down,
            cake_drops_up: row.cake_drops_up,
        }
    }
}

impl From<super::super::wire_rows::CircuitRtt> for CircuitRttV3 {
    fn from(row: super::super::wire_rows::CircuitRtt) -> Self {
        Self {
            timestamp: row.timestamp,
            circuit_hash: row.circuit_hash,
            median_rtt: row.median_rtt,
            p95_rtt: None,
        }
    }
}

impl From<CircuitRttV3> for super::super::wire_rows::CircuitRtt {
    fn from(row: CircuitRttV3) -> Self {
        Self {
            timestamp: row.timestamp,
            circuit_hash: row.circuit_hash,
            median_rtt: row.median_rtt,
        }
    }
}

impl From<super::super::wire_rows::SiteRtt> for SiteRttV3 {
    fn from(row: super::super::wire_rows::SiteRtt) -> Self {
        Self {
            timestamp: row.timestamp,
            site_hash: row.site_hash,
            median_rtt: row.median_rtt,
            p95_rtt: None,
        }
    }
}

impl From<SiteRttV3> for super::super::wire_rows::SiteRtt {
    fn from(row: SiteRttV3) -> Self {
        Self {
            timestamp: row.timestamp,
            site_hash: row.site_hash,
            median_rtt: row.median_rtt,
        }
    }
}

impl From<super::super::wire_rows::TwoWayFlow> for TwoWayFlowV3 {
    fn from(row: super::super::wire_rows::TwoWayFlow) -> Self {
        Self {
            start_time: row.start_time,
            end_time: row.end_time,
            local_ip: row.local_ip,
            remote_ip: row.remote_ip,
            protocol: row.protocol,
            dst_port: row.dst_port,
            src_port: row.src_port,
            bytes_down: row.bytes_down,
            bytes_up: row.bytes_up,
            retransmit_times_down: row.retransmit_times_down,
            retransmit_times_up: row.retransmit_times_up,
            rtt: row.rtt,
            circuit_hash: row.circuit_hash,
            packets_down: row.packets_down,
            packets_up: row.packets_up,
            retransmit_count_down: None,
            retransmit_count_up: None,
        }
    }
}

impl From<TwoWayFlowV3> for super::super::wire_rows::TwoWayFlow {
    fn from(row: TwoWayFlowV3) -> Self {
        Self {
            start_time: row.start_time,
            end_time: row.end_time,
            local_ip: row.local_ip,
            remote_ip: row.remote_ip,
            protocol: row.protocol,
            dst_port: row.dst_port,
            src_port: row.src_port,
            bytes_down: row.bytes_down,
            bytes_up: row.bytes_up,
            retransmit_times_down: row.retransmit_times_down,
            retransmit_times_up: row.retransmit_times_up,
            rtt: row.rtt,
            circuit_hash: row.circuit_hash,
            packets_down: row.packets_down,
            packets_up: row.packets_up,
        }
    }
}
