//! Bridge analytics polling actor (E2, `docs` card
//! `lqosd_broker_emission_card.md` §5 + §5.1).
//!
//! Owns the lqosd-side cache of bridge-sourced per-circuit live stats:
//! a named-thread actor polls the bridge's analytics unix socket
//! (`analytics_ipc::connect_snapshot`) at a product-configurable 1 s
//! default and translates cumulative host counters into rates
//! (`translate` — differencing, counter-reset handling, first-poll
//! seed).
//!
//! FENCES (card §5.1 corrections 2 + 4):
//! - This actor owns its OWN cache. It NEVER writes the shared
//!   `CIRCUIT_LIVE_SNAPSHOT` — the kernel lazy-rebuild path and its
//!   invalidation hooks stay untouched for the three remaining
//!   consumers (tree_attached_circuits, the dynamic-page sort,
//!   TreeGuard). The repoint is ENDPOINT-level only
//!   (`local_api::circuit_live`).
//! - The stale flag rides INSIDE the Arc-swapped snapshot (never a
//!   separate atomic — no torn (data, flag) pairs).
//! - On socket absence the cache serves LAST-GOOD + stale — never zeros
//!   (the G-D2 honesty posture: control-plane loss must not fabricate
//!   empty counters).
//!
//! Activation: the `[dataplane_bridge]` config section (or the
//! `LIBREQOS_ANALYTICS_SOCKET` environment variable — the bench rig
//! pattern) opts in; kernel-dataplane installations are untouched and
//! the endpoint keeps its kernel source.

pub mod translate;

/// Cluster-2: the flow-history ring + recent_flows retention. Increment 1
/// (mechanism + oracles); the actor/endpoint wiring is increment 2.
pub mod flow_history;

/// 3a cluster-1: the circuit/site temporal-heatmap accumulator. Increment 1
/// (mechanism + oracles, declared-not-wired); the poll fold + the consumer
/// repoints are increment 2.
pub mod circuit_heatmap;

/// 3a group-1: the bridge QoO/QoQ port (rev 785 pin). Increment 1
/// (mechanism + oracles, declared-not-wired); the poll fold + the consumer
/// repoints are increment 2.
pub mod circuit_qoo;
/// Carve-out sweep #1: the LTS2 (Insight) per-flow export consumer.
pub(crate) mod lts2_flow_export;
/// Transport-only P4 row projections (Impact KPI, DNS latency, CAKE tin).
pub(crate) mod p4_transport;
/// The flow-completion feed consumer (`lqos-74t.2.x`): a dedicated drain
/// thread over the bridge's completion ring + the durable `(epoch, seq)` cursor.
pub(crate) mod completion_consumer;
/// Cold-path 1 Hz Virtual Lanes rolling analytics tracker (24h impact + uPlot history).
pub mod virtual_lanes_tracker;
/// Cold-path 1 Hz Shaping Impact rolling analytics tracker.
pub mod impact_tracker;

pub use impact_tracker::{
    ImpactHistoryPoint, ImpactSummaryData, impact_history, impact_summary_snapshot,
};
pub use virtual_lanes_tracker::{
    VirtualLaneHistoryPoint, VirtualLanesImpactSummary, VirtualLanesTrackerSnapshot,
    virtual_lanes_history, virtual_lanes_impact_snapshot,
};

use crate::node_manager::local_api::network_tree_lite::NetworkTreeLiteNode;
use crate::system_stats::SystemStats;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::shaped_devices_tracker::RuntimeCircuitParent;
use analytics_ipc::{DEFAULT_MAX_ROWS, QdiscDetailRow, connect_queue_stats, connect_snapshot};
use arc_swap::ArcSwap;
use fxhash::{FxHashMap, FxHashSet};
use lqos_bus::{
    CakeTransit, QueueSampleDirection, QueueSampleSnapshot, QueueSampleTin, QueueStoreTransit,
};
use lqos_network_devices::{ActivitySource, HostActivity};
use lqos_queue_tracker::{
    ALL_QUEUE_SUMMARY, QueueCounts, TOTAL_QUEUE_STATS, set_queue_stats_stale,
};
use lqos_utils::XdpIpAddress;
use lqos_utils::rtt::{FlowbeeEffectiveDirection, RttBuffer, RttData};
use lqos_utils::units::DownUpOrder;
use once_cell::sync::Lazy;
use tracing::{debug, info, warn};

use translate::{CircuitLiveRow, HostKey, difference, join_by_circuit};

/// Full population per card §5.1.6: the bridge sorts by traffic and then
/// truncates to the request limit — a display-sized limit would make
/// IDLE circuits vanish (fabricated absence). `DEFAULT_MAX_ROWS`
/// (10 000) is the bridge's maximum and carries the whole table.
pub(crate) const FULL_POPULATION_LIMIT: usize = DEFAULT_MAX_ROWS;

/// Polling floor: counters are cumulative; sub-250 ms polling only adds
/// socket churn without rate resolution.
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How long a circuit's last-good rate survives a missing/reset poll. Long
/// enough to bridge a transient counter reset or a dropped host row, short
/// enough that a genuinely gone circuit stops being reported.
const LAST_GOOD_WINDOW_MS: u64 = 30_000;

/// The actor's own bridge-sourced cache. `stale` rides inside the swap.
#[derive(Clone, Debug, Default)]
pub struct BridgeStatsSnapshot {
    pub by_circuit_id: FxHashMap<String, CircuitLiveRow>,
    pub stale: bool,
    pub captured_at_millis: u64,
    /// `lqos-74t.191` MUST 1: when lqosd RECEIVED this snapshot, on lqosd's
    /// own monotonic clock. The bridge's `captured_at_millis` is a
    /// boot-relative raw-TSC millisecond value, NOT Unix epoch; freshness
    /// checks must use ONE time domain, so the outage detector ages THIS
    /// field instead of comparing the bridge value with wall-clock time.
    /// `None` before the first successful poll (and after a cache reset).
    pub received_at: Option<std::time::Instant>,
    /// Bridge-internal slot-table indices seen this poll (diagnostics).
    pub host_rows: usize,
    /// Per-IP interval rates (T2a device-level join + flow counts).
    pub by_ip: FxHashMap<IpAddr, IpLiveRow>,
    /// `.49.1`: the SEPARATE best-effort (unmapped, `circuit_id == 0`) host
    /// map — sibling of `by_ip`. Fed by the wire `best_effort_hosts` rows
    /// (their OWN bridge budget), NEVER the shaped `by_ip` (which stays
    /// byte-identical by contract). Only the unknown surface reads it.
    pub best_effort_by_ip: FxHashMap<IpAddr, IpLiveRow>,
    /// Subscriber IPs with at least one ACTIVE flow this poll (T2a:
    /// per-circuit active-flow counts without a flow-row export).
    pub active_flow_ips: FxHashSet<IpAddr>,
    /// `insight-g10`: the bridge's tracked active-flow count — the count BEFORE
    /// the export row cap; the exported flow rows may be shorter. `0` from an
    /// older bridge — consumers fall back to the IP count rather than publish a
    /// false zero.
    pub active_flow_count: u64,
    /// K2 slice 1: the whole-bridge top-level interval rates (actual +
    /// shaped), differenced per poll. The bridge's own totals are not
    /// truncated by the host-row limit — the sparkline reads these two
    /// series directly. Zero until a second poll establishes a window.
    pub bridge_actual_bytes_per_second: DownUpOrder<u64>,
    pub bridge_shaped_bytes_per_second: DownUpOrder<u64>,
    /// `.66.2`: the whole-box CLASS rates (DEMAND/enqueue), differenced from the
    /// cumulative `snapshot.mapped` / `snapshot.unmapped` counters (`.66.1`).
    /// `mapped` = a circuit was resolved for the subscriber IP; `unmapped` = the
    /// `CircuitId::best_effort` slot; `mapped + unmapped == actual` (NOT
    /// `shaped`). Bytes/second; readers convert with `to_bits_from_bytes`. Zero
    /// until a second poll establishes a window (and zero in legacy mode).
    pub bridge_mapped_bytes_per_second: DownUpOrder<u64>,
    pub bridge_unmapped_bytes_per_second: DownUpOrder<u64>,
    /// Circuits whose rate in this snapshot is carried last-good because a
    /// counter reset or a missing host row suppressed the interval delta.
    /// They are deliberately NOT dropped/zeroed; the UI can mark them stale.
    pub last_good_circuit_ids: FxHashSet<String>,
    /// K2 slice 1: the bridge's ACTIVE flow rows for this poll — the
    /// TopFlows source (5-tuple, bytes, RTT samples, TCP counters, state).
    pub active_flows: Vec<analytics_ipc::FlowRow>,
    /// 3a netflow: the bridge's disclosed untracked-flow packet counter (the
    /// export stats block echoes it so the two counters can be compared).
    pub flow_untracked_packets: u64,
    /// `.65`: the DIRECTIONAL per-flow interval bytes/second (down/up
    /// separately), differenced from the DELIVERED (shaped) per-flow counters
    /// across polls, keyed by FlowId. Absent for a flow's first interval or
    /// after a counter reset (no-rate; a reader falls back to the lifetime
    /// average). The Shaper Top ASN widgets AND the circuit page Top-ASN/Flows
    /// tabs read this to reconstruct a bits/s rate (×8) per direction for the
    /// bridge's active-flow rows. (This was the `.65` directional map; the
    /// legacy COMBINED `flow_bytes_per_second` map it superseded — its only
    /// reader was the circuit page — is retired with the U=0 fix.)
    pub flow_bytes_per_second_directional: FxHashMap<analytics_ipc::FlowId, DownUpOrder<u64>>,
    /// 74t171: the bridge snapshot's per-worker utilization rows (busy_ppm,
    /// idle_ppm, laps_per_s, busy_laps, backlog_mean, cycles_per_busy_lap,
    /// phase_cycles) — a READ-ONLY exposure of the wire `workers` section for
    /// the CPU-page render. Empty on a pre-change bridge (never fabricated).
    pub workers: Vec<analytics_ipc::WorkerUtilRow>,
    /// 3b §1.1 (rev 834 ruling c): per-protocol SENT packets/second,
    /// differenced per flow by the same seed pattern. `GetCurrentThroughput`
    /// reads these so the tcp/udp/icmp splits are true rates. CLASSIFIED-only:
    /// non-6/17/1 transports are counted in the all-protocol pps fold but not
    /// bucketed here, so their sum is a lower bound on that fold.
    pub protocol_packets_per_second: ProtocolPacketRates,
    /// Network-wide DNS resolution aggregates for this poll (every shaped
    /// host row pooled): the 50 × 10 ms histogram, the sample count, the
    /// pooled p50/p90, and the top answering resolvers. Empty/`None` on a poll
    /// with no DNS sample — never zeroed latency.
    pub dns: translate::NetworkDnsSummary,
}

/// Per-IP live rates for one poll interval (T2a).
#[derive(Clone, Copy, Debug, Default)]
pub struct IpLiveRow {
    /// The bridge classifier slot (`HostId.circuit_id`) for this IP row.
    /// `lqos-74t.219` follow-up: the readers fall back to this when the
    /// shaped-devices catalog IP lookup misses (tunnel-only circuits).
    pub slot: u64,
    pub bytes_per_second: DownUpOrder<u64>,
    pub shaped_bytes_per_second: DownUpOrder<u64>,
    /// K2 slice 2 §7: per-direction ENQUEUED packets per second (the
    /// observed-traffic analog; lqtop's Down/Up pps columns).
    pub packets_per_second: DownUpOrder<u64>,
    /// K2 slice 2 §7: per-direction SENT (dequeued) packets per second.
    /// 3b: the `GetCurrentThroughput` pps + protocol splits read this series
    /// so their conservation identity holds (`sent_pkts` is a sent counter).
    pub packets_sent_per_second: DownUpOrder<u64>,
    pub tcp_packets: u64,
    pub tcp_retransmits: u64,
    /// K2 slice 1: per-IP RTT p50 (nanos) from the host rows' raw samples.
    pub rtt_current_p50_nanos: Option<u64>,
    /// `.49.1`: age since the host was last seen (nanos; `u64::MAX` =
    /// never-seen), via the SAME `translate::age_nanos` math. The unknown-IPs
    /// reader uses it for Last Seen + the 300 s window backstop.
    pub last_seen_nanos: u64,
    /// `.49.1`: cumulative per-direction BYTES for the row (the wire
    /// `HostRow.actual` totals). The unmapped class has no flow deltas, so the
    /// rate fields stay 0; the unknown-IPs reader shows these TOTALS
    /// (acceptance: "unknown IPs (with last-seen/bytes)"). 0 for shaped rows
    /// (their byte view is the rate series).
    pub total_bytes: DownUpOrder<u64>,
}

/// T2b: the per-tick tree rollup — E2 circuit rows summed through the
/// store's parents chains (self-inclusive below root), keyed by node
/// index. Read-joined by the tree consumers under `is_active()`; the
/// store's own `current_*` stays kernel-exclusive. `stale`/last-good
/// propagates per tick; no state is held between ticks beyond this
/// published snapshot (the CIRCUIT_RTT_BUFFERS precedent).
#[derive(Clone, Debug, Default)]
pub struct TreeLiveView {
    pub current_throughput: FxHashMap<usize, DownUpOrder<u64>>,
    /// `insight-g13`: per-node SENT (post-shaper) packets per second, rolled up
    /// over the SAME self-inclusive `parents` chains as `current_throughput` —
    /// the pps companion to that delivered byte series (the LTS per-site
    /// packet column).
    pub current_packets: FxHashMap<usize, DownUpOrder<u64>>,
    /// `insight-g24`: per-node UDP/ICMP SENT pps, rolled up over the SAME
    /// self-inclusive `parents` chains as `current_packets` — the per-protocol
    /// split of that series (the LTS per-site protocol columns).
    pub current_udp_packets: FxHashMap<usize, DownUpOrder<u64>>,
    pub current_icmp_packets: FxHashMap<usize, DownUpOrder<u64>>,
    /// K2 slice 1: per-node RTT p50 (ms) rolled up from the circuits' p50s.
    pub rtts: FxHashMap<usize, Vec<f32>>,
    /// K2 slice 2 729b: per-node pooled RTT histogram, bucketed locally from
    /// the circuits' host samples with the bridge wire's `latency_bucket`.
    pub rtt_histograms: FxHashMap<usize, analytics_ipc::RttHistogram>,
    /// K2 slice 2 729b: per-node passive RTT p90 (ms) computed from
    /// `rtt_histograms` — StormGuard's bridged passive source.
    pub rtt_p90_ms: FxHashMap<usize, f32>,
    /// K2 slice 1: per-node count of circuits with an RTT sample (down, up).
    pub current_rtt_flows: FxHashMap<usize, (u32, u32)>,
    /// K2 slice 1: per-node retransmit rollup + the paired TCP packet counts.
    pub current_retransmits: FxHashMap<usize, (u64, u64)>,
    pub current_tcp_retransmit_packets: FxHashMap<usize, (u64, u64)>,
    /// Circuit ids that matched no store node this build (rate-limited
    /// WARN at the builder; the T1 divergence assert covers the inverse).
    pub unmatched_circuits: usize,
    /// 163.1: stale circuit rows whose parent node is no longer in the
    /// current world. They are PRUNED (not counted as a store mismatch) so a
    /// structural remove publishes a complete new store without a false
    /// "matched no store node" WARN.
    pub pruned_stale_circuits: usize,
    pub stale: bool,
    pub captured_at_millis: u64,
}

static TREE_LIVE_VIEW: Lazy<ArcSwap<Option<Arc<TreeLiveView>>>> =
    Lazy::new(|| ArcSwap::new(Arc::new(None)));

/// The latest tree live-view, if one has ever been built.
pub fn tree_live_view() -> Option<Arc<TreeLiveView>> {
    (*TREE_LIVE_VIEW.load_full()).clone()
}

/// K2 slice 2 729b: the bridge's per-node passive RTT p90 (ms), keyed by node
/// NAME (StormGuard's site key). `None` when the actor has no live view
/// (kernel path) or the last poll went stale — the caller then keeps the
/// per-node `rtts` p50-based p90 (the honest fallback).
pub fn bridge_passive_rtt_p90_by_name() -> Option<std::collections::HashMap<String, f32>> {
    let view = tree_live_view()?;
    if view.stale {
        return None;
    }
    let mut by_name = std::collections::HashMap::new();
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes = net_json.get_nodes_when_ready();
        for (idx, p90) in &view.rtt_p90_ms {
            if let Some(node) = nodes.get(*idx) {
                by_name.insert(node.name.clone(), *p90);
            }
        }
    });
    Some(by_name)
}

/// T2b + K2 slice 1 read-join: overlays a transport's live fields
/// (`current_throughput`, `rtts`, `current_rtt_flows`, `current_retransmits`,
/// `current_tcp_retransmit_packets`) from the tree live-view when the E2
/// actor is active. LIVE FIELDS ONLY — names, types, parents and every other
/// field are untouched; the store's own fields stay kernel-exclusive (no
/// write-back). Inactive actor or no view ever built ⇒ identity (the legacy
/// kernel path, v2 unchanged).
pub fn overlay_live_fields(idx: usize, transport: &mut lqos_config::NetworkJsonTransport) {
    if !is_active() {
        return;
    }
    let Some(view) = tree_live_view() else {
        return;
    };
    apply_live_fields(&view, idx, transport);
}

/// Cluster 5 (kernel_gating_audit_card §2.5): the lite tree payload's live
/// overlay. Same source/fields as [`overlay_live_fields`]. `current_tcp_packets`
/// is kernel-exclusive (honest-empty on bridge boxes); `qoo` is **no longer**
/// honest-empty — since `lqos-74t.47.1.4` it is filled from `circuit_qoo` in
/// `node_to_transport_lite` (this overlay still leaves it untouched).
pub fn overlay_live_fields_lite(idx: usize, node: &mut NetworkTreeLiteNode) {
    if !is_active() {
        return;
    }
    let Some(view) = tree_live_view() else {
        return;
    };
    apply_live_fields_lite(&view, idx, node);
}

/// Pure overlay body for a `NetworkJsonTransport`, split from the
/// actor-active gate so the mapping is unit-testable.
fn apply_live_fields(
    view: &TreeLiveView,
    idx: usize,
    transport: &mut lqos_config::NetworkJsonTransport,
) {
    if let Some(value) = view.current_throughput.get(&idx) {
        transport.current_throughput = (value.down, value.up);
    }
    // F3-B A1 (`docs/executive_rtt_rollup_card.md` §4c): do NOT replace
    // `transport.rtts` with the bridge per-IP p50 concat — the tree RTT now comes
    // from the restored tracker→`node.rtt_buffer` accumulation (the circuit-view
    // source). The E2 overlay keeps throughput/flows/retransmits/histograms.
    if let Some(&(down, up)) = view.current_rtt_flows.get(&idx) {
        transport.current_rtt_flows = (down, up);
    }
    if let Some(&(down, up)) = view.current_retransmits.get(&idx) {
        transport.current_retransmits = (down, up);
    }
    if let Some(&(down, up)) = view.current_tcp_retransmit_packets.get(&idx) {
        transport.current_tcp_retransmit_packets = (down, up);
    }
}

/// Pure overlay body for a lite tree node (the lite node carries no
/// `current_rtt_flows` field).
fn apply_live_fields_lite(view: &TreeLiveView, idx: usize, node: &mut NetworkTreeLiteNode) {
    if let Some(value) = view.current_throughput.get(&idx) {
        node.current_throughput = (value.down, value.up);
    }
    // F3-B A1: no `rtts` clobber (see `apply_live_fields`).
    if let Some(&(down, up)) = view.current_retransmits.get(&idx) {
        node.current_retransmits = (down, up);
    }
    if let Some(&(down, up)) = view.current_tcp_retransmit_packets.get(&idx) {
        node.current_tcp_retransmit_packets = (down, up);
    }
}

pub(crate) static CACHE: Lazy<ArcSwap<BridgeStatsSnapshot>> =
    Lazy::new(|| ArcSwap::new(Arc::new(BridgeStatsSnapshot::default())));

/// Resolved global ACM v2 snapshot (active virtual lanes + shared AP/OLT nodes),
/// stored lock-free alongside `CACHE` on every bridge poll (`None` when ACM v2 is off).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AcmV2ResolvedLane {
    pub bridge_circuit_id: u64,
    pub direction: lqos_bus::AcmDirection,
    pub circuit_id: String,
    pub circuit_name: String,
    pub parent_node: String,
    pub reason: String,
    pub lane: lqos_bus::AcmVirtualLaneSample,
    pub member_flow_hashes: Vec<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AcmV2ResolvedSharedNode {
    pub node_id: u32,
    pub direction: lqos_bus::AcmDirection,
    pub node_name: String,
    pub signals: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AcmV2ResolvedSnapshot {
    pub enabled: bool,
    pub tracked_dirs: u32,
    pub monitored_circuits: usize,
    pub shared_node_signals: u64,
    pub active_lanes: Vec<AcmV2ResolvedLane>,
    pub shared_nodes: Vec<AcmV2ResolvedSharedNode>,
}

pub(crate) static ACM_V2_CACHE: Lazy<ArcSwap<Option<AcmV2ResolvedSnapshot>>> =
    Lazy::new(|| ArcSwap::new(Arc::new(None)));

/// Reads the latest lock-free ACM v2 global snapshot (`None` when ACM v2 is off).
pub fn acm_v2_snapshot() -> Arc<Option<AcmV2ResolvedSnapshot>> {
    ACM_V2_CACHE.load_full()
}

/// Returns the current number of active Virtual Lanes from the lock-free snapshot.
pub fn active_virtual_lanes_count() -> usize {
    ACM_V2_CACHE
        .load()
        .as_ref()
        .as_ref()
        .map_or(0, |snap| snap.active_lanes.len())
}

/// Returns `(download_hashes, upload_hashes)` of active Virtual Lane `flow_hash`es
/// for `circuit_id` (empty sets when no lane is active).
pub fn acm_v2_member_hashes_by_dir_for_circuit(
    circuit_id: &str,
) -> (FxHashSet<u64>, FxHashSet<u64>) {
    let snap = ACM_V2_CACHE.load();
    let Some(ref resolved) = **snap else {
        return (FxHashSet::default(), FxHashSet::default());
    };
    let mut down = FxHashSet::default();
    let mut up = FxHashSet::default();
    for lane in &resolved.active_lanes {
        if lane.circuit_id == circuit_id {
            match lane.direction {
                lqos_bus::AcmDirection::Download => {
                    down.extend(lane.member_flow_hashes.iter().copied());
                }
                lqos_bus::AcmDirection::Upload => {
                    up.extend(lane.member_flow_hashes.iter().copied());
                }
            }
        }
    }
    (down, up)
}

/// Returns the set of active Virtual Lane `flow_hash`es for `circuit_id` (empty when no lane is active).
pub fn acm_v2_member_hashes_for_circuit(circuit_id: &str) -> FxHashSet<u64> {
    let (mut down, up) = acm_v2_member_hashes_by_dir_for_circuit(circuit_id);
    down.extend(up);
    down
}

/// Serializes every test that swaps the process-global [`CACHE`], across
/// modules: the poll tests here and the snapshot-reader tests in
/// `node_manager` / the ws tickers. Test-only; in production the poll actor is
/// the one writer.
#[cfg(test)]
pub(crate) static CACHE_TEST_LOCK: Lazy<std::sync::Mutex<()>> =
    Lazy::new(|| std::sync::Mutex::new(()));

/// Set once the E2 stats actor owns the live series for this process.
///
/// An `AtomicBool` rather than a `OnceLock` so the mode can be SCOPED in tests:
/// the pre-bridge fallback paths (`circuit_current_qoo`, the raw-throughput
/// circuit snapshot, ...) are only reached when this is false, and a test that
/// starts the actor must not silently flip every later test onto the bridge
/// path. Production sets it exactly once in [`start_bridge_analytics`].
static STARTED: AtomicBool = AtomicBool::new(false);
/// The analytics socket the actor pinned at start; QueueStats callers
/// (cake_watcher) connect to the SAME socket the snapshot poll uses.
static ANALYTICS_SOCKET: OnceLock<PathBuf> = OnceLock::new();

/// Whether the E2 stats actor is active (endpoint source selection).
pub fn is_active() -> bool {
    STARTED.load(Ordering::SeqCst)
}

#[cfg(test)]
mod bridge_mode_for_test {
    use std::sync::atomic::Ordering;
    use std::sync::{Mutex, MutexGuard};

    static MODE_LOCK: Mutex<()> = Mutex::new(());

    /// Declares which side of the bridge/fallback split a test runs on, for as
    /// long as the guard lives.
    ///
    /// The lock serialises every test that cares about the split, so a parallel
    /// test never observes a mode it did not ask for; the guard restores the
    /// previous mode on drop (including during unwinding).
    pub(crate) fn with_bridge_mode(active: bool) -> BridgeModeGuard {
        let lock = MODE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = super::STARTED.swap(active, Ordering::SeqCst);
        BridgeModeGuard {
            _lock: lock,
            previous,
        }
    }

    /// Scoped bridge-mode declaration; see [`with_bridge_mode`].
    pub(crate) struct BridgeModeGuard {
        _lock: MutexGuard<'static, ()>,
        previous: bool,
    }

    impl Drop for BridgeModeGuard {
        fn drop(&mut self) {
            super::STARTED.store(self.previous, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
pub(crate) use bridge_mode_for_test::with_bridge_mode;

/// Current bridge-sourced snapshot (empty + stale before the first
/// successful poll).
pub fn snapshot() -> arc_swap::Guard<Arc<BridgeStatsSnapshot>> {
    CACHE.load()
}

/// Owned handle to the current bridge snapshot, for callers that cache
/// per-snapshot derived data by pointer identity.
pub(crate) fn snapshot_arc() -> Arc<BridgeStatsSnapshot> {
    CACHE.load_full()
}

/// 3b §1.1: the ALL-PROTOCOL SENT packets/second summed across the per-IP rows
/// (every transport, including `PacketTransportProtocol::Unknown`).
/// `GetCurrentThroughput.packets_per_second` reads this series; the tcp/udp/icmp
/// splits share its host source but bucket only the classified transports, so
/// their sum is ≤ this fold (equal iff no Unknown-transport traffic). PURE.
pub(crate) fn total_sent_packets_per_second(
    by_ip: &FxHashMap<IpAddr, IpLiveRow>,
) -> DownUpOrder<u64> {
    by_ip.values().fold(DownUpOrder::zeroed(), |mut acc, row| {
        acc.down = acc.down.saturating_add(row.packets_sent_per_second.down);
        acc.up = acc.up.saturating_add(row.packets_sent_per_second.up);
        acc
    })
}

/// 3b: the all-protocol ENQUEUED packets/second summed across the per-IP rows.
/// This is NOT the LTS batch payload's packet series — that is the SENT fold,
/// `total_sent_packets_per_second`, since `insight-g6`. The only consumer here
/// is the live streaming-shaper responder, and the parity is KERNEL-PATH only:
/// there both read the tracker's enqueued pps, while on a bridge box the
/// dashboard/ticker reads the SENT fold — so the streaming responder's enqueued
/// packets intentionally differ. PURE.
pub(crate) fn total_enqueued_packets_per_second(
    by_ip: &FxHashMap<IpAddr, IpLiveRow>,
) -> DownUpOrder<u64> {
    by_ip.values().fold(DownUpOrder::zeroed(), |mut acc, row| {
        acc.down = acc.down.saturating_add(row.packets_per_second.down);
        acc.up = acc.up.saturating_add(row.packets_per_second.up);
        acc
    })
}

/// 3b (rev 857): the live streaming-shaper rates from the bridge snapshot —
/// the fourth K3-orphan's bridge source. The headline is the DELIVERED (shaped)
/// bits/s (display semantics); packets are the enqueued fold — NOT the LTS batch
/// payload's packet series, which is the SENT fold (`insight-g6`). The parity
/// with the dashboard/ticker is KERNEL-PATH only: there both read the tracker's
/// enqueued pps, while on a bridge box the ticker reads the SENT fold, so these
/// enqueued packets intentionally differ. PURE.
pub(crate) fn live_shaper_rates(
    snapshot: &BridgeStatsSnapshot,
) -> (DownUpOrder<u64>, DownUpOrder<u64>, DownUpOrder<u64>) {
    let delivered = snapshot.bridge_shaped_bytes_per_second.to_bits_from_bytes();
    (
        delivered,
        delivered,
        total_enqueued_packets_per_second(&snapshot.by_ip),
    )
}

/// 3b (rev 871): one circuit's per-device live rates from the actor's per-IP
/// rows, keyed by device hash. `bytes` is the DELIVERED (shaped) series (ruling
/// 2); `tcp_packets`/`tcp_retries` use the bridge down-only convention; `rtts`
/// are the per-IP RTT p50 samples (ms). The fifth orphan-class repoint (the
/// gateway `circuit_live` responder). PURE over the snapshot + catalog.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CircuitDeviceRates {
    pub bytes: DownUpOrder<u64>,
    pub tcp_packets: DownUpOrder<u64>,
    pub tcp_retries: DownUpOrder<u64>,
    pub rtts: Vec<f32>,
}

pub(crate) fn circuit_device_delivered_rates(
    by_ip: &FxHashMap<IpAddr, IpLiveRow>,
    by_circuit_id: &FxHashMap<String, translate::CircuitLiveRow>,
    catalog: &lqos_network_devices::NetworkDevicesCatalog,
    circuit_hash: i64,
) -> FxHashMap<i64, CircuitDeviceRates> {
    let mut out: FxHashMap<i64, CircuitDeviceRates> = FxHashMap::default();
    for (ip, row) in by_ip {
        if ip.is_unspecified() {
            continue;
        }
        let Some((_, device)) =
            catalog.device_longest_match_for_ip(&lqos_utils::XdpIpAddress::from_ip(*ip))
        else {
            continue;
        };
        if device.circuit_hash != circuit_hash {
            continue;
        }
        let entry = out.entry(device.device_hash).or_default();
        entry.bytes += row.shaped_bytes_per_second;
        entry.tcp_packets += DownUpOrder::new(row.tcp_packets, 0);
        entry.tcp_retries += DownUpOrder::new(row.tcp_retransmits, 0);
        if let Some(nanos) = row.rtt_current_p50_nanos {
            entry.rtts.push(nanos as f32 / 1_000_000.0);
        }
    }
    // Single-device IP-less (tunnel) circuits have no catalog IP to match
    // against `by_ip`; when there is exactly one device in the circuit, its
    // live circuit row is its exact per-device rate. Multi-device tunnel
    // circuits stay empty rather than duplicating the aggregate.
    if out.is_empty() {
        let mut circuit_devices = catalog
            .iter_all_devices()
            .filter(|dev| dev.circuit_hash == circuit_hash);
        if let (Some(only_device), None) = (circuit_devices.next(), circuit_devices.next())
            && only_device.ipv4.is_empty()
            && only_device.ipv6.is_empty()
            && let Some(row) = by_circuit_id.get(&only_device.circuit_id)
        {
            let mut rtts = Vec::new();
            if let Some(nanos) = row.rtt_current_p50_nanos.down {
                rtts.push(nanos as f32 / 1_000_000.0);
            }
            if let Some(nanos) = row.rtt_current_p50_nanos.up {
                rtts.push(nanos as f32 / 1_000_000.0);
            }
            out.insert(
                only_device.device_hash,
                CircuitDeviceRates {
                    bytes: row.shaped_bytes_per_second,
                    tcp_packets: DownUpOrder::new(
                        row.tcp_retransmit_sample.down.packets.get(),
                        row.tcp_retransmit_sample.up.packets.get(),
                    ),
                    tcp_retries: DownUpOrder::new(
                        row.tcp_retransmit_sample.down.retransmits.get(),
                        row.tcp_retransmit_sample.up.retransmits.get(),
                    ),
                    rtts,
                },
            );
        }
    }
    out
}

/// 3b §1.1 (rev 834 ruling c): per-protocol SENT packets/second, differenced
/// per flow with the same FlowId-keyed seed pattern as the byte rates. Only the
/// three CLASSIFIED transports are bucketed: TCP (6), UDP (17), ICMP (1). Every
/// other transport (e.g. ICMPv6, GRE, ESP, SCTP) is dropped here and reaches the
/// all-protocol host/`GetCurrentThroughput` fold only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProtocolPacketRates {
    pub tcp: DownUpOrder<u64>,
    pub udp: DownUpOrder<u64>,
    pub icmp: DownUpOrder<u64>,
}

impl ProtocolPacketRates {
    /// Adds one flow's interval packet delta (already per-second) to its
    /// protocol bucket.
    fn add(&mut self, protocol: u8, down: u64, up: u64) {
        let target = match protocol {
            6 => &mut self.tcp,
            17 => &mut self.udp,
            1 => &mut self.icmp,
            _ => return,
        };
        target.down = target.down.saturating_add(down);
        target.up = target.up.saturating_add(up);
    }

    /// The sum of the three CLASSIFIED (TCP/UDP/ICMP) buckets. This equals the
    /// all-protocol sent pps fold ONLY when no Unknown-transport traffic exists
    /// (the host fold counts every transport; the buckets do not). Oracle-only;
    /// the product reads the buckets.
    #[cfg(test)]
    pub(crate) fn total(&self) -> DownUpOrder<u64> {
        DownUpOrder::new(
            self.tcp
                .down
                .saturating_add(self.udp.down)
                .saturating_add(self.icmp.down),
            self.tcp
                .up
                .saturating_add(self.udp.up)
                .saturating_add(self.icmp.up),
        )
    }
}

/// Cluster-2: the latest published flow-history snapshot (PART A + PART B).
/// `None` when the actor is inactive (kernel mode) — callers then keep the
/// empty-shape fallback (the honest source-dispatch pattern).
static FLOW_HISTORY: Lazy<ArcSwap<flow_history::FlowHistorySnapshot>> =
    Lazy::new(|| ArcSwap::new(Arc::new(flow_history::FlowHistorySnapshot::default())));

pub fn flow_history_snapshot() -> Option<Arc<flow_history::FlowHistorySnapshot>> {
    if !is_active() {
        return None;
    }
    Some(FLOW_HISTORY.load_full())
}

/// 3a cluster-1 increment 2: the latest published circuit temporal-heatmap
/// snapshot. `None` when the actor is inactive (kernel mode) — callers then
/// keep the legacy `THROUGHPUT_TRACKER` source (the source-dispatch pattern).
static CIRCUIT_HEATMAP: Lazy<ArcSwap<circuit_heatmap::CircuitHeatmapSnapshot>> =
    Lazy::new(|| ArcSwap::new(Arc::new(circuit_heatmap::CircuitHeatmapSnapshot::default())));

pub fn circuit_heatmap_snapshot() -> Option<Arc<circuit_heatmap::CircuitHeatmapSnapshot>> {
    if !is_active() {
        return None;
    }
    Some(CIRCUIT_HEATMAP.load_full())
}

/// 3a group-1 increment 2: the latest published per-circuit QoO snapshot.
/// `None` when the actor is inactive (kernel mode) — callers then keep the
/// legacy `THROUGHPUT_TRACKER` source.
static CIRCUIT_QOO: Lazy<ArcSwap<circuit_qoo::CircuitQooSnapshot>> =
    Lazy::new(|| ArcSwap::new(Arc::new(circuit_qoo::CircuitQooSnapshot::default())));

pub fn circuit_qoo_snapshot() -> Option<Arc<circuit_qoo::CircuitQooSnapshot>> {
    if !is_active() {
        return None;
    }
    Some(CIRCUIT_QOO.load_full())
}

/// The subscriber-IP → product circuit-id join for the heatmap fold (the same
/// catalog longest-prefix join `join_by_circuit` performs).
fn resolve_circuit_id_for_host(ip: &IpAddr) -> Option<String> {
    let key = XdpIpAddress::from(*ip);
    let catalog = lqos_network_devices::network_devices_catalog();
    catalog
        .device_longest_match_for_ip(&key)
        .map(|(_, device)| device.circuit_id.clone())
        .filter(|id| !id.trim().is_empty())
}

/// 3b DEFECT 1 (rev 840): the shared circuit→parent-node attribution. The
/// catalog keys circuits by `circuit_id` (`c1`), but the network.json tree keys
/// nodes by NAME (`s10-a-ap0`); joining on the circuit id silently never
/// matches, which emptied the tree live-view, the site/global heatmaps, and the
/// LTS per-site. Map each circuit to the catalog device's `parent_node`
/// (several circuits may share a parent). Callers resolve the name against
/// their network.json snapshot.
///
/// The map is a pure function of the three published snapshots named by
/// [`CircuitParentCacheKey`], so it is rebuilt only when one of them changes
/// and shared by `Arc` otherwise: an unchanged world costs one `Arc::clone` per
/// poll instead of the seven `String`s per circuit a rebuild allocates. Readers
/// treat the returned map as immutable.
pub(crate) fn circuit_parent_node_by_id() -> Arc<FxHashMap<String, String>> {
    let shaped = lqos_network_devices::shaped_devices_catalog();
    let dynamic = lqos_network_devices::dynamic_circuits_snapshot();
    let effective_parents = crate::shaped_devices_tracker::effective_circuit_parents_snapshot();
    let key = circuit_parent_cache_key(&shaped, &dynamic, Arc::clone(&effective_parents));
    CIRCUIT_PARENT_CACHE.lock().get_or_build(key, || {
        let devices = shaped
            .iter_devices()
            .chain(dynamic.iter().map(|circuit| &circuit.shaped))
            .map(|device| (device.circuit_id.clone(), device.parent_node.clone()));
        circuit_parent_node_by_id_from(devices, |circuit_id| {
            crate::shaped_devices_tracker::effective_parent_for_circuit_in(
                &effective_parents,
                circuit_id,
            )
            .map(|parent| parent.name.clone())
        })
    })
}

/// The published snapshots the circuit→parent join is derived from, with the
/// hook that invalidates each:
///
/// - `shaped_generation` — the `lqos_network_devices` monotonic shaped-devices
///   generation, bumped by `publish_shaped_devices` /
///   `swap_shaped_devices_snapshot`.
/// - `dynamic_attribution_stamp` — content stamp over the dynamic overlay's
///   attribution fields. Identity cannot be used: the bridge-activity feed
///   (`ReportBridgeActivity`) republishes the overlay whenever `last_seen_unix`
///   advances, changing the `Arc` without changing a single attribution.
/// - `effective_parents` — the topology effective-parent map, replaced wholesale
///   by `publish_shaping_inputs`; `Arc` identity is the publication. The key
///   holds the `Arc`, so a later publication cannot free the snapshot whose
///   address the comparison reads.
struct CircuitParentCacheKey {
    shaped_generation: u64,
    dynamic_attribution_stamp: u64,
    effective_parents: Arc<FxHashMap<String, RuntimeCircuitParent>>,
}

impl CircuitParentCacheKey {
    fn matches(&self, other: &Self) -> bool {
        self.shaped_generation == other.shaped_generation
            && self.dynamic_attribution_stamp == other.dynamic_attribution_stamp
            && Arc::ptr_eq(&self.effective_parents, &other.effective_parents)
    }
}

/// One-entry cache for the circuit→parent join; `None` until the first build.
#[derive(Default)]
struct CircuitParentCache {
    entry: Option<(CircuitParentCacheKey, Arc<FxHashMap<String, String>>)>,
}

impl CircuitParentCache {
    /// Returns the cached join when `key` still matches the snapshots it was
    /// built from, otherwise builds through `build` and adopts the result.
    fn get_or_build(
        &mut self,
        key: CircuitParentCacheKey,
        build: impl FnOnce() -> FxHashMap<String, String>,
    ) -> Arc<FxHashMap<String, String>> {
        if let Some((cached_key, cached)) = &self.entry
            && cached_key.matches(&key)
        {
            return Arc::clone(cached);
        }
        let map = Arc::new(build());
        self.entry = Some((key, Arc::clone(&map)));
        map
    }
}

/// Content stamp over the dynamic overlay's attribution fields — the only two
/// fields the join reads.
///
/// The hashed set IS the join's read set over the dynamic rows
/// (`circuit_id` + `parent_node`, see [`circuit_parent_node_by_id_from`]): the
/// join keys on the id and resolves the parent from `parent_node`. A field the
/// join learns to read must be hashed here in the same change — otherwise the
/// key under-invalidates and the join serves a stale attribution until another
/// input moves. That extension point is the pair of `hash` calls below.
fn dynamic_attribution_stamp(dynamic: &[lqos_network_devices::DynamicCircuit]) -> u64 {
    let mut hasher = DefaultHasher::new();
    dynamic.len().hash(&mut hasher);
    for circuit in dynamic {
        circuit.shaped.circuit_id.hash(&mut hasher);
        circuit.shaped.parent_node.hash(&mut hasher);
    }
    hasher.finish()
}

/// The cache key for one published world: each of the three snapshots the join
/// derives from, reduced to its own invalidation signal. Pure, so a test can
/// assert the field→source wiring against explicit snapshots instead of racing
/// the process-global publishers.
fn circuit_parent_cache_key(
    shaped: &lqos_network_devices::ShapedDevicesCatalog,
    dynamic: &[lqos_network_devices::DynamicCircuit],
    effective_parents: Arc<FxHashMap<String, RuntimeCircuitParent>>,
) -> CircuitParentCacheKey {
    CircuitParentCacheKey {
        shaped_generation: shaped.generation(),
        dynamic_attribution_stamp: dynamic_attribution_stamp(dynamic),
        effective_parents,
    }
}

/// The circuit→parent join cache. Only [`circuit_parent_node_by_id`] touches it;
/// the lock serializes the analytics poll thread and the tree/site heatmap
/// readers, and a lost race can at worst rebuild the same map twice.
static CIRCUIT_PARENT_CACHE: Lazy<parking_lot::Mutex<CircuitParentCache>> =
    Lazy::new(|| parking_lot::Mutex::new(CircuitParentCache::default()));

/// Pure core of [`circuit_parent_node_by_id`]: prefer the effective parent,
/// fall back to the catalog's configured `parent_node`. Extracted so the
/// precedence is unit-testable on a **differing** `(configured, effective)`
/// input — the live runtime catalog stores the effective parent in BOTH fields
/// (`runtime_inputs.rs`), so a live-only test can never exercise the preference
/// (the differing-input unit test below).
fn circuit_parent_node_by_id_from<I, F>(
    devices: I,
    effective_parent: F,
) -> FxHashMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
    F: Fn(&str) -> Option<String>,
{
    let mut parents: FxHashMap<String, String> = FxHashMap::default();
    for (circuit_id, configured_parent) in devices {
        let circuit_id = circuit_id.trim();
        if circuit_id.is_empty() {
            continue;
        }
        // §lqos-74t.40 pin 4: the applied (effective) attribution wins over the
        // catalog's configured `parent_node`, so a circuit cannot attach to a
        // stale/synthetic parent.
        let parent_node = effective_parent(circuit_id)
            .unwrap_or(configured_parent)
            .trim()
            .to_string();
        if parent_node.is_empty() {
            continue;
        }
        parents.entry(circuit_id.to_string()).or_insert(parent_node);
    }
    parents
}

/// §`lqos-74t.47.1.2` R3: the circuit ids whose parent node is the synthetic
/// ORPHAN umbrella (a non-entity). Excluded from the per-flow QoO pool, matching
/// the ring fold's exclusion.
fn orphans_umbrella_circuits(parent_by_circuit: &FxHashMap<String, String>) -> FxHashSet<String> {
    let orphan_parent = lqos_network_devices::with_network_json_read(|net_json| {
        net_json
            .get_nodes_when_ready()
            .iter()
            .find(|node| node.id.as_deref() == Some(lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID))
            .map(|node| node.name.clone())
    });
    let Some(orphan_parent) = orphan_parent else {
        return FxHashSet::default();
    };
    parent_by_circuit
        .iter()
        .filter(|(_, parent)| **parent == orphan_parent)
        .map(|(circuit_id, _)| circuit_id.clone())
        .collect()
}

/// The circuit's tree-node names (self-inclusive parent chain), resolved via
/// the shared [`circuit_parent_node_by_id`] attribution. Used by the pooled QoO
/// node rollup.
pub(crate) fn circuit_ancestors_for(
    circuit_id: &str,
    parent_by_circuit: &FxHashMap<String, String>,
) -> Vec<String> {
    let Some(parent_node) = parent_by_circuit.get(circuit_id) else {
        return Vec::new();
    };
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes = net_json.get_nodes_when_ready();
        let Some(node_idx) = nodes.iter().position(|node| node.name == *parent_node) else {
            return Vec::new();
        };
        // §lqos-74t.40 pin 4 (PARTIAL row exclusion corrected): the synthetic
        // `orphans` umbrella is a NON-ENTITY — a circuit attributed to it
        // contributes to NO site. Hiding only its row left the ancestor-chain
        // fold to inflate the root (WestRedd) via the umbrella.
        if nodes[node_idx].id.as_deref() == Some(lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID) {
            return Vec::new();
        }
        nodes[node_idx]
            .parents
            .iter()
            .filter_map(|&idx| nodes.get(idx).map(|node| node.name.clone()))
            .collect()
    })
}

/// §lqos-74t.40 pin 4: index each tree node to its member circuits via the
/// shared circuit→parent attribution + the node ancestor chain (`node.parents`,
/// self-inclusive). A circuit attributed to the synthetic `orphans` umbrella is
/// a **non-entity**: it is dropped entirely, so it can never inflate an ancestor
/// (notably the root / WestRedd) through the chain — hiding only the umbrella's
/// own row was insufficient (the ancestor-chain fold bounded item). Pure and
/// unit-gated (`root_excludes_the_orphan_umbrella`).
pub(crate) fn node_circuits_by_index<'a>(
    nodes: &[lqos_config::NetworkJsonNode],
    parent_by_circuit: &FxHashMap<String, String>,
    circuits: impl Iterator<Item = &'a str>,
) -> FxHashMap<usize, Vec<&'a str>> {
    let index_by_name: FxHashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.name.as_str(), idx))
        .collect();
    let mut node_circuits: FxHashMap<usize, Vec<&'a str>> = FxHashMap::default();
    for circuit_id in circuits {
        let Some(parent_node) = parent_by_circuit.get(circuit_id) else {
            continue;
        };
        let Some(&node_idx) = index_by_name.get(parent_node.as_str()) else {
            continue;
        };
        if nodes[node_idx].id.as_deref() == Some(lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID) {
            continue;
        }
        for &ancestor in &nodes[node_idx].parents {
            node_circuits.entry(ancestor).or_default().push(circuit_id);
        }
    }
    node_circuits
}

/// The per-FlowId cumulative seed for the interval deltas: the DELIVERED
/// (shaped) byte counters (the tab rate; 3b rev 866) plus the sent packet
/// counters (the 3b protocol splits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FlowSeed {
    download_bytes: u64,
    upload_bytes: u64,
    sent_pkts_down: u64,
    sent_pkts_up: u64,
}

/// Converts a cumulative-counter delta over `elapsed_ms` into a per-second
/// value.
fn per_second(delta: u64, elapsed_ms: u64) -> u64 {
    if elapsed_ms == 0 {
        return 0;
    }
    ((delta as u128 * 1_000) / elapsed_ms as u128).min(u64::MAX as u128) as u64
}

/// 3a fill follow-up + 3b §1.1: per-flow interval rates by differencing the
/// cumulative counters across polls, keyed by FlowId. Returns the DIRECTIONAL
/// per-flow bytes/second (down/up separately; `.65` — the Shaper Top ASN
/// widgets AND the circuit page Top-ASN/Flows tabs read this; first sight / a
/// counter reset yields no rate and a reader falls back to the lifetime
/// average), and the per-protocol packets/second aggregate (the
/// `GetCurrentThroughput` splits; rev 834 ruling c — the same seed pattern, so
/// the CLASSIFIED split sum tracks the all-protocol sent pps fold up to the
/// Unknown-transport residual). Absent flows drop their seed.
fn compute_flow_rates(
    seeds: &mut FxHashMap<analytics_ipc::FlowId, FlowSeed>,
    flows: &[analytics_ipc::FlowRow],
    elapsed_ms: u64,
) -> (
    FxHashMap<analytics_ipc::FlowId, DownUpOrder<u64>>,
    ProtocolPacketRates,
) {
    let mut directional: FxHashMap<analytics_ipc::FlowId, DownUpOrder<u64>> =
        FxHashMap::default();
    let mut protocol = ProtocolPacketRates::default();
    let mut fresh: FxHashMap<analytics_ipc::FlowId, FlowSeed> = FxHashMap::default();
    for flow in flows {
        let current = FlowSeed {
            // 3b (rev 866): difference the DELIVERED (shaped) per-flow bytes —
            // the rate column/tab read delivered; `actual` is the demand.
            download_bytes: flow.shaped.download_bytes,
            upload_bytes: flow.shaped.upload_bytes,
            sent_pkts_down: flow.sent_pkts_down,
            sent_pkts_up: flow.sent_pkts_up,
        };
        if elapsed_ms > 0
            && let Some(previous) = seeds.get(&flow.id)
        {
            let bytes = current
                .download_bytes
                .checked_sub(previous.download_bytes)
                .zip(current.upload_bytes.checked_sub(previous.upload_bytes));
            if let Some((down, up)) = bytes {
                // `.65`: the down/up split is the ONLY per-flow interval rate
                // (the Shaper Top ASN widgets AND the circuit page tabs read
                // it; the legacy combined map is retired).
                directional.insert(
                    flow.id.clone(),
                    DownUpOrder::new(per_second(down, elapsed_ms), per_second(up, elapsed_ms)),
                );
            }
            let packets = current
                .sent_pkts_down
                .checked_sub(previous.sent_pkts_down)
                .zip(current.sent_pkts_up.checked_sub(previous.sent_pkts_up));
            if let Some((down, up)) = packets {
                protocol.add(
                    flow.id.protocol,
                    per_second(down, elapsed_ms),
                    per_second(up, elapsed_ms),
                );
            }
        }
        fresh.insert(flow.id.clone(), current);
    }
    *seeds = fresh;
    (directional, protocol)
}

/// The GeoTable join for the flow-history fold (ASN + ISO/name + lat/lon).
/// Shared with the 3a cluster-3 active-flow tabs.
pub(crate) fn resolve_flow_class(ip: IpAddr) -> flow_history::ResolvedClass {
    let owners = crate::throughput_tracker::flow_data::get_asn_name_and_country(ip);
    let (lat, lon) = crate::throughput_tracker::flow_data::get_asn_lat_lon(ip);
    flow_history::ResolvedClass {
        asn: crate::throughput_tracker::flow_data::lookup_asn_id(ip),
        country_iso: owners.flag,
        country_name: owners.country,
        lat,
        lon,
    }
}

/// Resolves the analytics socket path: the `LIBREQOS_ANALYTICS_SOCKET`
/// environment variable wins (it is the same variable the bridge
/// launch reads — a paired deployment pins it once), then the config
/// field, then the documented default.
pub fn analytics_socket_path(config: &lqos_config::DataplaneBridgeConfig) -> PathBuf {
    std::env::var_os("LIBREQOS_ANALYTICS_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&config.analytics_socket))
}

/// The SINGLE OWNER of the "is the analytics socket active, and where" predicate
/// (the reviewer `rev 4765` R1): active iff `[dataplane_bridge]` is present OR
/// `LIBREQOS_ANALYTICS_SOCKET` is set; the env wins for the path. The broker, the
/// analytics actor, and the supervisor MUST all use this so their gates cannot
/// diverge again (the broker once skipped the env case ⇒ the adopt never ran).
pub fn analytics_socket_path_if_active(config: &lqos_config::Config) -> Option<PathBuf> {
    let env_socket = std::env::var_os("LIBREQOS_ANALYTICS_SOCKET").is_some();
    if config.dataplane_bridge.is_none() && !env_socket {
        return None;
    }
    let settings = config.dataplane_bridge.clone().unwrap_or_default();
    Some(analytics_socket_path(&settings))
}

/// Starts the bridge analytics actor (idempotent). Active only when the
/// `[dataplane_bridge]` section is present or the analytics socket env
/// variable is set; otherwise returns without spawning (kernel source).
/// K1 §1.4: touch the dynamic-circuit store's `last_seen` for circuits the
/// bridge observed active this poll. This is the liveness backstop for the
/// RADIUS-interim-stall class; the kernel-observation feed is a separate arm.
fn report_bridge_liveness(joined: &FxHashMap<String, CircuitLiveRow>) {
    let active: Vec<String> = joined
        .iter()
        .filter(|(_, row)| {
            row.bytes_per_second.down > 0
                || row.bytes_per_second.up > 0
                || row.shaped_bytes_per_second.down > 0
                || row.shaped_bytes_per_second.up > 0
        })
        .map(|(circuit_id, _)| circuit_id.clone())
        .collect();
    if !active.is_empty() {
        lqos_network_devices::report_bridge_activity(&active);
    }
}

pub fn start_bridge_analytics(
    config: &lqos_config::Config,
    system_usage_tx: crossbeam_channel::Sender<tokio::sync::oneshot::Sender<SystemStats>>,
) {
    // R1 (the reviewer rev 4765): the SINGLE shared active/socket predicate.
    let Some(socket) = analytics_socket_path_if_active(config) else {
        debug!("Bridge analytics actor inactive: no [dataplane_bridge] config");
        return;
    };
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let settings = config.dataplane_bridge.clone().unwrap_or_default();
    if config.dataplane_bridge.is_none() {
        info!(
            "Bridge analytics actor active via LIBREQOS_ANALYTICS_SOCKET \
             (no [dataplane_bridge] section; pinned defaults)"
        );
    }
    // Pin the socket for the QueueStats consumers (cake_watcher) — the same
    // socket the snapshot poll uses.
    let _ = ANALYTICS_SOCKET.set(socket.clone());
    let interval = Duration::from_millis(
        settings
            .stats_poll_interval_ms
            .max(MIN_POLL_INTERVAL.as_millis() as u64),
    );
    // 3a LTS trigger (rev 828): the periodic Insight throughput submission
    // was orphaned when K3-A deleted the kernel throughput loop. Re-home it on
    // this cold-path actor at the configured collation cadence, guarded by
    // gather_stats + is_active() (the payload builders already re-check the
    // license + gather_stats).
    let bridge_active = is_active();
    let lts_enabled = config.long_term_stats.gather_stats && bridge_active;
    let lts_period =
        Duration::from_secs(u64::from(config.long_term_stats.collation_period_seconds.max(1)));
    let lts_trigger = LtsSubmitTrigger::new(lts_enabled, lts_period, system_usage_tx);
    // `lqos-74t.2.1` instrument (removal gate 2026-12-31, DRIVER-owned): the
    // arm-time submission decision — a disabled trigger never fires, so this is
    // the FIRST place a never-submitting box is visible.
    info!(target: "lqos_lts_volume",
        "LTS submit trigger armed: enabled={lts_enabled} (gather_stats={} bridge_analytics_active={bridge_active}) period={lts_period:?}",
        config.long_term_stats.gather_stats,
    );
    info!(
        "Bridge analytics actor polling {} every {:?} (full population ≤ {})",
        socket.display(),
        interval,
        FULL_POPULATION_LIMIT
    );
    let consumer_socket = socket.clone();
    std::thread::Builder::new()
        .name("bridge-analytics".into())
        .spawn(move || actor(socket, interval, lts_trigger))
        .map(|_| ())
        .unwrap_or_else(|err| {
            warn!("Failed to spawn bridge analytics actor: {err:?}");
        });
    // Flow-completion feed (`lqos-74t.2.x`): a DEDICATED drain thread (not the
    // 1 s snapshot tick) over the bridge's completion ring, with a durable
    // `(epoch, seq)` cursor. The placeholder bridge arm returns
    // `CollectorUnavailable`, so this idles and the snapshot export stays the
    // fallback (`ring_active()` gates the double export).
    let cursor_path = config
        .resolved_state_directory()
        .join("completion_cursor.json");
    completion_consumer::spawn(consumer_socket, cursor_path);
}

/// Cold-path cadence gate for the LTS/Insight throughput submission: armed on
/// the first tick, fires once per `period` thereafter.
#[derive(Debug)]
struct LtsSubmitCadence {
    period: Duration,
    last: Option<Instant>,
}

impl LtsSubmitCadence {
    fn new(period: Duration) -> Self {
        Self { period, last: None }
    }

    /// True when `now` is at least one period past the last armed point.
    /// The first call only arms (never fires immediately). PURE aside from
    /// `self`.
    fn due(&mut self, now: Instant) -> bool {
        match self.last {
            None => {
                self.last = Some(now);
                false
            }
            Some(last) if now.saturating_duration_since(last) >= self.period => {
                self.last = Some(now);
                true
            }
            _ => false,
        }
    }
}

/// The LTS/Insight throughput-submission trigger. `counter` advances once per
/// actor tick (the legacy ~1 Hz semantics that gate the 60-tick shaper
/// utilization payload). PURE decision via [`lts_submit_due`]; `on_tick` has
/// the spawn side effect.
struct LtsSubmitTrigger {
    enabled: bool,
    cadence: LtsSubmitCadence,
    system_usage_tx: crossbeam_channel::Sender<tokio::sync::oneshot::Sender<SystemStats>>,
    counter: u8,
}

impl LtsSubmitTrigger {
    fn new(
        enabled: bool,
        period: Duration,
        system_usage_tx: crossbeam_channel::Sender<tokio::sync::oneshot::Sender<SystemStats>>,
    ) -> Self {
        Self {
            enabled,
            cadence: LtsSubmitCadence::new(period),
            system_usage_tx,
            counter: 0,
        }
    }

    /// One actor tick: advance the legacy counter and, when the guard + cadence
    /// allow, spawn the submission off the poll thread. Side effects: may spawn
    /// a named thread that enqueues the LTS payload.
    fn on_tick(&mut self, now: Instant) {
        self.counter = self.counter.wrapping_add(1);
        if !lts_submit_due(self.enabled, &mut self.cadence, now) {
            return;
        }
        let system_usage_tx = self.system_usage_tx.clone();
        let counter = self.counter;
        // The bridge snapshot is already normalized per-second, so the legacy
        // tick-normalization scale is 1.0 (the old 1 Hz caller passed ~1.0).
        let _ = std::thread::Builder::new()
            .name("Throughput Stats Submit".into())
            .spawn(move || {
                crate::throughput_tracker::stats_submission::submit_throughput_stats(
                    1.0,
                    counter,
                    system_usage_tx,
                );
            });
    }
}

/// The trigger decision (the guard + the cadence), factored pure for the clock
/// oracle: disabled never fires and never arms.
fn lts_submit_due(enabled: bool, cadence: &mut LtsSubmitCadence, now: Instant) -> bool {
    enabled && cadence.due(now)
}

/// The analytics socket pinned by the actor (bridge mode only).
pub fn analytics_socket() -> Option<PathBuf> {
    ANALYTICS_SOCKET.get().cloned()
}

/// `.115`: the queue snapshot is built from the actor's existing full-population
/// bulk `QueueStats` poll. It is a first-class, always-on snapshot keyed by
/// product circuit id — no demand-driven interest or per-circuit watcher.
const RAW_QUEUE_STALE_FLOOR_MS: u64 = 2_000;
/// The actor poll interval, stamped at actor start (the snapshot refresh bound).
static RAW_QUEUE_REFRESH_MS: AtomicU64 = AtomicU64::new(1_000);

#[derive(Clone, Debug)]
struct QueueSampleProvenance {
    sampled_at_unix_ms: Option<u64>,
    elapsed_ms: Option<u64>,
    cadence_ms: u64,
    sample_epoch_unix_ms: u64,
    sample_seq: u64,
    actor_gap: bool,
    counter_reset: bool,
    received_at: Instant,
}

#[derive(Clone, Debug)]
struct QueueSnapshotEntry {
    download: QueueSampleDirection,
    upload: QueueSampleDirection,
    acm: Option<lqos_bus::AcmCircuitSample>,
    provenance: QueueSampleProvenance,
}

#[derive(Default)]
struct QueueSnapshot {
    entries: FxHashMap<String, Arc<QueueSnapshotEntry>>,
}

static QUEUE_SNAPSHOT: Lazy<ArcSwap<QueueSnapshot>> =
    Lazy::new(|| ArcSwap::from_pointee(QueueSnapshot::default()));

fn raw_queue_entry(
    row: &QdiscDetailRow,
    reply: &analytics_ipc::QueueStatsReply,
    received_at: Instant,
) -> Arc<QueueSnapshotEntry> {
    Arc::new(QueueSnapshotEntry {
        download: raw_queue_direction(&row.download),
        upload: raw_queue_direction(&row.upload),
        acm: row.acm.as_deref().map(acm_circuit),
        provenance: QueueSampleProvenance {
            sampled_at_unix_ms: reply.sampled_at_unix_ms,
            elapsed_ms: reply.elapsed_ms,
            cadence_ms: reply.cadence_ms,
            sample_epoch_unix_ms: reply.sample_epoch_unix_ms,
            sample_seq: reply.sample_seq,
            actor_gap: reply.actor_gap,
            counter_reset: reply.counter_reset,
            received_at,
        },
    })
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// ACM Phase-0: bridge detector row -> the bus/UI view. The bridge field is
/// additive; `None` (detector off / no telemetry) stays `None` (never zeros).
fn acm_class(class: analytics_ipc::AcmClassification) -> lqos_bus::AcmClass {
    use analytics_ipc::AcmClassification as From;
    match class {
        From::Local => lqos_bus::AcmClass::Local,
        From::Shared => lqos_bus::AcmClass::Shared,
        From::Ambiguous => lqos_bus::AcmClass::Ambiguous,
        From::AppLimited => lqos_bus::AcmClass::AppLimited,
        From::OwnQueue => lqos_bus::AcmClass::OwnQueue,
        From::Unclassified => lqos_bus::AcmClass::Unclassified,
    }
}

fn acm_direction(row: &analytics_ipc::AcmDirectionRow) -> lqos_bus::AcmDirectionSample {
    lqos_bus::AcmDirectionSample {
        class: acm_class(row.class),
        samples: row.samples,
        flows: row.flows,
        inflated_flows: row.inflated_flows,
        base_rtt_us: row.base_rtt_us,
        p50_rtt_us: row.p50_rtt_us,
        p90_rtt_us: row.p90_rtt_us,
        fastest_flow_p50_us: row.fastest_flow_p50_us,
        slowest_flow_p50_us: row.slowest_flow_p50_us,
        fastest_flow_bps: row.fastest_flow_bps,
        slowest_flow_bps: row.slowest_flow_bps,
        local_sojourn_p99_us: row.local_sojourn_p99_us,
        delivered_bytes: row.delivered_bytes,
        offered_bytes: row.offered_bytes,
        delivered_bps: row.delivered_bps,
        offered_bps: row.offered_bps,
        retransmits: row.retransmits,
        cake_active_flows: row.cake_active_flows,
        flow_buckets: row.flow_buckets,
        way_directs: row.way_directs,
        way_hits: row.way_hits,
        way_misses: row.way_misses,
        way_collisions: row.way_collisions,
        leaf_memory_bytes: row.leaf_memory_bytes,
    }
}

fn acm_virtual_lane_state(
    state: analytics_ipc::AcmVirtualLaneState,
) -> lqos_bus::AcmVirtualLaneState {
    use analytics_ipc::AcmVirtualLaneState as From;
    match state {
        From::Entry => lqos_bus::AcmVirtualLaneState::Entry,
        From::Drain => lqos_bus::AcmVirtualLaneState::Drain,
        From::Hold => lqos_bus::AcmVirtualLaneState::Hold,
        From::Probe => lqos_bus::AcmVirtualLaneState::Probe,
        From::BlindHold => lqos_bus::AcmVirtualLaneState::BlindHold,
        From::Dissolving => lqos_bus::AcmVirtualLaneState::Dissolving,
    }
}

fn acm_lane_direction(dir: analytics_ipc::AcmDirection) -> lqos_bus::AcmDirection {
    match dir {
        analytics_ipc::AcmDirection::Download => lqos_bus::AcmDirection::Download,
        analytics_ipc::AcmDirection::Upload => lqos_bus::AcmDirection::Upload,
    }
}

fn acm_virtual_lane(row: &analytics_ipc::AcmVirtualLaneRow) -> lqos_bus::AcmVirtualLaneSample {
    lqos_bus::AcmVirtualLaneSample {
        direction: acm_lane_direction(row.direction),
        lane_epoch: row.lane_epoch,
        state: acm_virtual_lane_state(row.state),
        lane_rate_bps: row.lane_rate_bps,
        plan_rate_bps: row.plan_rate_bps,
        achieved_bps: row.achieved_bps,
        base_rtt_us: row.base_rtt_us,
        delta_rtt_us: row.delta_rtt_us,
        member_flows: row.member_flows,
        member_ipv6_hosts: row.member_ipv6_hosts,
        queued_pkts: row.queued_pkts,
        aqm_marks: row.aqm_marks,
        aqm_drops: row.aqm_drops,
        overflow_drops: row.overflow_drops,
        deq_bytes: row.deq_bytes,
        drain_pulses: row.drain_pulses,
        probe_steps: row.probe_steps,
    }
}

fn acm_circuit(row: &analytics_ipc::AcmCircuitRow) -> lqos_bus::AcmCircuitSample {
    lqos_bus::AcmCircuitSample {
        class: acm_class(row.class),
        confidence: row.confidence,
        download: acm_direction(&row.download),
        upload: acm_direction(&row.upload),
        virtual_lane: row.virtual_lane.as_ref().map(acm_virtual_lane),
        virtual_lane_upload: row.virtual_lane_upload.as_ref().map(acm_virtual_lane),
    }
}

/// The bus/UI view of one circuit's bridge ACM row (`None` when the detector
/// is off or the bridge attached no row).
pub(crate) fn acm_sample(row: &QdiscDetailRow) -> Option<lqos_bus::AcmCircuitSample> {
    row.acm.as_deref().map(acm_circuit)
}

fn queue_diffserv_mode(mode: analytics_ipc::QdiscDiffservMode) -> lqos_bus::QueueDiffservMode {
    match mode {
        analytics_ipc::QdiscDiffservMode::Unknown => lqos_bus::QueueDiffservMode::Unknown,
        analytics_ipc::QdiscDiffservMode::Diffserv4 => lqos_bus::QueueDiffservMode::Diffserv4,
        analytics_ipc::QdiscDiffservMode::Diffserv8 => lqos_bus::QueueDiffservMode::Diffserv8,
    }
}

/// Representative estimate for a log2-bucket upper edge (0.75 * upper).
///
/// `cake_core` encodes a quantile as the bucket upper bound `2^(bin+1) - 1`
/// (bin 0 is 0); only those edges are dequantized, while exact/non-edge
/// readings pass through unchanged. Shared by the API snapshot, the CAKE
/// watcher and Shaping Impact so every consumer agrees on the same value.
pub(crate) fn representative_sojourn_ns(raw_upper_ns: u64) -> u64 {
    if raw_upper_ns == 0 {
        return 0;
    }
    let is_bucket_upper_edge =
        raw_upper_ns == u64::MAX || raw_upper_ns.checked_add(1).is_some_and(|n| n.is_power_of_two());
    if is_bucket_upper_edge {
        raw_upper_ns.saturating_sub(raw_upper_ns / 4)
    } else {
        raw_upper_ns
    }
}

/// Microseconds form of [`representative_sojourn_ns`].
pub(crate) fn representative_sojourn_us(raw_sojourn_ns: u64) -> u32 {
    (representative_sojourn_ns(raw_sojourn_ns) / 1_000).min(u64::from(u32::MAX)) as u32
}

/// Consumer value for a tin's wire `sojourn_p99_ns`: modern wires with a
/// measured sample use the representative estimate; legacy/zero-sample wires
/// keep the raw value.
pub(crate) fn queue_tin_sojourn_ns(raw_sojourn_ns: u64, modern: bool, samples: u64) -> u64 {
    if modern && samples > 0 {
        representative_sojourn_ns(raw_sojourn_ns)
    } else {
        raw_sojourn_ns
    }
}

fn raw_queue_direction(row: &analytics_ipc::QdiscDirectionRow) -> QueueSampleDirection {
    // The bridge wire carries cumulative sent bytes only per CAKE tin; a
    // non-CAKE direction has no cumulative counters (never a fake zero).
    let tins_available = !row.tins.is_empty();
    let counters_available = tins_available;
    let modern = row.tin_count > 0;
    let tins = if tins_available {
        row.tins
            .iter()
            .enumerate()
            .map(|(index, tin)| QueueSampleTin {
                tin: if modern {
                    tin.tin
                } else {
                    index.min(u8::MAX as usize) as u8
                },
                sent_bytes: tin.sent_bytes,
                backlog_bytes: tin.backlog_bytes,
                sojourn_p99_ns: queue_tin_sojourn_ns(
                    tin.sojourn_p99_ns,
                    modern,
                    tin.sojourn_samples,
                ),
                sojourn_samples: modern.then_some(tin.sojourn_samples),
                drop_pkts: modern.then_some(tin.drop_pkts),
                aqm_marks: modern.then_some(tin.aqm_marks),
            })
            .collect()
    } else {
        Vec::new()
    };
    QueueSampleDirection {
        kind: if tins_available { "cake" } else { "none" }.to_string(),
        tins_available,
        counters_available,
        diffserv_mode: queue_diffserv_mode(row.diffserv_mode),
        tin_count: row.tin_count,
        sojourn_window_ms: row.sojourn_window_ms,
        per_tin_counters: modern,
        sent_bytes: counters_available.then(|| {
            row.tins
                .iter()
                .fold(0_u64, |sum, tin| sum.saturating_add(tin.sent_bytes))
        }),
        drop_pkts: counters_available.then_some(row.drop_pkts),
        aqm_marks: counters_available.then_some(row.aqm_marks),
        backlog_bytes: row
            .tins
            .iter()
            .fold(0_u64, |sum, tin| sum.saturating_add(tin.backlog_bytes)),
        queue_depth_pkts: row.queue_depth_pkts,
        memory_used: row.memory_used,
        tins,
    }
}

/// `.115`: a bridge-analytics snapshot for one circuit, read **only** from the
/// in-process snapshot published by the actor's full-population poll. It never
/// opens the analytics socket and never records demand/interest.
pub fn raw_queue_snapshot(circuit_id: &str) -> Option<QueueStoreTransit> {
    if !is_active() {
        return None;
    }
    let snapshot = QUEUE_SNAPSHOT.load();
    let entry = snapshot.entries.get(circuit_id)?.clone();
    drop(snapshot);
    let provenance = &entry.provenance;
    // A reply without sample provenance (old bridge) is explicitly unavailable.
    let sampled_at = provenance.sampled_at_unix_ms?;
    let now = unix_now_ms();
    let cadence_ms = provenance.cadence_ms.max(1);
    let refresh_ms = RAW_QUEUE_REFRESH_MS.load(Ordering::Relaxed).max(cadence_ms);
    let observed_ms = provenance.elapsed_ms.unwrap_or(cadence_ms);
    let stale_after_ms = (observed_ms.saturating_mul(2))
        .max(cadence_ms.saturating_mul(2))
        .max(refresh_ms.saturating_mul(2))
        .max(RAW_QUEUE_STALE_FLOOR_MS);
    let sample_age_ms = now.checked_sub(sampled_at);
    let cache_age_ms = u64::try_from(provenance.received_at.elapsed().as_millis()).ok();
    let clock_step = now < sampled_at;
    let stale = clock_step
        || sample_age_ms.is_none_or(|age| age > stale_after_ms)
        || cache_age_ms.is_none_or(|age| age > stale_after_ms);
    let invalid_window = clock_step || provenance.counter_reset;
    let down = entry.download.clone();
    let up = entry.upload.clone();
    let per_direction = !(down.per_tin_counters || up.per_tin_counters);
    Some(QueueStoreTransit {
        history: Vec::new(),
        history_head: 0,
        current_download: CakeTransit {
            memory_used: down.memory_used,
        },
        current_upload: CakeTransit {
            memory_used: up.memory_used,
        },
        kind_down: down.kind.clone(),
        kind_up: up.kind.clone(),
        per_direction,
        snapshot: Some(QueueSampleSnapshot {
            sampled_at_unix_ms: sampled_at,
            now_unix_ms: now,
            sample_age_ms,
            cache_age_ms,
            clock_step,
            invalid_window,
            elapsed_ms: provenance.elapsed_ms,
            cadence_ms,
            stale_after_ms,
            sample_epoch_unix_ms: provenance.sample_epoch_unix_ms,
            sample_seq: provenance.sample_seq,
            actor_gap: provenance.actor_gap,
            stale,
            counter_reset: provenance.counter_reset,
            download: down,
            upload: up,
        }),
        history_len: 0,
        watch_expires_at_unix_ms: None,
        acm: entry.acm.clone(),
    })
}

/// K2 slice 2 consumers: one circuit's per-direction qdisc detail from the
/// bridge, resolved by PRODUCT circuit id through the actor's by-circuit
/// cache (the same IP-keyed join the live rates use). Bridge-only.
/// Returns `None` when the actor is inactive, the circuit is unknown, the
/// socket was never pinned, or the request fails — the caller renders
/// "unavailable" rather than fabricating a row.
/// `lqos-74t.204`: queue evidence for one blackhole candidate: whether its own
/// queue holds packets, and its cumulative count of packets the bridge REFUSED
/// at admission (parked by a move, or unowned), both directions summed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueEvidence {
    pub queue_nonempty: bool,
    pub refused_pkts: u64,
}

impl QueueEvidence {
    fn from_row(row: &QdiscDetailRow) -> Self {
        Self {
            queue_nonempty: row.download.queue_depth_pkts != 0
                || row.upload.queue_depth_pkts != 0,
            refused_pkts: row
                .download
                .refused_pkts
                .saturating_add(row.upload.refused_pkts),
        }
    }
}

/// `lqos-74t.204`: [`QueueEvidence`] for a set of blackhole candidates in ONE
/// chunked request per `QUEUE_STATS_CHUNK` slots (not one connection per
/// candidate: each fetch costs the collector cross-worker merges). A circuit
/// whose slot is unknown, or whose chunk failed, is absent from the map
/// (= QueueStats unavailable for it).
pub fn queue_evidence_for_circuits(circuit_ids: &[String]) -> std::collections::HashMap<String, QueueEvidence> {
    let mut out = std::collections::HashMap::new();
    if circuit_ids.is_empty() || !is_active() {
        return out;
    }
    let Some(socket) = ANALYTICS_SOCKET.get() else {
        return out;
    };
    let snap = snapshot();
    let mut slot_to_circuit: std::collections::HashMap<u64, &str> = std::collections::HashMap::new();
    let mut slots: Vec<u64> = Vec::with_capacity(circuit_ids.len());
    for id in circuit_ids {
        if let Some(row) = snap.by_circuit_id.get(id) {
            if slot_to_circuit.insert(row.bridge_circuit_id, id.as_str()).is_none() {
                slots.push(row.bridge_circuit_id);
            }
        }
    }
    for chunk in slots.chunks(QUEUE_STATS_CHUNK) {
        let Ok(reply) = connect_queue_stats(socket, chunk) else {
            continue;
        };
        for row in &reply.rows {
            if let Some(id) = slot_to_circuit.get(&row.slot_id) {
                out.insert((*id).to_string(), QueueEvidence::from_row(row));
            }
        }
    }
    out
}

pub fn queue_stats_for_circuit(circuit_id: &str) -> Option<QdiscDetailRow> {
    if !is_active() {
        return None;
    }
    let slot = snapshot()
        .by_circuit_id
        .get(circuit_id)
        .map(|row| row.bridge_circuit_id)?;
    let socket = ANALYTICS_SOCKET.get()?;
    connect_queue_stats(socket, &[slot])
        .ok()?
        .rows
        .into_iter()
        .next()
}

/// 3a A1: the wire's per-request slot bound (`analytics_ipc::MAX_QUEUE_STATS_IDS`).
/// A `connect_queue_stats` request may carry at most this many slot ids, and a
/// live box has far more circuits, so the bulk read CHUNKS into batches of this
/// size — still a bulk read, never a one-at-a-time `queue_stats_for_circuit` loop.
const QUEUE_STATS_CHUNK: usize = analytics_ipc::MAX_QUEUE_STATS_IDS;

/// 3a A1: the live `slot -> product circuit id` map from `snapshot().by_circuit_id`.
/// Slot 0 (`CircuitId::best_effort`) never has a leaf, so it is excluded (the
/// wire rejects it).
fn slot_to_circuit_id(snapshot: &BridgeStatsSnapshot) -> FxHashMap<u64, String> {
    snapshot
        .by_circuit_id
        .iter()
        .filter(|(_, row)| row.bridge_circuit_id != 0)
        .map(|(circuit_id, row)| (row.bridge_circuit_id, circuit_id.clone()))
        .collect()
}

/// 3a A1: fold one bulk reply's rows into the per-circuit CUMULATIVE drops/marks
/// (keyed by the LTS `circuit_hash`) + the observed queue-kind counts. The wire
/// carries no qdisc-kind field: a non-empty `tins` is the CAKE leaf marker, so
/// only the CAKE count is sourced (`htb`/`fq_codel` stay honest-empty, disclosed
/// in `docs/ga_release_notes.md`). Rows whose slot is unknown are skipped.
fn fold_queue_stats_rows(
    rows: &[QdiscDetailRow],
    slot_to_circuit: &FxHashMap<u64, String>,
) -> (Vec<(i64, DownUpOrder<u64>, DownUpOrder<u64>)>, QueueCounts) {
    let mut per_circuit = Vec::with_capacity(rows.len());
    let mut counts = QueueCounts::default();
    for row in rows {
        let Some(circuit_id) = slot_to_circuit.get(&row.slot_id) else {
            continue;
        };
        per_circuit.push((
            lqos_utils::hash_to_i64(circuit_id),
            DownUpOrder::new(row.download.drop_pkts, row.upload.drop_pkts),
            DownUpOrder::new(row.download.aqm_marks, row.upload.aqm_marks),
        ));
        if !row.download.tins.is_empty() {
            counts.cake += 1;
        }
        if !row.upload.tins.is_empty() {
            counts.cake += 1;
        }
    }
    (per_circuit, counts)
}

/// 3a A1: ONE batched bridge qdisc read over every live circuit
/// (`snapshot().by_circuit_id`), feeding BOTH the LTS `circuit_cake_{drops,marks}`
/// and B2's `ExecutiveSummaryHeader` queue counts from the SAME read. The
/// per-circuit counters land in `ALL_QUEUE_SUMMARY`, which keeps each circuit's
/// previous value so `iterate_queues` still yields the per-interval DELTA the LTS
/// contract wants; `queue_stats_stale` reflects this source (a failed or
/// empty-but-nonzero-slots read ⇒ `true`), never a hardwired `false`. Cold path:
/// the actor calls it once per poll; the requests are chunked to the wire bound.
/// §lqos-74t.8.1 localizer: the previous poll's raw cumulative drop/mark sums,
/// so one trace line shows whether the wire counters INCREASED (a lone
/// `raw_drop>0 && total_drop==0` is normal until the delta is non-zero).
static QUEUE_STATS_TRACE_PREV: Lazy<parking_lot::Mutex<Option<(u64, u64, u64, u64)>>> =
    Lazy::new(|| parking_lot::Mutex::new(None));

fn refresh_queue_stats(socket: &Path) {
    if !is_active() {
        return;
    }
    let snapshot = snapshot();
    let slot_to_circuit = slot_to_circuit_id(&snapshot);
    let mut slots: Vec<u64> = slot_to_circuit.keys().copied().collect();
    slots.sort_unstable();
    let mut per_circuit: Vec<(i64, DownUpOrder<u64>, DownUpOrder<u64>)> =
        Vec::with_capacity(slots.len());
    let mut impact_qdisc_rows: Vec<(String, analytics_ipc::QdiscDetailRow)> =
        Vec::with_capacity(slots.len());
    let mut counts = QueueCounts::default();
    let mut failed = false;
    let mut fresh_entries: FxHashMap<String, Arc<QueueSnapshotEntry>> = FxHashMap::default();
    // §lqos-74t.8.1 LIVE-GAP localizer (env-gated, diagnostic-only): the raw
    // cumulative `drop_pkts`/`aqm_marks`/`drop_pkts_queue_full` the bridge wire
    // carries vs the differenced `TOTAL_QUEUE_STATS` `GetQueueStatsTotal` reads.
    // Enable with `LIBREQOS_TRACE_QUEUE_STATS=1`; unset ⇒ no log.
    let trace = std::env::var_os("LIBREQOS_TRACE_QUEUE_STATS").is_some();
    let mut raw_drop_down: u64 = 0;
    let mut raw_drop_up: u64 = 0;
    let mut raw_mark_down: u64 = 0;
    let mut raw_mark_up: u64 = 0;
    let mut raw_queue_full: u64 = 0;
    let mut tin_directions: usize = 0;
    for chunk in slots.chunks(QUEUE_STATS_CHUNK) {
        match connect_queue_stats(socket, chunk) {
            Ok(reply) => {
                if trace {
                    for row in &reply.rows {
                        raw_drop_down = raw_drop_down.saturating_add(row.download.drop_pkts);
                        raw_drop_up = raw_drop_up.saturating_add(row.upload.drop_pkts);
                        raw_mark_down = raw_mark_down.saturating_add(row.download.aqm_marks);
                        raw_mark_up = raw_mark_up.saturating_add(row.upload.aqm_marks);
                        raw_queue_full = raw_queue_full
                            .saturating_add(row.download.drop_pkts_queue_full)
                            .saturating_add(row.upload.drop_pkts_queue_full);
                        if !row.download.tins.is_empty() {
                            tin_directions += 1;
                        }
                        if !row.upload.tins.is_empty() {
                            tin_directions += 1;
                        }
                    }
                }
                let (batch, batch_counts) = fold_queue_stats_rows(&reply.rows, &slot_to_circuit);
                counts.cake += batch_counts.cake;
                per_circuit.extend(batch);
                // `.115`: build the per-circuit queue snapshot from this SAME
                // reply (row + that chunk's provenance). Nothing is gated on
                // demand/interest; every live circuit in the reply is kept.
                let received_at = Instant::now();
                for row in &reply.rows {
                    if let Some(circuit_id) = slot_to_circuit.get(&row.slot_id) {
                        impact_qdisc_rows.push((circuit_id.clone(), row.clone()));
                        fresh_entries.insert(
                            circuit_id.clone(),
                            raw_queue_entry(row, &reply, received_at),
                        );
                    }
                }
            }
            Err(_) => failed = true,
        }
    }
    // A truncated read must not present as a full one.
    let read_empty = !slots.is_empty() && per_circuit.is_empty();
    let rows = per_circuit.len();
    // Publish atomically only when the whole population was read cleanly;
    // a partial/failed poll keeps the previous snapshot (age makes it stale).
    if slots.is_empty() {
        QUEUE_SNAPSHOT.store(Arc::new(QueueSnapshot::default()));
    } else if !failed && fresh_entries.len() == slot_to_circuit.len() {
        QUEUE_SNAPSHOT.store(Arc::new(QueueSnapshot {
            entries: fresh_entries,
        }));
    }
    ALL_QUEUE_SUMMARY.update(per_circuit, counts);
    let q_stale = failed || read_empty;
    set_queue_stats_stale(q_stale);

    // Fold 1 Hz Shaping Impact summary + history (cold path, zero hot-path overhead).
    {
        let now_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let cfg = lqos_config::load_config().ok();
        let observe_mode = cfg
            .as_ref()
            .is_some_and(|c| c.queues.queue_mode.is_observe());
        let virtual_lanes_enabled = cfg
            .as_ref()
            .is_some_and(|c| c.tuning.virtual_lanes_enabled);
        let stormguard_enabled = cfg
            .as_ref()
            .and_then(|c| c.stormguard.as_ref())
            .is_some_and(|sg| sg.enabled);
        let (eth_summary, eth_capped_ids) =
            crate::node_manager::local_api::ethernet_caps::ethernet_caps_impact_summary();

        let mut circuit_meta: FxHashMap<String, impact_tracker::CircuitMeta> = FxHashMap::default();
        for dev in lqos_network_devices::shaped_devices_catalog().iter_devices() {
            let plan_down_bps = (dev.download_max_mbps.max(0.0) * 1_000_000.0) as u64;
            let eth_capped =
                eth_capped_ids.contains(&lqos_utils::normalize_circuit_id_key(&dev.circuit_id));
            circuit_meta
                .entry(dev.circuit_id.clone())
                .or_insert_with(|| impact_tracker::CircuitMeta {
                    circuit_name: dev.circuit_name.clone(),
                    parent_node: dev.parent_node.clone(),
                    plan_down_bps,
                    ethernet_capped: eth_capped,
                });
        }
        for dyn_c in lqos_network_devices::dynamic_circuits_snapshot().iter() {
            let plan_down_bps = (dyn_c.shaped.download_max_mbps.max(0.0) * 1_000_000.0) as u64;
            let eth_capped = eth_capped_ids
                .contains(&lqos_utils::normalize_circuit_id_key(&dyn_c.shaped.circuit_id));
            circuit_meta
                .entry(dyn_c.shaped.circuit_id.clone())
                .or_insert_with(|| impact_tracker::CircuitMeta {
                    circuit_name: dyn_c.shaped.circuit_name.clone(),
                    parent_node: dyn_c.shaped.parent_node.clone(),
                    plan_down_bps,
                    ethernet_capped: eth_capped,
                });
        }

        let qoo_snap = circuit_qoo_snapshot();
        let acm_snap = acm_v2_snapshot();
        let vl_snap = virtual_lanes_impact_snapshot();
        let sg_entries = lqos_stormguard::STORMGUARD_DEBUG.lock().clone();
        let row_refs: Vec<(String, &analytics_ipc::QdiscDetailRow)> = impact_qdisc_rows
            .iter()
            .map(|(cid, row)| (cid.clone(), row))
            .collect();

        impact_tracker::record_impact_tick(&impact_tracker::ImpactFoldInput {
            now_unix_secs,
            observe_mode,
            stale: q_stale || snapshot.stale,
            qdisc_rows: &row_refs,
            bridge_snapshot: &snapshot,
            qoo_snapshot: qoo_snap.as_deref(),
            acm_v2_snapshot: acm_snap.as_ref().as_ref(),
            vl_tracker: &vl_snap,
            virtual_lanes_enabled,
            circuit_meta: &circuit_meta,
            stormguard_entries: &sg_entries,
            stormguard_enabled,
            ethernet_caps: eth_summary,
        });
        // P4a–c transport-only rows: emitted at most once per 60 s after this
        // fold, only when protocol v3 is negotiated. Pure projections; the
        // tracker/UI outputs above are unchanged.
        let availability = p4_transport::ImpactAvailability {
            qoo: qoo_snap.is_some(),
            acm: acm_snap.as_ref().is_some(),
            stormguard: stormguard_enabled,
        };
        p4_transport::maybe_emit_p4(
            now_unix_secs,
            &snapshot,
            &impact_qdisc_rows,
            availability,
        );
    }
    if trace {
        let (
            raw_drop_down_delta,
            raw_drop_up_delta,
            raw_mark_down_delta,
            raw_mark_up_delta,
        ) = {
            let mut prev = QUEUE_STATS_TRACE_PREV.lock();
            let delta = match *prev {
                Some((pd, pu, md, mu)) => (
                    raw_drop_down.saturating_sub(pd),
                    raw_drop_up.saturating_sub(pu),
                    raw_mark_down.saturating_sub(md),
                    raw_mark_up.saturating_sub(mu),
                ),
                None => (0, 0, 0, 0),
            };
            *prev = Some((raw_drop_down, raw_drop_up, raw_mark_down, raw_mark_up));
            delta
        };
        let total = &TOTAL_QUEUE_STATS;
        warn!(
            event = "A1_QUEUE_STATS_TRACE",
            slots = slots.len(),
            rows,
            failed,
            cake_leaves = counts.cake,
            tin_directions,
            raw_drop_down,
            raw_drop_down_delta,
            raw_drop_up,
            raw_drop_up_delta,
            raw_queue_full,
            raw_mark_down,
            raw_mark_down_delta,
            raw_mark_up,
            raw_mark_up_delta,
            total_drop_down = total.drops.get_down(),
            total_drop_up = total.drops.get_up(),
            total_mark_down = total.marks.get_down(),
            total_mark_up = total.marks.get_up(),
            "A1 queue-stats drop_pkts (per direction) vs TOTAL_QUEUE_STATS"
        );
    }
}

static LAST_SENT_ACM_OVERRIDES: Lazy<
    parking_lot::Mutex<Option<(bool, Vec<analytics_ipc::AcmCircuitOverrideEntry>)>>,
> = Lazy::new(|| parking_lot::Mutex::new(None));

fn resolve_acm_override_entries_with_state(
    joined: &FxHashMap<String, CircuitLiveRow>,
    overrides: &std::collections::BTreeMap<String, bool>,
    load_failed: bool,
) -> Vec<analytics_ipc::AcmCircuitOverrideEntry> {
    let mut entries: Vec<analytics_ipc::AcmCircuitOverrideEntry> = if load_failed {
        // Fail-closed: if `lqos_overrides.json` failed to load on startup, explicitly
        // exclude every active bridge circuit rather than letting prior `Some(false)`
        // exclusions silently fail open under fleet-wide mode.
        joined
            .values()
            .filter_map(|row| {
                if row.bridge_circuit_id == 0 {
                    return None;
                }
                Some(analytics_ipc::AcmCircuitOverrideEntry {
                    slot_id: row.bridge_circuit_id,
                    enabled: false,
                })
            })
            .collect()
    } else {
        overrides
            .iter()
            .filter_map(|(circuit_id, &enabled)| {
                let row = joined.get(circuit_id)?;
                if row.bridge_circuit_id == 0 {
                    return None;
                }
                Some(analytics_ipc::AcmCircuitOverrideEntry {
                    slot_id: row.bridge_circuit_id,
                    enabled,
                })
            })
            .collect()
    };
    entries.sort_unstable_by_key(|entry| entry.slot_id);
    entries.dedup_by_key(|entry| entry.slot_id);
    if entries.len() > analytics_ipc::MAX_ACM_OVERRIDE_ENTRIES {
        if load_failed {
            tracing::error!(
                total = entries.len(),
                cap = analytics_ipc::MAX_ACM_OVERRIDE_ENTRIES,
                "Virtual Lanes fail-closed exclusion count exceeds IPC table capacity; repair lqos_overrides.json immediately"
            );
        }
        entries.truncate(analytics_ipc::MAX_ACM_OVERRIDE_ENTRIES);
    }
    entries
}

fn resolve_acm_override_entries(
    joined: &FxHashMap<String, CircuitLiveRow>,
) -> Vec<analytics_ipc::AcmCircuitOverrideEntry> {
    let overrides = crate::acm_overrides::all_overrides();
    let load_failed = crate::acm_overrides::is_load_failed();
    resolve_acm_override_entries_with_state(joined, &overrides, load_failed)
}

/// Pushes persisted per-circuit ACM v2 overrides and the live global
/// `[tuning].virtual_lanes_enabled` flag from `lqos.conf` to the bridge over
/// `analytics_ipc::SetAcmOverrides` whenever either changes (or on reconnect
/// after a failed poll). Steady state with unchanged config incurs zero IPC traffic.
fn sync_acm_overrides_to_bridge(
    socket: &Path,
    joined: &FxHashMap<String, CircuitLiveRow>,
) {
    if !is_active() {
        return;
    }
    let entries = resolve_acm_override_entries(joined);
    // Fail-closed: if `lqos_overrides.json` failed to load on boot, also force
    // fleet-wide default to `false` so no excluded circuit can fail open.
    let default_enabled = if crate::acm_overrides::is_load_failed() {
        false
    } else {
        lqos_config::load_config()
            .map(|c| c.tuning.virtual_lanes_enabled)
            .unwrap_or(false)
    };
    {
        let mut last = LAST_SENT_ACM_OVERRIDES.lock();
        match last.as_ref() {
            Some((prev_default, prev_entries))
                if *prev_default == default_enabled && *prev_entries == entries =>
            {
                return;
            }
            None if !default_enabled && entries.is_empty() => {
                *last = Some((false, entries));
                return;
            }
            _ => {}
        }
    }
    match analytics_ipc::connect_acm_overrides_with_default(
        socket,
        &entries,
        Some(default_enabled),
    ) {
        Ok(ack) => {
            debug!(
                applied = ack.applied,
                sent = entries.len(),
                default_enabled,
                "Synced Virtual Lanes (ACM v2) global policy and per-circuit overrides to bridge"
            );
            *LAST_SENT_ACM_OVERRIDES.lock() = Some((default_enabled, entries));
        }
        Err(error) => {
            debug!("Failed to sync ACM v2 overrides to bridge ({error:?}); will retry");
            *LAST_SENT_ACM_OVERRIDES.lock() = None;
        }
    }
}

/// K2 slice 1: the top-level counter seed for per-poll differencing.
#[derive(Clone, Copy, Debug, Default)]
struct TopTotals {
    actual_down: u64,
    actual_up: u64,
    shaped_down: u64,
    shaped_up: u64,
    /// `.66.2`: the cumulative DEMAND class counters (`.66.1`).
    mapped_down: u64,
    mapped_up: u64,
    unmapped_down: u64,
    unmapped_up: u64,
    captured_millis: u64,
}

/// Per-poll rate memory: the previous valid interval delta per host (to bridge
/// a counter reset) and the last-good circuit rows (to bridge a missing host
/// row). Pure state, owned by the actor/poll caller so tests can drive it.
#[derive(Default)]
struct CircuitRateMemory {
    deltas: FxHashMap<HostKey, translate::HostDelta>,
    rows: FxHashMap<String, (CircuitLiveRow, u64)>,
}

/// Re-joins the last-good rows for circuits this poll did not produce, and
/// returns the ids that were carried.
///
/// A remembered row's `last_seen_nanos` was computed at the last poll in which
/// its circuit was FRESH. Re-inserting it unchanged froze the age: a circuit
/// that stopped 25 s ago kept reporting whatever age it had when it stopped, so
/// every activity window would call it freshly active. The carried row's age
/// therefore grows by the wall time since that last fresh poll (`captured -
/// seen_at`), which keeps it an honest AGE for as long as the row is retained.
///
/// DNS fields are CLEARED, not aged: a DNS sample is a per-poll instantaneous
/// value with no timestamp of its own, so carrying it would serve a stale
/// measurement as current. A carried row therefore reports "no DNS data" until
/// the circuit produces a fresh row (the same honesty rule as the empty state).
fn carry_last_good_rows(
    joined: &mut FxHashMap<String, CircuitLiveRow>,
    remembered: &FxHashMap<String, (CircuitLiveRow, u64)>,
    captured_millis: u64,
) -> FxHashSet<String> {
    let mut carried: FxHashSet<String> = FxHashSet::default();
    for (circuit_id, (row, seen_at)) in remembered.iter() {
        let idle_millis = captured_millis.saturating_sub(*seen_at);
        if idle_millis > LAST_GOOD_WINDOW_MS || joined.contains_key(circuit_id) {
            continue;
        }
        let mut carried_row = row.clone();
        carried_row.last_seen_nanos = carried_row
            .last_seen_nanos
            .saturating_add(idle_millis.saturating_mul(1_000_000));
        carried_row.dns_current_p50_nanos = None;
        carried_row.dns_histogram.clear();
        carried_row.dns_resolvers.clear();
        joined.insert(circuit_id.clone(), carried_row);
        carried.insert(circuit_id.clone());
    }
    carried
}

fn actor(socket: PathBuf, interval: Duration, mut lts_trigger: LtsSubmitTrigger) {
    // `.115`: the cache refresh bound is the actor poll interval.
    RAW_QUEUE_REFRESH_MS.store(
        u64::try_from(interval.as_millis())
            .unwrap_or(u64::MAX)
            .max(1),
        Ordering::Relaxed,
    );
    let mut seeds = FxHashMap::default();
    let mut prev_captured_millis = None;
    let mut prev_totals = None;
    let mut history = flow_history::FlowHistory::new();
    let mut heatmap = circuit_heatmap::CircuitHeatmapAccumulator::new();
    let mut qoo = circuit_qoo::CircuitQooAccumulator::new();
    let mut flow_seeds: FxHashMap<analytics_ipc::FlowId, FlowSeed> = FxHashMap::default();
    let mut rate_memory = CircuitRateMemory::default();
    loop {
        let poll_started = Instant::now();
        poll_and_store(
            &socket,
            &mut seeds,
            &mut prev_captured_millis,
            &mut prev_totals,
            &mut history,
            &mut heatmap,
            &mut qoo,
            &mut flow_seeds,
            &mut rate_memory,
        );
        // 3b §1.3: the poll thread's own timing, the `GetLqosStats`
        // `time_to_poll_hosts` gauge (microseconds, the kernel-era unit).
        let elapsed_us = poll_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        crate::stats::TIME_TO_POLL_HOSTS.store(elapsed_us, std::sync::atomic::Ordering::Relaxed);
        // 3a LTS trigger: a cold-path submission enqueued on the collation
        // cadence, off the poll thread.
        lts_trigger.on_tick(Instant::now());
        std::thread::sleep(interval);
    }
}

/// One poll cycle: fetch + translate + store (or mark stale on failure).
#[allow(clippy::too_many_arguments)]
fn poll_and_store(
    socket: &PathBuf,
    seeds: &mut FxHashMap<HostKey, translate::HostSeed>,
    prev_captured_millis: &mut Option<u64>,
    prev_totals: &mut Option<TopTotals>,
    history: &mut flow_history::FlowHistory,
    heatmap: &mut circuit_heatmap::CircuitHeatmapAccumulator,
    qoo: &mut circuit_qoo::CircuitQooAccumulator,
    flow_seeds: &mut FxHashMap<analytics_ipc::FlowId, FlowSeed>,
    rate_memory: &mut CircuitRateMemory,
) {
    poll_and_store_with(
        socket,
        seeds,
        prev_captured_millis,
        prev_totals,
        history,
        heatmap,
        qoo,
        flow_seeds,
        rate_memory,
        resolve_circuit_id_for_host,
        join_with_catalog,
    );
}

/// Testable core of one poll cycle (the join is injected so tests do
/// not depend on the global network-devices catalog).
/// §`lqos-74t.31` W1: the configured do-not-track CIDR table for one poll.
pub(crate) fn do_not_track_table() -> Option<ip_network_table::IpNetworkTable<bool>> {
    let config = lqos_config::load_config().ok()?;
    build_do_not_track_table(config.flows.as_ref()?.do_not_track_cidrs())
}

/// Pure builder (testable): parse CIDRs into a longest-match table. `None` when
/// the set is empty or no entry parses ⇒ track everything.
fn build_do_not_track_table(
    subnets: &[String],
) -> Option<ip_network_table::IpNetworkTable<bool>> {
    if subnets.is_empty() {
        return None;
    }
    let mut table = ip_network_table::IpNetworkTable::new();
    let mut any = false;
    for cidr in subnets {
        let Some((addr, prefix)) = cidr.trim().split_once('/') else {
            continue;
        };
        let Ok(prefix) = prefix.parse::<u8>() else {
            continue;
        };
        let inserted = if let Ok(ip) = addr.parse::<std::net::Ipv4Addr>() {
            ip_network::IpNetwork::new(ip, prefix).map(|net| table.insert(net, true))
        } else if let Ok(ip) = addr.parse::<std::net::Ipv6Addr>() {
            ip_network::IpNetwork::new(ip, prefix).map(|net| table.insert(net, true))
        } else {
            continue;
        };
        if inserted.is_ok() {
            any = true;
        }
    }
    if any { Some(table) } else { None }
}

/// §`lqos-74t.31.1`: drop every do-not-track host/flow row from the poll. Covers
/// the shaped host table, the flow tables (active + recent), AND the `.49.1`
/// best-effort/unmapped host class (the unknown-IPs page source) — so a
/// do-not-track IP never surfaces on the flow/RTT rollups or the unknown surface.
fn apply_do_not_track_filter(
    next: &mut analytics_ipc::AnalyticsSnapshot,
    block: &ip_network_table::IpNetworkTable<bool>,
) {
    next.hosts
        .retain(|row| block.longest_match(row.id.subscriber_ip).is_none());
    next.active_flows
        .retain(|flow| block.longest_match(flow.id.subscriber_ip).is_none());
    next.recent_flows
        .retain(|flow| block.longest_match(flow.id.subscriber_ip).is_none());
    next.best_effort_hosts
        .retain(|row| block.longest_match(row.id.subscriber_ip).is_none());
}

#[allow(clippy::too_many_arguments)]
fn poll_and_store_with(
    socket: &PathBuf,
    seeds: &mut FxHashMap<HostKey, translate::HostSeed>,
    prev_captured_millis: &mut Option<u64>,
    prev_totals: &mut Option<TopTotals>,
    history: &mut flow_history::FlowHistory,
    heatmap: &mut circuit_heatmap::CircuitHeatmapAccumulator,
    qoo: &mut circuit_qoo::CircuitQooAccumulator,
    flow_seeds: &mut FxHashMap<analytics_ipc::FlowId, FlowSeed>,
    rate_memory: &mut CircuitRateMemory,
    resolve_host: fn(&IpAddr) -> Option<String>,
    join: fn(
        &analytics_ipc::AnalyticsSnapshot,
        &FxHashMap<HostKey, translate::HostDelta>,
    ) -> FxHashMap<String, CircuitLiveRow>,
) {
    match connect_snapshot(socket, FULL_POPULATION_LIMIT) {
        Ok(next) => {
            // §`lqos-74t.31` W1: drop do-not-track subnets from the flow/RTT
            // rollups (the v2 "Do-Not-Track" set — e.g. speed-test hosts). The
            // matcher is built once per poll; `None` ⇒ track everything.
            let mut next = next;
            if let Some(block) = do_not_track_table() {
                apply_do_not_track_filter(&mut next, &block);
            }
            let poll_elapsed_ms = next
                .captured_at_millis
                .saturating_sub(prev_captured_millis.unwrap_or(next.captured_at_millis));
            let (deltas, fresh_seeds) = difference(
                seeds,
                prev_captured_millis.unwrap_or(next.captured_at_millis),
                &next,
            );
            *seeds = fresh_seeds;
            *prev_captured_millis = Some(next.captured_at_millis);
            let host_rows = next.hosts.len();
            let captured = next.captured_at_millis;
            let (flow_bytes_per_second_directional, protocol_packets_per_second) =
                compute_flow_rates(flow_seeds, &next.active_flows, poll_elapsed_ms);
            // P2 (`lqos-74t.117`): bridge counters are cumulative. A
            // counter reset (retention eviction) or a missing host row yields
            // no delta, which used to drop the circuit from the join. Carry
            // the previous interval delta for a present-but-reset host, then
            // carry the last-good circuit row when a circuit has no row at
            // all. Both are surfaced via `last_good_circuit_ids`; never a
            // silent zero/gap.
            let present_keys: FxHashSet<HostKey> = next
                .hosts
                .iter()
                .map(|row| (row.id.circuit_id, row.id.subscriber_ip))
                .collect();
            let mut effective_deltas = deltas.clone();
            let mut carried_keys: FxHashSet<HostKey> = FxHashSet::default();
            for (key, previous) in rate_memory.deltas.iter() {
                if present_keys.contains(key) && !effective_deltas.contains_key(key) {
                    effective_deltas.insert(*key, *previous);
                    carried_keys.insert(*key);
                }
            }
            rate_memory.deltas = deltas.clone();
            let mut joined = join(&next, &effective_deltas);
            let mut last_good_ids: FxHashSet<String> = FxHashSet::default();
            for key in &carried_keys {
                if let Some(circuit_id) = resolve_host(&key.1) {
                    last_good_ids.insert(circuit_id.to_string());
                }
            }
            last_good_ids.extend(carry_last_good_rows(
                &mut joined,
                &rate_memory.rows,
                captured,
            ));
            for (circuit_id, row) in &joined {
                if !last_good_ids.contains(circuit_id) {
                    rate_memory
                        .rows
                        .insert(circuit_id.clone(), (row.clone(), captured));
                }
            }
            rate_memory
                .rows
                .retain(|_, (_, seen_at)| captured.saturating_sub(*seen_at) <= LAST_GOOD_WINDOW_MS);
            let by_ip = build_by_ip_rates(&deltas, &next.hosts, next.captured_at_millis);
            // `.49.1`: the SEPARATE best-effort host map (never `by_ip`).
            let best_effort_by_ip =
                build_best_effort_by_ip(&next.best_effort_hosts, next.captured_at_millis);
            // u11 A1/A4: ONE promotion-candidate batch per fresh snapshot, from
            // the raw host rows (fallback-carried AND unmapped), stamped with the
            // snapshot's own captured time. `joined`/`by_ip` are deliberately NOT
            // the source: circuit totals smear co-tenant hosts and rates are not
            // cumulative counters.
            report_promotion_candidates(&next);
            let active_flow_ips = next
                .active_flows
                .iter()
                .map(|flow| flow.id.subscriber_ip)
                .collect();
            // K2 slice 1: difference the top-level totals over the poll
            // window (the bridge's own counters, not the truncated host table).
            let elapsed_ms = captured.saturating_sub(
                prev_totals
                    .map(|totals| totals.captured_millis)
                    .unwrap_or(captured),
            );
            let (
                bridge_actual_bytes_per_second,
                bridge_shaped_bytes_per_second,
                bridge_mapped_bytes_per_second,
                bridge_unmapped_bytes_per_second,
            ) = match (next.actual.as_ref(), next.shaped.as_ref()) {
                (Some(actual), Some(shaped)) => {
                    let (actual_bps, shaped_bps) = match *prev_totals {
                        Some(prev) if elapsed_ms > 0 => (
                            DownUpOrder::new(
                                interval_bytes_per_second(
                                    actual.download_bytes,
                                    prev.actual_down,
                                    elapsed_ms,
                                ),
                                interval_bytes_per_second(
                                    actual.upload_bytes,
                                    prev.actual_up,
                                    elapsed_ms,
                                ),
                            ),
                            DownUpOrder::new(
                                interval_bytes_per_second(
                                    shaped.download_bytes,
                                    prev.shaped_down,
                                    elapsed_ms,
                                ),
                                interval_bytes_per_second(
                                    shaped.upload_bytes,
                                    prev.shaped_up,
                                    elapsed_ms,
                                ),
                            ),
                        ),
                        _ => (DownUpOrder::default(), DownUpOrder::default()),
                    };
                    // `.66.2`: the DEMAND class split (mapped/unmapped), diffed
                    // from the cumulative `.66.1` counters on the SAME window/seed.
                    let (mapped_bps, unmapped_bps) = match *prev_totals {
                        Some(prev) if elapsed_ms > 0 => (
                            interval_rate(
                                next.mapped.as_ref(),
                                prev.mapped_down,
                                prev.mapped_up,
                                elapsed_ms,
                            ),
                            interval_rate(
                                next.unmapped.as_ref(),
                                prev.unmapped_down,
                                prev.unmapped_up,
                                elapsed_ms,
                            ),
                        ),
                        _ => (DownUpOrder::default(), DownUpOrder::default()),
                    };
                    *prev_totals = Some(TopTotals {
                        actual_down: actual.download_bytes,
                        actual_up: actual.upload_bytes,
                        shaped_down: shaped.download_bytes,
                        shaped_up: shaped.upload_bytes,
                        mapped_down: counter_down(next.mapped.as_ref()),
                        mapped_up: counter_up(next.mapped.as_ref()),
                        unmapped_down: counter_down(next.unmapped.as_ref()),
                        unmapped_up: counter_up(next.unmapped.as_ref()),
                        captured_millis: captured,
                    });
                    (actual_bps, shaped_bps, mapped_bps, unmapped_bps)
                }
                _ => {
                    *prev_totals = None;
                    (
                        DownUpOrder::default(),
                        DownUpOrder::default(),
                        DownUpOrder::default(),
                        DownUpOrder::default(),
                    )
                }
            };
            // Cluster-2: fold this tick into the flow-history ring + PART A
            // retention, then publish the immutable snapshot for readers.
            // The stale path below intentionally folds NOTHING (§8 fold 7).
            history.fold(&next, captured, resolve_flow_class);
            FLOW_HISTORY.store(Arc::new(history.publish()));
            // ASN heatmap: the flow-history rollup boundary produced the
            // per-ASN aggregate; write the store with the rollup's cycle id,
            // gated by the same config the reader (`asn_heatmaps`) uses.
            let asn_heatmap_enabled = lqos_config::load_config()
                .map(|cfg| cfg.enable_asn_heatmaps)
                .unwrap_or(true);
            // card v3 pin A: ONE per-tick sample per ASN (byte/packet/retransmit
            // deltas + the TRUE p50/p90), written on the store's TICK clock in
            // SECONDS — `EXPIRE_CYCLES = 900` s; this single clock domain is the
            // v1 millis-vs-seconds purge-bug fix.
            let asn_tick = history.drain_asn_heat();
            crate::throughput_tracker::flow_data::update_asn_heatmaps(
                asn_tick,
                captured / 1000,
                asn_heatmap_enabled,
            );
            // 3a cluster-1 increment 2: fold the raw host counters into the
            // per-circuit temporal heatmap (own differencing) and publish the
            // immutable view. The stale path below folds NOTHING (last-good
            // stays published), matching the flow-history discipline.
            // `lqos-74t.219` follow-up: tunnel-only circuits have no catalog IP,
            // so fall back to the broker's consistency-gated slot table (one
            // snapshot per poll; IP resolution keeps precedence).
            let slot_circuits = crate::bridge_broker::applied_slot_circuits_snapshot();
            heatmap.fold_tick(captured, &next.hosts, resolve_host, |slot| {
                slot_circuits
                    .get(usize::try_from(slot).ok()?)
                    .and_then(|name| name.clone())
            });
            CIRCUIT_HEATMAP.store(Arc::new(heatmap.publish()));
            // 3a group-1 increment 2: score the active flows into the
            // per-circuit QoO accumulator (shared scorer + the three gates)
            // and publish. The stale path below folds nothing.
            // 3b DEFECT 1: the shared circuit→parent-node attribution is built
            // once per catalog/topology publication and shared by `Arc`, so this
            // tick reuses it for the QoO node rollup and the tree live-view (the
            // site heatmaps resolve it in their own reader).
            let parent_by_circuit = circuit_parent_node_by_id();
            let qoo_profile = lqos_config::active_qoo_profile().ok();
            // §`lqos-74t.40.1`: the per-cycle RTT snapshot now comes from the
            // BRIDGE distribution (`CircuitHeatmapSnapshot.rtt_samples_by_circuit`,
            // published just above). The dead `THROUGHPUT_TRACKER` is no longer
            // read — it has no production writer post-K3 — so the tree/site RTT
            // and the QoO p90 agree on ONE live source. The tree write
            // (`apply_tree_rtt_accumulation`) still follows later.
            let heatmap_snapshot = circuit_heatmap_snapshot()
                .unwrap_or_else(|| Arc::new(circuit_heatmap::CircuitHeatmapSnapshot::default()));
            let rtt_snapshot = snapshot_bridge_rtt(&heatmap_snapshot, &parent_by_circuit);
            // §`lqos-74t.47.1.2` R3: the per-flow QoO pool replaces the ring pool,
            // so re-apply the ORPHAN-umbrella exclusion the ring fold applied.
            let orphans_circuits = orphans_umbrella_circuits(&parent_by_circuit);
            qoo.fold_tick(
                &next.active_flows,
                resolve_host,
                |slot| {
                    slot_circuits
                        .get(usize::try_from(slot).ok()?)
                        .and_then(|name| name.clone())
                },
                |circuit_id| circuit_ancestors_for(circuit_id, &parent_by_circuit),
                &orphans_circuits,
                qoo_profile.as_deref(),
            );
            CIRCUIT_QOO.store(Arc::new(qoo.publish()));
            // 3a netflow + the LTS2 (Insight) per-flow export are the FALLBACK
            // when the completion-ring drain has not handed over (`lqos-74t.2.x`
            // Q6): once the first ring batch is acked the snapshot export is
            // DISABLED deterministically (no poll-to-poll race / double export).
            if completion_consumer::snapshot_export_enabled() {
                // 3a netflow: hand the completion events to the exporter's bounded
                // queue (a no-op when the exporter is not configured).
                crate::netflow::queue_completed_flows(&next.recent_flows);
                // Carve-out sweep #1: the LTS2 (Insight) per-flow export — the ONE
                // completion-gated consumer over the same recent rows (re-homes the
                // retired kernel finished-flow producer onto the flow_history source).
                lts2_flow_export::export_recent_flows(&next.recent_flows);
            }
            let active_flows = next.active_flows;
            // The poll's network-wide DNS fold: the current poll's shaped host
            // rows pooled — a proxy for the per-circuit rows joined above, not
            // an identity (unresolvable subscriber IPs join no circuit;
            // carried last-good rows carry no DNS).
            let dns = translate::network_dns_summary(&next.hosts);
            let acm_v2_resolved = next.acm_v2.map(|summary| {
                let slot_to_cid: FxHashMap<u64, String> = joined
                    .iter()
                    .filter(|(_, row)| row.bridge_circuit_id != 0)
                    .map(|(cid, row)| (row.bridge_circuit_id, cid.clone()))
                    .collect();
                let mut circuit_name_by_id: FxHashMap<String, String> = FxHashMap::default();
                if !summary.active_lanes.is_empty() {
                    for dev in lqos_network_devices::shaped_devices_catalog().iter_devices() {
                        if !dev.circuit_name.is_empty() {
                            circuit_name_by_id
                                .entry(dev.circuit_id.clone())
                                .or_insert_with(|| dev.circuit_name.clone());
                        }
                    }
                    for dyn_c in lqos_network_devices::dynamic_circuits_snapshot().iter() {
                        if !dyn_c.shaped.circuit_name.is_empty() {
                            circuit_name_by_id
                                .entry(dyn_c.shaped.circuit_id.clone())
                                .or_insert_with(|| dyn_c.shaped.circuit_name.clone());
                        }
                    }
                }
                let mut node_name_by_id: FxHashMap<String, String> = FxHashMap::default();
                if !summary.shared_nodes.is_empty() || !summary.active_lanes.is_empty() {
                    lqos_network_devices::with_network_json_read(|net_json| {
                        for node in net_json.get_nodes_when_ready().iter() {
                            if !node.name.is_empty() {
                                if let Some(id) = node.id.as_deref().filter(|s| !s.is_empty()) {
                                    node_name_by_id.insert(id.to_string(), node.name.clone());
                                }
                            }
                        }
                    });
                }
                let live_circuits = crate::shaped_devices_tracker::CIRCUIT_LIVE_SNAPSHOT.load();
                let active_lanes = summary
                    .active_lanes
                    .into_iter()
                    .map(|entry| {
                        let circuit_id = slot_to_cid
                            .get(&entry.circuit_id)
                            .cloned()
                            .unwrap_or_else(|| format!("#{}", entry.circuit_id));
                        let circuit_name = circuit_name_by_id
                            .get(&circuit_id)
                            .cloned()
                            .or_else(|| {
                                live_circuits
                                    .by_circuit_id
                                    .get(&circuit_id)
                                    .map(|r| r.circuit_name.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                            })
                            .unwrap_or_else(|| circuit_id.clone());
                        let raw_parent = parent_by_circuit
                            .get(&circuit_id)
                            .cloned()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(entry.parent_node);
                        let parent_node = node_name_by_id
                            .get(&raw_parent)
                            .cloned()
                            .unwrap_or(raw_parent);
                        AcmV2ResolvedLane {
                            bridge_circuit_id: entry.circuit_id,
                            direction: acm_lane_direction(entry.direction),
                            circuit_id,
                            circuit_name,
                            parent_node,
                            reason: entry.reason,
                            lane: acm_virtual_lane(&entry.lane),
                            member_flow_hashes: entry.member_flow_hashes,
                        }
                    })
                    .collect();
                let shared_nodes = summary
                    .shared_nodes
                    .into_iter()
                    .map(|node| {
                        let friendly = node_name_by_id
                            .get(&node.node_name)
                            .cloned()
                            .unwrap_or(node.node_name);
                        AcmV2ResolvedSharedNode {
                            node_id: node.node_id,
                            direction: acm_lane_direction(node.direction),
                            node_name: friendly,
                            signals: node.signals,
                        }
                    })
                    .collect();
                let monitored_circuits = if !joined.is_empty() {
                    joined.len()
                } else {
                    lqos_network_devices::mapped_circuit_count()
                };
                AcmV2ResolvedSnapshot {
                    enabled: summary.enabled,
                    tracked_dirs: summary.tracked_dirs,
                    monitored_circuits,
                    shared_node_signals: summary.shared_node_signals,
                    active_lanes,
                    shared_nodes,
                }
            });
            // Always stamp rolling Virtual Lanes history with wall-clock Unix epoch seconds
            // (`captured_at_millis` is monotonic bridge uptime, not Unix epoch).
            let now_unix_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            virtual_lanes_tracker::record_snapshot(now_unix_secs, acm_v2_resolved.as_ref());
            ACM_V2_CACHE.store(Arc::new(acm_v2_resolved));
            CACHE.store(Arc::new(BridgeStatsSnapshot {
                by_circuit_id: joined.clone(),
                last_good_circuit_ids: last_good_ids.clone(),
                stale: false,
                captured_at_millis: captured,
                received_at: Some(std::time::Instant::now()),
                host_rows,
                by_ip,
                best_effort_by_ip,
                active_flow_ips,
                active_flow_count: next.active_flow_count,
                bridge_actual_bytes_per_second,
                bridge_shaped_bytes_per_second,
                bridge_mapped_bytes_per_second,
                bridge_unmapped_bytes_per_second,
                active_flows,
                workers: next.workers,
                flow_untracked_packets: next.diagnostics.flow_untracked_packets,
                flow_bytes_per_second_directional,
                protocol_packets_per_second,
                dns,
            }));
            // 3a A1: ONE bulk bridge qdisc read → the LTS `circuit_cake_*` store
            // + B2's queue counts (shared source; `queue_stats_stale` reflects it).
            refresh_queue_stats(socket);
            sync_acm_overrides_to_bridge(socket, &joined);
            report_bridge_liveness(&joined);
            // F3-B A1 (`docs/executive_rtt_rollup_card.md` §4c): restore the
            // tracker→tree RTT accumulation (the snapshot was taken above, before
            // the QoO fold — lock order — then clear+fold under the tree write),
            // and repoint the view's `rtts` to the tracker `median_latency()` source.
            apply_tree_rtt_accumulation(&rtt_snapshot);
            publish_tree_live_view(
                &joined,
                &parent_by_circuit,
                &lqos_network_devices::dynamic_origin_rows(),
                captured,
                false,
                &rtt_snapshot.median_ms_by_circuit,
            );
        }
        Err(error) => {
            debug!("Bridge analytics poll failed ({error:?}); serving last-good as stale");
            let mut current = (**CACHE.load()).clone();
            current.stale = true;
            CACHE.store(Arc::new(current));
            mark_tree_live_view_stale();
            // 3a A1: a failed poll means the bridge qdisc source is unavailable.
            set_queue_stats_stale(true);
            *LAST_SENT_ACM_OVERRIDES.lock() = None;
        }
    }
}

/// Converts a cumulative-counter delta over `elapsed_ms` into BYTES/second.
///
/// 3b correction (rev 834): this used to multiply by 8 and feed a
/// bytes-named field, so the LTS spike guard (which multiplies by 8 again)
/// fired at ~1/8 link and `to_bits_from_bytes` (×8) made the sparkline read
/// 8×. Bytes/second is the one unit every consumer agrees on.
fn interval_bytes_per_second(now: u64, before: u64, elapsed_ms: u64) -> u64 {
    if elapsed_ms == 0 {
        return 0;
    }
    ((now.saturating_sub(before)) as u128 * 1_000 / elapsed_ms as u128) as u64
}

/// `.66.2`: the per-direction `download_bytes` of an optional class counter (0
/// when the field is absent — legacy mode / an older bridge).
fn counter_down(counters: Option<&analytics_ipc::DirectionalCounters>) -> u64 {
    counters.map_or(0, |c| c.download_bytes)
}

/// `.66.2`: the per-direction `upload_bytes` of an optional class counter.
fn counter_up(counters: Option<&analytics_ipc::DirectionalCounters>) -> u64 {
    counters.map_or(0, |c| c.upload_bytes)
}

/// `.66.2`: one class's (mapped or unmapped) down/up interval rate from the
/// cumulative `.66.1` counters and the previous seed. An absent counter diffs
/// from zero; a counter reset saturates to 0 (never under-counts).
fn interval_rate(
    now: Option<&analytics_ipc::DirectionalCounters>,
    before_down: u64,
    before_up: u64,
    elapsed_ms: u64,
) -> DownUpOrder<u64> {
    DownUpOrder::new(
        interval_bytes_per_second(counter_down(now), before_down, elapsed_ms),
        interval_bytes_per_second(counter_up(now), before_up, elapsed_ms),
    )
}

fn build_by_ip_rates(
    deltas: &FxHashMap<HostKey, translate::HostDelta>,
    hosts: &[analytics_ipc::HostRow],
    captured_at_millis: u64,
) -> FxHashMap<IpAddr, IpLiveRow> {
    let mut by_ip: FxHashMap<IpAddr, IpLiveRow> = FxHashMap::default();
    for (key, delta) in deltas {
        let entry = by_ip.entry(key.1).or_default();
        entry.slot = key.0;
        entry.bytes_per_second.down += delta.bytes_per_second.down;
        entry.bytes_per_second.up += delta.bytes_per_second.up;
        entry.shaped_bytes_per_second.down += delta.shaped_bytes_per_second.down;
        entry.shaped_bytes_per_second.up += delta.shaped_bytes_per_second.up;
        entry.packets_per_second.down += delta.enqueued_packets_per_second.down;
        entry.packets_per_second.up += delta.enqueued_packets_per_second.up;
        entry.packets_sent_per_second.down += delta.sent_packets_per_second.down;
        entry.packets_sent_per_second.up += delta.sent_packets_per_second.up;
        entry.tcp_packets += delta.tcp_packets;
        entry.tcp_retransmits += delta.tcp_retransmits;
    }
    // K2 slice 1: per-IP RTT p50 (nanos) from the host rows' raw samples, plus
    // the same last-seen age math as the unknown-IP surface so device overlays
    // can aggregate a real age across subnets.
    let mut samples: FxHashMap<IpAddr, Vec<u32>> = FxHashMap::default();
    let mut last_seen: FxHashMap<IpAddr, u64> = FxHashMap::default();
    for row in hosts {
        let ip = row.id.subscriber_ip;
        let age = translate::age_nanos(captured_at_millis, row);
        last_seen
            .entry(ip)
            .and_modify(|current| *current = (*current).min(age))
            .or_insert(age);
        if !row.rtt_samples_us.is_empty() {
            samples
                .entry(ip)
                .or_default()
                .extend_from_slice(&row.rtt_samples_us);
        }
    }
    for (ip, age) in last_seen {
        by_ip.entry(ip).or_default().last_seen_nanos = age;
    }
    for (ip, samples) in samples {
        if let Some(p50) = translate::percentile_nanos(&samples) {
            by_ip.entry(ip).or_default().rtt_current_p50_nanos = Some(p50);
        }
    }
    by_ip
}

/// `.49.1`: build the SEPARATE best-effort host map from the wire
/// `best_effort_hosts` rows (the unmapped class has NO flow deltas, so the rate
/// fields stay 0; the reader's contract is the host identity + the
/// `last_seen_nanos` age (300 s window backstop) + the sent/enqueued counts).
/// Never touches the shaped `by_ip`.
fn build_best_effort_by_ip(
    hosts: &[analytics_ipc::HostRow],
    captured_at_millis: u64,
) -> FxHashMap<IpAddr, IpLiveRow> {
    let mut out: FxHashMap<IpAddr, IpLiveRow> = FxHashMap::default();
    for row in hosts {
        let entry = out.entry(row.id.subscriber_ip).or_default();
        entry.last_seen_nanos = translate::age_nanos(captured_at_millis, row);
        // `.49.1` REQUIRED: populate BYTES so `.49.2` does not render 0 —
        // the wire `HostRow.actual` carries the cumulative per-direction bytes
        // (the class has no flow deltas, so the rate series stays 0).
        entry.total_bytes = DownUpOrder {
            down: row.actual.download_bytes,
            up: row.actual.upload_bytes,
        };
    }
    out
}

/// One batch's cap (u11 A4). The batch is assembled from the two candidate
/// sources, FILTERED, de-duplicated by IP and sorted BEFORE this truncation, so
/// ineligible rows can never crowd out eligible ones and the actor channel
/// message stays small. A world with more sustained candidates than this promotes
/// the lowest addresses first on one pass and the rest as their windows close;
/// nothing is lost, because a candidate's counters keep accumulating.
const PROMOTION_BATCH_LIMIT: usize = 1024;

/// One host's CUMULATIVE bytes from the bridge's per-host counters (u11 A1).
///
/// `actual` is the byte counter the host itself accumulated in BOTH directions.
/// Never the circuit totals (a shared circuit would smear other hosts' bytes
/// into one), never the per-IP interval rates (`by_ip` is a rate, and rates do
/// not difference into activity), never a carried last-good row (a repeat is not
/// activity).
fn cumulative_host_bytes(counters: &analytics_ipc::DirectionalCounters) -> u64 {
    counters
        .download_bytes
        .saturating_add(counters.upload_bytes)
}

/// Inserts one candidate into the per-IP set (u11 A5).
///
/// One entry per host: when two rows name DIFFERENT counter accumulators for the
/// same address the deltas cannot be priced, so the host is dropped for this
/// pass instead of being summed across sources. A repeat from the SAME source is
/// the same measurement and is left alone.
fn consider_candidate(
    chosen: &mut FxHashMap<IpAddr, HostActivity>,
    ambiguous: &mut FxHashSet<IpAddr>,
    activity: HostActivity,
) {
    if ambiguous.contains(&activity.ip) {
        return;
    }
    if let Some(existing) = chosen.get(&activity.ip) {
        if existing.source != activity.source {
            chosen.remove(&activity.ip);
            ambiguous.insert(activity.ip);
        }
        return;
    }
    chosen.insert(activity.ip, activity);
}

/// Assembles one promotion-candidate batch from a FRESH snapshot (u11 A1-A4).
///
/// Two sources, and nothing else:
///
/// - **shaped rows** (`next.hosts`) whose subscriber IP resolves, by longest
///   prefix through the catalog, to a row that IS a configured range fallback.
///   "Is a fallback" needs BOTH halves of the row identity: the circuit id must
///   be exactly `dynamic-range:<trimmed configured rule name>`, and the payload
///   must carry the fold's origin marker (`DynamicOriginRows::contains_row`).
///   A prefix match alone would accept a promoted `dynamic-range:<rule>:<ip>`
///   row, a lookalike name and an operator row sharing the prefix; the origin
///   marker alone would accept every RADIUS row the store publishes. Both
///   together are exactly the fold-synthesized fallback.
/// - **genuinely unmapped rows** (`next.best_effort_hosts`) inside a configured
///   range — the class no prefix Map covers. Any other shaped row is never
///   reported as unknown.
///
/// Cost: one pass over each host table, one catalog lookup per shaped row, and
/// one sort of the survivors. Side effects: none (pure).
fn build_promotion_activity(
    next: &analytics_ipc::AnalyticsSnapshot,
    dynamic: &lqos_config::DynamicCircuitsConfig,
    catalog: &lqos_network_devices::NetworkDevicesCatalog,
    origins: &lqos_utils::DynamicOriginRows,
) -> Vec<HostActivity> {
    let fallback_ids: FxHashSet<String> = dynamic
        .ranges
        .iter()
        .map(|rule| format!("dynamic-range:{}", rule.name.trim()))
        .collect();
    let mut chosen: FxHashMap<IpAddr, HostActivity> = FxHashMap::default();
    let mut ambiguous: FxHashSet<IpAddr> = FxHashSet::default();

    for row in &next.hosts {
        // A SHAPED row can never be the best-effort slot (`CircuitId` 0 is
        // reserved for it and only ever appears in `best_effort_hosts`). Treating
        // one as unmapped would mix two accumulators, so it is skipped.
        if row.id.circuit_id == 0 {
            continue;
        }
        let address = XdpIpAddress::from(row.id.subscriber_ip);
        let Some((_, device)) = catalog.device_longest_match_for_ip(&address) else {
            continue;
        };
        if !fallback_ids.contains(device.circuit_id.trim())
            || !origins.contains_row(&device.circuit_id, &device.device_id)
        {
            continue;
        }
        consider_candidate(
            &mut chosen,
            &mut ambiguous,
            HostActivity {
                ip: row.id.subscriber_ip,
                cumulative_bytes: cumulative_host_bytes(&row.actual),
                source: ActivitySource::Circuit(row.id.circuit_id),
            },
        );
    }

    for row in &next.best_effort_hosts {
        // Only a host a configured rule still contains can promote: the actor
        // owns the exact rate plan, but an address outside every range is not a
        // candidate and must not spend the batch limit.
        if !dynamic
            .ranges
            .iter()
            .any(|rule| rule.ip_range.contains(row.id.subscriber_ip))
        {
            continue;
        }
        consider_candidate(
            &mut chosen,
            &mut ambiguous,
            HostActivity {
                ip: row.id.subscriber_ip,
                cumulative_bytes: cumulative_host_bytes(&row.actual),
                source: ActivitySource::Unmapped,
            },
        );
    }

    let mut activities: Vec<HostActivity> = chosen.into_values().collect();
    activities.sort_unstable_by_key(|activity| activity.ip);
    activities.truncate(PROMOTION_BATCH_LIMIT);
    activities
}

/// The per-pass wiring around [`build_promotion_activity`] (u11 A2/A4): ONE
/// config read, ONE catalog snapshot and ONE origin-row snapshot per pass, and
/// nothing at all when the feature is off.
///
/// The observation timestamp is the SNAPSHOT's own `captured_at_millis` (the
/// bridge's monotone stamp): the engine prices intervals in one clock domain and
/// rebaselines on a rollback (a bridge restart).
///
/// Side effects: reads the process config + catalog snapshots; sends nothing.
fn promotion_candidates_for_snapshot(next: &analytics_ipc::AnalyticsSnapshot) -> Vec<HostActivity> {
    let Ok(config) = lqos_config::load_config() else {
        return Vec::new();
    };
    let Some(dynamic) = config.dynamic_circuits.as_ref() else {
        return Vec::new();
    };
    if !dynamic.enabled || !dynamic.enable_unknown_ip_promotion || dynamic.ranges.is_empty() {
        return Vec::new();
    }
    let catalog = lqos_network_devices::network_devices_catalog();
    let origins = lqos_network_devices::dynamic_origin_rows();
    build_promotion_activity(next, dynamic, &catalog, &origins)
}

/// Pushes one promotion-candidate batch to the actor (u11 A4).
///
/// One bounded, NON-BLOCKING batch per successful fresh snapshot: the send uses
/// `try_send` inside the actor API, so a full queue drops the batch (the next one
/// differences over a longer interval) and the analytics cycle is never stalled.
fn report_promotion_candidates(next: &analytics_ipc::AnalyticsSnapshot) {
    let samples = promotion_candidates_for_snapshot(next);
    if samples.is_empty() {
        return;
    }
    lqos_network_devices::report_promotion_candidate_activity(next.captured_at_millis, &samples);
}

/// T2b: rolls the E2 circuit rows up the store's parents chains into a
/// fresh per-node live-view (one forward pass — the chains are
/// self-inclusive below root, so every index on the chain accumulates).
/// Circuit ids matching no store node are counted (rate-limited WARN —
/// at most one line per [`UNMATCHED_WARN_MIN_INTERVAL_SECS`] while the
/// mismatch persists; the state resets when it clears so the NEXT
/// incident warns immediately).
/// F3-B A1 (`docs/executive_rtt_rollup_card.md` §4c): the per-cycle snapshot of
/// the LIVE tracker RTT source. The v2 `node.rtt_buffer` accumulation died in v3
/// (`add_rtt_buffer_cycle` had no caller), so `node.rtt_buffer` was empty and the
/// E2 overlay substituted the bridge per-IP p50 concat (wrong source +
/// median-of-children). This re-points the tree to the source the CIRCUIT VIEW
/// reports: `recent_rtt_data` via `median_latency()`.
struct TrackerRttSnapshot {
    /// `(node chain, download samples nanos, upload samples nanos)` per
    /// qualified circuit — PER DIRECTION (`§.40.2`): the tree fold routes each
    /// to its own direction.
    folds: Vec<(Vec<usize>, Vec<u64>, Vec<u64>)>,
    /// `circuit_id -> merged median ms` — the circuit-view source for LTS2
    /// (one scalar; the direction split does not change it).
    median_ms_by_circuit: FxHashMap<String, f32>,
}

/// §`lqos-74t.40.1` (LOCK ORDER): the bridge heatmap snapshot is already
/// published (an `ArcSwap` load, no lock); the name→index/node-chain lookup
/// takes a tree READ that is released before `apply_tree_rtt_accumulation`
/// takes the tree WRITE. The dead `THROUGHPUT_TRACKER` is no longer read — it
/// has no production writer post-K3. Gated by the circuit-view rule (>=2
/// samples; the window's sub-1 Mb long-poll reject).
fn snapshot_bridge_rtt(
    heatmap: &circuit_heatmap::CircuitHeatmapSnapshot,
    parent_by_circuit: &FxHashMap<String, String>,
) -> TrackerRttSnapshot {
    let nodes = lqos_network_devices::with_network_json_read(|net_json| {
        net_json.get_nodes_when_ready().clone()
    });
    let index_by_name: FxHashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.name.as_str(), idx))
        .collect();
    let mut folds = Vec::new();
    let mut median_ms_by_circuit = FxHashMap::default();
    for (circuit_id, samples) in &heatmap.rtt_samples_by_circuit {
        let sample_count = samples.down.len() + samples.up.len();
        if sample_count < 2 {
            continue;
        }
        // The circuit-view sub-1 Mb long-poll reject, over the window's bytes.
        let window_bytes: u64 = heatmap
            .by_circuit
            .get(circuit_id)
            .map(|minutes| {
                minutes
                    .iter()
                    .map(|minute| minute.down_bytes.saturating_add(minute.up_bytes))
                    .sum()
            })
            .unwrap_or(0);
        if window_bytes < 1_000_000 {
            continue;
        }
        let Some(parent_node) = parent_by_circuit.get(circuit_id) else {
            continue;
        };
        let Some(&node_idx) = index_by_name.get(parent_node.as_str()) else {
            continue;
        };
        // §lqos-74t.40 pin 4: an umbrella-attributed circuit is a non-entity.
        if nodes[node_idx].id.as_deref() == Some(lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID) {
            continue;
        }
        // §`lqos-74t.40.2`: keep the directions SEPARATE — download samples feed
        // the Download consumers, upload samples the Upload (v2 scored
        // per-direction; the merged pool collapsed `QoOd == QoOu`).
        let down_nanos: Vec<u64> = samples
            .down
            .iter()
            .map(|us| u64::from(*us) * 1_000)
            .collect();
        let up_nanos: Vec<u64> = samples
            .up
            .iter()
            .map(|us| u64::from(*us) * 1_000)
            .collect();
        let merged: Vec<u64> = down_nanos
            .iter()
            .chain(up_nanos.iter())
            .copied()
            .collect();
        if let Some(median) = median_nanos_ms(&merged) {
            median_ms_by_circuit.insert(circuit_id.clone(), median);
        }
        folds.push((nodes[node_idx].parents.clone(), down_nanos, up_nanos));
    }
    TrackerRttSnapshot {
        folds,
        median_ms_by_circuit,
    }
}

/// The median of a nanosecond sample set in milliseconds (`None` when empty).
fn median_nanos_ms(nanos: &[u64]) -> Option<f32> {
    if nanos.is_empty() {
        return None;
    }
    let mut sorted: Vec<u64> = nanos.to_vec();
    sorted.sort_unstable();
    Some(sorted[sorted.len() / 2] as f32 / 1_000_000.0)
}

/// HAZARD 2 (DIRECTION) + CLEAR: clear every node's `rtt_buffer` (rotate the
/// `Current` window — `accumulate` does NOT), then fold each qualified circuit's
/// filtered samples into its node chain via `add_rtt_buffer_cycle`. EACH sample
/// is pushed into BOTH directions so the per-direction percentile equals the
/// circuit view's pooled p50.
fn apply_tree_rtt_accumulation(snapshot: &TrackerRttSnapshot) {
    lqos_network_devices::with_network_json_write(|tree| {
        // §lqos-74t.40 pin 4: the synthetic `orphans` umbrella is a non-entity —
        // its directly-attributed circuits must NOT fold their RTT into the
        // umbrella's ancestors (notably the root). Look the index up before the
        // clear (borrow ends), then skip a fold whose self index is the umbrella.
        let umbrella_idx = tree.get_nodes_when_ready().iter().position(|node| {
            node.id.as_deref() == Some(lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID)
        });
        tree.clear_rtt_buffers();
        for (parents, down_samples, up_samples) in &snapshot.folds {
            if umbrella_idx.is_some_and(|idx| parents.last() == Some(&idx)) {
                continue;
            }
            // §`lqos-74t.40.2`: route each direction to ITS OWN buffer so the
            // site RTT down/up percentiles read their own distributions.
            let mut buffer = RttBuffer::default();
            for nanos in down_samples {
                buffer.push(
                    RttData::from_nanos(*nanos),
                    FlowbeeEffectiveDirection::Download,
                    0,
                );
            }
            for nanos in up_samples {
                buffer.push(
                    RttData::from_nanos(*nanos),
                    FlowbeeEffectiveDirection::Upload,
                    0,
                );
            }
            tree.add_rtt_buffer_cycle(parents, &buffer);
        }
    });
}

fn publish_tree_live_view(
    joined: &FxHashMap<String, CircuitLiveRow>,
    parent_by_circuit: &FxHashMap<String, String>,
    dynamic_origin: &lqos_utils::DynamicOriginRows,
    captured: u64,
    stale: bool,
    median_ms_by_circuit: &FxHashMap<String, f32>,
) {
    let (view, unmatched) = build_tree_live_view(
        joined,
        parent_by_circuit,
        dynamic_origin,
        captured,
        stale,
        median_ms_by_circuit,
    );
    let pruned = view.pruned_stale_circuits;
    let now = now_unix_estimate();
    let unmatched_warn = {
        let mut state = UNMATCHED_WARN_STATE.lock();
        unmatched_warn_for_view(now, &view, &unmatched, &mut state)
    };
    TREE_LIVE_VIEW.store(Arc::new(Some(Arc::new(view))));
    use std::sync::atomic::Ordering;
    let previous_pruned = LAST_PRUNED_STALE.swap(pruned, Ordering::Relaxed);
    if stale_prune_logs(previous_pruned, pruned) {
        info!("Tree live-view: pruned {pruned} stale circuit row(s) (not a store mismatch)");
    }
    if let Some(count) = unmatched_warn {
        warn!(
            "Tree live-view: {count} provisioned circuit id(s) matched no store node this tick (zero contribution)"
        );
    }
}

/// The two halves of [`TreeLiveView::unmatched_circuits`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct UnmatchedCircuits {
    /// Provisioned rows: a circuit the operator owns with a parent the store does
    /// not publish is a real divergence, and stays loud.
    provisioned: usize,
    /// Rows the dynamic fold synthesized. Their parent belongs to the dynamic
    /// actor's world (a range fallback attaches to the store's synthetic root
    /// node), so a missing store node is the NORMAL case for them — counted,
    /// never warned, or every dynamic range would warn once a minute forever.
    dynamic_origin: usize,
}

impl UnmatchedCircuits {
    /// The value kept in [`TreeLiveView::unmatched_circuits`].
    fn total(self) -> usize {
        self.provisioned + self.dynamic_origin
    }
}

/// Minimum seconds between unmatched-circuit WARN lines while a
/// mismatch persists (the analytics tick is 1s — a standing mismatch
/// must not spam the log).
const UNMATCHED_WARN_MIN_INTERVAL_SECS: u64 = 60;

/// Whether a pruned-stale count CHANGES enough to log (163.1): the analytics
/// tick is 1s, so a standing prune count must log once, not per poll. `0` never
/// logs — a clean world is silent. PURE.
fn stale_prune_logs(previous: usize, current: usize) -> bool {
    current > 0 && current != previous
}

/// Cold-path rate-limit state for the unmatched-circuit WARN.
#[derive(Default)]
struct UnmatchedWarnState {
    last_warn_unix: Option<u64>,
}

static UNMATCHED_WARN_STATE: Lazy<parking_lot::Mutex<UnmatchedWarnState>> =
    Lazy::new(|| parking_lot::Mutex::new(UnmatchedWarnState::default()));
/// 163.1: log `pruned_stale` only when the count changes (no per-tick spam).
static LAST_PRUNED_STALE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// True when the unmatched-circuit WARN should fire NOW: the first
/// sighting, or ≥ [`UNMATCHED_WARN_MIN_INTERVAL_SECS`] since the last
/// line while the mismatch persists. `count == 0` resets the state
/// (silently) so a fresh incident warns immediately. `now_unix == 0`
/// (clock unavailable) is always due and records nothing — today's
/// every-tick behavior; a missing clock is the louder problem. PURE —
/// unit-gated.
fn unmatched_warn_due(now_unix: u64, count: usize, state: &mut UnmatchedWarnState) -> bool {
    if count == 0 {
        *state = UnmatchedWarnState::default();
        return false;
    }
    if now_unix == 0 {
        return true;
    }
    let due = state
        .last_warn_unix
        .is_none_or(|last| now_unix.saturating_sub(last) >= UNMATCHED_WARN_MIN_INTERVAL_SECS);
    if due {
        state.last_warn_unix = Some(now_unix);
    }
    due
}

/// The unmatched-circuit WARN for one PUBLISHED view (u6 A2): the decision the
/// emit site needs, taken together with the view that tick just published.
///
/// The rate limiter runs on the PROVISIONED half of the split, never on
/// [`TreeLiveView::unmatched_circuits`]: that total also counts the fold's rows
/// (a range fallback attaches to the store's synthetic root, absent by design),
/// so the total would arm a store-divergence WARN on a healthy box once a
/// minute, forever. Returns the count to log, or `None` when the tick is silent.
fn unmatched_warn_for_view(
    now_unix: u64,
    view: &TreeLiveView,
    unmatched: &UnmatchedCircuits,
    state: &mut UnmatchedWarnState,
) -> Option<usize> {
    // The split and the view describe the same tick; binding them here keeps a
    // future caller from logging a count the operator does not see.
    debug_assert_eq!(
        unmatched.total(),
        view.unmatched_circuits,
        "the warned split must account for the published total"
    );
    unmatched_warn_due(now_unix, unmatched.provisioned, state).then_some(unmatched.provisioned)
}

/// Wall-clock seconds, best-effort: 0 when the clock is unavailable
/// (the rate limiter then just warns on its own cadence — every tick
/// — which is today's behavior; clock loss is the louder problem).
fn now_unix_estimate() -> u64 {
    lqos_utils::unix_time::unix_now().unwrap_or(0)
}

/// Pure tree rollup: folds the joined circuit rows through the published
/// `network.json` `parents` chains into a [`TreeLiveView`] (self-inclusive
/// below root).
fn build_tree_live_view(
    joined: &FxHashMap<String, CircuitLiveRow>,
    parent_by_circuit: &FxHashMap<String, String>,
    dynamic_origin: &lqos_utils::DynamicOriginRows,
    captured: u64,
    stale: bool,
    median_ms_by_circuit: &FxHashMap<String, f32>,
) -> (TreeLiveView, UnmatchedCircuits) {
    let mut view = TreeLiveView {
        stale,
        captured_at_millis: captured,
        ..Default::default()
    };
    let mut unmatched = UnmatchedCircuits::default();
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes = net_json.get_nodes_when_ready();
        let index_by_name: FxHashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(idx, node)| (node.name.as_str(), idx))
            .collect();
        for (circuit_id, row) in joined {
            // 3b DEFECT 1: attribute the circuit to its catalog PARENT NODE,
            // then that node's self-inclusive chain — never the circuit id.
            let Some(parent_node) = parent_by_circuit.get(circuit_id.as_str()) else {
                // 163.1: a structural remove leaves stale rows behind; prune
                // them instead of reporting a store mismatch.
                view.pruned_stale_circuits += 1;
                continue;
            };
            let Some(&node_idx) = index_by_name.get(parent_node.as_str()) else {
                // The circuit IS current (it has a parent mapping) but the
                // store has no node: that is a real divergence, not a stale
                // row — unless the fold synthesized the row, whose parent is
                // the dynamic actor's business (u6 A2: counted, never warned).
                if dynamic_origin.contains_circuit(circuit_id) {
                    unmatched.dynamic_origin += 1;
                } else {
                    unmatched.provisioned += 1;
                }
                continue;
            };
            // The chain includes the circuit's own index (self-inclusive
            // below root) — one pass covers the node and every ancestor.
            for &idx in &nodes[node_idx].parents {
                let entry = view
                    .current_throughput
                    .entry(idx)
                    .or_insert_with(DownUpOrder::zeroed);
                entry.down += row.shaped_bytes_per_second.down;
                entry.up += row.shaped_bytes_per_second.up;
                // `insight-g13`: the circuit's SENT pps rides the same chain,
                // so every node's packet rollup describes the bytes above.
                let sent_packets = view
                    .current_packets
                    .entry(idx)
                    .or_insert_with(DownUpOrder::zeroed);
                sent_packets.down += row.sent_packets_per_second.down;
                sent_packets.up += row.sent_packets_per_second.up;
                // `insight-g24`: the circuit's UDP/ICMP split rides the same
                // chain as the all-protocol fold above, so each node's protocol
                // columns partition its own packet rollup on one window.
                let udp_packets = view
                    .current_udp_packets
                    .entry(idx)
                    .or_insert_with(DownUpOrder::zeroed);
                udp_packets.down += row.udp_packets_per_second.down;
                udp_packets.up += row.udp_packets_per_second.up;
                let icmp_packets = view
                    .current_icmp_packets
                    .entry(idx)
                    .or_insert_with(DownUpOrder::zeroed);
                icmp_packets.down += row.icmp_packets_per_second.down;
                icmp_packets.up += row.icmp_packets_per_second.up;
                // K2 slice 1: RTT p50 (ms) + circuits-with-samples counts.
                // F3-B A1: the per-node RTT list is the CIRCUIT VIEW's source
                // (the tracker `median_latency()`), NOT the bridge per-IP p50
                // (wrong source + median-of-children). `median_latency()` is
                // direction-agnostic, so it counts both directions. The tree
                // `rtts` from `node.rtt_buffer` is the aggregate; this list is
                // for the LTS2 SiteRtt.
                let flows = view.current_rtt_flows.entry(idx).or_default();
                if let Some(median_ms) = median_ms_by_circuit.get(circuit_id.as_str()) {
                    view.rtts.entry(idx).or_default().push(*median_ms);
                    flows.0 += 1;
                    flows.1 += 1;
                }
                // K2 slice 2 729b: pool the circuit's locally-bucketed
                // histogram into the node.
                let histogram = view.rtt_histograms.entry(idx).or_default();
                for (bucket, count) in row.rtt_histogram.0.iter().enumerate() {
                    histogram.0[bucket] = histogram.0[bucket].saturating_add(*count);
                }
                let retransmits = view.current_retransmits.entry(idx).or_default();
                retransmits.0 += row.tcp_retransmit_sample.down.retransmits.get();
                retransmits.1 += row.tcp_retransmit_sample.up.retransmits.get();
                let packets = view.current_tcp_retransmit_packets.entry(idx).or_default();
                packets.0 += row.tcp_retransmit_sample.down.packets.get();
                packets.1 += row.tcp_retransmit_sample.up.packets.get();
            }
        }
    });
    // K2 slice 2 729b: derive the per-node passive p90 from the pooled
    // histogram (the pure compute shared via lqos_utils).
    for (idx, histogram) in &view.rtt_histograms {
        if let Some(p90) = lqos_utils::rtt::histogram_p90_ms(&histogram.0) {
            view.rtt_p90_ms.insert(*idx, p90 as f32);
        }
    }
    view.unmatched_circuits = unmatched.total();
    (view, unmatched)
}

/// Test-only view of [`build_tree_live_view`] for the stats-submission payload
/// tests: the rollup's unmatched diagnostics stay internal, while the payload
/// wiring is exercised against the REAL builder (a hand-built [`TreeLiveView`]
/// would pass with the rollup deleted).
#[cfg(test)]
pub(crate) fn build_tree_live_view_for_tests(
    joined: &FxHashMap<String, CircuitLiveRow>,
    parent_by_circuit: &FxHashMap<String, String>,
) -> TreeLiveView {
    build_tree_live_view(
        joined,
        parent_by_circuit,
        &lqos_utils::DynamicOriginRows::default(),
        0,
        false,
        &FxHashMap::default(),
    )
    .0
}

fn mark_tree_live_view_stale() {
    let current = TREE_LIVE_VIEW.load_full();
    let Some(view) = current.as_ref() else {
        return;
    };
    if view.stale {
        return;
    }
    let mut stale_view = (**view).clone();
    stale_view.stale = true;
    TREE_LIVE_VIEW.store(Arc::new(Some(Arc::new(stale_view))));
}

/// Joins host rows to circuit-id strings through the network-devices
/// catalog (longest-prefix match by subscriber IP — the same join the
/// kernel rollup performs). IP resolution keeps precedence.
///
/// `lqos-74t.219`: tunnel-only circuits have no catalog IP, so an unresolved
/// row falls back to the broker's consistency-gated slot->circuit table. The
/// table is snapshotted ONCE per poll (O(circuits)); the per-host-row closure
/// never takes the broker lock. A missing table/hole returns `None` and the
/// row is dropped (fail closed).
fn join_with_catalog(
    next: &analytics_ipc::AnalyticsSnapshot,
    deltas: &FxHashMap<HostKey, translate::HostDelta>,
) -> FxHashMap<String, CircuitLiveRow> {
    let catalog = lqos_network_devices::network_devices_catalog();
    let slot_circuits = crate::bridge_broker::applied_slot_circuits_snapshot();
    join_by_circuit(
        next,
        deltas,
        |ip| {
            let key = XdpIpAddress::from(*ip);
            catalog
                .device_longest_match_for_ip(&key)
                .map(|(_, device)| device.circuit_id.as_str())
                .filter(|id| !id.trim().is_empty())
        },
        |slot| {
            slot_circuits
                .get(usize::try_from(slot).ok()?)
                .and_then(|name| name.as_ref().cloned())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use analytics_ipc::{
        AnalyticsSnapshot, DirectionalCounters, DirectionalPackets, HostId, HostRow,
        SnapshotRequest, SnapshotService, health_channel, snapshot_channel, state_channel,
    };
    use std::net::IpAddr;
    use std::sync::mpsc::Receiver;
    use std::thread;

    /// R4 (the reviewer rev 4768 / the coordinator rev 4768): serialize the env-mutating tests.
    static ENV_SOCKET_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// R4 (1): with `[dataplane_bridge]` ABSENT and `LIBREQOS_ANALYTICS_SOCKET`
    /// set, the helper returns `Some` (so the broker's adopt RUNS). The
    /// section-only revert returns `None` ⇒ FAILS this (non-vacuous).
    #[test]
    fn analytics_socket_path_if_active_is_env_aware() {
        let _g = ENV_SOCKET_LOCK.lock().unwrap();
        let mut config = lqos_config::Config::default();
        config.dataplane_bridge = None;
        // neither section nor env => None
        unsafe {
            std::env::remove_var("LIBREQOS_ANALYTICS_SOCKET");
        }
        assert_eq!(
            analytics_socket_path_if_active(&config),
            None,
            "neither section nor env => None"
        );
        // env-only => Some (the broker's formerly-missing case)
        unsafe {
            std::env::set_var("LIBREQOS_ANALYTICS_SOCKET", "/dev/shm/r4-probe.sock");
        }
        assert_eq!(
            analytics_socket_path_if_active(&config),
            Some(PathBuf::from("/dev/shm/r4-probe.sock")),
            "env-only => Some (the adopt can run; a section-only gate FAILS here)"
        );
        // section-present (env unset) => Some(config); env wins when set
        unsafe {
            std::env::remove_var("LIBREQOS_ANALYTICS_SOCKET");
        }
        let mut dbb = lqos_config::DataplaneBridgeConfig::default();
        dbb.analytics_socket = "/run/r4-cfg.sock".to_string();
        config.dataplane_bridge = Some(dbb);
        assert_eq!(
            analytics_socket_path_if_active(&config),
            Some(PathBuf::from("/run/r4-cfg.sock")),
            "section-present => the configured path"
        );
        unsafe {
            std::env::set_var("LIBREQOS_ANALYTICS_SOCKET", "/dev/shm/r4-win.sock");
        }
        assert_eq!(
            analytics_socket_path_if_active(&config),
            Some(PathBuf::from("/dev/shm/r4-win.sock")),
            "the env wins over the config"
        );
        unsafe {
            std::env::remove_var("LIBREQOS_ANALYTICS_SOCKET");
        }
    }

    /// R4 (2) PARITY: the one owner resolves the SAME `Option<PathBuf>` the
    /// broker, the analytics actor, and the supervisor consume, across
    /// section-present / env-only / neither.
    #[test]
    fn analytics_socket_path_if_active_parity() {
        let _g = ENV_SOCKET_LOCK.lock().unwrap();
        let mut config = lqos_config::Config::default();
        let mut dbb = lqos_config::DataplaneBridgeConfig::default();
        dbb.analytics_socket = "/run/parity.sock".to_string();
        // section-present
        config.dataplane_bridge = Some(dbb.clone());
        unsafe {
            std::env::remove_var("LIBREQOS_ANALYTICS_SOCKET");
        }
        assert_eq!(
            analytics_socket_path_if_active(&config),
            Some(analytics_socket_path(&dbb)),
            "section-present: the shared owner == the raw resolved path"
        );
        // env-only
        config.dataplane_bridge = None;
        unsafe {
            std::env::set_var("LIBREQOS_ANALYTICS_SOCKET", "/dev/shm/parity-env.sock");
        }
        assert_eq!(
            analytics_socket_path_if_active(&config),
            Some(PathBuf::from("/dev/shm/parity-env.sock")),
            "env-only: the same env path for all three callers"
        );
        // neither
        unsafe {
            std::env::remove_var("LIBREQOS_ANALYTICS_SOCKET");
        }
        assert_eq!(
            analytics_socket_path_if_active(&config),
            None,
            "neither: all three inert"
        );
    }

    /// The retired COMBINED `flow_bytes_per_second` map is GONE: this returns
    /// the DIRECTIONAL split only. Each direction's floor rate comes from ITS
    /// OWN byte delta (no loss / no double-count), and `per_second` is
    /// non-additive — the old combined slot would read one bps higher here, so
    /// the oracle is stated on BYTES, never on the displayed bps.
    #[test]
    fn compute_flow_rates_splits_each_byte_into_one_direction() {
        let id = analytics_ipc::FlowId {
            circuit_id: 1,
            flow_hash: 7,
            subscriber_ip: "192.0.2.10".parse().expect("test subscriber IP"),
            remote_ip: "203.0.113.9".parse().expect("test remote IP"),
            subscriber_port: 1234,
            remote_port: 443,
            protocol: 6,
        };
        let flow = |shaped_down: u64, shaped_up: u64| analytics_ipc::FlowRow {
            id: id.clone(),
            shaped: analytics_ipc::DirectionalCounters {
                download_bytes: shaped_down,
                upload_bytes: shaped_up,
            },
            ..analytics_ipc::FlowRow::default()
        };
        let mut seeds: FxHashMap<analytics_ipc::FlowId, FlowSeed> = FxHashMap::default();
        // First poll: seed only (first sight yields no rate).
        let (directional, _protocol) = compute_flow_rates(&mut seeds, &[flow(0, 0)], 1_500);
        assert!(directional.is_empty(), "first sight yields no rate");
        // Second poll: +1,000 B down / +1,000 B up over a 1,500 ms window.
        let (directional, _protocol) =
            compute_flow_rates(&mut seeds, &[flow(1_000, 1_000)], 1_500);
        let split = directional.get(&id).copied().expect("a rate for the flow");
        assert_eq!(split.down, per_second(1_000, 1_500), "down from its own delta");
        assert_eq!(split.up, per_second(1_000, 1_500), "up from its own delta");
        // Floor division is non-additive: down+up (1,332) != the old combined
        // per_second(2,000, 1,500) (1,333). This is WHY the oracle is BYTES.
        assert_eq!(split.down + split.up, 1_332);
        assert_eq!(per_second(2_000, 1_500), 1_333);
        assert_ne!(split.down + split.up, per_second(2_000, 1_500));
    }

    /// Serializes tests that touch the process-global bridge-analytics state
    /// (CACHE here; TREE_LIVE_VIEW + the network store in `tree_live_tests`).
    /// The same mutex as [`crate::bridge_analytics::CACHE_TEST_LOCK`], so
    /// snapshot tests in other modules cannot race the poll tests.
    pub(super) use crate::bridge_analytics::CACHE_TEST_LOCK as TEST_LOCK;

    fn host_row(circuit: u64, ip: &str, down: u64, up: u64) -> HostRow {
        HostRow {
            id: HostId {
                circuit_id: circuit,
                subscriber_ip: ip.parse::<IpAddr>().expect("test invariant"),
            },
            actual: DirectionalCounters {
                download_bytes: down,
                upload_bytes: up,
            },
            shaped: DirectionalCounters::default(),
            enqueued_packets: DirectionalPackets::default(),
            sent_packets: DirectionalPackets::default(),
            rtt_samples_us: Vec::new(),
            dns_samples_us: Vec::new(),
            tcp_sent_packets: 0,
            tcp_retransmits: 0,
            last_seen_millis: 0,
            ..HostRow::default()
        }
    }

    /// A [`host_row`] carrying one DNS sample: the poll fold's positive
    /// delivery case (its DNS-free sibling above is the empty state).
    fn host_row_with_dns(
        circuit: u64,
        ip: &str,
        down: u64,
        up: u64,
        latency_us: u32,
        resolver_ip: &str,
    ) -> HostRow {
        let mut row = host_row(circuit, ip, down, up);
        row.dns_samples_us = vec![analytics_ipc::DnsSample {
            latency_us,
            resolver_ip: resolver_ip.parse().expect("test invariant"),
        }];
        row
    }

    fn snapshot_at(millis: u64, rows: Vec<HostRow>) -> AnalyticsSnapshot {
        AnalyticsSnapshot {
            captured_at_millis: millis,
            hosts: rows,
            ..Default::default()
        }
    }

    /// Feeds fixed snapshots per request (the collector side of the
    /// analytics socket). Exits after the last reply, dropping the
    /// receiver: the next request then fails with CollectorUnavailable.
    fn feed(rx: Receiver<SnapshotRequest>, snapshots: Vec<AnalyticsSnapshot>) {
        for snapshot in snapshots {
            match rx.recv() {
                Ok(request) => {
                    let _ = request.reply.try_send(snapshot);
                }
                Err(_) => return,
            }
        }
    }

    /// Identity join for tests: every row joins to circuit "c1"; the slot
    /// fallback is inert (`lqos-74t.219` added the resolver parameter).
    fn join_fixed(
        next: &AnalyticsSnapshot,
        deltas: &FxHashMap<HostKey, translate::HostDelta>,
    ) -> FxHashMap<String, CircuitLiveRow> {
        join_by_circuit(next, deltas, |_| Some("c1"), |_| None)
    }

    /// An analytics service on a unique temp socket serving the given
    /// snapshot sequence. The service thread serves forever (test
    /// lifetime); the feed thread replies then exits.
    struct TestService {
        socket: PathBuf,
        dir_unique: String,
    }

    impl Drop for TestService {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
            let _ = std::fs::remove_dir_all(std::env::temp_dir().join(&self.dir_unique));
        }
    }

    fn spawn_service(responses: Vec<AnalyticsSnapshot>) -> TestService {
        let unique = format!(
            "lqosd-bridge-analytics-test-{}-{:?}",
            std::process::id(),
            thread::current().id()
        );
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).expect("test dir");
        let socket = dir.join("analytics.sock");
        let (requester, rx) = snapshot_channel(Duration::from_secs(2));
        let (health_requester, _hrx) = health_channel(Duration::from_secs(2));
        let (state_requester, _srx) = state_channel(Duration::from_secs(2));
        let service = SnapshotService::bind(&socket, requester, health_requester, state_requester)
            .expect("bind service");
        thread::spawn(move || {
            let _ = service.serve();
        });
        thread::spawn(move || feed(rx, responses));
        TestService {
            socket,
            dir_unique: unique,
        }
    }

    fn reset_cache() {
        CACHE.store(Arc::new(BridgeStatsSnapshot::default()));
    }

    #[test]
    fn full_pipe_polls_rates_and_marks_stale_on_absence() {
        let _guard = TEST_LOCK.lock().expect("test invariant");
        reset_cache();
        // Two successful polls (1s apart, +1000 bytes down), then the
        // feeds are exhausted (collector drops) → failure path.
        let service = spawn_service(vec![
            snapshot_at(1_000, vec![host_row(1, "192.0.2.10", 1_000, 500)]),
            snapshot_at(
                2_000,
                vec![host_row_with_dns(
                    1,
                    "192.0.2.10",
                    2_000,
                    1_500,
                    12_000,
                    "8.8.8.8",
                )],
            ),
        ]);
        let mut seeds = FxHashMap::default();
        let mut prev = None;
        let mut totals = None;
        let mut history = flow_history::FlowHistory::new();
        let mut heatmap = circuit_heatmap::CircuitHeatmapAccumulator::new();
        let mut qoo = circuit_qoo::CircuitQooAccumulator::new();
        let mut flow_seeds = FxHashMap::default();
        let mut rate_memory = CircuitRateMemory::default();
        poll_and_store_with(
            &service.socket,
            &mut seeds,
            &mut prev,
            &mut totals,
            &mut history,
            &mut heatmap,
            &mut qoo,
            &mut flow_seeds,
            &mut rate_memory,
            |_| Some("c1".to_string()),
            join_fixed,
        );
        {
            let cache = CACHE.load();
            assert!(!cache.stale);
            assert!(
                cache.by_circuit_id.is_empty(),
                "first poll seeds only (no rate yet)"
            );
            assert_eq!(cache.host_rows, 1);
            assert_eq!(
                cache.dns,
                translate::NetworkDnsSummary::default(),
                "a DNS-free poll publishes the empty state, never zeros"
            );
        }
        poll_and_store_with(
            &service.socket,
            &mut seeds,
            &mut prev,
            &mut totals,
            &mut history,
            &mut heatmap,
            &mut qoo,
            &mut flow_seeds,
            &mut rate_memory,
            |_| Some("c1".to_string()),
            join_fixed,
        );
        {
            let cache = CACHE.load();
            assert!(!cache.stale);
            let row = cache.by_circuit_id.get("c1").expect("circuit joined");
            assert_eq!(row.bytes_per_second.down, 1_000);
            assert_eq!(row.bytes_per_second.up, 1_000);
            // REV-T1: the delivered network fold reflects this poll's host
            // rows (a `NetworkDnsSummary::default()` fold, or a deleted
            // `dns` field, fails here).
            assert_eq!(cache.dns.samples, 1, "one sample on the polled row");
            assert_eq!(cache.dns.histogram.len(), analytics_ipc::LATENCY_BUCKETS);
            assert_eq!(cache.dns.histogram.iter().sum::<u64>(), 1);
            assert_eq!(cache.dns.p50_ms, Some(12.0));
            assert_eq!(cache.dns.resolvers.len(), 1);
            assert_eq!(cache.dns.resolvers[0].median_us, 12_000);
        }
        // Cluster-1 increment 2: the fold populated the heatmap accumulator.
        let heatmap_before_stale = heatmap.publish();
        assert!(heatmap_before_stale.by_circuit.contains_key("c1"));
        assert_eq!(heatmap_before_stale.captured_at_millis, 2_000);
        // Third poll: feeds exhausted → stale last-good (never zeros).
        poll_and_store_with(
            &service.socket,
            &mut seeds,
            &mut prev,
            &mut totals,
            &mut history,
            &mut heatmap,
            &mut qoo,
            &mut flow_seeds,
            &mut rate_memory,
            |_| Some("c1".to_string()),
            join_fixed,
        );
        {
            let cache = CACHE.load();
            assert!(cache.stale, "absence marks stale");
            let row = cache.by_circuit_id.get("c1").expect("last-good preserved");
            assert_eq!(
                row.bytes_per_second.down, 1_000,
                "stale serves LAST-GOOD, never zeros"
            );
        }
        assert_eq!(
            heatmap.publish().captured_at_millis,
            2_000,
            "the stale path folds nothing (last-good heatmap preserved)"
        );
        reset_cache();
    }

    /// `lqos-74t.117`: a counter reset (retention eviction) and a missing
    /// host row must NOT drop/zero a continuously transmitting circuit. The
    /// last interval delta is carried for a reset, the last-good row is
    /// carried for a missing row, and both are marked in
    /// `last_good_circuit_ids` (stale/last-good, never a silent gap).
    #[test]
    fn counter_reset_and_missing_host_row_serve_last_good() {
        let _guard = TEST_LOCK.lock().expect("test invariant");
        reset_cache();
        let service = spawn_service(vec![
            snapshot_at(1_000, vec![host_row(1, "192.0.2.10", 1_000, 500)]),
            snapshot_at(2_000, vec![host_row(1, "192.0.2.10", 2_000, 1_500)]),
            // Counter reset: both cumulative counters drop.
            snapshot_at(3_000, vec![host_row(1, "192.0.2.10", 100, 50)]),
            // Host row missing from the snapshot entirely.
            snapshot_at(4_000, vec![]),
        ]);
        let mut seeds = FxHashMap::default();
        let mut prev = None;
        let mut totals = None;
        let mut history = flow_history::FlowHistory::new();
        let mut heatmap = circuit_heatmap::CircuitHeatmapAccumulator::new();
        let mut qoo = circuit_qoo::CircuitQooAccumulator::new();
        let mut flow_seeds = FxHashMap::default();
        let mut rate_memory = CircuitRateMemory::default();
        for _ in 0..4 {
            poll_and_store_with(
                &service.socket,
                &mut seeds,
                &mut prev,
                &mut totals,
                &mut history,
                &mut heatmap,
                &mut qoo,
                &mut flow_seeds,
                &mut rate_memory,
                |_| Some("c1".to_string()),
                join_fixed,
            );
            let cache = CACHE.load();
            let poll = cache.captured_at_millis;
            if poll >= 3_000 {
                let row = cache
                    .by_circuit_id
                    .get("c1")
                    .unwrap_or_else(|| panic!("c1 dropped at poll {poll}"));
                assert_eq!(
                    row.bytes_per_second.down, 1_000,
                    "reset/missing poll {poll} must serve last-good, not zero"
                );
                assert_eq!(row.bytes_per_second.up, 1_000);
                assert!(
                    cache.last_good_circuit_ids.contains("c1"),
                    "poll {poll} must mark c1 as last-good"
                );
            }
        }
        reset_cache();
    }

    /// REV-C2 (`dns-ui-A`): a carried last-good row keeps its throughput but
    /// must NOT present the last fresh poll's DNS measurement as current —
    /// DNS samples are per-poll instantaneous, not rates, so they are cleared
    /// rather than aged with the row.
    #[test]
    fn carried_last_good_rows_clear_dns_and_keep_throughput() {
        let captured_millis = 3_000u64;
        let seen_at = 1_000u64;
        let mut dns_histogram = vec![0u64; 50];
        dns_histogram[1] = 1;
        let remembered_row = CircuitLiveRow {
            bytes_per_second: DownUpOrder::new(1_000, 500),
            last_seen_nanos: 5_000,
            dns_current_p50_nanos: Some(12_000_000),
            dns_histogram,
            dns_resolvers: vec![translate::DnsResolverStat {
                resolver_ip: "8.8.8.8".parse().expect("test invariant"),
                samples: 1,
                median_us: 12_000,
            }],
            ..Default::default()
        };
        let mut remembered: FxHashMap<String, (CircuitLiveRow, u64)> = FxHashMap::default();
        remembered.insert("c1".to_string(), (remembered_row, seen_at));
        let mut joined: FxHashMap<String, CircuitLiveRow> = FxHashMap::default();

        let carried = carry_last_good_rows(&mut joined, &remembered, captured_millis);

        assert!(carried.contains("c1"));
        let row = &joined["c1"];
        assert_eq!(
            row.bytes_per_second,
            DownUpOrder::new(1_000, 500),
            "the rate fields still carry"
        );
        assert_eq!(
            row.last_seen_nanos,
            5_000 + (captured_millis - seen_at) * 1_000_000,
            "the age still grows by the idle time"
        );
        assert_eq!(row.dns_current_p50_nanos, None, "no stale median");
        assert!(row.dns_histogram.is_empty(), "no stale buckets");
        assert!(row.dns_resolvers.is_empty(), "no stale resolvers");
    }

    #[test]
    fn missing_socket_marks_stale_from_empty() {
        let _guard = TEST_LOCK.lock().expect("test invariant");
        reset_cache();
        let mut seeds = FxHashMap::default();
        let mut prev = None;
        let mut totals = None;
        let mut history = flow_history::FlowHistory::new();
        let mut heatmap = circuit_heatmap::CircuitHeatmapAccumulator::new();
        let mut qoo = circuit_qoo::CircuitQooAccumulator::new();
        let mut flow_seeds = FxHashMap::default();
        let mut rate_memory = CircuitRateMemory::default();
        let absent = std::env::temp_dir().join("lqosd-absent-analytics.sock");
        poll_and_store_with(
            &absent,
            &mut seeds,
            &mut prev,
            &mut totals,
            &mut history,
            &mut heatmap,
            &mut qoo,
            &mut flow_seeds,
            &mut rate_memory,
            |_| Some("c1".to_string()),
            join_fixed,
        );
        let cache = CACHE.load();
        assert!(cache.stale);
        assert!(cache.by_circuit_id.is_empty());
        reset_cache();
    }

    #[test]
    fn full_population_limit_is_the_bridge_maximum() {
        // §5.1.6: idle circuits must not vanish behind a display-sized
        // limit; the poll requests the full table.
        assert_eq!(FULL_POPULATION_LIMIT, 10_000);
        assert_eq!(FULL_POPULATION_LIMIT, analytics_ipc::DEFAULT_MAX_ROWS);
    }

    #[test]
    fn interval_bytes_per_second_scales_counter_deltas_over_the_window() {
        // K2 slice 1 top-level series; 3b rev 834: BYTES/second (the
        // sparkline calls to_bits_from_bytes, the LTS fields are bytes).
        assert_eq!(
            interval_bytes_per_second(1_000, 0, 1_000),
            1_000,
            "1000 B over 1 s = 1000 B/s"
        );
        assert_eq!(
            interval_bytes_per_second(0, 1_000, 1_000),
            0,
            "counter reset yields zero"
        );
        assert_eq!(
            interval_bytes_per_second(1_000, 0, 0),
            0,
            "zero window yields zero"
        );
    }

    /// `.66.2`: the DEMAND class split diffs like the actual/shaped totals; an
    /// absent counter (legacy / older bridge) yields zeros, and a counter reset
    /// saturates to 0 so the rate never under-counts.
    #[test]
    fn interval_rate_differences_class_counters_and_handles_absence() {
        let counters = |down: u64, up: u64| analytics_ipc::DirectionalCounters {
            download_bytes: down,
            upload_bytes: up,
        };
        // 1 s window: +1000 down / +500 up on the mapped class.
        assert_eq!(
            interval_rate(Some(&counters(2_000, 1_500)), 1_000, 1_000, 1_000),
            DownUpOrder::new(1_000, 500)
        );
        // Absent counters → zeros (no underflow from a 0 "now").
        assert_eq!(interval_rate(None, 1_000, 1_000, 1_000), DownUpOrder::zeroed());
        // Counter reset → saturating_sub → 0.
        assert_eq!(
            interval_rate(Some(&counters(0, 0)), 1_000, 1_000, 1_000),
            DownUpOrder::zeroed()
        );
        assert_eq!(counter_down(None), 0);
        assert_eq!(counter_up(None), 0);
        // Conservation: diffing mapped + unmapped equals the actual delta when the
        // source holds mapped+unmapped == actual.
        let mapped = interval_rate(Some(&counters(2_000, 1_500)), 1_000, 1_000, 1_000);
        let unmapped = interval_rate(Some(&counters(600, 300)), 500, 200, 1_000);
        assert_eq!(
            DownUpOrder::new(mapped.down + unmapped.down, mapped.up + unmapped.up),
            DownUpOrder::new(1_100, 600),
        );
    }

    #[test]
    fn real_snapshot_conservation_identity_holds() {
        // K2 slice 1 oracle: a checked-in real `.12` snapshot (pulled from
        // the heimdall bridge under the plain 100 Mbps fixture). The per-host
        // actual rows account for the whole-bridge top-level counters within
        // the tracking bound; the diagnostics disclose the gap (zero here).
        const FIXTURE: &[u8] = include_bytes!("testdata/snapshot_real.cbor");
        let snapshot: AnalyticsSnapshot =
            serde_cbor::from_slice(FIXTURE).expect("fixture decodes as an AnalyticsSnapshot");
        let top = snapshot.actual.as_ref().expect("top-level actual counters");
        assert!(
            !snapshot.hosts.is_empty(),
            "the fixture carries real host rows"
        );
        let host_down: u64 = snapshot.hosts.iter().map(|h| h.actual.download_bytes).sum();
        let host_up: u64 = snapshot.hosts.iter().map(|h| h.actual.upload_bytes).sum();
        let within = |host: u64, top: u64| {
            if top == 0 {
                return host == 0;
            }
            host.abs_diff(top) * 100 <= top * 2
        };
        assert!(
            within(host_down, top.download_bytes),
            "down: hosts {host_down} vs top {}",
            top.download_bytes
        );
        assert!(
            within(host_up, top.upload_bytes),
            "up: hosts {host_up} vs top {}",
            top.upload_bytes
        );
        assert_eq!(
            snapshot.diagnostics.host_capacity_drops, 0,
            "no host-capacity truncation in the fixture"
        );
    }

    /// rev 828: the LTS/Insight trigger fires on the collation cadence, is
    /// armed (not fired) on its first tick, and never fires while disabled
    /// (the `gather_stats` + `is_active()` guard).
    #[test]
    fn lts_trigger_fires_on_the_collation_cadence_under_the_guard() {
        let mut cadence = LtsSubmitCadence::new(Duration::from_secs(10));
        let t0 = Instant::now();

        // Disabled never fires and never arms.
        assert!(!lts_submit_due(
            false,
            &mut cadence,
            t0 + Duration::from_secs(30)
        ));
        // Enabled: the first tick only arms.
        assert!(!lts_submit_due(true, &mut cadence, t0));
        // Inside the period: no fire.
        assert!(!lts_submit_due(
            true,
            &mut cadence,
            t0 + Duration::from_secs(9)
        ));
        // At the period: fire, and re-arm relative to the fire time.
        assert!(lts_submit_due(
            true,
            &mut cadence,
            t0 + Duration::from_secs(10)
        ));
        assert!(!lts_submit_due(
            true,
            &mut cadence,
            t0 + Duration::from_secs(11)
        ));
        assert!(lts_submit_due(
            true,
            &mut cadence,
            t0 + Duration::from_secs(20)
        ));
    }

    /// The trigger advances the legacy 1 Hz counter once per tick so the
    /// 60-tick shaper-utilization payload keeps its ~60 s cadence.
    #[test]
    fn lts_trigger_counter_advances_per_tick() {
        let (tx, _rx) = crossbeam_channel::bounded(1);
        let mut trigger = LtsSubmitTrigger::new(false, Duration::from_secs(10), tx);
        let t0 = Instant::now();
        for offset in 0..60 {
            trigger.on_tick(t0 + Duration::from_secs(offset));
        }
        assert_eq!(trigger.counter, 60);
    }

    /// 3b §1.1: the all-protocol pps field folds the per-IP SENT rows.
    #[test]
    fn total_sent_packets_per_second_sums_the_per_ip_rows() {
        let mut by_ip: FxHashMap<IpAddr, IpLiveRow> = FxHashMap::default();
        by_ip.insert(
            "192.0.2.1".parse().expect("ip"),
            IpLiveRow {
                packets_sent_per_second: DownUpOrder::new(3, 4),
                ..IpLiveRow::default()
            },
        );
        by_ip.insert(
            "192.0.2.2".parse().expect("ip"),
            IpLiveRow {
                packets_sent_per_second: DownUpOrder::new(5, 6),
                ..IpLiveRow::default()
            },
        );
        assert_eq!(
            total_sent_packets_per_second(&by_ip),
            DownUpOrder::new(8, 10)
        );
    }

    /// 3b rev 857 (the fourth K3-orphan): the live streaming-shaper rates come
    /// from the bridge snapshot when the actor is active — headline = the
    /// DELIVERED (shaped) bits/s, packets = the enqueued fold.
    #[test]
    fn live_shaper_rates_read_the_bridge_snapshot() {
        let mut by_ip: FxHashMap<IpAddr, IpLiveRow> = FxHashMap::default();
        by_ip.insert(
            "192.0.2.1".parse().expect("ip"),
            IpLiveRow {
                packets_per_second: DownUpOrder::new(3, 4),
                ..IpLiveRow::default()
            },
        );
        let snapshot = BridgeStatsSnapshot {
            bridge_shaped_bytes_per_second: DownUpOrder::new(250, 100),
            by_ip,
            ..BridgeStatsSnapshot::default()
        };
        assert_eq!(
            live_shaper_rates(&snapshot),
            (
                DownUpOrder::new(2_000, 800),
                DownUpOrder::new(2_000, 800),
                DownUpOrder::new(3, 4),
            )
        );
    }

    /// 3b rev 871 (the fifth orphan-class repoint): the gateway `circuit_live`
    /// responder folds the bridge's per-IP rows into per-device DELIVERED
    /// rates (demand != delivered in the fixture).
    #[test]
    fn circuit_device_rates_use_the_delivered_series() {
        use lqos_config::{ConfigShapedDevices, ShapedDevice};
        use lqos_network_devices::{NetworkDevicesCatalog, ShapedDevicesCatalog};
        use std::net::Ipv4Addr;
        use std::sync::Arc;

        let mut shaped = ConfigShapedDevices::default();
        shaped.replace_with_new_data(vec![ShapedDevice {
            circuit_id: "c1".to_string(),
            circuit_name: "C1".to_string(),
            device_id: "d1".to_string(),
            parent_node: "ap".to_string(),
            ipv4: vec![(Ipv4Addr::new(100, 97, 0, 1), 32)],
            circuit_hash: lqos_utils::hash_to_i64("c1"),
            device_hash: lqos_utils::hash_to_i64("d1"),
            ..ShapedDevice::default()
        }]);
        let shaped_catalog = ShapedDevicesCatalog::from_shaped_devices(Arc::new(shaped));
        let catalog = NetworkDevicesCatalog::from_snapshots(shaped_catalog, Arc::new(Vec::new()));

        let mut by_ip: FxHashMap<IpAddr, IpLiveRow> = FxHashMap::default();
        by_ip.insert(
            "100.97.0.1".parse().expect("ip"),
            IpLiveRow {
                bytes_per_second: DownUpOrder::new(999_999, 999_999), // demand
                shaped_bytes_per_second: DownUpOrder::new(1_000, 500), // delivered
                tcp_packets: 40,
                tcp_retransmits: 2,
                rtt_current_p50_nanos: Some(2_000_000),
                ..IpLiveRow::default()
            },
        );
        let circuit_hash = lqos_utils::hash_to_i64("c1");
        let device_hash = lqos_utils::hash_to_i64("d1");
        let rates = circuit_device_delivered_rates(
            &by_ip,
            &FxHashMap::default(),
            &catalog,
            circuit_hash,
        );
        let entry = rates.get(&device_hash).expect("device present");
        assert_eq!(entry.bytes, DownUpOrder::new(1_000, 500));
        assert_eq!(entry.tcp_packets, DownUpOrder::new(40, 0));
        assert_eq!(entry.tcp_retries, DownUpOrder::new(2, 0));
        assert_eq!(entry.rtts, vec![2.0]);
        assert!(
            circuit_device_delivered_rates(
                &by_ip,
                &FxHashMap::default(),
                &catalog,
                circuit_hash + 1,
            )
            .is_empty(),
            "a different circuit hash yields nothing"
        );
    }

    #[test]
    fn circuit_device_delivered_rates_supports_single_device_tunnel_and_skips_multi_device() {
        use lqos_config::{ConfigShapedDevices, ShapedDevice};
        use lqos_network_devices::{NetworkDevicesCatalog, ShapedDevicesCatalog};
        use lqos_utils::units::down_up_retransmit_sample;
        use std::sync::Arc;

        let single_circuit_hash = lqos_utils::hash_to_i64("unit-1000");
        let single_device_hash = lqos_utils::hash_to_i64("unit-1000-dev");
        let multi_circuit_hash = lqos_utils::hash_to_i64("unit-2000");

        let mut shaped = ConfigShapedDevices::default();
        shaped.replace_with_new_data(vec![
            ShapedDevice {
                circuit_id: "unit-1000".to_string(),
                device_id: "unit-1000-dev".to_string(),
                circuit_hash: single_circuit_hash,
                device_hash: single_device_hash,
                ..ShapedDevice::default()
            },
            ShapedDevice {
                circuit_id: "unit-2000".to_string(),
                device_id: "unit-2000-a".to_string(),
                circuit_hash: multi_circuit_hash,
                device_hash: lqos_utils::hash_to_i64("unit-2000-a"),
                ..ShapedDevice::default()
            },
            ShapedDevice {
                circuit_id: "unit-2000".to_string(),
                device_id: "unit-2000-b".to_string(),
                circuit_hash: multi_circuit_hash,
                device_hash: lqos_utils::hash_to_i64("unit-2000-b"),
                ..ShapedDevice::default()
            },
        ]);
        let shaped_catalog = ShapedDevicesCatalog::from_shaped_devices(Arc::new(shaped));
        let catalog = NetworkDevicesCatalog::from_snapshots(shaped_catalog, Arc::new(Vec::new()));

        let mut by_ip: FxHashMap<IpAddr, IpLiveRow> = FxHashMap::default();
        by_ip.insert(
            "0.0.0.0".parse().expect("ip"),
            IpLiveRow {
                shaped_bytes_per_second: DownUpOrder::new(0, 632),
                ..IpLiveRow::default()
            },
        );

        let mut by_circuit_id: FxHashMap<String, translate::CircuitLiveRow> = FxHashMap::default();
        by_circuit_id.insert(
            "unit-1000".to_string(),
            translate::CircuitLiveRow {
                shaped_bytes_per_second: DownUpOrder::new(739_204, 19_425),
                rtt_current_p50_nanos: DownUpOrder {
                    down: Some(8_000_000),
                    up: Some(2_000_000),
                },
                tcp_retransmit_sample: down_up_retransmit_sample(
                    DownUpOrder { down: 2, up: 1 },
                    DownUpOrder { down: 80, up: 40 },
                ),
                ..Default::default()
            },
        );
        by_circuit_id.insert(
            "unit-2000".to_string(),
            translate::CircuitLiveRow {
                shaped_bytes_per_second: DownUpOrder::new(50_000, 10_000),
                ..Default::default()
            },
        );

        let single = circuit_device_delivered_rates(
            &by_ip,
            &by_circuit_id,
            &catalog,
            single_circuit_hash,
        );
        let entry = single.get(&single_device_hash).expect("tunnel device present");
        assert_eq!(entry.bytes, DownUpOrder::new(739_204, 19_425));
        assert_eq!(entry.tcp_packets, DownUpOrder::new(80, 40));
        assert_eq!(entry.tcp_retries, DownUpOrder::new(2, 1));
        assert_eq!(entry.rtts, vec![8.0, 2.0]);

        let multi = circuit_device_delivered_rates(
            &by_ip,
            &by_circuit_id,
            &catalog,
            multi_circuit_hash,
        );
        assert!(
            multi.is_empty(),
            "multi-device tunnel circuit must not fabricate per-device rates"
        );
    }

    /// 3b §1.1 (rev 834 ruling c): the protocol splits are per-second deltas
    /// from the per-FlowId packet seed — not a lifetime tally — and their sum
    /// conserves against the all-protocol sent pps fold.
    #[test]
    fn flow_packet_seed_differences_protocol_rates_and_conserves() {
        // 3b rev 866 sweep-fixture guard: the DEMAND is deliberately larger
        // than the DELIVERED series, so a per-flow rate built from `actual`
        // would fail the byte-rate assertion below.
        let flow = |protocol: u8, sent_down: u64, sent_up: u64| analytics_ipc::FlowRow {
            id: analytics_ipc::FlowId {
                protocol,
                ..analytics_ipc::FlowId::default()
            },
            sent_pkts_down: sent_down,
            sent_pkts_up: sent_up,
            actual: analytics_ipc::DirectionalCounters {
                download_bytes: sent_down + 10_000,
                upload_bytes: sent_up + 10_000,
            },
            shaped: analytics_ipc::DirectionalCounters {
                download_bytes: sent_down,
                upload_bytes: sent_up,
            },
            ..analytics_ipc::FlowRow::default()
        };
        let mut seeds: FxHashMap<analytics_ipc::FlowId, FlowSeed> = FxHashMap::default();
        // First poll seeds only (no rates).
        let (directional, protocol) = compute_flow_rates(
            &mut seeds,
            &[flow(6, 100, 0), flow(17, 0, 100), flow(1, 10, 0)],
            1_000,
        );
        assert!(
            directional.is_empty(),
            "first sight yields no directional rate"
        );
        assert_eq!(protocol.total(), DownUpOrder::zeroed());

        // One second later: TCP +100 down, UDP +50 up, ICMP +1 down.
        let (directional, protocol) = compute_flow_rates(
            &mut seeds,
            &[flow(6, 200, 0), flow(17, 0, 150), flow(1, 11, 0)],
            1_000,
        );
        assert_eq!(protocol.tcp, DownUpOrder::new(100, 0));
        assert_eq!(protocol.udp, DownUpOrder::new(0, 50));
        assert_eq!(protocol.icmp, DownUpOrder::new(1, 0));
        assert_eq!(protocol.total(), DownUpOrder::new(101, 50));
        // `.65`: the directional map is the only per-flow byte rate; it splits
        // the same seed deltas down/up (the retired combined map is gone).
        assert_eq!(directional.values().map(|row| row.down).sum::<u64>(), 101);
        assert_eq!(directional.values().map(|row| row.up).sum::<u64>(), 50);
        let tcp_id = analytics_ipc::FlowId {
            protocol: 6,
            ..analytics_ipc::FlowId::default()
        };
        assert_eq!(
            directional.get(&tcp_id).copied(),
            Some(DownUpOrder::new(100, 0)),
            "the TCP delta is down-only"
        );

        // Conservation: the same cumulative counters at the HOST level fold to
        // the same per-second all-protocol total.
        let host = |sent_down: u64, sent_up: u64| HostRow {
            id: HostId {
                circuit_id: 1,
                subscriber_ip: "192.0.2.1".parse().expect("ip"),
            },
            sent_packets: DirectionalPackets {
                download_packets: sent_down,
                upload_packets: sent_up,
            },
            ..HostRow::default()
        };
        let prev = AnalyticsSnapshot {
            captured_at_millis: 0,
            hosts: vec![host(110, 100)],
            ..AnalyticsSnapshot::default()
        };
        let (_, prev_seeds) = translate::difference(&FxHashMap::default(), 0, &prev);
        let next = AnalyticsSnapshot {
            captured_at_millis: 1_000,
            hosts: vec![host(211, 150)],
            ..AnalyticsSnapshot::default()
        };
        let (deltas, _) = translate::difference(&prev_seeds, 0, &next);
        let by_ip = build_by_ip_rates(&deltas, &next.hosts, next.captured_at_millis);
        assert_eq!(
            total_sent_packets_per_second(&by_ip),
            protocol.total(),
            "Σ protocol deltas == the HostRow sent pps fold"
        );
    }

    /// B1 residual pin: non-6/17/1 transports reach the ALL-PROTOCOL host fold
    /// but are DROPPED from the three classified buckets, so
    /// `Σ(tcp+udp+icmp) < all-protocol` whenever Unknown transport is present.
    #[test]
    fn unknown_transport_flows_reach_the_all_protocol_fold_only() {
        let flow = |protocol: u8, sent_down: u64, sent_up: u64| analytics_ipc::FlowRow {
            id: analytics_ipc::FlowId {
                protocol,
                ..analytics_ipc::FlowId::default()
            },
            sent_pkts_down: sent_down,
            sent_pkts_up: sent_up,
            ..analytics_ipc::FlowRow::default()
        };
        let mut seeds: FxHashMap<analytics_ipc::FlowId, FlowSeed> = FxHashMap::default();
        // Seed one classified TCP flow and one Unknown flow (58 = ICMPv6).
        let _ = compute_flow_rates(&mut seeds, &[flow(6, 100, 0), flow(58, 20, 0)], 1_000);
        // One second later: TCP +10 down, Unknown +7 down.
        let (_directional, protocol) =
            compute_flow_rates(&mut seeds, &[flow(6, 110, 0), flow(58, 27, 0)], 1_000);
        assert_eq!(
            protocol.total(),
            DownUpOrder::new(10, 0),
            "only the TCP delta is bucketed"
        );
        assert_eq!(protocol.udp, DownUpOrder::zeroed());
        assert_eq!(protocol.icmp, DownUpOrder::zeroed());

        // The host fold counts BOTH transports ⇒ it exceeds the classified sum.
        let host = |sent_down: u64| HostRow {
            id: HostId {
                circuit_id: 1,
                subscriber_ip: "192.0.2.1".parse().expect("ip"),
            },
            sent_packets: DirectionalPackets {
                download_packets: sent_down,
                upload_packets: 0,
            },
            ..HostRow::default()
        };
        let prev = AnalyticsSnapshot {
            captured_at_millis: 0,
            hosts: vec![host(120)],
            ..AnalyticsSnapshot::default()
        };
        let (_, prev_seeds) = translate::difference(&FxHashMap::default(), 0, &prev);
        let next = AnalyticsSnapshot {
            captured_at_millis: 1_000,
            hosts: vec![host(137)],
            ..AnalyticsSnapshot::default()
        };
        let (deltas, _) = translate::difference(&prev_seeds, 0, &next);
        let by_ip = build_by_ip_rates(&deltas, &next.hosts, next.captured_at_millis);
        let all_protocol = total_sent_packets_per_second(&by_ip);
        assert_eq!(
            all_protocol,
            DownUpOrder::new(17, 0),
            "host fold counts TCP + Unknown"
        );
        assert_eq!(
            all_protocol.down - protocol.total().down,
            7,
            "the 7 Unknown packets are the classified residual"
        );
    }

    // ---- u11: the promotion signal (fallback-carried hosts) -------------------

    /// One shaped-device row for the selection gates.
    fn promotion_device(circuit_id: &str, network: &str, prefix: u8) -> lqos_config::ShapedDevice {
        lqos_config::ShapedDevice {
            circuit_id: circuit_id.to_string(),
            circuit_name: circuit_id.to_string(),
            device_id: circuit_id.to_string(),
            device_name: circuit_id.to_string(),
            ipv4: vec![(network.parse().expect("test network"), u32::from(prefix))],
            ..lqos_config::ShapedDevice::default()
        }
    }

    /// One configured range rule (the pure builder never reads the on/off gates;
    /// the per-pass wiring owns those).
    fn promotion_rule(name: &str, range: &str) -> lqos_config::DynamicCircuitRangeRule {
        lqos_config::DynamicCircuitRangeRule {
            name: name.to_string(),
            ip_range: range.parse().expect("test range parses"),
            download_min_mbps: 10.0,
            upload_min_mbps: 5.0,
            download_max_mbps: 25.0,
            upload_max_mbps: 10.0,
            attach_to: String::new(),
        }
    }

    fn promotion_dynamic(
        ranges: Vec<lqos_config::DynamicCircuitRangeRule>,
    ) -> lqos_config::DynamicCircuitsConfig {
        lqos_config::DynamicCircuitsConfig {
            enabled: true,
            enable_unknown_ip_promotion: true,
            ranges,
            ..lqos_config::DynamicCircuitsConfig::default()
        }
    }

    /// A combined catalog over exactly these device rows (no overlay rows).
    ///
    /// `replace_with_new_data` is what builds the LPM trie and the row hashes, so
    /// a hand-constructed `devices` vector alone would resolve nothing.
    fn promotion_catalog(
        devices: Vec<lqos_config::ShapedDevice>,
    ) -> lqos_network_devices::NetworkDevicesCatalog {
        let mut shaped = lqos_config::ConfigShapedDevices::default();
        shaped.replace_with_new_data(devices);
        lqos_network_devices::NetworkDevicesCatalog::from_snapshots(
            lqos_network_devices::ShapedDevicesCatalog::from_shaped_devices(Arc::new(shaped)),
            Arc::new(Vec::new()),
        )
    }

    fn promotion_origins(pairs: &[(&str, &str)]) -> lqos_utils::DynamicOriginRows {
        let mut origins = lqos_utils::DynamicOriginRows::default();
        for (circuit_id, device_id) in pairs {
            origins.insert_row(circuit_id, device_id);
        }
        origins
    }

    fn promotion_snapshot(shaped: Vec<HostRow>, unmapped: Vec<HostRow>) -> AnalyticsSnapshot {
        AnalyticsSnapshot {
            captured_at_millis: 1_000,
            hosts: shaped,
            best_effort_hosts: unmapped,
            ..Default::default()
        }
    }

    /// u11 A1/A3: a shaped row that resolves to the RANGE FALLBACK is a candidate
    /// and carries the host's own CUMULATIVE counters. `shaped` is set to a
    /// different value on purpose: the batch must read `actual`, never the
    /// circuit-side counters.
    #[test]
    fn a_fallback_carried_host_is_a_promotion_candidate() {
        let dynamic = promotion_dynamic(vec![promotion_rule("range-24", "192.168.66.0/24")]);
        let catalog = promotion_catalog(vec![promotion_device(
            "dynamic-range:range-24",
            "192.168.66.0",
            24,
        )]);
        let origins = promotion_origins(&[("dynamic-range:range-24", "dynamic-range:range-24")]);
        let mut row = host_row(7, "192.168.66.4", 5_000_000, 1_000_000);
        row.shaped = DirectionalCounters {
            download_bytes: 99_000_000,
            upload_bytes: 99_000_000,
        };

        let batch = build_promotion_activity(
            &promotion_snapshot(vec![row], vec![]),
            &dynamic,
            &catalog,
            &origins,
        );

        assert_eq!(batch.len(), 1, "the fallback-carried host is a candidate");
        assert_eq!(
            batch[0].ip,
            "192.168.66.4".parse::<IpAddr>().expect("ip parses")
        );
        assert_eq!(
            batch[0].cumulative_bytes, 6_000_000,
            "the host's own actual down+up, never the circuit-side counters"
        );
        assert_eq!(
            batch[0].source,
            lqos_network_devices::ActivitySource::Circuit(7),
            "the counter-source identity is the numeric bridge circuit"
        );
    }

    /// u11 A3: a LOOKALIKE circuit id (`dynamic-range:range-24-extra`) is not the
    /// fallback, even with the origin marker present — a prefix match would
    /// accept it, which is why the id must match exactly.
    #[test]
    fn a_lookalike_circuit_id_is_not_a_promotion_candidate() {
        let dynamic = promotion_dynamic(vec![promotion_rule("range-24", "192.168.66.0/24")]);
        let lookalike = "dynamic-range:range-24-extra";
        let catalog = promotion_catalog(vec![promotion_device(lookalike, "192.168.66.0", 24)]);
        let origins = promotion_origins(&[(lookalike, lookalike)]);

        let batch = build_promotion_activity(
            &promotion_snapshot(
                vec![host_row(7, "192.168.66.4", 5_000_000, 1_000_000)],
                vec![],
            ),
            &dynamic,
            &catalog,
            &origins,
        );
        assert!(
            batch.is_empty(),
            "a name lookalike must never be treated as the range fallback: {batch:?}"
        );
    }

    /// u11 A3: the origin marker is required too. A row whose id LOOKS right but
    /// which the fold did not synthesize (no `DynamicOriginRows` entry) is not
    /// the fallback — that is what keeps operator rows sharing the prefix out.
    #[test]
    fn a_fallback_shaped_row_without_the_origin_marker_is_not_a_candidate() {
        let dynamic = promotion_dynamic(vec![promotion_rule("range-24", "192.168.66.0/24")]);
        let catalog = promotion_catalog(vec![promotion_device(
            "dynamic-range:range-24",
            "192.168.66.0",
            24,
        )]);
        let batch = build_promotion_activity(
            &promotion_snapshot(
                vec![host_row(7, "192.168.66.4", 5_000_000, 1_000_000)],
                vec![],
            ),
            &dynamic,
            &catalog,
            &promotion_origins(&[]),
        );
        assert!(
            batch.is_empty(),
            "origin alone or id alone is not the fallback; both are required"
        );
    }

    /// u11 A3: other shaped rows are never candidates — a provisioned device, an
    /// already-promoted `:<ip>` row and a RADIUS row each answer no. The promoted
    /// identity is the important one: its host's traffic is carried by its OWN
    /// circuit, not by the fallback.
    #[test]
    fn provisioned_promoted_and_radius_rows_are_not_candidates() {
        let dynamic = promotion_dynamic(vec![promotion_rule("range-24", "192.168.66.0/24")]);
        let promoted = "dynamic-range:range-24:192.168.66.4";
        let catalog = promotion_catalog(vec![
            promotion_device("sub-1", "192.168.66.2", 32),
            promotion_device(promoted, "192.168.66.4", 32),
            promotion_device("radius:abc", "192.168.66.5", 32),
        ]);
        // The fallback's origin marker exists; these rows are not it.
        let origins = promotion_origins(&[("dynamic-range:range-24", "dynamic-range:range-24")]);
        let batch = build_promotion_activity(
            &promotion_snapshot(
                vec![
                    host_row(3, "192.168.66.2", 5_000_000, 0),
                    host_row(4, "192.168.66.4", 5_000_000, 0),
                    host_row(5, "192.168.66.5", 5_000_000, 0),
                ],
                vec![],
            ),
            &dynamic,
            &catalog,
            &origins,
        );
        assert!(
            batch.is_empty(),
            "only the fold-synthesized fallback may carry a candidate: {batch:?}"
        );
    }

    /// u11 A3: genuine unmapped rows stay — but only inside a configured range.
    /// A host outside every rule can never promote, so it never spends the batch.
    #[test]
    fn unmapped_hosts_are_candidates_only_inside_a_configured_range() {
        let dynamic = promotion_dynamic(vec![promotion_rule("range-24", "192.168.66.0/24")]);
        let catalog = promotion_catalog(vec![]);
        let batch = build_promotion_activity(
            &promotion_snapshot(
                vec![],
                vec![
                    host_row(0, "192.168.66.9", 4_096, 0),
                    host_row(0, "198.51.100.9", 4_096, 0),
                ],
            ),
            &dynamic,
            &catalog,
            &promotion_origins(&[]),
        );
        assert_eq!(
            batch.len(),
            1,
            "only the in-range unmapped host is a candidate: {batch:?}"
        );
        assert_eq!(
            batch[0].source,
            lqos_network_devices::ActivitySource::Unmapped
        );
    }

    /// u11 A5: one host, two counter accumulators. The deltas cannot be priced
    /// across sources, so the host is DROPPED for this pass instead of summed.
    #[test]
    fn an_ambiguous_host_is_dropped_rather_than_summed() {
        let dynamic = promotion_dynamic(vec![promotion_rule("range-24", "192.168.66.0/24")]);
        let catalog = promotion_catalog(vec![promotion_device(
            "dynamic-range:range-24",
            "192.168.66.0",
            24,
        )]);
        let origins = promotion_origins(&[("dynamic-range:range-24", "dynamic-range:range-24")]);
        let batch = build_promotion_activity(
            &promotion_snapshot(
                vec![host_row(7, "192.168.66.4", 5_000_000, 0)],
                vec![host_row(0, "192.168.66.4", 5_000_000, 0)],
            ),
            &dynamic,
            &catalog,
            &origins,
        );
        assert!(
            batch.is_empty(),
            "two sources for one IP are ambiguous, never additive: {batch:?}"
        );
    }

    /// u11 A4: the batch is bounded and deterministic — sorted by address, capped
    /// AFTER filtering, so ineligible rows cannot crowd out eligible ones.
    #[test]
    fn the_batch_is_sorted_and_capped_after_filtering() {
        let dynamic = promotion_dynamic(vec![promotion_rule("default", "0.0.0.0/0")]);
        let catalog = promotion_catalog(vec![]);
        let mut unmapped = Vec::new();
        for index in 0..(PROMOTION_BATCH_LIMIT + 25) {
            // Reverse order on purpose: the batch sorts, so the cap keeps the
            // LOWEST addresses deterministically.
            let host = format!("10.200.{}.{}", index / 250, index % 250 + 1);
            unmapped.push(host_row(0, &host, 4_096, 0));
        }
        // An out-of-range row costs nothing, but keep one to prove the filter
        // runs before the cap.
        unmapped.push(host_row(0, "203.0.113.7", 4_096, 0));
        let batch = build_promotion_activity(
            &promotion_snapshot(vec![], unmapped),
            &dynamic,
            &catalog,
            &promotion_origins(&[]),
        );
        assert_eq!(batch.len(), PROMOTION_BATCH_LIMIT);
        assert!(
            batch.windows(2).all(|pair| pair[0].ip <= pair[1].ip),
            "the batch order is deterministic"
        );
        assert_eq!(
            batch[0].ip,
            "10.200.0.1".parse::<IpAddr>().expect("ip parses"),
            "the cap keeps the lowest addresses"
        );
    }

}

/// Test-only `network.json` store fixtures shared by the bridge-analytics and
/// stats-submission tests.
///
/// The tree store is PROCESS-GLOBAL, and writing it is only serialized, never
/// undone: a fixture that leaves its nodes behind becomes another module's
/// unexpected input. Every writer therefore returns [`TreeStoreRestore`], which
/// puts the previous node set back when the test ends.
#[cfg(test)]
pub(crate) mod tree_fixtures {
    use lqos_config::NetworkJsonNode;
    use lqos_utils::units::DownUpOrder;

    /// Restores the process-global `network.json` node set on drop.
    pub(crate) struct TreeStoreRestore {
        nodes: Vec<NetworkJsonNode>,
    }

    impl Drop for TreeStoreRestore {
        fn drop(&mut self) {
            let nodes = std::mem::take(&mut self.nodes);
            lqos_network_devices::with_network_json_write(|net_json| {
                net_json.nodes = nodes;
            });
        }
    }

    /// Replaces the whole tree store with `nodes`, returning the guard that
    /// restores the previous nodes. Callers hold [`hold_network_json_lock`] (and
    /// bind the guard) for the test's lifetime.
    pub(crate) fn write_store_nodes(nodes: Vec<NetworkJsonNode>) -> TreeStoreRestore {
        let previous =
            lqos_network_devices::with_network_json_read(|net_json| net_json.nodes.clone());
        lqos_network_devices::with_network_json_write(|net_json| {
            net_json.nodes = nodes;
        });
        TreeStoreRestore { nodes: previous }
    }

    /// One store node whose `parents` chain is given explicitly (self-inclusive
    /// below root, as `network.json` publishes it).
    pub(crate) fn store_node(
        name: &str,
        parents: Vec<usize>,
        immediate: Option<usize>,
    ) -> NetworkJsonNode {
        NetworkJsonNode {
            name: name.to_string(),
            id: Some(name.to_string()),
            max_throughput: (0.0, 0.0),
            current_throughput: DownUpOrder::zeroed(),
            current_packets: DownUpOrder::zeroed(),
            current_tcp_packets: DownUpOrder::zeroed(),
            current_udp_packets: DownUpOrder::zeroed(),
            current_icmp_packets: DownUpOrder::zeroed(),
            current_tcp_retransmits: DownUpOrder::zeroed(),
            current_tcp_retransmit_packets: DownUpOrder::zeroed(),
            current_rtt_flows: DownUpOrder::zeroed(),
            current_marks: DownUpOrder::zeroed(),
            current_drops: DownUpOrder::zeroed(),
            rtt_buffer: Default::default(),
            parents,
            immediate_parent: immediate,
            node_type: None,
            latitude: None,
            longitude: None,
            active_attachment_name: None,
            heatmap: None,
        }
    }

    /// Holds the crate-wide `network.json` lock for a test's tree lifetime, on top
    /// of the module `TEST_LOCK` these tests also take: the tree is process-global
    /// and `node_manager::local_api` publishes trees in its own tests, so the
    /// module lock alone leaves a cross-module mutation window.
    pub(crate) fn hold_network_json_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::test_support::network_json_test_lock()
            .lock()
            .expect("network.json test lock should not be poisoned")
    }
}

#[cfg(test)]
mod tree_live_tests {
    use super::tree_fixtures::{
        TreeStoreRestore, hold_network_json_lock, store_node, write_store_nodes,
    };
    use super::*;
    use lqos_utils::units::DownUpOrder;

    fn row(shaped_down: u64, shaped_up: u64) -> translate::CircuitLiveRow {
        translate::CircuitLiveRow {
            bytes_per_second: DownUpOrder::zeroed(),
            shaped_bytes_per_second: DownUpOrder {
                down: shaped_down,
                up: shaped_up,
            },
            sent_packets_per_second: DownUpOrder::zeroed(),
            udp_packets_per_second: DownUpOrder::zeroed(),
            icmp_packets_per_second: DownUpOrder::zeroed(),
            rtt_current_p50_nanos: DownUpOrder {
                down: None,
                up: None,
            },
            rtt_histogram: Default::default(),
            tcp_retransmit_sample: Default::default(),
            last_seen_nanos: 0,
            bridge_circuit_id: 1,
            dns_current_p50_nanos: None,
            dns_histogram: Vec::new(),
            dns_resolvers: Vec::new(),
        }
    }

    /// root -> site -> ap (ap's chain [0,1,2]). The CIRCUIT is a catalog row
    /// (`c1`) whose `parent_node` is `ap` — it is not a tree node.
    /// Returns the store-restore guard: bind it AFTER [`hold_network_json_lock`]
    /// so the tree is put back while the lock is still held.
    fn write_store() -> TreeStoreRestore {
        write_store_nodes(vec![
            store_node("Root", vec![], None),
            store_node("site", vec![0, 1], Some(0)),
            store_node("ap", vec![0, 1, 2], Some(1)),
        ])
    }

    /// `insight-g13` fixture: a three-level published chain
    /// root -> region -> ap -> leaf-site, plus a SIBLING site branch under
    /// root. A circuit whose `parent_node` is `leaf-site` must roll up
    /// leaf-site, ap, region and root — never the sibling.
    /// Returns the store-restore guard (bind it after the lock).
    fn write_branching_store() -> TreeStoreRestore {
        write_store_nodes(vec![
            store_node("Root", vec![], None),
            store_node("region", vec![0, 1], Some(0)),
            store_node("ap", vec![0, 1, 2], Some(1)),
            store_node("leaf-site", vec![0, 1, 2, 3], Some(2)),
            store_node("sibling", vec![0, 4], Some(0)),
        ])
    }

    /// 3b DEFECT 1 oracle (rig-shaped): a catalog circuit `c1` with
    /// `parent_node=ap` lands under `ap` and every ancestor; unmatched is 0.
    #[test]
    fn circuit_rows_attribute_through_their_parent_node() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        let _store = write_store();
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c1".to_string(), "ap".to_string());
        let mut joined = FxHashMap::default();
        joined.insert("c1".to_string(), row(100, 50));

        let (view, _unmatched) = build_tree_live_view(
            &joined, &parents, &lqos_utils::DynamicOriginRows::default(), 42, false, &FxHashMap::default(),
        );
        // ap's chain [0,1,2]: the circuit's shaped bytes roll up ap + ancestors.
        for idx in 0..=2 {
            let sums = view
                .current_throughput
                .get(&idx)
                .copied()
                .unwrap_or_default();
            assert_eq!(
                (sums.down, sums.up),
                (100, 50),
                "node {idx} must carry the rolled circuit rate"
            );
        }
        assert_eq!(view.unmatched_circuits, 0, "the parent join resolves");
        assert!(!view.stale);
        assert_eq!(view.captured_at_millis, 42);
    }

    /// `insight-g13`/`insight-g24`: the per-node packet rollup follows the SAME
    /// self-inclusive `parents` chain as the byte rollup — the circuit's parent
    /// node and every ancestor carry its SENT pps AND its per-protocol split —
    /// and a sibling branch carries only its own circuits (no leak across the
    /// tree, at any level).
    #[test]
    fn current_packets_roll_up_the_parents_chain_and_never_leak_to_a_sibling() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        let _store = write_branching_store();
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c1".to_string(), "leaf-site".to_string());
        parents.insert("c2".to_string(), "sibling".to_string());
        let mut joined = FxHashMap::default();
        let mut leaf = row(100, 50);
        leaf.sent_packets_per_second = DownUpOrder { down: 900, up: 120 };
        leaf.udp_packets_per_second = DownUpOrder { down: 400, up: 30 };
        leaf.icmp_packets_per_second = DownUpOrder { down: 20, up: 4 };
        joined.insert("c1".to_string(), leaf);
        let mut sibling = row(10, 5);
        sibling.sent_packets_per_second = DownUpOrder { down: 7, up: 3 };
        sibling.udp_packets_per_second = DownUpOrder { down: 5, up: 1 };
        sibling.icmp_packets_per_second = DownUpOrder { down: 2, up: 1 };
        joined.insert("c2".to_string(), sibling);

        let (view, unmatched) = build_tree_live_view(
            &joined,
            &parents,
            &lqos_utils::DynamicOriginRows::default(),
            1,
            false,
            &FxHashMap::default(),
        );
        assert_eq!(unmatched.total(), 0, "both parents resolve");
        // leaf-site's chain [0,1,2,3]: region, ap and the leaf all carry c1.
        for idx in 1..=3 {
            assert_eq!(
                view.current_packets.get(&idx),
                Some(&DownUpOrder { down: 900, up: 120 }),
                "node {idx} must carry c1's SENT pps, self-inclusive"
            );
            assert_eq!(
                view.current_udp_packets.get(&idx),
                Some(&DownUpOrder { down: 400, up: 30 }),
                "node {idx} carries c1's UDP split on the same chain"
            );
            assert_eq!(
                view.current_icmp_packets.get(&idx),
                Some(&DownUpOrder { down: 20, up: 4 }),
                "node {idx} carries c1's ICMP split on the same chain"
            );
        }
        assert_eq!(
            view.current_packets.get(&0),
            Some(&DownUpOrder { down: 907, up: 123 }),
            "root carries both branches"
        );
        assert_eq!(
            view.current_udp_packets.get(&0),
            Some(&DownUpOrder { down: 405, up: 31 }),
            "root's UDP split carries both branches"
        );
        assert_eq!(
            view.current_icmp_packets.get(&0),
            Some(&DownUpOrder { down: 22, up: 5 }),
            "root's ICMP split carries both branches"
        );
        assert_eq!(
            view.current_packets.get(&4),
            Some(&DownUpOrder { down: 7, up: 3 }),
            "the sibling branch carries only its own circuit"
        );
        assert_eq!(
            view.current_udp_packets.get(&4),
            Some(&DownUpOrder { down: 5, up: 1 }),
            "the sibling's UDP split never picks up c1's counts"
        );
        assert_eq!(
            view.current_icmp_packets.get(&4),
            Some(&DownUpOrder { down: 2, up: 1 }),
            "and neither does its ICMP split"
        );
    }

    /// F3-B A1 (`docs/executive_rtt_rollup_card.md` §4c): the per-node `rtts`
    /// list is the TRACKER `median_latency()` source, NOT the bridge per-IP p50
    /// (`rtt_current_p50_nanos`). A site whose circuits read <100 ms rolls up
    /// <100 ms even when the bridge p50 is high.
    #[test]
    fn current_circuit_without_parent_is_pruned_not_unmatched() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        let _store = write_store();
        let mut joined = FxHashMap::default();
        joined.insert("c1".to_string(), row(1, 1));
        let (view, _unmatched) = build_tree_live_view(
            &joined, &FxHashMap::default(), &lqos_utils::DynamicOriginRows::default(), 1, false, &FxHashMap::default(),
        );
        assert_eq!(view.unmatched_circuits, 0);
        assert_eq!(view.pruned_stale_circuits, 1);
    }

    #[test]
    fn tree_live_view_rtts_use_the_tracker_median_source() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        let _store = write_store();
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c1".to_string(), "ap".to_string());
        let mut joined = FxHashMap::default();
        let mut r = row(100, 50);
        r.rtt_current_p50_nanos = DownUpOrder {
            down: Some(639_000_000),
            up: Some(639_000_000),
        };
        joined.insert("c1".to_string(), r);
        let mut medians: FxHashMap<String, f32> = FxHashMap::default();
        medians.insert("c1".to_string(), 42.0);
        let (view, _unmatched) = build_tree_live_view(
            &joined, &parents, &lqos_utils::DynamicOriginRows::default(), 1, false, &medians,
        );
        // Every node on c1's chain carries the tracker median (42.0), never 639.
        for idx in 0..=2 {
            assert_eq!(
                view.rtts.get(&idx).map(Vec::as_slice),
                Some([42.0f32].as_slice()),
                "node {idx} must use the tracker median source"
            );
        }
    }

    /// 163.1: a stale circuit whose parent is gone is pruned, not reported as
    /// a store mismatch (the structural-remove fix).
    #[test]
    fn stale_circuit_without_a_parent_is_pruned() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        let _store = write_store();
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c1".to_string(), "ap".to_string());
        let mut joined = FxHashMap::default();
        joined.insert("ghost".to_string(), row(999, 999));
        let (view, _unmatched) = build_tree_live_view(
            &joined, &parents, &lqos_utils::DynamicOriginRows::default(), 1, false, &FxHashMap::default(),
        );
        assert_eq!(view.unmatched_circuits, 0, "stale row is not a mismatch");
        assert_eq!(view.pruned_stale_circuits, 1, "stale row pruned");

        // A CURRENT circuit whose parent node is missing is a real mismatch.
        let mut parents2: FxHashMap<String, String> = FxHashMap::default();
        parents2.insert("current".to_string(), "missing-node".to_string());
        let mut joined2 = FxHashMap::default();
        joined2.insert("current".to_string(), row(1, 1));
        let (view, unmatched) = build_tree_live_view(
            &joined2, &parents2, &lqos_utils::DynamicOriginRows::default(), 1, false, &FxHashMap::default(),
        );
        assert_eq!(view.unmatched_circuits, 1, "current circuit missing node warns");
        assert_eq!(
            unmatched,
            UnmatchedCircuits {
                provisioned: 1,
                dynamic_origin: 0
            },
            "a provisioned row with no store node is the warned half"
        );
        assert_eq!(view.pruned_stale_circuits, 0);
    }

    /// u6 A2: a dynamic-origin row whose parent node is absent is COUNTED, never
    /// warned. A range fallback attaches to the store's synthetic root, so the
    /// absent-node case is normal for the fold's rows; warning on it would fire
    /// once a minute, forever, on a healthy box.
    #[test]
    fn dynamic_origin_unmatched_rows_are_counted_but_never_warn() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _store = write_store();
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("dynamic-range:Default".to_string(), "missing-node".to_string());
        let mut joined = FxHashMap::default();
        joined.insert("dynamic-range:Default".to_string(), row(10, 5));
        let mut dynamic_origin = lqos_utils::DynamicOriginRows::new();
        dynamic_origin.insert_row("dynamic-range:Default", "dynamic-range:Default");

        let (view, unmatched) = build_tree_live_view(
            &joined,
            &parents,
            &dynamic_origin,
            1,
            false,
            &FxHashMap::default(),
        );
        assert_eq!(
            view.unmatched_circuits, 1,
            "the count stays in the counter, so the operator still sees it"
        );
        assert_eq!(
            unmatched,
            UnmatchedCircuits {
                provisioned: 0,
                dynamic_origin: 1
            },
            "the fold's own rows are the silent half"
        );
        let mut state = super::UnmatchedWarnState::default();
        assert!(
            !super::unmatched_warn_due(u64::MAX / 4, unmatched.provisioned, &mut state),
            "a dynamic-origin row must never arm the store-divergence WARN"
        );

        // Control: the same row WITHOUT the origin marker is a real divergence
        // and arms the WARN on the first sighting.
        let (_, control) = build_tree_live_view(
            &joined,
            &parents,
            &lqos_utils::DynamicOriginRows::default(),
            1,
            false,
            &FxHashMap::default(),
        );
        assert_eq!(control.provisioned, 1, "control: unmarked rows warn");
    }

    /// u6 A2 (REV-T2): the EMIT SITE, not the helpers.
    ///
    /// A dynamic-origin row whose parent node is absent from `network.json` is
    /// COUNTED into the published view and must never arm the store-divergence
    /// WARN — twice, so a limiter that resets every tick shows up as well. The
    /// same row without the marker then arms it on the first sighting. Passing
    /// the view TOTAL (1) where the emit site needs the PROVISIONED count (0)
    /// fails the dynamic-origin assertions.
    #[test]
    fn publishing_an_unmatched_dynamic_origin_row_never_arms_the_warn() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _store = write_store();
        // The warn state is process-global: start cold so "armed" is THIS test's.
        *super::UNMATCHED_WARN_STATE.lock() = super::UnmatchedWarnState::default();

        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("dynamic-range:Default".to_string(), "missing-node".to_string());
        let mut joined = FxHashMap::default();
        joined.insert("dynamic-range:Default".to_string(), row(10, 5));
        let mut dynamic_origin = lqos_utils::DynamicOriginRows::new();
        dynamic_origin.insert_row("dynamic-range:Default", "dynamic-range:Default");

        for tick in 1..=2 {
            super::publish_tree_live_view(
                &joined,
                &parents,
                &dynamic_origin,
                tick,
                false,
                &FxHashMap::default(),
            );
            let published = super::TREE_LIVE_VIEW.load_full();
            let view = published
                .as_ref()
                .as_ref()
                .expect("the tick publishes a view");
            assert_eq!(
                view.unmatched_circuits, 1,
                "tick {tick}: the operator still sees the count"
            );
            assert!(
                super::UNMATCHED_WARN_STATE.lock().last_warn_unix.is_none(),
                "tick {tick}: a fold row must never arm the store-divergence WARN"
            );
        }

        // Control: the SAME row with no origin marker is a real divergence.
        super::publish_tree_live_view(
            &joined,
            &parents,
            &lqos_utils::DynamicOriginRows::default(),
            3,
            false,
            &FxHashMap::default(),
        );
        assert!(
            super::UNMATCHED_WARN_STATE.lock().last_warn_unix.is_some(),
            "control: a provisioned row arms the WARN at the emit site"
        );
    }

    /// 163.1: the pruned-stale line logs when the count CHANGES, never per tick.
    #[test]
    fn a_standing_pruned_count_logs_once() {
        assert!(!super::stale_prune_logs(0, 0), "a clean world is silent");
        assert!(super::stale_prune_logs(0, 1), "the first prune is news");
        assert!(
            !super::stale_prune_logs(1, 1),
            "the next 1s tick must not re-log the same count"
        );
        assert!(!super::stale_prune_logs(1, 1));
        assert!(super::stale_prune_logs(1, 2), "a deeper prune is news");
        assert!(
            !super::stale_prune_logs(3, 0),
            "a cleared prune needs no line"
        );
    }

    #[test]
    fn sibling_circuit_rows_accumulate() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        let _store = write_store();
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c1".to_string(), "ap".to_string());
        parents.insert("c2".to_string(), "ap".to_string());
        let mut joined = FxHashMap::default();
        joined.insert("c1".to_string(), row(100, 50));
        joined.insert("c2".to_string(), row(30, 20));
        let (view, _unmatched) = build_tree_live_view(
            &joined, &parents, &lqos_utils::DynamicOriginRows::default(), 7, false, &FxHashMap::default(),
        );
        let ap = view.current_throughput.get(&2).copied().unwrap_or_default();
        assert_eq!((ap.down, ap.up), (130, 70), "siblings sum at the AP");
    }

    #[test]
    fn overlay_is_identity_when_inactive_or_never_built() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let mut transport = store_node("x", vec![], None).clone_to_transit();
        transport.current_throughput = (11, 22);
        // Tests never start the actor (is_active()=false) and no view
        // was published: the overlay must be a no-op (legacy identity).
        crate::bridge_analytics::overlay_live_fields(1, &mut transport);
        assert_eq!(transport.current_throughput, (11, 22));
    }

    fn lite_node() -> NetworkTreeLiteNode {
        NetworkTreeLiteNode {
            name: "x".to_string(),
            id: None,
            max_throughput: (0.0, 0.0),
            current_throughput: (1, 2),
            current_tcp_packets: (3, 4),
            current_tcp_retransmit_packets: (0, 0),
            current_retransmits: (0, 0),
            rtts: Vec::new(),
            qoo: (None, None),
            parents: Vec::new(),
            immediate_parent: None,
            node_type: None,
            latitude: None,
            longitude: None,
            subtree_circuit_count: 0,
        }
    }

    /// Cluster 5 (§2.5): the full-transport overlay maps every live field.
    #[test]
    fn apply_live_fields_maps_every_transport_field() {
        let mut view = TreeLiveView::default();
        view.current_throughput
            .insert(3, DownUpOrder { down: 11, up: 22 });
        view.rtts.insert(3, vec![5.0, 6.0]);
        view.current_rtt_flows.insert(3, (7, 8));
        view.current_retransmits.insert(3, (9, 10));
        view.current_tcp_retransmit_packets.insert(3, (101, 102));
        let mut transport = store_node("x", vec![], None).clone_to_transit();
        // F3-B A1: the overlay must NOT clobber `rtts` (the tree RTT now comes
        // from the restored tracker→`node.rtt_buffer` accumulation).
        transport.rtts = vec![9.0];
        apply_live_fields(&view, 3, &mut transport);
        assert_eq!(transport.current_throughput, (11, 22));
        assert_eq!(
            transport.rtts,
            vec![9.0],
            "the E2 overlay must not replace rtts (A1)"
        );
        assert_eq!(transport.current_rtt_flows, (7, 8));
        assert_eq!(transport.current_retransmits, (9, 10));
        assert_eq!(transport.current_tcp_retransmit_packets, (101, 102));
    }

    /// Cluster 5 (§2.5): the lite overlay maps the shared fields and leaves
    /// the kernel-exclusive ones (`current_tcp_packets`, `qoo`) untouched.
    #[test]
    fn apply_live_fields_lite_maps_shared_fields_and_leaves_kernel_only() {
        let mut view = TreeLiveView::default();
        view.current_throughput
            .insert(3, DownUpOrder { down: 11, up: 22 });
        view.rtts.insert(3, vec![5.0, 6.0]);
        view.current_retransmits.insert(3, (9, 10));
        view.current_tcp_retransmit_packets.insert(3, (101, 102));
        let mut node = lite_node();
        // F3-B A1: no `rtts` clobber.
        node.rtts = vec![9.0];
        apply_live_fields_lite(&view, 3, &mut node);
        assert_eq!(node.current_throughput, (11, 22));
        assert_eq!(
            node.rtts,
            vec![9.0],
            "the E2 overlay must not replace rtts (A1)"
        );
        assert_eq!(node.current_retransmits, (9, 10));
        assert_eq!(node.current_tcp_retransmit_packets, (101, 102));
        assert_eq!(node.current_tcp_packets, (3, 4), "no bridge source");
        assert_eq!(node.qoo, (None, None), "no bridge source");
    }

    /// Cluster 5 (§2.5): the lite overlay is identity when the actor is
    /// inactive (legacy kernel path unchanged).
    #[test]
    fn overlay_lite_is_identity_when_inactive_or_never_built() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let mut node = lite_node();
        node.current_throughput = (11, 22);
        crate::bridge_analytics::overlay_live_fields_lite(1, &mut node);
        assert_eq!(node.current_throughput, (11, 22));
    }

    #[test]
    fn stale_propagates_only_after_a_view_exists() {
        // The view is process-global; serialize against the publisher tests
        // (poll_and_store_with) AND reset it, so the never-built precondition
        // holds regardless of test order.
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        TREE_LIVE_VIEW.store(Arc::new(None));
        // Never-built view: mark-stale is a no-op (stays None — the
        // never-loaded degrade, not fabricated data).
        mark_tree_live_view_stale();
        assert!(TREE_LIVE_VIEW.load_full().is_none());

        publish_tree_live_view(
            &FxHashMap::default(),
            &FxHashMap::default(),
            &lqos_utils::DynamicOriginRows::default(),
            1,
            false,
            &FxHashMap::default(),
        );
        mark_tree_live_view_stale();
        let view = tree_live_view().expect("view exists after publish");
        assert!(view.stale, "last-good keeps serving, flagged stale");
    }

    #[test]
    fn by_ip_rates_fold_per_ip_from_deltas() {
        use std::net::IpAddr;
        let mut deltas = FxHashMap::default();
        let ip_a: IpAddr = "100.97.0.1".parse().expect("test invariant");
        let ip_b: IpAddr = "100.97.0.2".parse().expect("test invariant");
        deltas.insert(
            (1, ip_a),
            translate::HostDelta {
                bytes_per_second: DownUpOrder { down: 10, up: 20 },
                shaped_bytes_per_second: DownUpOrder { down: 9, up: 18 },
                enqueued_packets_per_second: DownUpOrder { down: 5, up: 7 },
                sent_packets_per_second: DownUpOrder { down: 4, up: 6 },
                udp_packets_per_second: DownUpOrder::zeroed(),
                icmp_packets_per_second: DownUpOrder::zeroed(),
                tcp_packets: 5,
                tcp_retransmits: 1,
            },
        );
        deltas.insert(
            (2, ip_a),
            translate::HostDelta {
                bytes_per_second: DownUpOrder { down: 1, up: 2 },
                shaped_bytes_per_second: DownUpOrder { down: 1, up: 2 },
                enqueued_packets_per_second: DownUpOrder { down: 3, up: 2 },
                sent_packets_per_second: DownUpOrder { down: 2, up: 1 },
                udp_packets_per_second: DownUpOrder::zeroed(),
                icmp_packets_per_second: DownUpOrder::zeroed(),
                tcp_packets: 3,
                tcp_retransmits: 0,
            },
        );
        deltas.insert(
            (3, ip_b),
            translate::HostDelta {
                bytes_per_second: DownUpOrder { down: 7, up: 8 },
                shaped_bytes_per_second: DownUpOrder { down: 6, up: 7 },
                enqueued_packets_per_second: DownUpOrder { down: 1, up: 1 },
                sent_packets_per_second: DownUpOrder { down: 1, up: 1 },
                udp_packets_per_second: DownUpOrder::zeroed(),
                icmp_packets_per_second: DownUpOrder::zeroed(),
                tcp_packets: 2,
                tcp_retransmits: 0,
            },
        );
        let by_ip = build_by_ip_rates(&deltas, &[], 0);
        let a = by_ip.get(&ip_a).expect("ip a present");
        assert_eq!(a.bytes_per_second.down, 11, "two hosts on one IP sum");
        assert_eq!(a.shaped_bytes_per_second.up, 20);
        assert_eq!(a.packets_per_second.down, 8, "enqueued pps fold per IP");
        assert_eq!(a.packets_per_second.up, 9);
        let b = by_ip.get(&ip_b).expect("ip b present");
        assert_eq!(b.shaped_bytes_per_second.down, 6);
        assert_eq!(b.packets_per_second.down, 1);
    }

    #[test]
    fn unmatched_warn_rate_limit_covers_incident_cadence_and_reset() {
        // The T2-closure nit: a standing circuit-id mismatch ticks every
        // 1s — the WARN must fire once per window, not once per tick,
        // reset when the mismatch clears, and never suppress on a lost
        // clock.
        let mut state = UnmatchedWarnState::default();

        // First sighting warns immediately...
        assert!(unmatched_warn_due(1_000, 3, &mut state));
        // ...then every tick inside the window is suppressed...
        assert!(!unmatched_warn_due(1_005, 3, &mut state));
        assert!(!unmatched_warn_due(1_030, 3, &mut state));
        // ...and the line returns once the window elapses.
        assert!(unmatched_warn_due(
            1_000 + UNMATCHED_WARN_MIN_INTERVAL_SECS,
            3,
            &mut state
        ));

        // The mismatch clears: state resets silently, no warning.
        assert!(!unmatched_warn_due(1_100, 0, &mut state));
        // A FRESH incident warns immediately again (not treated as
        // part of the old window).
        assert!(unmatched_warn_due(1_105, 2, &mut state));

        // Clock unavailable (now == 0): always due, records nothing —
        // today's every-tick behavior, and a recovered clock starts a
        // clean window instead of inheriting a bogus one.
        let mut clockless = UnmatchedWarnState::default();
        assert!(unmatched_warn_due(0, 4, &mut clockless));
        assert_eq!(clockless.last_warn_unix, None);
        assert!(unmatched_warn_due(0, 4, &mut clockless));
    }

    /// §lqos-74t.40 pin 4 END-TO-END: the synthetic `orphans` umbrella is a
    /// non-entity — a circuit attributed to it
    /// must NOT inflate the ROOT's RTT (the A1 `node.rtt_buffer` fold) NOR its
    /// retransmit rollup (the site `node_circuits` index). The umbrella ROW
    /// exclusion alone was partial: the ancestor chain still reached the root.
    #[test]
    fn root_excludes_the_orphan_umbrella() {
        use lqos_utils::rtt::RttBucket;

        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        const ORPHANS: &str = lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID;
        // Root(0) -> WestRedd(1) -> {orphans umbrella(2), real_site(3)}.
        lqos_network_devices::with_network_json_write(|net_json| {
            net_json.nodes.clear();
            net_json.nodes.push(store_node("Root", vec![], None));
            net_json
                .nodes
                .push(store_node("WestRedd", vec![0, 1], Some(0)));
            net_json
                .nodes
                .push(store_node(ORPHANS, vec![0, 1, 2], Some(1)));
            net_json
                .nodes
                .push(store_node("real_site", vec![0, 1, 3], Some(1)));
        });

        // Retransmit rollup: the umbrella circuit is dropped; the real circuit
        // still lands on the root's chain.
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c_orphan".to_string(), ORPHANS.to_string());
        parents.insert("c_real".to_string(), "real_site".to_string());
        let nodes = lqos_network_devices::with_network_json_read(|net_json| {
            net_json.get_nodes_when_ready().clone()
        });
        let node_circuits =
            node_circuits_by_index(&nodes, &parents, ["c_orphan", "c_real"].into_iter());
        assert_eq!(
            node_circuits.get(&0).map(Vec::as_slice),
            Some(["c_real"].as_slice()),
            "the ROOT excludes the orphan circuit from its retransmit rollup"
        );
        assert!(
            node_circuits.get(&2).is_none(),
            "the umbrella is a non-entity (no row, no members)"
        );
        assert_eq!(
            node_circuits.get(&3).map(Vec::as_slice),
            Some(["c_real"].as_slice()),
            "a real applied descendant keeps its own circuit"
        );

        // RTT fold: the orphan's 500 ms sample must not reach the root's
        // `rtt_buffer`; only the real site's samples do — and the two directions
        // are split (`§.40.2`), so the Upload pool reads its OWN samples.
        let snapshot = TrackerRttSnapshot {
            folds: vec![
                (vec![0, 1, 2], vec![500_000_000], Vec::new()),
                (
                    vec![0, 1, 3],
                    vec![10_000_000, 10_000_000],
                    vec![30_000_000, 30_000_000],
                ),
            ],
            median_ms_by_circuit: FxHashMap::default(),
        };
        apply_tree_rtt_accumulation(&snapshot);
        lqos_network_devices::with_network_json_read(|net_json| {
            let nodes = net_json.get_nodes_when_ready();
            let root = &nodes[0];
            assert_eq!(
                root.rtt_buffer
                    .sample_count(RttBucket::Current, FlowbeeEffectiveDirection::Download),
                2,
                "the ROOT's DOWNLOAD pool carries only the real circuit's two samples"
            );
            assert_eq!(
                root.rtt_buffer
                    .sample_count(RttBucket::Current, FlowbeeEffectiveDirection::Upload),
                2,
                "the ROOT's UPLOAD pool carries only the real circuit's two samples"
            );
            let p90 = root
                .rtt_buffer
                .percentile(RttBucket::Current, FlowbeeEffectiveDirection::Download, 90)
                .expect("the real samples are present");
            assert!(
                p90.as_millis() < 100.0,
                "the ROOT p90 excludes the orphan's 500 ms: {}",
                p90.as_millis()
            );
            let up_p90 = root
                .rtt_buffer
                .percentile(RttBucket::Current, FlowbeeEffectiveDirection::Upload, 90)
                .expect("the upload samples are present");
            assert!(
                up_p90.as_millis() > 20.0,
                "the Upload pool reads its OWN samples, not the merged download: {}",
                up_p90.as_millis()
            );
        });
    }

    /// §lqos-74t.40 pin 4 (REQUIRED): the effective-parent
    /// preference is NON-VACUOUS. On a **differing** input the effective parent
    /// wins; where the effective map has no entry the configured catalog parent
    /// is kept. (The live runtime catalog sets both fields equal by construction,
    /// which is why pin 4 is a no-op live and cannot be proven there.)
    #[test]
    fn circuit_parent_prefers_the_effective_parent_on_a_differing_input() {
        let devices = vec![
            ("c1".to_string(), "configured_parent".to_string()),
            ("c2".to_string(), "configured_parent".to_string()),
        ];
        let effective = |circuit_id: &str| match circuit_id {
            "c1" => Some("effective_parent".to_string()),
            _ => None,
        };
        let parents = circuit_parent_node_by_id_from(devices, effective);
        assert_eq!(
            parents.get("c1").map(String::as_str),
            Some("effective_parent"),
            "the EFFECTIVE parent wins over the configured catalog parent"
        );
        assert_eq!(
            parents.get("c2").map(String::as_str),
            Some("configured_parent"),
            "an absent effective parent falls back to the configured parent"
        );
    }

    /// W3: the circuit→parent join is built once per input publication and
    /// reused otherwise. Pins: a catalog-generation bump rebuilds, a
    /// dynamic-attribution change rebuilds, an effective-parent republication
    /// at the SAME catalog generation rebuilds (identity, not content), and an
    /// unchanged world returns the identical `Arc` without building.
    #[test]
    fn circuit_parent_cache_rebuilds_only_when_an_input_changes() {
        let parents_with = |name: &str| -> Arc<FxHashMap<String, RuntimeCircuitParent>> {
            let mut map = FxHashMap::default();
            map.insert(
                "c1".to_string(),
                RuntimeCircuitParent {
                    name: name.to_string(),
                    id: Some("site-1".to_string()),
                },
            );
            Arc::new(map)
        };
        let key = |generation: u64,
                   stamp: u64,
                   parents: &Arc<FxHashMap<String, RuntimeCircuitParent>>| {
            CircuitParentCacheKey {
                shaped_generation: generation,
                dynamic_attribution_stamp: stamp,
                effective_parents: Arc::clone(parents),
            }
        };
        let parents = parents_with("eff-a");
        let mut cache = CircuitParentCache::default();
        let mut builds = 0usize;

        let first = cache.get_or_build(key(7, 0, &parents), || {
            builds += 1;
            let mut map = FxHashMap::default();
            map.insert("c1".to_string(), "eff-a".to_string());
            map
        });
        assert_eq!(first.get("c1").map(String::as_str), Some("eff-a"));

        let reused = cache.get_or_build(key(7, 0, &parents), || {
            builds += 1;
            FxHashMap::default()
        });
        assert!(
            Arc::ptr_eq(&first, &reused),
            "an unchanged world reuses the built map"
        );
        assert_eq!(builds, 1, "no rebuild without an input change");

        let after_catalog_bump = cache.get_or_build(key(8, 0, &parents), || {
            builds += 1;
            let mut map = FxHashMap::default();
            map.insert("c1".to_string(), "eff-b".to_string());
            map
        });
        assert_eq!(
            after_catalog_bump.get("c1").map(String::as_str),
            Some("eff-b")
        );
        assert_eq!(builds, 2, "a catalog generation bump rebuilds");

        // REV-T2: the rebuild ADOPTS the key of the world it built, so the next
        // caller of the same key is a hit. Without this, a cache that stores the
        // superseded key (or none) still shows `builds == 2` above and only
        // degenerates on the following poll — which nothing observed.
        let reused_after_catalog_bump = cache.get_or_build(key(8, 0, &parents), || {
            builds += 1;
            FxHashMap::default()
        });
        assert!(
            Arc::ptr_eq(&after_catalog_bump, &reused_after_catalog_bump),
            "the post-bump world is reused, not rebuilt"
        );
        assert_eq!(builds, 2, "the post-bump key was stored by its own rebuild");

        let after_dynamic_change = cache.get_or_build(key(8, 11, &parents), || {
            builds += 1;
            FxHashMap::default()
        });
        assert_eq!(builds, 3, "a dynamic-attribution change rebuilds");
        assert!(after_dynamic_change.is_empty());

        let reused_after_dynamic_change = cache.get_or_build(key(8, 11, &parents), || {
            builds += 1;
            FxHashMap::default()
        });
        assert!(
            Arc::ptr_eq(&after_dynamic_change, &reused_after_dynamic_change),
            "the post-dynamic-change world is reused, not rebuilt"
        );
        assert_eq!(
            builds, 3,
            "the post-dynamic-change key was stored by its own rebuild"
        );

        let republished = parents_with("eff-a");
        cache.get_or_build(key(8, 11, &republished), || {
            builds += 1;
            FxHashMap::default()
        });
        assert_eq!(builds, 4, "an effective-parent republication rebuilds");
    }

    /// The dynamic-attribution stamp keys on attribution, not liveness: the
    /// per-poll bridge-activity republish only advances `last_seen_unix`, which
    /// must not invalidate the join, while a parent change must.
    ///
    /// REV-T4: the circuit id is asserted too, because the join keys on it. The
    /// stamp hashes exactly the join's read set over the dynamic rows
    /// (`circuit_id` + `parent_node`, see `dynamic_attribution_stamp`'s doc) —
    /// a field the join later learns to read must be added there.
    #[test]
    fn dynamic_attribution_stamp_ignores_liveness_and_tracks_attribution() {
        let circuit = |circuit_id: &str, parent: &str, last_seen: u64| {
            lqos_network_devices::DynamicCircuit {
                shaped: lqos_config::ShapedDevice {
                    circuit_id: circuit_id.to_string(),
                    parent_node: parent.to_string(),
                    ..Default::default()
                },
                last_seen_unix: last_seen,
            }
        };
        let base = dynamic_attribution_stamp(&[circuit("dyn-1", "site-a", 10)]);
        assert_eq!(
            base,
            dynamic_attribution_stamp(&[circuit("dyn-1", "site-a", 11)]),
            "a liveness advance is not an attribution change"
        );
        assert_ne!(
            base,
            dynamic_attribution_stamp(&[circuit("dyn-1", "site-b", 10)]),
            "a parent change is attribution"
        );
        assert_ne!(
            base,
            dynamic_attribution_stamp(&[circuit("dyn-2", "site-a", 10)]),
            "a circuit-id change is attribution"
        );
        assert_ne!(base, dynamic_attribution_stamp(&[]));
    }

    fn shaped_device(circuit_id: &str, parent_node: &str) -> lqos_config::ShapedDevice {
        lqos_config::ShapedDevice {
            circuit_id: circuit_id.to_string(),
            parent_node: parent_node.to_string(),
            ..Default::default()
        }
    }

    /// One test's own shaped-device world (plus an empty effective-parent map, so
    /// the catalog parent is what the join resolves). The circuit→parent cache is
    /// keyed on these process globals, so a test that drives the PRODUCTION entry
    /// point holds `super::tests::TEST_LOCK` AND the crate's runtime-config lock
    /// for the world's lifetime — the same convention as
    /// `shaped_devices_tracker` and `node_manager::local_api::circuit` snapshot
    /// helpers, which keeps other modules from mutating the same globals while
    /// this world is installed. The guards restore both snapshots on drop, so a
    /// failing assert cannot leak them into another test.
    struct CircuitParentTestWorld {
        _runtime_guard: std::sync::MutexGuard<'static, ()>,
        old_shaped: Arc<lqos_config::ConfigShapedDevices>,
        old_effective_parents: Arc<FxHashMap<String, RuntimeCircuitParent>>,
    }

    impl CircuitParentTestWorld {
        fn install(reason: &str, devices: Vec<lqos_config::ShapedDevice>) -> Self {
            let runtime_guard = crate::test_support::runtime_config_test_lock()
                .lock()
                .expect("runtime config test lock should not be poisoned");
            let old_effective_parents = crate::shaped_devices_tracker::EFFECTIVE_CIRCUIT_PARENTS
                .swap(Arc::new(FxHashMap::default()));
            Self {
                _runtime_guard: runtime_guard,
                old_shaped: Self::publish(reason, devices),
                old_effective_parents,
            }
        }

        /// Republishes the shaped catalog (bumping its generation) and returns
        /// the superseded snapshot.
        fn publish(
            reason: &str,
            devices: Vec<lqos_config::ShapedDevice>,
        ) -> Arc<lqos_config::ConfigShapedDevices> {
            let mut shaped = lqos_config::ConfigShapedDevices::default();
            shaped.replace_with_new_data(devices);
            lqos_network_devices::swap_shaped_devices_snapshot(reason, Arc::new(shaped))
        }

        fn replace(&self, reason: &str, devices: Vec<lqos_config::ShapedDevice>) {
            let _superseded = Self::publish(reason, devices);
        }
    }

    impl Drop for CircuitParentTestWorld {
        fn drop(&mut self) {
            lqos_network_devices::swap_shaped_devices_snapshot(
                "circuit-parent-cache-test-restore",
                Arc::clone(&self.old_shaped),
            );
            crate::shaped_devices_tracker::EFFECTIVE_CIRCUIT_PARENTS
                .store(Arc::clone(&self.old_effective_parents));
        }
    }

    /// W3 repair (REV-C1): the world owns the crate's runtime-config lock for its
    /// whole lifetime, so no other module can swap the shaped/effective-parent
    /// globals while these production-path tests are installed. A regression that
    /// drops the guard from the world fails here.
    #[test]
    fn a_circuit_parent_world_holds_the_runtime_config_lock_for_its_lifetime() {
        let lock = crate::test_support::runtime_config_test_lock();
        let _world = CircuitParentTestWorld::install("circuit-parent-lock-test", vec![]);
        assert!(
            lock.try_lock().is_err(),
            "the installed world owns the runtime config lock"
        );
    }

    /// W3 (REV-T1): the PRODUCTION entry point builds once per published world
    /// and shares that map across polls. The cache-mechanics test above drives
    /// the cache directly; this drives `circuit_parent_node_by_id()` through the
    /// real publishers, so a regression that bypasses the cache, keys off the
    /// wrong generator, or feeds the wrong parent snapshot fails HERE.
    #[test]
    fn circuit_parent_node_by_id_builds_once_per_world_and_rebuilds_on_a_catalog_bump() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let world = CircuitParentTestWorld::install(
            "circuit-parent-cache-test",
            vec![shaped_device("c1", "parent-a")],
        );

        // The key's field→source wiring: each of the three published snapshots,
        // reduced to its own invalidation signal.
        let shaped = lqos_network_devices::shaped_devices_catalog();
        let dynamic = lqos_network_devices::dynamic_circuits_snapshot();
        let parents = crate::shaped_devices_tracker::effective_circuit_parents_snapshot();
        let key = circuit_parent_cache_key(&shaped, &dynamic, Arc::clone(&parents));
        assert_eq!(
            key.shaped_generation,
            shaped.generation(),
            "the key's generation is the SHAPED catalog's, not another source's"
        );
        assert_eq!(
            key.dynamic_attribution_stamp,
            dynamic_attribution_stamp(&dynamic),
            "the key's stamp is the dynamic overlay's attribution"
        );
        assert!(
            Arc::ptr_eq(&key.effective_parents, &parents),
            "the key holds the published effective-parent snapshot"
        );

        let first = circuit_parent_node_by_id();
        assert_eq!(first.get("c1").map(String::as_str), Some("parent-a"));
        let second = circuit_parent_node_by_id();
        // Two polls of one world. `Arc::ptr_eq` here means ONE build: a second
        // build would allocate a distinct map, so sharing pins "built once".
        assert!(
            Arc::ptr_eq(&first, &second),
            "an unchanged world is built once and shared across polls"
        );

        // A catalog publication bumps the generation and moves the content.
        world.replace(
            "circuit-parent-cache-test-bump",
            vec![
                shaped_device("c1", "parent-b"),
                shaped_device("c2", "parent-b"),
            ],
        );
        let rebuilt = circuit_parent_node_by_id();
        assert!(
            !Arc::ptr_eq(&first, &rebuilt),
            "a catalog generation bump rebuilds the join"
        );
        assert_eq!(rebuilt.get("c1").map(String::as_str), Some("parent-b"));
        assert_eq!(rebuilt.get("c2").map(String::as_str), Some("parent-b"));

        // REV-T2 on the production path: the rebuild adopted the key of the world
        // it built, so the next poll is a hit again — a cache that rebuilds every
        // poll (keeping the superseded key) fails here.
        let reused = circuit_parent_node_by_id();
        assert!(
            Arc::ptr_eq(&rebuilt, &reused),
            "the post-bump world is reused, not rebuilt again"
        );
    }

    /// W3 (REV-T3): the input-source swap (`iter_all_devices()` → the shaped
    /// catalog chained with the dynamic overlay) is the semantic part of the
    /// diff, so it is pinned against the old semantic oracle and against the
    /// production entry point.
    #[test]
    fn circuit_parent_derivation_matches_the_combined_catalog_semantics() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");

        // (1) Pinned semantics, pure: static rows come FIRST, `or_insert` keeps
        // the first, and an empty id/parent is skipped.
        let static_rows = [
            shaped_device("dup", "static-parent"),
            shaped_device("dup", "shadowed-static-row"),
            shaped_device("shared", "static-shared"),
            shaped_device("", "empty-id"),
            shaped_device("empty-parent", ""),
        ];
        let dynamic_rows = [
            lqos_network_devices::DynamicCircuit {
                shaped: shaped_device("shared", "dynamic-shadowed"),
                last_seen_unix: 1,
            },
            lqos_network_devices::DynamicCircuit {
                shaped: shaped_device("dyn-only", "dynamic-parent"),
                last_seen_unix: 2,
            },
        ];
        let semantics = circuit_parent_node_by_id_from(
            static_rows
                .iter()
                .chain(dynamic_rows.iter().map(|circuit| &circuit.shaped))
                .map(|device| (device.circuit_id.clone(), device.parent_node.clone())),
            |_| None,
        );
        assert_eq!(
            semantics.get("dup").map(String::as_str),
            Some("static-parent"),
            "the first row for an id wins"
        );
        assert_eq!(
            semantics.get("shared").map(String::as_str),
            Some("static-shared"),
            "a static row precedes the dynamic overlay for the same id"
        );
        assert_eq!(
            semantics.get("dyn-only").map(String::as_str),
            Some("dynamic-parent")
        );
        assert!(
            !semantics.contains_key(""),
            "an empty circuit id is skipped"
        );
        assert!(
            !semantics.contains_key("empty-parent"),
            "an empty parent is skipped"
        );

        // (2) The production path over an installed world equals the OLD oracle
        // (`NetworkDevicesCatalog::iter_all_devices()`), which is the definition
        // the rewrite replaced.
        let _world = CircuitParentTestWorld::install(
            "circuit-parent-derivation-test",
            vec![
                shaped_device("c1", "ap-a"),
                shaped_device("c2", "ap-a"),
                shaped_device("c1", "ap-shadowed"),
            ],
        );
        let shaped = lqos_network_devices::shaped_devices_catalog();
        let dynamic = lqos_network_devices::dynamic_circuits_snapshot();
        let combined = lqos_network_devices::NetworkDevicesCatalog::from_snapshots(
            shaped,
            Arc::clone(&dynamic),
        );
        let oracle = circuit_parent_node_by_id_from(
            combined
                .iter_all_devices()
                .map(|device| (device.circuit_id.clone(), device.parent_node.clone())),
            |_| None,
        );
        assert_eq!(
            oracle.get("c1").map(String::as_str),
            Some("ap-a"),
            "the oracle keeps the first row, as the rewrite must"
        );
        assert_eq!(circuit_parent_node_by_id(), Arc::new(oracle));
    }

    /// §lqos-74t.8 A1: the bulk read maps slot → product circuit → `circuit_hash`,
    /// folds each direction's cumulative drops/marks, and counts CAKE leaves from
    /// `tins` presence. An unknown slot is skipped (never mis-attributed).
    #[test]
    fn queue_stats_bulk_maps_slots_and_counts_cake() {
        use analytics_ipc::{QdiscDirectionRow, QdiscTinRow};
        let mut by_circuit_id: FxHashMap<String, CircuitLiveRow> = FxHashMap::default();
        by_circuit_id.insert(
            "c1".to_string(),
            CircuitLiveRow {
                bridge_circuit_id: 7,
                ..Default::default()
            },
        );
        by_circuit_id.insert(
            "c2".to_string(),
            CircuitLiveRow {
                bridge_circuit_id: 9,
                ..Default::default()
            },
        );
        let snapshot = BridgeStatsSnapshot {
            by_circuit_id,
            ..Default::default()
        };
        let slot_to_circuit = slot_to_circuit_id(&snapshot);
        assert_eq!(slot_to_circuit.get(&7).map(String::as_str), Some("c1"));
        assert_eq!(slot_to_circuit.get(&9).map(String::as_str), Some("c2"));

        let cake = |drop_pkts: u64, marks: u64| QdiscDirectionRow {
            tins: vec![QdiscTinRow::default()],
            drop_pkts,
            aqm_marks: marks,
            refused_pkts: 0,
            refused_bytes: 0,
            ..Default::default()
        };
        let fifo = QdiscDirectionRow::default(); // no tins == not CAKE
        let rows = vec![
            QdiscDetailRow {
                slot_id: 7,
                download: cake(11, 2),
                upload: fifo.clone(),
                ..Default::default()
            },
            QdiscDetailRow {
                slot_id: 9,
                download: fifo.clone(),
                upload: fifo.clone(),
                ..Default::default()
            },
            QdiscDetailRow {
                slot_id: 999,
                download: cake(1, 1),
                upload: fifo.clone(),
                ..Default::default()
            },
        ];
        let (per_circuit, counts) = fold_queue_stats_rows(&rows, &slot_to_circuit);
        assert_eq!(per_circuit.len(), 2, "an unknown slot is skipped");
        let (_, drops, marks) = per_circuit
            .iter()
            .find(|(hash, _, _)| *hash == lqos_utils::hash_to_i64("c1"))
            .expect("c1 folded");
        assert_eq!(drops.down, 11);
        assert_eq!(marks.down, 2);
        assert_eq!(counts.cake, 1, "only c1's download direction is a CAKE leaf");
    }

    /// §lqos-74t.8 A1: slot 0 (`best_effort`) never has a leaf and is excluded.
    #[test]
    fn slot_map_excludes_the_best_effort_slot() {
        let mut by_circuit_id: FxHashMap<String, CircuitLiveRow> = FxHashMap::default();
        by_circuit_id.insert(
            "c0".to_string(),
            CircuitLiveRow {
                bridge_circuit_id: 0,
                ..Default::default()
            },
        );
        let snapshot = BridgeStatsSnapshot {
            by_circuit_id,
            ..Default::default()
        };
        assert!(slot_to_circuit_id(&snapshot).is_empty());
    }

    /// §lqos-74t.40 pin 4 (bounded item): `circuit_ancestors_for` drops an
    /// umbrella-attributed circuit entirely (no ancestor chain), so the
    /// QoO node rollup never folds it into the root.
    #[test]
    fn circuit_ancestors_drop_an_umbrella_attributed_circuit() {
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        const ORPHANS: &str = lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID;
        lqos_network_devices::with_network_json_write(|net_json| {
            net_json.nodes.clear();
            net_json.nodes.push(store_node("Root", vec![], None));
            net_json
                .nodes
                .push(store_node("WestRedd", vec![0, 1], Some(0)));
            net_json.nodes.push(store_node(ORPHANS, vec![0, 1, 2], Some(1)));
            net_json
                .nodes
                .push(store_node("real_site", vec![0, 1, 3], Some(1)));
        });
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c_orphan".to_string(), ORPHANS.to_string());
        parents.insert("c_real".to_string(), "real_site".to_string());
        assert!(
            circuit_ancestors_for("c_orphan", &parents).is_empty(),
            "an umbrella-attributed circuit has NO ancestor chain"
        );
        assert_eq!(
            circuit_ancestors_for("c_real", &parents),
            vec![
                "Root".to_string(),
                "WestRedd".to_string(),
                "real_site".to_string()
            ]
        );
    }

    /// §`lqos-74t.40.1` (bridge-driven, no tracker fixture): the tree/site RTT
    /// source is the BRIDGE per-circuit distribution. Only the bridge snapshot is
    /// populated; `snapshot_bridge_rtt` must fold the member samples into the
    /// node chain and hand the SAME pool to the QoO — gating out sub-1 Mb /
    /// single-sample circuits and the umbrella.
    #[test]
    fn bridge_rtt_source_folds_member_samples_and_gates() {
        use crate::bridge_analytics::circuit_heatmap::{
            CircuitHeatmapSnapshot, CircuitRttSamples, HeatmapMinute,
        };
        let _guard = super::tests::TEST_LOCK.lock().expect("test invariant");
        let _network = hold_network_json_lock();
        const ORPHANS: &str = lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID;
        lqos_network_devices::with_network_json_write(|net_json| {
            net_json.nodes.clear();
            net_json.nodes.push(store_node("Root", vec![], None));
            net_json
                .nodes
                .push(store_node("WestRedd", vec![0, 1], Some(0)));
            net_json.nodes.push(store_node(ORPHANS, vec![0, 1, 2], Some(1)));
        });
        let minute = |bytes: u64| HeatmapMinute {
            start_millis: 0,
            down_bytes: bytes,
            ..Default::default()
        };
        let samples = |down: Vec<u32>, up: Vec<u32>| CircuitRttSamples { down, up };
        let mut heap = CircuitHeatmapSnapshot::default();
        // Qualifying: >= 2 samples and >= 1 MB in the window.
        heap.rtt_samples_by_circuit
            .insert("c1".to_string(), samples(vec![10_000, 20_000], Vec::new()));
        heap.by_circuit.insert("c1".to_string(), vec![minute(2_000_000)]);
        // Low volume: gated out (sub-1 Mb long-poll reject).
        heap.rtt_samples_by_circuit
            .insert("c_low".to_string(), samples(vec![5_000, 5_000], Vec::new()));
        heap.by_circuit.insert("c_low".to_string(), vec![minute(10)]);
        // Single sample: gated out.
        heap.rtt_samples_by_circuit
            .insert("c_one".to_string(), samples(vec![7_000], Vec::new()));
        heap.by_circuit.insert("c_one".to_string(), vec![minute(2_000_000)]);
        // Umbrella-attributed: non-entity.
        heap.rtt_samples_by_circuit.insert(
            "c_orphan".to_string(),
            samples(vec![500_000, 500_000], Vec::new()),
        );
        heap.by_circuit
            .insert("c_orphan".to_string(), vec![minute(2_000_000)]);
        let mut parents: FxHashMap<String, String> = FxHashMap::default();
        parents.insert("c1".to_string(), "WestRedd".to_string());
        parents.insert("c_low".to_string(), "WestRedd".to_string());
        parents.insert("c_one".to_string(), "WestRedd".to_string());
        parents.insert("c_orphan".to_string(), ORPHANS.to_string());

        let snap = snapshot_bridge_rtt(&heap, &parents);
        assert_eq!(snap.folds.len(), 1, "only the qualifying circuit folds");
        assert_eq!(snap.folds[0].1.len(), 2, "download samples route to Download");
        assert!(
            snap.folds[0].2.is_empty(),
            "c1 has no upload samples (never merged into Download)"
        );
        assert_eq!(snap.median_ms_by_circuit.get("c1"), Some(&20.0));
    }
}

#[cfg(test)]
mod last_good_age_tests {
    use super::*;
    use lqos_utils::units::{DownUpOrder, TcpRetransmitSample};

    fn measured_row(age_nanos: u64) -> CircuitLiveRow {
        CircuitLiveRow {
            bytes_per_second: DownUpOrder::zeroed(),
            shaped_bytes_per_second: DownUpOrder::zeroed(),
            sent_packets_per_second: DownUpOrder::zeroed(),
            udp_packets_per_second: DownUpOrder::zeroed(),
            icmp_packets_per_second: DownUpOrder::zeroed(),
            rtt_current_p50_nanos: DownUpOrder::default(),
            rtt_histogram: Default::default(),
            tcp_retransmit_sample: DownUpOrder {
                down: TcpRetransmitSample::default(),
                up: TcpRetransmitSample::default(),
            },
            last_seen_nanos: age_nanos,
            bridge_circuit_id: 1,
            dns_current_p50_nanos: None,
            dns_histogram: Vec::new(),
            dns_resolvers: Vec::new(),
        }
    }

    fn age_of(joined: &FxHashMap<String, CircuitLiveRow>, id: &str) -> u64 {
        joined.get(id).expect("carried row").last_seen_nanos
    }

    /// The carried row's age must GROW with idleness. A frozen age made a circuit
    /// that stopped 20 s ago look freshly active for every window.
    #[test]
    fn a_carried_row_age_grows_with_idleness() {
        let mut joined: FxHashMap<String, CircuitLiveRow> = FxHashMap::default();
        // Remembered at t = 1_000 ms with an age of 2 s; carried at t = 21_000 ms.
        let remembered = FxHashMap::from_iter([(
            "addr1".to_string(),
            (measured_row(2_000_000_000), 1_000_u64),
        )]);

        let carried = carry_last_good_rows(&mut joined, &remembered, 21_000);

        assert!(carried.contains("addr1"));
        assert_eq!(
            age_of(&joined, "addr1"),
            22_000_000_000,
            "20 s of idleness must be added to the remembered 2 s age"
        );
    }

    /// The API's activity horizon and this module's retention are ONE fact.
    ///
    /// The API answers activity windows from these rows, so its
    /// `ACTIVITY_WINDOW_SECS` and this `LAST_GOOD_WINDOW_MS` must agree: a window
    /// wider than the retention cannot be answered, and a retention shorter than
    /// the advertised window would silently drop rows inside it. They live in
    /// different crates with no shared constant, so this tripwire is the link —
    /// moving either alone fails here, and the failure names both values.
    #[test]
    fn the_api_activity_horizon_matches_the_last_good_retention() {
        assert_eq!(
            LAST_GOOD_WINDOW_MS,
            lqos_api::services::ACTIVITY_WINDOW_SECS * 1_000,
            "the API's activity horizon and the daemon's retention disagree"
        );
    }

    /// A row is carried only inside the retention window, and a circuit this poll
    /// produced keeps its FRESH age (its row is never overwritten).
    #[test]
    fn carry_stops_at_the_retention_horizon_and_never_overwrites_a_fresh_row() {
        let remembered = FxHashMap::from_iter([
            ("stale".to_string(), (measured_row(1_000_000_000), 0_u64)),
            ("fresh".to_string(), (measured_row(9_000_000_000), 0_u64)),
        ]);

        let mut joined: FxHashMap<String, CircuitLiveRow> = FxHashMap::default();
        joined.insert("fresh".to_string(), measured_row(0));

        let carried = carry_last_good_rows(&mut joined, &remembered, LAST_GOOD_WINDOW_MS + 1);

        assert!(
            carried.is_empty(),
            "nothing may be carried past the retention horizon"
        );
        assert_eq!(
            age_of(&joined, "fresh"),
            0,
            "a fresh row must keep its own (fresh) age"
        );
        assert!(!joined.contains_key("stale"), "expired row must not return");

        // Inside the horizon the same stale row is carried.
        let mut joined: FxHashMap<String, CircuitLiveRow> = FxHashMap::default();
        let carried = carry_last_good_rows(&mut joined, &remembered, LAST_GOOD_WINDOW_MS);
        assert!(carried.contains("stale"));
    }
}

#[cfg(test)]
mod w1_do_not_track_tests {
    use super::build_do_not_track_table;
    use std::net::IpAddr;

    fn ips(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    /// §`lqos-74t.31.1` W1 oracle: a configured do-not-track CIDR MATCHES the IPs
    /// inside it and NOT the ones outside (the flow/RTT suppression predicate).
    #[test]
    fn a_do_not_track_cidr_matches_inside_and_not_outside() {
        let table = build_do_not_track_table(&ips(&["203.0.113.0/24", "2001:db8::/32"]))
            .expect("a parsed set builds a table");
        let inside_v4: IpAddr = "203.0.113.7".parse().unwrap();
        let outside_v4: IpAddr = "198.51.100.7".parse().unwrap();
        let inside_v6: IpAddr = "2001:db8::1".parse().unwrap();
        assert!(table.longest_match(inside_v4).is_some(), "inside V4 is blocked");
        assert!(table.longest_match(inside_v6).is_some(), "inside V6 is blocked");
        assert!(
            table.longest_match(outside_v4).is_none(),
            "outside the CIDR is unaffected"
        );
    }

    #[test]
    fn an_empty_or_unparseable_do_not_track_set_is_none() {
        assert!(build_do_not_track_table(&[]).is_none());
        assert!(
            build_do_not_track_table(&ips(&["not-a-cidr", "10.0.0.0"])).is_none(),
            "no parseable entry ⇒ track everything"
        );
    }

    #[test]
    fn a_single_host_cidr_matches_only_that_host() {
        let table = build_do_not_track_table(&ips(&["192.0.2.10/32"])).unwrap();
        let inside: IpAddr = "192.0.2.10".parse().unwrap();
        let outside: IpAddr = "192.0.2.11".parse().unwrap();
        assert!(table.longest_match(inside).is_some());
        assert!(table.longest_match(outside).is_none());
    }

    /// §`lqos-74t.31.1`: the poll filter drops a do-not-track IP from EVERY host
    /// and flow vector — including the `.49.1` best-effort/unmapped class (the
    /// unknown-IPs page source) — and leaves a non-matching IP in place.
    #[test]
    fn the_poll_filter_drops_do_not_track_hosts_and_flows() {
        use analytics_ipc::{AnalyticsSnapshot, FlowId, FlowRow, HostId, HostRow};
        let blocked: IpAddr = "203.0.113.7".parse().unwrap();
        let kept: IpAddr = "198.51.100.7".parse().unwrap();
        let host = |ip: IpAddr| HostRow {
            id: HostId {
                subscriber_ip: ip,
                ..Default::default()
            },
            ..Default::default()
        };
        let flow = |ip: IpAddr| FlowRow {
            id: FlowId {
                subscriber_ip: ip,
                remote_ip: kept,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut snap = AnalyticsSnapshot {
            hosts: vec![host(blocked), host(kept)],
            active_flows: vec![flow(blocked), flow(kept)],
            recent_flows: vec![flow(blocked), flow(kept)],
            best_effort_hosts: vec![host(blocked), host(kept)],
            ..Default::default()
        };
        let table = super::build_do_not_track_table(&ips(&["203.0.113.0/24"])).unwrap();
        super::apply_do_not_track_filter(&mut snap, &table);
        assert_eq!(snap.hosts.len(), 1);
        assert_eq!(snap.hosts[0].id.subscriber_ip, kept);
        assert_eq!(snap.active_flows.len(), 1);
        assert_eq!(snap.recent_flows.len(), 1);
        assert_eq!(
            snap.best_effort_hosts.len(),
            1,
            "the unknown-IPs (best-effort) source is filtered too"
        );
        assert_eq!(snap.best_effort_hosts[0].id.subscriber_ip, kept);
    }
}

#[cfg(test)]
mod raw_queue_tests {
    use super::*;
    use analytics_ipc::{
        QdiscDetailRow, QdiscDiffservMode, QdiscDirectionRow, QdiscTinRow, QueueStatsReply,
    };

    /// The snapshot is process-global; serialize the tests that seed it.
    static RAW_QUEUE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        RAW_QUEUE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn row(sent: u64, tins: bool) -> QdiscDetailRow {
        QdiscDetailRow {
            slot_id: 7,
            download: QdiscDirectionRow {
                tins: if tins {
                    vec![QdiscTinRow {
                        sent_bytes: sent,
                        backlog_bytes: 11,
                        sojourn_p99_ns: 22,
                        ..Default::default()
                    }]
                } else {
                    Vec::new()
                },
                memory_used: 33,
                queue_depth_pkts: 4,
                drop_pkts: 5,
                drop_pkts_queue_full: 1,
                aqm_marks: 6,
                ..Default::default()
            },
            upload: QdiscDirectionRow::default(),
            rtt_histogram: Default::default(),
            acm: None,
        }
    }

    fn reply(sampled_at: Option<u64>, seq: u64, sent: u64, tins: bool) -> QueueStatsReply {
        QueueStatsReply {
            rows: vec![row(sent, tins)],
            sampled_at_unix_ms: sampled_at,
            elapsed_ms: Some(200),
            cadence_ms: 200,
            sample_epoch_unix_ms: 1,
            sample_seq: seq,
            actor_gap: false,
            counter_reset: false,
        }
    }

    fn seed(circuit_id: &str, reply: &QueueStatsReply) {
        let entry = raw_queue_entry(&reply.rows[0], reply, Instant::now());
        let mut entries = FxHashMap::default();
        entries.insert(circuit_id.to_string(), entry);
        QUEUE_SNAPSHOT.store(Arc::new(QueueSnapshot { entries }));
    }

    #[test]
    fn acm_row_maps_into_the_bus_sample() {
        use analytics_ipc::{AcmCircuitRow, AcmClassification, AcmDirectionRow};
        let mut r = row(1_000, true);
        r.acm = Some(Box::new(AcmCircuitRow {
            class: AcmClassification::Local,
            confidence: 70,
            download: AcmDirectionRow {
                class: AcmClassification::AppLimited,
                samples: 24,
                base_rtt_us: 17,
                p50_rtt_us: 58,
                ..Default::default()
            },
            upload: AcmDirectionRow {
                class: AcmClassification::Shared,
                ..Default::default()
            },
            virtual_lane: None,
            virtual_lane_upload: None,
        }));
        let mapped = acm_sample(&r).expect("acm row");
        assert_eq!(mapped.class, lqos_bus::AcmClass::Local);
        assert_eq!(mapped.confidence, 70);
        assert_eq!(mapped.download.class, lqos_bus::AcmClass::AppLimited);
        assert_eq!(mapped.upload.class, lqos_bus::AcmClass::Shared);
        assert_eq!(mapped.download.samples, 24);
        assert_eq!(mapped.download.base_rtt_us, 17);
        assert_eq!(mapped.download.p50_rtt_us, 58);

        // Detector off / no bridge row is None, never a fabricated default.
        r.acm = None;
        assert!(acm_sample(&r).is_none());
    }

    #[test]
    fn snapshot_is_always_on_and_zero_socket_on_hit_and_miss() {
        let _mode = with_bridge_mode(true);
        let _guard = test_lock();
        let before = analytics_ipc::queue_stats_socket_calls();
        assert!(raw_queue_snapshot("cold-circuit").is_none());
        assert_eq!(
            analytics_ipc::queue_stats_socket_calls(),
            before,
            "a miss must not call the analytics socket"
        );
        let now = unix_now_ms();
        let r = reply(Some(now.saturating_sub(100)), 42, 4_242, true);
        seed("c1", &r);
        let transit = raw_queue_snapshot("c1").expect("snapshot hit");
        assert_eq!(
            analytics_ipc::queue_stats_socket_calls(),
            before,
            "a hit must not call the analytics socket"
        );
        let snapshot = transit.snapshot.expect("snapshot");
        assert_eq!(snapshot.sample_seq, 42, "row+metadata from the same reply");
        assert_eq!(snapshot.download.sent_bytes, Some(4_242));
        assert!(snapshot.download.counters_available);
        assert!(snapshot.download.tins_available);
        assert_eq!(snapshot.download.kind, "cake");
        assert!(transit.history.is_empty());
        assert_eq!(transit.history_len, 0);
        assert_eq!(transit.history_head, 0);
        assert!(transit.watch_expires_at_unix_ms.is_none());
        assert!(!snapshot.stale);
        assert!(!snapshot.clock_step);
    }

    #[test]
    fn modern_wire_maps_tin_identity_and_per_tin_counters() {
        let _mode = with_bridge_mode(true);
        let _guard = test_lock();
        let mut r = row(1_000, true);
        r.download.diffserv_mode = QdiscDiffservMode::Diffserv4;
        r.download.tin_count = 4;
        r.download.sojourn_window_ms = 1_000;
        r.download.tins = vec![
            QdiscTinRow {
                sent_bytes: 1_000,
                backlog_bytes: 10,
                sojourn_p99_ns: 268_435_455,
                tin: 0,
                drop_pkts: 3,
                aqm_marks: 2,
                sojourn_samples: 9,
            },
            QdiscTinRow {
                sent_bytes: 0,
                backlog_bytes: 0,
                sojourn_p99_ns: 268_435_455,
                tin: 1,
                drop_pkts: 0,
                aqm_marks: 0,
                sojourn_samples: 0,
            },
        ];
        let reply = QueueStatsReply {
            rows: vec![r],
            sampled_at_unix_ms: Some(unix_now_ms()),
            elapsed_ms: Some(200),
            cadence_ms: 200,
            sample_epoch_unix_ms: 1,
            sample_seq: 2,
            actor_gap: false,
            counter_reset: false,
        };
        seed("modern", &reply);
        let transit = raw_queue_snapshot("modern").expect("modern hit");
        assert!(!transit.per_direction, "modern wire has per-tin drops/marks");
        let snap = transit.snapshot.unwrap();
        assert_eq!(snap.download.diffserv_mode, lqos_bus::QueueDiffservMode::Diffserv4);
        assert_eq!(snap.download.tin_count, 4);
        assert_eq!(snap.download.sojourn_window_ms, 1_000);
        assert!(snap.download.per_tin_counters);
        assert_eq!(snap.download.tins[0].tin, 0);
        assert_eq!(snap.download.tins[0].drop_pkts, Some(3));
        assert_eq!(snap.download.tins[0].aqm_marks, Some(2));
        assert_eq!(snap.download.tins[0].sojourn_samples, Some(9));
        assert_eq!(snap.download.tins[0].sojourn_p99_ns, 201_326_592);
        assert_eq!(snap.download.tins[1].tin, 1);
        assert_eq!(snap.download.tins[1].sojourn_samples, Some(0));
    }

    #[test]
    fn legacy_wire_keeps_positional_tins_and_no_per_tin_counters() {
        let _mode = with_bridge_mode(true);
        let _guard = test_lock();
        let r = reply(Some(unix_now_ms()), 7, 10, true);
        seed("legacy", &r);
        let transit = raw_queue_snapshot("legacy").expect("legacy hit");
        assert!(transit.per_direction);
        let snap = transit.snapshot.unwrap();
        assert_eq!(snap.download.tins[0].tin, 0);
        assert_eq!(snap.download.tins[0].sojourn_samples, None);
        assert_eq!(snap.download.tins[0].drop_pkts, None);
        assert_eq!(snap.download.tins[0].aqm_marks, None);
        assert_eq!(snap.download.tins[0].sojourn_p99_ns, 22);
    }

    #[test]
    fn non_cake_counters_are_none_not_zero() {
        let _mode = with_bridge_mode(true);
        let _guard = test_lock();
        let r = reply(Some(unix_now_ms().saturating_sub(10)), 7, 0, false);
        seed("fifo", &r);
        let snapshot = raw_queue_snapshot("fifo").unwrap().snapshot.unwrap();
        let down = &snapshot.download;
        assert_eq!(down.kind, "none");
        assert!(!down.tins_available);
        assert!(!down.counters_available);
        assert_eq!(down.sent_bytes, None);
        assert_eq!(
            down.drop_pkts, None,
            "non-CAKE drops are not exposed as valid"
        );
        assert_eq!(down.aqm_marks, None);
        assert_eq!(snapshot.upload.sent_bytes, None);
        // Gauges stay point-in-time.
        assert_eq!(down.memory_used, 33);
    }

    #[test]
    fn backward_clock_step_is_explicit_not_zero_age() {
        let _mode = with_bridge_mode(true);
        let _guard = test_lock();
        let r = reply(Some(unix_now_ms().saturating_add(60_000)), 9, 10, true);
        seed("future", &r);
        let snapshot = raw_queue_snapshot("future").unwrap().snapshot.unwrap();
        assert!(snapshot.clock_step);
        assert_eq!(snapshot.sample_age_ms, None);
        assert!(snapshot.invalid_window);
        assert!(snapshot.stale);
    }

    #[test]
    fn a_reply_without_sample_time_is_unavailable() {
        let _mode = with_bridge_mode(true);
        let _guard = test_lock();
        let r = reply(None, 1, 10, true);
        seed("old-bridge", &r);
        assert!(
            raw_queue_snapshot("old-bridge").is_none(),
            "an old bridge with no provenance is explicit unavailable"
        );
    }

    #[test]
    fn old_payload_decodes_with_snapshot_none() {
        let old = r#"{"history":[],"history_head":0,
            "current_download":{"memory_used":1},
            "current_upload":{"memory_used":2},
            "kind_down":"cake","kind_up":"cake","per_direction":true}"#;
        let transit: QueueStoreTransit =
            serde_json::from_str(&old.replace('\n', "")).expect("old payload decodes");
        assert!(transit.snapshot.is_none());
        assert_eq!(transit.history_len, 0);
        assert!(transit.watch_expires_at_unix_ms.is_none());
    }

    #[test]
    fn acm_override_resolution_fails_closed_when_load_failed() {
        let mut joined = FxHashMap::default();
        let mut row1 = CircuitLiveRow::default();
        row1.bridge_circuit_id = 42;
        let mut row2 = CircuitLiveRow::default();
        row2.bridge_circuit_id = 99;
        let row0 = CircuitLiveRow::default(); // slot 0 ignored
        joined.insert("c-1".to_string(), row1);
        joined.insert("c-2".to_string(), row2);
        joined.insert("c-unmapped".to_string(), row0);

        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert("c-1".to_string(), true);

        // Normal mode: resolves explicit overrides only.
        let ok_entries = resolve_acm_override_entries_with_state(&joined, &overrides, false);
        assert_eq!(
            ok_entries,
            vec![analytics_ipc::AcmCircuitOverrideEntry {
                slot_id: 42,
                enabled: true,
            }]
        );

        // Fail-closed mode: explicitly excludes every mapped bridge circuit.
        let fail_entries = resolve_acm_override_entries_with_state(&joined, &overrides, true);
        assert_eq!(
            fail_entries,
            vec![
                analytics_ipc::AcmCircuitOverrideEntry {
                    slot_id: 42,
                    enabled: false,
                },
                analytics_ipc::AcmCircuitOverrideEntry {
                    slot_id: 99,
                    enabled: false,
                },
            ]
        );
    }
}
