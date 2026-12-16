#![allow(dead_code)] // K3-B carve-out: LTS2/Insight stats payload builders are retained for 3a/GA; the kernel feed that invoked them is retired.
use crate::bridge_analytics::BridgeStatsSnapshot;
use crate::bridge_analytics::circuit_heatmap::{CircuitHeatmapSnapshot, CircuitRttSamples};
use crate::bridge_analytics::translate::CircuitLiveRow;
use crate::lts2_sys::p3_extras::{P3RttExtras, nearest_rank_p95_ms};
use crate::lts2_sys::shared_types::{CircuitCakeDrops, CircuitCakeMarks};
use crate::system_stats::SystemStats;
use crate::throughput_tracker::flow_data::{FlowbeeEffectiveDirection, live_active_flow_count};
use crate::throughput_tracker::throughput_entry::ThroughputEntry;
use crate::throughput_tracker::{
    CIRCUIT_RTT_BUFFERS, Lts2Circuit, Lts2Device, RawNetJs, THROUGHPUT_TRACKER, min_max_median_rtt,
    min_max_median_tcp_retransmits, resolve_flow_device,
};
use fxhash::{FxHashMap, FxHashSet};
use lqos_config::{ShapedDevice, TopologyCanonicalStateFile, load_config};
use lqos_queue_tracker::queue_stats_stale;
use lqos_queue_tracker::{ALL_QUEUE_SUMMARY, TOTAL_QUEUE_STATS};
use lqos_topology_compile::TopologyImportFile;
use lqos_utils::XdpIpAddress;
use lqos_utils::hash_to_i64;
use lqos_utils::units::DownUpOrder;
use lqos_utils::unix_time::unix_now;
use std::collections::BTreeMap;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::atomic::AtomicI64;
use tracing::debug;
use tracing::info;
use tracing::log::warn;
use uuid::Uuid;

fn scale_u64_by_f64(value: u64, scale: f64) -> u64 {
    (value as f64 * scale) as u64
}

fn insight_topology_debug_path(config: &lqos_config::Config) -> PathBuf {
    config.debug_state_file_path("network.insight.debug.json")
}

fn write_insight_topology_debug_snapshot(
    config: &lqos_config::Config,
    raw_json: &str,
) -> anyhow::Result<()> {
    let path = insight_topology_debug_path(config);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp_path = path.with_extension("tmp");
    let mut file = std::fs::File::create(&temp_path)?;
    file.write_all(raw_json.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    std::fs::rename(temp_path, path)?;
    Ok(())
}

fn load_insight_logical_network_json() -> anyhow::Result<String> {
    // Phase D: READ-ONLY. The debug snapshot is written at the explicit
    // submission point (`submit_topology_to_lts_if_changed`), never here.
    let config = load_config()?;
    let canonical = TopologyCanonicalStateFile::load_with_legacy_fallback(config.as_ref())?;
    Ok(serde_json::to_string_pretty(
        &canonical.insight_topology_network_json(),
    )?)
}

/// Temporary conversion function for LTS/Insight compatibility
fn rate_for_submission(rate_mbps: f32) -> u32 {
    if rate_mbps.is_nan() {
        warn!("LTS2 bandwidth value {rate_mbps} is not finite; clamping to 1 Mbps");
        return 1;
    }
    if rate_mbps.is_infinite() {
        if rate_mbps.is_sign_positive() {
            warn!("LTS2 bandwidth value {rate_mbps} exceeds u32::MAX; clamping to u32::MAX");
            return u32::MAX;
        }
        warn!("LTS2 bandwidth value {rate_mbps} is not finite; clamping to 1 Mbps");
        return 1;
    }

    if rate_mbps < 1.0 {
        1 // Round up small fractional rates to 1 Mbps for now
    } else if rate_mbps >= u32::MAX as f32 {
        warn!("LTS2 bandwidth value {rate_mbps} exceeds u32::MAX; clamping to u32::MAX");
        u32::MAX
    } else {
        rate_mbps.round() as u32 // Round to nearest integer
    }
}

fn clamp_lts2_u64_to_u32(field: &str, value: u64) -> u32 {
    match u32::try_from(value) {
        Ok(value) => value,
        Err(_) => {
            warn!("LTS2 {field} value {value} exceeds u32::MAX; clamping to u32::MAX");
            u32::MAX
        }
    }
}

fn clamp_lts2_u64_to_i32(field: &str, value: u64) -> i32 {
    match i32::try_from(value) {
        Ok(value) => value,
        Err(_) => {
            warn!("LTS2 {field} value {value} exceeds i32::MAX; clamping to i32::MAX");
            i32::MAX
        }
    }
}

/// `lqos-74t.56`: the runtime `network_json` store the trace reads carries
/// LOWERCASED node kinds (`lqos_network_devices` `dataplane_tree.rs`
/// `to_ascii_lowercase()` ⇒ `"site"`/`"ap"`/`"circuit"`), while the trace once
/// compared `== Some("Site")`. A real site therefore fell to the non-site arm
/// and `view_nonzero_sites` read 0 — a false "sites absent" reading that made
/// the earlier A1/A2 exoneration untrustworthy. Case-insensitive classify.
/// Diagnostic helper ONLY (gates the trace counters, never the emit). Removal
/// gate 2026-12-31, DRIVER-owned, together with `SITE-RETRANSMIT-TRACE`.
fn is_site_kind(node_type: Option<&str>) -> bool {
    node_type.is_some_and(|kind| kind.eq_ignore_ascii_case("site"))
}

fn lts2_rtt_millis_from_nanos(field: &str, nanos: u64) -> f32 {
    let millis = nanos as f64 / 1_000_000.0;
    if !millis.is_finite() || millis > f64::from(f32::MAX) {
        warn!("LTS2 {field} RTT value {nanos} ns exceeds f32::MAX ms; clamping to f32::MAX");
        f32::MAX
    } else {
        millis as f32
    }
}

/// Splits the `system_stats` per-core CPU samples into `(average, peak)`
/// percentages.
///
/// `cpu_usage` holds ONE percentage per logical CPU (the sampler keeps a
/// separate value per core), so `peak` is the BUSIEST CORE's percent. It is
/// never a total: summing the samples reads up to `100 * cores` and is the
/// long-standing `peak_cpu` value defect this helper replaces. That sum
/// predates the v3 bridge/kernel split (it arrived with the LTS2 client in
/// 2024), so it is a value defect, not a v3 regression.
///
/// Each entry is a percentage (`0..=100`), so the `u32` sum is safe even at
/// the sampler's core-count bound. An empty slice returns `(0.0, 0.0)` so a
/// caller can never emit NaN.
///
/// PURE: no I/O, no globals, no allocation.
fn cpu_utilization_summary(cpu_usage: &[u32]) -> (f32, f32) {
    if cpu_usage.is_empty() {
        return (0.0, 0.0);
    }
    let average = cpu_usage.iter().sum::<u32>() as f32 / cpu_usage.len() as f32;
    let peak = cpu_usage.iter().copied().max().unwrap_or_default();
    (average, peak as f32)
}

fn queue_metrics_available(config: &lqos_config::Config) -> bool {
    !config.queues.queue_mode.is_observe() && !queue_stats_stale()
}

fn resolved_circuit_hash_for_submission(
    catalog: &lqos_network_devices::NetworkDevicesCatalog,
    ip: &XdpIpAddress,
    entry: &ThroughputEntry,
) -> Option<i64> {
    entry.circuit_hash.or_else(|| {
        resolve_flow_device(catalog, ip, entry.device_hash, entry.circuit_hash)
            .map(|device| device.circuit_hash)
    })
}

/// 3b DEFECT 2 (rev 840): true when the SHAPED (post-shaping, delivered) rate
/// exceeds the link cap — the only possible cause is counter corruption, since
/// post-shaping is ≤ cap by construction. NEVER compare the pre-shaping ingress
/// `actual` to the cap: the bridge actual is the DEMAND and legitimately exceeds
/// it under load (guarding it suppressed every loaded LTS submission). PURE.
fn bridge_spike_guard(
    shaped_down_bytes_per_second: u64,
    shaped_up_bytes_per_second: u64,
    downlink_mbps: u64,
    uplink_mbps: u64,
) -> bool {
    shaped_down_bytes_per_second.saturating_mul(8) > downlink_mbps.saturating_mul(1_000_000)
        || shaped_up_bytes_per_second.saturating_mul(8) > uplink_mbps.saturating_mul(1_000_000)
}

/// `insight-g6`: the bridge `ShaperThroughput` packet fields for one
/// submission, already scaled into the payload's units.
#[derive(Debug, PartialEq, Eq)]
struct BridgePacketFields {
    packets: DownUpOrder<u64>,
    tcp_packets: DownUpOrder<u64>,
    udp_packets: DownUpOrder<u64>,
    icmp_packets: DownUpOrder<u64>,
}

/// `insight-g6`: sources the bridge row's packet fields — the packet TOTAL and
/// the UDP/ICMP splits from the bridge's own SENT (post-shaper) series, and
/// `tcp_packets` from the retransmit DENOMINATOR fold (a different measurement
/// on a different unit, see below).
///
/// The total and the UDP/ICMP splits are per-second SENT (post-shaper) rates
/// from ONE base: `total_sent_packets_per_second` folds every transport, while
/// `snapshot.protocol_packets_per_second` buckets only the classified 6/17/1
/// transports — so `packets` counts every transport and the splits a subset of
/// that same base.
///
/// `tcp_packets` is the ONE field that is neither part of that base nor a
/// per-second rate. The caller passes the retransmit-DENOMINATOR fold:
/// `HostDelta.tcp_packets` is the raw difference of the wire's COMBINED
/// `tcp_sent_packets` (both directions summed), so the fold is a per-POLL
/// COUNT whose `down` cell carries both directions (its `up` stays 0 on the
/// bridge path). It keeps that source because `tcp_retransmits / tcp_packets`
/// must stay a same-base ratio (the numerator is folded the same way); the
/// per-FLOW `protocol_packets_per_second.tcp` bucket is a different
/// source/convention and mixing it in would skew that percentage.
///
/// The four fields are therefore NOT a partition of the traffic: `packets` and
/// the udp/icmp splits are one SENT series, `tcp_packets` another measurement
/// entirely — never sum or difference them against one another.
///
/// PURE: reads only `snapshot`; no I/O, no globals, no allocation.
fn bridge_packet_fields(
    snapshot: &crate::bridge_analytics::BridgeStatsSnapshot,
    tcp_denominator_packets: DownUpOrder<u64>,
    scale: f64,
) -> BridgePacketFields {
    let sent = crate::bridge_analytics::total_sent_packets_per_second(&snapshot.by_ip);
    let protocol = snapshot.protocol_packets_per_second;
    let scaled = |rate: DownUpOrder<u64>| {
        DownUpOrder::new(
            scale_u64_by_f64(rate.down, scale),
            scale_u64_by_f64(rate.up, scale),
        )
    };
    BridgePacketFields {
        packets: scaled(sent),
        tcp_packets: scaled(tcp_denominator_packets),
        udp_packets: scaled(protocol.udp),
        icmp_packets: scaled(protocol.icmp),
    }
}

/// `insight-g13`: the bridge SENT (post-shaper) packet totals for one
/// per-circuit or per-site payload row, already scaled into payload units.
///
/// The packet columns pair with the delivered byte columns of the same row —
/// `CircuitLiveRow.sent_packets_per_second` / `TreeLiveView.current_packets`
/// are rolled up from the same SENT window as `shaped_bytes_per_second` /
/// `current_throughput` — so the two columns of a row never disagree about
/// which traffic they describe.
///
/// PURE: no I/O, no globals, no allocation.
fn sent_packet_totals(rate: DownUpOrder<u64>, scale: f64) -> DownUpOrder<u64> {
    DownUpOrder::new(
        scale_u64_by_f64(rate.down, scale),
        scale_u64_by_f64(rate.up, scale),
    )
}

/// `insight-g13`: one LTS `CircuitThroughput` row for a bridge circuit.
///
/// `packets_down/up` is the circuit's per-second SENT (post-shaper) pps — the
/// same SENT window as the emitted `download_bytes/upload_bytes` columns.
/// `tcp_packets_*` is NOT that base: it is the per-POLL retransmit DENOMINATOR
/// — the wire's combined-direction count, DUPLICATED into both
/// `tcp_packets_down` and `tcp_packets_up` (`translate::join_by_circuit`), so
/// each per-direction `tcp_retransmits / tcp_packets` ratio stays same-base. A
/// per-second rate and that per-poll count coincide at the default 1 s poll
/// interval, which is why that Insight ratio holds; the columns are not a
/// partition and must not be summed.
///
/// PURE: reads only `row`; no I/O, no globals, no allocation.
fn bridge_circuit_throughput_row(
    timestamp: u64,
    circuit_hash: i64,
    row: &CircuitLiveRow,
    scale: f64,
) -> crate::lts2_sys::shared_types::CircuitThroughput {
    let sample = row.tcp_retransmit_sample;
    let packets = sent_packet_totals(row.sent_packets_per_second, scale);
    let udp_packets = sent_packet_totals(row.udp_packets_per_second, scale);
    let icmp_packets = sent_packet_totals(row.icmp_packets_per_second, scale);
    crate::lts2_sys::shared_types::CircuitThroughput {
        timestamp,
        circuit_hash,
        download_bytes: scale_u64_by_f64(row.shaped_bytes_per_second.down, scale),
        upload_bytes: scale_u64_by_f64(row.shaped_bytes_per_second.up, scale),
        packets_down: packets.down,
        packets_up: packets.up,
        tcp_packets_down: scale_u64_by_f64(sample.down.packets.get(), scale),
        tcp_packets_up: scale_u64_by_f64(sample.up.packets.get(), scale),
        udp_packets_down: udp_packets.down,
        udp_packets_up: udp_packets.up,
        icmp_packets_down: icmp_packets.down,
        icmp_packets_up: icmp_packets.up,
    }
}

/// `insight-g24`: the four per-node packet series one LTS site row carries —
/// all four from the same SENT window (`TreeLiveView`), with the protocol split
/// beside the all-protocol total. Bundled so the builder keeps one argument
/// per measured concept instead of six positional rates.
struct SitePacketSeries {
    /// `TreeLiveView.current_packets` (the all-protocol SENT total).
    sent: DownUpOrder<u64>,
    /// `TreeLiveView.current_tcp_retransmit_packets` (the per-POLL denominator,
    /// NOT a rate from this window — see the builder doc).
    tcp: DownUpOrder<u64>,
    /// `TreeLiveView.current_udp_packets` / `current_icmp_packets`.
    udp: DownUpOrder<u64>,
    icmp: DownUpOrder<u64>,
}

/// `insight-g24` (REV-T1): the four per-node packet series one bridge site row
/// emits, read in ONE place — the production call site and its test both call
/// this, so the wiring cannot drift from what the test exercises.
///
/// `sent`/`udp`/`icmp` are the SENT-window rollups (`current_packets`,
/// `current_udp_packets`, `current_icmp_packets`). `tcp` is the per-POLL
/// retransmit DENOMINATOR (`current_tcp_retransmit_packets`) — the same fold the
/// tree roll-up writes beside the retransmit numerator (`lqos-74t.2.4`), so the
/// site ratio stays base-exact; see [`bridge_site_throughput_row`] for why it is
/// a count rather than a rate. A node absent from any map reads zero — never a
/// fabricated rate.
///
/// PURE: reads the published tree view only; no I/O, no globals.
fn site_packet_series(
    view: &crate::bridge_analytics::TreeLiveView,
    idx: usize,
) -> SitePacketSeries {
    SitePacketSeries {
        sent: view.current_packets.get(&idx).copied().unwrap_or_default(),
        tcp: view
            .current_tcp_retransmit_packets
            .get(&idx)
            .map(|(down, up)| DownUpOrder::new(*down, *up))
            .unwrap_or_default(),
        udp: view
            .current_udp_packets
            .get(&idx)
            .copied()
            .unwrap_or_default(),
        icmp: view
            .current_icmp_packets
            .get(&idx)
            .copied()
            .unwrap_or_default(),
    }
}

/// `insight-g13`/`insight-g24`: one LTS `SiteThroughput` row for a bridge tree
/// node.
///
/// `packets_down/up` is the node's rolled-up per-second SENT pps
/// (`TreeLiveView.current_packets`) and pairs with the `throughput` byte
/// columns — one SENT window; `udp`/`icmp` are the per-protocol split of that
/// same window (per direction, rolled up the identical self-inclusive parents
/// chain). `tcp` is the per-POLL retransmit DENOMINATOR carried by
/// `TreeLiveView.current_tcp_retransmit_packets`: it is written in the SAME tree
/// roll-up loop as `current_retransmits` (the numerator), so the site ratio
/// stays base-exact. The per-circuit sample puts the identical
/// combined-direction count in both direction cells
/// (`translate::join_by_circuit`), and it is a count, not a rate — the two
/// coincide at the default 1 s poll, so the Insight ratios hold; the columns
/// are not a partition.
///
/// PURE: no I/O, no globals, no allocation.
fn bridge_site_throughput_row(
    timestamp: u64,
    site_hash: i64,
    throughput: DownUpOrder<u64>,
    packets: SitePacketSeries,
    scale: f64,
) -> crate::lts2_sys::shared_types::SiteThroughput {
    let sent = sent_packet_totals(packets.sent, scale);
    let udp = sent_packet_totals(packets.udp, scale);
    let icmp = sent_packet_totals(packets.icmp, scale);
    crate::lts2_sys::shared_types::SiteThroughput {
        timestamp,
        site_hash,
        download_bytes: scale_u64_by_f64(throughput.down, scale),
        upload_bytes: scale_u64_by_f64(throughput.up, scale),
        packets_down: sent.down,
        packets_up: sent.up,
        packets_tcp_down: scale_u64_by_f64(packets.tcp.down, scale),
        packets_tcp_up: scale_u64_by_f64(packets.tcp.up, scale),
        packets_udp_down: udp.down,
        packets_udp_up: udp.up,
        packets_icmp_down: icmp.down,
        packets_icmp_up: icmp.up,
    }
}

/// `insight-g5`: DESCENDANT ROLLUP for the bridge's per-site CAKE rows.
///
/// Each `(node_idx, drops, marks)` delta — one per circuit, its queue-interval
/// deltas from [`ALL_QUEUE_SUMMARY`] — is added to `parents_by_node[node_idx]`:
/// that node's SELF-INCLUSIVE `parents` chain from the network.json store, the
/// same chain `build_tree_live_view` walks. A bridge box has no per-site qdisc,
/// so a site's value is the SUM OF ITS DESCENDANT LEAF drops/marks, not a site
/// qdisc's own counter.
///
/// A delta whose two counters are both zero contributes nothing (kernel parity:
/// a zero site emits no row). An out-of-range `node_idx` cannot belong to this
/// tree and is skipped. Returns the accumulated nodes sorted by index.
///
/// PURE: no I/O, no globals, no allocation beyond the returned map/vector.
fn rollup_node_totals(
    parents_by_node: &[Vec<usize>],
    deltas: &[(usize, DownUpOrder<u64>, DownUpOrder<u64>)],
) -> Vec<(usize, DownUpOrder<u64>, DownUpOrder<u64>)> {
    let mut totals: FxHashMap<usize, (DownUpOrder<u64>, DownUpOrder<u64>)> = FxHashMap::default();
    for (node_idx, drops, marks) in deltas {
        if !drops.not_zero() && !marks.not_zero() {
            continue;
        }
        let Some(chain) = parents_by_node.get(*node_idx) else {
            continue;
        };
        for &idx in chain {
            let entry = totals
                .entry(idx)
                .or_insert_with(|| (DownUpOrder::zeroed(), DownUpOrder::zeroed()));
            // Saturating: the emit clamps to u32 anyway, and a wrapped sum would
            // report a SMALLER site total than its own child.
            entry.0.down = entry.0.down.saturating_add(drops.down);
            entry.0.up = entry.0.up.saturating_add(drops.up);
            entry.1.down = entry.1.down.saturating_add(marks.down);
            entry.1.up = entry.1.up.saturating_add(marks.up);
        }
    }
    let mut totals: Vec<_> = totals
        .into_iter()
        .map(|(idx, (drops, marks))| (idx, drops, marks))
        .collect();
    totals.sort_unstable_by_key(|(idx, _, _)| *idx);
    totals
}

/// `insight-g5`: join the queue summary's per-circuit deltas onto TREE NODE
/// indexes, the input [`rollup_node_totals`] consumes.
///
/// `circuit_parents` is [`circuit_parent_node_by_id`] (circuit id -> the applied
/// parent node NAME) and `queue_deltas` are `(circuit_hash, drops, marks)` from
/// [`ALL_QUEUE_SUMMARY`], whose key is `hash_to_i64(circuit_id)`. A circuit whose
/// parent names no node in this tree is dropped (it has nothing to roll up into),
/// as is a queue row whose hash matches no known circuit. ONE entry per circuit.
///
/// PURE: no I/O, no globals; hashing is deterministic.
fn circuit_deltas_by_node(
    node_names: &[&str],
    circuit_parents: &FxHashMap<String, String>,
    queue_deltas: &[(i64, DownUpOrder<u64>, DownUpOrder<u64>)],
) -> Vec<(usize, DownUpOrder<u64>, DownUpOrder<u64>)> {
    let index_by_name: FxHashMap<&str, usize> = node_names
        .iter()
        .enumerate()
        .map(|(idx, name)| (*name, idx))
        .collect();
    let circuit_node: FxHashMap<i64, usize> = circuit_parents
        .iter()
        .filter_map(|(circuit_id, parent)| {
            let idx = *index_by_name.get(parent.as_str())?;
            Some((hash_to_i64(circuit_id), idx))
        })
        .collect();
    queue_deltas
        .iter()
        .filter_map(|(circuit_hash, drops, marks)| {
            circuit_node
                .get(circuit_hash)
                .map(|&idx| (idx, *drops, *marks))
        })
        .collect()
}

/// `insight-g5` (REV-T1 repair): build the per-site CAKE wire rows for ONE
/// node's rolled-up descendant totals — the emitter the site emit block used to
/// build inline, so the row construction is reachable from a test.
///
/// `site_hash` is [`hash_to_i64`] of the node name, the identity the submitted
/// `Lts2NetJs` tree carries. Each family emits only when its own counter is
/// non-zero (kernel parity: a zero site emits no row), and each counter is
/// clamped through [`clamp_lts2_u64_to_u32`], never truncated.
fn site_cake_rows(
    now: u64,
    node_name: &str,
    drops: DownUpOrder<u64>,
    marks: DownUpOrder<u64>,
) -> (
    Option<crate::lts2_sys::shared_types::SiteCakeDrops>,
    Option<crate::lts2_sys::shared_types::SiteCakeMarks>,
) {
    let site_hash = hash_to_i64(node_name);
    let drops_row = if drops.not_zero() {
        Some(crate::lts2_sys::shared_types::SiteCakeDrops {
            timestamp: now,
            site_hash,
            cake_drops_down: clamp_lts2_u64_to_u32("site cake_drops_down", drops.get_down()),
            cake_drops_up: clamp_lts2_u64_to_u32("site cake_drops_up", drops.get_up()),
        })
    } else {
        None
    };
    let marks_row = if marks.not_zero() {
        Some(crate::lts2_sys::shared_types::SiteCakeMarks {
            timestamp: now,
            site_hash,
            cake_marks_down: clamp_lts2_u64_to_u32("site cake_marks_down", marks.get_down()),
            cake_marks_up: clamp_lts2_u64_to_u32("site cake_marks_up", marks.get_up()),
        })
    } else {
        None
    };
    (drops_row, marks_row)
}

/// `insight-g10`: the value for the LTS `flow_count` series.
///
/// The wire's [`active_flow_count`](crate::bridge_analytics::BridgeStatsSnapshot::active_flow_count)
/// is the bridge's TRACKED active-flow count at capture — the count BEFORE the
/// export row cap; the exported flow rows may be shorter. `active_flow_ips` is
/// the DISTINCT SUBSCRIBER IP count of those exported rows, so it under-reports
/// both multi-flow subscribers and any flow beyond the row limit. A bridge older
/// than the wire field sends no count (decoded `0`), so fall back to the IP
/// count — the pre-g10 series — never a silent 0.
///
/// PURE: reads the snapshot only.
fn lts_flow_count(snapshot: &BridgeStatsSnapshot) -> u64 {
    if snapshot.active_flow_count != 0 {
        snapshot.active_flow_count
    } else {
        snapshot.active_flow_ips.len() as u64
    }
}

/// 3a LTS repoint: the bridge-source submission. Global + per-circuit from the
/// analytics snapshot, per-site from the tree live-view, CAKE from the queue
/// summary (bridge-fed since K2 slice 2). The shaper row's packet total and
/// its UDP/ICMP splits are the bridge's own SENT series, while `tcp_packets_*`
/// is the retransmit-denominator COUNT, not a rate and not part of that base
/// (`insight-g6`: the three are not a partition). The per-circuit and per-site
/// packet totals are that same SENT series rolled up (`insight-g13`), and their
/// UDP/ICMP columns are its per-protocol split (`insight-g24`), so a row's
/// packet and byte columns describe one window. The per-circuit/per-site TCP
/// column stays the retransmit DENOMINATOR (a per-poll count, see below) and
/// the kernel network.json live writes stay kernel-exclusive — never
/// fabricated on a bridge box.
///
/// UNIT CONTRACT (`insight-g13` REV-C1): in the per-circuit and per-site rows,
/// `packets_*`/`udp`/`icmp` are per-second SENT (post-shaper) rates, while
/// `tcp_packets_*`/`packets_tcp_*` remain the per-POLL retransmit DENOMINATOR.
/// The combined-direction count is DUPLICATED into both the `_down` and `_up`
/// cells (`translate::join_by_circuit`), so each per-direction ratio stays
/// same-base. A per-second rate and that per-poll count coincide at the default
/// 1 s poll interval — which is why the Insight `tcp_retransmits / packets_tcp`
/// and `cake_drops / packets_down` ratios hold — but the columns are NOT a
/// partition and must not be summed.
/// P3 inline p95 RTT extras for one bridge poll.
///
/// Uses the current poll's heatmap RTT samples when the heatmap snapshot was
/// captured by the same poll (`captured_at_millis` matches), pools both legs
/// (download + upload) for the shaper row and each circuit row, and pools the
/// circuits of each effective ancestor chain for the site rows. Nearest-rank
/// p95 in milliseconds; empty, stale or mismatched samples produce no entry
/// (never a zero). Umbrella-attributed circuits are non-entities and
/// contribute to no site chain, matching the tree RTT fold.
fn bridge_p3_rtt_extras(
    now: u64,
    snapshot: &BridgeStatsSnapshot,
    heatmap: Option<&CircuitHeatmapSnapshot>,
    parent_by_circuit: &FxHashMap<String, String>,
    nodes: &[lqos_config::NetworkJsonNode],
) -> P3RttExtras {
    let Some(heatmap) = heatmap else {
        return P3RttExtras::default();
    };
    if heatmap.captured_at_millis != snapshot.captured_at_millis {
        return P3RttExtras::default();
    }
    let index_by_name: FxHashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.name.as_str(), idx))
        .collect();
    let mut extras = P3RttExtras::default();
    let mut shaper_samples: Vec<u32> = Vec::new();
    let mut site_samples: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    let mut circuits: Vec<(&str, &CircuitRttSamples)> = heatmap
        .rtt_samples_by_circuit
        .iter()
        .map(|(circuit_id, samples)| (circuit_id.as_str(), samples))
        .collect();
    circuits.sort_unstable_by_key(|(circuit_id, _)| *circuit_id);
    for (circuit_id, samples) in circuits {
        let mut merged: Vec<u32> = Vec::with_capacity(samples.down.len() + samples.up.len());
        merged.extend_from_slice(&samples.down);
        merged.extend_from_slice(&samples.up);
        if merged.is_empty() {
            continue;
        }
        shaper_samples.extend_from_slice(&merged);
        if let Some(p95) = nearest_rank_p95_ms(&merged) {
            extras.circuit_p95_ms.push((now, hash_to_i64(circuit_id), p95));
        }
        let Some(parent) = parent_by_circuit.get(circuit_id) else {
            continue;
        };
        let Some(&parent_idx) = index_by_name.get(parent.as_str()) else {
            continue;
        };
        if nodes[parent_idx].id.as_deref() == Some(lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID)
        {
            continue;
        }
        let add_to = |node_idx: usize, site_samples: &mut BTreeMap<usize, Vec<u32>>| {
            site_samples
                .entry(node_idx)
                .or_default()
                .extend_from_slice(&merged);
        };
        add_to(parent_idx, &mut site_samples);
        for &ancestor_idx in &nodes[parent_idx].parents {
            if ancestor_idx != parent_idx {
                add_to(ancestor_idx, &mut site_samples);
            }
        }
    }
    if let Some(p95) = nearest_rank_p95_ms(&shaper_samples) {
        extras.shaper_p95_ms.push((now, p95));
    }
    for (idx, samples) in site_samples {
        let Some(node) = nodes.get(idx) else {
            continue;
        };
        if let Some(p95) = nearest_rank_p95_ms(&samples) {
            extras.site_p95_ms.push((now, hash_to_i64(&node.name), p95));
        }
    }
    extras
}

fn submit_bridge_throughput_stats(
    config: &lqos_config::Config,
    scale: f64,
    counter: u8,
    system_usage_actor: crossbeam_channel::Sender<tokio::sync::oneshot::Sender<SystemStats>>,
) -> bool {
    let queue_metrics_available = queue_metrics_available(config);
    let Ok(now) = unix_now() else {
        return false;
    };
    let snapshot = crate::bridge_analytics::snapshot();
    let shaped = snapshot.bridge_shaped_bytes_per_second;

    // 3b DEFECT 2 (rev 840): guard the SHAPED (delivered) rate against the
    // link cap. The bridge `actual` (pre-shaping ingress DEMAND) legitimately
    // exceeds the cap under load; guarding it suppressed every loaded
    // submission.
    // The root shaper bandwidth is the control plane's SINGLE SOURCE
    // (`Config::bandwidth_mbps()`: the v3 `[dataplane]` preferred, the legacy
    // `[queues]` fallback during the transition).
    // The guard + the instrument are integer-Mbps; the exact (possibly decimal)
    // rate lives in the config.
    let (down_cap_mbps, up_cap_mbps) = {
        let (down, up) = config.bandwidth_mbps();
        (down.round() as u64, up.round() as u64)
    };
    let spike = bridge_spike_guard(shaped.down, shaped.up, down_cap_mbps, up_cap_mbps);
    // `lqos-74t.2.1` instrument (removal gate 2026-12-31, DRIVER-owned): the
    // spike-guard INPUTS at the bridge submission decision (the guard is the
    // only early return in this function; a spike suppresses the flush).
    info!(
        "LTS bridge submission decision: shaped_down_bps={} shaped_up_bps={} downlink_cap_bps={} uplink_cap_bps={} (caps {} / {} Mbps) spike={spike}",
        shaped.down,
        shaped.up,
        down_cap_mbps.saturating_mul(1_000_000),
        up_cap_mbps.saturating_mul(1_000_000),
        down_cap_mbps,
        up_cap_mbps,
    );
    if spike {
        debug!("Spike detected - not submitting LTS");
        return false;
    }

    // 3b (rev 846): push the topology on startup/topology change (the bridge
    // path previously returned before the kernel-only topology block, so the
    // ingestor never registered the shaper — 0 time-series rows).
    submit_topology_to_lts_if_changed(now);

    let (min_rtt, max_rtt, median_rtt) = match min_max_median_rtt() {
        Some(rtt) => (Some(rtt.min), Some(rtt.max), Some(rtt.median)),
        None => (None, None, None),
    };
    let tcp_retransmits = min_max_median_tcp_retransmits();
    // `insight-g6`: the packet TOTAL and the UDP/ICMP splits are the bridge's
    // own SENT (post-shaper) per-second series, so they pair with the delivered
    // byte series. `tcp_packets_*` is deliberately a different measurement —
    // the retransmit-DENOMINATOR fold, a per-POLL COUNT with both directions in
    // `down`, neither a rate nor part of the SENT base — so the four fields are
    // not a partition; never sum or difference them against each other. See
    // `bridge_packet_fields` for why the per-flow TCP split must not replace it.
    let packet_fields = bridge_packet_fields(
        &snapshot,
        DownUpOrder::new(tcp_retransmits.tcp_down, tcp_retransmits.tcp_up),
        scale,
    );
    // 3b display semantics (rev 846): customer-facing throughput = the
    // DELIVERED (shaped) rate — kernel parity, where the headline was the
    // observed/delivered rate. The bridge ingress DEMAND is a separate labeled
    // local metric and is not the LTS headline.
    if let Err(e) = crate::lts2_sys::total_throughput(crate::lts2_sys::shared_types::ShaperThroughput {
        tick: now,
        bytes_per_second_down: scale_u64_by_f64(shaped.down, scale) as i64,
        bytes_per_second_up: scale_u64_by_f64(shaped.up, scale) as i64,
        shaped_bytes_per_second_down: scale_u64_by_f64(shaped.down, scale) as i64,
        shaped_bytes_per_second_up: scale_u64_by_f64(shaped.up, scale) as i64,
        packets_down: packet_fields.packets.down as i64,
        packets_up: packet_fields.packets.up as i64,
        tcp_packets_down: packet_fields.tcp_packets.down as i64,
        tcp_packets_up: packet_fields.tcp_packets.up as i64,
        udp_packets_down: packet_fields.udp_packets.down as i64,
        udp_packets_up: packet_fields.udp_packets.up as i64,
        icmp_packets_down: packet_fields.icmp_packets.down as i64,
        icmp_packets_up: packet_fields.icmp_packets.up as i64,
        max_rtt,
        min_rtt,
        median_rtt,
        tcp_retransmits_down: tcp_retransmits.down,
        tcp_retransmits_up: tcp_retransmits.up,
        cake_marks_down: if queue_metrics_available {
            clamp_lts2_u64_to_i32("total cake_marks_down", TOTAL_QUEUE_STATS.marks.get_down())
        } else {
            0
        },
        cake_marks_up: if queue_metrics_available {
            clamp_lts2_u64_to_i32("total cake_marks_up", TOTAL_QUEUE_STATS.marks.get_up())
        } else {
            0
        },
        cake_drops_down: if queue_metrics_available {
            clamp_lts2_u64_to_i32("total cake_drops_down", TOTAL_QUEUE_STATS.drops.get_down())
        } else {
            0
        },
        cake_drops_up: if queue_metrics_available {
            clamp_lts2_u64_to_i32("total cake_drops_up", TOTAL_QUEUE_STATS.drops.get_up())
        } else {
            0
        },
    }) {
        warn!("Error sending message to LTS2. {e:?}");
    }
    if let Err(e) = crate::lts2_sys::flow_count(now, lts_flow_count(&snapshot)) {
        debug!("Error sending message to LTS2. {e:?}");
    }

    // Per-circuit throughput / retransmits / RTT.
    let catalog = lqos_network_devices::network_devices_catalog();
    const CRAZY_LIMIT: u64 = 8;
    let mut plan_lookup: FxHashMap<i64, (u64, u64)> = FxHashMap::default();
    for device in catalog.iter_all_devices() {
        let entry = plan_lookup.entry(device.circuit_hash).or_insert((0, 0));
        entry.0 = entry
            .0
            .max(device.download_max_mbps.round() as u64 * 1_000_000 * CRAZY_LIMIT);
        entry.1 = entry
            .1
            .max(device.upload_max_mbps.round() as u64 * 1_000_000 * CRAZY_LIMIT);
    }

    let mut circuit_throughput: Vec<crate::lts2_sys::shared_types::CircuitThroughput> = Vec::new();
    let mut circuit_retransmits: Vec<crate::lts2_sys::shared_types::CircuitRetransmits> = Vec::new();
    let mut circuit_rtt: Vec<crate::lts2_sys::shared_types::CircuitRtt> = Vec::new();
    for (circuit_id, row) in snapshot.by_circuit_id.iter() {
        let circuit_hash = hash_to_i64(circuit_id);
        // 3b (rev 851) display semantics: customer-facing per-circuit
        // throughput = the DELIVERED (shaped) series; `CircuitLiveRow.
        // bytes_per_second` is the enqueued demand.
        if let Some((dl, ul)) = plan_lookup.get(&circuit_hash)
            && (row.shaped_bytes_per_second.down > *dl || row.shaped_bytes_per_second.up > *ul)
        {
            continue; // crazy values: skip, matching the kernel guard
        }
        let sample = row.tcp_retransmit_sample;
        circuit_throughput.push(bridge_circuit_throughput_row(now, circuit_hash, row, scale));
        let retransmits_down = sample.down.retransmits.get();
        let retransmits_up = sample.up.retransmits.get();
        if retransmits_down != 0 || retransmits_up != 0 {
            circuit_retransmits.push(crate::lts2_sys::shared_types::CircuitRetransmits {
                timestamp: now,
                circuit_hash,
                tcp_retransmits_down: clamp_lts2_u64_to_u32(
                    "circuit tcp_retransmits_down",
                    retransmits_down,
                ),
                tcp_retransmits_up: clamp_lts2_u64_to_u32(
                    "circuit tcp_retransmits_up",
                    retransmits_up,
                ),
            });
        }
        let down_nanos = row.rtt_current_p50_nanos.down.unwrap_or(0);
        let up_nanos = row.rtt_current_p50_nanos.up.unwrap_or(0);
        let median_nanos = match (down_nanos, up_nanos) {
            (0, 0) => None,
            (down, 0) => Some(down),
            (0, up) => Some(up),
            (down, up) => Some(down.saturating_add(up) / 2),
        };
        if let Some(median_nanos) = median_nanos {
            circuit_rtt.push(crate::lts2_sys::shared_types::CircuitRtt {
                timestamp: now,
                circuit_hash,
                median_rtt: lts2_rtt_millis_from_nanos("circuit median", median_nanos),
            });
        }
    }
    if !circuit_throughput.is_empty()
        && crate::lts2_sys::circuit_throughput(&circuit_throughput).is_err()
    {
        warn!("Error sending message to LTS2.");
    }
    if !circuit_retransmits.is_empty()
        && crate::lts2_sys::circuit_retransmits(&circuit_retransmits).is_err()
    {
        warn!("Error sending message to LTS2.");
    }
    if !circuit_rtt.is_empty() && crate::lts2_sys::circuit_rtt(&circuit_rtt).is_err() {
        warn!("Error sending message to LTS2.");
    }

    // Per-circuit CAKE (the queue summary is bridge-fed; same shape as kernel).
    let mut cake_drops: Vec<CircuitCakeDrops> = Vec::new();
    let mut cake_marks: Vec<CircuitCakeMarks> = Vec::new();
    if queue_metrics_available {
        ALL_QUEUE_SUMMARY.iterate_queues(|circuit_hash, drops, marks| {
            if drops.not_zero() {
                cake_drops.push(CircuitCakeDrops {
                    timestamp: now,
                    circuit_hash,
                    cake_drops_down: clamp_lts2_u64_to_u32(
                        "circuit cake_drops_down",
                        drops.get_down(),
                    ),
                    cake_drops_up: clamp_lts2_u64_to_u32("circuit cake_drops_up", drops.get_up()),
                });
            }
            if marks.not_zero() {
                cake_marks.push(CircuitCakeMarks {
                    timestamp: now,
                    circuit_hash,
                    cake_marks_down: clamp_lts2_u64_to_u32(
                        "circuit cake_marks_down",
                        marks.get_down(),
                    ),
                    cake_marks_up: clamp_lts2_u64_to_u32("circuit cake_marks_up", marks.get_up()),
                });
            }
        });
    }
    if !cake_drops.is_empty() && crate::lts2_sys::circuit_cake_drops(&cake_drops).is_err() {
        warn!("Error sending message to LTS2.");
    }
    if !cake_marks.is_empty() && crate::lts2_sys::circuit_cake_marks(&cake_marks).is_err() {
        warn!("Error sending message to LTS2.");
    }

    // Per-site throughput / retransmits / RTT from the tree live-view, and the
    // per-site CAKE rows (a descendant rollup of the per-circuit queue deltas —
    // the bridge has no per-site qdisc; see `rollup_node_totals`).
    if let Some(view) = crate::bridge_analytics::tree_live_view() {
        let mut site_throughput: Vec<crate::lts2_sys::shared_types::SiteThroughput> = Vec::new();
        let mut site_retransmits: Vec<crate::lts2_sys::shared_types::SiteRetransmits> = Vec::new();
        let mut site_rtt: Vec<crate::lts2_sys::shared_types::SiteRtt> = Vec::new();
        let mut site_cake_drops: Vec<crate::lts2_sys::shared_types::SiteCakeDrops> = Vec::new();
        let mut site_cake_marks: Vec<crate::lts2_sys::shared_types::SiteCakeMarks> = Vec::new();
        // `lqos-74t.56` instrument (removal gate 2026-12-31, DRIVER-owned): the
        // SiteRetransmits gap. One cold-path line per collation. It proves
        // whether a non-zero SITE idx exists in the live view (not a sample),
        // emits the emitted `site_hash` set AND the submitted `network_tree`
        // site-hash set for a direct diff, and splits FORK-A into the
        // unmatched-circuit count vs "resolved but no Site in `parents`".
        let mut trace_emitted: Vec<String> = Vec::new();
        let mut view_nonzero_sites: usize = 0;
        let mut view_nonzero_nonsites: usize = 0;
        let mut view_nonzero_no_site_parents: usize = 0;
        lqos_network_devices::with_network_json_read(|net_json| {
            let nodes = net_json.get_nodes_when_ready();
            for (idx, node) in nodes.iter().enumerate() {
                let site_hash = hash_to_i64(&node.name);
                if let Some((down, up)) = view.current_retransmits.get(&idx)
                    && (*down != 0 || *up != 0)
                {
                    if is_site_kind(node.node_type.as_deref()) {
                        view_nonzero_sites += 1;
                    } else {
                        view_nonzero_nonsites += 1;
                        let has_site_ancestor = node.parents.iter().any(|p| {
                            is_site_kind(nodes.get(*p).and_then(|a| a.node_type.as_deref()))
                        });
                        if !has_site_ancestor {
                            view_nonzero_no_site_parents += 1;
                        }
                    }
                }
                if let Some(tp) = view.current_throughput.get(&idx)
                    && (tp.down != 0 || tp.up != 0)
                {
                    site_throughput.push(bridge_site_throughput_row(
                        now,
                        site_hash,
                        *tp,
                        site_packet_series(&view, idx),
                        scale,
                    ));
                }
                if let Some((down, up)) = view.current_retransmits.get(&idx)
                    && (*down != 0 || *up != 0)
                {
                    if trace_emitted.len() < 25 {
                        trace_emitted.push(format!(
                            "{}|hash={}|type={}|{}/{}",
                            node.name,
                            site_hash,
                            node.node_type.as_deref().unwrap_or("?"),
                            down,
                            up
                        ));
                    }
                    site_retransmits.push(crate::lts2_sys::shared_types::SiteRetransmits {
                        timestamp: now,
                        site_hash,
                        tcp_retransmits_down: clamp_lts2_u64_to_u32(
                            "site tcp_retransmits_down",
                            *down,
                        ),
                        tcp_retransmits_up: clamp_lts2_u64_to_u32(
                            "site tcp_retransmits_up",
                            *up,
                        ),
                    });
                }
                if let Some(rtts) = view.rtts.get(&idx)
                    && let Some(median) = median_f32(rtts)
                {
                    site_rtt.push(crate::lts2_sys::shared_types::SiteRtt {
                        timestamp: now,
                        site_hash,
                        median_rtt: median,
                    });
                }
            }
            // `insight-g5`: per-site CAKE on the bridge path. The bridge has no
            // per-site qdisc, so these rows are a DESCENDANT ROLLUP: each
            // circuit's queue-interval drops/marks are summed into its parent
            // node and every ancestor — the sum of descendant leaf drops/marks,
            // never a site qdisc's own counter.
            if queue_metrics_available {
                let node_names: Vec<&str> = nodes.iter().map(|node| node.name.as_str()).collect();
                let parents_by_node: Vec<Vec<usize>> =
                    nodes.iter().map(|node| node.parents.clone()).collect();
                // `circuit_parent_node_by_id` is the applied (effective)
                // attribution the tree view joins on; the queue summary keys its
                // rows by `hash_to_i64(circuit_id)`, the same hash the per-circuit
                // CAKE rows are emitted under.
                let circuit_parents = crate::bridge_analytics::circuit_parent_node_by_id();
                // ONE delta per circuit: `iterate_queues` yields each circuit's
                // interval difference once, so no leaf can be counted twice.
                let mut queue_deltas: Vec<(i64, DownUpOrder<u64>, DownUpOrder<u64>)> = Vec::new();
                ALL_QUEUE_SUMMARY.iterate_queues(|circuit_hash, drops, marks| {
                    queue_deltas.push((circuit_hash, *drops, *marks));
                });
                let deltas = circuit_deltas_by_node(&node_names, &circuit_parents, &queue_deltas);
                for (idx, drops, marks) in rollup_node_totals(&parents_by_node, &deltas) {
                    let Some(node) = nodes.get(idx) else {
                        continue;
                    };
                    let (drops_row, marks_row) = site_cake_rows(now, &node.name, drops, marks);
                    if let Some(row) = drops_row {
                        site_cake_drops.push(row);
                    }
                    if let Some(row) = marks_row {
                        site_cake_marks.push(row);
                    }
                }
            }
        });
        // The submitted `network_tree` site identity (`Lts2NetJs`) — the key the
        // emitted `site_hash` must match (`to_lts2`, throughput_tracker/mod.rs).
        let mut tree_sites: Vec<String> = Vec::new();
        if let Ok(raw) = load_insight_logical_network_json()
            && let Ok(json) = serde_json::from_str::<RawNetJs>(&raw)
        {
            fn collect_sites(nodes: &[super::Lts2NetJs], out: &mut Vec<String>) {
                for n in nodes {
                    if n.site_type.as_deref() == Some("Site") && out.len() < 25 {
                        out.push(format!("{}|hash={}", n.name, n.site_hash));
                    }
                    collect_sites(&n.children, out);
                }
            }
            let flat: Vec<super::Lts2NetJs> = json.iter().map(|(k, v)| v.to_lts2(k)).collect();
            collect_sites(&flat, &mut tree_sites);
        }
        let source_nonzero_circuits = snapshot
            .by_circuit_id
            .values()
            .filter(|r| {
                r.tcp_retransmit_sample.down.retransmits.get() != 0
                    || r.tcp_retransmit_sample.up.retransmits.get() != 0
            })
            .count();
        info!(
            "SITE-RETRANSMIT-TRACE: circuit_batch={} site_batch={} view_idxs={} view_nonzero_sites={} view_nonzero_nonsites={} view_nonzero_no_site_parents={} unmatched_circuits={} source_nonzero_circuits={} emitted=[{}] tree_sites=[{}]",
            circuit_retransmits.len(),
            site_retransmits.len(),
            view.current_retransmits.len(),
            view_nonzero_sites,
            view_nonzero_nonsites,
            view_nonzero_no_site_parents,
            view.unmatched_circuits,
            source_nonzero_circuits,
            trace_emitted.join(", "),
            tree_sites.join(", "),
        );
        if !site_throughput.is_empty()
            && crate::lts2_sys::site_throughput(&site_throughput).is_err()
        {
            warn!("Error sending message to LTS2.");
        }
        if !site_retransmits.is_empty()
            && crate::lts2_sys::site_retransmits(&site_retransmits).is_err()
        {
            warn!("Error sending message to LTS2.");
        }
        if !site_rtt.is_empty() && crate::lts2_sys::site_rtt(&site_rtt).is_err() {
            warn!("Error sending message to LTS2.");
        }
        if !site_cake_drops.is_empty()
            && crate::lts2_sys::site_cake_drops(&site_cake_drops).is_err()
        {
            warn!("Error sending message to LTS2.");
        }
        if !site_cake_marks.is_empty()
            && crate::lts2_sys::site_cake_marks(&site_cake_marks).is_err()
        {
            warn!("Error sending message to LTS2.");
        }
    }

    // P3 optional p95 RTT extras ride beside this tick's rows and attach to the
    // matching v3 rows at encode time. Compute whenever protocol v3 is
    // negotiated; absent/stale heatmap samples add no entries.
    let negotiation = crate::lts2_sys::control_channel::wire_protocol_snapshot();
    if negotiation.protocol == Some(crate::lts2_sys::protocol_v3::WIRE_VERSION_V3) {
        let heatmap = crate::bridge_analytics::circuit_heatmap_snapshot();
        let parent_by_circuit = crate::bridge_analytics::circuit_parent_node_by_id();
        let nodes = lqos_network_devices::with_network_json_read(|net_json| {
            net_json.get_nodes_when_ready().clone()
        });
        let extras = bridge_p3_rtt_extras(
            now,
            &snapshot,
            heatmap.as_deref(),
            &parent_by_circuit,
            &nodes,
        );
        if !extras.is_empty()
            && let Err(error) = crate::lts2_sys::p3_rtt_extras(extras)
        {
            warn!("Error sending P3 RTT extras to LTS2: {error:?}");
        }
    }

    // Shaper utilization (unchanged cadence/threshold).
    if counter.is_multiple_of(60) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if system_usage_actor.send(tx).is_ok()
            && let Ok(reply) = rx.blocking_recv()
        {
            let (avg_cpu, peak_cpu) = cpu_utilization_summary(&reply.cpu_usage);
            let memory = reply.ram_used as f32 / reply.total_ram as f32;
            if let Err(e) = crate::lts2_sys::shaper_utilization(now, avg_cpu, peak_cpu, memory) {
                warn!("Error sending message to LTS2: {e:?}");
            }
        }
    }
    true
}

/// 3b (rev 851) pure flush gate: flush ONLY after a completed submission
/// batch — the config/license gates and the spike guard return before it, so a
/// skipped submission never flushes. PURE.
fn lts_flush_after(submitted: bool) -> bool {
    submitted
}

/// 3b (rev 851): the ingest flush. `ingest_batch_complete()` is the ONLY path
/// that turns the filled batch queue into `SubmitChunks`; K3-A deleted its
/// caller, so a bridge shaper filled the queue forever and the ingestor saw
/// nothing. Side effects: enqueues the batch-complete command.
fn flush_lts_batch() {
    if let Err(e) = crate::lts2_sys::ingest_batch_complete() {
        tracing::log::warn!("Error sending message to LTS2: {e:?}");
    }
}

fn median_f32(values: &[f32]) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|left, right| left.total_cmp(right));
    let midpoint = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[midpoint])
    } else {
        Some((sorted[midpoint - 1] + sorted[midpoint]) / 2.0)
    }
}

/// Builds the Insight allow/ignore IP policy lists from an already-loaded
/// config.
///
/// PURE: reads only `config` — no I/O, no globals, no allocation beyond the
/// returned clones. Returns `(allow, ignore)` where `allow` is
/// `ip_ranges.allow_subnets` verbatim and `ignore` is
/// `ip_ranges.ignore_subnets` followed by the `[flows]` do-not-track CIDRs
/// (the v2 "Do-Not-Track Subnets" set — §`lqos-74t.31` W1), in that order.
/// Entries are never deduplicated, normalized, or reordered here: the returned
/// lists are exactly the configured order and spelling. The ingest queue drops
/// exact-string repeats within a session
/// (`lts2_client/ingestor/message_queue`), so the SHIPPED payload is the
/// first-seen SET of these lists and can be SHORTER than them. Its order is the
/// queue's drain order — reverse of the enqueue order, because `general_queue`
/// is a LIFO `pop()` drain (`general.rs add_general`) — not the configured
/// order returned here.
fn lts_ip_policy_lists(config: &lqos_config::Config) -> (Vec<String>, Vec<String>) {
    let mut ignore = config.ip_ranges.ignore_subnets.clone();
    if let Some(flows) = config.flows.as_ref() {
        ignore.extend(flows.do_not_track_cidrs().iter().cloned());
    }
    (config.ip_ranges.allow_subnets.clone(), ignore)
}

pub(crate) fn submit_throughput_stats(
    scale: f64,
    counter: u8,
    system_usage_actor: crossbeam_channel::Sender<tokio::sync::oneshot::Sender<SystemStats>>,
) {
    // Load the config
    let Ok(config) = load_config() else {
        info!("LTS submit decision: config load FAILED (no submission)");
        return;
    };
    let queue_metrics_available = queue_metrics_available(config.as_ref());

    // `lqos-74t.2.1` instrument (removal gate 2026-12-31, DRIVER-owned): the
    // submission-decision inputs, logged BEFORE any early return so a
    // never-submitting box is visible (the per-session instrument never fires
    // if the trigger/submit path bails here). Cold path: one call per collation
    // window (default 60 s, and only when the trigger fires at all).
    info!(
        "LTS submit decision: gather_stats={} bridge_analytics_active={} can_submit_long_term_stats={} license_key_present={}",
        config.long_term_stats.gather_stats,
        crate::bridge_analytics::is_active(),
        crate::lts2_sys::can_submit_long_term_stats(),
        config
            .long_term_stats
            .license_key
            .as_ref()
            .is_some_and(|k| !k.trim().is_empty()),
    );

    // Bail out if we don't have gather stats or a license key
    if !config.long_term_stats.gather_stats {
        return;
    }
    if let Some(license_key) = &config.long_term_stats.license_key {
        if license_key.trim().is_empty() {
            // There's a license key but it's empty
            return;
        }
        if license_key.trim().replace("-", "").parse::<Uuid>().is_err() {
            return; // Invalid license key format
        }
    } else {
        return;
    }

    if !crate::lts2_sys::can_submit_long_term_stats() {
        return;
    }

    // `insight-g9`: the allow/ignore policy lists are idempotent, session-level
    // registrations, so they are emitted once per submission — ABOVE the bridge
    // early return, so BOTH dataplane paths send them. This previously lived in
    // the hash-gated topology push (`submit_topology_to_lts_if_changed`), which
    // fired only on a topology change even though v2.2 sent them every tick.
    // The ingest queue drops repeats per session (`message_queue/general.rs`), so
    // a per-tick emit cannot bloat the session.
    let (allow_subnets, ignore_subnets) = lts_ip_policy_lists(config.as_ref());
    if let Err(e) = crate::lts2_sys::ip_policies(&allow_subnets, &ignore_subnets) {
        debug!("Error sending message to LTS2. {e:?}");
    }

    // 3a LTS repoint: on a bridge box every payload comes from the actor's
    // snapshot + the tree live-view (the kernel stores are never written).
    if crate::bridge_analytics::is_active() {
        // 3b (rev 851): flush the ingest batch after a completed submission
        // (the K3-A deletion orphaned `ingest_batch_complete()`; without it the
        // queue fills forever and the ingestor never receives anything). The
        // flush is skipped exactly when the bridge submission bails (the
        // config/license gates or the spike guard).
        if lts_flush_after(submit_bridge_throughput_stats(
            &config,
            scale,
            counter,
            system_usage_actor,
        )) {
            flush_lts_batch();
        }
        return;
    }

    // Gather Global Stats
    let packets_per_second = (
        THROUGHPUT_TRACKER.packets_per_second.get_down(),
        THROUGHPUT_TRACKER.packets_per_second.get_up(),
    );
    let tcp_packets_per_second = (
        THROUGHPUT_TRACKER.tcp_packets_per_second.get_down(),
        THROUGHPUT_TRACKER.tcp_packets_per_second.get_up(),
    );
    let udp_packets_per_second = (
        THROUGHPUT_TRACKER.udp_packets_per_second.get_down(),
        THROUGHPUT_TRACKER.udp_packets_per_second.get_up(),
    );
    let icmp_packets_per_second = (
        THROUGHPUT_TRACKER.icmp_packets_per_second.get_down(),
        THROUGHPUT_TRACKER.icmp_packets_per_second.get_up(),
    );
    let bits_per_second = THROUGHPUT_TRACKER.actual_bits_per_second();

    // Check that the stats haven't gone wonky and don't submit obviously bad data.
    let (down_cap_mbps, up_cap_mbps) = {
        let (down, up) = config.bandwidth_mbps();
        (down.round() as u64, up.round() as u64)
    };
    if bits_per_second.down > (down_cap_mbps * 1_000_000) {
        debug!("Spike detected - not submitting LTS");
        return; // Do not submit these stats
    }
    if bits_per_second.up > (up_cap_mbps * 1_000_000) {
        debug!("Spike detected - not submitting LTS");
        return; // Do not submit these stats
    }

    /////////////////////////////////////////////////////////////////
    // Insight Block
    if let Ok(now) = unix_now() {
        // 3b (rev 846): the shared topology push (bridge + kernel).
        submit_topology_to_lts_if_changed(now);

        // Send top-level throughput stats to LTS2
        let bytes = THROUGHPUT_TRACKER.actual_bytes_per_second.as_down_up();
        let shaped_bytes = THROUGHPUT_TRACKER
            .shaped_actual_bytes_per_second
            .as_down_up();
        let mut min_rtt = None;
        let mut max_rtt = None;
        let mut median_rtt = None;
        if let Some(rtt_data) = min_max_median_rtt() {
            min_rtt = Some(rtt_data.min);
            max_rtt = Some(rtt_data.max);
            median_rtt = Some(rtt_data.median);
        }
        let tcp_retransmits = min_max_median_tcp_retransmits();
        if crate::lts2_sys::total_throughput(crate::lts2_sys::shared_types::ShaperThroughput {
            tick: now,
            bytes_per_second_down: scale_u64_by_f64(bytes.down, scale) as i64,
            bytes_per_second_up: scale_u64_by_f64(bytes.up, scale) as i64,
            shaped_bytes_per_second_down: scale_u64_by_f64(shaped_bytes.down, scale) as i64,
            shaped_bytes_per_second_up: scale_u64_by_f64(shaped_bytes.up, scale) as i64,
            packets_down: scale_u64_by_f64(packets_per_second.0, scale) as i64,
            packets_up: scale_u64_by_f64(packets_per_second.1, scale) as i64,
            tcp_packets_down: scale_u64_by_f64(tcp_packets_per_second.0, scale) as i64,
            tcp_packets_up: scale_u64_by_f64(tcp_packets_per_second.1, scale) as i64,
            udp_packets_down: scale_u64_by_f64(udp_packets_per_second.0, scale) as i64,
            udp_packets_up: scale_u64_by_f64(udp_packets_per_second.1, scale) as i64,
            icmp_packets_down: scale_u64_by_f64(icmp_packets_per_second.0, scale) as i64,
            icmp_packets_up: scale_u64_by_f64(icmp_packets_per_second.1, scale) as i64,
            max_rtt,
            min_rtt,
            median_rtt,
            tcp_retransmits_down: tcp_retransmits.down,
            tcp_retransmits_up: tcp_retransmits.up,
            cake_marks_down: if queue_metrics_available {
                clamp_lts2_u64_to_i32("total cake_marks_down", TOTAL_QUEUE_STATS.marks.get_down())
            } else {
                0
            },
            cake_marks_up: if queue_metrics_available {
                clamp_lts2_u64_to_i32("total cake_marks_up", TOTAL_QUEUE_STATS.marks.get_up())
            } else {
                0
            },
            cake_drops_down: if queue_metrics_available {
                clamp_lts2_u64_to_i32("total cake_drops_down", TOTAL_QUEUE_STATS.drops.get_down())
            } else {
                0
            },
            cake_drops_up: if queue_metrics_available {
                clamp_lts2_u64_to_i32("total cake_drops_up", TOTAL_QUEUE_STATS.drops.get_up())
            } else {
                0
            },
        })
        .is_err()
        {
            warn!("Error sending message to LTS2.");
        }
        if let Err(e) = crate::lts2_sys::flow_count(now, live_active_flow_count()) {
            debug!("Error sending message to LTS2. {e:?}");
        }

        // Send per-circuit stats to LTS2
        // Start by combining the throughput data for each circuit as a whole
        struct CircuitThroughputTemp {
            bytes: DownUpOrder<u64>,
            packets: DownUpOrder<u64>,
            tcp_packets: DownUpOrder<u64>,
            udp_packets: DownUpOrder<u64>,
            icmp_packets: DownUpOrder<u64>,
        }

        let mut crazy_values: FxHashSet<i64> = FxHashSet::default(); // Circuits to skip because the numbers are too high
        let mut circuit_throughput: FxHashMap<i64, CircuitThroughputTemp> = FxHashMap::default();
        let mut circuit_retransmits: FxHashMap<i64, DownUpOrder<u64>> = FxHashMap::default();

        let catalog = lqos_network_devices::network_devices_catalog();
        const CRAZY_LIMIT: u64 = 8; // 8x the max bandwidth
        let mut plan_lookup: FxHashMap<i64, (u64, u64)> = FxHashMap::default();
        for device in catalog.iter_all_devices() {
            let entry = plan_lookup.entry(device.circuit_hash).or_insert((0, 0));
            entry.0 = entry
                .0
                .max(device.download_max_mbps.round() as u64 * 1_000_000 * CRAZY_LIMIT);
            entry.1 = entry
                .1
                .max(device.upload_max_mbps.round() as u64 * 1_000_000 * CRAZY_LIMIT);
        }

        THROUGHPUT_TRACKER
            .raw_data
            .lock()
            .iter()
            .filter_map(|(ip, h)| {
                let circuit_hash = resolved_circuit_hash_for_submission(&catalog, ip, h)?;
                h.actual_bytes_per_second
                    .not_zero()
                    .then_some((circuit_hash, h))
            })
            .for_each(|(circuit_hash, h)| {
                let mut crazy = false;
                if let Some((dl, ul)) = plan_lookup.get(&circuit_hash)
                    && (h.actual_bytes_per_second.down > *dl || h.actual_bytes_per_second.up > *ul)
                {
                    crazy_values.insert(circuit_hash);
                    crazy = true;
                }

                if crazy {
                    return;
                }
                if let Some(c) = circuit_throughput.get_mut(&circuit_hash) {
                    c.bytes += h.actual_bytes_per_second;
                    c.packets += h.packets_per_second;
                    c.tcp_packets += h.tcp_packets;
                    c.udp_packets += h.udp_packets;
                    c.icmp_packets += h.icmp_packets;
                } else {
                    circuit_throughput.insert(
                        circuit_hash,
                        CircuitThroughputTemp {
                            bytes: h.actual_bytes_per_second,
                            packets: h.packets_per_second,
                            tcp_packets: h.tcp_packets,
                            udp_packets: h.udp_packets,
                            icmp_packets: h.icmp_packets,
                        },
                    );
                }
            });

        THROUGHPUT_TRACKER
            .raw_data
            .lock()
            .iter()
            .filter_map(|(ip, h)| {
                let circuit_hash = resolved_circuit_hash_for_submission(&catalog, ip, h)?;
                (h.tcp_retransmits.not_zero() && !crazy_values.contains(&circuit_hash))
                    .then_some((circuit_hash, h))
            })
            .for_each(|(circuit_hash, h)| {
                if let Some(c) = circuit_retransmits.get_mut(&circuit_hash) {
                    *c += h.tcp_retransmits;
                } else {
                    circuit_retransmits.insert(circuit_hash, h.tcp_retransmits);
                }
            });

        // And now we send it
        let circuit_throughput_batch = circuit_throughput
            .into_iter()
            .map(|(k, v)| crate::lts2_sys::shared_types::CircuitThroughput {
                timestamp: now,
                circuit_hash: k,
                download_bytes: scale_u64_by_f64(v.bytes.down, scale),
                upload_bytes: scale_u64_by_f64(v.bytes.up, scale),
                packets_down: scale_u64_by_f64(v.packets.down, scale),
                packets_up: scale_u64_by_f64(v.packets.up, scale),
                tcp_packets_down: scale_u64_by_f64(v.tcp_packets.down, scale),
                tcp_packets_up: scale_u64_by_f64(v.tcp_packets.up, scale),
                udp_packets_down: scale_u64_by_f64(v.udp_packets.down, scale),
                udp_packets_up: scale_u64_by_f64(v.udp_packets.up, scale),
                icmp_packets_down: scale_u64_by_f64(v.icmp_packets.down, scale),
                icmp_packets_up: scale_u64_by_f64(v.icmp_packets.up, scale),
            })
            .collect::<Vec<_>>();
        if crate::lts2_sys::circuit_throughput(&circuit_throughput_batch).is_err() {
            warn!("Error sending message to LTS2.");
        }

        let circuit_retransmits_batch = circuit_retransmits
            .into_iter()
            .map(|(k, v)| crate::lts2_sys::shared_types::CircuitRetransmits {
                timestamp: now,
                circuit_hash: k,
                tcp_retransmits_down: clamp_lts2_u64_to_u32("circuit tcp_retransmits_down", v.down),
                tcp_retransmits_up: clamp_lts2_u64_to_u32("circuit tcp_retransmits_up", v.up),
            })
            .collect::<Vec<_>>();
        if crate::lts2_sys::circuit_retransmits(&circuit_retransmits_batch).is_err() {
            warn!("Error sending message to LTS2.");
        }

        let circuit_rtt_snapshot = CIRCUIT_RTT_BUFFERS.load();
        let circuit_rtt_batch = circuit_rtt_snapshot
            .iter()
            .filter(|(circuit_hash, _)| !crazy_values.contains(circuit_hash))
            .filter_map(|(circuit_hash, rtt_buffer)| {
                let download = rtt_buffer
                    .median_new_data(FlowbeeEffectiveDirection::Download)
                    .as_nanos();
                let upload = rtt_buffer
                    .median_new_data(FlowbeeEffectiveDirection::Upload)
                    .as_nanos();

                let median_nanos = match (download, upload) {
                    (0, 0) => return None,
                    (d, 0) => d,
                    (0, u) => u,
                    (d, u) => d.saturating_add(u) / 2,
                };

                Some(crate::lts2_sys::shared_types::CircuitRtt {
                    timestamp: now,
                    circuit_hash: *circuit_hash,
                    median_rtt: lts2_rtt_millis_from_nanos("circuit median", median_nanos),
                })
            })
            .collect::<Vec<_>>();
        if crate::lts2_sys::circuit_rtt(&circuit_rtt_batch).is_err() {
            warn!("Error sending message to LTS2.");
        }

        // Per host CAKE stats
        let mut cake_drops: Vec<CircuitCakeDrops> = Vec::new();
        let mut cake_marks: Vec<CircuitCakeMarks> = Vec::new();
        if queue_metrics_available {
            ALL_QUEUE_SUMMARY.iterate_queues(|circuit_hash, drops, marks| {
                if drops.not_zero() {
                    cake_drops.push(CircuitCakeDrops {
                        timestamp: now,
                        circuit_hash,
                        cake_drops_down: clamp_lts2_u64_to_u32(
                            "circuit cake_drops_down",
                            drops.get_down(),
                        ),
                        cake_drops_up: clamp_lts2_u64_to_u32(
                            "circuit cake_drops_up",
                            drops.get_up(),
                        ),
                    });
                }
                if marks.not_zero() {
                    cake_marks.push(CircuitCakeMarks {
                        timestamp: now,
                        circuit_hash,
                        cake_marks_down: clamp_lts2_u64_to_u32(
                            "circuit cake_marks_down",
                            marks.get_down(),
                        ),
                        cake_marks_up: clamp_lts2_u64_to_u32(
                            "circuit cake_marks_up",
                            marks.get_up(),
                        ),
                    });
                }
            });
        }
        if !cake_drops.is_empty() && crate::lts2_sys::circuit_cake_drops(&cake_drops).is_err() {
            warn!("Error sending message to LTS2.");
        }
        if !cake_marks.is_empty() && crate::lts2_sys::circuit_cake_marks(&cake_marks).is_err() {
            warn!("Error sending message to LTS2.");
        }

        // Network tree stats
        let tree = lqos_network_devices::with_network_json_read(|net_json| {
            net_json.get_nodes_when_ready().clone()
        });
        let mut site_throughput: Vec<crate::lts2_sys::shared_types::SiteThroughput> = Vec::new();
        let mut site_retransmits: Vec<crate::lts2_sys::shared_types::SiteRetransmits> = Vec::new();
        let mut site_rtt: Vec<crate::lts2_sys::shared_types::SiteRtt> = Vec::new();
        let mut site_cake_drops: Vec<crate::lts2_sys::shared_types::SiteCakeDrops> = Vec::new();
        let mut site_cake_marks: Vec<crate::lts2_sys::shared_types::SiteCakeMarks> = Vec::new();
        tree.iter().for_each(|node| {
            let site_hash = hash_to_i64(&node.name);
            if node.current_throughput.not_zero() {
                site_throughput.push(crate::lts2_sys::shared_types::SiteThroughput {
                    timestamp: now,
                    site_hash,
                    download_bytes: scale_u64_by_f64(node.current_throughput.down, scale),
                    upload_bytes: scale_u64_by_f64(node.current_throughput.up, scale),
                    packets_down: scale_u64_by_f64(node.current_packets.down, scale),
                    packets_up: scale_u64_by_f64(node.current_packets.up, scale),
                    packets_tcp_down: scale_u64_by_f64(node.current_tcp_packets.down, scale),
                    packets_tcp_up: scale_u64_by_f64(node.current_tcp_packets.up, scale),
                    packets_udp_down: scale_u64_by_f64(node.current_udp_packets.down, scale),
                    packets_udp_up: scale_u64_by_f64(node.current_udp_packets.up, scale),
                    packets_icmp_down: scale_u64_by_f64(node.current_icmp_packets.down, scale),
                    packets_icmp_up: scale_u64_by_f64(node.current_icmp_packets.up, scale),
                });
            }
            if node.current_tcp_retransmits.not_zero() {
                site_retransmits.push(crate::lts2_sys::shared_types::SiteRetransmits {
                    timestamp: now,
                    site_hash,
                    tcp_retransmits_down: clamp_lts2_u64_to_u32(
                        "site tcp_retransmits_down",
                        node.current_tcp_retransmits.down,
                    ),
                    tcp_retransmits_up: clamp_lts2_u64_to_u32(
                        "site tcp_retransmits_up",
                        node.current_tcp_retransmits.up,
                    ),
                });
            }
            if queue_metrics_available && node.current_drops.not_zero() {
                site_cake_drops.push(crate::lts2_sys::shared_types::SiteCakeDrops {
                    timestamp: now,
                    site_hash,
                    cake_drops_down: clamp_lts2_u64_to_u32(
                        "site cake_drops_down",
                        node.current_drops.get_down(),
                    ),
                    cake_drops_up: clamp_lts2_u64_to_u32(
                        "site cake_drops_up",
                        node.current_drops.get_up(),
                    ),
                });
            }
            if queue_metrics_available && node.current_marks.not_zero() {
                site_cake_marks.push(crate::lts2_sys::shared_types::SiteCakeMarks {
                    timestamp: now,
                    site_hash,
                    cake_marks_down: clamp_lts2_u64_to_u32(
                        "site cake_marks_down",
                        node.current_marks.get_down(),
                    ),
                    cake_marks_up: clamp_lts2_u64_to_u32(
                        "site cake_marks_up",
                        node.current_marks.get_up(),
                    ),
                });
            }
            let download = node
                .rtt_buffer
                .median_new_data(FlowbeeEffectiveDirection::Download)
                .as_nanos();
            let upload = node
                .rtt_buffer
                .median_new_data(FlowbeeEffectiveDirection::Upload)
                .as_nanos();
            let median_nanos = match (download, upload) {
                (0, 0) => None,
                (d, 0) => Some(d),
                (0, u) => Some(u),
                (d, u) => Some(d.saturating_add(u) / 2),
            };

            if let Some(median_nanos) = median_nanos {
                site_rtt.push(crate::lts2_sys::shared_types::SiteRtt {
                    timestamp: now,
                    site_hash,
                    median_rtt: lts2_rtt_millis_from_nanos("site median", median_nanos),
                });
            }
        });
        if !site_throughput.is_empty()
            && crate::lts2_sys::site_throughput(&site_throughput).is_err()
        {
            warn!("Error sending message to LTS2.");
        }
        if !site_retransmits.is_empty()
            && crate::lts2_sys::site_retransmits(&site_retransmits).is_err()
        {
            warn!("Error sending message to LTS2.");
        }
        if !site_rtt.is_empty() && crate::lts2_sys::site_rtt(&site_rtt).is_err() {
            warn!("Error sending message to LTS2.");
        }
        if queue_metrics_available
            && !site_cake_drops.is_empty()
            && crate::lts2_sys::site_cake_drops(&site_cake_drops).is_err()
        {
            warn!("Error sending message to LTS2.");
        }
        if queue_metrics_available
            && !site_cake_marks.is_empty()
            && crate::lts2_sys::site_cake_marks(&site_cake_marks).is_err()
        {
            warn!("Error sending message to LTS2.");
        }

        // Shaper utilization
        if counter.is_multiple_of(60) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if system_usage_actor.send(tx).is_ok()
                && let Ok(reply) = rx.blocking_recv()
            {
                let (avg_cpu, peak_cpu) = cpu_utilization_summary(&reply.cpu_usage);
                let memory = reply.ram_used as f32 / reply.total_ram as f32;

                if let Err(e) = crate::lts2_sys::shaper_utilization(now, avg_cpu, peak_cpu, memory)
                {
                    warn!("Error sending message to LTS2: {e:?}");
                }
            }
        }
    }
}

fn ip4_to_bytes(ip: (Ipv4Addr, u32)) -> ([u8; 4], u8) {
    let bytes = ip.0.octets();
    (bytes, ip.1 as u8)
}

fn ip6_to_bytes(ip: (Ipv6Addr, u32)) -> ([u8; 16], u8) {
    let bytes = ip.0.octets();
    (bytes, ip.1 as u8)
}

/// Calculates a hash of the combination of the Insight logical topology tree and shaped devices.
///
/// This intentionally uses the Insight-only logical topology export rather than any
/// runtime-effective topology or local compatibility tree.
fn combined_devices_network_hash() -> anyhow::Result<i64> {
    let cfg = load_config()?;

    let nj_as_string = load_insight_logical_network_json()?;
    // Phase C S4: the compiled import is the ONE source.
    let topology_import = TopologyImportFile::load(cfg.as_ref())?
        .ok_or_else(|| anyhow::anyhow!("topology_import.json does not exist"))?;
    let sd_as_string = serde_json::to_string(
        &topology_import
            .into_imported_bundle()
            .shaped_devices
            .devices,
    )?;
    let dynamic_snapshot = lqos_network_devices::dynamic_circuits_snapshot();
    let mut dynamic_devices: Vec<ShapedDevice> = dynamic_snapshot
        .iter()
        .map(|circuit| circuit.shaped.clone())
        .collect();
    dynamic_devices.sort_by(|a, b| {
        (
            a.circuit_id.trim().to_ascii_lowercase(),
            a.device_id.trim().to_ascii_lowercase(),
        )
            .cmp(&(
                b.circuit_id.trim().to_ascii_lowercase(),
                b.device_id.trim().to_ascii_lowercase(),
            ))
    });
    let dynamic_as_string = serde_json::to_string(&dynamic_devices)?;

    let combined = format!("{}\n{}\n{}", nj_as_string, sd_as_string, dynamic_as_string);
    let hash = hash_to_i64(&combined);

    Ok(hash)
}

fn lts2_needs_shaped_devices() -> bool {
    let stored_hash = LTS2_HASH.load(std::sync::atomic::Ordering::Relaxed);
    let new_hash = combined_devices_network_hash().unwrap_or(-1);
    tracing::debug!("Stored Hash: {}, New Hash: {}", stored_hash, new_hash);
    LTS2_HASH.store(new_hash, std::sync::atomic::Ordering::Relaxed);
    topology_hash_changed(stored_hash, new_hash)
}

/// 3b (rev 846) pure gate: the topology push fires ONLY when the combined
/// devices/network hash changed — never a per-tick resend. PURE.
fn topology_hash_changed(stored_hash: i64, new_hash: i64) -> bool {
    stored_hash != new_hash
}

static LTS2_HASH: AtomicI64 = AtomicI64::new(0);

/// 3b (rev 846): push the Insight topology (`network_tree` and
/// `shaped_devices`) when the combined devices/network hash changed. Shared by
/// the kernel AND bridge LTS paths: the bridge path used to return before the
/// kernel-only topology block, so a bridge shaper never registered with the
/// ingestor (0 time-series rows, empty Traffic Overview history) while the live
/// gateway still rendered. The hash gate makes this a no-op on unchanged
/// collation ticks. Returns whether it fired.
fn submit_topology_to_lts_if_changed(now: u64) -> bool {
    if !lts2_needs_shaped_devices() {
        return false;
    }
    tracing::info!("Sending topology to Insight");
    // Send the topology tree
    match load_insight_logical_network_json() {
        Err(err) => warn!("Unable to load Insight logical topology JSON. {err:?}"),
        Ok(raw_string) => {
            // Phase D: the DEBUG artifact is written HERE, at the explicit
            // "send topology to Insight" act — not from the load path.
            if let Ok(config) = load_config()
                && let Err(err) =
                    write_insight_topology_debug_snapshot(config.as_ref(), &raw_string)
            {
                warn!(
                    "Unable to write Insight topology debug snapshot {}: {err:?}",
                    insight_topology_debug_path(config.as_ref()).display()
                );
            }
            match serde_json::from_str::<RawNetJs>(&raw_string) {
                Err(e) => warn!("Unable to parse Insight logical topology JSON. {e:?}"),
                Ok(json) => {
                    let lts2_format: Vec<_> = json.iter().map(|(k, v)| v.to_lts2(k)).collect();
                    if let Ok(bytes) = serde_cbor::to_vec(&lts2_format)
                        && let Err(e) = crate::lts2_sys::network_tree(now, &bytes)
                    {
                        warn!("Error sending message to Insight. {e:?}");
                    }
                }
            }
        }
    }

    // Send the shaped devices
    if let Ok(shaped_devices) = load_local_shaped_devices() {
        let mut circuit_map: FxHashMap<String, Lts2Circuit> = FxHashMap::default();
        for device in shaped_devices.into_iter() {
            if let Some(circuit) = circuit_map.get_mut(&device.circuit_id) {
                circuit.devices.push(Lts2Device {
                    device_hash: device.device_hash,
                    device_id: device.device_id,
                    device_name: device.device_name,
                    mac: device.mac,
                    ipv4: device.ipv4.into_iter().map(ip4_to_bytes).collect(),
                    ipv6: device.ipv6.into_iter().map(ip6_to_bytes).collect(),
                    comment: device.comment,
                })
            } else {
                let circuit_hash = device.circuit_hash;
                circuit_map.insert(
                    device.circuit_id.clone(),
                    Lts2Circuit {
                        circuit_id: device.circuit_id,
                        circuit_name: device.circuit_name,
                        circuit_hash,
                        download_min_mbps: rate_for_submission(device.download_min_mbps),
                        upload_min_mbps: rate_for_submission(device.upload_min_mbps),
                        download_max_mbps: rate_for_submission(device.download_max_mbps),
                        upload_max_mbps: rate_for_submission(device.upload_max_mbps),
                        download_min_mbps_exact: Some(device.download_min_mbps),
                        upload_min_mbps_exact: Some(device.upload_min_mbps),
                        download_max_mbps_exact: Some(device.download_max_mbps),
                        upload_max_mbps_exact: Some(device.upload_max_mbps),
                        parent_node: device.parent_hash,
                        parent_node_name: Some(device.parent_node),
                        devices: vec![Lts2Device {
                            device_hash: device.device_hash,
                            device_id: device.device_id,
                            device_name: device.device_name,
                            mac: device.mac,
                            ipv4: device.ipv4.into_iter().map(ip4_to_bytes).collect(),
                            ipv6: device.ipv6.into_iter().map(ip6_to_bytes).collect(),
                            comment: device.comment,
                        }],
                    },
                );
            }
        }
        let devices_as_vec: Vec<Lts2Circuit> = circuit_map.into_values().collect();
        if let Ok(bytes) = serde_cbor::to_vec(&devices_as_vec)
            && crate::lts2_sys::shaped_devices(now, &bytes).is_err()
        {
            warn!("Error sending message to LTS2.");
        }
    }

    true
}

/// Loads the local-only (not Insight) Shaped Devices for
/// transmission to Insight
fn load_local_shaped_devices() -> anyhow::Result<Vec<ShapedDevice>> {
    let cfg = load_config()?;
    let dynamic_snapshot = lqos_network_devices::dynamic_circuits_snapshot();
    // Phase C S4: the compiled import is the ONE source.
    let topology_import = TopologyImportFile::load(cfg.as_ref())?
        .ok_or_else(|| anyhow::anyhow!("topology_import.json does not exist"))?;
    let mut devices = topology_import
        .into_imported_bundle()
        .shaped_devices
        .devices;
    devices.extend(
        dynamic_snapshot
            .iter()
            .map(|circuit| circuit.shaped.clone()),
    );
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::throughput_tracker::throughput_entry::ThroughputEntry;
    use lqos_bus::TcHandle;
    use lqos_config::{ConfigShapedDevices, QueueMode, ShapedDevice};
    use lqos_network_devices::{NetworkDevicesCatalog, ShapedDevicesCatalog};
    use lqos_utils::XdpIpAddress;
    use lqos_utils::qoo::QoqScores;
    use lqos_utils::units::DownUpOrder;
    use std::net::Ipv4Addr;
    use std::sync::Arc;

    #[test]
    fn test_rate_for_submission_small_rates() {
        // Small fractional rates should round up to 1
        assert_eq!(rate_for_submission(0.1), 1);
        assert_eq!(rate_for_submission(0.5), 1);
        assert_eq!(rate_for_submission(0.9), 1);
    }

    #[test]
    fn test_rate_for_submission_edge_case_one() {
        // Exactly 1.0 should stay 1
        assert_eq!(rate_for_submission(1.0), 1);
    }

    #[test]
    fn test_rate_for_submission_normal_rates() {
        // Normal rates should round to nearest integer
        assert_eq!(rate_for_submission(1.1), 1);
        assert_eq!(rate_for_submission(1.4), 1);
        assert_eq!(rate_for_submission(1.5), 2);
        assert_eq!(rate_for_submission(1.6), 2);
        assert_eq!(rate_for_submission(2.3), 2);
        assert_eq!(rate_for_submission(2.7), 3);
    }

    #[test]
    fn test_rate_for_submission_large_rates() {
        // Large rates should round normally
        assert_eq!(rate_for_submission(100.4), 100);
        assert_eq!(rate_for_submission(100.5), 101);
        assert_eq!(rate_for_submission(1000.2), 1000);
        assert_eq!(rate_for_submission(1000.8), 1001);
    }

    /// `system_stats` samples are per-core percentages: an empty sample set
    /// reads as zero rather than NaN.
    #[test]
    fn cpu_utilization_summary_empty_is_zero() {
        assert_eq!(cpu_utilization_summary(&[]), (0.0, 0.0));
    }

    /// Average is the mean across cores, peak is the busiest core. A single
    /// sampled core reports its own percent for both.
    #[test]
    fn cpu_utilization_summary_averages_and_peaks() {
        assert_eq!(cpu_utilization_summary(&[10, 90, 50]), (50.0, 90.0));
        assert_eq!(cpu_utilization_summary(&[73]), (73.0, 73.0));
    }

    /// The `peak_cpu` defect this replaces summed the cores: two half-busy
    /// cores must report a 50% peak (one busiest core), not 100%.
    #[test]
    fn cpu_utilization_summary_peak_is_not_a_sum() {
        assert_eq!(cpu_utilization_summary(&[50, 50]), (50.0, 50.0));
    }

    /// `lqos-74t.56` step-1: the trace's site classification must accept the
    /// runtime store's LOWERCASE kind (and any case), so a real site is counted
    /// as a site and never misrouted to the non-site arm.
    #[test]
    fn site_kind_classification_is_case_insensitive() {
        for kind in ["site", "Site", "SITE", "sItE"] {
            assert!(is_site_kind(Some(kind)), "{kind:?} must classify as a site");
        }
        for kind in ["ap", "AP", "circuit", "Circuit", "router", ""] {
            assert!(
                !is_site_kind(Some(kind)),
                "{kind:?} must NOT classify as a site"
            );
        }
        assert!(!is_site_kind(None), "a missing kind is not a site");
    }

    #[test]
    fn test_rate_for_submission_clamps_non_finite_and_huge_rates() {
        assert_eq!(rate_for_submission(f32::NAN), 1);
        assert_eq!(rate_for_submission(f32::INFINITY), u32::MAX);
        assert_eq!(rate_for_submission(f32::NEG_INFINITY), 1);
        assert_eq!(rate_for_submission(u32::MAX as f32), u32::MAX);
    }

    #[test]
    fn test_rate_for_submission_prevents_zero() {
        // Should never return 0, even for very small inputs
        assert_eq!(rate_for_submission(0.01), 1);
        assert_eq!(rate_for_submission(0.001), 1);
    }

    #[test]
    fn test_rate_for_submission_preserves_integers() {
        // Integer inputs should be preserved exactly
        assert_eq!(rate_for_submission(5.0), 5);
        assert_eq!(rate_for_submission(10.0), 10);
        assert_eq!(rate_for_submission(100.0), 100);
    }

    #[test]
    fn lts2_u64_to_u32_clamps_protocol_limited_fields() {
        assert_eq!(clamp_lts2_u64_to_u32("test", u64::from(u32::MAX)), u32::MAX);
        assert_eq!(
            clamp_lts2_u64_to_u32("test", u64::from(u32::MAX) + 1),
            u32::MAX
        );
    }

    #[test]
    fn lts2_u64_to_i32_clamps_protocol_limited_fields() {
        assert_eq!(
            clamp_lts2_u64_to_i32("test", u64::try_from(i32::MAX).unwrap()),
            i32::MAX
        );
        assert_eq!(
            clamp_lts2_u64_to_i32("test", u64::try_from(i32::MAX).unwrap() + 1),
            i32::MAX
        );
    }

    #[test]
    fn lts2_rtt_millis_keeps_large_values_finite() {
        assert_eq!(lts2_rtt_millis_from_nanos("test", 1_500_000), 1.5);
        let millis = lts2_rtt_millis_from_nanos("test", u64::MAX);
        assert!(millis.is_finite());
        assert!(millis > 1.0e13);
    }

    #[test]
    fn queue_metrics_disabled_in_observe_mode() {
        let mut config = lqos_config::Config::default();
        config.queues.set_queue_mode(QueueMode::Observe);
        assert!(!queue_metrics_available(&config));
    }

    #[test]
    fn resolved_circuit_hash_falls_back_to_ip_lookup() {
        let mut shaped = ConfigShapedDevices::default();
        shaped.replace_with_new_data(vec![ShapedDevice {
            circuit_id: "circuit-1".to_string(),
            circuit_name: "Circuit Alpha".to_string(),
            device_id: "device-1".to_string(),
            parent_node: "Parent-A".to_string(),
            ipv4: vec![(Ipv4Addr::new(192, 168, 1, 10), 32)],
            circuit_hash: hash_to_i64("circuit-1"),
            device_hash: hash_to_i64("device-1"),
            ..Default::default()
        }]);
        let shaped_catalog = ShapedDevicesCatalog::from_shaped_devices(Arc::new(shaped));
        let catalog = NetworkDevicesCatalog::from_snapshots(shaped_catalog, Arc::new(Vec::new()));
        let ip = XdpIpAddress::from_ip("192.168.1.10".parse().expect("test IP should parse"));
        let entry = ThroughputEntry {
            circuit_id: Some("circuit-1".to_string()),
            circuit_hash: None,
            device_hash: None,
            network_json_parents: None,
            first_cycle: 0,
            most_recent_cycle: 0,
            bytes: DownUpOrder::zeroed(),
            actual_bytes: DownUpOrder::zeroed(),
            packets: DownUpOrder::zeroed(),
            tcp_packets: DownUpOrder::zeroed(),
            udp_packets: DownUpOrder::zeroed(),
            icmp_packets: DownUpOrder::zeroed(),
            prev_bytes: DownUpOrder::zeroed(),
            prev_actual_bytes: DownUpOrder::zeroed(),
            prev_packets: DownUpOrder::zeroed(),
            prev_tcp_packets: DownUpOrder::zeroed(),
            prev_udp_packets: DownUpOrder::zeroed(),
            prev_icmp_packets: DownUpOrder::zeroed(),
            bytes_per_second: DownUpOrder::zeroed(),
            actual_bytes_per_second: DownUpOrder::zeroed(),
            packets_per_second: DownUpOrder::zeroed(),
            tc_handle: TcHandle::from_u32(0),
            rtt_buffer: Default::default(),
            recent_rtt_data: [crate::throughput_tracker::flow_data::RttData::from_nanos(0); 60],
            last_fresh_rtt_data_cycle: 0,
            last_seen: 0,
            tcp_retransmits: DownUpOrder::zeroed(),
            tcp_retransmit_packets: DownUpOrder::zeroed(),
            qoq: QoqScores::default(),
        };

        let circuit_hash = resolved_circuit_hash_for_submission(&catalog, &ip, &entry);

        assert_eq!(circuit_hash, Some(hash_to_i64("circuit-1")));
    }

    /// 3b DEFECT 2 (rev 840) regression: loaded ingress DEMAND above the cap
    /// (1.11 Gbps actual vs 200 Mbps shaped on a 1 Gbps link) must still
    /// submit; only shaped corruption above the cap trips the guard.
    #[test]
    fn bridge_spike_guard_ignores_ingress_demand_and_catches_shaped_corruption() {
        // The rig case: ~1.11 Gbps ingress demand, ~200 Mbps shaped, 1 Gbps cap.
        assert!(
            !bridge_spike_guard(24_993_125, 0, 1_000, 1_000),
            "loaded ingress demand must not suppress the submission"
        );
        // Shaped at exactly the cap stays clean.
        assert!(
            !bridge_spike_guard(125_000_000, 0, 1_000, 1_000),
            "shaped at the cap is not a spike"
        );
        // Shaped above the cap is impossible by construction — corruption.
        assert!(
            bridge_spike_guard(200_000_000, 0, 1_000, 1_000),
            "shaped above the cap trips the guard"
        );
        assert!(bridge_spike_guard(0, 200_000_000, 1_000, 1_000));
    }

    /// `insight-g6` (review round 2): the bridge row's packet TOTAL and
    /// UDP/ICMP splits come from the bridge's own SENT series — the total from
    /// the by-IP sent fold (never the pre-shaper enqueued fold), the splits
    /// from the per-protocol sent buckets. `tcp_packets` is the
    /// passed-through retransmit-DENOMINATOR fold, which is a per-poll COUNT
    /// (both directions in `down`), not a rate: it is asserted as a verbatim
    /// pass-through and deliberately NOT bounded against the SENT columns.
    #[test]
    fn bridge_packet_fields_read_the_sent_series_and_pass_the_tcp_denominator_through() {
        use crate::bridge_analytics::{BridgeStatsSnapshot, IpLiveRow, ProtocolPacketRates};
        use std::net::IpAddr;

        let mut snapshot = BridgeStatsSnapshot {
            protocol_packets_per_second: ProtocolPacketRates {
                tcp: DownUpOrder::new(1_200, 250),
                udp: DownUpOrder::new(600, 200),
                icmp: DownUpOrder::new(150, 100),
            },
            ..BridgeStatsSnapshot::default()
        };
        snapshot.by_ip.insert(
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpLiveRow {
                packets_sent_per_second: DownUpOrder::new(1_500, 450),
                // A DIFFERENT series (pre-shaper enqueued demand): these fields
                // must never read it.
                packets_per_second: DownUpOrder::new(9_000, 9_000),
                ..IpLiveRow::default()
            },
        );
        snapshot.by_ip.insert(
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2)),
            IpLiveRow {
                packets_sent_per_second: DownUpOrder::new(500, 150),
                ..IpLiveRow::default()
            },
        );

        // The denominator fold is not the protocol TCP bucket and not a rate:
        // both directions arrive folded into `down`.
        let tcp_denominator = DownUpOrder::new(40, 0);
        let fields = bridge_packet_fields(&snapshot, tcp_denominator, 1.0);

        assert_eq!(
            fields.packets,
            DownUpOrder::new(2_000, 600),
            "the total is the SENT fold (1500+500 / 450+150), not the enqueued fold"
        );
        assert_eq!(fields.udp_packets, DownUpOrder::new(600, 200));
        assert_eq!(fields.icmp_packets, DownUpOrder::new(150, 100));
        assert_eq!(
            fields.tcp_packets, tcp_denominator,
            "tcp is the passed-through denominator fold, per-poll and down-folded"
        );
        assert_ne!(
            fields.tcp_packets, snapshot.protocol_packets_per_second.tcp,
            "the per-flow TCP bucket must never replace the denominator"
        );

        let idle =
            bridge_packet_fields(&BridgeStatsSnapshot::default(), DownUpOrder::new(0, 0), 1.0);
        assert_eq!(idle.udp_packets, DownUpOrder::new(0, 0));
        assert_eq!(idle.icmp_packets, DownUpOrder::new(0, 0));
        assert_eq!(idle.tcp_packets, DownUpOrder::new(0, 0));
    }

    /// `insight-g13`/`insight-g24` (REV-T1): the emitted `CircuitThroughput` row
    /// carries the circuit's SENT pps in `packets_down/up` (scaled like the byte
    /// columns), the per-poll retransmit denominator in `tcp_packets_*`, and the
    /// per-protocol split in `udp_packets_*`/`icmp_packets_*`. Reverting either
    /// packet field to `0` fails its assertion.
    #[test]
    fn bridge_circuit_throughput_row_ships_the_circuit_packet_rate() {
        use lqos_utils::units::TcpRetransmitSample;

        let row = CircuitLiveRow {
            shaped_bytes_per_second: DownUpOrder::new(1_250, 625),
            sent_packets_per_second: DownUpOrder::new(900, 120),
            udp_packets_per_second: DownUpOrder::new(90, 12),
            icmp_packets_per_second: DownUpOrder::new(9, 3),
            tcp_retransmit_sample: DownUpOrder {
                down: TcpRetransmitSample::new(3, 40),
                up: TcpRetransmitSample::new(3, 40),
            },
            ..Default::default()
        };

        let emitted = bridge_circuit_throughput_row(7, 42, &row, 2.0);
        assert_eq!(emitted.timestamp, 7);
        assert_eq!(emitted.circuit_hash, 42);
        assert_eq!(emitted.download_bytes, 2_500, "bytes take the same scale");
        assert_eq!(emitted.upload_bytes, 1_250);
        assert_eq!(
            (emitted.packets_down, emitted.packets_up),
            (1_800, 240),
            "the circuit's SENT pps (900/120) x scale 2 — non-zero, never a literal 0"
        );
        assert_eq!(
            (emitted.tcp_packets_down, emitted.tcp_packets_up),
            (80, 80),
            "the per-poll retransmit denominator (40) x scale 2, unchanged in kind"
        );
        assert_eq!(
            (emitted.udp_packets_down, emitted.udp_packets_up),
            (180, 24),
            "the circuit's UDP SENT split (90/12) x scale 2, PER DIRECTION"
        );
        assert_eq!(
            (emitted.icmp_packets_down, emitted.icmp_packets_up),
            (18, 6),
            "the circuit's ICMP SENT split (9/3) x scale 2"
        );

        // A pre-split bridge frame carries no UDP/ICMP counters at all: the
        // default row must emit zeros, never a fabricated split.
        let pre_split = bridge_circuit_throughput_row(7, 43, &CircuitLiveRow::default(), 2.0);
        assert_eq!(
            (
                pre_split.udp_packets_down,
                pre_split.udp_packets_up,
                pre_split.icmp_packets_down,
                pre_split.icmp_packets_up,
            ),
            (0, 0, 0, 0),
            "no wire counters => zero split"
        );
    }

    /// `insight-g13`/`insight-g24` (REV-T1): the emitted `SiteThroughput` row
    /// carries the node's packet rollup and its per-protocol split. The input is
    /// built through `build_tree_live_view`, so the `current_packets` /
    /// `current_udp_packets` / `current_icmp_packets` → payload wiring is what is
    /// under test (a hand-built view would pass with the rollup deleted).
    /// Reverting any packet field to `0` fails its assertion.
    #[test]
    fn bridge_site_throughput_row_ships_the_tree_packet_rollup() {
        use crate::bridge_analytics::tree_fixtures::{
            hold_network_json_lock, store_node, write_store_nodes,
        };
        use lqos_utils::units::TcpRetransmitSample;

        let _network = hold_network_json_lock();
        let _store = write_store_nodes(vec![
            store_node("Root", vec![], None),
            store_node("site", vec![0, 1], Some(0)),
        ]);
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c1".to_string(), "site".to_string());
        let mut joined = FxHashMap::default();
        joined.insert(
            "c1".to_string(),
            CircuitLiveRow {
                shaped_bytes_per_second: DownUpOrder::new(1_250, 625),
                sent_packets_per_second: DownUpOrder::new(900, 120),
                udp_packets_per_second: DownUpOrder::new(90, 12),
                icmp_packets_per_second: DownUpOrder::new(9, 3),
                tcp_retransmit_sample: DownUpOrder {
                    down: TcpRetransmitSample::new(3, 40),
                    up: TcpRetransmitSample::new(3, 40),
                },
                ..Default::default()
            },
        );
        let view = crate::bridge_analytics::build_tree_live_view_for_tests(&joined, &parents);
        assert_eq!(view.unmatched_circuits, 0, "the fixture's parent resolves");

        let site_idx = 1; // Fixture order: Root is 0, "site" is 1.
        // REV-T1: the SAME helper the production call site uses — not a
        // re-typed map lookup that could drift from it.
        let series = site_packet_series(&view, site_idx);
        assert_eq!(
            (series.sent, series.udp, series.icmp),
            (
                DownUpOrder::new(900, 120),
                DownUpOrder::new(90, 12),
                DownUpOrder::new(9, 3)
            ),
            "the helper reads the site's SENT window and its protocol split"
        );
        assert_eq!(
            series.tcp,
            DownUpOrder::new(40, 40),
            "the helper reads the per-poll denominator from the same view entry"
        );
        let emitted = bridge_site_throughput_row(
            7,
            99,
            *view.current_throughput.get(&site_idx).expect("site rate"),
            series,
            2.0,
        );
        assert_eq!(emitted.timestamp, 7);
        assert_eq!(emitted.site_hash, 99);
        assert_eq!(emitted.download_bytes, 2_500);
        assert_eq!(emitted.upload_bytes, 1_250);
        assert_eq!(
            (emitted.packets_down, emitted.packets_up),
            (1_800, 240),
            "the tree-rolled SENT pps (900/120) x scale 2 — the wiring under test"
        );
        assert_eq!(
            (emitted.packets_tcp_down, emitted.packets_tcp_up),
            (80, 80),
            "the per-poll denominator the rollup carried (40) x scale 2"
        );
        assert_eq!(
            (emitted.packets_udp_down, emitted.packets_udp_up),
            (180, 24),
            "the tree-rolled UDP split (90/12) x scale 2"
        );
        assert_eq!(
            (emitted.packets_icmp_down, emitted.packets_icmp_up),
            (18, 6),
            "the tree-rolled ICMP split (9/3) x scale 2"
        );

        // A node absent from the view emits zeros, never a fabricated rate.
        let absent = bridge_site_throughput_row(
            7,
            98,
            DownUpOrder::new(1, 1),
            site_packet_series(&view, usize::MAX),
            1.0,
        );
        assert_eq!((absent.packets_down, absent.packets_up), (0, 0));
        assert_eq!(
            (
                absent.packets_udp_down,
                absent.packets_udp_up,
                absent.packets_icmp_down
            ),
            (0, 0, 0),
            "an absent node's protocol split is zero, never fabricated"
        );
    }

    /// `insight-g5`: the join from the queue summary's `hash_to_i64(circuit_id)`
    /// key through `circuit_parent_node_by_id` onto node indexes — the wiring the
    /// site emit depends on. A circuit whose parent is not a node in this tree,
    /// and a queue row for an unknown circuit, are both dropped.
    #[test]
    fn site_cake_join_resolves_circuits_through_their_parent_node() {
        let node_names = ["root", "region", "ap", "leaf", "sibling"];
        let mut circuit_parents: FxHashMap<String, String> = FxHashMap::default();
        circuit_parents.insert("c1".to_string(), "leaf".to_string());
        circuit_parents.insert("c2".to_string(), "sibling".to_string());
        circuit_parents.insert("c3".to_string(), "no-such-node".to_string());
        let c1 = (
            hash_to_i64("c1"),
            DownUpOrder::new(10, 1),
            DownUpOrder::new(4, 2),
        );
        let c2 = (
            hash_to_i64("c2"),
            DownUpOrder::new(2, 2),
            DownUpOrder::zeroed(),
        );
        let orphan_parent = (
            hash_to_i64("c3"),
            DownUpOrder::new(9, 9),
            DownUpOrder::new(9, 9),
        );
        let unknown_circuit = (
            hash_to_i64("c-not-in-the-catalog"),
            DownUpOrder::new(7, 7),
            DownUpOrder::new(7, 7),
        );

        let deltas = circuit_deltas_by_node(
            &node_names,
            &circuit_parents,
            &[c1, c2, orphan_parent, unknown_circuit],
        );

        assert_eq!(
            deltas,
            vec![(3usize, c1.1, c1.2), (4usize, c2.1, c2.2)],
            "c1 -> leaf (3), c2 -> sibling (4); the orphaned parent and the unknown circuit contribute nothing"
        );
    }

    /// `insight-g5`: the per-site CAKE rows are a DESCENDANT ROLLUP — a circuit's
    /// queue-interval drops/marks land on its own node AND every ancestor, each
    /// level carrying the exact sum, and a sibling branch stays untouched.
    #[test]
    fn site_cake_rollup_sums_descendants_and_never_leaks_to_a_sibling() {
        // root(0) -> region(1) -> ap(2) -> leaf(3); sibling(4) hangs off root.
        // Self-inclusive chains, exactly the network.json `parents` shape.
        let parents_by_node = vec![
            vec![0],
            vec![0, 1],
            vec![0, 1, 2],
            vec![0, 1, 2, 3],
            vec![0, 4],
        ];
        let leaf_drops = DownUpOrder::new(10, 1);
        let leaf_marks = DownUpOrder::new(4, 2);
        let sibling_drops = DownUpOrder::new(2, 2);
        let deltas = vec![
            (3usize, leaf_drops, leaf_marks),
            (4usize, sibling_drops, DownUpOrder::zeroed()),
        ];

        let totals = rollup_node_totals(&parents_by_node, &deltas);

        let get = |idx: usize| {
            totals
                .iter()
                .find(|(node, _, _)| *node == idx)
                .map(|(_, drops, marks)| (*drops, *marks))
                .expect("node present in the rollup")
        };
        for idx in 1..=3 {
            assert_eq!(
                get(idx),
                (leaf_drops, leaf_marks),
                "node {idx} carries the leaf circuit's exact drops/marks"
            );
        }
        assert_eq!(
            get(0),
            (DownUpOrder::new(12, 3), DownUpOrder::new(4, 2)),
            "root sums BOTH branches (10+2 / 1+2 drops, 4/2 marks)"
        );
        assert_eq!(
            get(4),
            (sibling_drops, DownUpOrder::zeroed()),
            "the sibling carries only its own circuit"
        );
        assert_eq!(
            totals.iter().map(|(idx, _, _)| *idx).collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4],
            "sorted by node index, one entry per accumulated node"
        );
    }

    /// `insight-g5`: a circuit whose interval delta is zero contributes nothing
    /// (kernel parity: a zero site emits no row), and an index outside the tree
    /// cannot manufacture a node.
    #[test]
    fn site_cake_rollup_ignores_zero_and_out_of_range_deltas() {
        let parents_by_node = vec![vec![0], vec![0, 1], vec![0, 1, 2]];
        let deltas = vec![
            (2usize, DownUpOrder::zeroed(), DownUpOrder::zeroed()),
            (9usize, DownUpOrder::new(1, 1), DownUpOrder::new(1, 1)),
        ];
        assert!(
            rollup_node_totals(&parents_by_node, &deltas).is_empty(),
            "a zero delta and an unknown node emit no site rows"
        );
    }

    /// `insight-g5` REV-T1 repair: the site-row EMISSION. A node whose rolled-up
    /// totals carry non-zero drops AND marks yields both wire rows, stamped with
    /// the node's `hash_to_i64` identity and the exact per-direction counters.
    #[test]
    fn site_cake_rows_emits_both_families_with_the_node_hash() {
        let (drops, marks) = site_cake_rows(
            1_700_000_000,
            "site-a",
            DownUpOrder::new(10, 1),
            DownUpOrder::new(4, 2),
        );

        let drops = drops.expect("non-zero drops must emit a SiteCakeDrops row");
        assert_eq!(
            (
                drops.timestamp,
                drops.site_hash,
                drops.cake_drops_down,
                drops.cake_drops_up
            ),
            (1_700_000_000, hash_to_i64("site-a"), 10, 1),
            "the drops row carries the poll timestamp, the node hash, and both directions"
        );

        let marks = marks.expect("non-zero marks must emit a SiteCakeMarks row");
        assert_eq!(
            (
                marks.timestamp,
                marks.site_hash,
                marks.cake_marks_down,
                marks.cake_marks_up
            ),
            (1_700_000_000, hash_to_i64("site-a"), 4, 2),
            "the marks row carries the same timestamp and node hash"
        );
    }

    /// `insight-g5` REV-T1 repair: the two families gate INDEPENDENTLY — a node
    /// with drops but no marks emits only the drops row.
    #[test]
    fn site_cake_rows_emits_only_the_nonzero_family() {
        let (drops, marks) =
            site_cake_rows(7, "site-b", DownUpOrder::new(3, 0), DownUpOrder::zeroed());

        let drops = drops.expect("non-zero drops must emit a SiteCakeDrops row");
        assert_eq!((drops.cake_drops_down, drops.cake_drops_up), (3, 0));
        assert!(
            marks.is_none(),
            "zero marks must not manufacture a SiteCakeMarks row"
        );
    }

    /// `insight-g5` REV-T1 repair: an oversized counter CLAMPS to `u32::MAX`; a
    /// truncating cast would wrap it to zero and report a busy site as idle.
    #[test]
    fn site_cake_rows_clamps_oversized_counters() {
        let over = u64::from(u32::MAX) + 1;
        let (drops, marks) = site_cake_rows(
            7,
            "site-c",
            DownUpOrder::new(over, u64::MAX),
            DownUpOrder::new(u64::MAX, over),
        );

        let drops = drops.expect("non-zero drops must emit a SiteCakeDrops row");
        assert_eq!(
            (drops.cake_drops_down, drops.cake_drops_up),
            (u32::MAX, u32::MAX),
            "drops clamp, never wrap"
        );
        let marks = marks.expect("non-zero marks must emit a SiteCakeMarks row");
        assert_eq!(
            (marks.cake_marks_down, marks.cake_marks_up),
            (u32::MAX, u32::MAX),
            "marks clamp, never wrap"
        );
    }

    /// `insight-g5` REV-T1 repair: kernel parity — a node with no drops and no
    /// marks emits neither row.
    #[test]
    fn site_cake_rows_emits_nothing_for_zero_totals() {
        let (drops, marks) =
            site_cake_rows(7, "site-d", DownUpOrder::zeroed(), DownUpOrder::zeroed());
        assert!(
            drops.is_none() && marks.is_none(),
            "a zero site must emit no CAKE rows at all"
        );
    }

    /// `insight-g5` REV-T1 repair: the site CAKE rows are EMITTED — a POSITION
    /// and CONTENT guard, not a token count. The emit block needs a live bridge
    /// snapshot, network.json and the LTS channel, so a source-position guard is
    /// the only cheap way to pin the production path (the same reasoning as the
    /// `insight-g9` REV-T1 emit-ordering guard above). It pins, in the ONE
    /// brace-matched `queue_metrics_available` block that follows the per-site
    /// CAKE comment:
    /// - the builder call, with `drops` before `marks` (a transposed argument
    ///   list loses the token and fails),
    /// - the call INSIDE that gate (moving it out removes it from the block and
    ///   fails),
    /// - both pushes, bound to the matching family and in drops-then-marks order
    ///   (deleting a push, or swapping the `Some(row) = …` bindings, fails).
    #[test]
    fn site_cake_emit_calls_the_tested_builder() {
        /// The brace-matched body of the block that starts at `start` (an
        /// `if … {`), so an assertion cannot drift into a neighbouring block.
        fn block_body(source: &str, start: usize) -> &str {
            let mut depth = 0usize;
            for (offset, ch) in source[start..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return &source[start..start + offset];
                        }
                    }
                    _ => {}
                }
            }
            panic!("unbalanced braces around the site CAKE emit block");
        }

        let source = include_str!("stats_submission.rs");
        let production = &source[..source.find("\nmod tests {").expect("test module present")];
        let marker = production
            .find("`insight-g5`: per-site CAKE on the bridge path")
            .expect("the per-site CAKE comment is present");
        let gate = marker
            + production[marker..]
                .find("if queue_metrics_available {")
                .expect("the site CAKE emit is gated on queue metrics");
        let body = block_body(production, gate);

        let call = body
            .find("site_cake_rows(now, &node.name, drops, marks)")
            .expect("the gated emit must call the tested builder with drops then marks");
        let after_call = &body[call..];
        let drops_binding = after_call
            .find("Some(row) = drops_row")
            .expect("the drops row must be bound");
        let drops_push = after_call
            .find("site_cake_drops.push(row)")
            .expect("the drops row must be pushed");
        let marks_binding = after_call
            .find("Some(row) = marks_row")
            .expect("the marks row must be bound");
        let marks_push = after_call
            .find("site_cake_marks.push(row)")
            .expect("the marks row must be pushed");
        assert!(
            drops_binding < drops_push && drops_push < marks_binding && marks_binding < marks_push,
            "the emit pushes the drops row then the marks row, each from its own binding"
        );
    }

    /// `insight-g10`: the emit uses the TRACKED flow count from the wire, not
    /// the exported row/IP count — the subscription has more flows than
    /// subscribers, and the row list is capped.
    #[test]
    fn lts_flow_count_prefers_the_wire_count() {
        let snapshot = BridgeStatsSnapshot {
            active_flow_count: 900,
            active_flow_ips: (1..=5)
                .map(|last| std::net::IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)))
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            lts_flow_count(&snapshot),
            900,
            "the pre-truncation tracked count wins over the 5 exported subscriber IPs"
        );
    }

    /// `insight-g10`: an OLDER bridge sends no count (decoded 0), so the series
    /// falls back to the pre-g10 IP count — never a silent zero.
    #[test]
    fn lts_flow_count_falls_back_to_the_ip_count_for_an_old_bridge() {
        let snapshot = BridgeStatsSnapshot {
            active_flow_count: 0,
            active_flow_ips: (1..=5)
                .map(|last| std::net::IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)))
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            lts_flow_count(&snapshot),
            5,
            "an absent wire count keeps the subscriber-IP count, not 0"
        );
    }

    /// `insight-g10`: the EMIT must call `lts_flow_count`, not a mirrored
    /// expression — the review pattern that bounced the last two units. The emit
    /// block needs a live bridge snapshot and the LTS channel, so a
    /// source-position guard pins the call (precedent:
    /// `site_cake_emit_calls_the_tested_builder`).
    #[test]
    fn flow_count_emit_calls_the_tested_helper() {
        let source = include_str!("stats_submission.rs");
        let production = &source[..source.find("\nmod tests {").expect("test module present")];
        assert_eq!(
            production.matches("lts_flow_count").count(),
            2,
            "exactly one definition plus one production call site (the bridge emit)"
        );
    }

    /// 3b rev 846: the topology push fires only on a hash change (startup
    /// included) and is silent on unchanged collation ticks.
    #[test]
    fn topology_push_gate_fires_only_on_hash_change() {
        assert!(
            !topology_hash_changed(7, 7),
            "unchanged hash must not resend"
        );
        assert!(topology_hash_changed(7, 8), "changed hash fires");
        assert!(
            topology_hash_changed(0, 8),
            "first push (stored sentinel -> real hash) fires"
        );
    }

    /// 3b rev 851: the ingest flush fires only after a completed submission —
    /// a guard/gate bail (returns false) never flushes.
    #[test]
    fn lts_flush_only_after_a_completed_submission() {
        assert!(lts_flush_after(true), "a completed batch flushes");
        assert!(
            !lts_flush_after(false),
            "a skipped/suppressed submission must not flush"
        );
    }

    /// `insight-g9`: the allow set passes through verbatim, and the ignore set
    /// is `ip_ranges.ignore_subnets` followed by the `[flows]` do-not-track
    /// CIDRs in that order, with duplicates preserved (no dedupe).
    #[test]
    fn lts_ip_policy_lists_keeps_allow_and_appends_do_not_track() {
        let mut config = lqos_config::Config::default();
        config.ip_ranges.allow_subnets = vec!["100.64.0.0/10".to_string()];
        config.ip_ranges.ignore_subnets =
            vec!["192.168.0.0/16".to_string(), "10.99.0.0/16".to_string()];
        config.flows = Some(
            serde_json::from_value(serde_json::json!({
                "netflow_enabled": false,
                "netflow_port": null,
                "netflow_ip": null,
                "netflow_version": null,
                // Deliberately repeats an `ignore_subnets` entry: the policy
                // payload must not dedupe it.
                "do_not_track_subnets": ["203.0.113.0/24", "192.168.0.0/16"],
            }))
            .expect("[flows] do-not-track fixture must deserialize"),
        );

        let (allow, ignore) = lts_ip_policy_lists(&config);

        assert_eq!(allow, vec!["100.64.0.0/10".to_string()]);
        assert_eq!(
            ignore,
            vec![
                "192.168.0.0/16".to_string(),
                "10.99.0.0/16".to_string(),
                "203.0.113.0/24".to_string(),
                "192.168.0.0/16".to_string(),
            ],
            "ignore_subnets first, then do-not-track CIDRs; duplicates kept"
        );
    }

    /// `insight-g9`: a `[flows]` section without do-not-track CIDRs leaves the
    /// ignore set exactly as `ip_ranges.ignore_subnets` configured it.
    #[test]
    fn lts_ip_policy_lists_flows_without_do_not_track_does_not_widen_ignore() {
        let mut config = lqos_config::Config::default();
        config.ip_ranges.ignore_subnets = vec!["192.0.2.0/24".to_string()];
        config.flows = Some(
            serde_json::from_value(serde_json::json!({
                "netflow_enabled": true,
                "netflow_port": 2055,
                "netflow_ip": "192.0.2.10",
                "netflow_version": 9,
                "do_not_track_subnets": null,
            }))
            .expect("[flows] fixture must deserialize"),
        );

        let (_, ignore) = lts_ip_policy_lists(&config);

        assert_eq!(ignore, vec!["192.0.2.0/24".to_string()]);
    }

    /// `insight-g9`: a config with neither list configured yields empty policy
    /// vectors.
    #[test]
    fn lts_ip_policy_lists_is_empty_when_nothing_is_configured() {
        let mut config = lqos_config::Config::default();
        config.ip_ranges.allow_subnets.clear();
        config.ip_ranges.ignore_subnets.clear();

        let (allow, ignore) = lts_ip_policy_lists(&config);

        assert!(allow.is_empty());
        assert!(ignore.is_empty());
    }

    /// `insight-g9` REV-T1 (round 3): the per-submission policy emit must stay
    /// ABOVE the dataplane dispatch gate (a bridge box never reaches the kernel
    /// tail) and below the config/license gates. The search is restricted to
    /// the PRE-test source and anchored on the emit's call-site-unique needle,
    /// so this test's own body (which quotes the gate) can neither make the
    /// guard pass vacuously nor satisfy it on a decoy. The dispatch ordering
    /// also keeps the emit out of the hash-gated `submit_topology_to_lts_if_changed`
    /// body, which sits after the gate in this file. Pinning emitted ORDER live
    /// needs a config, an ingest channel and a shaper; a source-position guard
    /// is the only cheap way to pin an ordering property.
    #[test]
    fn ip_policies_emit_stays_above_the_dataplane_dispatch() {
        let source = include_str!("stats_submission.rs");
        let pre_test = source
            .split("#[cfg(test)]")
            .next()
            .expect("split always yields the pre-test prefix");
        assert!(
            pre_test.len() < source.len(),
            "the pre-test slice must exclude the test body"
        );

        let emit_offsets: Vec<usize> = pre_test
            .match_indices("crate::lts2_sys::ip_policies(&allow_subnets")
            .map(|(offset, _)| offset)
            .collect();
        assert_eq!(
            emit_offsets.len(),
            1,
            "the policy emit call site must occur exactly once in the non-test source"
        );
        let emit = emit_offsets[0];

        let submit = pre_test
            .find("pub(crate) fn submit_throughput_stats(")
            .expect("submission entry point present");
        assert!(
            emit > submit,
            "the policy emit must live inside the submission entry point"
        );

        let dispatch = pre_test
            .find("if crate::bridge_analytics::is_active() {")
            .expect("dataplane dispatch gate present");
        assert!(
            emit < dispatch,
            "the policy emit must precede the bridge/kernel dispatch gate"
        );
    }
}
