//! The daemon's read-only readers for the coverage API documents.
//!
//! `lqos_api` is a library inside this daemon: it cannot reach the trackers, the
//! catalog or the topology join, so every coverage document is produced here and
//! handed over as [`lqos_api::api::CoverageReaders`]. This module is the only
//! place those adapters exist, which keeps the mapping from daemon state to the
//! published document in one file.
//!
//! Nothing here samples, polls, caches or ranks. Each reader calls the daemon
//! producer that already backs the node manager's own pages — the executive
//! cache / dashboard producers and the effective-parent join — and maps the
//! result to the wire type. Availability is decided from the daemon's own flags:
//! an inactive bridge is not an error (the local tracker is the source then), a
//! bridge that has not delivered its first poll yet has measured nothing, and an
//! empty catalog is "not loaded" rather than "zero circuits".
//!
//! Every reader is synchronous and is called from the API handlers through
//! `tokio::task::spawn_blocking`; none of them awaits, so none can hold a tracker
//! lock across an await.

use fxhash::FxHashSet;
use lqos_api::api::{
    ActivityAsnRow, ActivityFlowRow, ActivityRequest, ActivityView, AttachedPage, AttachedRow,
    BoardRow, CircuitActivity, CircuitActivityQueryEcho, CircuitAncestors, CoverageReaders,
    DashboardHeader, EthernetCapsLayer, ExecutiveEntityKind, ExecutiveHeatmapPage,
    ExecutiveHeatmapPageQuery, ExecutiveHeatmapRequest, ExecutiveHeatmapSort,
    ExecutiveLeaderboardKind, ExecutiveLeaderboardPage, ExecutiveLeaderboardPageQuery,
    ExecutiveLeaderboardRequest, ExecutiveMetric, ExecutiveSummary, HeatBlocks, HeatRow,
    HeatRttBlocks, HeatScalarBlocks, HeatSplitBlocks, ImpactAttribution, ImpactHistoryPoint,
    ImpactKpis, ImpactPeakComparison, ImpactQoo, ImpactQueryEcho, ImpactReport, ImpactRequest,
    ImpactSubscriber, ImpactTin, LaneHistoryPoint, LaneImpact, LaneOverrideRow, LaneRow,
    LaneSection, LiveBatch, LiveCircuitRow, LiveRow, MAX_NESTED_LIST,
    REASON_ACM_OVERRIDES_UNREADABLE, REASON_ATTACHMENT_HEALTH_UNAVAILABLE,
    REASON_BRIDGE_FIRST_POLL_PENDING, REASON_BRIDGE_INACTIVE, REASON_CATALOG_NOT_LOADED,
    REASON_EFFECTIVE_PARENT_UNRESOLVED, REASON_PARENT_CHAIN_BROKEN, REASON_PARENT_CHAIN_CYCLE,
    REASON_PARENT_IS_CIRCUIT_NODE, REASON_PARENT_NAME_AMBIGUOUS, REASON_PARENT_NOT_IN_TREE,
    REASON_TREE_NOT_READY, SharedNodeRow, SiteHop, StormGuardLayer, TopologyNode, TopologyPage,
    TopologyPageQuery, TopologyRequest, TreeCircuitSort, TreeCircuitsPageQuery,
    TreeCircuitsRequest, TreeLocator, UNIT_UTILIZATION_PERCENT, VirtualLanesQueryEcho,
    VirtualLanesReport, VirtualLanesRequest,
};
use lqos_api::transit_types::{
    DownUpF32Transit, DownUpTransit, QooBlocksTransit, packets_from_sample, retransmits_from_sample,
};
use lqos_utils::hash_to_i64;

use crate::node_manager::local_api::circuit as daemon_circuit;
use crate::node_manager::local_api::circuit_activity as daemon_activity;
use crate::node_manager::local_api::circuit_live as daemon_live;
use crate::node_manager::local_api::executive as daemon;
use crate::node_manager::local_api::topology_manager as daemon_topology;
use crate::node_manager::local_api::tree_attached_circuits as daemon_tree;

/// The daemon's readers for the coverage documents.
///
/// This is the single production wiring point; [`crate::node_manager::run`]
/// passes the result to [`lqos_api::api::ApiState::new`].
pub(crate) fn coverage_readers() -> CoverageReaders {
    CoverageReaders {
        parent_node_id: Some(parent_node_id),
        executive_summary: Some(executive_summary),
        executive_heatmap: Some(executive_heatmap),
        executive_leaderboard: Some(executive_leaderboard),
        network_topology: Some(network_topology),
        circuit_ancestors: Some(circuit_ancestors),
        tree_circuits: Some(tree_circuits),
        circuits_live: Some(circuits_live),
        circuit_activity: Some(circuit_activity),
        virtual_lanes: Some(virtual_lanes),
        impact: Some(impact),
    }
}

/// The effective logical parent node id the dataplane attributes a circuit's
/// traffic to, or `None` when the daemon has not resolved one.
///
/// This is the daemon's published effective-parent map (the same join the
/// dashboards use), so it cannot disagree with the tree the shaper built. It is
/// an in-memory snapshot lookup: no disk read, no lock held across a call site.
fn parent_node_id(circuit_id: &str) -> Option<String> {
    crate::shaped_devices_tracker::effective_parent_for_circuit(circuit_id)?.id
}

/// Whether the bridge is running but has not delivered its first statistics
/// poll yet.
///
/// Only meaningful in bridge mode: an inactive bridge leaves the local tracker
/// as the source, which starts measuring at daemon boot. A running bridge whose
/// `received_at` is still unset has measured nothing, so its accumulator's
/// defaults are "never measured", not "all zero".
fn bridge_first_poll_pending() -> bool {
    crate::bridge_analytics::is_active()
        && crate::bridge_analytics::snapshot().received_at.is_none()
}

/// Whether the daemon has loaded a catalog to count.
fn catalog_loaded(header: &lqos_bus::ExecutiveSummaryHeader) -> bool {
    header.circuit_count > 0 || header.device_count > 0 || header.site_count > 0
}

fn dashboard_header(header: &lqos_bus::ExecutiveSummaryHeader) -> DashboardHeader {
    DashboardHeader {
        circuit_count: header.circuit_count,
        device_count: header.device_count,
        site_count: header.site_count,
        mapped_ip_count: header.mapped_ip_count,
        unmapped_ip_count: header.unmapped_ip_count,
        htb_queue_count: header.htb_queue_count,
        cake_queue_count: header.cake_queue_count,
        fq_codel_queue_count: header.fq_codel_queue_count,
        queue_stats_stale: header.queue_stats_stale,
    }
}

/// The daemon's 15 one-minute global blocks, tagged with the unit its download
/// and upload values carry.
fn global_heat_blocks(blocks: &lqos_utils::HeatmapBlocks) -> HeatBlocks {
    HeatBlocks {
        unit: UNIT_UTILIZATION_PERCENT.to_string(),
        download: blocks.download.to_vec(),
        upload: blocks.upload.to_vec(),
        rtt: blocks.rtt.to_vec(),
        rtt_p50_down: blocks.rtt_p50_down.to_vec(),
        rtt_p50_up: blocks.rtt_p50_up.to_vec(),
        rtt_p90_down: blocks.rtt_p90_down.to_vec(),
        rtt_p90_up: blocks.rtt_p90_up.to_vec(),
        retransmit: blocks.retransmit.to_vec(),
        retransmit_down: blocks.retransmit_down.to_vec(),
        retransmit_up: blocks.retransmit_up.to_vec(),
    }
}

fn tree_locator(tree: &daemon::ExecutiveTreeLocator) -> TreeLocator {
    TreeLocator {
        node_id: tree.node_id.clone(),
        node_path: tree.node_path.clone(),
        parent_index: tree.parent_index,
    }
}

fn api_entity_kind(kind: daemon::ExecutiveEntityKind) -> ExecutiveEntityKind {
    match kind {
        daemon::ExecutiveEntityKind::Site => ExecutiveEntityKind::Site,
        daemon::ExecutiveEntityKind::Circuit => ExecutiveEntityKind::Circuit,
        daemon::ExecutiveEntityKind::Asn => ExecutiveEntityKind::Asn,
    }
}

fn daemon_entity_kind(kind: ExecutiveEntityKind) -> daemon::ExecutiveEntityKind {
    match kind {
        ExecutiveEntityKind::Site => daemon::ExecutiveEntityKind::Site,
        ExecutiveEntityKind::Circuit => daemon::ExecutiveEntityKind::Circuit,
        ExecutiveEntityKind::Asn => daemon::ExecutiveEntityKind::Asn,
    }
}

fn daemon_metric(metric: ExecutiveMetric) -> daemon::ExecutiveMetric {
    match metric {
        ExecutiveMetric::Download => daemon::ExecutiveMetric::Download,
        ExecutiveMetric::Upload => daemon::ExecutiveMetric::Upload,
        ExecutiveMetric::Rtt => daemon::ExecutiveMetric::Rtt,
        ExecutiveMetric::Retransmit => daemon::ExecutiveMetric::Retransmit,
    }
}

fn daemon_sort(sort: ExecutiveHeatmapSort) -> daemon::ExecutiveHeatmapSort {
    match sort {
        ExecutiveHeatmapSort::LatestValue => daemon::ExecutiveHeatmapSort::LatestValue,
        ExecutiveHeatmapSort::Label => daemon::ExecutiveHeatmapSort::Label,
        ExecutiveHeatmapSort::SampleCount => daemon::ExecutiveHeatmapSort::SampleCount,
    }
}

/// The daemon's `descending` flag for the order the API was asked for.
///
/// The daemon sorts its page ascending and reverses the whole page when the flag
/// is false, so the flag means "largest first" for the numeric orders but
/// "label ascending" for the label order. The API's `descending` always means
/// "largest/last first", so the label order inverts it.
fn daemon_descending(sort: ExecutiveHeatmapSort, descending: bool) -> bool {
    match sort {
        ExecutiveHeatmapSort::Label => !descending,
        ExecutiveHeatmapSort::LatestValue | ExecutiveHeatmapSort::SampleCount => descending,
    }
}

fn daemon_leaderboard_kind(kind: ExecutiveLeaderboardKind) -> daemon::ExecutiveLeaderboardKind {
    match kind {
        ExecutiveLeaderboardKind::WorstSitesByRtt => {
            daemon::ExecutiveLeaderboardKind::WorstSitesByRtt
        }
        ExecutiveLeaderboardKind::OversubscribedSites => {
            daemon::ExecutiveLeaderboardKind::OversubscribedSites
        }
        ExecutiveLeaderboardKind::SitesDueUpgrade => {
            daemon::ExecutiveLeaderboardKind::SitesDueUpgrade
        }
        ExecutiveLeaderboardKind::CircuitsDueUpgrade => {
            daemon::ExecutiveLeaderboardKind::CircuitsDueUpgrade
        }
        ExecutiveLeaderboardKind::TopAsnsByTraffic => {
            daemon::ExecutiveLeaderboardKind::TopAsnsByTraffic
        }
    }
}

fn heat_row(row: &daemon::ExecutiveHeatmapPageRow, unit: &str) -> HeatRow {
    HeatRow {
        row_key: row.row_key.clone(),
        label: row.label.clone(),
        entity_kind: api_entity_kind(row.entity_kind.clone()),
        circuit_id: row.circuit_id.clone(),
        asn: row.asn,
        tree: row.tree.as_ref().map(tree_locator),
        unit: unit.to_string(),
        scalar: row.scalar_blocks.as_ref().map(|blocks| HeatScalarBlocks {
            values: blocks.values.clone(),
        }),
        split: row.split_blocks.as_ref().map(|blocks| HeatSplitBlocks {
            download: blocks.download.clone(),
            upload: blocks.upload.clone(),
        }),
        rtt: row.rtt_blocks.as_ref().map(|blocks| HeatRttBlocks {
            rtt: blocks.rtt.clone(),
            dl_p50: blocks.dl_p50.clone(),
            dl_p90: blocks.dl_p90.clone(),
            ul_p50: blocks.ul_p50.clone(),
            ul_p90: blocks.ul_p90.clone(),
        }),
    }
}

/// The summary's oversubscribed-site row as the leaderboard variant it is.
fn oversubscribed_as_leaderboard(
    row: &daemon::ExecutiveOversubscribedSiteRow,
) -> daemon::ExecutiveLeaderboardRow {
    daemon::ExecutiveLeaderboardRow::OversubscribedSite {
        row_key: row.row_key.clone(),
        site_name: row.site_name.clone(),
        tree: row.tree.clone(),
        ratio_down: row.ratio_down,
        ratio_up: row.ratio_up,
        ratio_max: row.ratio_max,
        cap_down: row.cap_down,
        cap_up: row.cap_up,
        sub_down: row.sub_down,
        sub_up: row.sub_up,
        avg_down_util: row.avg_down_util,
        avg_up_util: row.avg_up_util,
        median_rtt_ms: row.median_rtt_ms,
    }
}

/// The summary's top-ASN row as the leaderboard variant it is.
fn top_asn_as_leaderboard(row: &daemon::ExecutiveTopAsnRow) -> daemon::ExecutiveLeaderboardRow {
    daemon::ExecutiveLeaderboardRow::TopAsnByTraffic {
        row_key: row.row_key.clone(),
        asn: row.asn,
        asn_name: row.asn_name.clone(),
        total_bytes_15m: row.total_bytes_15m,
        median_rtt_ms: row.median_rtt_ms,
        median_retransmit_pct: row.median_retransmit_pct,
    }
}

/// One leaderboard row, in the daemon's rank order.
///
/// Every view publishes into the one `BoardRow` shape; the fields a view does
/// not carry stay `null` (never zero) and the row's `kind` names the view it
/// came from.
fn board_row(row: &daemon::ExecutiveLeaderboardRow) -> BoardRow {
    let (row_key, kind) = match row {
        daemon::ExecutiveLeaderboardRow::WorstSiteByRtt { row_key, .. } => {
            (row_key.clone(), ExecutiveLeaderboardKind::WorstSitesByRtt)
        }
        daemon::ExecutiveLeaderboardRow::OversubscribedSite { row_key, .. } => (
            row_key.clone(),
            ExecutiveLeaderboardKind::OversubscribedSites,
        ),
        daemon::ExecutiveLeaderboardRow::SiteDueUpgrade { row_key, .. } => {
            (row_key.clone(), ExecutiveLeaderboardKind::SitesDueUpgrade)
        }
        daemon::ExecutiveLeaderboardRow::CircuitDueUpgrade { row_key, .. } => (
            row_key.clone(),
            ExecutiveLeaderboardKind::CircuitsDueUpgrade,
        ),
        daemon::ExecutiveLeaderboardRow::TopAsnByTraffic { row_key, .. } => {
            (row_key.clone(), ExecutiveLeaderboardKind::TopAsnsByTraffic)
        }
    };
    let mut out = BoardRow {
        row_key,
        kind,
        site_name: None,
        circuit_id: None,
        circuit_name: None,
        asn: None,
        asn_name: None,
        tree: None,
        median_rtt_ms: None,
        cap_down: None,
        cap_up: None,
        sub_down: None,
        sub_up: None,
        ratio_down: None,
        ratio_up: None,
        ratio_max: None,
        avg_down_util: None,
        avg_up_util: None,
        median_retransmit_pct: None,
        total_bytes_15m: None,
    };
    match row {
        daemon::ExecutiveLeaderboardRow::WorstSiteByRtt {
            site_name,
            tree,
            median_rtt_ms,
            avg_down_util,
            avg_up_util,
            ..
        } => {
            out.site_name = Some(site_name.clone());
            out.tree = tree.as_ref().map(tree_locator);
            out.median_rtt_ms = Some(*median_rtt_ms);
            out.avg_down_util = *avg_down_util;
            out.avg_up_util = *avg_up_util;
        }
        daemon::ExecutiveLeaderboardRow::OversubscribedSite {
            site_name,
            tree,
            ratio_down,
            ratio_up,
            ratio_max,
            cap_down,
            cap_up,
            sub_down,
            sub_up,
            avg_down_util,
            avg_up_util,
            median_rtt_ms,
            ..
        } => {
            out.site_name = Some(site_name.clone());
            out.tree = tree.as_ref().map(tree_locator);
            out.ratio_down = *ratio_down;
            out.ratio_up = *ratio_up;
            out.ratio_max = *ratio_max;
            out.cap_down = Some(*cap_down);
            out.cap_up = Some(*cap_up);
            out.sub_down = Some(*sub_down);
            out.sub_up = Some(*sub_up);
            out.avg_down_util = *avg_down_util;
            out.avg_up_util = *avg_up_util;
            out.median_rtt_ms = *median_rtt_ms;
        }
        daemon::ExecutiveLeaderboardRow::SiteDueUpgrade {
            site_name,
            tree,
            avg_down_util,
            avg_up_util,
            ..
        } => {
            out.site_name = Some(site_name.clone());
            out.tree = tree.as_ref().map(tree_locator);
            out.avg_down_util = Some(*avg_down_util);
            out.avg_up_util = Some(*avg_up_util);
        }
        daemon::ExecutiveLeaderboardRow::CircuitDueUpgrade {
            circuit_id,
            circuit_name,
            avg_down_util,
            avg_up_util,
            ..
        } => {
            out.circuit_id = Some(circuit_id.clone());
            out.circuit_name = Some(circuit_name.clone());
            out.avg_down_util = Some(*avg_down_util);
            out.avg_up_util = Some(*avg_up_util);
        }
        daemon::ExecutiveLeaderboardRow::TopAsnByTraffic {
            asn,
            asn_name,
            total_bytes_15m,
            median_rtt_ms,
            median_retransmit_pct,
            ..
        } => {
            out.asn = Some(*asn);
            out.asn_name = asn_name.clone();
            out.total_bytes_15m = Some(*total_bytes_15m);
            out.median_rtt_ms = *median_rtt_ms;
            out.median_retransmit_pct = *median_retransmit_pct;
        }
    }
    out
}

/// The executive dashboard summary, with each section's availability decided
/// from the daemon's own flags.
fn executive_summary() -> ExecutiveSummary {
    let dashboard = daemon::executive_dashboard_summary();
    let bridge_pending = bridge_first_poll_pending();
    let mut reasons: Vec<String> = Vec::new();

    let header = if catalog_loaded(&dashboard.header) {
        Some(dashboard_header(&dashboard.header))
    } else {
        reasons.push(REASON_CATALOG_NOT_LOADED.to_string());
        None
    };
    if bridge_pending {
        reasons.push(REASON_BRIDGE_FIRST_POLL_PENDING.to_string());
    }

    // A running bridge that has not polled yet has measured nothing: its cold
    // accumulator defaults are not a measurement, so these sections are null
    // with a reason rather than a page of zeros.
    let (global, global_qoo, top_asns, oversubscribed_sites) = if bridge_pending {
        (None, None, None, None)
    } else {
        (
            Some(global_heat_blocks(&dashboard.global)),
            Some(QooBlocksTransit::from(dashboard.global_qoq.clone())),
            Some(
                dashboard
                    .top_asns
                    .iter()
                    .map(|row| board_row(&top_asn_as_leaderboard(row)))
                    .collect(),
            ),
            Some(
                dashboard
                    .oversubscribed_sites
                    .iter()
                    .map(|row| board_row(&oversubscribed_as_leaderboard(row)))
                    .collect(),
            ),
        )
    };

    let any_section = header.is_some() || global.is_some();
    let state = summary_state(&reasons, any_section);
    ExecutiveSummary {
        state,
        unavailable_reasons: reasons,
        generated_at_unix_ms: Some(dashboard.generated_at_unix_ms),
        header,
        global,
        global_qoo,
        top_asns,
        oversubscribed_sites,
    }
}

/// The mount's tri-state for a document assembled from several sources: `ok`
/// when every section is present, `partial` when at least one is, and
/// `unavailable` when none is.
fn summary_state(reasons: &[String], any_section: bool) -> String {
    if !any_section {
        "unavailable"
    } else if reasons.is_empty() {
        "ok"
    } else {
        "partial"
    }
    .to_string()
}

/// One page of the daemon's executive heatmap rows for a single entity kind.
fn executive_heatmap(request: ExecutiveHeatmapRequest) -> ExecutiveHeatmapPage {
    let unit = request.metric.unit_for(request.kind);
    let page = daemon::executive_heatmap_page(daemon::ExecutiveHeatmapPageQuery {
        metric: daemon_metric(request.metric),
        // One kind per request: the publisher mixes units across kinds, and a
        // mixed page could not be ordered by value at all.
        entity_kinds: vec![daemon_entity_kind(request.kind)],
        page: Some(request.page),
        page_size: Some(request.page_size),
        search: request.search.clone(),
        sort: Some(daemon_sort(request.sort)),
        descending: Some(daemon_descending(request.sort, request.descending)),
        client_request_id: None,
    });
    let query = ExecutiveHeatmapPageQuery {
        metric: request.metric,
        kind: request.kind,
        page: page.query.page.unwrap_or(request.page),
        page_size: page.query.page_size.unwrap_or(request.page_size),
        search: page.query.search.clone(),
        sort: request.sort,
        descending: request.descending,
    };
    let bridge_pending = bridge_first_poll_pending();
    let (state, reasons, total_rows, rows) = if bridge_pending {
        (
            "unavailable".to_string(),
            vec![REASON_BRIDGE_FIRST_POLL_PENDING.to_string()],
            None,
            None,
        )
    } else {
        (
            "ok".to_string(),
            Vec::new(),
            Some(page.total_rows),
            Some(
                page.rows
                    .iter()
                    .map(|row| heat_row(row, unit))
                    .collect::<Vec<HeatRow>>(),
            ),
        )
    };
    ExecutiveHeatmapPage {
        state,
        unavailable_reasons: reasons,
        generated_at_unix_ms: Some(page.generated_at_unix_ms),
        query,
        total_rows,
        rows,
    }
}

/// One page of one of the daemon's five ranked executive views.
fn executive_leaderboard(request: ExecutiveLeaderboardRequest) -> ExecutiveLeaderboardPage {
    let page = daemon::executive_leaderboard_page(daemon::ExecutiveLeaderboardPageQuery {
        kind: daemon_leaderboard_kind(request.kind),
        page: Some(request.page),
        page_size: Some(request.page_size),
        search: request.search.clone(),
        client_request_id: None,
    });
    let query = ExecutiveLeaderboardPageQuery {
        kind: request.kind,
        page: page.query.page.unwrap_or(request.page),
        page_size: page.query.page_size.unwrap_or(request.page_size),
        search: page.query.search.clone(),
    };
    let bridge_pending = bridge_first_poll_pending();
    let (state, reasons, total_rows, rows) = if bridge_pending {
        (
            "unavailable".to_string(),
            vec![REASON_BRIDGE_FIRST_POLL_PENDING.to_string()],
            None,
            None,
        )
    } else {
        (
            "ok".to_string(),
            Vec::new(),
            Some(page.total_rows),
            Some(page.rows.iter().map(board_row).collect::<Vec<BoardRow>>()),
        )
    };
    ExecutiveLeaderboardPage {
        state,
        unavailable_reasons: reasons,
        generated_at_unix_ms: Some(page.generated_at_unix_ms),
        query,
        total_rows,
        rows,
    }
}

/// A retransmit fraction published as percent, or `null` when the direction had
/// no packet denominator.
///
/// The producer's value is a FRACTION (0.03 = 3 %); this is the only place it is
/// multiplied by 100, and the presence flag — not the value — decides `null`.
fn retransmit_percent(fraction: f64, denominator_known: bool) -> Option<f32> {
    denominator_known.then(|| (fraction * 100.0) as f32)
}

/// The producer's zero RTT sentinel published as `null`.
fn nanos_or_null(value: u64) -> Option<u64> {
    (value > 0).then_some(value)
}

fn activity_flow_row(row: &daemon_activity::CircuitTrafficFlowProjection) -> ActivityFlowRow {
    ActivityFlowRow {
        down_bps: u64::from(row.row.down_bps),
        up_bps: u64::from(row.row.up_bps),
        bytes_sent_down: row.row.bytes_sent_down,
        bytes_sent_up: row.row.bytes_sent_up,
        packets_sent_down: row.row.packets_sent_down,
        packets_sent_up: row.row.packets_sent_up,
        tcp_retransmits_down: u64::from(row.row.tcp_retransmits_down),
        tcp_retransmits_up: u64::from(row.row.tcp_retransmits_up),
        retransmit_down_percent: retransmit_percent(
            row.row.retransmit_down_pct,
            row.retransmit_down_known,
        ),
        retransmit_up_percent: retransmit_percent(
            row.row.retransmit_up_pct,
            row.retransmit_up_known,
        ),
        rtt_down_nanos: nanos_or_null(row.row.rtt_down_nanos),
        rtt_up_nanos: nanos_or_null(row.row.rtt_up_nanos),
        qoo_down: row.row.qoo_down,
        qoo_up: row.row.qoo_up,
        protocol_name: row.row.protocol_name.clone(),
        asn_name: row.row.asn_name.clone(),
        asn_country: row.row.asn_country.clone(),
        remote_ip: row.row.remote_ip.clone(),
        virtual_lane: row.row.virtual_lane,
    }
}

fn activity_asn_row(row: &daemon_activity::CircuitTopAsnProjection) -> ActivityAsnRow {
    ActivityAsnRow {
        asn_name: row.row.asn_name.clone(),
        asn_country: row.row.asn_country.clone(),
        down_bps: row.row.down_bps,
        up_bps: row.row.up_bps,
        subscriber_rtt_nanos: row.row.subscriber_rtt_nanos,
        internet_rtt_nanos: row.row.internet_rtt_nanos,
        // The producer composes the estimate from both legs and leaves it empty
        // otherwise; publish exactly that, never a one-legged sum.
        full_rtt_nanos: row.row.full_rtt_nanos,
        qoo_down: row.row.qoo_down,
        qoo_up: row.row.qoo_up,
        retransmit_down_percent: retransmit_percent(
            row.row.retransmit_down_pct,
            row.retransmit_down_known,
        ),
        retransmit_up_percent: retransmit_percent(
            row.row.retransmit_up_pct,
            row.retransmit_up_known,
        ),
        flow_count: row.row.flow_count,
    }
}

/// The producer's query for one flow-view request.
///
/// The producer pages from 1 and the API from 0, so this is the one place the
/// offset is applied: every page the API serves reaches the producer exactly one
/// higher than the caller asked for.
fn flow_page_query(
    circuit_id: &str,
    request: &ActivityRequest,
) -> daemon_activity::CircuitTrafficFlowsQuery {
    daemon_activity::CircuitTrafficFlowsQuery {
        circuit: circuit_id.to_string(),
        page: request.page.saturating_add(1),
        page_size: request.page_size,
        hide_small: request.hide_small,
        sort_column: request.sort.as_str().to_string(),
        sort_direction: if request.descending { "desc" } else { "asc" }.to_string(),
    }
}

/// One circuit's activity document, or `None` when the daemon does not know the
/// circuit at all.
///
/// The known-circuit test is the same lookup `/circuit/{circuit_id}` uses, so the
/// two routes agree on what a known circuit is. Exactly one flow scan happens per
/// request: the flow view reads the producer's projection once, and the ASN view
/// reads its own fold once.
fn circuit_activity(circuit_id: &str, request: ActivityRequest) -> Option<CircuitActivity> {
    if daemon_circuit::circuit_by_id_data(circuit_id).is_none() {
        return None;
    }
    if bridge_first_poll_pending() {
        return Some(CircuitActivity::unavailable(
            circuit_id,
            &request,
            REASON_BRIDGE_FIRST_POLL_PENDING,
        ));
    }

    let mut document = CircuitActivity {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        circuit_id: circuit_id.to_string(),
        view: request.view,
        query: CircuitActivityQueryEcho::from(&request),
        total_rows: Some(0),
        total_asns: None,
        rows: None,
        asns: None,
    };

    match request.view {
        ActivityView::Flows => {
            let page = daemon_activity::circuit_traffic_flows_projection(&flow_page_query(
                circuit_id, &request,
            ));
            document.total_rows = Some(page.total_rows);
            document.rows = Some(page.rows.iter().map(activity_flow_row).collect());
        }
        ActivityView::TopAsns => {
            let data = daemon_activity::circuit_top_asns_projection(
                &daemon_activity::CircuitTopAsnsQuery {
                    circuit: circuit_id.to_string(),
                    hide_small: request.hide_small,
                },
            );
            // The ASN view is not paged: `total_asns` is the count before the
            // producer's ten-row cap, and `total_rows` carries the published row
            // count so a client can page the two alike.
            document.total_asns = Some(data.total_asns);
            document.total_rows = Some(data.rows.len());
            document.asns = Some(data.rows.iter().map(activity_asn_row).collect());
        }
    }
    Some(document)
}

// ---------------------------------------------------------------------------
// Topology, ancestors, tree-attached circuits and the live batch.
// ---------------------------------------------------------------------------

/// The operator override mode as this mount spells it.
///
/// Mapped explicitly: the enum's serde spelling is the on-disk override format,
/// not this mount's wire contract.
fn attachment_mode_str(mode: lqos_overrides::TopologyAttachmentMode) -> &'static str {
    match mode {
        lqos_overrides::TopologyAttachmentMode::Auto => "auto",
        lqos_overrides::TopologyAttachmentMode::PreferredOrder => "preferred_order",
    }
}

fn topology_node(node: &daemon_topology::TopologyManagerNodeData) -> TopologyNode {
    TopologyNode {
        node_id: node.node_id.clone(),
        node_name: node.node_name.clone(),
        current_parent_node_id: node.current_parent_node_id.clone(),
        current_parent_node_name: node.current_parent_node_name.clone(),
        current_attachment_id: node.current_attachment_id.clone(),
        current_attachment_name: node.current_attachment_name.clone(),
        effective_parent_node_id: node.effective_parent_node_id.clone(),
        effective_parent_node_name: node.effective_parent_node_name.clone(),
        preferred_attachment_id: node.preferred_attachment_id.clone(),
        preferred_attachment_name: node.preferred_attachment_name.clone(),
        effective_attachment_id: node.effective_attachment_id.clone(),
        effective_attachment_name: node.effective_attachment_name.clone(),
        has_override: node.has_override,
        override_parent_node_id: node.override_parent_node_id.clone(),
        override_parent_node_name: node.override_parent_node_name.clone(),
        override_mode: node
            .override_mode
            .map(attachment_mode_str)
            .map(str::to_string),
        override_attachment_preference_ids: node.override_attachment_preference_ids.clone(),
        override_attachment_preference_names: node.override_attachment_preference_names.clone(),
        override_live: node.override_live,
        warnings: node.warnings.clone(),
    }
}

/// One page of the topology read model, ordered by stable node id.
///
/// The page is built from the SAME state the Topology Manager page renders, but
/// it is a READ-ONLY document: `writable` is forced false here whatever the
/// loaded state says, because this mount carries no session and publishes no edit
/// affordance. A failed attachment-health read is a `partial` state with a
/// reason, never a silently clean topology.
fn topology_page(
    read: &daemon_topology::ReadOnlyTopologyState,
    request: &TopologyRequest,
) -> TopologyPage {
    let (nodes, total_rows) = sorted_node_page(
        read.state.nodes.iter().map(topology_node).collect(),
        request,
    );

    let mut reasons = Vec::new();
    if !read.attachment_health_available {
        reasons.push(REASON_ATTACHMENT_HEALTH_UNAVAILABLE.to_string());
    }
    TopologyPage {
        state: if reasons.is_empty() { "ok" } else { "partial" }.to_string(),
        unavailable_reasons: reasons,
        source: Some(read.state.source.clone()),
        schema_version: Some(read.state.schema_version),
        warnings: read.state.global_warnings.clone(),
        writable: false,
        query: TopologyPageQuery {
            page: request.page,
            page_size: request.page_size,
        },
        total_rows: Some(total_rows),
        nodes: Some(nodes),
    }
}

/// The daemon's topology read model, or the sanitized 500 reason.
fn network_topology(request: TopologyRequest) -> Result<TopologyPage, String> {
    let read = daemon_topology::read_only_topology_state()
        .map_err(|_| "topology_state_unreadable".to_string())?;
    Ok(topology_page(&read, &request))
}

/// One page of topology nodes, ordered by stable node id.
///
/// The daemon's own page orders by display name, which a duplicated name makes
/// ambiguous; the API document is ordered by the authoritative identity instead.
fn sorted_node_page(
    mut nodes: Vec<TopologyNode>,
    request: &TopologyRequest,
) -> (Vec<TopologyNode>, usize) {
    nodes.sort_unstable_by(|left, right| left.node_id.cmp(&right.node_id));
    page_section(nodes, request.page, request.page_size)
}

/// Why an ancestor chain could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChainFailure {
    /// No network map has been loaded yet, so the parent cannot be placed.
    TreeNotReady,
    /// The daemon resolved no effective parent for the circuit.
    Unresolved,
    /// The parent had no id and its name matches several tree nodes.
    AmbiguousName,
    /// The parent identity is not a node in the loaded tree.
    NotInTree,
    /// The parent resolved to a circuit leaf rather than a site.
    CircuitLeaf,
    /// A parent link is missing, self-referencing or out of range.
    Broken,
    /// The parent links revisit a node.
    Cycle,
}

impl ChainFailure {
    fn reason(self) -> &'static str {
        match self {
            Self::TreeNotReady => REASON_TREE_NOT_READY,
            Self::Unresolved => REASON_EFFECTIVE_PARENT_UNRESOLVED,
            Self::AmbiguousName => REASON_PARENT_NAME_AMBIGUOUS,
            Self::NotInTree => REASON_PARENT_NOT_IN_TREE,
            Self::CircuitLeaf => REASON_PARENT_IS_CIRCUIT_NODE,
            Self::Broken => REASON_PARENT_CHAIN_BROKEN,
            Self::Cycle => REASON_PARENT_CHAIN_CYCLE,
        }
    }
}

/// The identity and parent link the ancestor walk needs from one tree node.
///
/// A borrowed view rather than the daemon's node type: the walk is pure, so it is
/// testable without a loaded `network.json` and without a node fixture the size of
/// a tree slot.
#[derive(Clone, Copy)]
struct TreeLink<'a> {
    /// Stable node id, when the tree carries one.
    id: Option<&'a str>,
    /// Display name, exactly as the tree carries it.
    name: &'a str,
    /// Snapshot-local index of this node's immediate parent.
    immediate_parent: Option<usize>,
    /// Node type (`circuit` nodes are leaves of the T1 tree).
    node_type: Option<&'a str>,
}

impl<'a> TreeLink<'a> {
    fn from_node(node: &'a lqos_config::NetworkJsonNode) -> Self {
        Self {
            id: node.id.as_deref(),
            name: &node.name,
            immediate_parent: node.immediate_parent,
            node_type: node.node_type.as_deref(),
        }
    }

    fn trimmed_id(&self) -> Option<&'a str> {
        self.id.map(str::trim).filter(|id| !id.is_empty())
    }
}

/// The index of the parent node inside one loaded tree.
///
/// Identity first, position second: a snapshot-local `tree_index` is only
/// trusted when the node it points at still carries this parent's identity, and
/// a name lookup is only used when the parent has no stable id and exactly one
/// node carries that exact name. A missing id never falls through to a same-name
/// site.
fn parent_tree_index(
    nodes: &[TreeLink<'_>],
    parent: &daemon_circuit::CircuitParentNode,
) -> Result<usize, ChainFailure> {
    if let Some(index) = parent.tree_index
        && let Some(node) = nodes.get(index)
    {
        let identity_matches = match (parent.id.as_deref(), node.trimmed_id()) {
            (Some(parent_id), Some(node_id)) => parent_id == node_id,
            (None, None) => node.name == parent.name,
            _ => false,
        };
        if identity_matches {
            return Ok(index);
        }
    }

    if let Some(parent_id) = parent
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return nodes
            .iter()
            .position(|node| node.trimmed_id() == Some(parent_id))
            .ok_or(ChainFailure::NotInTree);
    }

    let name = parent.name.trim();
    if name.is_empty() {
        return Err(ChainFailure::Unresolved);
    }
    let mut matches = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.name.trim() == name)
        .map(|(index, _)| index);
    match (matches.next(), matches.next()) {
        (Some(index), None) => Ok(index),
        (Some(_), Some(_)) => Err(ChainFailure::AmbiguousName),
        (None, _) => Err(ChainFailure::NotInTree),
    }
}

/// One hop of the ancestor chain.
fn site_hop(node: TreeLink<'_>, tree_index: usize) -> SiteHop {
    let id = node.trimmed_id();
    let name = node.name.trim();
    let synthetic = tree_index == 0;
    SiteHop {
        node_id: id.map(ToOwned::to_owned),
        name: name.to_string(),
        tree_index,
        hash: hash_to_i64(id.unwrap_or(name)),
        // The statistics submission hashes the node name as the tree carries it,
        // and the synthetic root is not one of its sites.
        lts_site_hash: (!synthetic).then(|| hash_to_i64(node.name)),
        synthetic,
    }
}

/// Walks the parent chain from `parent` up to the synthetic root (inclusive).
fn ancestor_chain(
    nodes: &[TreeLink<'_>],
    parent: &daemon_circuit::CircuitParentNode,
) -> Result<Vec<SiteHop>, ChainFailure> {
    let mut index = parent_tree_index(nodes, parent)?;
    let mut visited: FxHashSet<usize> = FxHashSet::default();
    let mut hops = Vec::new();
    loop {
        if !visited.insert(index) {
            return Err(ChainFailure::Cycle);
        }
        let Some(node) = nodes.get(index) else {
            return Err(ChainFailure::Broken);
        };
        // A circuit-type node is a leaf of the T1 tree, not a site in the chain.
        if node.node_type == Some("circuit") {
            return Err(ChainFailure::CircuitLeaf);
        }
        hops.push(site_hop(*node, index));
        if index == 0 {
            break;
        }
        let Some(next) = node.immediate_parent else {
            return Err(ChainFailure::Broken);
        };
        if next == index || next >= nodes.len() {
            return Err(ChainFailure::Broken);
        }
        index = next;
    }
    Ok(hops)
}

/// The circuit id an ancestor document reports: the catalog's own spelling when
/// the lookup found devices, else what the caller asked for.
fn ancestor_circuit_id(data: &daemon_circuit::CircuitByIdData, circuit_id: &str) -> String {
    data.devices
        .first()
        .map(|device| device.circuit_id.clone())
        .unwrap_or_else(|| circuit_id.to_string())
}

/// The ancestor document for one resolved circuit.
///
/// The chain is the only decision here: a resolved chain fills `sites`, and a
/// failure marks the document `unavailable` with the reason and leaves `sites`
/// null — never a partial chain, and never a fabricated root.
fn ancestors_document(
    data: &daemon_circuit::CircuitByIdData,
    circuit_id: &str,
    chain: Result<Vec<SiteHop>, ChainFailure>,
) -> CircuitAncestors {
    let mut document = CircuitAncestors {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        circuit_id: ancestor_circuit_id(data, circuit_id),
        parent_node_id: data
            .parent_node
            .as_ref()
            .and_then(|parent| parent.id.clone()),
        effective_rate_mbps: data.effective_rate_mbps.map(DownUpF32Transit::from),
        sites: None,
    };
    match chain {
        Ok(sites) => document.sites = Some(sites),
        Err(failure) => {
            document.state = "unavailable".to_string();
            document.unavailable_reasons = vec![failure.reason().to_string()];
        }
    }
    document
}

/// One circuit's ancestor chain, or `None` when the daemon does not know the
/// circuit at all.
///
/// The known-circuit test is the same lookup `/circuit/{circuit_id}` uses, and
/// the parent is the same effective → canonical → circuit-node resolution it
/// performs, so the API cannot report a different parent than the circuit page.
fn circuit_ancestors(circuit_id: &str) -> Option<CircuitAncestors> {
    let data = daemon_circuit::circuit_by_id_data(circuit_id)?;
    let Some(parent) = data.parent_node.clone() else {
        return Some(CircuitAncestors::unavailable(
            &ancestor_circuit_id(&data, circuit_id),
            REASON_EFFECTIVE_PARENT_UNRESOLVED,
        ));
    };

    let chain = lqos_network_devices::with_network_json_read(|net_json| {
        let nodes = net_json.get_nodes_when_ready();
        if nodes.is_empty() {
            // The same condition `/tree/circuits` reports as not-ready: the map
            // has not loaded, so this is not "the parent is missing".
            return Err(ChainFailure::TreeNotReady);
        }
        let links: Vec<TreeLink<'_>> = nodes.iter().map(TreeLink::from_node).collect();
        ancestor_chain(&links, &parent)
    });
    Some(ancestors_document(&data, circuit_id, chain))
}

fn daemon_tree_sort(sort: TreeCircuitSort) -> daemon_tree::TreeAttachedCircuitsSort {
    match sort {
        TreeCircuitSort::CircuitName => daemon_tree::TreeAttachedCircuitsSort::CircuitName,
        TreeCircuitSort::LastSeen => daemon_tree::TreeAttachedCircuitsSort::LastSeen,
        TreeCircuitSort::ThroughputDown => daemon_tree::TreeAttachedCircuitsSort::ThroughputDown,
        TreeCircuitSort::ThroughputUp => daemon_tree::TreeAttachedCircuitsSort::ThroughputUp,
    }
}

fn api_tree_sort(sort: &daemon_tree::TreeAttachedCircuitsSort) -> TreeCircuitSort {
    match sort {
        daemon_tree::TreeAttachedCircuitsSort::CircuitName => TreeCircuitSort::CircuitName,
        daemon_tree::TreeAttachedCircuitsSort::LastSeen => TreeCircuitSort::LastSeen,
        daemon_tree::TreeAttachedCircuitsSort::ThroughputDown => TreeCircuitSort::ThroughputDown,
        daemon_tree::TreeAttachedCircuitsSort::ThroughputUp => TreeCircuitSort::ThroughputUp,
    }
}

/// The live block of a tree row, or `None` when the snapshot had no row for it.
fn tree_live_row(row: &daemon_tree::TreeAttachedCircuitRow, live_present: bool) -> Option<LiveRow> {
    if !live_present {
        return None;
    }
    Some(LiveRow::new(
        DownUpTransit::from(row.bytes_per_second),
        row.rtt_current_p50_nanos.into(),
        row.qoo.into(),
        packets_from_sample(row.tcp_retransmit_sample),
        retransmits_from_sample(row.tcp_retransmit_sample),
        // The tree snapshot publishes an age, with `u64::MAX` for "never seen".
        (row.last_seen_nanos != u64::MAX).then_some(row.last_seen_nanos),
    ))
}

/// One attached row, capped where the nested lists would otherwise be unbounded.
fn attached_row(row: &daemon_tree::TreeAttachedCircuitRow, live_present: bool) -> AttachedRow {
    let device_names_truncated = row.device_names.len() > MAX_NESTED_LIST;
    let ip_addrs_truncated = row.ip_addrs.len() > MAX_NESTED_LIST;
    AttachedRow {
        circuit_id: row.circuit_id.clone(),
        circuit_name: row.circuit_name.clone(),
        parent_node: row.parent_node.clone(),
        plan_mbps: DownUpF32Transit::from(row.plan_mbps),
        device_names: row
            .device_names
            .iter()
            .take(MAX_NESTED_LIST)
            .cloned()
            .collect(),
        device_names_truncated,
        ip_addrs: row.ip_addrs.iter().take(MAX_NESTED_LIST).cloned().collect(),
        ip_addrs_truncated,
        ethernet_cap_badge: row.ethernet_cap_badge.clone(),
        live: tree_live_row(row, live_present),
    }
}

/// The tree document for one built page, with the producer's echoed query.
fn attached_page_document(
    page: &daemon_tree::TreeAttachedCircuitsPageWithLive,
    request: &TreeCircuitsRequest,
) -> AttachedPage {
    let echoed = &page.page.query;
    let rows = page
        .page
        .rows
        .iter()
        .map(|row| attached_row(row, page.live_circuit_ids.contains(&row.circuit_id)))
        .collect();
    AttachedPage {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        query: TreeCircuitsPageQuery {
            node_id: echoed
                .node_id
                .clone()
                .unwrap_or_else(|| request.node_id.clone()),
            page: echoed.page.unwrap_or(request.page),
            page_size: echoed.page_size.unwrap_or(request.page_size),
            search: echoed.search.clone(),
            sort: echoed
                .sort
                .as_ref()
                .map(api_tree_sort)
                .unwrap_or(request.sort),
            descending: echoed.descending.unwrap_or(request.descending),
        },
        total_rows: Some(page.page.total_rows),
        rows: Some(rows),
    }
}

/// The tree document for one node lookup.
///
/// `build` runs only for a Known node: an unknown id must not pay for a catalog
/// scan, and a tree that has not loaded must be reported as not-ready rather than
/// as an unknown node.
fn tree_circuit_page(
    lookup: daemon_tree::TreeCircuitNodeLookup,
    request: &TreeCircuitsRequest,
    build: impl FnOnce() -> daemon_tree::TreeAttachedCircuitsPageWithLive,
) -> Option<AttachedPage> {
    match lookup {
        daemon_tree::TreeCircuitNodeLookup::NotReady => {
            Some(AttachedPage::unavailable(request, REASON_TREE_NOT_READY))
        }
        daemon_tree::TreeCircuitNodeLookup::Unknown => None,
        daemon_tree::TreeCircuitNodeLookup::Known => {
            Some(attached_page_document(&build(), request))
        }
    }
}

/// One page of the selected tree node's attached circuits, or `None` when the
/// loaded tree carries no such node.
fn tree_circuits(request: TreeCircuitsRequest) -> Option<AttachedPage> {
    let lookup = daemon_tree::tree_node_lookup(&request.node_id);
    tree_circuit_page(lookup, &request, || {
        daemon_tree::tree_attached_circuits_with_live(daemon_tree::TreeAttachedCircuitsQuery {
            node_id: Some(request.node_id.clone()),
            node_path: None,
            page: Some(request.page),
            page_size: Some(request.page_size),
            search: request.search.clone(),
            sort: Some(daemon_tree_sort(request.sort)),
            descending: Some(request.descending),
        })
    })
}

/// One row of the live batch, in the shape both the batch and the tree publish.
fn live_circuit_row(row: &daemon_live::CircuitLiveMetrics) -> LiveCircuitRow {
    LiveCircuitRow {
        circuit_id: row.circuit_id.clone(),
        live: LiveRow {
            bytes_per_second: DownUpTransit::from(row.bytes_per_second),
            rtt_current_p50_nanos: row.rtt_current_p50_nanos.into(),
            qoo: row.qoo.into(),
            tcp_packets: packets_from_sample(row.tcp_retransmit_sample),
            tcp_retransmits: retransmits_from_sample(row.tcp_retransmit_sample),
            last_seen_age_nanos: (row.last_seen_nanos != u64::MAX).then_some(row.last_seen_nanos),
            source: Some(
                match row.source {
                    daemon_live::CircuitStatsSource::Kernel => "kernel",
                    daemon_live::CircuitStatsSource::Bridge => "bridge",
                }
                .to_string(),
            ),
            stale: Some(row.stale),
        },
    }
}

/// The live metrics of one bounded batch of circuit ids, in request order.
///
/// Ids the live map has no row for are reported as `missing_ids`, never as a
/// zeroed row. A bridge that is running but has not delivered its first poll has
/// measured nothing, so the batch is explicitly unavailable rather than empty.
fn circuits_live(ids: Vec<String>) -> LiveBatch {
    if bridge_first_poll_pending() {
        return LiveBatch {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![REASON_BRIDGE_FIRST_POLL_PENDING.to_string()],
            missing_ids: None,
            rows: None,
        };
    }

    let rows = daemon_live::circuit_live_metrics(&daemon_live::CircuitMetricsQuery {
        circuit_ids: ids.clone(),
    });
    live_batch_from(&ids, &rows)
}

/// The batch document for one lookup result. PURE.
///
/// The lookup preserves request order, so the rows do too; every requested id
/// the result does not carry is a `missing_id` rather than a zeroed row.
fn live_batch_from(ids: &[String], rows: &[daemon_live::CircuitLiveMetrics]) -> LiveBatch {
    let resolved: FxHashSet<&str> = rows.iter().map(|row| row.circuit_id.as_str()).collect();
    LiveBatch {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        missing_ids: Some(
            ids.iter()
                .filter(|id| !resolved.contains(id.as_str()))
                .cloned()
                .collect(),
        ),
        rows: Some(rows.iter().map(live_circuit_row).collect()),
    }
}

// ---------------------------------------------------------------------------
// Fleet: ACM v2 virtual lanes and the Shaping Impact report.
// ---------------------------------------------------------------------------

/// Whether the fleet sources exist at all.
///
/// The ACM v2 and Impact trackers are recorded by the bridge's poll, so on a
/// kernel node they have never measured anything and on a bridge node they are
/// empty until the first poll lands.
fn fleet_source_reason() -> Option<&'static str> {
    if !crate::bridge_analytics::is_active() {
        return Some(REASON_BRIDGE_INACTIVE);
    }
    if bridge_first_poll_pending() {
        return Some(REASON_BRIDGE_FIRST_POLL_PENDING);
    }
    None
}

/// One page of the selected section, plus its size before paging.
fn page_section<T>(rows: Vec<T>, request_page: usize, page_size: usize) -> (Vec<T>, usize) {
    let total_rows = rows.len();
    let start = request_page.saturating_mul(page_size);
    let page = if start >= total_rows {
        Vec::new()
    } else {
        rows.into_iter().skip(start).take(page_size).collect()
    };
    (page, total_rows)
}

fn lane_row(row: &crate::node_manager::ws::messages::AcmV2LaneSummaryRow) -> LaneRow {
    LaneRow {
        circuit_id: row.circuit_id.clone(),
        circuit_name: row.circuit_name.clone(),
        parent_node: row.parent_node.clone(),
        reason: row.reason.clone(),
        attention_reason: row.attention_reason.clone(),
        active_secs: row.active_secs,
        entry_peak_delta_us: row.entry_peak_delta_us,
        overflow_drops: row.overflow_drops,
        lane: Some(row.lane.into()),
    }
}

fn drive_lane_impact(impact: &crate::bridge_analytics::VirtualLanesImpactSummary) -> LaneImpact {
    LaneImpact {
        median_entry_delta_us: impact.median_entry_delta_us,
        median_current_delta_us: impact.median_current_delta_us,
        latency_reduction_pct: impact.latency_reduction_pct,
        unique_circuits_24h: impact.unique_circuits_24h,
        episodes_24h: impact.episodes_24h,
        preserved_plan_bps: impact.preserved_plan_bps,
        shared_veto_nodes_24h: impact.shared_veto_nodes_24h,
        history_uptime_secs: impact.history_uptime_secs,
    }
}

fn lane_history_point(
    point: &crate::bridge_analytics::VirtualLaneHistoryPoint,
) -> LaneHistoryPoint {
    LaneHistoryPoint {
        unix_secs: point.unix_secs,
        active_lanes_max: point.active_lanes_max,
        median_entry_delta_us: point.median_entry_delta_us,
        median_current_delta_us: point.median_current_delta_us,
        shared_veto_nodes: point.shared_veto_nodes,
    }
}

/// One section of the ACM v2 fleet, mapped by the same pure function the Virtual
/// Lanes page uses.
fn virtual_lanes(request: VirtualLanesRequest) -> VirtualLanesReport {
    if let Some(reason) = fleet_source_reason() {
        return VirtualLanesReport::unavailable(&request, reason);
    }

    let snapshot = crate::bridge_analytics::acm_v2_snapshot();
    let tracker = crate::bridge_analytics::virtual_lanes_impact_snapshot();
    let overrides = crate::acm_overrides::all_overrides();
    let overrides_load_failed = crate::acm_overrides::is_load_failed();
    let global_default_enabled = lqos_config::load_config()
        .map(|config| config.tuning.virtual_lanes_enabled)
        .unwrap_or_else(|_| {
            snapshot
                .as_ref()
                .as_ref()
                .is_some_and(|found| found.enabled)
        });
    let summary = crate::node_manager::ws::acm_v2_summary_data_with_context(
        snapshot.as_ref().as_ref(),
        &tracker,
        global_default_enabled,
        overrides.as_ref(),
        overrides_load_failed,
    );

    // The tracker's maps are never published: only these sections are.
    let mut lanes: Vec<LaneRow> = summary.active_lanes.iter().map(lane_row).collect();
    lanes.sort_by(|left, right| {
        left.circuit_id.cmp(&right.circuit_id).then_with(|| {
            left.lane
                .map(|lane| lane.lane_epoch)
                .cmp(&right.lane.map(|lane| lane.lane_epoch))
        })
    });
    let mut shared_nodes: Vec<SharedNodeRow> = summary
        .shared_nodes
        .iter()
        .map(|node| SharedNodeRow {
            node_id: node.node_id,
            node_name: node.node_name.clone(),
            signals: node.signals,
        })
        .collect();
    shared_nodes.sort_by_key(|node| node.node_id);
    let override_rows: Vec<LaneOverrideRow> = overrides
        .iter()
        .map(|(circuit_id, enabled)| LaneOverrideRow {
            circuit_id: circuit_id.clone(),
            enabled: *enabled,
        })
        .collect();

    let mut reasons = Vec::new();
    if overrides_load_failed {
        reasons.push(REASON_ACM_OVERRIDES_UNREADABLE.to_string());
    }

    let mut report = VirtualLanesReport {
        state: if reasons.is_empty() { "ok" } else { "partial" }.to_string(),
        unavailable_reasons: reasons,
        enabled: Some(summary.enabled),
        global_default_enabled: Some(summary.global_default_enabled),
        overrides_load_failed: Some(summary.overrides_load_failed),
        // A failed override read leaves the counts unknown, not zero.
        overrides_opt_in: (!overrides_load_failed)
            .then(|| u32::try_from(summary.overrides_opt_in).unwrap_or(u32::MAX)),
        overrides_exclude: (!overrides_load_failed)
            .then(|| u32::try_from(summary.overrides_exclude).unwrap_or(u32::MAX)),
        tracked_dirs: Some(summary.tracked_dirs),
        monitored_circuits: Some(u32::try_from(summary.monitored_circuits).unwrap_or(u32::MAX)),
        shared_node_signals: Some(summary.shared_node_signals),
        flagged_lanes_now: Some(summary.flagged_lanes_now),
        impact: Some(drive_lane_impact(&summary.impact)),
        query: VirtualLanesQueryEcho::from(&request),
        total_rows: None,
        lanes: None,
        shared_nodes: None,
        overrides: None,
        history: None,
    };

    match request.section {
        LaneSection::ActiveLanes => {
            let (page, total) = page_section(lanes, request.page, request.page_size);
            report.lanes = Some(page);
            report.total_rows = Some(total);
        }
        LaneSection::SharedNodes => {
            let (page, total) = page_section(shared_nodes, request.page, request.page_size);
            report.shared_nodes = Some(page);
            report.total_rows = Some(total);
        }
        LaneSection::Overrides => {
            if overrides_load_failed {
                // The store could not be read: the list is unknown, not empty.
                report.overrides = None;
                report.total_rows = None;
            } else {
                let (page, total) = page_section(override_rows, request.page, request.page_size);
                report.overrides = Some(page);
                report.total_rows = Some(total);
            }
        }
    }

    // No window means no history work at all.
    if let Some(window_mins) = request.window_mins {
        report.history = Some(
            crate::bridge_analytics::virtual_lanes_history(window_mins)
                .iter()
                .map(lane_history_point)
                .collect(),
        );
    }
    report
}

fn impact_tin(tin: &crate::bridge_analytics::impact_tracker::ImpactTinSummary) -> ImpactTin {
    ImpactTin {
        tin_key: tin.tin_key.clone(),
        // The producer's `bytes_per_sec` already multiplies each tick's bytes by
        // eight; the published name states the unit that was always there.
        throughput_bps: tin.bytes_per_sec,
        traffic_share_pct: tin.traffic_share_pct,
        sojourn_p50_us: tin.sojourn_p50_us,
        sojourn_p95_us: tin.sojourn_p95_us,
        backlog_bytes: tin.backlog_bytes,
        active_circuits: tin.active_circuits,
    }
}

fn impact_subscriber(
    row: &crate::bridge_analytics::impact_tracker::ImpactSubscriberWinRow,
) -> ImpactSubscriber {
    ImpactSubscriber {
        circuit_id: row.circuit_id.clone(),
        circuit_name: row.circuit_name.clone(),
        parent_node: row.parent_node.clone(),
        down_bps: row.down_bps,
        plan_down_bps: row.plan_down_bps,
        sojourn_p99_us: row.sojourn_p99_us,
        ecn_marks_per_sec: row.ecn_marks_per_sec,
        codel_drops_per_sec: row.codel_drops_per_sec,
        vl_aqm_marks_per_sec: row.vl_aqm_marks_per_sec,
        vl_aqm_drops_per_sec: row.vl_aqm_drops_per_sec,
        vl_active: row.vl_active,
        vl_delta_saved_us: row.vl_delta_saved_us,
        vl_before_delta_us: row.vl_before_delta_us,
        vl_after_delta_us: row.vl_after_delta_us,
        qoo_score: row.qoo_score,
        acm_class: row.acm_class.clone(),
        ethernet_capped: row.ethernet_capped,
    }
}

fn impact_history_point(point: &crate::bridge_analytics::ImpactHistoryPoint) -> ImpactHistoryPoint {
    ImpactHistoryPoint {
        unix_secs: point.unix_secs,
        throughput_down_bps: point.throughput_down_bps,
        throughput_up_bps: point.throughput_up_bps,
        rtt_p50_ms: point.rtt_p50_ms,
        rtt_p90_ms: point.rtt_p90_ms,
        cake_sojourn_p50_ms: point.cake_sojourn_p50_ms,
        cake_sojourn_p95_ms: point.cake_sojourn_p95_ms,
        active_protected_circuits: point.active_protected_circuits,
        ecn_marks_per_sec: point.ecn_marks_per_sec,
        codel_drops_per_sec: point.codel_drops_per_sec,
        overflow_drops_per_sec: point.overflow_drops_per_sec,
    }
}

/// The fleet Shaping Impact report.
fn impact(request: ImpactRequest) -> ImpactReport {
    if let Some(reason) = fleet_source_reason() {
        return ImpactReport::unavailable(&request, reason);
    }

    let summary = crate::bridge_analytics::impact_summary_snapshot();
    let (subscribers, total_subscribers) = page_section(
        summary
            .top_subscribers
            .iter()
            .map(impact_subscriber)
            .collect(),
        request.page,
        request.page_size,
    );
    // No window means no history work at all.
    let history = request.window_mins.map(|window_mins| {
        crate::bridge_analytics::impact_history(window_mins)
            .iter()
            .map(impact_history_point)
            .collect()
    });

    ImpactReport {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        observe_mode: Some(summary.observe_mode),
        stale: Some(summary.stale),
        kpis: Some(ImpactKpis {
            monitored_circuits: summary.monitored_circuits,
            active_flows: summary.active_flows,
            throughput_down_bps: summary.throughput_down_bps,
            throughput_up_bps: summary.throughput_up_bps,
            fleet_rtt_p50_ms: summary.fleet_rtt_p50_ms,
            fleet_rtt_p90_ms: summary.fleet_rtt_p90_ms,
            dns_p50_ms: summary.dns_p50_ms,
            dns_p90_ms: summary.dns_p90_ms,
            cake_sojourn_p50_us: summary.cake_sojourn_p50_us,
            cake_sojourn_p95_us: summary.cake_sojourn_p95_us,
            voice_sojourn_p95_us: summary.voice_sojourn_p95_us,
            video_sojourn_p95_us: summary.video_sojourn_p95_us,
            voice_video_sojourn_p95_us: summary.voice_video_sojourn_p95_us,
            cake_active_circuits_now: summary.cake_active_circuits_now,
            cake_paced_circuits_24h: summary.cake_paced_circuits_24h,
            total_protected_circuits_24h: summary.total_protected_circuits_24h,
            ecn_marks_per_sec: summary.ecn_marks_per_sec,
            codel_drops_per_sec: summary.codel_drops_per_sec,
            overflow_drops_per_sec: summary.overflow_drops_per_sec,
            ecn_marks_24h: summary.ecn_marks_24h,
            codel_drops_24h: summary.codel_drops_24h,
            overflow_drops_24h: summary.overflow_drops_24h,
            zero_loss_ecn_pct_24h: summary.zero_loss_ecn_pct_24h,
            // Observe mode never enforced anything, so the producer leaves this
            // null; publish that, never a perfect score.
            overflow_free_pct_24h: summary.overflow_free_pct_24h,
            history_uptime_secs: summary.history_uptime_secs,
        }),
        tins: Some(summary.tins.iter().map(impact_tin).collect()),
        qoo: Some(ImpactQoo {
            excellent: summary.qoo.excellent,
            good: summary.qoo.good,
            fair: summary.qoo.fair,
            poor: summary.qoo.poor,
            unscored: summary.qoo.unscored,
            scored_total: summary.qoo.scored_total,
            healthy_pct: summary.qoo.healthy_pct,
            busy_circuits_now: summary.qoo.busy_circuits_now,
            busy_healthy_now: summary.qoo.busy_healthy_now,
            busy_circuits_24h: summary.qoo.busy_circuits_24h,
            busy_healthy_24h: summary.qoo.busy_healthy_24h,
            busy_healthy_pct_24h: summary.qoo.busy_healthy_pct_24h,
        }),
        congestion_attribution: Some(ImpactAttribution {
            local_wifi: summary.congestion_attribution.local_wifi,
            shared_ap: summary.congestion_attribution.shared_ap,
            plan_limit: summary.congestion_attribution.plan_limit,
            healthy: summary.congestion_attribution.healthy,
            ambiguous: summary.congestion_attribution.ambiguous,
            unclassified: summary.congestion_attribution.unclassified,
        }),
        stormguard: Some(StormGuardLayer {
            enabled: summary.stormguard.enabled,
            monitored_sites: summary.stormguard.monitored_sites,
            clamped_sites_now: summary.stormguard.clamped_sites_now,
            interventions_24h: summary.stormguard.interventions_24h,
        }),
        ethernet_caps: Some(EthernetCapsLayer {
            total_capped: summary.ethernet_caps.total_capped,
            circuits_capped: summary.ethernet_caps.circuits_capped,
            nodes_capped: summary.ethernet_caps.nodes_capped,
            ten_m_count: summary.ethernet_caps.ten_m_count,
            hundred_m_count: summary.ethernet_caps.hundred_m_count,
            prevented_overdrive_down_mbps: summary.ethernet_caps.prevented_overdrive_down_mbps,
        }),
        peak_comparison: summary
            .peak_comparison
            .as_ref()
            .map(|peak| ImpactPeakComparison {
                peak_window_start_unix: peak.peak_window_start_unix,
                peak_throughput_bps: peak.peak_throughput_bps,
                peak_rtt_p90_ms: peak.peak_rtt_p90_ms,
                peak_sojourn_p95_ms: peak.peak_sojourn_p95_ms,
                idle_rtt_p90_ms: peak.idle_rtt_p90_ms,
                idle_sojourn_p95_ms: peak.idle_sojourn_p95_ms,
                peak_vs_idle_rtt_delta_ms: peak.peak_vs_idle_rtt_delta_ms,
            }),
        query: ImpactQueryEcho::from(&request),
        total_rows: Some(total_subscribers),
        subscribers: Some(subscribers),
        history,
    }
}

#[cfg(test)]
mod tests {
    use lqos_api::api::{
        ExecutiveEntityKind, ExecutiveHeatmapSort, ExecutiveLeaderboardKind, UNIT_MBPS,
        UNIT_UTILIZATION_PERCENT,
    };

    use super::{
        ChainFailure, SiteHop, TreeLink, activity_asn_row, activity_flow_row, ancestor_chain,
        ancestors_document, attached_row, attachment_mode_str, board_row, coverage_readers,
        daemon_activity, daemon_circuit, daemon_descending, daemon_live, daemon_topology,
        daemon_tree, drive_lane_impact, flow_page_query, global_heat_blocks, heat_row,
        impact_history_point, impact_subscriber, impact_tin, lane_row, live_batch_from,
        nanos_or_null, oversubscribed_as_leaderboard, page_section, retransmit_percent,
        sorted_node_page, summary_state, top_asn_as_leaderboard, topology_node, topology_page,
        tree_circuit_page,
    };
    use crate::node_manager::local_api::executive as daemon;

    /// One daemon heatmap block set: `download` percent, 12 ms RTT, 2%
    /// retransmit, in every slot.
    fn heatmap_blocks(download: f32) -> lqos_utils::HeatmapBlocks {
        lqos_utils::HeatmapBlocks {
            download: [Some(download); 15],
            upload: [Some(download); 15],
            rtt: [Some(12.0); 15],
            rtt_p50_down: [Some(12.0); 15],
            rtt_p50_up: [Some(12.0); 15],
            rtt_p90_down: [Some(18.0); 15],
            rtt_p90_up: [Some(18.0); 15],
            retransmit: [Some(2.0); 15],
            retransmit_down: [Some(2.0); 15],
            retransmit_up: [Some(2.0); 15],
        }
    }

    fn heatmap_row(kind: daemon::ExecutiveEntityKind) -> daemon::ExecutiveHeatmapPageRow {
        daemon::ExecutiveHeatmapPageRow {
            row_key: "site:tower-1".to_string(),
            entity_kind: kind,
            label: "Tower One".to_string(),
            circuit_id: None,
            asn: None,
            tree: Some(daemon::ExecutiveTreeLocator {
                node_id: Some("site-1".to_string()),
                node_path: Some(vec!["Root".to_string()]),
                parent_index: Some(0),
            }),
            scalar_blocks: Some(daemon::ExecutiveScalarBlocks {
                values: vec![Some(25.0); 15],
            }),
            split_blocks: None,
            rtt_blocks: None,
        }
    }

    /// The global blocks keep all fifteen one-minute slots and state their unit:
    /// the global denominator is the sum of circuit plans, so the value is a
    /// percentage of configured capacity.
    #[test]
    fn the_global_blocks_publish_utilization_percent() {
        let blocks = global_heat_blocks(&heatmap_blocks(25.0));
        assert_eq!(blocks.unit, UNIT_UTILIZATION_PERCENT);
        assert_eq!(blocks.download.len(), 15);
        assert_eq!(blocks.upload.len(), 15);
        assert_eq!(blocks.download[14], Some(25.0));
        assert_eq!(blocks.rtt[0], Some(12.0));
        assert_eq!(blocks.retransmit[0], Some(2.0));
    }

    /// A heatmap row carries its unit and its own blocks; an ASN row is Mbps
    /// while a site row is a utilization percentage, and no document mixes them.
    #[test]
    fn a_heat_row_carries_the_unit_of_the_requested_kind() {
        let site = heat_row(
            &heatmap_row(daemon::ExecutiveEntityKind::Site),
            UNIT_UTILIZATION_PERCENT,
        );
        assert_eq!(site.unit, UNIT_UTILIZATION_PERCENT);
        assert_eq!(site.entity_kind, ExecutiveEntityKind::Site);
        assert_eq!(
            site.scalar.as_ref().map(|blocks| blocks.values[0]),
            Some(Some(25.0))
        );
        assert_eq!(
            site.tree.as_ref().and_then(|tree| tree.parent_index),
            Some(0)
        );
        assert_eq!(
            site.tree.as_ref().and_then(|tree| tree.node_id.as_deref()),
            Some("site-1")
        );

        let asn = heat_row(&heatmap_row(daemon::ExecutiveEntityKind::Asn), UNIT_MBPS);
        assert_eq!(asn.unit, UNIT_MBPS);
        assert_eq!(asn.entity_kind, ExecutiveEntityKind::Asn);
    }

    /// The five ranked views all publish into one row shape, keeping the rank
    /// order's fields and leaving the fields a view does not carry null.
    #[test]
    fn every_leaderboard_view_maps_into_one_row_shape() {
        let worst = board_row(&daemon::ExecutiveLeaderboardRow::WorstSiteByRtt {
            row_key: "site:tower-1".to_string(),
            site_name: "Tower One".to_string(),
            tree: Some(daemon::ExecutiveTreeLocator::default()),
            median_rtt_ms: 12.0,
            avg_down_util: Some(25.0),
            avg_up_util: Some(20.0),
        });
        assert_eq!(worst.kind, ExecutiveLeaderboardKind::WorstSitesByRtt);
        assert_eq!(worst.site_name.as_deref(), Some("Tower One"));
        assert_eq!(worst.median_rtt_ms, Some(12.0));
        assert_eq!(worst.avg_down_util, Some(25.0));
        assert_eq!(worst.total_bytes_15m, None);
        assert_eq!(worst.cap_down, None);

        let oversubscribed = board_row(&oversubscribed_as_leaderboard(
            &daemon::ExecutiveOversubscribedSiteRow {
                row_key: "site:tower-1".to_string(),
                site_name: "Tower One".to_string(),
                tree: None,
                ratio_down: Some(2.0),
                ratio_up: Some(1.5),
                ratio_max: Some(2.0),
                cap_down: 100.0,
                cap_up: 100.0,
                sub_down: 200.0,
                sub_up: 150.0,
                avg_down_util: Some(80.0),
                avg_up_util: Some(70.0),
                median_rtt_ms: Some(12.0),
            },
        ));
        assert_eq!(
            oversubscribed.kind,
            ExecutiveLeaderboardKind::OversubscribedSites
        );
        assert_eq!(oversubscribed.cap_down, Some(100.0));
        assert_eq!(oversubscribed.sub_down, Some(200.0));
        assert_eq!(oversubscribed.ratio_max, Some(2.0));
        assert_eq!(oversubscribed.total_bytes_15m, None);

        let site_upgrade = board_row(&daemon::ExecutiveLeaderboardRow::SiteDueUpgrade {
            row_key: "site:tower-1".to_string(),
            site_name: "Tower One".to_string(),
            tree: None,
            avg_down_util: 85.0,
            avg_up_util: 80.0,
        });
        assert_eq!(site_upgrade.kind, ExecutiveLeaderboardKind::SitesDueUpgrade);
        assert_eq!(site_upgrade.avg_down_util, Some(85.0));
        assert_eq!(site_upgrade.median_rtt_ms, None);

        let circuit_upgrade = board_row(&daemon::ExecutiveLeaderboardRow::CircuitDueUpgrade {
            row_key: "circuit:1".to_string(),
            circuit_id: "circuit-1".to_string(),
            circuit_name: "Circuit One".to_string(),
            avg_down_util: 92.0,
            avg_up_util: 81.0,
        });
        assert_eq!(
            circuit_upgrade.kind,
            ExecutiveLeaderboardKind::CircuitsDueUpgrade
        );
        assert_eq!(circuit_upgrade.circuit_id.as_deref(), Some("circuit-1"));
        assert_eq!(circuit_upgrade.site_name, None);
        assert_eq!(circuit_upgrade.avg_up_util, Some(81.0));

        let asn = board_row(&top_asn_as_leaderboard(&daemon::ExecutiveTopAsnRow {
            row_key: "asn:64500".to_string(),
            asn: 64_500,
            asn_name: Some("Example Transit".to_string()),
            total_bytes_15m: 60_000_000,
            median_rtt_ms: Some(12.0),
            median_retransmit_pct: Some(2.0),
        }));
        assert_eq!(asn.kind, ExecutiveLeaderboardKind::TopAsnsByTraffic);
        assert_eq!(asn.asn, Some(64_500));
        assert_eq!(asn.total_bytes_15m, Some(60_000_000));
        assert_eq!(asn.median_retransmit_pct, Some(2.0));
        assert_eq!(
            asn.cap_down, None,
            "a traffic ranking has no cap; null is not zero"
        );
    }

    /// The daemon's label sort runs ascending and reverses when its flag is
    /// false, so the API's "largest/last first" is the opposite for labels.
    #[test]
    fn the_label_order_is_inverted_for_the_daemon() {
        assert!(!daemon_descending(ExecutiveHeatmapSort::Label, true));
        assert!(daemon_descending(ExecutiveHeatmapSort::Label, false));
        assert!(daemon_descending(ExecutiveHeatmapSort::LatestValue, true));
        assert!(!daemon_descending(ExecutiveHeatmapSort::LatestValue, false));
        assert!(!daemon_descending(ExecutiveHeatmapSort::SampleCount, false));
    }

    /// The tri-state follows the sections that were actually filled: one
    /// missing source is partial, every source missing is unavailable, and no
    /// reasons at all is ok.
    #[test]
    fn the_summary_state_follows_the_sections_that_were_filled() {
        assert_eq!(summary_state(&[], true), "ok");
        assert_eq!(
            summary_state(&["catalog_not_loaded".to_string()], true),
            "partial"
        );
        assert_eq!(
            summary_state(&["catalog_not_loaded".to_string()], false),
            "unavailable"
        );
    }

    // ---- step 3: topology, ancestors, tree-attached and the live batch ----

    use lqos_api::api::{
        AttachedRow, MAX_NESTED_LIST, REASON_ATTACHMENT_HEALTH_UNAVAILABLE,
        REASON_PARENT_CHAIN_BROKEN, REASON_PARENT_CHAIN_CYCLE, REASON_PARENT_IS_CIRCUIT_NODE,
        REASON_PARENT_NAME_AMBIGUOUS, REASON_PARENT_NOT_IN_TREE, REASON_TREE_NOT_READY,
        TopologyNode, TopologyRequest, TreeCircuitSort, TreeCircuitsRequest,
    };
    use lqos_api::transit_types::DownUpF32Transit;

    /// One tree node with the identity fields the ancestor walk reads.
    fn tree_node<'a>(
        id: Option<&'a str>,
        name: &'a str,
        parent: Option<usize>,
        node_type: Option<&'a str>,
    ) -> TreeLink<'a> {
        TreeLink {
            id,
            name,
            immediate_parent: parent,
            node_type,
        }
    }

    fn parent_node(
        id: Option<&str>,
        name: &str,
        tree_index: Option<usize>,
    ) -> daemon_circuit::CircuitParentNode {
        daemon_circuit::CircuitParentNode {
            name: name.to_string(),
            id: id.map(str::to_string),
            tree_index,
        }
    }

    /// Root(0) <- Middle(1) <- Child(2)
    fn three_level_tree() -> Vec<TreeLink<'static>> {
        vec![
            tree_node(None, "Root", None, None),
            tree_node(Some("site-middle"), "Middle Site", Some(0), None),
            tree_node(Some("site-child"), "Child Site", Some(1), None),
        ]
    }

    #[test]
    fn the_ancestor_walk_runs_from_the_parent_to_the_root_inclusive() {
        let chain = ancestor_chain(
            &three_level_tree(),
            &parent_node(Some("site-child"), "Child Site", None),
        )
        .expect("the chain resolves");
        assert_eq!(
            chain.iter().map(|hop| hop.tree_index).collect::<Vec<_>>(),
            vec![2, 1, 0]
        );
        assert_eq!(chain[0].node_id.as_deref(), Some("site-child"));
        assert_eq!(chain[0].hash, lqos_utils::hash_to_i64("site-child"));
        assert_eq!(
            chain[0].lts_site_hash,
            Some(lqos_utils::hash_to_i64("Child Site")),
            "the statistics join hashes the display name as the tree carries it"
        );
        assert!(!chain[0].synthetic);
        assert!(chain[2].synthetic);
        assert_eq!(chain[2].node_id, None);
        assert_eq!(
            chain[2].lts_site_hash, None,
            "the root has no statistics join"
        );
    }

    #[test]
    fn a_parent_that_is_the_root_is_a_single_hop() {
        let chain = ancestor_chain(&three_level_tree(), &parent_node(None, "Root", None))
            .expect("the root resolves by its unique name");
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].tree_index, 0);
        assert!(chain[0].synthetic);
    }

    /// A snapshot-local index is only trusted when the node there still carries
    /// this parent's identity.
    #[test]
    fn a_stale_tree_index_is_not_trusted_over_the_identity() {
        let tree = three_level_tree();
        // Index 2 is the child; the parent claims that index but a different id.
        let by_id = ancestor_chain(
            &tree,
            &parent_node(Some("site-middle"), "Middle Site", Some(2)),
        )
        .expect("the id wins over the stale index");
        assert_eq!(by_id[0].tree_index, 1);
        assert_eq!(by_id[0].node_id.as_deref(), Some("site-middle"));
    }

    #[test]
    fn a_missing_id_never_falls_through_to_a_same_name_site() {
        let tree = three_level_tree();
        let failure = ancestor_chain(&tree, &parent_node(Some("site-gone"), "Middle Site", None))
            .expect_err("an unknown id is not a name lookup");
        assert_eq!(failure, ChainFailure::NotInTree);
        assert_eq!(failure.reason(), REASON_PARENT_NOT_IN_TREE);
    }

    #[test]
    fn an_ambiguous_name_is_refused_rather_than_guessed() {
        let mut tree = three_level_tree();
        tree.push(tree_node(Some("site-twin"), "Middle Site", Some(0), None));
        let failure = ancestor_chain(&tree, &parent_node(None, "Middle Site", None))
            .expect_err("two sites share the name");
        assert_eq!(failure, ChainFailure::AmbiguousName);
        assert_eq!(failure.reason(), REASON_PARENT_NAME_AMBIGUOUS);
    }

    #[test]
    fn a_cycle_in_the_parent_links_is_reported_as_such() {
        let tree = vec![
            tree_node(None, "Root", None, None),
            tree_node(Some("site-a"), "A", Some(2), None),
            tree_node(Some("site-b"), "B", Some(1), None),
        ];
        let failure = ancestor_chain(&tree, &parent_node(Some("site-a"), "A", None))
            .expect_err("a->2, 2->1, 1->2 never reaches the root");
        assert_eq!(failure, ChainFailure::Cycle);
        assert_eq!(failure.reason(), REASON_PARENT_CHAIN_CYCLE);
    }

    #[test]
    fn a_broken_link_is_reported_as_such() {
        // A node above the root with no parent link, and an out-of-range index.
        let mut tree = three_level_tree();
        tree[1].immediate_parent = None;
        let failure = ancestor_chain(&tree, &parent_node(Some("site-child"), "Child Site", None))
            .expect_err("the middle site has no parent link");
        assert_eq!(failure, ChainFailure::Broken);
        assert_eq!(failure.reason(), REASON_PARENT_CHAIN_BROKEN);

        let mut tree = three_level_tree();
        tree[1].immediate_parent = Some(99);
        let failure = ancestor_chain(&tree, &parent_node(Some("site-child"), "Child Site", None))
            .expect_err("index 99 is outside the snapshot");
        assert_eq!(failure, ChainFailure::Broken);
    }

    #[test]
    fn a_circuit_leaf_is_not_a_site_hop() {
        let mut tree = three_level_tree();
        tree.push(tree_node(
            Some("circuit-1"),
            "circuit-1",
            Some(1),
            Some("circuit"),
        ));
        let failure = ancestor_chain(&tree, &parent_node(Some("circuit-1"), "circuit-1", None))
            .expect_err("a circuit node is a leaf, not an ancestor");
        assert_eq!(failure, ChainFailure::CircuitLeaf);
        assert_eq!(failure.reason(), REASON_PARENT_IS_CIRCUIT_NODE);
    }

    #[test]
    fn the_topology_page_is_ordered_by_node_id_and_sliced() {
        let nodes = vec![
            topology_node(&daemon_topology_node("site-b", "B")),
            topology_node(&daemon_topology_node("site-c", "C")),
            topology_node(&daemon_topology_node("site-a", "A")),
        ];
        let request = TopologyRequest {
            page: 0,
            page_size: 2,
        };
        let (page, total) = sorted_node_page(nodes.clone(), &request);
        assert_eq!(total, 3);
        assert_eq!(
            page.iter()
                .map(|node| node.node_id.as_str())
                .collect::<Vec<_>>(),
            vec!["site-a", "site-b"]
        );

        let past_end = sorted_node_page(
            nodes,
            &TopologyRequest {
                page: 7,
                page_size: 2,
            },
        );
        assert_eq!(past_end.1, 3);
        assert!(past_end.0.is_empty(), "a page past the end is empty");
    }

    #[test]
    fn the_override_mode_spelling_is_this_mounts_contract() {
        assert_eq!(
            attachment_mode_str(lqos_overrides::TopologyAttachmentMode::Auto),
            "auto"
        );
        assert_eq!(
            attachment_mode_str(lqos_overrides::TopologyAttachmentMode::PreferredOrder),
            "preferred_order"
        );
    }

    fn attached_row_with(values: daemon_tree::TreeAttachedCircuitRow) -> AttachedRow {
        attached_row(&values, true)
    }

    fn tree_row(device_count: usize) -> daemon_tree::TreeAttachedCircuitRow {
        daemon_tree::TreeAttachedCircuitRow {
            circuit_id: "circuit-1".to_string(),
            circuit_name: "Circuit One".to_string(),
            ethernet_cap_badge: None,
            parent_node: "Tower One".to_string(),
            device_names: (0..device_count)
                .map(|index| format!("Device {index}"))
                .collect(),
            ip_addrs: vec!["100.64.0.1".to_string()],
            plan_mbps: lqos_utils::units::DownUpOrder {
                down: 10.5,
                up: 2.0,
            },
            bytes_per_second: lqos_utils::units::DownUpOrder { down: 125, up: 62 },
            rtt_current_p50_nanos: lqos_utils::units::DownUpOrder {
                down: Some(2_000_000),
                up: None,
            },
            qoo: lqos_utils::units::DownUpOrder {
                down: Some(87.0),
                up: None,
            },
            tcp_retransmit_sample: lqos_utils::units::DownUpOrder {
                down: lqos_utils::units::TcpRetransmitSample::new(2, 40),
                up: lqos_utils::units::TcpRetransmitSample::new(1, 20),
            },
            last_seen_nanos: 2_000_000,
        }
    }

    /// The tree document publishes delivered bytes per second, nanosecond RTT and
    /// a nanosecond age unchanged, and a zero age stays a valid zero.
    #[test]
    fn a_tree_live_row_keeps_the_producers_units() {
        let row = attached_row_with(tree_row(1));
        let live = row.live.expect("a present live row is published");
        assert_eq!(live.bytes_per_second.down, 125, "bytes/s is never ×8");
        assert_eq!(
            live.rtt_current_p50_nanos.down,
            Some(2_000_000),
            "ns stays ns"
        );
        assert_eq!(live.rtt_current_p50_nanos.up, None);
        assert_eq!(live.qoo.down, Some(87.0));
        assert_eq!(live.tcp_packets.down, 40);
        assert_eq!(live.tcp_retransmits.down, 2);
        assert_eq!(live.last_seen_age_nanos, Some(2_000_000));
        assert_eq!(live.source, None, "the tree producer serves one dataplane");
        assert_eq!(live.stale, None);

        let mut never_seen = tree_row(1);
        never_seen.last_seen_nanos = u64::MAX;
        assert_eq!(
            attached_row(&never_seen, true)
                .live
                .expect("live")
                .last_seen_age_nanos,
            None,
            "u64::MAX is 'never seen', not an age"
        );

        let mut just_seen = tree_row(1);
        just_seen.last_seen_nanos = 0;
        assert_eq!(
            attached_row(&just_seen, true)
                .live
                .expect("live")
                .last_seen_age_nanos,
            Some(0),
            "zero is a valid age"
        );
    }

    #[test]
    fn an_absent_live_row_stays_null_and_caps_the_nested_lists() {
        let row = attached_row(&tree_row(1), false);
        assert!(row.live.is_none(), "no live row is null, never zeros");

        let wide = attached_row_with(tree_row(MAX_NESTED_LIST + 5));
        assert_eq!(wide.device_names.len(), MAX_NESTED_LIST);
        assert!(wide.device_names_truncated, "the cap is explicit");
        assert!(!wide.ip_addrs_truncated);
        assert_eq!(wide.plan_mbps.down, 10.5);
    }

    fn live_metrics(
        circuit_id: &str,
        source: daemon_live::CircuitStatsSource,
        last_seen: u64,
    ) -> daemon_live::CircuitLiveMetrics {
        daemon_live::CircuitLiveMetrics {
            circuit_id: circuit_id.to_string(),
            bytes_per_second: lqos_utils::units::DownUpOrder { down: 125, up: 62 },
            rtt_current_p50_nanos: lqos_utils::units::DownUpOrder {
                down: Some(2_000_000),
                up: None,
            },
            qoo: lqos_utils::units::DownUpOrder {
                down: Some(87.0),
                up: None,
            },
            tcp_retransmit_sample: lqos_utils::units::DownUpOrder {
                down: lqos_utils::units::TcpRetransmitSample::new(2, 40),
                up: lqos_utils::units::TcpRetransmitSample::new(1, 20),
            },
            last_seen_nanos: last_seen,
            source,
            stale: true,
        }
    }

    #[test]
    fn the_live_batch_preserves_request_order_and_reports_missing_ids() {
        let ids = vec!["c2".to_string(), "gone".to_string(), "c1".to_string()];
        let rows = vec![
            live_metrics("c2", daemon_live::CircuitStatsSource::Kernel, 2_000_000),
            live_metrics("c1", daemon_live::CircuitStatsSource::Bridge, u64::MAX),
        ];
        let batch = live_batch_from(&ids, &rows);
        assert_eq!(batch.state, "ok");
        assert_eq!(
            batch.missing_ids.as_deref(),
            Some(&["gone".to_string()][..]),
            "an unresolved id is missing, not a zeroed row"
        );
        let rows = batch.rows.expect("rows");
        assert_eq!(
            rows.iter()
                .map(|row| row.circuit_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c2", "c1"],
            "the lookup's order is the document's order"
        );
        assert_eq!(rows[0].live.source.as_deref(), Some("kernel"));
        assert_eq!(rows[0].live.stale, Some(true));
        assert_eq!(
            rows[0].live.bytes_per_second.down, 125,
            "bytes/s is never ×8"
        );
        assert_eq!(rows[1].live.source.as_deref(), Some("bridge"));
        assert_eq!(
            rows[1].live.last_seen_age_nanos, None,
            "u64::MAX is 'never seen', not an age"
        );
    }

    // ---- step 4: circuit activity ----

    use lqos_api::api::{ActivityView, FlowSort};

    #[test]
    fn a_retransmit_fraction_becomes_percent_exactly_once() {
        assert_eq!(retransmit_percent(0.12, true), Some(12.0));
        assert_eq!(
            retransmit_percent(0.0, true),
            Some(0.0),
            "a measured zero stays zero"
        );
        assert_eq!(
            retransmit_percent(0.0, false),
            None,
            "no denominator is unmeasured, not 0 %"
        );
    }

    #[test]
    fn the_zero_rtt_sentinel_becomes_null() {
        assert_eq!(nanos_or_null(0), None);
        assert_eq!(nanos_or_null(2_000_000), Some(2_000_000));
    }

    fn flow_projection() -> daemon_activity::CircuitTrafficFlowProjection {
        daemon_activity::CircuitTrafficFlowProjection {
            row: daemon_activity::CircuitTrafficFlowRow {
                protocol_name: "TCP/443".to_string(),
                down_bps: 1_000,
                up_bps: 250,
                bytes_sent_down: 4_096,
                bytes_sent_up: 1_024,
                packets_sent_down: 40,
                packets_sent_up: 10,
                tcp_retransmits_down: 2,
                tcp_retransmits_up: 0,
                retransmit_down_pct: 0.05,
                retransmit_up_pct: 0.0,
                rtt_down_nanos: 2_000_000,
                rtt_up_nanos: 0,
                qoo_down: Some(87.0),
                qoo_up: None,
                asn_name: "Example Transit".to_string(),
                asn_country: "United States".to_string(),
                remote_ip: "203.0.113.9".to_string(),
                virtual_lane: true,
                virtual_lane_down: true,
                virtual_lane_up: false,
                opacity: 1.0,
                sort_rate_bps: 1_250.0,
            },
            retransmit_down_known: true,
            retransmit_up_known: false,
        }
    }

    /// The activity row publishes the producer's units unchanged: bits per
    /// second (never bytes multiplied again), counts, and nanoseconds.
    #[test]
    fn an_activity_flow_row_keeps_the_producers_units() {
        let row = activity_flow_row(&flow_projection());
        assert_eq!(row.down_bps, 1_000, "bits per second pass through");
        assert_eq!(row.up_bps, 250);
        assert_eq!(row.bytes_sent_down, 4_096);
        assert_eq!(row.packets_sent_down, 40);
        assert_eq!(row.tcp_retransmits_down, 2);
        assert_eq!(row.retransmit_down_percent, Some(5.0));
        assert_eq!(row.retransmit_up_percent, None);
        assert_eq!(row.rtt_down_nanos, Some(2_000_000));
        assert_eq!(row.rtt_up_nanos, None);
        assert!(row.virtual_lane);
        assert_eq!(row.protocol_name, "TCP/443");
    }

    fn asn_projection(
        subscriber: Option<u64>,
        internet: Option<u64>,
    ) -> daemon_activity::CircuitTopAsnProjection {
        let full = match (subscriber, internet) {
            (Some(s), Some(i)) => Some(s.saturating_add(i)),
            _ => None,
        };
        daemon_activity::CircuitTopAsnProjection {
            row: daemon_activity::CircuitTopAsnRow {
                asn_name: "Example Transit".to_string(),
                asn_country: "United States".to_string(),
                down_bps: 8_000_000,
                up_bps: 1_000_000,
                rtt_down_nanos: subscriber.unwrap_or(0),
                rtt_up_nanos: internet.unwrap_or(0),
                subscriber_rtt_nanos: subscriber,
                internet_rtt_nanos: internet,
                full_rtt_nanos: full,
                qoo_down: Some(87.0),
                qoo_up: None,
                retransmit_down_pct: 0.0,
                retransmit_up_pct: 0.0,
                flow_count: 4,
            },
            retransmit_down_known: false,
            retransmit_up_known: false,
        }
    }

    #[test]
    fn the_full_rtt_leg_exists_only_with_both_legs() {
        let both = activity_asn_row(&asn_projection(Some(2), Some(3)));
        assert_eq!(
            both.full_rtt_nanos,
            Some(5),
            "the estimate is the two-leg sum"
        );
        assert_eq!(
            both.retransmit_down_percent, None,
            "no denominator, no percent"
        );

        let one = activity_asn_row(&asn_projection(Some(2), None));
        assert_eq!(one.full_rtt_nanos, None, "one leg is not a full round trip");
        assert_eq!(one.subscriber_rtt_nanos, Some(2));
        assert_eq!(one.internet_rtt_nanos, None);
    }

    /// The echoed query keeps the API's zero-based page numbering (the
    /// translation to the producer's 1-based page is tested separately, on
    /// `flow_page_query`).
    #[test]
    fn the_activity_echo_keeps_the_zero_based_page() {
        let request = lqos_api::api::ActivityRequest {
            view: ActivityView::Flows,
            hide_small: false,
            sort: FlowSort::Bytes,
            descending: true,
            page: 2,
            page_size: 40,
        };
        let echo = lqos_api::api::CircuitActivityQueryEcho::from(&request);
        assert_eq!(
            echo.page,
            Some(2),
            "the document publishes the zero-based page"
        );
        assert_eq!(echo.sort, Some(FlowSort::Bytes));
        assert_eq!(echo.page_size, Some(40));
    }

    // ---- step 5: virtual lanes and impact ----

    #[test]
    fn a_section_page_counts_before_slicing() {
        let (page, total) = page_section(vec![1, 2, 3, 4, 5], 1, 2);
        assert_eq!(page, vec![3, 4]);
        assert_eq!(total, 5, "the total is the section size before paging");

        let (past_end, total) = page_section(vec![1, 2, 3, 4, 5], 9, 2);
        assert!(past_end.is_empty());
        assert_eq!(total, 5);
    }

    fn lane_summary_row() -> crate::node_manager::ws::messages::AcmV2LaneSummaryRow {
        crate::node_manager::ws::messages::AcmV2LaneSummaryRow {
            bridge_circuit_id: 1,
            direction: lqos_bus::AcmDirection::Download,
            circuit_id: "cust-101".to_string(),
            circuit_name: "Smith Home".to_string(),
            parent_node: "AP-North-1".to_string(),
            reason: "LocalMultiFlowSiblingFlow".to_string(),
            entry_peak_delta_us: 25_000,
            active_secs: 42,
            overflow_drops: 3,
            attention_reason: Some("shared_node_veto".to_string()),
            lane: lqos_bus::AcmVirtualLaneSample {
                lane_epoch: 7,
                lane_rate_bps: 25_000_000,
                plan_rate_bps: 100_000_000,
                achieved_bps: 24_000_000,
                base_rtt_us: 10_000,
                delta_rtt_us: 15_000,
                member_flows: 4,
                ..Default::default()
            },
        }
    }

    /// Lane rows publish the tracker's own microsecond and bit-per-second values.
    #[test]
    fn a_lane_row_keeps_the_trackers_units() {
        let row = lane_row(&lane_summary_row());
        assert_eq!(row.entry_peak_delta_us, 25_000, "deltas are microseconds");
        assert_eq!(row.active_secs, 42);
        assert_eq!(row.overflow_drops, 3);
        assert_eq!(row.attention_reason.as_deref(), Some("shared_node_veto"));
        let lane = row.lane.expect("a lane sample");
        assert_eq!(lane.lane_rate_bps, 25_000_000, "rates are bits per second");
        assert_eq!(lane.delta_rtt_us, 15_000, "RTT deltas are microseconds");
        assert_eq!(lane.lane_epoch, 7);
    }

    #[test]
    fn the_lane_impact_counters_pass_through() {
        let impact = crate::bridge_analytics::VirtualLanesImpactSummary {
            median_entry_delta_us: 95_000,
            median_current_delta_us: 15_000,
            latency_reduction_pct: Some(84.2),
            unique_circuits_24h: 12,
            episodes_24h: 19,
            preserved_plan_bps: 100_000_000,
            shared_veto_nodes_24h: 2,
            history_uptime_secs: 3_600,
        };
        let mapped = drive_lane_impact(&impact);
        assert_eq!(mapped.median_entry_delta_us, 95_000);
        assert_eq!(mapped.latency_reduction_pct, Some(84.2));
        assert_eq!(mapped.preserved_plan_bps, 100_000_000);
        assert_eq!(mapped.history_uptime_secs, 3_600);
    }

    /// The producer names the tin rate `bytes_per_sec` but has already multiplied
    /// each tick's bytes by eight; the published name states that unit.
    #[test]
    fn a_tin_row_is_published_in_bits_per_second() {
        let tin = crate::bridge_analytics::impact_tracker::ImpactTinSummary {
            tin_key: "voice".to_string(),
            // 100 bytes in one 1 Hz tick, already converted by the producer.
            bytes_per_sec: 800,
            traffic_share_pct: 5.0,
            sojourn_p50_us: 900,
            sojourn_p95_us: 1_200,
            backlog_bytes: 1_500,
            active_circuits: 120,
        };
        let mapped = impact_tin(&tin);
        assert_eq!(mapped.throughput_bps, 800);
        assert_eq!(mapped.sojourn_p50_us, 900, "sojourn stays in microseconds");
        assert_eq!(mapped.backlog_bytes, 1_500);
    }

    #[test]
    fn an_impact_subscriber_keeps_bits_and_microseconds() {
        let row = crate::bridge_analytics::impact_tracker::ImpactSubscriberWinRow {
            circuit_id: "cust-1".to_string(),
            circuit_name: "Smith Home".to_string(),
            parent_node: "AP-North".to_string(),
            down_bps: 8_000_000,
            plan_down_bps: 10_000_000,
            sojourn_p99_us: 2_500,
            qoo_score: Some(91.0),
            acm_class: "local".to_string(),
            ..Default::default()
        };
        let mapped = impact_subscriber(&row);
        assert_eq!(mapped.down_bps, 8_000_000, "rates are bits per second");
        assert_eq!(mapped.plan_down_bps, 10_000_000);
        assert_eq!(mapped.sojourn_p99_us, 2_500, "sojourn is microseconds");
        assert_eq!(mapped.vl_after_delta_us, 0);
    }

    /// The summary reports sojourn in microseconds and history in milliseconds:
    /// both are published as the producer reports them.
    #[test]
    fn the_history_sojourn_unit_is_the_producers_not_the_summarys() {
        let point = crate::bridge_analytics::ImpactHistoryPoint {
            unix_secs: 1_700_000_000,
            throughput_down_bps: 800_000_000,
            throughput_up_bps: 50_000_000,
            rtt_p50_ms: 12.0,
            rtt_p90_ms: 18.0,
            cake_sojourn_p50_ms: 2.5,
            cake_sojourn_p95_ms: 9.0,
            active_protected_circuits: 400,
            ecn_marks_per_sec: 12,
            codel_drops_per_sec: 1,
            overflow_drops_per_sec: 0,
        };
        let mapped = impact_history_point(&point);
        assert_eq!(mapped.cake_sojourn_p50_ms, 2.5, "history is milliseconds");
        assert_eq!(mapped.cake_sojourn_p95_ms, 9.0);
        assert_eq!(mapped.unix_secs, 1_700_000_000);
    }

    // ---- REV-T1: the activity page offset ----

    #[test]
    fn the_flow_page_query_translates_the_api_page_exactly_once() {
        for (api_page, producer_page) in [(0, 1), (2, 3)] {
            let request = lqos_api::api::ActivityRequest {
                view: ActivityView::Flows,
                hide_small: true,
                sort: FlowSort::Bytes,
                descending: false,
                page: api_page,
                page_size: 40,
            };
            let query = flow_page_query("circuit-1", &request);
            assert_eq!(
                query.page, producer_page,
                "the producer pages from 1, so page {api_page} is producer page {producer_page}"
            );
            assert_eq!(query.circuit, "circuit-1");
            assert_eq!(query.page_size, 40);
            assert!(query.hide_small);
            assert_eq!(query.sort_column, "bytes");
            assert_eq!(query.sort_direction, "asc");
        }

        // A page that would overflow saturates rather than wrapping around to
        // the producer's first page.
        let request = lqos_api::api::ActivityRequest {
            view: ActivityView::Flows,
            hide_small: false,
            sort: FlowSort::Rate,
            descending: true,
            page: usize::MAX,
            page_size: 10,
        };
        assert_eq!(flow_page_query("c", &request).page, usize::MAX);
    }

    // ---- REV-T2: topology composition and its availability arms ----

    fn daemon_topology_node(
        node_id: &str,
        node_name: &str,
    ) -> daemon_topology::TopologyManagerNodeData {
        daemon_topology::TopologyManagerNodeData {
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            current_parent_node_id: Some("site-root".to_string()),
            current_parent_node_name: Some("Root".to_string()),
            current_attachment_id: Some("att-1".to_string()),
            current_attachment_name: Some("Attachment One".to_string()),
            effective_parent_node_id: Some("site-root".to_string()),
            effective_parent_node_name: Some("Root".to_string()),
            can_move: true,
            allowed_parents: Vec::new(),
            has_override: false,
            override_parent_node_id: None,
            override_parent_node_name: None,
            override_mode: None,
            override_attachment_preference_ids: Vec::new(),
            override_attachment_preference_names: Vec::new(),
            preferred_attachment_id: None,
            preferred_attachment_name: None,
            effective_attachment_id: None,
            effective_attachment_name: None,
            override_live: false,
            warnings: Vec::new(),
        }
    }

    fn loaded_topology(
        writable: bool,
        attachment_health_available: bool,
    ) -> daemon_topology::ReadOnlyTopologyState {
        daemon_topology::ReadOnlyTopologyState {
            state: daemon_topology::TopologyManagerStateData {
                writable,
                source: "libreqos".to_string(),
                schema_version: 3,
                nodes: vec![
                    daemon_topology_node("site-b", "Site B"),
                    daemon_topology_node("site-a", "Site A"),
                ],
                global_warnings: vec!["a saved override names a missing node".to_string()],
            },
            attachment_health_available,
        }
    }

    /// A clean health read is `ok`; a failed one is `partial` + a reason. The
    /// document is read-only either way, even when the loaded state claims it can
    /// be written.
    #[test]
    fn the_topology_page_reports_a_failed_health_read_and_stays_read_only() {
        let request = TopologyRequest {
            page: 0,
            page_size: 100,
        };

        let healthy = topology_page(&loaded_topology(true, true), &request);
        assert_eq!(healthy.state, "ok");
        assert!(healthy.unavailable_reasons.is_empty());
        assert_eq!(healthy.source.as_deref(), Some("libreqos"));
        assert_eq!(healthy.schema_version, Some(3));
        assert_eq!(
            healthy.writable, false,
            "the read-only document never claims to be writable"
        );
        assert_eq!(healthy.total_rows, Some(2));
        assert_eq!(
            healthy
                .nodes
                .as_ref()
                .expect("nodes")
                .iter()
                .map(|node| node.node_id.as_str())
                .collect::<Vec<_>>(),
            vec!["site-a", "site-b"],
            "ordered by stable node id"
        );

        let degraded = topology_page(&loaded_topology(true, false), &request);
        assert_eq!(degraded.state, "partial");
        assert_eq!(
            degraded.unavailable_reasons,
            vec![REASON_ATTACHMENT_HEALTH_UNAVAILABLE.to_string()],
            "an unreadable health file is never a clean topology"
        );
        assert_eq!(degraded.writable, false);
        assert_eq!(degraded.total_rows, Some(2), "the rest is still measured");
    }

    // ---- REV-T2: tree composition, and it only scans for a Known node ----

    fn built_tree_page() -> daemon_tree::TreeAttachedCircuitsPageWithLive {
        daemon_tree::TreeAttachedCircuitsPageWithLive {
            page: daemon_tree::TreeAttachedCircuitsPage {
                query: daemon_tree::TreeAttachedCircuitsQuery {
                    node_id: Some("site-1".to_string()),
                    node_path: None,
                    page: Some(0),
                    page_size: Some(100),
                    search: None,
                    sort: Some(daemon_tree::TreeAttachedCircuitsSort::CircuitName),
                    descending: Some(true),
                },
                total_rows: 1,
                rows: vec![daemon_tree::TreeAttachedCircuitRow {
                    circuit_id: "circuit-1".to_string(),
                    circuit_name: "Circuit One".to_string(),
                    ethernet_cap_badge: None,
                    parent_node: "Tower One".to_string(),
                    device_names: vec!["Device One".to_string()],
                    ip_addrs: vec!["100.64.0.1/32".to_string()],
                    plan_mbps: lqos_utils::units::DownUpOrder {
                        down: 100.0,
                        up: 20.0,
                    },
                    bytes_per_second: lqos_utils::units::DownUpOrder { down: 125, up: 62 },
                    rtt_current_p50_nanos: lqos_utils::units::DownUpOrder::default(),
                    qoo: lqos_utils::units::DownUpOrder::default(),
                    tcp_retransmit_sample: lqos_utils::units::DownUpOrder::default(),
                    last_seen_nanos: u64::MAX,
                }],
            },
            live_circuit_ids: fxhash::FxHashSet::default(),
        }
    }

    #[test]
    fn the_tree_lookup_decides_between_not_ready_unknown_and_known() {
        let request = TreeCircuitsRequest {
            node_id: "site-1".to_string(),
            page: 0,
            page_size: 100,
            search: None,
            sort: TreeCircuitSort::CircuitName,
            descending: true,
        };

        let mut builds = 0;
        let not_ready = tree_circuit_page(
            daemon_tree::TreeCircuitNodeLookup::NotReady,
            &request,
            || {
                builds += 1;
                built_tree_page()
            },
        )
        .expect("a tree that has not loaded is unavailable, not a 404");
        assert_eq!(not_ready.state, "unavailable");
        assert_eq!(
            not_ready.unavailable_reasons,
            vec![REASON_TREE_NOT_READY.to_string()]
        );
        assert!(not_ready.rows.is_none());
        assert_eq!(builds, 0, "no scan for a node that cannot be judged");

        assert!(
            tree_circuit_page(
                daemon_tree::TreeCircuitNodeLookup::Unknown,
                &request,
                || {
                    builds += 1;
                    built_tree_page()
                }
            )
            .is_none(),
            "an unknown node id is a 404"
        );
        assert_eq!(builds, 0, "no scan for an unknown node");

        let known = tree_circuit_page(daemon_tree::TreeCircuitNodeLookup::Known, &request, || {
            builds += 1;
            built_tree_page()
        })
        .expect("a known node is a page");
        assert_eq!(builds, 1);
        assert_eq!(known.state, "ok");
        assert_eq!(known.total_rows, Some(1));
        assert_eq!(known.query.node_id, "site-1");
        let rows = known.rows.expect("rows");
        assert_eq!(rows[0].circuit_id, "circuit-1");
        assert_eq!(rows[0].plan_mbps.down, 100.0);
        assert!(
            rows[0].live.is_none(),
            "a circuit the snapshot did not carry has null live metrics"
        );
    }

    // ---- REV-T2 + REV-C3: the ancestor document's two arms ----

    fn circuit_data(
        parent: Option<daemon_circuit::CircuitParentNode>,
    ) -> daemon_circuit::CircuitByIdData {
        daemon_circuit::CircuitByIdData {
            devices: vec![lqos_config::ShapedDevice {
                circuit_id: "circuit-1".to_string(),
                circuit_name: "Circuit One".to_string(),
                ..lqos_config::ShapedDevice::default()
            }],
            parent_node: parent,
            queue_stats_mode: daemon_circuit::CircuitQueueStatsMode::Live,
            ethernet_advisory: None,
            effective_rate_mbps: Some(lqos_utils::units::DownUpOrder {
                down: 12.5,
                up: 2.5,
            }),
            dns_advisory: None,
        }
    }

    #[test]
    fn the_ancestor_document_publishes_the_chain_or_an_honest_failure() {
        let parent = daemon_circuit::CircuitParentNode {
            name: "Child Site".to_string(),
            id: Some("site-child".to_string()),
            tree_index: Some(2),
        };
        let data = circuit_data(Some(parent));
        let hop = SiteHop {
            node_id: Some("site-child".to_string()),
            name: "Child Site".to_string(),
            tree_index: 2,
            hash: 1,
            lts_site_hash: Some(2),
            synthetic: false,
        };

        let resolved = ancestors_document(&data, "circuit-1", Ok(vec![hop.clone()]));
        assert_eq!(resolved.state, "ok");
        assert!(resolved.unavailable_reasons.is_empty());
        assert_eq!(resolved.circuit_id, "circuit-1");
        assert_eq!(resolved.parent_node_id.as_deref(), Some("site-child"));
        assert_eq!(
            resolved.effective_rate_mbps,
            Some(DownUpF32Transit {
                down: 12.5,
                up: 2.5
            })
        );
        assert_eq!(resolved.sites.as_deref(), Some(&[hop][..]));

        for (failure, reason) in [
            (ChainFailure::TreeNotReady, REASON_TREE_NOT_READY),
            (ChainFailure::Broken, REASON_PARENT_CHAIN_BROKEN),
            (ChainFailure::Cycle, REASON_PARENT_CHAIN_CYCLE),
        ] {
            let failed = ancestors_document(&circuit_data(None), "circuit-1", Err(failure));
            assert_eq!(failed.state, "unavailable", "{reason}");
            assert_eq!(failed.unavailable_reasons, vec![reason.to_string()]);
            assert!(
                failed.sites.is_none(),
                "a failed chain publishes no partial path"
            );
            assert_eq!(failed.circuit_id, "circuit-1");
        }
    }

    #[test]
    fn a_tree_that_has_not_loaded_is_its_own_reason() {
        assert_eq!(ChainFailure::TreeNotReady.reason(), REASON_TREE_NOT_READY);
        assert_ne!(
            ChainFailure::TreeNotReady.reason(),
            ChainFailure::NotInTree.reason(),
            "a boot-time tree is not an unknown parent"
        );
    }

    /// Every production reader is wired: a missing one would answer
    /// `unavailable` on a daemon that can produce the document.
    #[test]
    fn the_production_readers_are_all_wired() {
        let readers = coverage_readers();
        assert!(readers.parent_node_id.is_some());
        assert!(readers.executive_summary.is_some());
        assert!(readers.executive_heatmap.is_some());
        assert!(readers.executive_leaderboard.is_some());
        assert!(readers.network_topology.is_some());
        assert!(readers.circuit_ancestors.is_some());
        assert!(readers.tree_circuits.is_some());
        assert!(readers.circuits_live.is_some());
        assert!(readers.circuit_activity.is_some());
        assert!(readers.virtual_lanes.is_some());
        assert!(readers.impact.is_some());
    }
}
