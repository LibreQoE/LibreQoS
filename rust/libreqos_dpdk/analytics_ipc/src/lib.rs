//! Same-tree, unversioned analytics snapshot contract and local transport.

mod ipc;
#[cfg(feature = "tui")]
pub mod tui;

pub use ipc::{
    DEFAULT_MAX_ROWS, DrainCompletionsRequest, DrainCompletionsRequester, DrainRequest,
    DrainRequester, HealthRequest, HealthRequester, IpcError, MAX_ACM_OVERRIDES_REQUEST_BYTES,
    MAX_QUEUE_STATS_REQUEST_BYTES, MAX_WATCH_REQUEST_BYTES, QUEUE_STATS_SOCKET_CALLS,
    QueueStatsRequest, QueueStatsRequester, RequestKind, SnapshotRequest, SnapshotRequester,
    SnapshotService, StateReply, StateReport, StateReportDiag, StateRequest, StateRequester,
    StateUnavailableReason, WatchRequest, WatchRequester, WorkerAffinity, WorkerAffinityReport,
    WorkerCounterSupport, WorkerCounters, connect_acm_overrides,
    connect_acm_overrides_with_default, connect_drain,
    connect_drain_completions, connect_health, connect_queue_stats, connect_snapshot, connect_state,
    connect_watch, drain_channel, drain_completions_channel, health_channel, queue_stats_channel,
    queue_stats_socket_calls,
    service_uid_gid, snapshot_channel, state_channel, state_report_diag, watch_channel,
};

use serde::{Deserialize, Serialize};
use std::net::IpAddr;

pub const LATENCY_BUCKETS: usize = 50;

/// Heimdall re-derivation (heimdall_bridge_rederivation.md §1.1): the
/// watch table is 64 direct-mapped slots, so a watch set carries at most
/// 64 leaf ids. Slot 0 (`CircuitId::best_effort()`) is reserved and never
/// settable.
pub const MAX_WATCH_ENTRIES: usize = 64;

/// §1.2: the captured frame prefix length (the kernel's PACKET_OCTET_SIZE).
pub const CAPTURE_PREFIX_BYTES: usize = 128;

/// §1.2: the captured frame prefix is the INNER Ethernet frame post-decap
/// (the shaper's view; link_type 1 stays honest). Fixed-size in memory;
/// serialized as a CBOR byte string (serde's array impls stop at 32).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CapturePrefix(pub [u8; CAPTURE_PREFIX_BYTES]);

impl serde::Serialize for CapturePrefix {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for CapturePrefix {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PrefixVisitor;
        impl<'de> serde::de::Visitor<'de> for PrefixVisitor {
            type Value = CapturePrefix;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(formatter, "a {CAPTURE_PREFIX_BYTES}-byte prefix")
            }
            fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
                if value.len() != CAPTURE_PREFIX_BYTES {
                    return Err(E::invalid_length(value.len(), &self));
                }
                let mut out = [0_u8; CAPTURE_PREFIX_BYTES];
                out.copy_from_slice(value);
                Ok(CapturePrefix(out))
            }
        }
        deserializer.deserialize_bytes(PrefixVisitor)
    }
}

/// The direction a captured packet was classified on (the bridge sees both
/// RX ports; the kernel XDP hook saw one physical direction).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureDirection {
    /// Traffic toward the subscriber.
    Download,
    /// Traffic from the subscriber.
    Upload,
}

/// One captured packet — the HeimdallEvent shape (§1.2) plus the bridge's
/// leaf key, direction, and boot-relative timestamp. The kernel's
/// `packet_data` prefix is the inner frame's first [`CAPTURE_PREFIX_BYTES`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRecord {
    /// Bridge boot-relative nanoseconds (TSC → ns; §1.6).
    pub timestamp_ns: u64,
    /// The watched leaf slot id this packet classified to.
    pub circuit_id: u64,
    /// Source IP address.
    pub src: IpAddr,
    /// Destination IP address.
    pub dst: IpAddr,
    /// Source port, or ICMP type.
    pub src_port: u16,
    /// Destination port.
    pub dst_port: u16,
    /// IP protocol number.
    pub ip_protocol: u8,
    /// IP header TOS value.
    pub tos: u8,
    /// Total packet size in bytes.
    pub size: u32,
    /// TCP flags.
    pub tcp_flags: u8,
    /// TCP window size.
    pub tcp_window: u16,
    /// TCP TSval (best-effort; options walk on capture hits only).
    pub tcp_tsval: u32,
    /// TCP TSecr (best-effort).
    pub tcp_tsecr: u32,
    /// Classification direction.
    pub direction: CaptureDirection,
    /// The inner Ethernet frame prefix (first [`CAPTURE_PREFIX_BYTES`]).
    pub prefix: CapturePrefix,
}

/// One drain reply: the records available since the last drain plus the
/// cumulative ring drop count (drop-on-full, never backpressure; §1.2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureBatch {
    /// Captured records, oldest first.
    pub records: Vec<CaptureRecord>,
    /// Cumulative records dropped because a capture ring was full.
    pub dropped: u64,
}

/// The compact flow-completion summary the bridge's completion ring keeps
/// (the ~144 B record). ADDITIVE (the flow-completion feed): consumers that
/// predate it never receive one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionEvent {
    /// Monotonic per-epoch sequence (the once-only authority).
    pub seq: u64,
    /// The completed flow's identity.
    pub flow: FlowId,
    /// Boot-relative milliseconds (the `FlowRow` convention).
    pub first_seen_millis: u64,
    pub last_seen_millis: u64,
    /// ACTUAL (delivered) cumulative counters at completion.
    pub actual_bytes_down: u64,
    pub actual_bytes_up: u64,
    pub actual_packets_down: u64,
    pub actual_packets_up: u64,
    /// Per-direction TCP retransmit counts.
    pub tcp_retransmits_down: u64,
    pub tcp_retransmits_up: u64,
    /// Per-direction RTT medians (microseconds); `0` = absent (the `FlowRow`
    /// convention the exporter's `median_us` uses).
    pub rtt_median_down_us: u32,
    pub rtt_median_up_us: u32,
    /// The terminal state: 0 = Fin, 1 = Reset, 2 = Idle (the completion
    /// predicate the ring emits on).
    pub terminal_state: u8,
}

/// One drained batch of [`CompletionEvent`]s — the bridge ring's reply.
/// ADDITIVE (the flow-completion feed).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionBatch {
    /// The bridge's ring epoch; a bridge restart resets it (the consumer
    /// re-bases its `(epoch, seq)` cursor).
    pub epoch: u64,
    /// The events, oldest first.
    pub events: Vec<CompletionEvent>,
    /// The sequence the consumer should pass as `after_seq` next.
    pub next_seq: u64,
    /// The oldest sequence still resident in the ring (a gap = loss).
    pub oldest_seq: u64,
    /// Cumulative events dropped/overwritten in this epoch.
    pub dropped: u64,
}

/// Acknowledges a [`RequestKind::SetWatchList`] request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchAck {
    /// Number of watch entries accepted into the region image.
    pub accepted: u32,
    /// Number of entries rejected (slot 0 or over [`MAX_WATCH_ENTRIES`]).
    pub rejected: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectionalCounters {
    pub download_bytes: u64,
    pub upload_bytes: u64,
}

/// K2 slice 2 (k2_delete_bias_sweep_derivation.md §7): per-direction
/// CUMULATIVE packet counters. lqtop differences these into its directional
/// pps columns; the byte counters stay [`DirectionalCounters`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectionalPackets {
    pub download_packets: u64,
    pub upload_packets: u64,
}

/// Issue #339 U4: one direction's operator block-list traffic, cumulative.
/// In ENFORCE mode the pair is the queue's own drop accounting for
/// `DropReason::Blocked`; in OBSERVE mode only `packets` is meaningful and the
/// bytes stay zero because nothing was dropped to measure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockListCounters {
    pub packets: u64,
    pub bytes: u64,
}

/// Issue #339 U4: the operator block list's traffic view for the Bridge page.
///
/// `mode` is the bridge's install-frozen posture as a plain token —
/// `"enforce"` (a matched inbound prefix is DROPPED) or `"observe"` (it is
/// counted and forwarded). A token, not an enum, follows `queue_mode`: a
/// posture this build does not know must not fail the whole report decode.
/// Empty `mode` = unknown (a bridge that predates this field; its counters
/// read zero).
///
/// The counters mean what `mode` says: in `"enforce"` they are the packets and
/// bytes the drop site refused per direction; in `"observe"` `download.packets`
/// is the classifier shadow's would-drop gauge (download only — the probe never
/// inspects an upload packet) and `download.bytes` is zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockListTraffic {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub download: BlockListCounters,
    #[serde(default)]
    pub upload: BlockListCounters,
}

/// K2 slice 2 §7: whole-bridge qdisc totals (summed once by the collector).
/// Carries the aggregate `totalCakeStats` dashlets under the per-request
/// 64-id QueueStats bound.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QdiscTotals {
    pub drop_pkts: u64,
    pub aqm_marks: u64,
    pub backlog_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostics {
    pub worker_push_drops: u64,
    pub flow_untracked_packets: u64,
    pub host_capacity_drops: u64,
    pub flow_capacity_drops: u64,
    /// §16(B) (`docs/bulk_swap_free_pending_accounting_card.md`): residual
    /// backlog freed at the bulk-swap point of no return, ACCOUNTED AS DROPS.
    /// `0` in steady state (the pre-commit drain flushes to empty).
    #[serde(default)]
    pub bulk_swap_dropped_packets: u64,
    #[serde(default)]
    pub bulk_swap_dropped_bytes: u64,
    /// 74t169: the POOL-AWARE LOCAL-LONGEST-FIRST head-drop accounting. The
    /// trigger is the burst-boundary live mempool avail read; these fields are
    /// the operator-visible aggregate (packets + FULL-cost mbuf-bytes + the
    /// last victim identity worker/leaf/tin). ADDITIVE (serde default).
    #[serde(default)]
    pub pool_drop_packets: u64,
    #[serde(default)]
    pub pool_drop_mbuf_bytes: u64,
    #[serde(default)]
    pub pool_drop_worker: u16,
    #[serde(default)]
    pub pool_drop_leaf: u64,
    #[serde(default)]
    pub pool_drop_tin: u8,
    /// Diagnostics-only: the drop mode bit is NEVER the trigger.
    #[serde(default)]
    pub pool_drop_mode: bool,
    /// 74t169: the PMD `rx_nombuf` liveness signal for the pool-drop's
    /// residual case (per-core-cache exhaustion with global avail > 0):
    /// cumulative across sampled ports + the last-sample delta. ADDITIVE.
    #[serde(default)]
    pub rx_nombuf: u64,
    #[serde(default)]
    pub rx_nombuf_delta: u64,
    /// 74t169 instrument §2.6: the robust ~1 s window (sum/max) of the
    /// ~200 ms interval deltas — the corroborating liveness signal.
    #[serde(default)]
    pub rx_nombuf_window_sum_1s: u64,
    #[serde(default)]
    pub rx_nombuf_window_max_1s: u64,
    /// 74t169 instrument §2.1-2.5: the pool-drop decomposition —
    /// triggers, victim-None, the 8-bucket drops-per-trigger histogram,
    /// the per-trigger min/max, and the queue-head scan iterations.
    #[serde(default)]
    pub pool_drop_triggers: u64,
    #[serde(default)]
    pub pool_drop_victim_none: u64,
    #[serde(default)]
    pub pool_drop_histogram: Vec<u64>,
    #[serde(default)]
    pub pool_drop_min_per_trigger: u64,
    #[serde(default)]
    pub pool_drop_max_per_trigger: u64,
    #[serde(default)]
    pub pool_drop_scan_iterations: u64,
    /// 74t169 instrument §2.4: handoff-ring occupancy at the collector
    /// cadence (aggregate used/free/capacity, max depth + identity,
    /// over-75%-full count). ADDITIVE.
    #[serde(default)]
    pub ring_count: u64,
    #[serde(default)]
    pub ring_used: u64,
    #[serde(default)]
    pub ring_free: u64,
    #[serde(default)]
    pub ring_capacity: u64,
    #[serde(default)]
    pub ring_max_depth: u64,
    #[serde(default)]
    pub ring_max_producer: u16,
    #[serde(default)]
    pub ring_max_owner: u16,
    #[serde(default)]
    pub ring_max_direction: u8,
    #[serde(default)]
    pub rings_over_75: u64,
    /// 74t169 conservation identity (instrument arm): the components the
    /// collector needs for `total = free + leaf_used + ring_used + fixed +
    /// UNTRACKED`; `untracked_mbufs` is the residual (the HOLDER).
    #[serde(default)]
    pub pool_total_mbufs: u64,
    #[serde(default)]
    pub pool_free_mbufs: u64,
    #[serde(default)]
    pub leaf_used_mbufs: u64,
    #[serde(default)]
    pub fixed_lines_mbufs: u64,
    #[serde(default)]
    pub untracked_mbufs: u64,
    /// 74t169 §5c.3: the bounded per-worker trigger/drop series (the
    /// "allocating worker pays" evidence). Indices are worker ids.
    #[serde(default)]
    pub pool_drop_triggers_per_worker: Vec<u64>,
    #[serde(default)]
    pub pool_drop_victim_none_per_worker: Vec<u64>,
    #[serde(default)]
    pub pool_drop_packets_per_worker: Vec<u64>,
    /// 74t169 §5c.2: the instantaneous handoff-inbound depth (the same ring
    /// walk, separated from the leaf backlog); staging is the classify-batch
    /// scratch sampled during the pass.
    #[serde(default)]
    pub handoff_inbound_instant: u64,
    #[serde(default)]
    pub staging_instant: u64,
    /// 74t169 §5c.1: the SAME-INSTANT leaf backlog (the per-worker
    /// circuits[].pending sum) vs the interval MEAN; the gap is diagnostic.
    #[serde(default)]
    pub leaf_used_instant: u64,
    #[serde(default)]
    pub leaf_used_mean: u64,
    #[serde(default)]
    pub mean_vs_instant_gap: i64,
    /// 74t169 §5c.4: the untracked attribution terms. rx_fill/caches/
    /// tx_inflight are 0 beyond their boot-pinned maxima (carried in fixed);
    /// move_abort_leak is derived by the arm at idle (0 in the online sample).
    #[serde(default)]
    pub rx_fill_beyond_estimate: u64,
    #[serde(default)]
    pub caches: u64,
    #[serde(default)]
    pub tx_inflight: u64,
    #[serde(default)]
    pub move_abort_leak: u64,
    /// 74t169 shadow-vs-fold card: the three EXISTING leaf-depth notions at
    /// the sample (shadow = the maintained pending_shadow, fold = the
    /// per-circuit count sum, scan = the CAUSE-aware per-circuit sum the
    /// victim scan uses) + their signed deltas. Measurement-only.
    #[serde(default)]
    pub leaf_shadow: u64,
    #[serde(default)]
    pub leaf_fold: u64,
    #[serde(default)]
    pub leaf_scan: u64,
    #[serde(default)]
    pub shadow_minus_fold: i64,
    #[serde(default)]
    pub fold_minus_scan: i64,
    #[serde(default)]
    pub shadow_minus_scan: i64,
    #[serde(default)]
    pub capture_mirror_clone: u64,
    /// 74t169 residual attribution: the ACTUAL per-lcore cache occupancy
    /// (the standing component; the `caches` term reads this, not 0), the
    /// fixed-line budget (the §5b caveat), and the POST-DRAIN IDLE instant
    /// (the decisive no-traffic standing residual).
    #[serde(default)]
    pub caches_actual: u64,
    #[serde(default)]
    pub fixed_lines_reserve_budget: u64,
    #[serde(default)]
    pub post_drain_idle: bool,
    #[serde(default)]
    pub post_drain_residual: u64,
    #[serde(default)]
    pub post_drain_caches: u64,
    /// 74t169 fix (b): the worker aggregate is last-active, not live at idle;
    /// when a worker's flush is stale the identity excludes it (and
    /// `untracked_live_mbufs` is the live-at-idle residual).
    #[serde(default)]
    pub worker_terms_stale: bool,
    #[serde(default)]
    pub untracked_live_mbufs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct HostId {
    pub circuit_id: u64,
    pub subscriber_ip: IpAddr,
}

impl Default for HostId {
    fn default() -> Self {
        Self {
            circuit_id: 0,
            subscriber_ip: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        }
    }
}

/// One DNS resolution latency sample, attributed to the first-hop resolver
/// (the DNS server) that answered it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsSample {
    /// Resolution latency in microseconds.
    pub latency_us: u32,
    pub resolver_ip: IpAddr,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct FlowId {
    pub circuit_id: u64,
    pub flow_hash: u64,
    pub subscriber_ip: IpAddr,
    pub remote_ip: IpAddr,
    pub subscriber_port: u16,
    pub remote_port: u16,
    pub protocol: u8,
}

impl Default for FlowId {
    fn default() -> Self {
        Self {
            circuit_id: 0,
            flow_hash: 0,
            subscriber_ip: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            remote_ip: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            subscriber_port: 0,
            remote_port: 0,
            protocol: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowState {
    #[default]
    Active,
    Fin,
    Reset,
    Idle,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostRow {
    pub id: HostId,
    pub actual: DirectionalCounters,
    pub shaped: DirectionalCounters,
    /// The merged RTT sample view (the union across directions; every
    /// pre-directional consumer reads this unchanged).
    pub rtt_samples_us: Vec<u32>,
    /// Per-sample DNS latencies, each tagged with its answering resolver.
    pub dns_samples_us: Vec<DnsSample>,
    pub tcp_sent_packets: u64,
    pub tcp_retransmits: u64,
    pub last_seen_millis: u64,
    /// K2 slice 2 §7: cumulative per-direction packet counters (the pps
    /// source; additive field — pre-slice-2 readers serde-default to zero).
    #[serde(default)]
    pub enqueued_packets: DirectionalPackets,
    /// K2 slice 2 §7: cumulative per-direction sent (dequeued) packets.
    #[serde(default)]
    pub sent_packets: DirectionalPackets,
    /// Per-direction RTT samples (the host's download/upload rings).
    #[serde(default)]
    pub rtt_samples_down_us: Vec<u32>,
    #[serde(default)]
    pub rtt_samples_up_us: Vec<u32>,
    /// Per-direction retransmit observation times (boot-relative nanoseconds;
    /// the bounded ring). The exporter converts to unix seconds and PADS the
    /// array to the counted `tcp_retransmits_down/up` (Insight reads only the
    /// array length). ADDITIVE (`serde(default)`).
    #[serde(default)]
    pub retransmit_times_down_ns: Vec<u64>,
    #[serde(default)]
    pub retransmit_times_up_ns: Vec<u64>,
    /// Per-direction TCP retransmits (the host accumulates per direction at
    /// the flow-landing and live-observation merge sites).
    #[serde(default)]
    pub tcp_retransmits_down: u64,
    #[serde(default)]
    pub tcp_retransmits_up: u64,
    /// Per-direction TCP sent packets (the retransmit-% denominator).
    #[serde(default)]
    pub tcp_sent_packets_down: u64,
    #[serde(default)]
    pub tcp_sent_packets_up: u64,
    /// Per-direction ALL-protocol sent packets (the packets columns;
    /// sourced from `FlowDirectionDelta.sent_pkts`).
    #[serde(default)]
    pub sent_pkts_down: u64,
    #[serde(default)]
    pub sent_pkts_up: u64,
    /// Per-direction UDP sent packets — the per-protocol SENT split's source,
    /// the same base as `sent_pkts_down/up` (post-shaper, cumulative). Mirrors
    /// the `tcp_sent_packets_*` precedent so the downstream `per_second`
    /// differencing is the same code path. ADDITIVE (`serde(default)`): a frame
    /// from a bridge that predates the split decodes to zero, never fabricated.
    #[serde(default)]
    pub udp_sent_packets_down: u64,
    #[serde(default)]
    pub udp_sent_packets_up: u64,
    /// Per-direction ICMP sent packets — the companion of
    /// `udp_sent_packets_down/up` on the same SENT base. ADDITIVE.
    #[serde(default)]
    pub icmp_sent_packets_down: u64,
    #[serde(default)]
    pub icmp_sent_packets_up: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FlowRow {
    pub id: FlowId,
    pub actual: DirectionalCounters,
    pub shaped: DirectionalCounters,
    /// The merged RTT sample view (the union across directions; every
    /// pre-directional consumer reads this unchanged).
    pub rtt_samples_us: Vec<u32>,
    pub tcp_sent_packets: u64,
    pub tcp_retransmits: u64,
    pub first_seen_millis: u64,
    pub last_seen_millis: u64,
    pub state: FlowState,
    /// Per-direction RTT samples.
    #[serde(default)]
    pub rtt_samples_down_us: Vec<u32>,
    #[serde(default)]
    pub rtt_samples_up_us: Vec<u32>,
    /// Per-direction retransmit observation times (boot-relative nanoseconds;
    /// the bounded ring). The LTS2 exporter converts to unix seconds and PADS
    /// the array to the counted `tcp_retransmits_down/up` — Insight computes
    /// the retransmit % from the array LENGTH. ADDITIVE (`serde(default)`).
    #[serde(default)]
    pub retransmit_times_down_ns: Vec<u64>,
    #[serde(default)]
    pub retransmit_times_up_ns: Vec<u64>,
    #[serde(default)]
    pub tcp_retransmits_down: u64,
    #[serde(default)]
    pub tcp_retransmits_up: u64,
    #[serde(default)]
    pub tcp_sent_packets_down: u64,
    #[serde(default)]
    pub tcp_sent_packets_up: u64,
    /// Per-direction ALL-protocol sent packets (the packets columns;
    /// sourced from `FlowDirectionDelta.sent_pkts`).
    #[serde(default)]
    pub sent_pkts_down: u64,
    #[serde(default)]
    pub sent_pkts_up: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsSnapshot {
    pub captured_at_millis: u64,
    pub actual: Option<DirectionalCounters>,
    pub shaped: Option<DirectionalCounters>,
    /// `.66.1` (Path-A wire; `docs/lqos_74t_66_1_path_a_wire_card.md`): the
    /// WHOLE-BOX **mapped** class byte totals per direction — summed at the
    /// SOURCE (per enqueue) BEFORE the capped host maps' `truncate`/limit, so
    /// they never under-count. "mapped" = a circuit was resolved for the
    /// subscriber IP. ADDITIVE (`serde(default)`): an older reader sees `None`.
    /// Cumulative (like [`Self::actual`]/[`Self::shaped`]); `.66.2` differences
    /// them to rates.
    #[serde(default)]
    pub mapped: Option<DirectionalCounters>,
    /// `.66.1`: the whole-box **unmapped** (`CircuitId::best_effort`) class byte
    /// totals per direction. ADDITIVE (`serde(default)`); see [`Self::mapped`].
    #[serde(default)]
    pub unmapped: Option<DirectionalCounters>,
    pub hosts: Vec<HostRow>,
    /// `.49.1`: the SEPARATE best-effort (unmapped, `circuit_id == 0`) host
    /// rows. ADDITIVE (`serde(default)`), so its own budget can never evict the
    /// shaped `hosts` rows under an unmapped flood.
    #[serde(default)]
    pub best_effort_hosts: Vec<HostRow>,
    pub active_flows: Vec<FlowRow>,
    /// `insight-g10`: the number of TRACKED active flows at capture — the count
    /// BEFORE the export row cap; the exported [`Self::active_flows`] vector may
    /// be shorter. ADDITIVE (`serde(default)`): an older bridge sends no field
    /// and a new reader decodes `0`; the emitter then falls back to its IP count
    /// rather than publishing a false zero.
    #[serde(default)]
    pub active_flow_count: u64,
    pub recent_flows: Vec<FlowRow>,
    pub diagnostics: Diagnostics,
    /// K2 slice 2 §7: whole-bridge qdisc totals (additive field).
    #[serde(default)]
    pub qdisc_totals: QdiscTotals,
    /// 74t171: per-worker forwarding utilization (the UI's worker occupancy
    /// view). ADDITIVE (`serde(default)`): an older reader ignores it; a new
    /// reader against an older bridge sees an empty list (never a fabricated
    /// zero row). `busy_ppm` excludes empty-RX idle polling — the signal
    /// autobalance already acts on (`lqos-74t.159` definition).
    #[serde(default)]
    pub workers: Vec<WorkerUtilRow>,
    /// ACM v2 (`lqos-74t.226`): global active virtual lanes & shared AP/OLT
    /// congestion signals. ADDITIVE (`serde(default)`): `None` when
    /// `LIBREQOS_DPDK_ACM_V2=0` or against an older bridge.
    #[serde(default)]
    pub acm_v2: Option<AcmV2GlobalSummary>,
}

/// 74t171: one worker's utilization row (the UI feed).
///
/// `busy_ppm + idle_ppm == 1_000_000`; `phase_cycles` is cumulative and in
/// the bridge's stable phase order: rx, dissect, select, charge, leaf, tx,
/// begin_cycle, drop_overdue, handoff, empty_rx.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerUtilRow {
    pub queue_id: u16,
    /// Busy-nanos / interval-nanos x 1e6 (poll-excluded), clamped to 1e6.
    /// LIFETIME CUMULATIVE: accumulates since process start, so autobalance
    /// makes it converge across workers — never use it as the live load.
    pub busy_ppm: u64,
    /// 74t171 FOLLOW-UP: the RECENT (~5 s rolling window) poll-excluded busy
    /// — the LIVE load signal. `None` on an old producer or before the first
    /// window sample; consumers prefer it and fall back to `busy_ppm`.
    #[serde(default)]
    pub busy_ppm_recent: Option<u64>,
    /// `1_000_000 - busy_ppm`.
    #[serde(default)]
    pub idle_ppm: u64,
    /// Cumulative average laps per second over the rollup interval.
    #[serde(default)]
    pub laps_per_s: u64,
    #[serde(default)]
    pub busy_laps: u64,
    /// Mean backlog packets over the rollup samples.
    #[serde(default)]
    pub backlog_mean: u64,
    #[serde(default)]
    pub cycles_per_busy_lap: u64,
    /// Cumulative per-phase TSC cycles (the stable order documented above).
    #[serde(default)]
    pub phase_cycles: Vec<u64>,
    /// Hot-core triage rank 1 (all additive, cumulative since start; the page
    /// derives rates from successive reads). Packets received / transmitted
    /// per direction `[download, upload]`.
    #[serde(default)]
    pub rx_pkts: [u64; 2],
    #[serde(default)]
    pub tx_pkts: [u64; 2],
    /// Handoff packets pushed to / consumed from other workers.
    #[serde(default)]
    pub handoff_enqueued_pkts: u64,
    #[serde(default)]
    pub handoff_dequeued_pkts: u64,
    /// Peak sampled backlog (packets).
    #[serde(default)]
    pub backlog_max: u64,
    /// HTB classes currently backlogged on this worker (its circuits whose
    /// last sampled HTB state had pending packets, both directions): the H2
    /// denominator. Not the DRR ring flag `htb_active` (always false post-pop).
    #[serde(default)]
    pub active_classes: u64,
    /// Packets per RX queue this worker polls (every queue id, none dropped).
    #[serde(default)]
    pub rx_queues: Vec<RxQueuePkts>,
}

/// One RX queue's cumulative packets on one worker (hot-core triage rank 2).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RxQueuePkts {
    pub queue_id: u32,
    pub download_pkts: u64,
    pub upload_pkts: u64,
}

impl AnalyticsSnapshot {
    pub fn sort_and_limit(&mut self, limit: usize) {
        self.hosts.sort_by(|a, b| {
            traffic(&b.actual)
                .cmp(&traffic(&a.actual))
                .then_with(|| a.id.cmp(&b.id))
        });
        self.active_flows.sort_by(flow_order);
        self.recent_flows.sort_by(flow_order);
        self.hosts.truncate(limit);
        // `.49.1`: the best-effort rows have their OWN budget so they can never
        // evict the shaped `hosts` above.
        self.best_effort_hosts.sort_by(|a, b| {
            traffic(&b.actual)
                .cmp(&traffic(&a.actual))
                .then_with(|| a.id.cmp(&b.id))
        });
        self.best_effort_hosts.truncate(limit);
        self.active_flows.truncate(limit);
        self.recent_flows.truncate(limit);
    }
}

fn flow_order(a: &FlowRow, b: &FlowRow) -> std::cmp::Ordering {
    traffic(&b.actual)
        .cmp(&traffic(&a.actual))
        .then_with(|| a.id.cmp(&b.id))
}

fn traffic(counters: &DirectionalCounters) -> u64 {
    counters
        .download_bytes
        .saturating_add(counters.upload_bytes)
}

/// Canonical latency bucket: 10 ms wide, with every value >=490 ms in bucket 49.
pub fn latency_bucket(latency_us: u32) -> usize {
    ((latency_us / 10_000) as usize).min(LATENCY_BUCKETS - 1)
}

pub fn latency_histogram(samples_us: &[u32]) -> [u32; LATENCY_BUCKETS] {
    let mut bins = [0; LATENCY_BUCKETS];
    for sample in samples_us {
        bins[latency_bucket(*sample)] += 1;
    }
    bins
}

/// K2 slice 2 §7: a `RequestKind::QueueStats` request carries at most this
/// many slot ids; the kind's own 1 KiB-class request-frame bound is enforced
/// post-decode.
pub const MAX_QUEUE_STATS_IDS: usize = 64;

/// K2 slice 2 §7: the per-tin block. `sent_bytes` is the tin's dequeued
/// (sent) bytes, `backlog_bytes` its instantaneous queue bytes, and
/// `sojourn_p99_ns` the tin's p99 queue sojourn (the ruling
/// replacing Linux `tc`'s `base_delay_us` — a measured sojourn, not a
/// pacing-derived baseline).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QdiscTinRow {
    pub sent_bytes: u64,
    pub backlog_bytes: u64,
    pub sojourn_p99_ns: u64,
    /// Stable CAKE tin id (0..=7). Additive; old bridges omit it (0) and the
    /// lqosd consumer falls back to `tin_count == 0` legacy positional rows.
    #[serde(default)]
    pub tin: u8,
    /// Cumulative queue-limit + AQM drops for this tin. Additive; absent on
    /// old bridges (0), gated by `QdiscDirectionRow::tin_count`.
    #[serde(default)]
    pub drop_pkts: u64,
    /// Cumulative AQM/ECN marks for this tin. Additive.
    #[serde(default)]
    pub aqm_marks: u64,
    /// Sojourn samples in the current collector window. Additive; an old
    /// bridge omits it (0) and has no window provenance.
    #[serde(default)]
    pub sojourn_samples: u64,
}

/// The CAKE diffserv mode configured on a leaf. Additive wire enum; old
/// bridges omit it (`Unknown`) and keep the legacy positional tin rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QdiscDiffservMode {
    #[default]
    Unknown,
    Diffserv4,
    Diffserv8,
}

impl QdiscDiffservMode {
    /// Number of active tins in this mode (`0` for an unknown legacy wire).
    pub const fn tin_count(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Diffserv4 => 4,
            Self::Diffserv8 => 8,
        }
    }
}

/// K2 slice 2 §7: one direction's per-circuit qdisc detail. A circuit has two
/// independent leaf qdiscs (download/upload), so the detail row carries both.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QdiscDirectionRow {
    pub tins: Vec<QdiscTinRow>,
    pub memory_used: u64,
    pub queue_depth_pkts: u64,
    pub drop_pkts: u64,
    pub drop_pkts_queue_full: u64,
    pub aqm_marks: u64,
    /// Configured CAKE diffserv mode (0/empty on old bridges). Additive.
    #[serde(default)]
    pub diffserv_mode: QdiscDiffservMode,
    /// Active tin count (4 for diffserv4, 8 for diffserv8, 0 on old bridges).
    /// `0` selects the legacy positional-tin fallback in lqosd.
    #[serde(default)]
    pub tin_count: u8,
    /// Duration of the sojourn sample window represented by this row's
    /// sojourn statistics, in milliseconds. Additive; 0 on old bridges.
    #[serde(default)]
    pub sojourn_window_ms: u64,
    /// lqos-74t.204: cumulative packets/bytes refused at scheduler admission
    /// (parked by a move, or unowned). Additive; older peers read zero.
    #[serde(default)]
    pub refused_pkts: u64,
    #[serde(default)]
    pub refused_bytes: u64,
}

/// ACM Phase-0 detector classification for one circuit (visibility only).
///
/// `Unclassified` is the honest low-coverage case (no/too few TCP RTT
/// samples — QUIC/UDP or an unresponsive path); it never implies "healthy".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcmClassification {
    #[default]
    Unclassified,
    Local,
    Shared,
    Ambiguous,
    AppLimited,
    OwnQueue,
}

/// ACM Phase-0 per-direction detector fields. All values are observations
/// over the bridge's bounded RTT ring (`samples`) plus the circuit's
/// cumulative counters; `delivered_bps`/`offered_bps` are deltas between the
/// detector's 1 Hz samples (0 on the first sample or a counter reset).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmDirectionRow {
    /// Per-direction detector class. Additive on the wire: an old bridge omits
    /// it and the default `Unclassified` is the fail-safe.
    #[serde(default)]
    pub class: AcmClassification,
    pub samples: u32,
    pub flows: u32,
    pub inflated_flows: u32,
    pub base_rtt_us: u32,
    pub p50_rtt_us: u32,
    pub p90_rtt_us: u32,
    pub fastest_flow_p50_us: u32,
    pub slowest_flow_p50_us: u32,
    /// Per-flow delivered bps spread over the last detector interval; the
    /// local (one fast flow) vs shared (all converged) evidence.
    pub fastest_flow_bps: u64,
    pub slowest_flow_bps: u64,
    pub local_sojourn_p99_us: u32,
    pub delivered_bytes: u64,
    pub offered_bytes: u64,
    pub delivered_bps: u64,
    pub offered_bps: u64,
    pub retransmits: u64,
    /// Flow census (summed across the circuit's CAKE tins).
    pub cake_active_flows: u64,
    pub flow_buckets: u64,
    pub way_directs: u64,
    pub way_hits: u64,
    pub way_misses: u64,
    pub way_collisions: u64,
    pub leaf_memory_bytes: u64,
}

/// Traffic direction for an ACM v2 virtual lane or shared-node signal.
/// Additive wire enum (`serde(default)` -> `Download`) for backward compatibility.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AcmDirection {
    #[default]
    Download,
    Upload,
}

/// ACM v2 virtual-lane rate-controller state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcmVirtualLaneState {
    #[default]
    Entry,
    Drain,
    Hold,
    Probe,
    BlindHold,
    Dissolving,
}

/// ACM v2 per-circuit live virtual-lane performance snapshot.
/// ADDITIVE (`serde(default)`) inside `AcmCircuitRow` (`Option<Box<AcmCircuitRow>>`
/// on `QdiscDetailRow`, so `size_of::<QdiscDetailRow>()` stays unchanged).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmVirtualLaneRow {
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

/// One active ACM v2 virtual lane in the global bridge snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmV2GlobalLaneRow {
    pub circuit_id: u64,
    #[serde(default)]
    pub direction: AcmDirection,
    #[serde(default)]
    pub parent_node: String,
    #[serde(default)]
    pub reason: String,
    pub lane: AcmVirtualLaneRow,
    /// Flow hashes (`FlowId.flow_hash`) currently isolated inside this virtual lane (≤32).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_flow_hashes: Vec<u64>,
}

/// One AP/OLT parent or grandparent node currently firing `ACM-SHARED`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmV2SharedNodeRow {
    pub node_id: u32,
    #[serde(default)]
    pub direction: AcmDirection,
    #[serde(default)]
    pub node_name: String,
    pub signals: u64,
}

/// Maximum per-circuit ACM v2 override entries accepted in one `SetAcmOverrides` frame.
pub const MAX_ACM_OVERRIDE_ENTRIES: usize = 2_048;

/// One per-circuit ACM v2 override pushed live from `lqosd` to `bridge_rs`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmCircuitOverrideEntry {
    pub slot_id: u64,
    pub enabled: bool,
}

/// Acknowledges a `RequestKind::SetAcmOverrides` request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmOverridesAck {
    pub applied: usize,
}

/// Global ACM v2 status & active virtual-lane table exported on `AnalyticsSnapshot`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmV2GlobalSummary {
    pub enabled: bool,
    pub tracked_dirs: u32,
    pub shared_node_signals: u64,
    #[serde(default)]
    pub active_lanes: Vec<AcmV2GlobalLaneRow>,
    #[serde(default)]
    pub shared_nodes: Vec<AcmV2SharedNodeRow>,
}

/// ACM Phase-0 / v2 detector row for one circuit (both directions). ADDITIVE on
/// `QdiscDetailRow`: old decoders ignore it, an old bridge omits it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmCircuitRow {
    pub class: AcmClassification,
    /// Heuristic 0-100; see `acm_detect` constants (never a control input).
    pub confidence: u8,
    pub download: AcmDirectionRow,
    pub upload: AcmDirectionRow,
    /// ACM v2 active download virtual-lane snapshot (`None` when idle or `ACM_V2=0`).
    #[serde(default)]
    pub virtual_lane: Option<AcmVirtualLaneRow>,
    /// ACM v2 active upload virtual-lane snapshot (`None` when idle or upload disabled).
    #[serde(default)]
    pub virtual_lane_upload: Option<AcmVirtualLaneRow>,
}

/// K2 slice 2 §7: one requested slot's qdisc detail. `rtt_histogram` is the
/// circuit's pooled per-host RTT histogram (the bridge keeps one pooled RTT
/// set per host, not per direction). `acm` is the Phase-0 detector view
/// (`None` when the detector is off or the circuit has no telemetry).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QdiscDetailRow {
    pub slot_id: u64,
    pub download: QdiscDirectionRow,
    pub upload: QdiscDirectionRow,
    pub rtt_histogram: RttHistogram,
    #[serde(default)]
    pub acm: Option<Box<AcmCircuitRow>>,
}

/// K2 slice 2 §7: the `RequestKind::QueueStats` reply — one row per requested
/// slot id.
///
/// `.115` (`docs/74t115_design.md`): the reply also carries the **sample
/// provenance** of the collector fold the rows came from. All fields are
/// additive with `serde(default)`: an old bridge omits them (None/0), and an
/// old lqosd ignores them. `sampled_at_unix_ms` is the collector's wall-clock
/// sample time; `elapsed_ms` is the MONOTONIC fold-to-fold interval (None on
/// the first sample of an epoch); `sample_seq` is the GLOBAL actor sample
/// counter, scoped by `sample_epoch_unix_ms`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueStatsReply {
    pub rows: Vec<QdiscDetailRow>,
    /// `.115`: collector sample publication time (CLOCK_REALTIME, Unix ms).
    #[serde(default)]
    pub sampled_at_unix_ms: Option<u64>,
    /// `.115`: actor fold-to-fold interval (CLOCK_MONOTONIC, ms); None on the
    /// first sample of an epoch.
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
    /// `.115`: nominal collector cadence (ms); 0 = unknown.
    #[serde(default)]
    pub cadence_ms: u64,
    /// `.115`: actor start marker (Unix ms); a change = a new actor epoch.
    #[serde(default)]
    pub sample_epoch_unix_ms: u64,
    /// `.115`: GLOBAL actor sample counter (+1 per collector sample).
    #[serde(default)]
    pub sample_seq: u64,
    /// `.115`: the actor missed a fold (`elapsed_ms > 2*cadence`) or a worker
    /// restarted since the previous sample.
    #[serde(default)]
    pub actor_gap: bool,
    /// `.115`: a worker restart/reset was observed since the previous sample.
    #[serde(default)]
    pub counter_reset: bool,
}

/// K2 slice 2 §7: the `[u64; LATENCY_BUCKETS]` per-circuit RTT histogram.
/// serde's array impls stop at 32, so this carries a hand-written seq impl
/// (the [`CapturePrefix`] precedent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RttHistogram(pub [u64; LATENCY_BUCKETS]);

impl Default for RttHistogram {
    fn default() -> Self {
        Self([0; LATENCY_BUCKETS])
    }
}

impl serde::Serialize for RttHistogram {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(LATENCY_BUCKETS))?;
        for bucket in self.0.iter() {
            seq.serialize_element(bucket)?;
        }
        seq.end()
    }
}

impl<'de> serde::Deserialize<'de> for RttHistogram {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HistogramVisitor;
        impl<'de> serde::de::Visitor<'de> for HistogramVisitor {
            type Value = RttHistogram;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(formatter, "a {LATENCY_BUCKETS}-bucket RTT histogram")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut buckets = [0_u64; LATENCY_BUCKETS];
                for (index, bucket) in buckets.iter_mut().enumerate() {
                    *bucket = seq
                        .next_element()?
                        .ok_or_else(|| serde::de::Error::invalid_length(index, &self))?;
                }
                Ok(RttHistogram(buckets))
            }
        }
        deserializer.deserialize_seq(HistogramVisitor)
    }
}

// ---------------------------------------------------------------------------
// Supervision health report (docs/supervision_contract_card.md §2A / §7).
// Read-only L1-L4 ladder view served on the existing analytics socket; the
// lqosd Supervisor's probe policy (cadence, thresholds, MEDIUM-1's
// busy/timeout-never-restart-worthy distinction) is PRODUCT-side.

/// The bridge's self-classification, carried on [`HealthReport::status`].
///
/// Wire form: one lowercase tag — `"starting"` | `"healthy"` | `"degraded"`.
/// Decoding is deliberately LENIENT: the bridge and lqosd are separate trees
/// that can drift, and a strict enum would fail the whole `HealthReport` CBOR
/// decode on a tag this build has not learned yet, turning a live bridge into a
/// supervision `Down`. [`HealthStatus::Unknown`] therefore keeps the received
/// text and serializes it back verbatim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum HealthStatus {
    /// No worker rollup has merged yet (a fresh boot).
    Starting,
    /// Serving: rollups are landing and no degrade condition (see
    /// [`HealthStatus::Degraded`]) holds.
    Healthy,
    /// A worker reports `deadline_aqm` degraded, the classifier is empty, a
    /// boot-time subsystem degrade latched, or the health ladder folded a
    /// readiness miss into the same class.
    Degraded,
    /// A tag this build does not know, held verbatim (see the type doc).
    Unknown(String),
}

impl Default for HealthStatus {
    /// `Unknown("")`: absent stays absent, mirroring [`TopologyTier`]. A
    /// `Default`-constructed report has no bridge behind it, so it must not
    /// assert the transient live state `Starting`.
    fn default() -> Self {
        Self::Unknown(String::new())
    }
}

impl HealthStatus {
    /// The wire spelling. An unknown tag returns the received text unchanged,
    /// so a decode/serialize cycle is lossless.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Unknown(received) => received,
        }
    }
}

impl From<String> for HealthStatus {
    fn from(received: String) -> Self {
        match received.as_str() {
            "starting" => Self::Starting,
            "healthy" => Self::Healthy,
            "degraded" => Self::Degraded,
            _ => Self::Unknown(received),
        }
    }
}

impl From<HealthStatus> for String {
    fn from(status: HealthStatus) -> Self {
        status.as_str().to_string()
    }
}

/// The boot topology tier the bridge is shaping from, carried on
/// [`HealthReport::topology_tier`].
///
/// Wire form: `"fresh"` | `"last_known_good"` | `"bootstrap_trunk"` |
/// `"pass_through"`; the empty string a bridge sends when it latched no tier,
/// and any unknown tag, are [`TopologyTier::Unknown`], kept verbatim and
/// decoded leniently for the same reason as [`HealthStatus`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum TopologyTier {
    /// The placement compiler produced this boot's tree from scratch.
    Fresh,
    /// The whole-tree import failed; the last verified tree is shaping.
    LastKnownGood,
    /// Placement was bypassed; the bootstrap trunk is shaping.
    BootstrapTrunk,
    /// No shaping tree; traffic passes through best-effort.
    PassThrough,
    /// An unknown or absent tier, held verbatim (`""` when none was latched).
    Unknown(String),
}

impl Default for TopologyTier {
    /// `Unknown("")`: what a missing field decodes to, and what a bridge that
    /// latched no tier emits.
    fn default() -> Self {
        Self::Unknown(String::new())
    }
}

impl TopologyTier {
    /// The wire spelling. An unknown tier returns the received text unchanged.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Fresh => "fresh",
            Self::LastKnownGood => "last_known_good",
            Self::BootstrapTrunk => "bootstrap_trunk",
            Self::PassThrough => "pass_through",
            Self::Unknown(received) => received,
        }
    }
}

impl From<String> for TopologyTier {
    fn from(received: String) -> Self {
        match received.as_str() {
            "fresh" => Self::Fresh,
            "last_known_good" => Self::LastKnownGood,
            "bootstrap_trunk" => Self::BootstrapTrunk,
            "pass_through" => Self::PassThrough,
            _ => Self::Unknown(received),
        }
    }
}

impl From<TopologyTier> for String {
    fn from(tier: TopologyTier) -> Self {
        tier.as_str().to_string()
    }
}

/// Top-level health view. `status` classification for the Supervisor:
/// "starting" (no worker rollups yet — a fresh boot), "healthy" (serving;
/// busy workers are HEALTHY — sustained silence is the only escalation
/// class per §7 MEDIUM-1), "degraded" (a worker reports deadline_aqm
/// degraded).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HealthReport {
    pub status: HealthStatus,
    pub version: String,
    pub uptime_ms: u64,
    /// The completion-ring epoch (the flow-completion feed). `0` = the bridge
    /// predates the ring (the consumer falls back to the snapshot export).
    /// ADDITIVE (`serde(default)`): older readers ignore it; a new reader
    /// defaults it to 0 against an older bridge.
    #[serde(default)]
    pub completion_ring_epoch: u64,
    /// §2.6/§8.1 (flow-completion feed): the ring health + the SPLIT
    /// projection-drop counters. ADDITIVE (`serde(default)`): an older reader
    /// ignores them; the snapshot's `flow_capacity_drops` stays the aggregate.
    #[serde(default)]
    pub completion_ring_emitted: u64,
    #[serde(default)]
    pub completion_ring_dropped: u64,
    #[serde(default)]
    pub completion_ring_overwritten: u64,
    #[serde(default)]
    pub completion_ring_forced: u64,
    #[serde(default)]
    pub completion_ring_depth: u64,
    #[serde(default)]
    pub completion_ring_oldest_seq: u64,
    #[serde(default)]
    pub completion_ring_next_seq: u64,
    #[serde(default)]
    pub admission_refusals: u64,
    #[serde(default)]
    pub tcp_cap_drops: u64,
    #[serde(default)]
    pub host_cap_drops: u64,
    #[serde(default)]
    pub recent_full_drops: u64,
    #[serde(default)]
    pub pending_telemetry_drops: u64,
    pub workers: Vec<WorkerHealth>,
    pub channel: ChannelHealth,
    pub barrier: BarrierHealth,
    /// R1 (remove_lpm_completeness_card §R1): latched at boot when the
    /// classifier holds ZERO prefixes — all traffic forwards best-effort
    /// UNSHAPED. ADDITIVE field (serde default): older lqosd readers
    /// ignore it; the status string already folds it to "degraded".
    #[serde(default)]
    pub classification_empty: bool,
    /// Issue #344: the bridge's classification-orientation verdict — `true`
    /// when a live classifier with an applied mapping world saw sustained
    /// unmatched ingress but has NEVER classified a packet (the reversed
    /// Internet / ISP(LAN) cabling signature). ADDITIVE (serde default): an
    /// older bridge's frame decodes to `false`, and an older lqosd reader
    /// ignores it. `false` is "no established suspicion": still establishing,
    /// or an established/healed `Normal`.
    #[serde(default)]
    pub orientation_suspect: bool,
    /// AVAIL (CARD `v3_availability_hardening_card` §7 b4): the boot topology
    /// tier the bridge is shaping from — "fresh" | "last_known_good" |
    /// "bootstrap_trunk" | "pass_through"; empty = unknown. ADDITIVE
    /// (serde default): older readers ignore it; the read-only System Health
    /// join maps it to lqosd's ONE `TopologySource`.
    #[serde(default)]
    pub topology_tier: TopologyTier,
    /// The bridge's RESOLVED queue mode — `"shape"` or `"observe"`; empty =
    /// unknown (an older bridge). Resolved ENVIRONMENT-FIRST at launch (the
    /// managed `LIBREQOS_DPDK_QUEUE_MODE` rendered from `lqos.conf`), with the
    /// deprecated typed `bridge.conf` key as a warned fallback. ADDITIVE
    /// (serde default): older lqosd readers ignore it, and consumers that need
    /// the observation posture must treat an empty value as unknown rather
    /// than shape.
    #[serde(default)]
    pub queue_mode: String,
    /// The bridge's RESOLVED IP MTU (`LIBREQOS_DPDK_MTU`, default 1500);
    /// `0` = unknown (an older bridge that does not report it). ADDITIVE
    /// (serde default): the read-only status surface shows the running value
    /// instead of inferring it from `lqos.conf`.
    #[serde(default)]
    pub mtu: u16,
    /// AVAIL (CARD §7 R1): named NON-DATA-PATH subsystems latched DEGRADED at
    /// boot (analytics_ipc / stats_collector / publish_driver /
    /// stats_summary). ADDITIVE (serde default); the status string folds it
    /// to "degraded".
    #[serde(default)]
    pub degraded_subsystems: Vec<String>,
    /// HOLD(2) (§0a): total boots observed — the DENOMINATOR of the fallback
    /// rate (`(boots - tiers["fresh"]) / boots`). ADDITIVE (serde default).
    #[serde(default)]
    pub boots: u64,
    /// HOLD(2) (§0a): seconds-since-epoch of the last boot (R1 time anchor).
    #[serde(default)]
    pub last_boot_unix: u64,
    /// HOLD(2) (§0a): per-tier boot counts (the fallback FREQUENCY across
    /// boots), `TopologyTier::as_str()` -> count. ADDITIVE (serde default).
    #[serde(default)]
    pub tier_counts: std::collections::BTreeMap<String, u64>,
    /// lqos-74t.207.2 (C2): one row per physical dataplane port — PCI name,
    /// link state and the port's own MAC. Read on the cold health path.
    /// ADDITIVE (serde default): older readers ignore it.
    #[serde(default)]
    pub ports: Vec<PortHealth>,
    /// Issue #339 U4: the operator block list's traffic view (see
    /// [`BlockListTraffic`]) — the Bridge page's "Block list" table reads it
    /// here, through the Supervisor probe the page already speaks. ADDITIVE
    /// (`serde(default)`): a pre-U4 bridge sends no field, and the reader must
    /// render the zero default (unknown mode, zero counters) rather than error.
    #[serde(default)]
    pub block_list: BlockListTraffic,
}

/// Per-worker L3/L4 view (from the 1s utilization rollup stream).
/// lqos-74t.207.2 (C2): a physical dataplane port as the bridge sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortHealth {
    /// DPDK port id.
    pub port_id: u16,
    /// The ethdev name; the PCI address (BDF) for a PCI port.
    pub name: String,
    /// Link carrier up.
    pub link_up: bool,
    /// DPDK's link text, e.g. "Link up at 10000 Mbps FDX Autoneg".
    pub link_text: String,
    /// The port's own MAC address (`aa:bb:cc:dd:ee:ff`), when readable.
    pub mac: Option<String>,
    /// lqos-74t.205 (W6): 0-based transparent wire index when running in
    /// multi-wire (`mode = "wires"`) topology; `None` for legacy 2-port/stick.
    #[serde(default)]
    pub wire_index: Option<u16>,
    /// lqos-74t.205 (W6): partner DPDK port id on the opposite side of this
    /// transparent wire; `None` for legacy 2-port/stick.
    #[serde(default)]
    pub partner_port_id: Option<u16>,
    /// lqos-74t.205 (L3): packets dropped because this port's wire partner had
    /// link down (never misrouted onto another wire).
    #[serde(default)]
    pub wire_down_drops: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerHealth {
    pub queue_id: u16,
    /// Milliseconds since this worker's last utilization rollup merged;
    /// `None` = no rollups yet (the fresh-boot "starting" marker).
    pub rollup_age_ms: Option<u64>,
    pub laps: u64,
    pub busy_laps: u64,
    pub deadline_aqm_degraded: bool,
    pub unowned_admission_refusals: u64,
    pub parked_admission_refusals: u64,
    /// 74t171: the SAME poll-excluded busy fraction exposed on the snapshot's
    /// worker rows (single definition, supervision/UI agree). ADDITIVE.
    #[serde(default)]
    pub busy_ppm: u64,
}

/// Control-channel counters (L4; the driver thread mirrors them per tick).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelHealth {
    pub frames_in: u64,
    pub acks_out: u64,
    pub ack_drops: u64,
}

/// Barrier view (L4; the fence value is INFORMATIONAL per channel-card
/// G12 — never a two-generation identity).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarrierHealth {
    pub armed_cmd: u64,
    pub fence_value: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_boundaries_are_canonical() {
        let bins = latency_histogram(&[0, 9_999, 10_000, 489_999, 490_000, u32::MAX]);
        assert_eq!(bins[0], 2);
        assert_eq!(bins[1], 1);
        assert_eq!(bins[48], 1);
        assert_eq!(bins[49], 2);
    }

    #[test]
    fn serialization_has_no_version_or_generation_field() {
        let value = serde_cbor::to_vec(&AnalyticsSnapshot::default()).unwrap();
        let text = String::from_utf8_lossy(&value);
        assert!(!text.contains("version"));
        assert!(!text.contains("generation"));
    }

    /// K2 slice 2 §7: the 50-bucket histogram round-trips through CBOR and a
    /// short sequence is rejected (the wire contract is exactly 50 buckets).
    #[test]
    fn rtt_histogram_round_trips_all_fifty_buckets() {
        let mut buckets = [0_u64; LATENCY_BUCKETS];
        for (index, bucket) in buckets.iter_mut().enumerate() {
            *bucket = index as u64 * 7 + 1;
        }
        let histogram = RttHistogram(buckets);
        let encoded = serde_cbor::to_vec(&histogram).unwrap();
        let decoded: RttHistogram = serde_cbor::from_slice(&encoded).unwrap();
        assert_eq!(decoded, histogram);
        let short = &buckets[..LATENCY_BUCKETS - 1];
        let encoded_short = serde_cbor::to_vec(&short).unwrap();
        assert!(serde_cbor::from_slice::<RttHistogram>(&encoded_short).is_err());
    }

    /// ACM U3a-2: the per-direction class rides the wire additively. A new
    /// bridge round-trips it; an old bridge frame omits it and decodes to the
    /// fail-safe `Unclassified`.
    #[test]
    fn acm_direction_class_round_trips_and_legacy_frames_default() {
        let row = AcmDirectionRow {
            class: AcmClassification::Shared,
            samples: 8,
            ..Default::default()
        };
        let encoded = serde_cbor::to_vec(&row).unwrap();
        let decoded: AcmDirectionRow = serde_cbor::from_slice(&encoded).unwrap();
        assert_eq!(decoded.class, AcmClassification::Shared);

        let mut legacy = serde_cbor::value::to_value(row).unwrap();
        if let serde_cbor::Value::Map(map) = &mut legacy {
            map.remove(&serde_cbor::Value::Text("class".to_string()));
        }
        let bytes = serde_cbor::to_vec(&legacy).unwrap();
        let decoded: AcmDirectionRow = serde_cbor::from_slice(&bytes).unwrap();
        assert_eq!(decoded.class, AcmClassification::Unclassified);
        assert_eq!(decoded.samples, 8);
    }

    /// K2 slice 2 §7: the new snapshot totals block is additive — a
    /// pre-slice-2 frame deserializes to the zero default.
    #[test]
    fn pre_slice2_snapshot_frames_default_the_qdisc_totals() {
        let legacy = AnalyticsSnapshot::default();
        let encoded = serde_cbor::to_vec(&legacy).unwrap();
        let decoded: AnalyticsSnapshot = serde_cbor::from_slice(&encoded).unwrap();
        assert_eq!(decoded.qdisc_totals, QdiscTotals::default());
    }

    /// Directional wire §4 headroom re-check: the worst-case snapshot
    /// (every row at `DEFAULT_MAX_ROWS`, every sample vec at the 8-cap,
    /// every counter at `u64::MAX`) still fits the reply envelope. DNS samples
    /// carry a resolver address, and serde_cbor encodes `IpAddr` as an enum
    /// variant wrapping the raw octets, so the `IpAddr::V6` variant (16 address
    /// octets vs 4 for V4) is the widest sample; the fixture pins it at
    /// `u32::MAX` latency and the assertion measures the actual encoded size.
    #[test]
    fn worst_case_snapshot_fits_the_reply_envelope() {
        let samples: Vec<u32> = (0..8).map(|index| u32::MAX - index).collect();
        let dns_samples: Vec<DnsSample> = (0..8)
            .map(|index| DnsSample {
                latency_us: u32::MAX - index,
                resolver_ip: IpAddr::V6(std::net::Ipv6Addr::new(
                    0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff,
                )),
            })
            .collect();
        // The flow merged RTT vec is the concatenation of two capped rings.
        let merged_samples: Vec<u32> = (0..16).map(|index| u32::MAX - index).collect();
        let max = u64::MAX;
        let host = HostRow {
            rtt_samples_us: samples.clone(),
            dns_samples_us: dns_samples.clone(),
            rtt_samples_down_us: samples.clone(),
            rtt_samples_up_us: samples.clone(),
            tcp_sent_packets: max,
            tcp_retransmits: max,
            tcp_sent_packets_down: max,
            tcp_sent_packets_up: max,
            tcp_retransmits_down: max,
            tcp_retransmits_up: max,
            sent_pkts_down: max,
            sent_pkts_up: max,
            udp_sent_packets_down: max,
            udp_sent_packets_up: max,
            icmp_sent_packets_down: max,
            icmp_sent_packets_up: max,
            last_seen_millis: max,
            ..HostRow::default()
        };
        let flow = FlowRow {
            rtt_samples_us: merged_samples,
            rtt_samples_down_us: samples.clone(),
            rtt_samples_up_us: samples.clone(),
            tcp_sent_packets: max,
            tcp_retransmits: max,
            tcp_sent_packets_down: max,
            tcp_sent_packets_up: max,
            tcp_retransmits_down: max,
            tcp_retransmits_up: max,
            sent_pkts_down: max,
            sent_pkts_up: max,
            first_seen_millis: max,
            last_seen_millis: max,
            ..FlowRow::default()
        };
        let snapshot = AnalyticsSnapshot {
            hosts: vec![host; DEFAULT_MAX_ROWS],
            active_flows: vec![flow.clone(); DEFAULT_MAX_ROWS],
            recent_flows: vec![flow; DEFAULT_MAX_ROWS],
            ..AnalyticsSnapshot::default()
        };
        let encoded = serde_cbor::to_vec(&snapshot).unwrap();
        eprintln!(
            "worst-case snapshot bytes = {} (envelope {})",
            encoded.len(),
            crate::ipc::MAX_SNAPSHOT_BYTES
        );
        assert!(
            encoded.len() <= crate::ipc::MAX_SNAPSHOT_BYTES,
            "worst-case snapshot is {} B > envelope {} B",
            encoded.len(),
            crate::ipc::MAX_SNAPSHOT_BYTES
        );

        // The same worst-case frame must decode: `DnsSample` is the new
        // nested wire type, lqosd never reads it, and no other test crosses
        // its serializer/deserializer pair.
        let decoded: AnalyticsSnapshot = serde_cbor::from_slice(&encoded).unwrap();
        assert_eq!(
            decoded.hosts[0].dns_samples_us, dns_samples,
            "DNS samples keep their latency and resolver identity across CBOR"
        );
    }

    /// Directional wire: the per-direction fields are additive — a frame
    /// produced before they existed decodes with them defaulted (the
    /// merged/scalar fields are untouched).
    #[test]
    fn pre_directional_frames_default_the_new_fields() {
        let fields = [
            "rtt_samples_down_us",
            "rtt_samples_up_us",
            "tcp_retransmits_down",
            "tcp_retransmits_up",
            "tcp_sent_packets_down",
            "tcp_sent_packets_up",
            "sent_pkts_down",
            "sent_pkts_up",
            "udp_sent_packets_down",
            "udp_sent_packets_up",
            "icmp_sent_packets_down",
            "icmp_sent_packets_up",
        ];
        let strip = |value: serde_cbor::Value| {
            let mut value = value;
            if let serde_cbor::Value::Map(map) = &mut value {
                map.retain(|key, _| match key {
                    serde_cbor::Value::Text(name) => !fields.contains(&name.as_str()),
                    _ => true,
                });
            }
            serde_cbor::to_vec(&value).unwrap()
        };

        let host_bytes = strip(serde_cbor::value::to_value(HostRow::default()).unwrap());
        let host: HostRow = serde_cbor::from_slice(&host_bytes).unwrap();
        assert!(host.rtt_samples_down_us.is_empty());
        assert!(host.rtt_samples_up_us.is_empty());
        assert_eq!(host.tcp_retransmits_down, 0);
        assert_eq!(host.tcp_sent_packets_up, 0);
        assert_eq!(host.sent_pkts_down, 0);
        // `insight-g24`: the per-protocol SENT split is additive too — an old
        // bridge frame leaves every split cell at zero (an emitter must fall
        // back to zeros, never to a fabricated rate).
        assert_eq!(
            (
                host.udp_sent_packets_down,
                host.udp_sent_packets_up,
                host.icmp_sent_packets_down,
                host.icmp_sent_packets_up,
            ),
            (0, 0, 0, 0),
            "pre-split frames decode to an honest-empty protocol split"
        );

        let flow_bytes = strip(serde_cbor::value::to_value(FlowRow::default()).unwrap());
        let flow: FlowRow = serde_cbor::from_slice(&flow_bytes).unwrap();
        assert!(flow.rtt_samples_down_us.is_empty());
        assert_eq!(flow.tcp_retransmits_up, 0);
        assert_eq!(flow.sent_pkts_up, 0);
    }

    /// `.66.1` (Path-A wire): the whole-box class totals are ADDITIVE — a frame
    /// produced before they existed decodes with them `None` (no wire break).
    #[test]
    fn pre_path_a_frames_default_the_class_totals() {
        let fields = ["mapped", "unmapped"];
        let strip = |value: serde_cbor::Value| {
            let mut value = value;
            if let serde_cbor::Value::Map(map) = &mut value {
                map.retain(|key, _| match key {
                    serde_cbor::Value::Text(name) => !fields.contains(&name.as_str()),
                    _ => true,
                });
            }
            serde_cbor::to_vec(&value).unwrap()
        };
        let bytes = strip(serde_cbor::value::to_value(AnalyticsSnapshot::default()).unwrap());
        let snapshot: AnalyticsSnapshot = serde_cbor::from_slice(&bytes).unwrap();
        assert_eq!(snapshot.mapped, None);
        assert_eq!(snapshot.unmapped, None);
    }

    /// `insight-g10`: the tracked active-flow count is ADDITIVE — a frame from a
    /// pre-g10 bridge decodes with 0 (the emitter must then fall back to its IP
    /// count, never publish a false zero). NON-VACUOUS: the fixture CARRIES 41
    /// before the field is stripped, so a typo'd key fails instead of passing on
    /// the default.
    #[test]
    fn pre_g10_frames_default_the_active_flow_count() {
        let snapshot = AnalyticsSnapshot {
            active_flow_count: 41,
            ..Default::default()
        };
        let mut value = serde_cbor::value::to_value(snapshot).unwrap();
        if let serde_cbor::Value::Map(map) = &mut value {
            assert!(
                map.remove(&serde_cbor::Value::Text("active_flow_count".to_string()))
                    .is_some(),
                "the fixture must actually carry the field it strips"
            );
        }
        let bytes = serde_cbor::to_vec(&value).unwrap();
        let decoded: AnalyticsSnapshot = serde_cbor::from_slice(&bytes).unwrap();
        assert_eq!(
            decoded.active_flow_count, 0,
            "an older bridge's frame has no count and defaults to 0"
        );
    }

    /// `.66.1`: the class totals round-trip through the wire.
    #[test]
    fn path_a_class_totals_round_trip() {
        let snapshot = AnalyticsSnapshot {
            mapped: Some(DirectionalCounters {
                download_bytes: 1_000,
                upload_bytes: 2_000,
            }),
            unmapped: Some(DirectionalCounters {
                download_bytes: 300,
                upload_bytes: 40,
            }),
            ..AnalyticsSnapshot::default()
        };
        let encoded = serde_cbor::to_vec(&snapshot).unwrap();
        let decoded: AnalyticsSnapshot = serde_cbor::from_slice(&encoded).unwrap();
        assert_eq!(decoded.mapped, snapshot.mapped);
        assert_eq!(decoded.unmapped, snapshot.unmapped);
    }

    #[test]
    fn acm_v2_virtual_lane_and_global_summary_round_trip_and_default() {
        let lane = AcmVirtualLaneRow {
            direction: AcmDirection::Download,
            lane_epoch: 3,
            state: AcmVirtualLaneState::Hold,
            lane_rate_bps: 34_200_000,
            plan_rate_bps: 500_000_000,
            achieved_bps: 33_800_000,
            base_rtt_us: 10_200,
            delta_rtt_us: 14_100,
            member_flows: 2,
            member_ipv6_hosts: 1,
            queued_pkts: 4,
            aqm_marks: 11,
            aqm_drops: 5,
            overflow_drops: 0,
            deq_bytes: 4_500_000,
            drain_pulses: 2,
            probe_steps: 9,
        };
        let upload_lane = AcmVirtualLaneRow {
            direction: AcmDirection::Upload,
            lane_epoch: 4,
            lane_rate_bps: 12_500_000,
            plan_rate_bps: 100_000_000,
            achieved_bps: 11_900_000,
            ..lane
        };
        let circuit = AcmCircuitRow {
            class: AcmClassification::Local,
            confidence: 100,
            download: AcmDirectionRow::default(),
            upload: AcmDirectionRow::default(),
            virtual_lane: Some(lane),
            virtual_lane_upload: Some(upload_lane),
        };
        let c_bytes = serde_cbor::to_vec(&circuit).unwrap();
        let c_dec: AcmCircuitRow = serde_cbor::from_slice(&c_bytes).unwrap();
        assert_eq!(c_dec.virtual_lane, Some(lane));
        assert_eq!(c_dec.virtual_lane_upload, Some(upload_lane));

        // Backward-compat: stripped additive keys default to Download / None.
        let mut c_val: serde_cbor::Value = serde_cbor::from_slice(&c_bytes).unwrap();
        if let serde_cbor::Value::Map(ref mut m) = c_val {
            m.remove(&serde_cbor::Value::Text("virtual_lane_upload".to_string()));
        }
        let legacy_c: AcmCircuitRow = serde_cbor::value::from_value(c_val).unwrap();
        assert_eq!(legacy_c.virtual_lane_upload, None);

        let snap = AnalyticsSnapshot {
            acm_v2: Some(AcmV2GlobalSummary {
                enabled: true,
                tracked_dirs: 12,
                shared_node_signals: 4,
                active_lanes: vec![
                    AcmV2GlobalLaneRow {
                        circuit_id: 7,
                        direction: AcmDirection::Download,
                        parent_node: "ap_1".to_string(),
                        reason: "LocalMultiFlowSiblingFlow".to_string(),
                        lane,
                        member_flow_hashes: vec![0x1111_2222, 0x3333_4444],
                    },
                    AcmV2GlobalLaneRow {
                        circuit_id: 7,
                        direction: AcmDirection::Upload,
                        parent_node: "ap_1".to_string(),
                        reason: "LocalMultiFlowSiblingFlow".to_string(),
                        lane: upload_lane,
                        member_flow_hashes: vec![0x5555_6666],
                    },
                ],
                shared_nodes: vec![AcmV2SharedNodeRow {
                    node_id: 2,
                    direction: AcmDirection::Upload,
                    node_name: "ap_2".to_string(),
                    signals: 4,
                }],
            }),
            ..AnalyticsSnapshot::default()
        };
        let s_bytes = serde_cbor::to_vec(&snap).unwrap();
        let s_dec: AnalyticsSnapshot = serde_cbor::from_slice(&s_bytes).unwrap();
        assert_eq!(s_dec.acm_v2, snap.acm_v2);
    }
}

#[cfg(test)]
mod queue_stats_metadata_tests {
    use super::*;

    /// The pre-`.115` reply shape: rows only.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct OldReply {
        rows: Vec<QdiscDetailRow>,
    }

    #[test]
    fn queue_stats_metadata_decodes_both_ways() {
        // Old bridge -> new lqosd: the metadata defaults.
        let old = serde_cbor::to_vec(&OldReply { rows: Vec::new() }).unwrap();
        let decoded: QueueStatsReply = serde_cbor::from_slice(&old).unwrap();
        assert!(decoded.sampled_at_unix_ms.is_none());
        assert_eq!(decoded.sample_seq, 0);
        assert!(!decoded.actor_gap);

        // New bridge -> old lqosd: unknown fields are ignored.
        let new = QueueStatsReply {
            rows: Vec::new(),
            sampled_at_unix_ms: Some(1),
            elapsed_ms: Some(2),
            cadence_ms: 200,
            sample_epoch_unix_ms: 3,
            sample_seq: 4,
            actor_gap: true,
            counter_reset: true,
        };
        let bytes = serde_cbor::to_vec(&new).unwrap();
        let decoded: OldReply = serde_cbor::from_slice(&bytes).unwrap();
        assert!(decoded.rows.is_empty());

        // New -> new round-trips the metadata.
        let decoded: QueueStatsReply = serde_cbor::from_slice(&bytes).unwrap();
        assert_eq!(decoded, new);
    }

    #[test]
    fn worst_case_queue_stats_reply_fits_the_budget() {
        let direction = QdiscDirectionRow {
            tins: (0..8)
                .map(|index| QdiscTinRow {
                    sent_bytes: u64::MAX - index,
                    backlog_bytes: u64::MAX,
                    sojourn_p99_ns: u64::MAX,
                    ..Default::default()
                })
                .collect(),
            memory_used: u64::MAX,
            queue_depth_pkts: u64::MAX,
            drop_pkts: u64::MAX,
            drop_pkts_queue_full: u64::MAX,
            aqm_marks: u64::MAX,
            ..Default::default()
        };
        let rows = (0..64)
            .map(|slot| QdiscDetailRow {
                slot_id: slot,
                download: direction.clone(),
                upload: direction.clone(),
                rtt_histogram: RttHistogram::default(),
                acm: None,
            })
            .collect();
        let reply = QueueStatsReply {
            rows,
            sampled_at_unix_ms: Some(u64::MAX),
            elapsed_ms: Some(u64::MAX),
            cadence_ms: u64::MAX,
            sample_epoch_unix_ms: u64::MAX,
            sample_seq: u64::MAX,
            actor_gap: true,
            counter_reset: true,
        };
        let bytes = serde_cbor::to_vec(&reply).unwrap();
        assert!(
            bytes.len() <= 8 * 1024 * 1024,
            "worst-case QueueStats reply is {} B",
            bytes.len()
        );
    }
}

#[cfg(test)]
mod worker_util_exposure_tests {
    use super::*;
    use serde::Serialize;

    /// The pre-74t171 wire shape (no `workers`, no `busy_ppm`).
    #[derive(Serialize)]
    struct OldSnapshot {
        captured_at_millis: u64,
        actual: Option<DirectionalCounters>,
        shaped: Option<DirectionalCounters>,
        hosts: Vec<HostRow>,
        active_flows: Vec<FlowRow>,
        recent_flows: Vec<FlowRow>,
        diagnostics: Diagnostics,
    }

    #[derive(Serialize)]
    struct OldWorkerHealth {
        queue_id: u16,
        rollup_age_ms: Option<u64>,
        laps: u64,
        busy_laps: u64,
        deadline_aqm_degraded: bool,
        unowned_admission_refusals: u64,
        parked_admission_refusals: u64,
    }

    /// 74t171 additive contract: a frame without the new fields still
    /// decodes (an older producer against a newer reader).
    #[test]
    fn old_frames_decode_with_the_worker_section_defaulted() {
        let old = OldSnapshot {
            captured_at_millis: 1,
            actual: None,
            shaped: None,
            hosts: Vec::new(),
            active_flows: Vec::new(),
            recent_flows: Vec::new(),
            diagnostics: Diagnostics::default(),
        };
        let bytes = serde_cbor::to_vec(&old).unwrap();
        let decoded: AnalyticsSnapshot = serde_cbor::from_slice(&bytes).unwrap();
        assert!(decoded.workers.is_empty());

        let old = OldWorkerHealth {
            queue_id: 3,
            rollup_age_ms: Some(10),
            laps: 99,
            busy_laps: 90,
            deadline_aqm_degraded: false,
            unowned_admission_refusals: 0,
            parked_admission_refusals: 0,
        };
        let bytes = serde_cbor::to_vec(&old).unwrap();
        let decoded: WorkerHealth = serde_cbor::from_slice(&bytes).unwrap();
        assert_eq!(decoded.busy_ppm, 0);
        assert_eq!(decoded.laps, 99);
    }

    /// 74t171: the new row round-trips (additive wire).
    #[test]
    fn worker_util_row_round_trips() {
        let row = WorkerUtilRow {
            queue_id: 7,
            busy_ppm: 850_000,
            busy_ppm_recent: Some(780_000),
            idle_ppm: 150_000,
            laps_per_s: 42,
            busy_laps: 35,
            backlog_mean: 12,
            cycles_per_busy_lap: 1_000,
            phase_cycles: vec![1, 2, 3],
            rx_pkts: [10, 20],
            tx_pkts: [9, 19],
            handoff_enqueued_pkts: 5,
            handoff_dequeued_pkts: 4,
            backlog_max: 77,
            active_classes: 3,
            rx_queues: vec![RxQueuePkts { queue_id: 30, download_pkts: 8, upload_pkts: 1 }],
        };
        let bytes = serde_cbor::to_vec(&row).unwrap();
        let decoded: WorkerUtilRow = serde_cbor::from_slice(&bytes).unwrap();
        assert_eq!(decoded, row);
    }

    /// Hot-core rank 1/2 fields are additive: a row from an OLDER bridge
    /// (without them) still decodes, with them defaulted.
    #[test]
    fn worker_util_row_decodes_an_older_producer() {
        #[derive(Serialize)]
        struct OldRow {
            queue_id: u16,
            busy_ppm: u64,
            phase_cycles: Vec<u64>,
        }
        let bytes = serde_cbor::to_vec(&OldRow { queue_id: 2, busy_ppm: 5, phase_cycles: vec![1] }).unwrap();
        let decoded: WorkerUtilRow = serde_cbor::from_slice(&bytes).unwrap();
        assert_eq!((decoded.queue_id, decoded.busy_ppm), (2, 5));
        assert_eq!(decoded.active_classes, 0);
        assert!(decoded.rx_queues.is_empty());
    }
}

#[cfg(test)]
mod diagnostics_rx_nombuf_tests {
    use super::*;
    use serde_cbor::Value;

    /// 74t169: a pre-wiring Diagnostics frame (no rx_nombuf fields) still
    /// decodes; the new fields default to 0.
    #[test]
    fn old_diagnostics_decode_with_rx_nombuf_defaulted() {
        let mut map = std::collections::BTreeMap::new();
        map.insert(
            Value::Text("worker_push_drops".into()),
            Value::Integer(0),
        );
        map.insert(
            Value::Text("flow_untracked_packets".into()),
            Value::Integer(0),
        );
        map.insert(
            Value::Text("host_capacity_drops".into()),
            Value::Integer(0),
        );
        map.insert(
            Value::Text("flow_capacity_drops".into()),
            Value::Integer(0),
        );
        let bytes = serde_cbor::to_vec(&Value::Map(map)).unwrap();
        let diagnostics: Diagnostics = serde_cbor::from_slice(&bytes).unwrap();
        assert_eq!(diagnostics.rx_nombuf, 0);
        assert_eq!(diagnostics.rx_nombuf_delta, 0);
        assert_eq!(diagnostics.pool_drop_packets, 0);
    }
}

#[cfg(test)]
mod health_vocabulary_tests {
    use super::*;

    /// The CBOR bytes the pre-typing `String` field produced for `text`.
    fn string_bytes(text: &str) -> Vec<u8> {
        serde_cbor::to_vec(&text.to_string()).unwrap()
    }

    #[test]
    fn known_health_statuses_are_byte_identical_and_round_trip() {
        for (status, spelling) in [
            (HealthStatus::Starting, "starting"),
            (HealthStatus::Healthy, "healthy"),
            (HealthStatus::Degraded, "degraded"),
        ] {
            let encoded = serde_cbor::to_vec(&status).unwrap();
            assert_eq!(encoded, string_bytes(spelling), "{spelling}: wire bytes");
            let decoded: HealthStatus = serde_cbor::from_slice(&encoded).unwrap();
            assert_eq!(decoded, status, "{spelling}: round trip");
            assert_eq!(decoded.as_str(), spelling);
        }
    }

    /// The tier field is ADDITIVE: a frame written by a peer that predates the
    /// field (no `topology_tier` key at all) still decodes. This is the only
    /// thing `#[serde(default)]` on the field buys, so it is pinned here.
    #[test]
    fn a_frame_without_the_topology_tier_key_still_decodes() {
        use serde_cbor::Value;

        let encoded = serde_cbor::to_vec(&HealthReport {
            status: HealthStatus::Healthy,
            topology_tier: TopologyTier::Fresh,
            version: "test".to_string(),
            ..Default::default()
        })
        .unwrap();
        let value: Value = serde_cbor::from_slice(&encoded).unwrap();
        let Value::Map(mut entries) = value else {
            panic!("a health report encodes as a CBOR map")
        };
        assert!(
            entries
                .remove(&Value::Text("topology_tier".into()))
                .is_some(),
            "the fixture carries the key before the removal"
        );

        let pre_field = serde_cbor::to_vec(&Value::Map(entries)).unwrap();
        let decoded: HealthReport = serde_cbor::from_slice(&pre_field)
            .expect("a pre-field frame decodes (serde default on topology_tier)");
        assert_eq!(decoded.topology_tier, TopologyTier::default());
        assert_eq!(decoded.status, HealthStatus::Healthy);
    }

    /// Issue #339 U4: the block-list view is ADDITIVE too — a pre-U4 bridge's
    /// frame (no `block_list` key at all) decodes to the zero default (unknown
    /// mode, zero counters) instead of failing the report.
    #[test]
    fn a_frame_without_the_block_list_key_still_decodes() {
        use serde_cbor::Value;

        let encoded = serde_cbor::to_vec(&HealthReport {
            status: HealthStatus::Healthy,
            version: "test".to_string(),
            block_list: BlockListTraffic {
                mode: "enforce".to_string(),
                download: BlockListCounters {
                    packets: 9,
                    bytes: 540,
                },
                upload: BlockListCounters::default(),
            },
            ..Default::default()
        })
        .unwrap();
        let value: Value = serde_cbor::from_slice(&encoded).unwrap();
        let Value::Map(mut entries) = value else {
            panic!("a health report encodes as a CBOR map")
        };
        assert!(
            entries.remove(&Value::Text("block_list".into())).is_some(),
            "the fixture carries the key before the removal"
        );

        let pre_field = serde_cbor::to_vec(&Value::Map(entries)).unwrap();
        let decoded: HealthReport = serde_cbor::from_slice(&pre_field)
            .expect("a pre-field frame decodes (serde default on block_list)");
        assert_eq!(decoded.block_list, BlockListTraffic::default());
        assert_eq!(decoded.block_list.mode, "", "unknown mode, never guessed");
        assert_eq!(decoded.block_list.download.packets, 0);
        assert_eq!(decoded.status, HealthStatus::Healthy);
    }

    /// Issue #344: the orientation verdict is ADDITIVE too — a pre-#344
    /// bridge's frame (no `orientation_suspect` key at all) decodes to `false`,
    /// and the field survives the current hop.
    #[test]
    fn health_report_without_orientation_field_defaults_false() {
        use serde_cbor::Value;

        let encoded = serde_cbor::to_vec(&HealthReport {
            status: HealthStatus::Healthy,
            version: "test".to_string(),
            orientation_suspect: true,
            ..Default::default()
        })
        .unwrap();
        let value: Value = serde_cbor::from_slice(&encoded).unwrap();
        let Value::Map(mut entries) = value else {
            panic!("a health report encodes as a CBOR map")
        };
        assert!(
            entries
                .remove(&Value::Text("orientation_suspect".into()))
                .is_some(),
            "the fixture carries the key before the removal"
        );

        let pre_field = serde_cbor::to_vec(&Value::Map(entries)).unwrap();
        let decoded: HealthReport = serde_cbor::from_slice(&pre_field)
            .expect("a pre-field frame decodes (serde default on orientation_suspect)");
        assert!(
            !decoded.orientation_suspect,
            "an absent verdict is not a suspicion"
        );
        assert_eq!(decoded.status, HealthStatus::Healthy);

        // The current field round-trips both ways.
        for suspect in [true, false] {
            let report = HealthReport {
                status: HealthStatus::Healthy,
                version: "test".to_string(),
                orientation_suspect: suspect,
                ..Default::default()
            };
            let round_tripped: HealthReport =
                serde_cbor::from_slice(&serde_cbor::to_vec(&report).unwrap()).unwrap();
            assert_eq!(round_tripped.orientation_suspect, suspect);
        }
    }

    /// An unrecognized tag must survive BOTH hops: the bridge's text is kept in
    /// `Unknown` and re-serialized verbatim, never dropped or re-mapped.
    #[test]
    fn unknown_health_status_round_trips_verbatim_through_both_hops() {
        let status = HealthStatus::from("mega_degraded".to_string());
        assert_eq!(status, HealthStatus::Unknown("mega_degraded".to_string()));
        assert_eq!(status.as_str(), "mega_degraded");

        let encoded = serde_cbor::to_vec(&status).unwrap();
        assert_eq!(encoded, string_bytes("mega_degraded"), "unknown tag bytes");
        let decoded: HealthStatus = serde_cbor::from_slice(&encoded).unwrap();
        assert_eq!(decoded, status, "unknown tag survives the decode");
        assert_eq!(
            serde_cbor::to_vec(&decoded).unwrap(),
            encoded,
            "re-serialization is lossless"
        );
    }

    #[test]
    fn topology_tier_spellings_are_byte_identical() {
        for (tier, spelling) in [
            (TopologyTier::Fresh, "fresh"),
            (TopologyTier::LastKnownGood, "last_known_good"),
            (TopologyTier::BootstrapTrunk, "bootstrap_trunk"),
            (TopologyTier::PassThrough, "pass_through"),
            (TopologyTier::default(), ""),
        ] {
            let encoded = serde_cbor::to_vec(&tier).unwrap();
            assert_eq!(encoded, string_bytes(spelling), "{spelling:?}: wire bytes");
            let decoded: TopologyTier = serde_cbor::from_slice(&encoded).unwrap();
            assert_eq!(decoded, tier, "{spelling:?}: round trip");
        }
        assert_eq!(
            TopologyTier::default(),
            TopologyTier::Unknown(String::new())
        );
    }

    #[test]
    fn unknown_topology_tier_round_trips_verbatim() {
        let tier = TopologyTier::from("partial_trunk".to_string());
        assert_eq!(tier, TopologyTier::Unknown("partial_trunk".to_string()));
        let encoded = serde_cbor::to_vec(&tier).unwrap();
        assert_eq!(encoded, string_bytes("partial_trunk"));
        assert_eq!(
            serde_cbor::from_slice::<TopologyTier>(&encoded).unwrap(),
            tier
        );
    }

    /// The default status has the pre-typing empty-string CBOR bytes, and both
    /// fields still encode as empty text tags. `Default` is `Unknown("")`,
    /// mirroring `TopologyTier`, so an absent status stays absent instead of
    /// asserting the transient live state `Starting`.
    #[test]
    fn default_health_report_writes_a_plain_text_tag_and_empty_tier() {
        use serde_cbor::Value;

        let report = HealthReport::default();
        assert_eq!(report.status, HealthStatus::Unknown(String::new()));
        assert_eq!(report.topology_tier, TopologyTier::Unknown(String::new()));
        assert_eq!(
            serde_cbor::to_vec(&report.status).unwrap(),
            string_bytes(""),
            "the status default is the empty string the pre-typing String wrote"
        );

        let encoded = serde_cbor::to_vec(&report).unwrap();
        let decoded: HealthReport = serde_cbor::from_slice(&encoded).unwrap();
        assert_eq!(decoded, report);
        let value: Value = serde_cbor::from_slice(&encoded).unwrap();
        let Value::Map(entries) = value else {
            panic!("a health report encodes as a CBOR map")
        };
        for field in ["status", "topology_tier"] {
            assert_eq!(
                entries.get(&Value::Text(field.into())),
                Some(&Value::Text(String::new())),
                "{field}: still the empty text tag, as the old String field wrote"
            );
        }
    }

    /// A frame a pre-typing bridge wrote (plain strings in both fields) decodes
    /// into the typed variants: the reader accepts the old shape unchanged.
    #[test]
    fn legacy_string_frame_decodes_into_the_typed_fields() {
        use serde_cbor::Value;

        let encoded = serde_cbor::to_vec(&HealthReport::default()).unwrap();
        let value: Value = serde_cbor::from_slice(&encoded).unwrap();
        let Value::Map(mut entries) = value else {
            panic!("a health report encodes as a CBOR map")
        };
        entries.insert(Value::Text("status".into()), Value::Text("healthy".into()));
        entries.insert(
            Value::Text("topology_tier".into()),
            Value::Text("last_known_good".into()),
        );
        let legacy = serde_cbor::to_vec(&Value::Map(entries)).unwrap();
        let decoded: HealthReport = serde_cbor::from_slice(&legacy).unwrap();
        assert_eq!(decoded.status, HealthStatus::Healthy);
        assert_eq!(decoded.topology_tier, TopologyTier::LastKnownGood);
    }

    /// A whole report survives both hops with unknown tags in both fields: the
    /// lenient policy is what keeps a newer bridge's spelling from failing the
    /// decode (a strict enum would surface as a supervision "Down").
    #[test]
    fn health_report_round_trips_with_unknown_tags_in_both_fields() {
        let report = HealthReport {
            status: HealthStatus::from("throttled".to_string()),
            topology_tier: TopologyTier::from("stale_trunk".to_string()),
            version: "test".to_string(),
            ..Default::default()
        };
        let encoded = serde_cbor::to_vec(&report).unwrap();
        let decoded: HealthReport = serde_cbor::from_slice(&encoded).unwrap();
        assert_eq!(decoded.status.as_str(), "throttled");
        assert_eq!(decoded.topology_tier.as_str(), "stale_trunk");
        assert_eq!(serde_cbor::to_vec(&decoded).unwrap(), encoded);
    }
}
