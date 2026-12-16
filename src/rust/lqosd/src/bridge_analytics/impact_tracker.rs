//! Cold-path 1 Hz rolling Shaping Impact analytics tracker inside `lqosd`.
//!
//! Folds telemetry already collected by `bridge_analytics::refresh_queue_stats`,
//! `BridgeStatsSnapshot`, `CircuitQooSnapshot`, `VirtualLanesTracker`,
//! `STORMGUARD_DEBUG`, and cached `ethernet_caps` advisories — zero edits to
//! `bridge_rs` or packet hot paths.

use super::circuit_qoo::CircuitQooSnapshot;
use super::{
    AcmV2ResolvedSnapshot, BridgeStatsSnapshot, VirtualLanesTrackerSnapshot,
    representative_sojourn_us,
};
use analytics_ipc::{AcmClassification, QdiscDetailRow};
use fxhash::FxHashMap;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};

const FINE_BUCKET_SECS: u64 = 10;
const MAX_FINE_BUCKETS: usize = 90; // 15 minutes at 10s resolution
const MINUTE_BUCKET_SECS: u64 = 60;
const MAX_MINUTE_BUCKETS: usize = 1_440; // 24 hours at 1m resolution
const ROLLING_24H_SECS: u64 = 86_400;
const TOP_SUBSCRIBERS_LIMIT: usize = 25;
const BUSY_PLAN_UTIL_THRESHOLD: f64 = 0.75;

/// Wire order for `QdiscTinRow` in `cake_core`:
/// `[0]=Best Effort, [1]=Bulk, [2]=RT Video, [3]=Voice`.
const WIRE_TIN_BEST_EFFORT: usize = 0;
const WIRE_TIN_BULK: usize = 1;
const WIRE_TIN_VIDEO: usize = 2;
const WIRE_TIN_VOICE: usize = 3;

/// Per-tin CAKE priority protection telemetry (in display priority order:
/// Voice, RT Video, Best Effort, Bulk).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImpactTinSummary {
    pub tin_key: String,
    pub bytes_per_sec: u64,
    pub traffic_share_pct: f32,
    pub sojourn_p50_us: u32,
    pub sojourn_p95_us: u32,
    pub backlog_bytes: u64,
    pub active_circuits: u32,
}

/// Fleet-wide Quality of Outcome (IETF QoO) tier distribution from live scored circuits.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImpactQooDistribution {
    pub excellent: u32, // >= 90
    pub good: u32,      // 70..90
    pub fair: u32,      // 50..70
    pub poor: u32,      // < 50
    pub unscored: u32,
    pub scored_total: u32,
    pub healthy_pct: Option<f32>,
    pub busy_circuits_now: u32,
    pub busy_healthy_now: u32,
    pub busy_circuits_24h: u32,
    pub busy_healthy_24h: u32,
    pub busy_healthy_pct_24h: Option<f32>,
}

/// Fleet-wide ACM Phase-0 bottleneck attribution ("Where Congestion Lives").
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ImpactCongestionAttribution {
    pub local_wifi: u32,
    pub shared_ap: u32,
    pub plan_limit: u32,
    pub healthy: u32,
    pub ambiguous: u32,
    pub unclassified: u32,
}

/// StormGuard layer summary folded from `STORMGUARD_DEBUG`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ImpactStormguardSummary {
    pub enabled: bool,
    pub monitored_sites: u32,
    pub clamped_sites_now: u32,
    pub interventions_24h: u32,
}

/// Ethernet Caps layer summary (cached from advisory JSON).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImpactEthernetCapsSummary {
    pub total_capped: u32,
    pub circuits_capped: u32,
    pub nodes_capped: u32,
    pub ten_m_count: u32,
    pub hundred_m_count: u32,
    pub prevented_overdrive_down_mbps: f64,
}

/// Peak Hour vs. Off-Peak Idle comparison (populated once >= 2h of history exists).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImpactPeakComparison {
    pub peak_window_start_unix: u64,
    pub peak_throughput_bps: u64,
    pub peak_rtt_p90_ms: f32,
    pub peak_sojourn_p95_ms: f32,
    pub idle_rtt_p90_ms: f32,
    pub idle_sojourn_p95_ms: f32,
    pub peak_vs_idle_rtt_delta_ms: f32,
}

/// One row in the "Top Subscribers Protected Right Now" dense table.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImpactSubscriberWinRow {
    pub circuit_id: String,
    pub circuit_name: String,
    pub parent_node: String,
    pub down_bps: u64,
    pub plan_down_bps: u64,
    pub sojourn_p99_us: u32,
    pub ecn_marks_per_sec: u64,
    pub codel_drops_per_sec: u64,
    pub vl_aqm_marks_per_sec: u64,
    pub vl_aqm_drops_per_sec: u64,
    pub vl_active: bool,
    pub vl_delta_saved_us: u32,
    pub vl_before_delta_us: u32,
    pub vl_after_delta_us: u32,
    pub qoo_score: Option<f32>,
    pub acm_class: String,
    pub ethernet_capped: bool,
}

/// One point on the "Flat Latency Under Peak Load" uPlot timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct ImpactHistoryPoint {
    pub unix_secs: u64,
    pub throughput_down_bps: u64,
    pub throughput_up_bps: u64,
    pub rtt_p50_ms: f32,
    pub rtt_p90_ms: f32,
    pub cake_sojourn_p50_ms: f32,
    pub cake_sojourn_p95_ms: f32,
    pub active_protected_circuits: u32,
    pub ecn_marks_per_sec: u64,
    pub codel_drops_per_sec: u64,
    pub overflow_drops_per_sec: u64,
}

/// Full 1 Hz Impact page summary payload.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImpactSummaryData {
    pub observe_mode: bool,
    pub stale: bool,
    pub monitored_circuits: u32,
    pub active_flows: u64,
    pub throughput_down_bps: u64,
    pub throughput_up_bps: u64,
    pub fleet_rtt_p50_ms: f32,
    pub fleet_rtt_p90_ms: f32,
    pub dns_p50_ms: f32,
    pub dns_p90_ms: f32,
    pub cake_sojourn_p50_us: u32,
    pub cake_sojourn_p95_us: u32,
    pub voice_sojourn_p95_us: u32,
    pub video_sojourn_p95_us: u32,
    pub voice_video_sojourn_p95_us: u32,
    pub cake_active_circuits_now: u32,
    pub cake_paced_circuits_24h: u32,
    pub total_protected_circuits_24h: u32,
    pub ecn_marks_per_sec: u64,
    pub codel_drops_per_sec: u64,
    pub overflow_drops_per_sec: u64,
    pub ecn_marks_24h: u64,
    pub codel_drops_24h: u64,
    pub overflow_drops_24h: u64,
    pub zero_loss_ecn_pct_24h: Option<f32>,
    pub overflow_free_pct_24h: Option<f32>,
    pub tins: Vec<ImpactTinSummary>,
    pub qoo: ImpactQooDistribution,
    pub congestion_attribution: ImpactCongestionAttribution,
    pub virtual_lanes_active_now: u32,
    pub virtual_lanes_total_now: u32,
    pub virtual_lanes_enabled: bool,
    pub virtual_lanes_unique_24h: u32,
    pub virtual_lanes_episodes_24h: u32,
    pub virtual_lanes_latency_reduction_pct: Option<f32>,
    pub virtual_lanes_preserved_plan_bps: u64,
    pub stormguard: ImpactStormguardSummary,
    pub ethernet_caps: ImpactEthernetCapsSummary,
    pub peak_comparison: Option<ImpactPeakComparison>,
    pub history_uptime_secs: u64,
    pub top_subscribers: Vec<ImpactSubscriberWinRow>,
}

/// Pre-resolved metadata passed into the pure tracker fold.
#[derive(Clone, Debug, Default)]
pub(crate) struct CircuitMeta {
    pub circuit_name: String,
    pub parent_node: String,
    pub plan_down_bps: u64,
    pub ethernet_capped: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct PrevCircuitCounters {
    ecn_marks: u64,
    codel_drops: u64,
    overflow_drops: u64,
    tin_bytes: [u64; 4],
}

#[derive(Clone, Copy, Debug, Default)]
struct PrevVlCounters {
    aqm_marks: u64,
    aqm_drops: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct BusyCircuitStats {
    last_seen_secs: u64,
    healthy_ticks: u32,
    total_ticks: u32,
}

#[derive(Clone, Debug)]
struct OpenImpactBucket {
    bucket_secs: u64,
    down_bps_sum: u128,
    up_bps_sum: u128,
    ecn_sum: u64,
    codel_sum: u64,
    overflow_sum: u64,
    samples: u32,
    rtt_p50_samples: Vec<f32>,
    rtt_p90_samples: Vec<f32>,
    sojourn_p50_samples: Vec<f32>,
    sojourn_p95_samples: Vec<f32>,
    protected_max: u32,
}

impl OpenImpactBucket {
    fn new(bucket_secs: u64) -> Self {
        Self {
            bucket_secs,
            down_bps_sum: 0,
            up_bps_sum: 0,
            ecn_sum: 0,
            codel_sum: 0,
            overflow_sum: 0,
            samples: 0,
            rtt_p50_samples: Vec::new(),
            rtt_p90_samples: Vec::new(),
            sojourn_p50_samples: Vec::new(),
            sojourn_p95_samples: Vec::new(),
            protected_max: 0,
        }
    }

    fn fold(
        &mut self,
        down_bps: u64,
        up_bps: u64,
        rtt_p50_ms: f32,
        rtt_p90_ms: f32,
        sojourn_p50_ms: f32,
        sojourn_p95_ms: f32,
        protected_now: u32,
        ecn_per_sec: u64,
        codel_per_sec: u64,
        overflow_per_sec: u64,
    ) {
        self.down_bps_sum += u128::from(down_bps);
        self.up_bps_sum += u128::from(up_bps);
        self.ecn_sum = self.ecn_sum.saturating_add(ecn_per_sec);
        self.codel_sum = self.codel_sum.saturating_add(codel_per_sec);
        self.overflow_sum = self.overflow_sum.saturating_add(overflow_per_sec);
        self.samples = self.samples.saturating_add(1);
        if rtt_p50_ms > 0.0 {
            self.rtt_p50_samples.push(rtt_p50_ms);
        }
        if rtt_p90_ms > 0.0 {
            self.rtt_p90_samples.push(rtt_p90_ms);
        }
        if sojourn_p50_ms > 0.0 {
            self.sojourn_p50_samples.push(sojourn_p50_ms);
        }
        if sojourn_p95_ms > 0.0 {
            self.sojourn_p95_samples.push(sojourn_p95_ms);
        }
        self.protected_max = self.protected_max.max(protected_now);
    }

    fn to_point(&self) -> ImpactHistoryPoint {
        let denom = u128::from(self.samples.max(1));
        let sample_count = u64::from(self.samples.max(1));
        ImpactHistoryPoint {
            unix_secs: self.bucket_secs,
            throughput_down_bps: (self.down_bps_sum / denom) as u64,
            throughput_up_bps: (self.up_bps_sum / denom) as u64,
            rtt_p50_ms: percentile_f32(&self.rtt_p50_samples, 50),
            rtt_p90_ms: percentile_f32(&self.rtt_p90_samples, 50),
            cake_sojourn_p50_ms: percentile_f32(&self.sojourn_p50_samples, 50),
            cake_sojourn_p95_ms: percentile_f32(&self.sojourn_p95_samples, 50),
            active_protected_circuits: self.protected_max,
            ecn_marks_per_sec: self.ecn_sum / sample_count,
            codel_drops_per_sec: self.codel_sum / sample_count,
            overflow_drops_per_sec: self.overflow_sum / sample_count,
        }
    }
}

/// 24h rolling AQM totals ring entry (1-minute resolution).
#[derive(Clone, Copy, Debug, Default)]
struct AqmMinuteTotals {
    minute_secs: u64,
    ecn_marks: u64,
    codel_drops: u64,
    overflow_drops: u64,
}

#[derive(Debug, Default)]
pub(crate) struct ImpactTracker {
    started_unix_secs: Option<u64>,
    last_unix_secs: u64,
    prev_by_circuit: HashMap<String, PrevCircuitCounters>,
    prev_by_vl: HashMap<crate::bridge_analytics::virtual_lanes_tracker::VirtualLaneKey, PrevVlCounters>,
    aqm_minutes: VecDeque<AqmMinuteTotals>,
    cake_paced_24h: HashMap<String, u64>,
    busy_circuits_24h: HashMap<String, BusyCircuitStats>,
    stormguard_events_24h: HashMap<(String, bool, u64), u64>, // (site, is_down, attempt_unix_ms) -> seen_secs
    fine_open: Option<OpenImpactBucket>,
    fine_closed: VecDeque<ImpactHistoryPoint>,
    minute_open: Option<OpenImpactBucket>,
    minute_closed: VecDeque<ImpactHistoryPoint>,
    last_summary: ImpactSummaryData,
}

static IMPACT_TRACKER: Lazy<Mutex<ImpactTracker>> =
    Lazy::new(|| Mutex::new(ImpactTracker::default()));

fn percentile_u32(samples: &[u32], pct: usize) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len().saturating_sub(1)) * pct) / 100;
    sorted[idx]
}

fn percentile_f32(samples: &[f32], pct: usize) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f32> = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .collect();
    if sorted.is_empty() {
        return 0.0;
    }
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len().saturating_sub(1)) * pct) / 100;
    sorted[idx]
}

fn delta_counter(cur: u64, prev: u64) -> u64 {
    if cur >= prev {
        cur - prev
    } else {
        // Counter reset after bridge/qdisc rebuild: treat as 0 delta for this tick.
        0
    }
}

fn push_impact_bucket(
    open: &mut Option<OpenImpactBucket>,
    closed: &mut VecDeque<ImpactHistoryPoint>,
    bucket_secs: u64,
    max_buckets: usize,
    down_bps: u64,
    up_bps: u64,
    rtt_p50_ms: f32,
    rtt_p90_ms: f32,
    sojourn_p50_ms: f32,
    sojourn_p95_ms: f32,
    protected_now: u32,
    ecn_per_sec: u64,
    codel_per_sec: u64,
    overflow_per_sec: u64,
) {
    if let Some(current) = open.as_mut() {
        if current.bucket_secs == bucket_secs || bucket_secs < current.bucket_secs {
            current.fold(
                down_bps,
                up_bps,
                rtt_p50_ms,
                rtt_p90_ms,
                sojourn_p50_ms,
                sojourn_p95_ms,
                protected_now,
                ecn_per_sec,
                codel_per_sec,
                overflow_per_sec,
            );
            return;
        }
        closed.push_back(current.to_point());
        while closed.len() > max_buckets {
            closed.pop_front();
        }
    }
    let mut next = OpenImpactBucket::new(bucket_secs);
    next.fold(
        down_bps,
        up_bps,
        rtt_p50_ms,
        rtt_p90_ms,
        sojourn_p50_ms,
        sojourn_p95_ms,
        protected_now,
        ecn_per_sec,
        codel_per_sec,
        overflow_per_sec,
    );
    *open = Some(next);
}

fn acm_class_str(c: AcmClassification) -> &'static str {
    match c {
        AcmClassification::Local => "local",
        AcmClassification::Shared => "shared",
        AcmClassification::OwnQueue => "own_queue",
        AcmClassification::AppLimited => "app_limited",
        AcmClassification::Ambiguous => "ambiguous",
        AcmClassification::Unclassified => "unclassified",
    }
}

fn compute_peak_comparison(
    closed: &VecDeque<ImpactHistoryPoint>,
) -> Option<ImpactPeakComparison> {
    // Require at least 2 hours of closed 1-minute buckets for an honest Peak vs. Idle comparison.
    const WINDOW: usize = 60;
    if closed.len() < WINDOW * 2 {
        return None;
    }

    let pts: Vec<&ImpactHistoryPoint> = closed.iter().collect();
    let mut best_peak: Option<(u128, usize)> = None;
    let mut best_idle: Option<(u128, usize)> = None;

    let mut cur_sum: u128 = pts[..WINDOW]
        .iter()
        .map(|p| u128::from(p.throughput_down_bps) + u128::from(p.throughput_up_bps))
        .sum();

    for start in 0..=(pts.len() - WINDOW) {
        if start > 0 {
            let out_p = pts[start - 1];
            let in_p = pts[start + WINDOW - 1];
            cur_sum = cur_sum
                .saturating_sub(u128::from(out_p.throughput_down_bps) + u128::from(out_p.throughput_up_bps))
                .saturating_add(u128::from(in_p.throughput_down_bps) + u128::from(in_p.throughput_up_bps));
        }
        if cur_sum == 0 {
            continue;
        }
        if best_peak.is_none_or(|(s, _)| cur_sum > s) {
            best_peak = Some((cur_sum, start));
        }
        if best_idle.is_none_or(|(s, _)| cur_sum < s) {
            best_idle = Some((cur_sum, start));
        }
    }

    let (peak_sum, peak_idx) = best_peak?;
    let (_, idle_idx) = best_idle?;
    let peak_slice = &pts[peak_idx..peak_idx + WINDOW];
    let idle_slice = &pts[idle_idx..idle_idx + WINDOW];

    let peak_rtt: Vec<f32> = peak_slice
        .iter()
        .filter(|p| p.rtt_p90_ms > 0.0)
        .map(|p| p.rtt_p90_ms)
        .collect();
    let idle_rtt: Vec<f32> = idle_slice
        .iter()
        .filter(|p| p.rtt_p90_ms > 0.0)
        .map(|p| p.rtt_p90_ms)
        .collect();
    let peak_soj: Vec<f32> = peak_slice
        .iter()
        .filter(|p| p.cake_sojourn_p95_ms > 0.0)
        .map(|p| p.cake_sojourn_p95_ms)
        .collect();
    let idle_soj: Vec<f32> = idle_slice
        .iter()
        .filter(|p| p.cake_sojourn_p95_ms > 0.0)
        .map(|p| p.cake_sojourn_p95_ms)
        .collect();

    let peak_rtt_p90_ms = percentile_f32(&peak_rtt, 50);
    let idle_rtt_p90_ms = percentile_f32(&idle_rtt, 50);
    let peak_sojourn_p95_ms = percentile_f32(&peak_soj, 50);
    let idle_sojourn_p95_ms = percentile_f32(&idle_soj, 50);

    Some(ImpactPeakComparison {
        peak_window_start_unix: peak_slice[0].unix_secs,
        peak_throughput_bps: (peak_sum / WINDOW as u128) as u64,
        peak_rtt_p90_ms,
        peak_sojourn_p95_ms,
        idle_rtt_p90_ms,
        idle_sojourn_p95_ms,
        peak_vs_idle_rtt_delta_ms: peak_rtt_p90_ms - idle_rtt_p90_ms,
    })
}

pub(crate) struct ImpactFoldInput<'a> {
    pub now_unix_secs: u64,
    pub observe_mode: bool,
    pub stale: bool,
    pub qdisc_rows: &'a [(String, &'a QdiscDetailRow)],
    pub bridge_snapshot: &'a BridgeStatsSnapshot,
    pub qoo_snapshot: Option<&'a CircuitQooSnapshot>,
    pub acm_v2_snapshot: Option<&'a AcmV2ResolvedSnapshot>,
    pub vl_tracker: &'a VirtualLanesTrackerSnapshot,
    pub virtual_lanes_enabled: bool,
    pub circuit_meta: &'a FxHashMap<String, CircuitMeta>,
    pub stormguard_entries: &'a [lqos_bus::StormguardDebugEntry],
    pub stormguard_enabled: bool,
    pub ethernet_caps: ImpactEthernetCapsSummary,
}

impl ImpactTracker {
    pub(crate) fn record(&mut self, input: &ImpactFoldInput<'_>) {
        let now = input.now_unix_secs;
        if self.started_unix_secs.is_none() {
            self.started_unix_secs = Some(now);
        }
        self.last_unix_secs = self.last_unix_secs.max(now);
        let cutoff_24h = now.saturating_sub(ROLLING_24H_SECS);

        // Prune 24h rolling maps.
        self.cake_paced_24h.retain(|_, ts| *ts >= cutoff_24h);
        self.busy_circuits_24h
            .retain(|_, stats| stats.last_seen_secs >= cutoff_24h);
        self.stormguard_events_24h.retain(|_, ts| *ts >= cutoff_24h);

        // Map currently active (non-flagged) Virtual Lanes by circuit_id and delta their AQM counters.
        #[derive(Clone, Copy, Default)]
        struct VlCircuitInfo {
            saved_us: u32,
            before_delta_us: u32,
            after_delta_us: u32,
            achieved_down_bps: u64,
            achieved_up_bps: u64,
            aqm_marks_delta: u64,
            aqm_drops_delta: u64,
        }
        let mut vl_by_circuit: FxHashMap<&str, VlCircuitInfo> = FxHashMap::default();
        let mut seen_vl_keys: HashSet<crate::bridge_analytics::virtual_lanes_tracker::VirtualLaneKey> =
            HashSet::new();
        let vl_total_now = input
            .acm_v2_snapshot
            .map_or(0, |s| s.active_lanes.len() as u32);
        if let Some(acm_snap) = input.acm_v2_snapshot {
            for lane in &acm_snap.active_lanes {
                let key = (lane.circuit_id.clone(), lane.direction, lane.lane.lane_epoch);
                seen_vl_keys.insert(key.clone());
                let (vl_marks_d, vl_drops_d) = match self.prev_by_vl.get_mut(&key) {
                    Some(prev) => {
                        let m = delta_counter(lane.lane.aqm_marks, prev.aqm_marks);
                        let d = delta_counter(lane.lane.aqm_drops, prev.aqm_drops);
                        prev.aqm_marks = lane.lane.aqm_marks;
                        prev.aqm_drops = lane.lane.aqm_drops;
                        (m, d)
                    }
                    None => {
                        self.prev_by_vl.insert(
                            key.clone(),
                            PrevVlCounters {
                                aqm_marks: lane.lane.aqm_marks,
                                aqm_drops: lane.lane.aqm_drops,
                            },
                        );
                        (0, 0)
                    }
                };
                if input.vl_tracker.attention_reason_by_key.contains_key(&key) {
                    continue;
                }
                let peak = input
                    .vl_tracker
                    .entry_peak_by_key
                    .get(&key)
                    .copied()
                    .unwrap_or(lane.lane.delta_rtt_us);
                let after = lane.lane.delta_rtt_us;
                let saved = peak.saturating_sub(after);
                let entry = vl_by_circuit.entry(lane.circuit_id.as_str()).or_default();
                if saved >= entry.saved_us {
                    entry.saved_us = saved;
                    entry.before_delta_us = peak;
                    entry.after_delta_us = after;
                }
                match lane.direction {
                    lqos_bus::AcmDirection::Download => {
                        entry.achieved_down_bps =
                            entry.achieved_down_bps.saturating_add(lane.lane.achieved_bps);
                    }
                    lqos_bus::AcmDirection::Upload => {
                        entry.achieved_up_bps =
                            entry.achieved_up_bps.saturating_add(lane.lane.achieved_bps);
                    }
                }
                entry.aqm_marks_delta = entry.aqm_marks_delta.saturating_add(vl_marks_d);
                entry.aqm_drops_delta = entry.aqm_drops_delta.saturating_add(vl_drops_d);
            }
        }
        self.prev_by_vl.retain(|k, _| seen_vl_keys.contains(k));

        // 1. Fold QdiscDetailRows (per-tin CAKE sojourn/bytes + AQM marks/drops + ACM attribution).
        let mut ecn_tick: u64 = 0;
        let mut codel_tick: u64 = 0;
        let mut overflow_tick: u64 = 0;
        let mut cake_active_now: u32 = 0;

        let mut tin_bytes_tick = [0u64; 4];
        let mut tin_backlog = [0u64; 4];
        let mut tin_active_circuits = [0u32; 4];
        let mut tin_sojourn_us: [Vec<u32>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        let mut all_circuit_sojourns_us: Vec<u32> = Vec::new();
        let mut attribution = ImpactCongestionAttribution::default();
        let mut seen_circuits: HashSet<&str> = HashSet::new();

        // Store per-circuit tick metrics for the Top Subscribers leaderboard.
        struct PerCircuitTick<'a> {
            circuit_id: &'a str,
            sojourn_p99_us: u32,
            ecn_delta: u64,
            codel_delta: u64,
            acm_class: &'static str,
        }
        let mut circuit_ticks: Vec<PerCircuitTick<'_>> = Vec::with_capacity(input.qdisc_rows.len());

        for (cid, row) in input.qdisc_rows {
            seen_circuits.insert(cid.as_str());
            let cur_ecn = row.download.aqm_marks.saturating_add(row.upload.aqm_marks);
            let cur_overflow = row
                .download
                .drop_pkts_queue_full
                .saturating_add(row.upload.drop_pkts_queue_full);
            let cur_total_drops = row.download.drop_pkts.saturating_add(row.upload.drop_pkts);
            let cur_codel = cur_total_drops.saturating_sub(cur_overflow);

            let mut cur_tin_bytes = [0u64; 4];
            let mut cur_tin_backlog = [0u64; 4];
            let mut cur_tin_max_soj = [0u32; 4];

            for dir in [&row.download, &row.upload] {
                for (wire_idx, tin) in dir.tins.iter().enumerate().take(4) {
                    cur_tin_bytes[wire_idx] =
                        cur_tin_bytes[wire_idx].saturating_add(tin.sent_bytes);
                    cur_tin_backlog[wire_idx] =
                        cur_tin_backlog[wire_idx].saturating_add(tin.backlog_bytes);
                    tin_backlog[wire_idx] =
                        tin_backlog[wire_idx].saturating_add(tin.backlog_bytes);
                    let soj_us = representative_sojourn_us(tin.sojourn_p99_ns);
                    cur_tin_max_soj[wire_idx] = cur_tin_max_soj[wire_idx].max(soj_us);
                }
            }

            let mut tin_bytes_delta = [0u64; 4];
            let (ecn_d, codel_d, over_d, seeded_prior) = match self.prev_by_circuit.get_mut(cid) {
                Some(prev) => {
                    let e = delta_counter(cur_ecn, prev.ecn_marks);
                    let c = delta_counter(cur_codel, prev.codel_drops);
                    let o = delta_counter(cur_overflow, prev.overflow_drops);
                    for wire_idx in 0..4 {
                        let bd = delta_counter(cur_tin_bytes[wire_idx], prev.tin_bytes[wire_idx]);
                        tin_bytes_delta[wire_idx] = bd;
                        if bd > 0 {
                            tin_bytes_tick[wire_idx] = tin_bytes_tick[wire_idx].saturating_add(bd);
                            tin_active_circuits[wire_idx] += 1;
                        }
                        prev.tin_bytes[wire_idx] = cur_tin_bytes[wire_idx];
                    }
                    prev.ecn_marks = cur_ecn;
                    prev.codel_drops = cur_codel;
                    prev.overflow_drops = cur_overflow;
                    (e, c, o, true)
                }
                None => {
                    // First-poll seed: never fabricate a spike from lifetime cumulative totals.
                    self.prev_by_circuit.insert(
                        cid.clone(),
                        PrevCircuitCounters {
                            ecn_marks: cur_ecn,
                            codel_drops: cur_codel,
                            overflow_drops: cur_overflow,
                            tin_bytes: cur_tin_bytes,
                        },
                    );
                    (0, 0, 0, false)
                }
            };

            let mut circuit_active_max_sojourn_us: u32 = 0;
            for wire_idx in 0..4 {
                let soj_us = cur_tin_max_soj[wire_idx];
                // Gate per-tin sojourn sampling to tins carrying traffic this tick (or with
                // active backlog) once seeded, so idle circuits don't pollute live queue percentiles.
                let tin_active = !seeded_prior
                    || tin_bytes_delta[wire_idx] > 0
                    || cur_tin_backlog[wire_idx] > 0;
                if soj_us > 0 && tin_active {
                    tin_sojourn_us[wire_idx].push(soj_us);
                    circuit_active_max_sojourn_us = circuit_active_max_sojourn_us.max(soj_us);
                }
            }

            // Prefer the Best Effort tin for fleet queue delay rather than taking the
            // worst-case max across Bulk + all tins.
            let be_active = !seeded_prior
                || tin_bytes_delta[WIRE_TIN_BEST_EFFORT] > 0
                || cur_tin_backlog[WIRE_TIN_BEST_EFFORT] > 0;
            let circuit_fleet_sojourn_us =
                if be_active && cur_tin_max_soj[WIRE_TIN_BEST_EFFORT] > 0 {
                    cur_tin_max_soj[WIRE_TIN_BEST_EFFORT]
                } else {
                    circuit_active_max_sojourn_us
                };

            ecn_tick = ecn_tick.saturating_add(ecn_d);
            codel_tick = codel_tick.saturating_add(codel_d);
            overflow_tick = overflow_tick.saturating_add(over_d);

            if ecn_d > 0 || codel_d > 0 {
                cake_active_now += 1;
                self.cake_paced_24h.insert(cid.clone(), now);
            }
            if circuit_fleet_sojourn_us > 0 {
                all_circuit_sojourns_us.push(circuit_fleet_sojourn_us);
            }

            let cls = row
                .acm
                .as_deref()
                .map(|a| a.class)
                .unwrap_or(AcmClassification::Unclassified);
            match cls {
                AcmClassification::Local => attribution.local_wifi += 1,
                AcmClassification::Shared => attribution.shared_ap += 1,
                AcmClassification::OwnQueue => attribution.plan_limit += 1,
                AcmClassification::AppLimited => attribution.healthy += 1,
                AcmClassification::Ambiguous => attribution.ambiguous += 1,
                AcmClassification::Unclassified => attribution.unclassified += 1,
            }

            circuit_ticks.push(PerCircuitTick {
                circuit_id: cid.as_str(),
                sojourn_p99_us: circuit_fleet_sojourn_us,
                ecn_delta: ecn_d,
                codel_delta: codel_d,
                acm_class: acm_class_str(cls),
            });
        }

        // Drop stale circuit counter entries no longer in the bridge snapshot.
        self.prev_by_circuit
            .retain(|k, _| seen_circuits.contains(k.as_str()));

        // Fold 1-minute rolling AQM totals for 24h counters.
        let minute_secs = (now / MINUTE_BUCKET_SECS) * MINUTE_BUCKET_SECS;
        if let Some(back) = self.aqm_minutes.back_mut()
            && back.minute_secs == minute_secs
        {
            back.ecn_marks = back.ecn_marks.saturating_add(ecn_tick);
            back.codel_drops = back.codel_drops.saturating_add(codel_tick);
            back.overflow_drops = back.overflow_drops.saturating_add(overflow_tick);
        } else {
            self.aqm_minutes.push_back(AqmMinuteTotals {
                minute_secs,
                ecn_marks: ecn_tick,
                codel_drops: codel_tick,
                overflow_drops: overflow_tick,
            });
        }
        while let Some(front) = self.aqm_minutes.front() {
            if front.minute_secs < cutoff_24h || self.aqm_minutes.len() > MAX_MINUTE_BUCKETS + 1 {
                self.aqm_minutes.pop_front();
            } else {
                break;
            }
        }

        let mut ecn_24h: u64 = 0;
        let mut codel_24h: u64 = 0;
        let mut overflow_24h: u64 = 0;
        for m in &self.aqm_minutes {
            ecn_24h = ecn_24h.saturating_add(m.ecn_marks);
            codel_24h = codel_24h.saturating_add(m.codel_drops);
            overflow_24h = overflow_24h.saturating_add(m.overflow_drops);
        }
        let total_aqm_24h = ecn_24h.saturating_add(codel_24h).saturating_add(overflow_24h);
        let zero_loss_ecn_pct_24h = if total_aqm_24h > 0 {
            Some((ecn_24h as f64 / total_aqm_24h as f64 * 100.0) as f32)
        } else {
            None
        };
        let overflow_free_pct_24h = if input.observe_mode {
            None
        } else if total_aqm_24h > 0 {
            Some(
                ((total_aqm_24h.saturating_sub(overflow_24h) as f64 / total_aqm_24h as f64) * 100.0)
                    as f32,
            )
        } else if !self.cake_paced_24h.is_empty() || !vl_by_circuit.is_empty() {
            Some(100.0)
        } else {
            None
        };

        // 2. Build DiffServ4 4-tin display summary in priority order: Voice, RT Video, Best Effort, Bulk.
        let total_tin_bytes: u64 = tin_bytes_tick.iter().copied().sum();
        let display_order: [(&str, usize); 4] = [
            ("voice", WIRE_TIN_VOICE),
            ("video", WIRE_TIN_VIDEO),
            ("best_effort", WIRE_TIN_BEST_EFFORT),
            ("bulk", WIRE_TIN_BULK),
        ];
        let tins: Vec<ImpactTinSummary> = display_order
            .iter()
            .map(|&(key, wire_idx)| {
                let bps = tin_bytes_tick[wire_idx].saturating_mul(8);
                let share = if total_tin_bytes > 0 {
                    (tin_bytes_tick[wire_idx] as f64 / total_tin_bytes as f64 * 100.0) as f32
                } else {
                    0.0
                };
                ImpactTinSummary {
                    tin_key: key.to_string(),
                    bytes_per_sec: bps,
                    traffic_share_pct: share,
                    sojourn_p50_us: percentile_u32(&tin_sojourn_us[wire_idx], 50),
                    sojourn_p95_us: percentile_u32(&tin_sojourn_us[wire_idx], 95),
                    backlog_bytes: tin_backlog[wire_idx],
                    active_circuits: tin_active_circuits[wire_idx],
                }
            })
            .collect();

        // 3. Fold QoO distribution + Busy-Circuit QoO conditioning.
        let mut qoo_dist = ImpactQooDistribution::default();
        let mut qoo_by_circuit: FxHashMap<&str, f32> = FxHashMap::default();
        let monitored_circuits = input
            .bridge_snapshot
            .by_circuit_id
            .len()
            .max(input.qdisc_rows.len()) as u32;

        if let Some(qoo_snap) = input.qoo_snapshot {
            for (cid, blocks) in &qoo_snap.by_circuit {
                let vals = blocks.current_values();
                let score = match (vals.down, vals.up) {
                    (Some(d), Some(u)) => Some(d.min(u)),
                    (Some(d), None) => Some(d),
                    (None, Some(u)) => Some(u),
                    (None, None) => None,
                };
                if let Some(s) = score {
                    qoo_by_circuit.insert(cid.as_str(), s);
                    qoo_dist.scored_total += 1;
                    if s >= 90.0 {
                        qoo_dist.excellent += 1;
                    } else if s >= 70.0 {
                        qoo_dist.good += 1;
                    } else if s >= 50.0 {
                        qoo_dist.fair += 1;
                    } else {
                        qoo_dist.poor += 1;
                    }
                }
            }
        }
        qoo_dist.unscored = monitored_circuits.saturating_sub(qoo_dist.scored_total);
        if qoo_dist.scored_total > 0 {
            let healthy = qoo_dist.excellent + qoo_dist.good;
            qoo_dist.healthy_pct = Some((healthy as f32 / qoo_dist.scored_total as f32) * 100.0);
        }

        // Condition QoO on currently busy / saturated circuits.
        let mut busy_now = 0u32;
        let mut busy_healthy_now = 0u32;
        for (cid, row) in &input.bridge_snapshot.by_circuit_id {
            let down_bps = row.bytes_per_second.get_down().saturating_mul(8);
            let plan_down_bps = input
                .circuit_meta
                .get(cid)
                .map(|m| m.plan_down_bps)
                .unwrap_or(0);
            let is_saturated = plan_down_bps > 0
                && (down_bps as f64) >= (plan_down_bps as f64 * BUSY_PLAN_UTIL_THRESHOLD);
            let is_vl = vl_by_circuit.contains_key(cid.as_str());
            let is_cake_paced = self.cake_paced_24h.get(cid).is_some_and(|&ts| ts == now);
            if is_saturated || is_vl || is_cake_paced {
                if let Some(&score) = qoo_by_circuit.get(cid.as_str()) {
                    busy_now += 1;
                    let healthy = score >= 70.0;
                    if healthy {
                        busy_healthy_now += 1;
                    }
                    self.busy_circuits_24h
                        .entry(cid.clone())
                        .and_modify(|stats| {
                            stats.last_seen_secs = now;
                            stats.total_ticks = stats.total_ticks.saturating_add(1);
                            if healthy {
                                stats.healthy_ticks = stats.healthy_ticks.saturating_add(1);
                            }
                        })
                        .or_insert(BusyCircuitStats {
                            last_seen_secs: now,
                            healthy_ticks: u32::from(healthy),
                            total_ticks: 1,
                        });
                }
            }
        }
        qoo_dist.busy_circuits_now = busy_now;
        qoo_dist.busy_healthy_now = busy_healthy_now;
        qoo_dist.busy_circuits_24h = self.busy_circuits_24h.len() as u32;
        qoo_dist.busy_healthy_24h = self
            .busy_circuits_24h
            .values()
            .filter(|stats| stats.healthy_ticks.saturating_mul(2) >= stats.total_ticks)
            .count() as u32;
        if qoo_dist.busy_circuits_24h > 0 {
            qoo_dist.busy_healthy_pct_24h =
                Some((qoo_dist.busy_healthy_24h as f32 / qoo_dist.busy_circuits_24h as f32) * 100.0);
        }

        // 4. Fleet RTT p50/p90 from live flows (true per-flow RTT samples in µs).
        let mut rtt_samples_ms: Vec<f32> = Vec::new();
        for flow in &input.bridge_snapshot.active_flows {
            if let Some(&us) = flow.rtt_samples_down_us.last()
                && us > 0
            {
                rtt_samples_ms.push(us as f32 / 1000.0);
            }
        }
        let fleet_rtt_p50_ms = percentile_f32(&rtt_samples_ms, 50);
        let fleet_rtt_p90_ms = percentile_f32(&rtt_samples_ms, 90);

        let cake_sojourn_p50_us = percentile_u32(&all_circuit_sojourns_us, 50);
        let cake_sojourn_p95_us = percentile_u32(&all_circuit_sojourns_us, 95);
        let voice_sojourn_p95_us = tins.first().map_or(0, |t| t.sojourn_p95_us);
        let video_sojourn_p95_us = tins.get(1).map_or(0, |t| t.sojourn_p95_us);
        // Align the hero Voice & Video KPI with the DiffServ4 Voice p95 badge (falling back to Video).
        let voice_video_sojourn_p95_us = if voice_sojourn_p95_us > 0 {
            voice_sojourn_p95_us
        } else {
            video_sojourn_p95_us
        };

        // 5. StormGuard folding.
        let mut clamped_sites_now = 0u32;
        for entry in input.stormguard_entries {
            let down_clamped =
                entry.download.max_mbps > 0 && entry.download.queue_mbps < entry.download.max_mbps;
            let up_clamped =
                entry.upload.max_mbps > 0 && entry.upload.queue_mbps < entry.upload.max_mbps;
            if down_clamped || up_clamped {
                clamped_sites_now += 1;
            }
            for (is_down, dir) in [(true, &entry.download), (false, &entry.upload)] {
                if dir.last_attempt_outcome.as_deref() == Some("applied")
                    && let Some(ts_ms) = dir.last_attempt_unix_ms
                    && ts_ms > 0
                {
                    let ts_secs = ts_ms / 1_000;
                    if ts_secs >= cutoff_24h {
                        self.stormguard_events_24h
                            .insert((entry.site.clone(), is_down, ts_ms), ts_secs);
                    }
                }
            }
        }
        let stormguard = ImpactStormguardSummary {
            enabled: input.stormguard_enabled,
            monitored_sites: input.stormguard_entries.len() as u32,
            clamped_sites_now,
            interventions_24h: self.stormguard_events_24h.len() as u32,
        };

        // 6. Combined unique protected circuits (CAKE AQM + non-flagged Virtual Lanes).
        let vl_active_now = input.acm_v2_snapshot.map_or(0, |s| {
            s.active_lanes
                .iter()
                .filter(|lane| {
                    !input
                        .vl_tracker
                        .attention_reason_by_key
                        .contains_key(&(lane.circuit_id.clone(), lane.direction, lane.lane.lane_epoch))
                })
                .count() as u32
        });
        let active_protected_now = cake_active_now.max(vl_active_now);
        let total_protected_circuits_24h = self
            .cake_paced_24h
            .len()
            .max(input.vl_tracker.impact.unique_circuits_24h as usize)
            as u32;

        // 7. Build Top Subscribers Protected Right Now leaderboard.
        const ACTIVE_FLOW_MIN_BPS: u64 = 500_000;
        let mut top_rows: Vec<(u64, ImpactSubscriberWinRow)> = Vec::new();
        for ct in circuit_ticks {
            let vl_info = vl_by_circuit.get(ct.circuit_id).copied();
            let vl_active = vl_info.is_some();
            let vl_aqm_marks = vl_info.map_or(0, |v| v.aqm_marks_delta);
            let vl_aqm_drops = vl_info.map_or(0, |v| v.aqm_drops_delta);
            let vl_aqm_total = vl_aqm_marks.saturating_add(vl_aqm_drops);
            let meta = input.circuit_meta.get(ct.circuit_id);
            let eth_capped = meta.is_some_and(|m| m.ethernet_capped);
            let live_row = input.bridge_snapshot.by_circuit_id.get(ct.circuit_id);
            let vl_achieved_down_bps = vl_info.map_or(0, |v| v.achieved_down_bps);
            let vl_achieved_up_bps = vl_info.map_or(0, |v| v.achieved_up_bps);
            let down_bps = live_row
                .map(|r| r.bytes_per_second.get_down().saturating_mul(8))
                .unwrap_or(0)
                .max(vl_achieved_down_bps);
            let up_bps = live_row
                .map(|r| r.bytes_per_second.get_up().saturating_mul(8))
                .unwrap_or(0)
                .max(vl_achieved_up_bps);
            let plan_down_bps = meta.map(|m| m.plan_down_bps).unwrap_or(0);
            let is_active_help =
                vl_active || ct.ecn_delta > 0 || ct.codel_delta > 0 || (eth_capped && down_bps > 0);
            if !is_active_help {
                continue;
            }
            // De-rank idle/trickle circuits (< 500 Kbps with zero active AQM pacing)
            // below actively flowing circuits so live protection wins lead the table.
            let is_actively_flowing = down_bps >= ACTIVE_FLOW_MIN_BPS
                || up_bps >= ACTIVE_FLOW_MIN_BPS
                || ct.ecn_delta > 0
                || ct.codel_delta > 0
                || vl_aqm_total > 0;
            let active_tier: u64 = if is_actively_flowing { 10_000_000 } else { 0 };
            let qoo_score = qoo_by_circuit.get(ct.circuit_id).copied();
            let qoo_bonus: u64 = qoo_score
                .map_or(0, |s| (s.clamp(0.0, 100.0) as u64).saturating_mul(500));
            let vl_saved_us = vl_info.map_or(0, |v| v.saved_us);
            let score: u64 = active_tier
                + (if vl_active { 1_000_000 } else { 0 })
                + u64::from(vl_saved_us).min(2_000_000)
                + ct.ecn_delta.saturating_mul(250)
                + ct.codel_delta.saturating_mul(200)
                + vl_aqm_total.saturating_mul(200)
                + (down_bps / 50_000).min(1_000_000)
                + qoo_bonus;
            top_rows.push((
                score,
                ImpactSubscriberWinRow {
                    circuit_id: ct.circuit_id.to_string(),
                    circuit_name: meta
                        .map(|m| m.circuit_name.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| ct.circuit_id.to_string()),
                    parent_node: meta.map(|m| m.parent_node.clone()).unwrap_or_default(),
                    down_bps,
                    plan_down_bps,
                    sojourn_p99_us: ct.sojourn_p99_us,
                    ecn_marks_per_sec: ct.ecn_delta,
                    codel_drops_per_sec: ct.codel_delta,
                    vl_aqm_marks_per_sec: vl_aqm_marks,
                    vl_aqm_drops_per_sec: vl_aqm_drops,
                    vl_active,
                    vl_delta_saved_us: vl_saved_us,
                    vl_before_delta_us: vl_info.map_or(0, |v| v.before_delta_us),
                    vl_after_delta_us: vl_info.map_or(0, |v| v.after_delta_us),
                    qoo_score,
                    acm_class: ct.acm_class.to_string(),
                    ethernet_capped: eth_capped,
                },
            ));
        }
        top_rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.circuit_name.cmp(&b.1.circuit_name)));
        let top_subscribers: Vec<ImpactSubscriberWinRow> = top_rows
            .into_iter()
            .take(TOP_SUBSCRIBERS_LIMIT)
            .map(|(_, row)| row)
            .collect();

        // 8. Push wall-clock history points.
        let down_bps = input
            .bridge_snapshot
            .bridge_shaped_bytes_per_second
            .get_down()
            .saturating_mul(8);
        let up_bps = input
            .bridge_snapshot
            .bridge_shaped_bytes_per_second
            .get_up()
            .saturating_mul(8);
        let sojourn_p50_ms = cake_sojourn_p50_us as f32 / 1000.0;
        let sojourn_p95_ms = cake_sojourn_p95_us as f32 / 1000.0;

        let fine_bucket = (now / FINE_BUCKET_SECS) * FINE_BUCKET_SECS;
        push_impact_bucket(
            &mut self.fine_open,
            &mut self.fine_closed,
            fine_bucket,
            MAX_FINE_BUCKETS,
            down_bps,
            up_bps,
            fleet_rtt_p50_ms,
            fleet_rtt_p90_ms,
            sojourn_p50_ms,
            sojourn_p95_ms,
            active_protected_now,
            ecn_tick,
            codel_tick,
            overflow_tick,
        );
        push_impact_bucket(
            &mut self.minute_open,
            &mut self.minute_closed,
            minute_secs,
            MAX_MINUTE_BUCKETS,
            down_bps,
            up_bps,
            fleet_rtt_p50_ms,
            fleet_rtt_p90_ms,
            sojourn_p50_ms,
            sojourn_p95_ms,
            active_protected_now,
            ecn_tick,
            codel_tick,
            overflow_tick,
        );

        let peak_comparison = compute_peak_comparison(&self.minute_closed);
        let history_uptime_secs = self
            .started_unix_secs
            .map(|s| now.saturating_sub(s))
            .unwrap_or(0);

        self.last_summary = ImpactSummaryData {
            observe_mode: input.observe_mode,
            stale: input.stale,
            monitored_circuits,
            active_flows: input.bridge_snapshot.active_flow_count,
            throughput_down_bps: down_bps,
            throughput_up_bps: up_bps,
            fleet_rtt_p50_ms,
            fleet_rtt_p90_ms,
            dns_p50_ms: input.bridge_snapshot.dns.p50_ms.unwrap_or(0.0) as f32,
            dns_p90_ms: input.bridge_snapshot.dns.p90_ms.unwrap_or(0.0) as f32,
            cake_sojourn_p50_us,
            cake_sojourn_p95_us,
            voice_sojourn_p95_us,
            video_sojourn_p95_us,
            voice_video_sojourn_p95_us,
            cake_active_circuits_now: cake_active_now,
            cake_paced_circuits_24h: self.cake_paced_24h.len() as u32,
            total_protected_circuits_24h,
            ecn_marks_per_sec: ecn_tick,
            codel_drops_per_sec: codel_tick,
            overflow_drops_per_sec: overflow_tick,
            ecn_marks_24h: ecn_24h,
            codel_drops_24h: codel_24h,
            overflow_drops_24h: overflow_24h,
            zero_loss_ecn_pct_24h,
            overflow_free_pct_24h,
            tins,
            qoo: qoo_dist,
            congestion_attribution: attribution,
            virtual_lanes_active_now: vl_active_now,
            virtual_lanes_total_now: vl_total_now,
            virtual_lanes_enabled: input.virtual_lanes_enabled,
            virtual_lanes_unique_24h: input.vl_tracker.impact.unique_circuits_24h,
            virtual_lanes_episodes_24h: input.vl_tracker.impact.episodes_24h,
            virtual_lanes_latency_reduction_pct: input.vl_tracker.impact.latency_reduction_pct,
            virtual_lanes_preserved_plan_bps: input.vl_tracker.impact.preserved_plan_bps,
            stormguard,
            ethernet_caps: input.ethernet_caps.clone(),
            peak_comparison,
            history_uptime_secs,
            top_subscribers,
        };
    }

    pub(crate) fn summary(&self) -> ImpactSummaryData {
        self.last_summary.clone()
    }

    pub(crate) fn history(&self, window_mins: u32) -> Vec<ImpactHistoryPoint> {
        let clamped = window_mins.clamp(1, 1_440);
        let cutoff = self.last_unix_secs.saturating_sub(u64::from(clamped) * 60);
        let (closed, open) = if clamped <= 15 {
            (&self.fine_closed, &self.fine_open)
        } else {
            (&self.minute_closed, &self.minute_open)
        };
        let mut out: Vec<ImpactHistoryPoint> = closed
            .iter()
            .copied()
            .filter(|pt| pt.unix_secs >= cutoff)
            .collect();
        if let Some(cur) = open {
            let pt = cur.to_point();
            if pt.unix_secs >= cutoff {
                out.push(pt);
            }
        }
        out
    }
}

pub(crate) fn record_impact_tick(input: &ImpactFoldInput<'_>) {
    IMPACT_TRACKER.lock().record(input);
}

/// Returns the latest 1 Hz Shaping Impact fleet summary.
pub fn impact_summary_snapshot() -> ImpactSummaryData {
    IMPACT_TRACKER.lock().summary()
}

/// Returns rolling Shaping Impact timeline points (`<=15m` at 10s, `>15m` at 1m).
pub fn impact_history(window_mins: u32) -> Vec<ImpactHistoryPoint> {
    IMPACT_TRACKER.lock().history(window_mins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use analytics_ipc::{AcmCircuitRow, QdiscDirectionRow, QdiscTinRow};

    fn make_qdisc(
        ecn: u64,
        drops: u64,
        overflow: u64,
        be_bytes: u64,
        bulk_bytes: u64,
        video_bytes: u64,
        voice_bytes: u64,
        voice_soj_ns: u64,
        bulk_soj_ns: u64,
        class: AcmClassification,
    ) -> QdiscDetailRow {
        QdiscDetailRow {
            slot_id: 1,
            download: QdiscDirectionRow {
                // Wire order: [0]=Best Effort, [1]=Bulk, [2]=Video, [3]=Voice
                tins: vec![
                    QdiscTinRow { tin: 0, sent_bytes: be_bytes, backlog_bytes: 2_000, sojourn_p99_ns: 3_000_000, ..Default::default() },
                    QdiscTinRow { tin: 1, sent_bytes: bulk_bytes, backlog_bytes: 8_000, sojourn_p99_ns: bulk_soj_ns, ..Default::default() },
                    QdiscTinRow { tin: 2, sent_bytes: video_bytes, backlog_bytes: 500, sojourn_p99_ns: 1_500_000, ..Default::default() },
                    QdiscTinRow { tin: 3, sent_bytes: voice_bytes, backlog_bytes: 0, sojourn_p99_ns: voice_soj_ns, ..Default::default() },
                ],
                drop_pkts: drops,
                drop_pkts_queue_full: overflow,
                aqm_marks: ecn,
                ..Default::default()
            },
            upload: QdiscDirectionRow::default(),
            rtt_histogram: Default::default(),
            acm: Some(Box::new(AcmCircuitRow {
                class,
                ..Default::default()
            })),
        }
    }

    #[test]
    fn first_poll_seeds_cumulative_counters_without_false_spike_and_maps_wire_tin_order() {
        let mut tracker = ImpactTracker::default();
        let snap = BridgeStatsSnapshot::default();
        let vl = VirtualLanesTrackerSnapshot::default();
        let mut meta = FxHashMap::default();
        meta.insert(
            "c1".to_string(),
            CircuitMeta {
                circuit_name: "Alice".to_string(),
                parent_node: "AP-1".to_string(),
                plan_down_bps: 100_000_000,
                ethernet_capped: false,
            },
        );

        let q0 = make_qdisc(1000, 500, 10, 10_000, 50_000, 5_000, 1_000, 800_000, 12_000_000, AcmClassification::Local);
        let rows0 = vec![("c1".to_string(), &q0)];
        tracker.record(&ImpactFoldInput {
            now_unix_secs: 1_700_000_000,
            observe_mode: false,
            stale: false,
            qdisc_rows: &rows0,
            bridge_snapshot: &snap,
            qoo_snapshot: None,
            acm_v2_snapshot: None,
            vl_tracker: &vl,
            virtual_lanes_enabled: true,
            circuit_meta: &meta,
            stormguard_entries: &[],
            stormguard_enabled: false,
            ethernet_caps: ImpactEthernetCapsSummary::default(),
        });
        let s0 = tracker.summary();
        assert_eq!(s0.ecn_marks_per_sec, 0, "first poll must seed without fabricating delta");
        assert_eq!(s0.codel_drops_per_sec, 0);
        assert_eq!(s0.congestion_attribution.local_wifi, 1);

        // Second tick: +80 ECN marks, +20 total drops (2 overflow -> 18 CoDel drops)
        let q1 = make_qdisc(1080, 520, 12, 20_000, 90_000, 10_000, 2_000, 700_000, 11_000_000, AcmClassification::Local);
        let rows1 = vec![("c1".to_string(), &q1)];
        tracker.record(&ImpactFoldInput {
            now_unix_secs: 1_700_000_001,
            observe_mode: false,
            stale: false,
            qdisc_rows: &rows1,
            bridge_snapshot: &snap,
            qoo_snapshot: None,
            acm_v2_snapshot: None,
            vl_tracker: &vl,
            virtual_lanes_enabled: true,
            circuit_meta: &meta,
            stormguard_entries: &[],
            stormguard_enabled: false,
            ethernet_caps: ImpactEthernetCapsSummary::default(),
        });
        let s1 = tracker.summary();
        assert_eq!(s1.ecn_marks_per_sec, 80);
        assert_eq!(s1.codel_drops_per_sec, 18);
        assert_eq!(s1.overflow_drops_per_sec, 2);
        let ecn_pct = s1.zero_loss_ecn_pct_24h.expect("ecn pct");
        assert!((ecn_pct - 80.0).abs() < 0.01);
        // Display tin order must be [voice, video, best_effort, bulk]
        assert_eq!(s1.tins[0].tin_key, "voice");
        assert_eq!(s1.tins[0].sojourn_p95_us, 700);
        assert_eq!(s1.tins[0].bytes_per_sec, 1_000 * 8);
        assert_eq!(s1.tins[3].tin_key, "bulk");
        assert_eq!(s1.tins[3].sojourn_p95_us, 11_000);
        assert_eq!(s1.tins[3].bytes_per_sec, 40_000 * 8);
        assert_eq!(s1.top_subscribers.len(), 1);
        assert_eq!(s1.top_subscribers[0].circuit_name, "Alice");
    }

    #[test]
    fn counter_reset_produces_zero_delta_and_peak_comparison_requires_two_hours() {
        assert_eq!(delta_counter(5, 100), 0);
        assert_eq!(delta_counter(120, 100), 20);

        let mut ring = VecDeque::new();
        for m in 0..90u64 {
            ring.push_back(ImpactHistoryPoint {
                unix_secs: 1_700_000_000 + m * 60,
                throughput_down_bps: 100_000_000,
                rtt_p90_ms: 15.0,
                ..Default::default()
            });
        }
        assert!(compute_peak_comparison(&ring).is_none(), "< 2h must return None");

        for m in 90..180u64 {
            ring.push_back(ImpactHistoryPoint {
                unix_secs: 1_700_000_000 + m * 60,
                throughput_down_bps: 500_000_000,
                rtt_p90_ms: 21.0,
                cake_sojourn_p95_ms: 3.5,
                ..Default::default()
            });
        }
        let cmp = compute_peak_comparison(&ring).expect("3h should yield peak vs idle");
        assert_eq!(cmp.peak_throughput_bps, 500_000_000);
        assert!((cmp.peak_vs_idle_rtt_delta_ms - 6.0).abs() < 0.01);
    }

    #[test]
    fn flagged_virtual_lane_is_excluded_from_impact_protected_wins() {
        use crate::bridge_analytics::{AcmV2ResolvedLane, AcmV2ResolvedSnapshot, VirtualLanesTrackerSnapshot};
        use lqos_bus::{AcmVirtualLaneSample, AcmVirtualLaneState};
        use std::collections::HashMap;

        let mut tracker = ImpactTracker::default();
        let q_healthy = make_qdisc(0, 0, 0, 10_000, 10_000, 10_000, 10_000, 1_000_000, 2_000_000, AcmClassification::Local);
        let q_flagged = make_qdisc(0, 0, 0, 10_000, 10_000, 10_000, 10_000, 1_000_000, 2_000_000, AcmClassification::Local);
        let rows = vec![
            ("c-healthy".to_string(), &q_healthy),
            ("c-flagged".to_string(), &q_flagged),
        ];
        let snap = BridgeStatsSnapshot::default();
        let mut meta = FxHashMap::default();
        meta.insert(
            "c-healthy".to_string(),
            CircuitMeta {
                circuit_name: "Healthy Home".to_string(),
                parent_node: "AP-1".to_string(),
                plan_down_bps: 500_000_000,
                ethernet_capped: false,
            },
        );
        meta.insert(
            "c-flagged".to_string(),
            CircuitMeta {
                circuit_name: "Distressed NAT".to_string(),
                parent_node: "AP-1".to_string(),
                plan_down_bps: 1_000_000_000,
                ethernet_capped: false,
            },
        );
        let acm_snap = AcmV2ResolvedSnapshot {
            enabled: true,
            active_lanes: vec![
                AcmV2ResolvedLane {
                    bridge_circuit_id: 1,
                    direction: lqos_bus::AcmDirection::Download,
                    circuit_id: "c-healthy".to_string(),
                    circuit_name: "Healthy Home".to_string(),
                    parent_node: "AP-1".to_string(),
                    reason: "LocalMultiFlowSiblingFlow".to_string(),
                    member_flow_hashes: vec![],
                    lane: AcmVirtualLaneSample {
                        lane_epoch: 10,
                        state: AcmVirtualLaneState::Hold,
                        lane_rate_bps: 25_000_000,
                        plan_rate_bps: 500_000_000,
                        delta_rtt_us: 10_000,
                        ..Default::default()
                    },
                },
                AcmV2ResolvedLane {
                    bridge_circuit_id: 2,
                    direction: lqos_bus::AcmDirection::Download,
                    circuit_id: "c-flagged".to_string(),
                    circuit_name: "Distressed NAT".to_string(),
                    parent_node: "AP-1".to_string(),
                    reason: "LocalMultiFlowSiblingFlow".to_string(),
                    member_flow_hashes: vec![],
                    lane: AcmVirtualLaneSample {
                        lane_epoch: 20,
                        state: AcmVirtualLaneState::Hold,
                        lane_rate_bps: 20_000_000,
                        plan_rate_bps: 1_000_000_000,
                        delta_rtt_us: 40_000,
                        overflow_drops: 500,
                        ..Default::default()
                    },
                },
            ],
            ..Default::default()
        };
        let mut entry_peaks = HashMap::new();
        entry_peaks.insert(
            ("c-healthy".to_string(), lqos_bus::AcmDirection::Download, 10),
            100_000,
        );
        entry_peaks.insert(
            ("c-flagged".to_string(), lqos_bus::AcmDirection::Download, 20),
            120_000,
        );
        let mut attn = HashMap::new();
        attn.insert(
            ("c-flagged".to_string(), lqos_bus::AcmDirection::Download, 20),
            "overflow_drops".to_string(),
        );
        let vl = VirtualLanesTrackerSnapshot {
            entry_peak_by_key: entry_peaks,
            active_secs_by_key: HashMap::new(),
            attention_reason_by_key: attn,
            flagged_lanes_now: 1,
            impact: Default::default(),
        };
        tracker.record(&ImpactFoldInput {
            now_unix_secs: 1_700_000_000,
            observe_mode: false,
            stale: false,
            qdisc_rows: &rows,
            bridge_snapshot: &snap,
            qoo_snapshot: None,
            acm_v2_snapshot: Some(&acm_snap),
            vl_tracker: &vl,
            virtual_lanes_enabled: true,
            circuit_meta: &meta,
            stormguard_entries: &[],
            stormguard_enabled: false,
            ethernet_caps: ImpactEthernetCapsSummary::default(),
        });
        let s = tracker.summary();
        assert_eq!(s.virtual_lanes_active_now, 1);
        assert_eq!(s.virtual_lanes_total_now, 2);
        assert_eq!(s.top_subscribers.len(), 1);
        assert_eq!(s.top_subscribers[0].circuit_id, "c-healthy");
        assert_eq!(s.top_subscribers[0].vl_delta_saved_us, 90_000);
        assert_eq!(s.top_subscribers[0].vl_before_delta_us, 100_000);
        assert_eq!(s.top_subscribers[0].vl_after_delta_us, 10_000);
    }

    #[test]
    fn representative_sojourn_removes_all_bucket_edge_bias_but_keeps_exact_values() {
        assert_eq!(representative_sojourn_us(0), 0);
        // Every cake histogram upper edge (2^(bin+1)-1), including small bins,
        // maps to the 0.75 * upper representative estimate.
        assert_eq!(representative_sojourn_us(131_071), 98); // 131071 ns edge -> 98 us
        assert_eq!(representative_sojourn_us((1 << 25) - 1), 25_165);
        assert_eq!(representative_sojourn_us((1 << 28) - 1), 201_326);
        // Exact/non-edge durations pass through unchanged.
        assert_eq!(representative_sojourn_us(800_000), 800);
        assert_eq!(representative_sojourn_us(11_000_000), 11_000);
    }

    #[test]
    fn vl_aqm_deltas_and_active_traffic_ranking_prioritize_flowing_subscribers() {
        use crate::bridge_analytics::{
            AcmV2ResolvedLane, AcmV2ResolvedSnapshot, VirtualLanesTrackerSnapshot,
        };
        use lqos_bus::{AcmVirtualLaneSample, AcmVirtualLaneState};
        use lqos_utils::units::DownUpOrder;
        use std::collections::HashMap;

        let mut tracker = ImpactTracker::default();
        let q_idle = make_qdisc(0, 0, 0, 1_000, 0, 0, 0, 1_000_000, 0, AcmClassification::Local);
        let q_busy = make_qdisc(0, 0, 0, 1_000, 0, 0, 0, 1_000_000, 0, AcmClassification::Local);
        let rows = vec![("c-idle".to_string(), &q_idle), ("c-busy".to_string(), &q_busy)];
        let mut snap = BridgeStatsSnapshot::default();
        snap.by_circuit_id.insert(
            "c-idle".to_string(),
            crate::bridge_analytics::translate::CircuitLiveRow {
                bytes_per_second: DownUpOrder::new(500, 0), // 4 kbps idle trickle
                ..Default::default()
            },
        );
        snap.by_circuit_id.insert(
            "c-busy".to_string(),
            crate::bridge_analytics::translate::CircuitLiveRow {
                bytes_per_second: DownUpOrder::new(5_000_000, 0), // 40 Mbps active
                ..Default::default()
            },
        );
        let mut meta = FxHashMap::default();
        meta.insert(
            "c-idle".to_string(),
            CircuitMeta {
                circuit_name: "Idle Trickle".to_string(),
                parent_node: "AP-1".to_string(),
                plan_down_bps: 100_000_000,
                ethernet_capped: false,
            },
        );
        meta.insert(
            "c-busy".to_string(),
            CircuitMeta {
                circuit_name: "Active Streamer".to_string(),
                parent_node: "AP-1".to_string(),
                plan_down_bps: 100_000_000,
                ethernet_capped: false,
            },
        );
        let make_acm = |marks: u64, drops: u64| AcmV2ResolvedSnapshot {
            enabled: true,
            active_lanes: vec![
                AcmV2ResolvedLane {
                    bridge_circuit_id: 1,
                    direction: lqos_bus::AcmDirection::Download,
                    circuit_id: "c-idle".to_string(),
                    circuit_name: "Idle Trickle".to_string(),
                    parent_node: "AP-1".to_string(),
                    reason: "LocalSingleFlow".to_string(),
                    member_flow_hashes: vec![],
                    lane: AcmVirtualLaneSample {
                        lane_epoch: 1,
                        state: AcmVirtualLaneState::Hold,
                        delta_rtt_us: 10_000,
                        ..Default::default()
                    },
                },
                AcmV2ResolvedLane {
                    bridge_circuit_id: 2,
                    direction: lqos_bus::AcmDirection::Download,
                    circuit_id: "c-busy".to_string(),
                    circuit_name: "Active Streamer".to_string(),
                    parent_node: "AP-1".to_string(),
                    reason: "LocalSingleFlow".to_string(),
                    member_flow_hashes: vec![],
                    lane: AcmVirtualLaneSample {
                        lane_epoch: 2,
                        state: AcmVirtualLaneState::Hold,
                        delta_rtt_us: 12_000,
                        aqm_marks: marks,
                        aqm_drops: drops,
                        ..Default::default()
                    },
                },
            ],
            ..Default::default()
        };
        let mut entry_peaks = HashMap::new();
        entry_peaks.insert(
            ("c-idle".to_string(), lqos_bus::AcmDirection::Download, 1),
            300_000,
        );
        entry_peaks.insert(
            ("c-busy".to_string(), lqos_bus::AcmDirection::Download, 2),
            112_000,
        );
        let vl = VirtualLanesTrackerSnapshot {
            entry_peak_by_key: entry_peaks,
            ..Default::default()
        };

        // Tick 1 seeds VL counters with 0 delta; Tick 2 emits +7 marks / +3 drops.
        for (ts, m, d) in [(1_700_000_000, 100, 50), (1_700_000_001, 107, 53)] {
            let acm = make_acm(m, d);
            tracker.record(&ImpactFoldInput {
                now_unix_secs: ts,
                observe_mode: false,
                stale: false,
                qdisc_rows: &rows,
                bridge_snapshot: &snap,
                qoo_snapshot: None,
                acm_v2_snapshot: Some(&acm),
                vl_tracker: &vl,
                virtual_lanes_enabled: true,
                circuit_meta: &meta,
                stormguard_entries: &[],
                stormguard_enabled: false,
                ethernet_caps: ImpactEthernetCapsSummary::default(),
            });
        }
        let s = tracker.summary();
        assert_eq!(s.top_subscribers.len(), 2);
        assert_eq!(
            s.top_subscribers[0].circuit_id, "c-busy",
            "actively flowing subscriber must outrank idle trickle even with smaller saved delta"
        );
        assert_eq!(s.top_subscribers[0].vl_aqm_marks_per_sec, 7);
        assert_eq!(s.top_subscribers[0].vl_aqm_drops_per_sec, 3);
        assert_eq!(s.overflow_free_pct_24h, Some(100.0));
    }

    #[test]
    fn vl_achieved_bps_lifts_active_virtual_lane_throughput_and_ranking() {
        use crate::bridge_analytics::{
            AcmV2ResolvedLane, AcmV2ResolvedSnapshot, VirtualLanesTrackerSnapshot,
        };
        use lqos_bus::{AcmVirtualLaneSample, AcmVirtualLaneState};
        use lqos_utils::units::DownUpOrder;
        use std::collections::HashMap;

        let mut tracker = ImpactTracker::default();
        let q_vl = make_qdisc(0, 0, 0, 1_000, 0, 0, 0, 1_000_000, 0, AcmClassification::Local);
        let q_cake = make_qdisc(0, 1, 0, 1_000, 0, 0, 0, 1_000_000, 0, AcmClassification::OwnQueue);
        let rows = vec![("c-vl".to_string(), &q_vl), ("c-cake".to_string(), &q_cake)];
        let mut snap = BridgeStatsSnapshot::default();
        snap.by_circuit_id.insert(
            "c-vl".to_string(),
            crate::bridge_analytics::translate::CircuitLiveRow {
                bytes_per_second: DownUpOrder::new(1_875, 0), // 15 Kbps non-VL residual
                ..Default::default()
            },
        );
        snap.by_circuit_id.insert(
            "c-cake".to_string(),
            crate::bridge_analytics::translate::CircuitLiveRow {
                bytes_per_second: DownUpOrder::new(200_000, 0), // 1.6 Mbps
                ..Default::default()
            },
        );
        let mut meta = FxHashMap::default();
        meta.insert(
            "c-vl".to_string(),
            CircuitMeta {
                circuit_name: "Active VL Subscriber".to_string(),
                parent_node: "AP-1".to_string(),
                plan_down_bps: 230_000_000,
                ethernet_capped: false,
            },
        );
        meta.insert(
            "c-cake".to_string(),
            CircuitMeta {
                circuit_name: "Light CAKE Subscriber".to_string(),
                parent_node: "AP-1".to_string(),
                plan_down_bps: 115_000_000,
                ethernet_capped: false,
            },
        );
        let acm = AcmV2ResolvedSnapshot {
            enabled: true,
            active_lanes: vec![AcmV2ResolvedLane {
                bridge_circuit_id: 10,
                direction: lqos_bus::AcmDirection::Download,
                circuit_id: "c-vl".to_string(),
                circuit_name: "Active VL Subscriber".to_string(),
                parent_node: "AP-1".to_string(),
                reason: "LocalSingleFlow".to_string(),
                member_flow_hashes: vec![],
                lane: AcmVirtualLaneSample {
                    lane_epoch: 5,
                    state: AcmVirtualLaneState::Probe,
                    delta_rtt_us: 10_000,
                    achieved_bps: 117_500_000,
                    ..Default::default()
                },
            }],
            ..Default::default()
        };
        let mut entry_peaks = HashMap::new();
        entry_peaks.insert(
            ("c-vl".to_string(), lqos_bus::AcmDirection::Download, 5),
            240_000,
        );
        let vl = VirtualLanesTrackerSnapshot {
            entry_peak_by_key: entry_peaks,
            ..Default::default()
        };

        // Tick 1 seeds; Tick 2 exercises +1 CoDel drop on c-cake vs active VL achieved_bps.
        let q_cake_t2 =
            make_qdisc(0, 2, 0, 1_000, 0, 0, 0, 1_000_000, 0, AcmClassification::OwnQueue);
        let rows_t2 = vec![
            ("c-vl".to_string(), &q_vl),
            ("c-cake".to_string(), &q_cake_t2),
        ];
        for (ts, r) in [(1_700_000_000, &rows), (1_700_000_001, &rows_t2)] {
            tracker.record(&ImpactFoldInput {
                now_unix_secs: ts,
                observe_mode: false,
                stale: false,
                qdisc_rows: r,
                bridge_snapshot: &snap,
                qoo_snapshot: None,
                acm_v2_snapshot: Some(&acm),
                vl_tracker: &vl,
                virtual_lanes_enabled: true,
                circuit_meta: &meta,
                stormguard_entries: &[],
                stormguard_enabled: false,
                ethernet_caps: ImpactEthernetCapsSummary::default(),
            });
        }
        let s = tracker.summary();
        assert_eq!(s.top_subscribers.len(), 2);
        assert_eq!(s.top_subscribers[0].circuit_id, "c-vl");
        assert_eq!(s.top_subscribers[0].down_bps, 117_500_000);
    }
}
