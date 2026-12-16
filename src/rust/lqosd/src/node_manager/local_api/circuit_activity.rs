use crate::bridge_analytics::translate::CircuitLiveRow;
use crate::throughput_tracker::flow_data::{
    ActiveFlowDisplayFields, ActiveFlowSnapshot, FlowProtocol, for_each_active_flow_for_circuit,
};
use lqos_utils::hash_to_i64;
use lqos_utils::units::{DownUpOrder, TcpRetransmitSample};
use lqos_utils::unix_time::time_since_boot;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::time::Duration;

const RECENT_CIRCUIT_FLOWS_WINDOW_NANOS: u64 = 30 * 1_000_000_000;
const SANKEY_RECENT_FLOW_WINDOW_NANOS: u64 = 10 * 1_000_000_000;
const SANKEY_TOP_FLOW_LIMIT: usize = 20;
const TOP_ASN_LIMIT: usize = 10;
const FLOW_RATE_SANITY_MULTIPLIER: f64 = 2.0;
const FLOW_RATE_SANITY_FLOOR_BPS: u64 = 25_000_000;
const TRAFFIC_FLOW_HIDE_THRESHOLD_BPS: u32 = 1_048_576;

/// Lightweight live summary for the circuit page header and Queue Dynamics.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CircuitSummaryData {
    pub circuit_id: String,
    pub bytes_per_second: DownUpOrder<u64>,
    #[serde(default)]
    pub actual_bytes_per_second: DownUpOrder<u64>,
    /// Bandwidth reserved by active peer-cap coordination for this circuit, in
    /// kbps per direction (`base ceiling - effective capped ceiling`); zeros
    /// when peer coordination is disabled or no remote peer caps the circuit.
    #[serde(default)]
    pub peer_reserved_kbps: DownUpOrder<u32>,
    pub rtt_current_p50_nanos: DownUpOrder<Option<u64>>,
    /// `lqos-74t.47` three-way RTT: the SUBSCRIBER-side (near) leg in nanos.
    #[serde(default)]
    pub subscriber_rtt_nanos: Option<u64>,
    /// The INTERNET-side (far) leg in nanos.
    #[serde(default)]
    pub internet_rtt_nanos: Option<u64>,
    /// The composed FULL RTT in nanos (an ESTIMATE; `None` when a leg is empty).
    #[serde(default)]
    pub full_rtt_nanos: Option<u64>,
    pub tcp_retransmit_sample: DownUpOrder<TcpRetransmitSample>,
    pub qoo_score: Option<f32>,
    pub rtt_excluded: bool,
    /// Global bridge ACM v2 active state (false when bridge ACM v2 is off).
    #[serde(default)]
    pub acm_v2_enabled: bool,
    /// Explicit per-circuit ACM override (`Some(true)` = force on, `Some(false)` = exclude, `None` = inherit).
    #[serde(default)]
    pub acm_override: Option<bool>,
    /// Effective ACM enablement on this circuit (`acm_override.unwrap_or(acm_v2_enabled)`).
    #[serde(default)]
    pub acm_effective_enabled: bool,
    /// Live ACM v2 download virtual lane for this circuit (if actively shaping right now).
    #[serde(default)]
    pub acm_virtual_lane: Option<lqos_bus::AcmVirtualLaneSample>,
    /// Live ACM v2 upload virtual lane for this circuit (if actively shaping right now).
    #[serde(default)]
    pub acm_virtual_lane_upload: Option<lqos_bus::AcmVirtualLaneSample>,
    /// Compact top active flows tagged by lane (`Plan` vs `Virtual Lane`),
    /// capped at 16 rows (Virtual Lane flows first, then highest throughput).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lane_flows: Vec<CircuitLaneFlowRow>,
    pub active_flow_count: usize,
    pub active_asn_count: usize,
    /// DNS resolution aggregates for this circuit from the bridge's
    /// per-circuit DNS samples; `None` when the source has no DNS sample for
    /// the circuit (never a zeroed latency row).
    #[serde(default)]
    pub dns: Option<CircuitDnsSummary>,
}

/// One answering resolver's share of a circuit's DNS samples, as served to the
/// circuit page. `samples` descending, then `resolver_ip` ascending.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DnsResolverRow {
    /// First-hop resolver that answered (text form, the websocket convention).
    #[serde(default)]
    pub resolver_ip: String,
    /// Samples this resolver answered.
    #[serde(default)]
    pub samples: u64,
    /// Upper-median resolution latency for this resolver's samples, in
    /// microseconds.
    #[serde(default)]
    pub median_us: u32,
}

/// Per-circuit DNS resolution aggregates (data only; the circuit page renders
/// them). Every field is `serde(default)` so an older or newer peer decodes.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CircuitDnsSummary {
    /// Pooled median across every answering resolver, in nanos (the page
    /// convention for latency); `None` without samples.
    #[serde(default)]
    pub p50_nanos: Option<u64>,
    /// 50 × 10 ms bins (the wire `latency_bucket` convention); empty without
    /// samples.
    #[serde(default)]
    pub histogram: Vec<u64>,
    /// Total DNS samples pooled for the circuit (the histogram sum).
    #[serde(default)]
    pub samples: u64,
    /// Top resolvers by sample count (capped server-side at 10).
    #[serde(default)]
    pub resolvers: Vec<DnsResolverRow>,
}

/// Maps the analytics layer's per-circuit DNS aggregates to the circuit-page
/// payload. PURE. `None` when the row carries no DNS sample — the empty state
/// stays `None` rather than a zeroed row.
///
/// Precedence: a row carries data when EITHER `dns_current_p50_nanos` or
/// `dns_histogram` does. Producers fill the two fields together, so the `or`
/// only matters for a partially populated row; reporting that row surfaces
/// the inconsistency instead of silently dropping a measured p50. `samples` is
/// the histogram sum and therefore reads 0 for a histogram-less row.
pub(crate) fn dns_summary_from_row(row: &CircuitLiveRow) -> Option<CircuitDnsSummary> {
    if row.dns_current_p50_nanos.is_none() && row.dns_histogram.is_empty() {
        return None;
    }
    Some(CircuitDnsSummary {
        p50_nanos: row.dns_current_p50_nanos,
        samples: row.dns_histogram.iter().sum(),
        histogram: row.dns_histogram.clone(),
        resolvers: row
            .dns_resolvers
            .iter()
            .map(|resolver| DnsResolverRow {
                resolver_ip: resolver.resolver_ip.to_string(),
                samples: resolver.samples,
                median_us: resolver.median_us,
            })
            .collect(),
    })
}

/// Server-side query for the live `Traffic Flows` table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CircuitTrafficFlowsQuery {
    pub circuit: String,
    pub page: usize,
    pub page_size: usize,
    pub hide_small: bool,
    pub sort_column: String,
    pub sort_direction: String,
}

/// One live flow on a circuit tagged with whether it is isolated inside a
/// Virtual Lane or served by the main Plan CAKE lane.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CircuitLaneFlowRow {
    pub virtual_lane: bool,
    #[serde(default)]
    pub virtual_lane_down: bool,
    #[serde(default)]
    pub virtual_lane_up: bool,
    pub asn_id: u32,
    pub asn_name: String,
    pub protocol_name: String,
    pub remote_ip: String,
    pub subscriber_ip: String,
    pub down_bps: u32,
    pub up_bps: u32,
    pub rtt_down_nanos: u64,
    pub rtt_up_nanos: u64,
}

/// Compact server-side row for the live `Traffic Flows` table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CircuitTrafficFlowRow {
    pub protocol_name: String,
    pub down_bps: u32,
    pub up_bps: u32,
    pub bytes_sent_down: u64,
    pub bytes_sent_up: u64,
    pub packets_sent_down: u64,
    pub packets_sent_up: u64,
    pub tcp_retransmits_down: u16,
    pub tcp_retransmits_up: u16,
    pub retransmit_down_pct: f64,
    pub retransmit_up_pct: f64,
    pub rtt_down_nanos: u64,
    pub rtt_up_nanos: u64,
    pub qoo_down: Option<f32>,
    pub qoo_up: Option<f32>,
    pub asn_name: String,
    pub asn_country: String,
    pub remote_ip: String,
    #[serde(default)]
    pub virtual_lane: bool,
    #[serde(default)]
    pub virtual_lane_down: bool,
    #[serde(default)]
    pub virtual_lane_up: bool,
    pub opacity: f64,
    pub sort_rate_bps: f64,
}

/// Page of server-side circuit traffic-flow rows.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CircuitTrafficFlowsPage {
    pub query: CircuitTrafficFlowsQuery,
    pub total_rows: usize,
    pub rows: Vec<CircuitTrafficFlowRow>,
}

/// Server-side query for the circuit `Top ASNs` table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CircuitTopAsnsQuery {
    pub circuit: String,
    pub hide_small: bool,
}

/// Aggregated row for the circuit `Top ASNs` table, including recent rate,
/// median RTT/QoO, retransmit, and flow-count context for a circuit-local ASN.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CircuitTopAsnRow {
    pub asn_name: String,
    pub asn_country: String,
    pub down_bps: u64,
    pub up_bps: u64,
    pub rtt_down_nanos: u64,
    pub rtt_up_nanos: u64,
    /// `lqos-74t.47` three-way RTT: the SUBSCRIBER-side (near) leg in nanos
    /// (`median(rtt_samples_down_us)`), `None` when the ring has no samples.
    #[serde(default)]
    pub subscriber_rtt_nanos: Option<u64>,
    /// The INTERNET-side (far) leg in nanos (`median(rtt_samples_up_us)`).
    #[serde(default)]
    pub internet_rtt_nanos: Option<u64>,
    /// The composed FULL RTT in nanos (an ESTIMATE; `None` when a leg is empty).
    #[serde(default)]
    pub full_rtt_nanos: Option<u64>,
    pub qoo_down: Option<f32>,
    pub qoo_up: Option<f32>,
    pub retransmit_down_pct: f64,
    pub retransmit_up_pct: f64,
    pub flow_count: usize,
}

/// Server-side payload for the circuit `Top ASNs` table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CircuitTopAsnsData {
    pub total_asns: usize,
    pub rows: Vec<CircuitTopAsnRow>,
}

/// Compact flow row for the circuit `Flow Sankey` tab.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CircuitFlowSankeyRow {
    pub device_name: String,
    pub asn_id: u32,
    pub asn_name: String,
    pub protocol_name: String,
    pub remote_ip: String,
    pub down_bps: u32,
    pub up_bps: u32,
    /// Legacy UI field name; payload value is the flow age at snapshot time.
    #[serde(rename = "last_seen_nanos")]
    pub age_nanos_wire: u64,
}

#[derive(Clone, Debug)]
struct CircuitFlowSnapshotRow {
    device_name: String,
    asn_id: u32,
    asn_name: String,
    asn_country: String,
    protocol_name: String,
    remote_ip: String,
    subscriber_ip: String,
    virtual_lane: bool,
    virtual_lane_down: bool,
    virtual_lane_up: bool,
    down_bps: u32,
    up_bps: u32,
    bytes_sent_down: u64,
    bytes_sent_up: u64,
    packets_sent_down: u64,
    packets_sent_up: u64,
    tcp_retransmits_down: u16,
    tcp_retransmits_up: u16,
    retransmit_down_pct: f64,
    retransmit_up_pct: f64,
    /// Whether the DOWN retransmit fraction had a TCP-packet denominator. The
    /// fraction is 0.0 without one, so presence cannot be recovered from it.
    retransmit_down_known: bool,
    /// Whether the UP retransmit fraction had a TCP-packet denominator.
    retransmit_up_known: bool,
    rtt_down_nanos: u64,
    rtt_up_nanos: u64,
    qoo_down: Option<f32>,
    qoo_up: Option<f32>,
    age_nanos: u64,
    opacity: f64,
    sort_rate_bps: f64,
}

const fn clamp_u64_to_u32(value: u64) -> u32 {
    if value > u32::MAX as u64 {
        u32::MAX
    } else {
        value as u32
    }
}

fn sanitized_plan_ceiling_bps(plan_mbps: f32) -> u32 {
    if !plan_mbps.is_finite() || plan_mbps <= 0.0 {
        return clamp_u64_to_u32(FLOW_RATE_SANITY_FLOOR_BPS);
    }

    let scaled = (plan_mbps as f64 * 1_000_000.0 * FLOW_RATE_SANITY_MULTIPLIER).round();
    let scaled = scaled.max(FLOW_RATE_SANITY_FLOOR_BPS as f64) as u64;
    clamp_u64_to_u32(scaled)
}

fn circuit_display_rate_ceiling_bps(
    catalog: &lqos_network_devices::NetworkDevicesCatalog,
    circuit_hash: i64,
) -> Option<DownUpOrder<u32>> {
    let mut max_down_mbps = 0.0_f32;
    let mut max_up_mbps = 0.0_f32;

    for device in catalog.iter_all_devices() {
        if device.circuit_hash != circuit_hash {
            continue;
        }
        max_down_mbps = max_down_mbps.max(device.download_max_mbps);
        max_up_mbps = max_up_mbps.max(device.upload_max_mbps);
    }

    if max_down_mbps <= 0.0 && max_up_mbps <= 0.0 {
        return None;
    }

    Some(DownUpOrder {
        down: sanitized_plan_ceiling_bps(max_down_mbps),
        up: sanitized_plan_ceiling_bps(max_up_mbps),
    })
}

fn display_rate_bps(
    flow: &ActiveFlowSnapshot,
    ceiling_bps: Option<DownUpOrder<u32>>,
) -> DownUpOrder<u32> {
    let Some(ceiling_bps) = ceiling_bps else {
        return flow.rate_estimate_bps;
    };

    DownUpOrder {
        down: flow.rate_estimate_bps.down.min(ceiling_bps.down),
        up: flow.rate_estimate_bps.up.min(ceiling_bps.up),
    }
}

fn circuit_flow_snapshot_row_from_flow(
    flow: &ActiveFlowSnapshot,
    device_name: String,
    display: &ActiveFlowDisplayFields,
    display_rate_ceiling: Option<DownUpOrder<u32>>,
    now_as_nanos: u64,
) -> CircuitFlowSnapshotRow {
    let display_rate = display_rate_bps(flow, display_rate_ceiling);
    let current_rate = display_rate.down as u64 + display_rate.up as u64;
    let packets_sent_down = flow.packets_sent.down;
    let packets_sent_up = flow.packets_sent.up;
    let tcp_retransmits_down = flow.tcp_retransmits.down;
    let tcp_retransmits_up = flow.tcp_retransmits.up;
    let (retransmit_down_pct, retransmit_down_known) =
        retransmit_fraction(u64::from(tcp_retransmits_down), packets_sent_down);
    let (retransmit_up_pct, retransmit_up_known) =
        retransmit_fraction(u64::from(tcp_retransmits_up), packets_sent_up);
    let age_nanos = flow.age_nanos(now_as_nanos);

    CircuitFlowSnapshotRow {
        device_name,
        asn_id: display.remote_asn,
        asn_name: display.remote_asn_name.clone(),
        asn_country: display.remote_asn_country.clone(),
        protocol_name: display.analysis.clone(),
        remote_ip: display.remote_ip.clone(),
        subscriber_ip: String::new(),
        virtual_lane: false,
        virtual_lane_down: false,
        virtual_lane_up: false,
        down_bps: display_rate.down,
        up_bps: display_rate.up,
        bytes_sent_down: flow.bytes_sent.down,
        bytes_sent_up: flow.bytes_sent.up,
        packets_sent_down,
        packets_sent_up,
        tcp_retransmits_down,
        tcp_retransmits_up,
        retransmit_down_pct,
        retransmit_up_pct,
        retransmit_down_known,
        retransmit_up_known,
        rtt_down_nanos: flow.rtt_nanos.down,
        rtt_up_nanos: flow.rtt_nanos.up,
        qoo_down: flow.qoo.down,
        qoo_up: flow.qoo.up,
        age_nanos,
        opacity: 1.0
            - f64::min(
                1.0,
                age_nanos as f64 / RECENT_CIRCUIT_FLOWS_WINDOW_NANOS as f64,
            ),
        sort_rate_bps: current_rate as f64,
    }
}

/// One direction's retransmit fraction and whether it has a denominator.
///
/// The two flow arms use DIFFERENT denominators — the kernel arm's published
/// packet column, the bridge arm's wire `tcp_sent_packets` — so the presence must
/// travel with the value: the fraction is `0.0` both for "no retransmits" and for
/// "nothing to divide by". This is the one place the pair is computed, so the
/// "null when the denominator is zero" invariant is edited once.
pub(crate) fn retransmit_fraction(retransmits: u64, packets: u64) -> (f64, bool) {
    if packets == 0 {
        return (0.0, false);
    }
    (retransmits as f64 / packets as f64, true)
}

fn current_and_recent_cutoff_nanos() -> Option<(u64, u64)> {
    let now = time_since_boot().ok()?;
    let now_as_nanos = Duration::from(now).as_nanos() as u64;
    let recent_cutoff = now_as_nanos.saturating_sub(RECENT_CIRCUIT_FLOWS_WINDOW_NANOS);
    Some((now_as_nanos, recent_cutoff))
}

fn flow_snapshot_rows(circuit_id: &str) -> Vec<CircuitFlowSnapshotRow> {
    // 3a cluster-3: on a bridge box the active-flow tabs read the retained
    // bridge active set + the GeoTable join (the kernel ACTIVE_FLOW_SNAPSHOT
    // has no bridge writer post-K3).
    if crate::bridge_analytics::is_active() {
        return bridge_flow_snapshot_rows(circuit_id);
    }

    let circuit_hash = hash_to_i64(circuit_id);
    let catalog = lqos_network_devices::network_devices_catalog();
    let display_rate_ceiling = circuit_display_rate_ceiling_bps(&catalog, circuit_hash);
    let Some((now_as_nanos, recent_cutoff)) = current_and_recent_cutoff_nanos() else {
        return Vec::new();
    };

    let mut rows = Vec::new();
    for_each_active_flow_for_circuit(circuit_hash, recent_cutoff, |flow| {
        let device_name = if flow.device_name.is_empty() {
            "Unknown".to_string()
        } else {
            flow.device_name.clone()
        };

        let row = circuit_flow_snapshot_row_from_flow(
            flow,
            device_name,
            &flow.display,
            display_rate_ceiling,
            now_as_nanos,
        );
        rows.push(row);
    });
    rows
}

/// `lqos-74t.219` fallback shared by the circuit flow readers: a catalog IP
/// resolution wins; otherwise the bridge classifier slot maps through the
/// broker's consistency-gated slot table. A hole/absent table returns `None`,
/// so the row is dropped rather than mislabelled.
fn resolve_flow_circuit(
    device_circuit: Option<&str>,
    slot: u64,
    slot_circuits: &[Option<String>],
) -> Option<String> {
    device_circuit
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            slot_circuits
                .get(usize::try_from(slot).ok()?)
                .and_then(|name| name.clone())
        })
}

/// 3a cluster-3 (rev 795 pin): the bridge active-flow rows for the circuit
/// tabs. The subscriber IP resolves to the product circuit id via the catalog
/// (the same IP join `join_by_circuit` performs); tunnel-only circuits have no
/// catalog IP, so the `lqos-74t.219` slot fallback (`FlowId.circuit_id` through
/// the broker's consistency-gated slot table) is consulted only when IP
/// resolution fails. ASN/country/lat/lon ride the GeoTable join. The bridge
/// wire is per-direction for BYTES; every direction-agnostic scalar fills the
/// DOWN slot only (up honest-empty).
fn bridge_flow_snapshot_rows(circuit_id: &str) -> Vec<CircuitFlowSnapshotRow> {
    let snapshot = crate::bridge_analytics::snapshot();
    let requested_hash = hash_to_i64(circuit_id);
    let catalog = lqos_network_devices::network_devices_catalog();
    let slot_circuits = crate::bridge_broker::applied_slot_circuits_snapshot();
    let (vl_down_hashes, vl_up_hashes) =
        crate::bridge_analytics::acm_v2_member_hashes_by_dir_for_circuit(circuit_id);
    snapshot
        .active_flows
        .iter()
        .filter_map(|flow| {
            let device = catalog.device_longest_match_for_ip(&lqos_utils::XdpIpAddress::from_ip(
                flow.id.subscriber_ip,
            ));
            let device_circuit = device
                .as_ref()
                .map(|(_, device)| device.circuit_id.as_str());
            let flow_circuit =
                resolve_flow_circuit(device_circuit, flow.id.circuit_id, &slot_circuits)?;
            if hash_to_i64(&flow_circuit) != requested_hash {
                return None;
            }
            let class = crate::bridge_analytics::resolve_flow_class(flow.id.remote_ip);
            let device_name = device
                .as_ref()
                .map(|(_, device)| {
                    if device.device_name.trim().is_empty() {
                        "Unknown".to_string()
                    } else {
                        device.device_name.clone()
                    }
                })
                .unwrap_or_else(|| "Unknown".to_string());
            let mut row = bridge_row_from_flow(
                flow,
                device_name,
                &class,
                snapshot.captured_at_millis,
                snapshot
                    .flow_bytes_per_second_directional
                    .get(&flow.id)
                    .copied(),
            );
            row.virtual_lane_down = vl_down_hashes.contains(&flow.id.flow_hash);
            row.virtual_lane_up = vl_up_hashes.contains(&flow.id.flow_hash);
            row.virtual_lane = row.virtual_lane_down || row.virtual_lane_up;
            Some(row)
        })
        .collect()
}

/// The pinned bridge `FlowRow` → `CircuitFlowSnapshotRow` map (pure; the
/// field oracle covers it):
/// - BYTES are directional (both slots exact);
/// - the RATE is DIRECTIONAL: the per-flow interval delta (from the poll's
///   differencing) when available; the lifetime average split the SAME way is
///   the honest fallback for a flow's FIRST interval only (or after a reset).
///   Each direction is ×8 to bits/s (the row fields saturate at `u32::MAX`);
///   `sort_rate_bps` is the exact `(down+up)*8`;
/// - `tcp_retransmits` and the merged RTT p50 fill the DOWN slot only;
/// - the retransmit rate uses the scope-matched `tcp_sent_packets` denominator
///   and is a FRACTION (0.03 = 3 %), the same unit as the live-flow producer
///   and what circuit.js `formatRetransmitFraction` expects (lqos-fh3: a ×100
///   percent here rendered 12 % as 1,224 %);
/// - the PACKETS columns and QoO stay honest-empty (no wire source at this rev).
///
/// Asymmetry preserved (pre-existing; do not "fix" here): the interval-delta
/// path differences the DELIVERED (shaped) counters, while the first-interval
/// lifetime fallback reads the ACTUAL (`flow.actual.*`) bytes.
fn bridge_row_from_flow(
    flow: &analytics_ipc::FlowRow,
    device_name: String,
    class: &crate::bridge_analytics::flow_history::ResolvedClass,
    captured_at_millis: u64,
    delta_bytes_per_second: Option<DownUpOrder<u64>>,
) -> CircuitFlowSnapshotRow {
    let down_bytes = flow.actual.download_bytes;
    let up_bytes = flow.actual.upload_bytes;
    // The directional rate in bits/s. Interval delta (DELIVERED/shaped) is
    // primary; a flow's FIRST interval (or a counter reset) falls back to the
    // lifetime average, split down/up the SAME way. Kept in u64 so
    // `sort_rate_bps = (down+up)*8` is exact; the displayed row fields then
    // saturate at u32::MAX.
    let (down_bits, up_bits): (u64, u64) = match delta_bytes_per_second {
        Some(rate) => (rate.down.saturating_mul(8), rate.up.saturating_mul(8)),
        None => {
            let duration_ms = flow
                .last_seen_millis
                .saturating_sub(flow.first_seen_millis)
                .max(1_000);
            let lifetime_bits = |bytes: u64| -> u64 {
                ((bytes as u128 * 8 * 1_000) / duration_ms as u128).min(u64::MAX as u128) as u64
            };
            (lifetime_bits(down_bytes), lifetime_bits(up_bytes))
        }
    };
    let sort_rate_bps = down_bits.saturating_add(up_bits) as f64;
    let rtt_down_nanos =
        crate::bridge_analytics::translate::percentile_nanos(&flow.rtt_samples_down_us)
            .unwrap_or(0);
    let rtt_up_nanos =
        crate::bridge_analytics::translate::percentile_nanos(&flow.rtt_samples_up_us).unwrap_or(0);
    // The bridge denominator is the wire's TCP-packet count, which the published
    // row does not carry — so its presence travels with the row.
    let (retransmit_down_pct, retransmit_down_known) =
        retransmit_fraction(flow.tcp_retransmits_down, flow.tcp_sent_packets_down);
    let (retransmit_up_pct, retransmit_up_known) =
        retransmit_fraction(flow.tcp_retransmits_up, flow.tcp_sent_packets_up);
    // The bridge path returns the ACTIVE flow set: these rows are current by
    // definition. The wire FlowRow.last_seen_millis is not populated for the
    // tunnel/class rows (it is 0), which used to make the age huge, the opacity
    // 0, and the Sankey's 10s window drop every row. Treat active rows as fresh.
    let _ = captured_at_millis;
    let age_nanos = 0;
    let asn_name = class
        .asn
        .map(crate::throughput_tracker::flow_data::get_asn_name_by_id)
        .filter(|name| !name.eq_ignore_ascii_case("unknown"))
        .unwrap_or_default();

    CircuitFlowSnapshotRow {
        device_name,
        asn_id: class.asn.unwrap_or(0),
        asn_name,
        asn_country: class.country_name.clone(),
        protocol_name: FlowProtocol::from_parts(
            flow.id.protocol,
            flow.id.remote_port,
            flow.id.subscriber_port,
        )
        .to_string(),
        remote_ip: flow.id.remote_ip.to_string(),
        subscriber_ip: flow.id.subscriber_ip.to_string(),
        virtual_lane: false,
        virtual_lane_down: false,
        virtual_lane_up: false,
        down_bps: down_bits.min(u32::MAX as u64) as u32,
        up_bps: up_bits.min(u32::MAX as u64) as u32,
        bytes_sent_down: down_bytes,
        bytes_sent_up: up_bytes,
        packets_sent_down: flow.sent_pkts_down,
        packets_sent_up: flow.sent_pkts_up,
        tcp_retransmits_down: flow.tcp_retransmits_down.min(u16::MAX as u64) as u16,
        tcp_retransmits_up: flow.tcp_retransmits_up.min(u16::MAX as u64) as u16,
        retransmit_down_pct,
        retransmit_up_pct,
        retransmit_down_known,
        retransmit_up_known,
        rtt_down_nanos,
        rtt_up_nanos,
        qoo_down: None,
        qoo_up: None,
        age_nanos,
        opacity: 1.0
            - f64::min(
                1.0,
                age_nanos as f64 / RECENT_CIRCUIT_FLOWS_WINDOW_NANOS as f64,
            ),
        sort_rate_bps,
    }
}

fn sort_direction_is_asc(sort_direction: &str) -> bool {
    sort_direction.eq_ignore_ascii_case("asc")
}

fn compare_f64(left: f64, right: f64, asc: bool) -> Ordering {
    let order = left.partial_cmp(&right).unwrap_or(Ordering::Equal);
    if asc { order } else { order.reverse() }
}

fn compare_u64(left: u64, right: u64, asc: bool) -> Ordering {
    if asc {
        left.cmp(&right)
    } else {
        right.cmp(&left)
    }
}

fn compare_strings(left: &str, right: &str, asc: bool) -> Ordering {
    if asc {
        left.cmp(right)
    } else {
        right.cmp(left)
    }
}

fn median_u64(values: &mut [u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let midpoint = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[midpoint])
    } else {
        let left = values[midpoint - 1] as u128;
        let right = values[midpoint] as u128;
        Some(((left + right) / 2) as u64)
    }
}

fn median_f32(values: &mut [f32]) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|left, right| left.total_cmp(right));
    let midpoint = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[midpoint])
    } else {
        Some((values[midpoint - 1] + values[midpoint]) / 2.0)
    }
}

fn sort_traffic_rows(rows: &mut [CircuitFlowSnapshotRow], sort_column: &str, sort_direction: &str) {
    let asc = sort_direction_is_asc(sort_direction);
    rows.sort_by(|a, b| {
        let primary = match sort_column {
            "protocol" => compare_strings(&a.protocol_name, &b.protocol_name, asc),
            "bytes" => compare_u64(
                a.bytes_sent_down + a.bytes_sent_up,
                b.bytes_sent_down + b.bytes_sent_up,
                asc,
            ),
            "packets" => compare_u64(
                a.packets_sent_down + a.packets_sent_up,
                b.packets_sent_down + b.packets_sent_up,
                asc,
            ),
            "retransmits" => compare_f64(
                a.retransmit_down_pct + a.retransmit_up_pct,
                b.retransmit_down_pct + b.retransmit_up_pct,
                asc,
            ),
            "rtt" => compare_u64(
                a.rtt_down_nanos + a.rtt_up_nanos,
                b.rtt_down_nanos + b.rtt_up_nanos,
                asc,
            ),
            "qoo" => compare_f64(
                a.qoo_down.unwrap_or(0.0) as f64 + a.qoo_up.unwrap_or(0.0) as f64,
                b.qoo_down.unwrap_or(0.0) as f64 + b.qoo_up.unwrap_or(0.0) as f64,
                asc,
            ),
            "asn" => compare_strings(&a.asn_name, &b.asn_name, asc),
            "country" => compare_strings(&a.asn_country, &b.asn_country, asc),
            "ip" => compare_strings(&a.remote_ip, &b.remote_ip, asc),
            _ => compare_f64(a.sort_rate_bps, b.sort_rate_bps, asc),
        };
        if primary == Ordering::Equal {
            compare_f64(a.sort_rate_bps, b.sort_rate_bps, false)
        } else {
            primary
        }
    });
}

pub fn circuit_flow_counts(circuit_id: &str) -> (usize, usize) {
    let circuit_hash = hash_to_i64(circuit_id);
    let Some((_, recent_cutoff)) = current_and_recent_cutoff_nanos() else {
        return (0, 0);
    };

    let mut flow_count = 0;
    let mut asns = std::collections::HashSet::new();
    for_each_active_flow_for_circuit(circuit_hash, recent_cutoff, |flow| {
        flow_count += 1;
        asns.insert(flow.display.remote_asn);
    });

    (flow_count, asns.len())
}

/// One published flow row plus whether each direction's retransmit fraction had
/// a denominator.
///
/// The wire row cannot express the second part — its fraction is `0.0` both for
/// "no retransmits" and for "no packets to divide by" — so the projection carries
/// it beside the unchanged row.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CircuitTrafficFlowProjection {
    /// The row the WebSocket page publishes, byte for byte.
    pub row: CircuitTrafficFlowRow,
    /// Whether the DOWN retransmit fraction had a TCP-packet denominator.
    pub retransmit_down_known: bool,
    /// Whether the UP retransmit fraction had a TCP-packet denominator.
    pub retransmit_up_known: bool,
}

/// One page of flows with each row's retransmit-denominator presence.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CircuitTrafficFlowsProjection {
    pub query: CircuitTrafficFlowsQuery,
    pub total_rows: usize,
    pub rows: Vec<CircuitTrafficFlowProjection>,
}

/// The only flow scan on this path: [`circuit_traffic_flows_page`] and the
/// `/api/v3` activity document both read it.
pub(crate) fn circuit_traffic_flows_projection(
    query: &CircuitTrafficFlowsQuery,
) -> CircuitTrafficFlowsProjection {
    let mut rows = flow_snapshot_rows(&query.circuit);
    if query.hide_small {
        rows.retain(|row| {
            row.down_bps > TRAFFIC_FLOW_HIDE_THRESHOLD_BPS
                || row.up_bps > TRAFFIC_FLOW_HIDE_THRESHOLD_BPS
        });
    }
    sort_traffic_rows(&mut rows, &query.sort_column, &query.sort_direction);

    let total_rows = rows.len();
    let page_size = query.page_size.max(1);
    let page = query.page.max(1);
    let start = page_size.saturating_mul(page.saturating_sub(1));
    let paged = rows
        .into_iter()
        .skip(start)
        .take(page_size)
        .map(|row| CircuitTrafficFlowProjection {
            row: CircuitTrafficFlowRow {
                protocol_name: row.protocol_name,
                down_bps: row.down_bps,
                up_bps: row.up_bps,
                bytes_sent_down: row.bytes_sent_down,
                bytes_sent_up: row.bytes_sent_up,
                packets_sent_down: row.packets_sent_down,
                packets_sent_up: row.packets_sent_up,
                tcp_retransmits_down: row.tcp_retransmits_down,
                tcp_retransmits_up: row.tcp_retransmits_up,
                retransmit_down_pct: row.retransmit_down_pct,
                retransmit_up_pct: row.retransmit_up_pct,
                rtt_down_nanos: row.rtt_down_nanos,
                rtt_up_nanos: row.rtt_up_nanos,
                qoo_down: row.qoo_down,
                qoo_up: row.qoo_up,
                asn_name: row.asn_name,
                asn_country: row.asn_country,
                remote_ip: row.remote_ip,
                virtual_lane: row.virtual_lane,
                virtual_lane_down: row.virtual_lane_down,
                virtual_lane_up: row.virtual_lane_up,
                opacity: row.opacity,
                sort_rate_bps: row.sort_rate_bps,
            },
            retransmit_down_known: row.retransmit_down_known,
            retransmit_up_known: row.retransmit_up_known,
        })
        .collect();

    CircuitTrafficFlowsProjection {
        query: query.clone(),
        total_rows,
        rows: paged,
    }
}

/// One server-paged page of the live `Traffic Flows` table (the WebSocket shape).
pub fn circuit_traffic_flows_page(query: &CircuitTrafficFlowsQuery) -> CircuitTrafficFlowsPage {
    let projection = circuit_traffic_flows_projection(query);
    CircuitTrafficFlowsPage {
        query: projection.query,
        total_rows: projection.total_rows,
        rows: projection.rows.into_iter().map(|row| row.row).collect(),
    }
}

/// Returns up to 16 live flows for `circuit_id` tagged by lane (`Virtual Lane`
/// members pinned first, then highest throughput) for the Queue Stats Virtual
/// Lanes panel.
pub fn circuit_lane_flows(circuit_id: &str) -> Vec<CircuitLaneFlowRow> {
    const MAX_LANE_FLOWS: usize = 16;
    let mut rows = flow_snapshot_rows(circuit_id);
    rows.sort_by(|a, b| {
        b.virtual_lane
            .cmp(&a.virtual_lane)
            .then_with(|| b.sort_rate_bps.total_cmp(&a.sort_rate_bps))
    });
    rows.into_iter()
        .take(MAX_LANE_FLOWS)
        .map(|row| CircuitLaneFlowRow {
            virtual_lane: row.virtual_lane,
            virtual_lane_down: row.virtual_lane_down,
            virtual_lane_up: row.virtual_lane_up,
            asn_id: row.asn_id,
            asn_name: row.asn_name,
            protocol_name: row.protocol_name,
            remote_ip: row.remote_ip,
            subscriber_ip: row.subscriber_ip,
            down_bps: row.down_bps,
            up_bps: row.up_bps,
            rtt_down_nanos: row.rtt_down_nanos,
            rtt_up_nanos: row.rtt_up_nanos,
        })
        .collect()
}

/// One published ASN row plus whether each direction's retransmit fraction had a
/// packet denominator. The wire row's fraction is `0.0` without one, so presence
/// travels beside the unchanged row.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CircuitTopAsnProjection {
    /// The row the WebSocket page publishes, byte for byte.
    pub row: CircuitTopAsnRow,
    /// Whether the DOWN retransmit fraction had a packet denominator.
    pub retransmit_down_known: bool,
    /// Whether the UP retransmit fraction had a packet denominator.
    pub retransmit_up_known: bool,
}

/// The ranked ASN list with each row's retransmit-denominator presence.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CircuitTopAsnsProjection {
    pub total_asns: usize,
    pub rows: Vec<CircuitTopAsnProjection>,
}

/// The only ASN fold on this path: [`circuit_top_asns_data`] and the `/api/v3`
/// activity document both read it.
pub(crate) fn circuit_top_asns_projection(query: &CircuitTopAsnsQuery) -> CircuitTopAsnsProjection {
    #[derive(Default)]
    struct AsnBucket {
        asn_name: String,
        asn_country: String,
        down_bps: u64,
        up_bps: u64,
        rtt_down_nanos: Vec<u64>,
        rtt_up_nanos: Vec<u64>,
        qoo_down: Vec<f32>,
        qoo_up: Vec<f32>,
        packets_sent_down: u64,
        packets_sent_up: u64,
        tcp_retransmits_down: u64,
        tcp_retransmits_up: u64,
        flow_count: usize,
    }

    let mut rows = flow_snapshot_rows(&query.circuit);
    if query.hide_small {
        rows.retain(|row| {
            row.down_bps > TRAFFIC_FLOW_HIDE_THRESHOLD_BPS
                || row.up_bps > TRAFFIC_FLOW_HIDE_THRESHOLD_BPS
        });
    }

    let mut buckets: fxhash::FxHashMap<u32, AsnBucket> = fxhash::FxHashMap::default();
    for row in rows {
        let bucket = buckets.entry(row.asn_id).or_insert_with(|| AsnBucket {
            asn_name: if row.asn_name.trim().is_empty() {
                "Unknown ASN".to_string()
            } else {
                row.asn_name.clone()
            },
            asn_country: row.asn_country.clone(),
            down_bps: 0,
            up_bps: 0,
            rtt_down_nanos: Vec::new(),
            rtt_up_nanos: Vec::new(),
            qoo_down: Vec::new(),
            qoo_up: Vec::new(),
            packets_sent_down: 0,
            packets_sent_up: 0,
            tcp_retransmits_down: 0,
            tcp_retransmits_up: 0,
            flow_count: 0,
        });
        if bucket.asn_name == "Unknown ASN" && !row.asn_name.trim().is_empty() {
            bucket.asn_name = row.asn_name.clone();
        }
        if bucket.asn_country.trim().is_empty() && !row.asn_country.trim().is_empty() {
            bucket.asn_country = row.asn_country.clone();
        }
        bucket.down_bps += row.down_bps as u64;
        bucket.up_bps += row.up_bps as u64;
        bucket.packets_sent_down += row.packets_sent_down;
        bucket.packets_sent_up += row.packets_sent_up;
        bucket.tcp_retransmits_down += row.tcp_retransmits_down as u64;
        bucket.tcp_retransmits_up += row.tcp_retransmits_up as u64;
        if row.rtt_down_nanos > 0 {
            bucket.rtt_down_nanos.push(row.rtt_down_nanos);
        }
        if row.rtt_up_nanos > 0 {
            bucket.rtt_up_nanos.push(row.rtt_up_nanos);
        }
        if let Some(qoo_down) = row.qoo_down {
            bucket.qoo_down.push(qoo_down);
        }
        if let Some(qoo_up) = row.qoo_up {
            bucket.qoo_up.push(qoo_up);
        }
        bucket.flow_count += 1;
    }

    let total_asns = buckets.len();
    let mut bucket_rows: Vec<CircuitTopAsnProjection> = buckets
        .into_values()
        .map(|mut row| {
            let rtt_down_nanos = median_u64(&mut row.rtt_down_nanos).unwrap_or_default();
            let rtt_up_nanos = median_u64(&mut row.rtt_up_nanos).unwrap_or_default();
            // lqos-74t.47: down = subscriber leg, up = internet leg; full = the
            // estimated sum IFF BOTH legs have samples (honest-empty otherwise).
            let subscriber_rtt_nanos = (rtt_down_nanos > 0).then_some(rtt_down_nanos);
            let internet_rtt_nanos = (rtt_up_nanos > 0).then_some(rtt_up_nanos);
            let full_rtt_nanos = match (subscriber_rtt_nanos, internet_rtt_nanos) {
                (Some(s), Some(i)) => Some(s.saturating_add(i)),
                _ => None,
            };
            // Captured before the bucket's counters are consumed by the row.
            let (retransmit_down_pct, retransmit_down_known) =
                retransmit_fraction(row.tcp_retransmits_down, row.packets_sent_down);
            let (retransmit_up_pct, retransmit_up_known) =
                retransmit_fraction(row.tcp_retransmits_up, row.packets_sent_up);
            let wire = CircuitTopAsnRow {
                asn_name: row.asn_name,
                asn_country: row.asn_country,
                down_bps: row.down_bps,
                up_bps: row.up_bps,
                rtt_down_nanos,
                rtt_up_nanos,
                subscriber_rtt_nanos,
                internet_rtt_nanos,
                full_rtt_nanos,
                qoo_down: median_f32(&mut row.qoo_down),
                qoo_up: median_f32(&mut row.qoo_up),
                retransmit_down_pct,
                retransmit_up_pct,
                flow_count: row.flow_count,
            };
            CircuitTopAsnProjection {
                row: wire,
                retransmit_down_known,
                retransmit_up_known,
            }
        })
        .collect();

    bucket_rows.sort_by(|a, b| {
        let a_rate = a.row.down_bps + a.row.up_bps;
        let b_rate = b.row.down_bps + b.row.up_bps;
        b_rate
            .cmp(&a_rate)
            .then_with(|| b.row.flow_count.cmp(&b.row.flow_count))
            .then_with(|| a.row.asn_name.cmp(&b.row.asn_name))
    });
    bucket_rows.truncate(TOP_ASN_LIMIT);

    CircuitTopAsnsProjection {
        total_asns,
        rows: bucket_rows,
    }
}

/// Server-side payload for the circuit `Top ASNs` table (the WebSocket shape).
pub fn circuit_top_asns_data(query: &CircuitTopAsnsQuery) -> CircuitTopAsnsData {
    let projection = circuit_top_asns_projection(query);
    CircuitTopAsnsData {
        total_asns: projection.total_asns,
        rows: projection.rows.into_iter().map(|row| row.row).collect(),
    }
}

pub fn circuit_flow_sankey_rows(circuit_id: &str) -> Vec<CircuitFlowSankeyRow> {
    let mut rows = flow_snapshot_rows(circuit_id);
    rows.retain(|row| row.age_nanos <= SANKEY_RECENT_FLOW_WINDOW_NANOS);
    rows.sort_by(|a, b| compare_f64(a.sort_rate_bps, b.sort_rate_bps, false));
    rows.into_iter()
        .take(SANKEY_TOP_FLOW_LIMIT)
        .map(|row| CircuitFlowSankeyRow {
            device_name: row.device_name,
            asn_id: row.asn_id,
            asn_name: row.asn_name,
            protocol_name: row.protocol_name,
            remote_ip: row.remote_ip,
            down_bps: row.down_bps,
            up_bps: row.up_bps,
            age_nanos_wire: row.age_nanos,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        CircuitFlowSankeyRow, CircuitTopAsnsQuery, CircuitTrafficFlowsQuery, circuit_flow_counts,
        circuit_flow_sankey_rows, circuit_flow_snapshot_row_from_flow, circuit_top_asns_data,
        circuit_traffic_flows_page, flow_snapshot_rows, median_f32, median_u64,
        resolve_flow_circuit, retransmit_fraction,
    };
    use crate::test_support::{ActiveFlowSnapshotTestContext, active_flow_entry};
    use crate::throughput_tracker::flow_data::{
        ActiveFlowDisplayFields, ActiveFlowSnapshot, AsnId, replace_active_flows_for_test,
        replace_active_flows_live_for_test,
    };
    use lqos_config::ShapedDevice;
    use lqos_sys::flowbee_data::FlowbeeKey;
    use lqos_utils::units::DownUpOrder;
    use lqos_utils::{XdpIpAddress, hash_to_i64};
    use std::net::{IpAddr, Ipv4Addr};

    /// The one place the "null, not 0 %" contract is decided: a zero packet
    /// denominator is unmeasured, and a zero retransmit count over a real
    /// denominator is a measured zero.
    #[test]
    fn a_retransmit_fraction_is_known_only_with_a_denominator() {
        assert_eq!(
            retransmit_fraction(0, 0),
            (0.0, false),
            "nothing to divide by is unmeasured, not 0 %"
        );
        assert_eq!(
            retransmit_fraction(0, 100),
            (0.0, true),
            "no retransmits over a real denominator is a measured zero"
        );
        assert_eq!(retransmit_fraction(5, 100), (0.05, true));
    }

    #[test]
    fn median_u64_handles_even_and_odd_lengths() {
        let mut odd = vec![30_u64, 10, 20];
        assert_eq!(median_u64(&mut odd), Some(20));

        let mut even = vec![40_u64, 10, 30, 20];
        assert_eq!(median_u64(&mut even), Some(25));
    }

    #[test]
    fn flow_slot_fallback_joins_only_when_ip_fails() {
        let slots = vec![None, None, Some("unit-1000".to_string())];
        // IP resolution wins, even when a slot is present.
        assert_eq!(
            resolve_flow_circuit(Some("circuit-a"), 2, &slots),
            Some("circuit-a".to_string())
        );
        // A tunnel-only row (no catalog IP) joins through the slot.
        assert_eq!(
            resolve_flow_circuit(None, 2, &slots),
            Some("unit-1000".to_string())
        );
        // A blank catalog id counts as unresolved.
        assert_eq!(
            resolve_flow_circuit(Some("  "), 2, &slots),
            Some("unit-1000".to_string())
        );
        // A hole/reserved slot or an absent table drops the row.
        assert_eq!(resolve_flow_circuit(None, 7, &slots), None);
        assert_eq!(resolve_flow_circuit(None, 2, &[]), None);
    }

    #[test]
    fn median_f32_handles_even_and_odd_lengths() {
        let mut odd = vec![30.0_f32, 10.0, 20.0];
        assert_eq!(median_f32(&mut odd), Some(20.0));

        let mut even = vec![40.0_f32, 10.0, 30.0, 20.0];
        assert_eq!(median_f32(&mut even), Some(25.0));
    }

    #[test]
    fn circuit_flow_sankey_row_decodes_legacy_last_seen_nanos_wire_field() {
        let row: CircuitFlowSankeyRow = serde_json::from_value(serde_json::json!({
            "device_name": "Device Public",
            "asn_id": 64512,
            "asn_name": "Example ASN",
            "protocol_name": "HTTPS",
            "remote_ip": "198.51.100.10",
            "down_bps": 70_000_000,
            "up_bps": 2_000_000,
            "last_seen_nanos": 2_000_000_000_u64
        }))
        .expect("legacy circuit flow row should deserialize");

        assert_eq!(row.age_nanos_wire, 2_000_000_000);
    }

    #[test]
    fn public_circuit_flow_readers_use_published_snapshot_and_catalog_matching() {
        let _ctx = ActiveFlowSnapshotTestContext::with_shaped_devices(
            "circuit-activity-test",
            vec![ShapedDevice {
                circuit_id: "circuit-public".to_string(),
                circuit_name: "Circuit Public".to_string(),
                device_id: "device-public".to_string(),
                device_name: "Device Public".to_string(),
                parent_node: "Parent".to_string(),
                ipv4: vec![(Ipv4Addr::new(192, 0, 2, 42), 32)],
                download_max_mbps: 100.0,
                upload_max_mbps: 50.0,
                ..Default::default()
            }],
        );
        let now_nanos = std::time::Duration::from(lqos_utils::unix_time::time_since_boot().unwrap())
            .as_nanos() as u64;
        let fresh = now_nanos.saturating_sub(2 * 1_000_000_000);
        let fresh_small = now_nanos.saturating_sub(4 * 1_000_000_000);
        let stale = now_nanos.saturating_sub(40 * 1_000_000_000);
        let circuit_hash = hash_to_i64("circuit-public");

        let ip_matched = active_flow_entry(
            [192, 0, 2, 42],
            [198, 51, 100, 10],
            50_000,
            fresh,
            DownUpOrder::new(70_000_000, 2_000_000),
            DownUpOrder::new(5_000, 1_000),
            DownUpOrder::new(50, 10),
        );
        let small = active_flow_entry(
            [192, 0, 2, 42],
            [198, 51, 100, 11],
            50_001,
            fresh_small,
            DownUpOrder::new(1_000, 1_000),
            DownUpOrder::new(12_000, 1_000),
            DownUpOrder::new(120, 10),
        );
        let mut hash_matched = active_flow_entry(
            [192, 0, 2, 99],
            [198, 51, 100, 14],
            50_004,
            fresh,
            DownUpOrder::new(30_000_000, 1_000_000),
            DownUpOrder::new(8_000, 1_000),
            DownUpOrder::new(80, 10),
        );
        hash_matched.1.0.circuit_hash = Some(circuit_hash);
        let stale_flow = active_flow_entry(
            [192, 0, 2, 42],
            [198, 51, 100, 12],
            50_002,
            stale,
            DownUpOrder::new(90_000_000, 1_000_000),
            DownUpOrder::new(90_000, 1_000),
            DownUpOrder::new(900, 10),
        );
        let other_circuit = active_flow_entry(
            [192, 0, 2, 43],
            [198, 51, 100, 13],
            50_003,
            fresh,
            DownUpOrder::new(80_000_000, 1_000_000),
            DownUpOrder::new(80_000, 1_000),
            DownUpOrder::new(800, 10),
        );
        replace_active_flows_for_test(vec![
            ip_matched,
            small,
            hash_matched,
            stale_flow,
            other_circuit,
        ]);

        let page = circuit_traffic_flows_page(&CircuitTrafficFlowsQuery {
            circuit: "circuit-public".to_string(),
            page: 1,
            page_size: 10,
            hide_small: false,
            sort_column: "bytes".to_string(),
            sort_direction: "desc".to_string(),
        });
        assert_eq!(page.total_rows, 3);
        assert_eq!(
            page.rows
                .iter()
                .map(|row| row.remote_ip.as_str())
                .collect::<Vec<_>>(),
            vec!["198.51.100.11", "198.51.100.14", "198.51.100.10"]
        );

        let hidden_small = circuit_traffic_flows_page(&CircuitTrafficFlowsQuery {
            circuit: "circuit-public".to_string(),
            page: 1,
            page_size: 10,
            hide_small: true,
            sort_column: "rate".to_string(),
            sort_direction: "desc".to_string(),
        });
        assert_eq!(hidden_small.total_rows, 2);
        assert_eq!(hidden_small.rows[0].remote_ip, "198.51.100.10");
        assert_eq!(hidden_small.rows[1].remote_ip, "198.51.100.14");

        let top_asns = circuit_top_asns_data(&CircuitTopAsnsQuery {
            circuit: "circuit-public".to_string(),
            hide_small: true,
        });
        assert_eq!(top_asns.total_asns, 1);
        assert_eq!(top_asns.rows[0].flow_count, 2);
        assert_eq!(top_asns.rows[0].down_bps, 100_000_000);

        let sankey_rows = circuit_flow_sankey_rows("circuit-public");
        assert_eq!(sankey_rows[0].device_name, "Device Public");
        let sankey_wire = serde_json::to_value(&sankey_rows[0]).expect("row should serialize");
        assert!(sankey_wire.get("last_seen_nanos").is_some());
        assert!(sankey_wire.get("age_nanos").is_none());
        assert_eq!(
            sankey_rows
                .iter()
                .map(|row| row.remote_ip.as_str())
                .collect::<Vec<_>>(),
            vec!["198.51.100.10", "198.51.100.14", "198.51.100.11"]
        );

        replace_active_flows_live_for_test(Vec::new());

        let stale_page = circuit_traffic_flows_page(&CircuitTrafficFlowsQuery {
            circuit: "circuit-public".to_string(),
            page: 1,
            page_size: 10,
            hide_small: false,
            sort_column: "bytes".to_string(),
            sort_direction: "desc".to_string(),
        });
        assert_eq!(stale_page.total_rows, 3);
        assert_eq!(circuit_flow_sankey_rows("circuit-public").len(), 3);
    }

    #[test]
    fn circuit_flow_counts_uses_numeric_asn_identity() {
        let _ctx = ActiveFlowSnapshotTestContext::with_shaped_devices(
            "circuit-asn-count-test",
            vec![ShapedDevice {
                circuit_id: "circuit-asn-count".to_string(),
                circuit_name: "Circuit ASN Count".to_string(),
                device_id: "device-asn-count".to_string(),
                device_name: "Device ASN Count".to_string(),
                parent_node: "Parent".to_string(),
                ipv4: vec![(Ipv4Addr::new(192, 0, 2, 0), 24)],
                ..Default::default()
            }],
        );
        let now_nanos = std::time::Duration::from(lqos_utils::unix_time::time_since_boot().unwrap())
            .as_nanos() as u64;
        let fresh = now_nanos.saturating_sub(1_000_000_000);

        let mut first = active_flow_entry(
            [192, 0, 2, 42],
            [198, 51, 100, 10],
            50_000,
            fresh,
            DownUpOrder::new(70_000_000, 2_000_000),
            DownUpOrder::new(5_000, 1_000),
            DownUpOrder::new(50, 10),
        );
        first.1.1.asn_id = AsnId(64_512);
        let mut second = active_flow_entry(
            [192, 0, 2, 43],
            [198, 51, 100, 11],
            50_001,
            fresh,
            DownUpOrder::new(30_000_000, 1_000_000),
            DownUpOrder::new(8_000, 1_000),
            DownUpOrder::new(80, 10),
        );
        second.1.1.asn_id = AsnId(64_513);
        replace_active_flows_for_test(vec![first, second]);

        let rows = flow_snapshot_rows("circuit-asn-count");
        let display_identities = rows
            .iter()
            .map(|row| (row.asn_name.as_str(), row.asn_country.as_str()))
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(display_identities.len(), 1);
        assert_eq!(circuit_flow_counts("circuit-asn-count"), (2, 2));
    }

    #[test]
    fn circuit_flow_snapshot_row_uses_cached_flow_fields_and_clamps_display_rate() {
        let mut key = FlowbeeKey::default();
        key.remote_ip = XdpIpAddress::from_ip(IpAddr::from([198, 51, 100, 20]));
        key.ip_protocol = 6;
        key.src_port = 443;
        key.dst_port = 50_000;
        let flow = ActiveFlowSnapshot {
            key,
            display: ActiveFlowDisplayFields {
                remote_ip: "198.51.100.20".to_string(),
                local_ip: "192.0.2.10".to_string(),
                src_port: 443,
                dst_port: 50_000,
                ip_protocol: lqos_bus::FlowbeeProtocol::TCP,
                remote_asn: 0,
                remote_asn_name: "Example ASN".to_string(),
                remote_asn_country: "US".to_string(),
                analysis: "HTTPS".to_string(),
            },
            bytes_sent: DownUpOrder::new(10_000, 20_000),
            packets_sent: DownUpOrder::new(100, 200),
            rate_estimate_bps: DownUpOrder::new(100_000_000, 15_000_000),
            tcp_retransmits: DownUpOrder::new(5, 4),
            end_status: 0,
            tos: 0,
            flags: 0x12,
            circuit_hash: None,
            device_hash: None,
            circuit_id: String::new(),
            circuit_name: String::new(),
            device_name: "Device A".to_string(),
            last_seen: 70_000_000_000,
            start_time: 65_000_000_000,
            rtt_nanos: DownUpOrder::new(12_000_000, 34_000_000),
            qoo: DownUpOrder::new(Some(77.0), Some(66.0)),
        };

        let row = circuit_flow_snapshot_row_from_flow(
            &flow,
            "Device A".to_string(),
            &flow.display,
            Some(DownUpOrder::new(50_000_000, 25_000_000)),
            75_000_000_000,
        );

        assert_eq!(row.device_name, "Device A");
        assert_eq!(row.asn_id, 0);
        assert_eq!(row.asn_name, "Example ASN");
        assert_eq!(row.asn_country, "US");
        assert_eq!(row.protocol_name, "HTTPS");
        assert_eq!(row.remote_ip, "198.51.100.20");
        assert_eq!(row.down_bps, 50_000_000);
        assert_eq!(row.up_bps, 15_000_000);
        assert_eq!(row.bytes_sent_down, 10_000);
        assert_eq!(row.bytes_sent_up, 20_000);
        assert_eq!(row.packets_sent_down, 100);
        assert_eq!(row.packets_sent_up, 200);
        assert_eq!(row.tcp_retransmits_down, 5);
        assert_eq!(row.tcp_retransmits_up, 4);
        // lqos-fh3: both producers emit a FRACTION (the bridge path pins the same).
        assert!(
            (row.retransmit_down_pct - 0.05).abs() < 1e-12,
            "{}",
            row.retransmit_down_pct
        );
        assert!(
            (row.retransmit_up_pct - 0.02).abs() < 1e-12,
            "{}",
            row.retransmit_up_pct
        );
        assert_eq!(row.rtt_down_nanos, 12_000_000);
        assert_eq!(row.rtt_up_nanos, 34_000_000);
        assert_eq!(row.qoo_down, Some(77.0));
        assert_eq!(row.qoo_up, Some(66.0));
        assert_eq!(row.age_nanos, 5_000_000_000);
        assert!((row.opacity - (5.0 / 6.0)).abs() < f64::EPSILON);
        assert_eq!(row.sort_rate_bps, 65_000_000.0);
        assert_eq!(row.retransmit_down_pct, 0.05);
        assert_eq!(row.retransmit_up_pct, 0.02);

        let mut flow_without_device = flow;
        flow_without_device.device_name = String::new();
        flow_without_device.packets_sent = DownUpOrder::new(0, 0);
        flow_without_device.tcp_retransmits = DownUpOrder::new(0, 0);
        let row = circuit_flow_snapshot_row_from_flow(
            &flow_without_device,
            if flow_without_device.device_name.is_empty() {
                "Unknown".to_string()
            } else {
                flow_without_device.device_name.clone()
            },
            &flow_without_device.display,
            None,
            75_000_000_000,
        );
        assert_eq!(row.device_name, "Unknown");
        assert_eq!(row.retransmit_down_pct, 0.0);
        assert_eq!(row.retransmit_up_pct, 0.0);
    }
}

/// 3a cluster-3 field oracles: the pinned bridge `FlowRow` mapping (rev 795).
#[cfg(test)]
mod bridge_active_flow_tests {
    use super::*;
    use crate::bridge_analytics::flow_history::ResolvedClass;
    use analytics_ipc::{DirectionalCounters, FlowId, FlowState};

    fn flow(
        down: u64,
        up: u64,
        first: u64,
        last: u64,
        retransmits: u64,
        tcp_packets: u64,
    ) -> analytics_ipc::FlowRow {
        analytics_ipc::FlowRow {
            id: FlowId {
                circuit_id: 7,
                flow_hash: 1,
                subscriber_ip: "100.97.0.1".parse().expect("subscriber IP"),
                remote_ip: "198.51.100.1".parse().expect("remote IP"),
                subscriber_port: 1234,
                remote_port: 443,
                protocol: 6,
            },
            actual: DirectionalCounters {
                download_bytes: down,
                upload_bytes: up,
            },
            shaped: DirectionalCounters::default(),
            rtt_samples_us: vec![10_000, 20_000],
            tcp_sent_packets: tcp_packets,
            tcp_retransmits: retransmits,
            first_seen_millis: first,
            last_seen_millis: last,
            state: FlowState::Active,
            rtt_samples_down_us: vec![10_000, 20_000],
            rtt_samples_up_us: vec![30_000, 40_000],
            retransmit_times_down_ns: Vec::new(),
            retransmit_times_up_ns: Vec::new(),
            tcp_retransmits_down: retransmits,
            tcp_retransmits_up: 0,
            tcp_sent_packets_down: tcp_packets,
            tcp_sent_packets_up: 0,
            sent_pkts_down: 100,
            sent_pkts_up: 50,
        }
    }

    fn class() -> ResolvedClass {
        ResolvedClass {
            asn: Some(64500),
            country_iso: "FR".to_string(),
            country_name: "France".to_string(),
            lat: 1.0,
            lon: 2.0,
        }
    }

    /// The pinned convention: directional bytes both slots; the DIRECTIONAL
    /// lifetime rate FALLBACK split down/up the SAME way, the retransmit scalar,
    /// and the merged RTT p50 in the DOWN slot only; packets and QoO
    /// honest-empty. The `U = 0` regression guard: up is no longer hard-zero.
    #[test]
    fn bridge_active_flow_row_maps_the_pinned_convention() {
        let row = bridge_row_from_flow(
            &flow(1_000_000, 500_000, 0, 1_000, 3, 100),
            "dev1".to_string(),
            &class(),
            1_000,
            None,
        );
        assert_eq!(row.bytes_sent_down, 1_000_000);
        assert_eq!(row.bytes_sent_up, 500_000);
        // Fallback: each direction ×8 over the 1 s (floored) duration.
        assert_eq!(row.down_bps, 8_000_000, "1,000,000 B/s * 8");
        assert_eq!(row.up_bps, 4_000_000, "500,000 B/s * 8 (was hard-zero)");
        assert_eq!(
            row.sort_rate_bps,
            row.down_bps as f64 + row.up_bps as f64,
            "sort == down+up"
        );
        // Filled directional packets columns + per-direction retransmit/RTT.
        assert_eq!(row.packets_sent_down, 100);
        assert_eq!(row.packets_sent_up, 50);
        assert_eq!(row.tcp_retransmits_down, 3);
        assert_eq!(row.tcp_retransmits_up, 0);
        // A fraction, not a percent (lqos-fh3): 3 / 100 TCP packets = 0.03.
        assert!(
            (row.retransmit_down_pct - 0.03).abs() < 1e-12,
            "{}",
            row.retransmit_down_pct
        );
        assert_eq!(row.retransmit_up_pct, 0.0);
        assert_eq!(row.rtt_down_nanos, 20_000_000, "down-direction median");
        assert_eq!(row.rtt_up_nanos, 40_000_000, "up-direction median");
        assert_eq!(row.qoo_down, None);
        assert_eq!(row.qoo_up, None);
        assert_eq!(row.protocol_name, "HTTPS");
        assert_eq!(row.remote_ip, "198.51.100.1");
        assert_eq!(row.asn_id, 64500);
        assert_eq!(row.asn_country, "France");
    }

    /// The per-flow interval delta (both directions nonzero) drives BOTH slots:
    /// down != 0, up != 0, and `sort == down+up`; the lifetime fallback is not
    /// used.
    #[test]
    fn per_flow_delta_splits_both_directions() {
        let row = bridge_row_from_flow(
            &flow(1_000_000, 500_000, 0, 1_000, 0, 100),
            "dev1".to_string(),
            &class(),
            1_000,
            Some(DownUpOrder::new(250_000, 100_000)),
        );
        // 250_000 B/s down * 8 = 2 Mbps; 100_000 B/s up * 8 = 0.8 Mbps.
        assert_ne!(row.down_bps, 0);
        assert_ne!(row.up_bps, 0);
        assert_eq!(row.down_bps, 2_000_000);
        assert_eq!(row.up_bps, 800_000);
        assert_eq!(row.sort_rate_bps, 2_800_000.0, "sort == down+up");
    }

    /// The lifetime-rate duration is floored at one second (never divide by
    /// zero) and the retransmit denominator is the scope-matched scalar. An
    /// up-only flow lands entirely in the UP slot (the pinned split).
    #[test]
    fn lifetime_rate_duration_is_floored_and_retransmit_needs_packets() {
        let row = bridge_row_from_flow(
            &flow(0, 8_000_000, 5_000, 5_000, 9, 0),
            "dev".to_string(),
            &ResolvedClass::default(),
            5_000,
            None,
        );
        assert_eq!(row.down_bps, 0);
        assert_eq!(row.up_bps, 64_000_000);
        assert_eq!(row.sort_rate_bps, 64_000_000.0);
        assert_eq!(row.retransmit_down_pct, 0.0);
        assert_eq!(row.asn_id, 0);
        assert!(row.asn_name.is_empty());
    }
}

#[cfg(test)]
mod dns_summary_tests {
    use super::*;
    use crate::bridge_analytics::translate::{CircuitLiveRow, DnsResolverStat};
    use std::net::IpAddr;

    fn resolver(ip: &str) -> IpAddr {
        ip.parse().expect("valid resolver ip")
    }

    fn row_with_dns() -> CircuitLiveRow {
        let mut histogram = vec![0u64; 50];
        histogram[1] = 2;
        histogram[4] = 1;
        CircuitLiveRow {
            dns_current_p50_nanos: Some(25_000_000),
            dns_histogram: histogram,
            dns_resolvers: vec![
                DnsResolverStat {
                    resolver_ip: resolver("8.8.8.8"),
                    samples: 2,
                    median_us: 12_000,
                },
                DnsResolverStat {
                    resolver_ip: resolver("1.1.1.1"),
                    samples: 1,
                    median_us: 51_000,
                },
            ],
            ..Default::default()
        }
    }

    fn circuit_summary(dns: Option<CircuitDnsSummary>) -> CircuitSummaryData {
        CircuitSummaryData {
            circuit_id: "circuit-42".to_string(),
            bytes_per_second: DownUpOrder {
                down: 1_000,
                up: 500,
            },
            actual_bytes_per_second: DownUpOrder {
                down: 1_200,
                up: 600,
            },
            peer_reserved_kbps: DownUpOrder { down: 0, up: 0 },
            rtt_current_p50_nanos: DownUpOrder {
                down: Some(2_000_000),
                up: Some(2_000_000),
            },
            subscriber_rtt_nanos: Some(2_000_000),
            internet_rtt_nanos: Some(2_000_000),
            full_rtt_nanos: Some(4_000_000),
            tcp_retransmit_sample: DownUpOrder {
                down: TcpRetransmitSample::new(1, 100),
                up: TcpRetransmitSample::new(1, 100),
            },
            qoo_score: None,
            rtt_excluded: false,
            acm_v2_enabled: false,
            acm_override: None,
            acm_effective_enabled: false,
            acm_virtual_lane: None,
            acm_virtual_lane_upload: None,
            lane_flows: Vec::new(),
            active_flow_count: 3,
            active_asn_count: 0,
            dns,
        }
    }

    #[test]
    fn empty_row_maps_to_no_dns_row() {
        assert_eq!(dns_summary_from_row(&CircuitLiveRow::default()), None);
    }

    /// REV-T2: the p50 and the histogram are separate fields, so either one
    /// means "has data". A histogram-less row keeps its p50 instead of being
    /// silently mapped to `None`; `samples` stays the histogram sum (0).
    #[test]
    fn p50_without_a_histogram_is_reported_not_dropped() {
        let row = CircuitLiveRow {
            dns_current_p50_nanos: Some(7_000_000),
            ..Default::default()
        };
        let summary = dns_summary_from_row(&row).expect("either field means data");
        assert_eq!(summary.p50_nanos, Some(7_000_000));
        assert!(summary.histogram.is_empty());
        assert_eq!(summary.samples, 0, "the histogram sum, unchanged");
        assert!(summary.resolvers.is_empty());
    }

    #[test]
    fn populated_row_maps_aggregates_and_text_resolvers() {
        let summary = dns_summary_from_row(&row_with_dns()).expect("row has samples");
        assert_eq!(summary.p50_nanos, Some(25_000_000));
        assert_eq!(summary.samples, 3, "the histogram sum is the sample count");
        assert_eq!(summary.histogram.len(), 50);
        assert_eq!(summary.resolvers.len(), 2, "resolvers stay distinct");
        assert_eq!(summary.resolvers[0].resolver_ip, "8.8.8.8");
        assert_eq!(summary.resolvers[0].samples, 2);
        assert_eq!(summary.resolvers[0].median_us, 12_000);
        assert_eq!(summary.resolvers[1].resolver_ip, "1.1.1.1");
        assert_eq!(summary.resolvers[1].median_us, 51_000);
    }

    #[test]
    fn circuit_summary_round_trips_with_dns() {
        let with_dns = circuit_summary(dns_summary_from_row(&row_with_dns()));
        let encoded = serde_cbor::to_vec(&with_dns).expect("summary encodes");
        let decoded: CircuitSummaryData =
            serde_cbor::from_slice(&encoded).expect("summary decodes");
        assert_eq!(decoded, with_dns);
    }

    #[test]
    fn circuit_summary_decodes_when_the_dns_key_is_absent() {
        // An older producer omits `dns` entirely; `serde(default)` keeps the
        // payload decodable and the field reads as "no DNS data".
        let legacy = circuit_summary(None);
        let value = serde_cbor::value::to_value(&legacy).expect("summary to CBOR value");
        let serde_cbor::Value::Map(mut map) = value else {
            panic!("CircuitSummaryData encodes as a CBOR map");
        };
        map.remove(&serde_cbor::Value::Text("dns".to_string()));
        let decoded: CircuitSummaryData =
            serde_cbor::value::from_value(serde_cbor::Value::Map(map))
                .expect("summary decodes without the dns key");
        assert_eq!(decoded.dns, None);
        assert_eq!(decoded.circuit_id, legacy.circuit_id);
        assert_eq!(decoded.bytes_per_second, legacy.bytes_per_second);
    }

    #[test]
    fn circuit_summary_round_trips_nonzero_peer_reserved_kbps_in_cbor_and_json() {
        let mut summary = circuit_summary(None);
        summary.peer_reserved_kbps = DownUpOrder::new(5_000, 2_500);

        let encoded = serde_cbor::to_vec(&summary).expect("summary encodes");
        let decoded: CircuitSummaryData =
            serde_cbor::from_slice(&encoded).expect("summary decodes");
        assert_eq!(decoded, summary);
        assert_eq!(decoded.peer_reserved_kbps, DownUpOrder::new(5_000, 2_500));

        let json = serde_json::to_value(&summary).expect("summary serializes to JSON");
        assert_eq!(
            json["peer_reserved_kbps"],
            serde_json::json!({"down": 5_000, "up": 2_500})
        );
        let decoded_json: CircuitSummaryData =
            serde_json::from_value(json).expect("summary decodes from JSON");
        assert_eq!(decoded_json.peer_reserved_kbps, DownUpOrder::new(5_000, 2_500));
    }

    #[test]
    fn circuit_summary_peer_reserved_kbps_defaults_to_zero_when_absent() {
        let mut source = circuit_summary(None);
        source.peer_reserved_kbps = DownUpOrder::new(5_000, 2_500);

        let value = serde_cbor::value::to_value(&source).expect("summary to CBOR value");
        let serde_cbor::Value::Map(mut map) = value else {
            panic!("CircuitSummaryData encodes as a CBOR map");
        };
        map.remove(&serde_cbor::Value::Text(
            "peer_reserved_kbps".to_string(),
        ));
        let decoded: CircuitSummaryData =
            serde_cbor::value::from_value(serde_cbor::Value::Map(map))
                .expect("summary decodes without the peer_reserved_kbps key");
        assert_eq!(decoded.peer_reserved_kbps, DownUpOrder::zeroed());

        let mut json = serde_json::to_value(&source).expect("summary serializes to JSON");
        json.as_object_mut()
            .expect("summary serializes as a JSON object")
            .remove("peer_reserved_kbps");
        let decoded_json: CircuitSummaryData =
            serde_json::from_value(json).expect("summary decodes without peer_reserved_kbps");
        assert_eq!(decoded_json.peer_reserved_kbps, DownUpOrder::zeroed());
    }
}
