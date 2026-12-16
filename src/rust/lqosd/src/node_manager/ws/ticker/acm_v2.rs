//! 1 Hz ACM v2 active virtual lanes & shared AP/OLT summary ticker.
//!
//! Reads the lock-free `bridge_analytics::acm_v2_snapshot()` in-process — no
//! bus round-trip, gated on `is_channel_alive(PublishedChannels::AcmV2Summary)`.

use crate::bridge_analytics::{AcmV2ResolvedSnapshot, VirtualLanesTrackerSnapshot};
use crate::node_manager::ws::messages::{
    AcmV2LaneSummaryRow, AcmV2SharedNodeSummaryRow, AcmV2SummaryData, WsResponse,
};
use crate::node_manager::ws::publish_subscribe::PubSub;
use crate::node_manager::ws::published_channels::PublishedChannels;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Maps the lock-free bridge ACM v2 snapshot, rolling impact tracker, and
/// override counts to the WebSocket payload. PURE.
pub(crate) fn acm_v2_summary_data_with_context(
    snapshot: Option<&AcmV2ResolvedSnapshot>,
    tracker: &VirtualLanesTrackerSnapshot,
    global_default_enabled: bool,
    overrides: &BTreeMap<String, bool>,
    overrides_load_failed: bool,
) -> AcmV2SummaryData {
    let mut overrides_opt_in = 0usize;
    let mut overrides_exclude = 0usize;
    for &enabled in overrides.values() {
        if enabled {
            overrides_opt_in += 1;
        } else {
            overrides_exclude += 1;
        }
    }

    let Some(snap) = snapshot else {
        return AcmV2SummaryData {
            enabled: false,
            global_default_enabled,
            overrides_opt_in,
            overrides_exclude,
            overrides_load_failed,
            tracked_dirs: 0,
            monitored_circuits: 0,
            shared_node_signals: 0,
            flagged_lanes_now: tracker.flagged_lanes_now,
            impact: tracker.impact.clone(),
            active_lanes: Vec::new(),
            shared_nodes: Vec::new(),
        };
    };
    AcmV2SummaryData {
        enabled: snap.enabled,
        global_default_enabled,
        overrides_opt_in,
        overrides_exclude,
        overrides_load_failed,
        tracked_dirs: snap.tracked_dirs,
        monitored_circuits: snap.monitored_circuits,
        shared_node_signals: snap.shared_node_signals,
        flagged_lanes_now: tracker.flagged_lanes_now,
        impact: tracker.impact.clone(),
        active_lanes: snap
            .active_lanes
            .iter()
            .map(|row| {
                let key = (row.circuit_id.clone(), row.direction, row.lane.lane_epoch);
                let entry_peak_delta_us = tracker
                    .entry_peak_by_key
                    .get(&key)
                    .copied()
                    .unwrap_or(row.lane.delta_rtt_us);
                let active_secs = tracker.active_secs_by_key.get(&key).copied().unwrap_or(0);
                let attention_reason = tracker.attention_reason_by_key.get(&key).cloned();
                AcmV2LaneSummaryRow {
                    bridge_circuit_id: row.bridge_circuit_id,
                    direction: row.direction,
                    circuit_id: row.circuit_id.clone(),
                    circuit_name: row.circuit_name.clone(),
                    parent_node: row.parent_node.clone(),
                    reason: row.reason.clone(),
                    entry_peak_delta_us,
                    active_secs,
                    overflow_drops: row.lane.overflow_drops,
                    attention_reason,
                    lane: row.lane,
                }
            })
            .collect(),
        shared_nodes: snap
            .shared_nodes
            .iter()
            .map(|node| AcmV2SharedNodeSummaryRow {
                node_id: node.node_id,
                direction: node.direction,
                node_name: node.node_name.clone(),
                signals: node.signals,
            })
            .collect(),
    }
}

/// Convenience wrapper for tests that do not need custom tracker/override state.
#[cfg(test)]
pub(crate) fn acm_v2_summary_data(snapshot: Option<&AcmV2ResolvedSnapshot>) -> AcmV2SummaryData {
    acm_v2_summary_data_with_context(
        snapshot,
        &VirtualLanesTrackerSnapshot::default(),
        snapshot.is_some_and(|s| s.enabled),
        &BTreeMap::new(),
        false,
    )
}

/// Ticks ACM v2 active virtual lanes & shared AP/OLT signals to subscribed clients.
pub async fn acm_v2_summary(channels: Arc<PubSub>) {
    if !channels
        .is_channel_alive(PublishedChannels::AcmV2Summary)
        .await
    {
        return;
    }

    let payload = {
        let snapshot = crate::bridge_analytics::acm_v2_snapshot();
        let tracker = crate::bridge_analytics::virtual_lanes_impact_snapshot();
        let overrides = crate::acm_overrides::all_overrides();
        let load_failed = crate::acm_overrides::is_load_failed();
        let global_default_enabled = lqos_config::load_config()
            .map(|c| c.tuning.virtual_lanes_enabled)
            .unwrap_or_else(|_| snapshot.as_ref().as_ref().is_some_and(|s| s.enabled));
        WsResponse::AcmV2Summary {
            data: acm_v2_summary_data_with_context(
                snapshot.as_ref().as_ref(),
                &tracker,
                global_default_enabled,
                overrides.as_ref(),
                load_failed,
            ),
        }
    };
    channels
        .send(PublishedChannels::AcmV2Summary, payload)
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_analytics::{AcmV2ResolvedLane, AcmV2ResolvedSharedNode};
    use lqos_bus::{AcmVirtualLaneSample, AcmVirtualLaneState};

    #[test]
    fn disabled_acm_v2_maps_to_honest_disabled_empty_payload() {
        let payload = acm_v2_summary_data(None);
        assert!(!payload.enabled);
        assert_eq!(payload.tracked_dirs, 0);
        assert_eq!(payload.shared_node_signals, 0);
        assert!(payload.active_lanes.is_empty());
        assert!(payload.shared_nodes.is_empty());
    }

    #[test]
    fn populated_acm_v2_snapshot_maps_lanes_and_shared_nodes() {
        let snap = AcmV2ResolvedSnapshot {
            enabled: true,
            tracked_dirs: 42,
            monitored_circuits: 500,
            shared_node_signals: 7,
            active_lanes: vec![AcmV2ResolvedLane {
                bridge_circuit_id: 1,
                direction: lqos_bus::AcmDirection::Download,
                circuit_id: "cust-101".to_string(),
                circuit_name: "Smith Home".to_string(),
                parent_node: "AP-North-1".to_string(),
                reason: "LocalMultiFlowSiblingFlow".to_string(),
                member_flow_hashes: vec![0x1234, 0x5678],
                lane: AcmVirtualLaneSample {
                    direction: lqos_bus::AcmDirection::Download,
                    lane_epoch: 3,
                    state: AcmVirtualLaneState::Hold,
                    lane_rate_bps: 34_200_000,
                    plan_rate_bps: 500_000_000,
                    achieved_bps: 33_900_000,
                    base_rtt_us: 10_200,
                    delta_rtt_us: 14_100,
                    member_flows: 2,
                    member_ipv6_hosts: 1,
                    queued_pkts: 4,
                    aqm_marks: 12,
                    aqm_drops: 5,
                    overflow_drops: 0,
                    deq_bytes: 4_500_000,
                    drain_pulses: 2,
                    probe_steps: 9,
                },
            }],
            shared_nodes: vec![AcmV2ResolvedSharedNode {
                node_id: 2,
                direction: lqos_bus::AcmDirection::Download,
                node_name: "AP-South-2".to_string(),
                signals: 7,
            }],
        };
        let payload = acm_v2_summary_data(Some(&snap));
        assert!(payload.enabled);
        assert_eq!(payload.tracked_dirs, 42);
        assert_eq!(payload.active_lanes.len(), 1);
        assert_eq!(payload.active_lanes[0].circuit_id, "cust-101");
        assert_eq!(payload.active_lanes[0].lane.lane_rate_bps, 34_200_000);
        assert_eq!(payload.shared_nodes.len(), 1);
        assert_eq!(payload.shared_nodes[0].node_name, "AP-South-2");
        assert_eq!(payload.active_lanes[0].entry_peak_delta_us, 14_100);
    }

    #[test]
    fn summary_with_context_counts_overrides_and_attaches_entry_peak() {
        use crate::bridge_analytics::VirtualLanesImpactSummary;
        use std::collections::HashMap;

        let snap = AcmV2ResolvedSnapshot {
            enabled: true,
            tracked_dirs: 10,
            monitored_circuits: 120,
            shared_node_signals: 0,
            active_lanes: vec![AcmV2ResolvedLane {
                bridge_circuit_id: 2,
                direction: lqos_bus::AcmDirection::Upload,
                circuit_id: "cust-202".to_string(),
                circuit_name: "Jones".to_string(),
                parent_node: "AP-East".to_string(),
                reason: "LocalMultiFlowSiblingFlow".to_string(),
                member_flow_hashes: vec![],
                lane: AcmVirtualLaneSample {
                    direction: lqos_bus::AcmDirection::Upload,
                    lane_epoch: 5,
                    state: AcmVirtualLaneState::Hold,
                    lane_rate_bps: 25_000_000,
                    plan_rate_bps: 100_000_000,
                    achieved_bps: 24_000_000,
                    base_rtt_us: 10_000,
                    delta_rtt_us: 15_000,
                    member_flows: 4,
                    ..Default::default()
                },
            }],
            shared_nodes: vec![],
        };
        let mut peaks = HashMap::new();
        peaks.insert(
            ("cust-202".to_string(), lqos_bus::AcmDirection::Upload, 5),
            95_000,
        );
        let tracker = VirtualLanesTrackerSnapshot {
            entry_peak_by_key: peaks,
            active_secs_by_key: HashMap::new(),
            attention_reason_by_key: HashMap::new(),
            flagged_lanes_now: 0,
            impact: VirtualLanesImpactSummary {
                median_entry_delta_us: 95_000,
                median_current_delta_us: 15_000,
                latency_reduction_pct: Some(84.2),
                unique_circuits_24h: 12,
                episodes_24h: 19,
                preserved_plan_bps: 100_000_000,
                shared_veto_nodes_24h: 2,
                history_uptime_secs: 3_600,
            },
        };
        let mut overrides = BTreeMap::new();
        overrides.insert("cust-1".to_string(), true);
        overrides.insert("cust-2".to_string(), true);
        overrides.insert("cust-3".to_string(), false);

        let payload =
            acm_v2_summary_data_with_context(Some(&snap), &tracker, false, &overrides, false);
        assert!(!payload.global_default_enabled);
        assert_eq!(payload.overrides_opt_in, 2);
        assert_eq!(payload.overrides_exclude, 1);
        assert!(!payload.overrides_load_failed);
        assert_eq!(payload.active_lanes[0].entry_peak_delta_us, 95_000);
        assert_eq!(payload.impact.unique_circuits_24h, 12);
        assert_eq!(payload.impact.episodes_24h, 19);
    }
}
