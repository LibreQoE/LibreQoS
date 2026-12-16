//! Cold-path 1 Hz rolling analytics tracker for Virtual Lanes (ACM v2).
//!
//! Runs exclusively inside `lqosd` on the existing 1 Hz `bridge_analytics` poll
//! (zero hot-path / `bridge_rs` involvement). Tracks:
//! - Per-episode `entry_peak_delta_us` captured during the initial entry/drain
//!   window of each `(circuit_id, lane_epoch)` so before/after latency
//!   improvement is strictly measured from live telemetry.
//! - Rolling 24-hour unique protected circuits, bottleneck episodes, and
//!   AP/OLT shared-congestion veto nodes.
//! - Bounded time-series history for the Virtual Lanes uPlot chart:
//!   - 10-second resolution for the last 15 minutes (max 90 buckets)
//!   - 1-minute resolution for the last 24 hours (max 1,440 buckets)

use super::AcmV2ResolvedSnapshot;
use lqos_bus::AcmVirtualLaneState;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};

const ENTRY_CAPTURE_WINDOW_SECS: u64 = 5;
const FINE_BUCKET_SECS: u64 = 10;
const MAX_FINE_BUCKETS: usize = 90; // 15 minutes at 10s resolution
const MINUTE_BUCKET_SECS: u64 = 60;
const MAX_MINUTE_BUCKETS: usize = 1_440; // 24 hours at 1m resolution
const ROLLING_24H_SECS: u64 = 86_400;
const ACTIVE_EPISODE_STALE_SECS: u64 = 15;
const ATTENTION_OVERFLOW_DROPS_THRESHOLD: u64 = 100;
const ATTENTION_LOW_RATIO_PCT: u128 = 15;
const ATTENTION_LOW_RATIO_MIN_SECS: u64 = 600;
const ATTENTION_LOW_RATIO_MIN_OVERFLOW_DROPS: u64 = 10;
const ATTENTION_LONG_PINNED_MIN_SECS: u64 = 1_800;
const ATTENTION_DISTRESS_DELTA_US: u32 = 25_000;

/// Single-source health classifier for an active Virtual Lane.
///
/// Requires corroborating distress (`delta_rtt_us >= 25 ms` or overflow drops)
/// on low-ratio lanes so healthy 25–35 Mbps 2.4 GHz Wi-Fi streams on 500M–1G
/// fiber circuits are never falsely flagged.
pub(crate) fn lane_attention_reason(
    lane: &lqos_bus::AcmVirtualLaneSample,
    active_secs: u64,
) -> Option<&'static str> {
    if lane.overflow_drops >= ATTENTION_OVERFLOW_DROPS_THRESHOLD {
        return Some("overflow_drops");
    }
    if lane.plan_rate_bps > 0
        && u128::from(lane.lane_rate_bps) * 100
            < u128::from(lane.plan_rate_bps) * ATTENTION_LOW_RATIO_PCT
        && active_secs >= ATTENTION_LOW_RATIO_MIN_SECS
        && (lane.delta_rtt_us >= ATTENTION_DISTRESS_DELTA_US
            || lane.overflow_drops >= ATTENTION_LOW_RATIO_MIN_OVERFLOW_DROPS)
    {
        return Some("low_ratio");
    }
    if active_secs >= ATTENTION_LONG_PINNED_MIN_SECS
        && lane.delta_rtt_us >= ATTENTION_DISTRESS_DELTA_US
    {
        return Some("long_pinned");
    }
    None
}

/// One time-series point for the Virtual Lanes history chart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct VirtualLaneHistoryPoint {
    pub unix_secs: u64,
    pub active_lanes_max: u32,
    pub median_entry_delta_us: u32,
    pub median_current_delta_us: u32,
    pub shared_veto_nodes: u32,
}

/// Fleet-wide Virtual Lanes impact counters attached to `AcmV2SummaryData`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct VirtualLanesImpactSummary {
    pub median_entry_delta_us: u32,
    pub median_current_delta_us: u32,
    pub latency_reduction_pct: Option<f32>,
    pub unique_circuits_24h: u32,
    pub episodes_24h: u32,
    pub preserved_plan_bps: u64,
    pub shared_veto_nodes_24h: u32,
    pub history_uptime_secs: u64,
}

/// Composite per-lane tracker key `(circuit_id, direction, lane_epoch)` so
/// simultaneous Download and Upload lanes on one circuit never collide.
pub type VirtualLaneKey = (String, lqos_bus::AcmDirection, u64);

/// Combined read view returned by [`virtual_lanes_impact_snapshot`].
#[derive(Clone, Debug, Default)]
pub struct VirtualLanesTrackerSnapshot {
    pub entry_peak_by_key: HashMap<VirtualLaneKey, u32>,
    pub active_secs_by_key: HashMap<VirtualLaneKey, u64>,
    pub attention_reason_by_key: HashMap<VirtualLaneKey, String>,
    pub flagged_lanes_now: u32,
    pub impact: VirtualLanesImpactSummary,
}

#[derive(Clone, Debug)]
struct ActiveEpisode {
    first_seen_secs: u64,
    last_seen_secs: u64,
    entry_peak_delta_us: u32,
}

#[derive(Clone, Debug)]
struct OpenBucket {
    bucket_secs: u64,
    active_lanes_max: u32,
    shared_veto_nodes_max: u32,
    entry_delta_samples: Vec<u32>,
    current_delta_samples: Vec<u32>,
}

impl OpenBucket {
    fn new(bucket_secs: u64) -> Self {
        Self {
            bucket_secs,
            active_lanes_max: 0,
            shared_veto_nodes_max: 0,
            entry_delta_samples: Vec::new(),
            current_delta_samples: Vec::new(),
        }
    }

    fn fold(
        &mut self,
        active_lanes: u32,
        shared_veto_nodes: u32,
        median_entry_delta_us: u32,
        median_current_delta_us: u32,
    ) {
        self.active_lanes_max = self.active_lanes_max.max(active_lanes);
        self.shared_veto_nodes_max = self.shared_veto_nodes_max.max(shared_veto_nodes);
        if active_lanes > 0 {
            if median_entry_delta_us > 0 {
                self.entry_delta_samples.push(median_entry_delta_us);
            }
            if median_current_delta_us > 0 {
                self.current_delta_samples.push(median_current_delta_us);
            }
        }
    }

    fn to_point(&self) -> VirtualLaneHistoryPoint {
        VirtualLaneHistoryPoint {
            unix_secs: self.bucket_secs,
            active_lanes_max: self.active_lanes_max,
            median_entry_delta_us: median_u32(&self.entry_delta_samples),
            median_current_delta_us: median_u32(&self.current_delta_samples),
            shared_veto_nodes: self.shared_veto_nodes_max,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct VirtualLanesTracker {
    started_unix_secs: Option<u64>,
    last_unix_secs: u64,
    active_episodes: HashMap<VirtualLaneKey, ActiveEpisode>,
    recent_episodes: VecDeque<(u64, String)>,
    recent_shared_veto_nodes: HashMap<String, u64>,
    fine_open: Option<OpenBucket>,
    fine_closed: VecDeque<VirtualLaneHistoryPoint>,
    minute_open: Option<OpenBucket>,
    minute_closed: VecDeque<VirtualLaneHistoryPoint>,
    last_snapshot: VirtualLanesTrackerSnapshot,
}

static TRACKER: Lazy<Mutex<VirtualLanesTracker>> =
    Lazy::new(|| Mutex::new(VirtualLanesTracker::default()));

fn median_u32(samples: &[u32]) -> u32 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        ((u64::from(sorted[mid - 1]) + u64::from(sorted[mid])) / 2) as u32
    }
}

fn push_bucket_sample(
    open: &mut Option<OpenBucket>,
    closed: &mut VecDeque<VirtualLaneHistoryPoint>,
    bucket_secs: u64,
    max_buckets: usize,
    active_lanes: u32,
    shared_veto_nodes: u32,
    median_entry_delta_us: u32,
    median_current_delta_us: u32,
) {
    if let Some(current) = open.as_mut() {
        if current.bucket_secs == bucket_secs {
            current.fold(
                active_lanes,
                shared_veto_nodes,
                median_entry_delta_us,
                median_current_delta_us,
            );
            return;
        }
        if bucket_secs < current.bucket_secs {
            // Monotonicity guard if wall clock steps backwards.
            current.fold(
                active_lanes,
                shared_veto_nodes,
                median_entry_delta_us,
                median_current_delta_us,
            );
            return;
        }
        closed.push_back(current.to_point());
        while closed.len() > max_buckets {
            closed.pop_front();
        }
    }
    let mut next = OpenBucket::new(bucket_secs);
    next.fold(
        active_lanes,
        shared_veto_nodes,
        median_entry_delta_us,
        median_current_delta_us,
    );
    *open = Some(next);
}

impl VirtualLanesTracker {
    pub(crate) fn record(&mut self, now_unix_secs: u64, snapshot: Option<&AcmV2ResolvedSnapshot>) {
        if self.started_unix_secs.is_none() {
            self.started_unix_secs = Some(now_unix_secs);
        }
        self.last_unix_secs = self.last_unix_secs.max(now_unix_secs);
        let cutoff_24h = now_unix_secs.saturating_sub(ROLLING_24H_SECS);

        // Prune 24h rolling episode list and shared veto node map.
        while let Some((ts, _)) = self.recent_episodes.front() {
            if *ts < cutoff_24h {
                self.recent_episodes.pop_front();
            } else {
                break;
            }
        }
        self.recent_shared_veto_nodes
            .retain(|_, last_seen| *last_seen >= cutoff_24h);

        let mut seen_keys: HashSet<VirtualLaneKey> = HashSet::new();
        let mut entry_peaks_now: Vec<u32> = Vec::new();
        let mut current_deltas_now: Vec<u32> = Vec::new();
        let mut preserved_plan_bps: u64 = 0;
        let mut active_count: u32 = 0;
        let mut shared_veto_now: u32 = 0;
        let mut flagged_lanes_now: u32 = 0;
        let mut entry_peak_by_key: HashMap<VirtualLaneKey, u32> = HashMap::new();
        let mut active_secs_by_key: HashMap<VirtualLaneKey, u64> = HashMap::new();
        let mut attention_reason_by_key: HashMap<VirtualLaneKey, String> = HashMap::new();

        if let Some(snap) = snapshot {
            active_count = snap.active_lanes.len() as u32;
            shared_veto_now = snap.shared_nodes.len() as u32;

            for node in &snap.shared_nodes {
                let key = if !node.node_name.trim().is_empty() {
                    node.node_name.clone()
                } else {
                    format!("#{}", node.node_id)
                };
                self.recent_shared_veto_nodes.insert(key, now_unix_secs);
            }

            for row in &snap.active_lanes {
                let key = (row.circuit_id.clone(), row.direction, row.lane.lane_epoch);
                seen_keys.insert(key.clone());
                let delta_us = row.lane.delta_rtt_us;
                preserved_plan_bps = preserved_plan_bps.saturating_add(row.lane.plan_rate_bps);

                let (peak, first_seen_secs) = match self.active_episodes.get_mut(&key) {
                    Some(ep) => {
                        ep.last_seen_secs = now_unix_secs;
                        let in_entry_window = now_unix_secs.saturating_sub(ep.first_seen_secs)
                            <= ENTRY_CAPTURE_WINDOW_SECS
                            || matches!(
                                row.lane.state,
                                AcmVirtualLaneState::Entry | AcmVirtualLaneState::Drain
                            );
                        if in_entry_window && delta_us > ep.entry_peak_delta_us {
                            ep.entry_peak_delta_us = delta_us;
                        }
                        (ep.entry_peak_delta_us, ep.first_seen_secs)
                    }
                    None => {
                        self.active_episodes.insert(
                            key.clone(),
                            ActiveEpisode {
                                first_seen_secs: now_unix_secs,
                                last_seen_secs: now_unix_secs,
                                entry_peak_delta_us: delta_us,
                            },
                        );
                        self.recent_episodes
                            .push_back((now_unix_secs, row.circuit_id.clone()));
                        (delta_us, now_unix_secs)
                    }
                };

                let active_secs = now_unix_secs.saturating_sub(first_seen_secs);
                entry_peak_by_key.insert(key.clone(), peak);
                active_secs_by_key.insert(key.clone(), active_secs);

                if let Some(reason) = lane_attention_reason(&row.lane, active_secs) {
                    attention_reason_by_key.insert(key, reason.to_string());
                    flagged_lanes_now = flagged_lanes_now.saturating_add(1);
                } else {
                    if peak > 0 {
                        entry_peaks_now.push(peak);
                    }
                    if delta_us > 0 {
                        current_deltas_now.push(delta_us);
                    }
                }
            }
        }

        // Drop episodes that have disappeared for longer than the brief grace window.
        let stale_cutoff = now_unix_secs.saturating_sub(ACTIVE_EPISODE_STALE_SECS);
        self.active_episodes
            .retain(|k, ep| seen_keys.contains(k) || ep.last_seen_secs >= stale_cutoff);

        let median_entry_delta_us = median_u32(&entry_peaks_now);
        let median_current_delta_us = median_u32(&current_deltas_now);
        let latency_reduction_pct = if median_entry_delta_us > 0
            && median_entry_delta_us > median_current_delta_us
        {
            let saved = (median_entry_delta_us - median_current_delta_us) as f32;
            Some((saved / median_entry_delta_us as f32) * 100.0)
        } else {
            None
        };

        let fine_bucket_secs = (now_unix_secs / FINE_BUCKET_SECS) * FINE_BUCKET_SECS;
        push_bucket_sample(
            &mut self.fine_open,
            &mut self.fine_closed,
            fine_bucket_secs,
            MAX_FINE_BUCKETS,
            active_count,
            shared_veto_now,
            median_entry_delta_us,
            median_current_delta_us,
        );

        let minute_bucket_secs = (now_unix_secs / MINUTE_BUCKET_SECS) * MINUTE_BUCKET_SECS;
        push_bucket_sample(
            &mut self.minute_open,
            &mut self.minute_closed,
            minute_bucket_secs,
            MAX_MINUTE_BUCKETS,
            active_count,
            shared_veto_now,
            median_entry_delta_us,
            median_current_delta_us,
        );

        let unique_circuits_24h = self
            .recent_episodes
            .iter()
            .map(|(_, id)| id.as_str())
            .collect::<HashSet<_>>()
            .len() as u32;
        let history_uptime_secs = self
            .started_unix_secs
            .map(|start| now_unix_secs.saturating_sub(start))
            .unwrap_or(0);

        self.last_snapshot = VirtualLanesTrackerSnapshot {
            entry_peak_by_key,
            active_secs_by_key,
            attention_reason_by_key,
            flagged_lanes_now,
            impact: VirtualLanesImpactSummary {
                median_entry_delta_us,
                median_current_delta_us,
                latency_reduction_pct,
                unique_circuits_24h,
                episodes_24h: self.recent_episodes.len() as u32,
                preserved_plan_bps,
                shared_veto_nodes_24h: self.recent_shared_veto_nodes.len() as u32,
                history_uptime_secs,
            },
        };
    }

    pub(crate) fn snapshot(&self) -> VirtualLanesTrackerSnapshot {
        self.last_snapshot.clone()
    }

    pub(crate) fn history(&self, window_mins: u32) -> Vec<VirtualLaneHistoryPoint> {
        let clamped_mins = window_mins.clamp(1, 1_440);
        let cutoff = self
            .last_unix_secs
            .saturating_sub(u64::from(clamped_mins) * 60);

        let (closed, open) = if clamped_mins <= 15 {
            (&self.fine_closed, &self.fine_open)
        } else {
            (&self.minute_closed, &self.minute_open)
        };

        let mut out: Vec<VirtualLaneHistoryPoint> = closed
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

/// Folds one 1 Hz `AcmV2ResolvedSnapshot` into the process-wide rolling tracker.
pub(crate) fn record_snapshot(now_unix_secs: u64, snapshot: Option<&AcmV2ResolvedSnapshot>) {
    TRACKER.lock().record(now_unix_secs, snapshot);
}

/// Returns the latest fleet-wide Virtual Lanes impact counters and per-lane
/// measured `entry_peak_delta_us` map.
pub fn virtual_lanes_impact_snapshot() -> VirtualLanesTrackerSnapshot {
    TRACKER.lock().snapshot()
}

/// Returns rolling Virtual Lanes history points for the requested window
/// (`15` uses 10s buckets; `60` or `1440` uses 1-minute buckets).
pub fn virtual_lanes_history(window_mins: u32) -> Vec<VirtualLaneHistoryPoint> {
    TRACKER.lock().history(window_mins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_analytics::{AcmV2ResolvedLane, AcmV2ResolvedSharedNode};
    use lqos_bus::AcmVirtualLaneSample;

    fn make_lane(
        circuit_id: &str,
        lane_epoch: u64,
        state: AcmVirtualLaneState,
        delta_rtt_us: u32,
        plan_rate_bps: u64,
    ) -> AcmV2ResolvedLane {
        make_lane_dir(
            circuit_id,
            lqos_bus::AcmDirection::Download,
            lane_epoch,
            state,
            delta_rtt_us,
            plan_rate_bps,
        )
    }

    fn make_lane_dir(
        circuit_id: &str,
        direction: lqos_bus::AcmDirection,
        lane_epoch: u64,
        state: AcmVirtualLaneState,
        delta_rtt_us: u32,
        plan_rate_bps: u64,
    ) -> AcmV2ResolvedLane {
        AcmV2ResolvedLane {
            bridge_circuit_id: 1,
            direction,
            circuit_id: circuit_id.to_string(),
            circuit_name: format!("Name {circuit_id}"),
            parent_node: "AP-North".to_string(),
            reason: "LocalMultiFlowSiblingFlow".to_string(),
            member_flow_hashes: Vec::new(),
            lane: AcmVirtualLaneSample {
                direction,
                lane_epoch,
                state,
                lane_rate_bps: 20_000_000,
                plan_rate_bps,
                achieved_bps: 18_000_000,
                base_rtt_us: 12_000,
                delta_rtt_us,
                member_flows: 3,
                ..Default::default()
            },
        }
    }

    #[test]
    fn empty_snapshot_produces_honest_zeros_and_no_reduction() {
        let mut tracker = VirtualLanesTracker::default();
        tracker.record(1_700_000_000, None);
        let snap = tracker.snapshot();
        assert_eq!(snap.impact.median_entry_delta_us, 0);
        assert_eq!(snap.impact.median_current_delta_us, 0);
        assert_eq!(snap.impact.latency_reduction_pct, None);
        assert_eq!(snap.impact.unique_circuits_24h, 0);
        assert_eq!(snap.impact.episodes_24h, 0);
        assert_eq!(snap.impact.preserved_plan_bps, 0);
        assert_eq!(snap.impact.shared_veto_nodes_24h, 0);
    }

    #[test]
    fn captures_entry_peak_and_computes_measured_latency_reduction() {
        let mut tracker = VirtualLanesTracker::default();
        let t0 = 1_700_000_000;

        // Tick 0: Entry at 100ms delta
        tracker.record(
            t0,
            Some(&AcmV2ResolvedSnapshot {
                enabled: true,
                tracked_dirs: 50,
                monitored_circuits: 50,
                shared_node_signals: 0,
                active_lanes: vec![make_lane(
                    "c1",
                    1,
                    AcmVirtualLaneState::Entry,
                    100_000,
                    200_000_000,
                )],
                shared_nodes: vec![],
            }),
        );

        // Tick 2: Drain peaks higher at 120ms delta (within 5s capture window)
        tracker.record(
            t0 + 2,
            Some(&AcmV2ResolvedSnapshot {
                enabled: true,
                tracked_dirs: 50,
                monitored_circuits: 50,
                shared_node_signals: 0,
                active_lanes: vec![make_lane(
                    "c1",
                    1,
                    AcmVirtualLaneState::Drain,
                    120_000,
                    200_000_000,
                )],
                shared_nodes: vec![],
            }),
        );

        // Tick 12: Stabilized in Hold at 24ms delta -> 80% reduction from 120ms peak
        tracker.record(
            t0 + 12,
            Some(&AcmV2ResolvedSnapshot {
                enabled: true,
                tracked_dirs: 50,
                monitored_circuits: 50,
                shared_node_signals: 1,
                active_lanes: vec![make_lane(
                    "c1",
                    1,
                    AcmVirtualLaneState::Hold,
                    24_000,
                    200_000_000,
                )],
                shared_nodes: vec![AcmV2ResolvedSharedNode {
                    node_id: 7,
                    direction: lqos_bus::AcmDirection::Download,
                    node_name: "AP-West-1".to_string(),
                    signals: 3,
                }],
            }),
        );

        let snap = tracker.snapshot();
        assert_eq!(
            snap.entry_peak_by_key
                .get(&("c1".to_string(), lqos_bus::AcmDirection::Download, 1)),
            Some(&120_000)
        );
        assert_eq!(snap.impact.median_entry_delta_us, 120_000);
        assert_eq!(snap.impact.median_current_delta_us, 24_000);
        let pct = snap.impact.latency_reduction_pct.expect("measured reduction");
        assert!((pct - 80.0).abs() < 0.01, "expected 80%, got {pct}");
        assert_eq!(snap.impact.unique_circuits_24h, 1);
        assert_eq!(snap.impact.episodes_24h, 1);
        assert_eq!(snap.impact.preserved_plan_bps, 200_000_000);
        assert_eq!(snap.impact.shared_veto_nodes_24h, 1);
    }

    #[test]
    fn tracks_distinct_circuits_episodes_and_24h_eviction() {
        let mut tracker = VirtualLanesTracker::default();
        let t0 = 1_700_000_000;

        // Episode 1 on c1
        tracker.record(
            t0,
            Some(&AcmV2ResolvedSnapshot {
                enabled: true,
                active_lanes: vec![make_lane(
                    "c1",
                    1,
                    AcmVirtualLaneState::Hold,
                    50_000,
                    100_000_000,
                )],
                shared_nodes: vec![AcmV2ResolvedSharedNode {
                    node_id: 1,
                    direction: lqos_bus::AcmDirection::Download,
                    node_name: "AP-Old".to_string(),
                    signals: 2,
                }],
                ..Default::default()
            }),
        );

        // Episode 2 on c1 (new lane_epoch) + Episode 1 on c2
        tracker.record(
            t0 + 120,
            Some(&AcmV2ResolvedSnapshot {
                enabled: true,
                active_lanes: vec![
                    make_lane("c1", 2, AcmVirtualLaneState::Hold, 40_000, 100_000_000),
                    make_lane("c2", 1, AcmVirtualLaneState::Probe, 30_000, 300_000_000),
                ],
                shared_nodes: vec![],
                ..Default::default()
            }),
        );

        let mid = tracker.snapshot();
        assert_eq!(mid.impact.unique_circuits_24h, 2);
        assert_eq!(mid.impact.episodes_24h, 3);
        assert_eq!(mid.impact.preserved_plan_bps, 400_000_000);
        assert_eq!(mid.impact.shared_veto_nodes_24h, 1);

        // Advance > 24h past t0 (but still within 24h of t0 + 120)
        tracker.record(t0 + ROLLING_24H_SECS + 60, None);
        let after = tracker.snapshot();
        assert_eq!(after.impact.unique_circuits_24h, 2);
        assert_eq!(after.impact.episodes_24h, 2);
        assert_eq!(after.impact.shared_veto_nodes_24h, 0);
    }

    #[test]
    fn history_windows_respect_resolution_and_ring_caps() {
        let mut tracker = VirtualLanesTracker::default();
        let t0 = 1_700_000_000;
        // Feed 1,500 minutes (25 hours) -> minute ring caps at 1,440 closed + 1 open
        for m in 0..1_500u64 {
            tracker.record(
                t0 + m * 60,
                Some(&AcmV2ResolvedSnapshot {
                    enabled: true,
                    active_lanes: vec![make_lane(
                        "c1",
                        1,
                        AcmVirtualLaneState::Hold,
                        20_000,
                        100_000_000,
                    )],
                    ..Default::default()
                }),
            );
        }
        let h24 = tracker.history(1_440);
        assert!(h24.len() <= MAX_MINUTE_BUCKETS + 1);
        assert!(h24.len() >= 1_439);

        let h1 = tracker.history(60);
        assert!(h1.len() <= 62);
        assert!(h1.len() >= 59);

        // Fine 10s buckets for 15m window
        let t_fine = t0 + 1_500 * 60;
        for step in 0..12u64 {
            tracker.record(t_fine + step * 10, None);
        }
        let h15 = tracker.history(15);
        assert!(h15.len() >= 12);
        assert!(h15.len() <= MAX_FINE_BUCKETS + 1);
    }

    #[test]
    fn attention_classifier_ignores_healthy_low_ratio_and_excludes_distressed_from_reduction() {
        // Healthy 25 Mbps 2.4 GHz Wi-Fi stream on a 500 Mbps fiber plan (5% < 15%), active 20 min,
        // controlled delta_rtt = 6ms, overflow = 0 -> MUST NOT be flagged!
        let mut healthy = make_lane("healthy-wifi", 1, AcmVirtualLaneState::Hold, 6_000, 500_000_000);
        healthy.lane.lane_rate_bps = 25_000_000;
        healthy.lane.overflow_drops = 0;
        assert_eq!(lane_attention_reason(&healthy.lane, 1_200), None);

        // Distressed commercial NAT: 21 Mbps on 1000 Mbps plan (2.1% < 15%), active 15 min,
        // delta_rtt = 45ms -> flagged "low_ratio" (or "overflow_drops" if overflow >= 100).
        let mut distressed = make_lane("comm-nat", 2, AcmVirtualLaneState::Hold, 45_000, 1_000_000_000);
        distressed.lane.lane_rate_bps = 21_000_000;
        distressed.lane.overflow_drops = 20;
        assert_eq!(lane_attention_reason(&distressed.lane, 900), Some("low_ratio"));

        distressed.lane.overflow_drops = 150;
        assert_eq!(
            lane_attention_reason(&distressed.lane, 30),
            Some("overflow_drops")
        );

        // Long pinned >= 30 min with >= 25ms standing queue -> "long_pinned"
        let mut pinned = make_lane("pinned", 3, AcmVirtualLaneState::Hold, 30_000, 100_000_000);
        pinned.lane.lane_rate_bps = 40_000_000;
        assert_eq!(lane_attention_reason(&pinned.lane, 1_800), Some("long_pinned"));

        // Verify tracker excludes flagged lanes from latency_reduction_pct while keeping healthy wins.
        let mut tracker = VirtualLanesTracker::default();
        let t0 = 1_700_000_000;
        let mut h_entry = healthy.clone();
        h_entry.lane.state = AcmVirtualLaneState::Entry;
        h_entry.lane.delta_rtt_us = 100_000;
        let mut d_entry = distressed.clone();
        d_entry.lane.state = AcmVirtualLaneState::Entry;
        d_entry.lane.delta_rtt_us = 50_000;
        tracker.record(
            t0,
            Some(&AcmV2ResolvedSnapshot {
                enabled: true,
                active_lanes: vec![h_entry, d_entry],
                ..Default::default()
            }),
        );
        tracker.record(
            t0 + 20,
            Some(&AcmV2ResolvedSnapshot {
                enabled: true,
                active_lanes: vec![healthy, distressed],
                ..Default::default()
            }),
        );
        let snap = tracker.snapshot();
        assert_eq!(snap.flagged_lanes_now, 1);
        assert_eq!(
            snap.attention_reason_by_key
                .get(&("comm-nat".to_string(), lqos_bus::AcmDirection::Download, 2))
                .map(String::as_str),
            Some("overflow_drops")
        );
        assert!(
            !snap
                .attention_reason_by_key
                .contains_key(&("healthy-wifi".to_string(), lqos_bus::AcmDirection::Download, 1))
        );
        assert_eq!(
            snap.active_secs_by_key
                .get(&("healthy-wifi".to_string(), lqos_bus::AcmDirection::Download, 1)),
            Some(&20)
        );
        // Only the healthy lane (100ms -> 6ms = 94% reduction) should feed median_entry/current!
        assert_eq!(snap.impact.median_entry_delta_us, 100_000);
        assert_eq!(snap.impact.median_current_delta_us, 6_000);
        let pct = snap.impact.latency_reduction_pct.expect("healthy reduction");
        assert!((pct - 94.0).abs() < 0.1);
    }

    #[test]
    fn simultaneous_download_and_upload_lanes_on_same_circuit_do_not_collide() {
        let mut tracker = VirtualLanesTracker::default();
        let t0 = 1_700_000_000;
        let dl = make_lane_dir(
            "c1",
            lqos_bus::AcmDirection::Download,
            1,
            AcmVirtualLaneState::Hold,
            80_000,
            500_000_000,
        );
        let ul = make_lane_dir(
            "c1",
            lqos_bus::AcmDirection::Upload,
            1,
            AcmVirtualLaneState::Drain,
            140_000,
            100_000_000,
        );
        tracker.record(
            t0,
            Some(&AcmV2ResolvedSnapshot {
                enabled: true,
                active_lanes: vec![dl, ul],
                ..Default::default()
            }),
        );
        let snap = tracker.snapshot();
        assert_eq!(
            snap.entry_peak_by_key
                .get(&("c1".to_string(), lqos_bus::AcmDirection::Download, 1)),
            Some(&80_000)
        );
        assert_eq!(
            snap.entry_peak_by_key
                .get(&("c1".to_string(), lqos_bus::AcmDirection::Upload, 1)),
            Some(&140_000)
        );
        assert_eq!(snap.impact.unique_circuits_24h, 1);
        assert_eq!(snap.impact.episodes_24h, 2);
    }
}
