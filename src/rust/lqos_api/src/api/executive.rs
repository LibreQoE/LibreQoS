//! `GET /executive/summary`, `GET /executive/heatmap` and
//! `GET /executive/leaderboard`: the executive dashboards as API documents.
//!
//! Every document is produced by the daemon's own executive cache — the same
//! once-per-second snapshot the node manager's dashboards render (lqosd's
//! `local_api/executive.rs` and `executive_cache.rs`), reached through
//! [`crate::api::CoverageReaders`]. This module owns the wire contract only: the
//! query allowlists, the paging and ordering rules, and the unit each number is
//! published in. It never re-ranks, re-scores or re-aggregates anything, and it
//! starts no sampler: a value the daemon does not produce is `null`, never a
//! guess.
//!
//! Sources, per document:
//! * `header` — the daemon's catalog counts from its executive summary header,
//!   minus the connection flag, which this mount does not publish.
//! * `global` — the daemon's global temporal heatmap: 15 one-minute slots,
//!   oldest to newest, including the current in-progress minute.
//! * `global_qoo` — the daemon's global QoO/QoQ history, same 15 slots, on the
//!   0–100 score scale.
//! * `rows` — the daemon's per-entity heatmap rows (site, circuit, ASN) and the
//!   five server-ranked leaderboard views, in the daemon's own order.
//!
//! Unit rule: the heatmap publisher mixes units — site and circuit blocks are a
//! percentage of configured plan, ASN blocks are decimal Mbps — so every block
//! carries an explicit `unit` and no document sums across kinds. A request
//! therefore takes exactly one `kind`.
//!
//! Not measured here: nothing is sampled or cached by this module, there is no
//! history beyond the daemon's 15 one-minute slots, and no per-field freshness
//! promise is made for a snapshot that the daemon marks stale.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::ApiState;
use crate::api::coverage::{
    REASON_READER_UNAVAILABLE, normalized_page_size, normalized_search, read_on_blocking_pool,
};
use crate::transit_types::QooBlocksTransit;

/// Unit for a percentage of configured plan (site and circuit heatmap blocks).
pub const UNIT_UTILIZATION_PERCENT: &str = "utilization_percent";
/// Unit for decimal megabits per second (ASN heatmap blocks).
pub const UNIT_MBPS: &str = "mbps";
/// Unit for milliseconds (RTT blocks).
pub const UNIT_MS: &str = "ms";
/// Unit for a percentage (retransmit blocks).
pub const UNIT_PERCENT: &str = "percent";

/// The reason a document answers when the bridge is running but has not
/// delivered its first statistics poll yet.
pub const REASON_BRIDGE_FIRST_POLL_PENDING: &str = "bridge_first_poll_pending";
/// The reason the summary header answers when the daemon's catalog has not
/// loaded.
pub const REASON_CATALOG_NOT_LOADED: &str = "catalog_not_loaded";

/// One executive metric, spelled as the `metric` query parameter takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExecutiveMetric {
    /// Throughput toward the subscriber.
    Download,
    /// Throughput away from the subscriber.
    Upload,
    /// TCP round-trip time.
    Rtt,
    /// TCP retransmit percentage.
    Retransmit,
}

impl ExecutiveMetric {
    /// Parses the `metric` query value, or says which values are accepted.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "download" => Ok(Self::Download),
            "upload" => Ok(Self::Upload),
            "rtt" => Ok(Self::Rtt),
            "retransmit" => Ok(Self::Retransmit),
            other => Err(format!(
                "metric must be one of download, upload, rtt or retransmit; got {other:?}"
            )),
        }
    }

    /// The unit this metric's values are published in.
    pub const fn unit_for(self, kind: ExecutiveEntityKind) -> &'static str {
        match self {
            Self::Download | Self::Upload => match kind {
                ExecutiveEntityKind::Asn => UNIT_MBPS,
                ExecutiveEntityKind::Site | ExecutiveEntityKind::Circuit => {
                    UNIT_UTILIZATION_PERCENT
                }
            },
            Self::Rtt => UNIT_MS,
            Self::Retransmit => UNIT_PERCENT,
        }
    }
}

/// The entity kind one heatmap document reports, as the `kind` parameter takes
/// it. One kind per request keeps the ordering comparable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExecutiveEntityKind {
    /// Sites and APs of the logical tree.
    Site,
    /// Shaped circuits.
    Circuit,
    /// Autonomous systems.
    Asn,
}

impl ExecutiveEntityKind {
    /// Parses the `kind` query value, or says which values are accepted.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "site" => Ok(Self::Site),
            "circuit" => Ok(Self::Circuit),
            "asn" => Ok(Self::Asn),
            other => Err(format!(
                "kind must be one of site, circuit or asn; got {other:?}"
            )),
        }
    }
}

/// The server-side order of a heatmap page, as the `sort` parameter takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExecutiveHeatmapSort {
    /// By the metric's newest non-null slot.
    LatestValue,
    /// By display label.
    Label,
    /// By the number of non-null slots.
    SampleCount,
}

impl ExecutiveHeatmapSort {
    /// Parses the `sort` query value, or says which values are accepted.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "latest_value" => Ok(Self::LatestValue),
            "label" => Ok(Self::Label),
            "sample_count" => Ok(Self::SampleCount),
            other => Err(format!(
                "sort must be one of latest_value, label or sample_count; got {other:?}"
            )),
        }
    }
}

/// One named leaderboard view, as the `kind` parameter takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExecutiveLeaderboardKind {
    /// Sites with the highest median RTT.
    WorstSitesByRtt,
    /// Sites whose subscriptions exceed their plan.
    OversubscribedSites,
    /// Sites running near their plan on average.
    SitesDueUpgrade,
    /// Circuits running near their plan on average.
    CircuitsDueUpgrade,
    /// ASNs by estimated traffic over the retained window.
    TopAsnsByTraffic,
}

impl ExecutiveLeaderboardKind {
    /// Parses the `kind` query value, or says which values are accepted.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "worst_sites_by_rtt" => Ok(Self::WorstSitesByRtt),
            "oversubscribed_sites" => Ok(Self::OversubscribedSites),
            "sites_due_upgrade" => Ok(Self::SitesDueUpgrade),
            "circuits_due_upgrade" => Ok(Self::CircuitsDueUpgrade),
            "top_asns_by_traffic" => Ok(Self::TopAsnsByTraffic),
            other => Err(format!(
                "kind must be one of worst_sites_by_rtt, oversubscribed_sites, sites_due_upgrade, \
                 circuits_due_upgrade or top_asns_by_traffic; got {other:?}"
            )),
        }
    }
}

/// The stable locator that links an executive row back to the tree view.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TreeLocator {
    /// Stable `network.json` node id of the row's node, when the daemon's row
    /// carries one.
    pub node_id: Option<String>,
    /// Node names from the root down to the row's node, when the daemon's row
    /// carries them. Snapshot-local labels, not identifiers.
    pub node_path: Option<Vec<String>>,
    /// Snapshot-local index of the row's parent node. A tree index, not an id.
    pub parent_index: Option<usize>,
}

/// Counts the summary header publishes: the objects the daemon is shaping.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct DashboardHeader {
    /// Number of unique shaped circuits (object count).
    pub circuit_count: u64,
    /// Number of shaped devices (object count).
    pub device_count: u64,
    /// Number of sites in the logical tree, excluding the synthetic root
    /// (object count).
    pub site_count: u64,
    /// Number of mapped (shaped) IP addresses (object count).
    pub mapped_ip_count: u64,
    /// Number of unmapped (unknown) IP addresses (object count).
    pub unmapped_ip_count: u64,
    /// Number of tracked HTB queues (object count).
    pub htb_queue_count: u64,
    /// Number of tracked CAKE queues (object count).
    pub cake_queue_count: u64,
    /// Number of tracked fq_codel queues (object count).
    pub fq_codel_queue_count: u64,
    /// Whether the queue counts above are held at their last known values
    /// instead of the current tick. Not a measurement of the tree.
    pub queue_stats_stale: bool,
}

/// Fifteen one-minute global slots, oldest to newest, including the current
/// in-progress minute.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HeatBlocks {
    /// Unit shared by `download` and `upload`: `utilization_percent` (percent of
    /// configured plan) for the global roll-up.
    pub unit: String,
    /// Download direction per slot, in `unit`. `null` = no samples for that
    /// minute.
    pub download: Vec<Option<f32>>,
    /// Upload direction per slot, in `unit`. `null` = no samples for that
    /// minute.
    pub upload: Vec<Option<f32>>,
    /// Median round-trip time per slot, in milliseconds.
    pub rtt: Vec<Option<f32>>,
    /// Median download-direction RTT per slot, in milliseconds.
    pub rtt_p50_down: Vec<Option<f32>>,
    /// Median upload-direction RTT per slot, in milliseconds.
    pub rtt_p50_up: Vec<Option<f32>>,
    /// 90th-percentile download-direction RTT per slot, in milliseconds.
    pub rtt_p90_down: Vec<Option<f32>>,
    /// 90th-percentile upload-direction RTT per slot, in milliseconds.
    pub rtt_p90_up: Vec<Option<f32>>,
    /// Median TCP retransmit per slot, in percent (0–100).
    pub retransmit: Vec<Option<f32>>,
    /// Download-direction TCP retransmit per slot, in percent (0–100).
    pub retransmit_down: Vec<Option<f32>>,
    /// Upload-direction TCP retransmit per slot, in percent (0–100).
    pub retransmit_up: Vec<Option<f32>>,
}

/// One scalar history series (download, upload or retransmit).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HeatScalarBlocks {
    /// Fifteen one-minute slots, oldest to newest, in the enclosing row's
    /// `unit`. `null` = no samples for that minute.
    pub values: Vec<Option<f32>>,
}

/// One split directional history series, used where the source publishes both
/// directions separately.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HeatSplitBlocks {
    /// Fifteen one-minute download slots, oldest to newest, in the enclosing
    /// row's `unit`. `null` = no samples for that minute.
    pub download: Vec<Option<f32>>,
    /// Fifteen one-minute upload slots, oldest to newest, in the enclosing row's
    /// `unit`. `null` = no samples for that minute.
    pub upload: Vec<Option<f32>>,
}

/// RTT history including the combined series and both directional
/// percentiles.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HeatRttBlocks {
    /// Combined median RTT per slot, in milliseconds.
    pub rtt: Vec<Option<f32>>,
    /// Download-direction p50 RTT per slot, in milliseconds.
    pub dl_p50: Vec<Option<f32>>,
    /// Download-direction p90 RTT per slot, in milliseconds.
    pub dl_p90: Vec<Option<f32>>,
    /// Upload-direction p50 RTT per slot, in milliseconds.
    pub ul_p50: Vec<Option<f32>>,
    /// Upload-direction p90 RTT per slot, in milliseconds.
    pub ul_p90: Vec<Option<f32>>,
}

/// One executive heatmap row: one site, circuit or ASN and its history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HeatRow {
    /// The daemon's stable row key for this entity.
    pub row_key: String,
    /// Display label (site name, circuit name, or `AS<number>`).
    pub label: String,
    /// The entity kind this row reports.
    pub entity_kind: ExecutiveEntityKind,
    /// Circuit id when the row is a circuit.
    pub circuit_id: Option<String>,
    /// ASN number when the row is an autonomous system.
    pub asn: Option<u32>,
    /// Link back to the tree view, when the daemon's row carries one.
    pub tree: Option<TreeLocator>,
    /// Unit for every value in `scalar` and `split`: `utilization_percent`,
    /// `mbps`, `ms` or `percent`, per the requested metric and kind.
    pub unit: String,
    /// Scalar history for this row, when the metric publishes one series.
    pub scalar: Option<HeatScalarBlocks>,
    /// Directional history for this row, when the metric publishes both
    /// directions.
    pub split: Option<HeatSplitBlocks>,
    /// RTT history for this row, when `metric` is `rtt`.
    pub rtt: Option<HeatRttBlocks>,
}

/// One leaderboard row. Every view publishes into this one shape; the fields a
/// view does not carry are `null`, never zero.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct BoardRow {
    /// The daemon's stable row key for this entity.
    pub row_key: String,
    /// The view this row belongs to.
    pub kind: ExecutiveLeaderboardKind,
    /// Site name, when the row is a site.
    pub site_name: Option<String>,
    /// Circuit id, when the row is a circuit.
    pub circuit_id: Option<String>,
    /// Circuit name, when the row is a circuit.
    pub circuit_name: Option<String>,
    /// ASN number, when the row is an autonomous system.
    pub asn: Option<u32>,
    /// ASN name, when the daemon knows one.
    pub asn_name: Option<String>,
    /// Link back to the tree view, when the daemon's row carries one.
    pub tree: Option<TreeLocator>,
    /// Median round-trip time in milliseconds.
    pub median_rtt_ms: Option<f32>,
    /// Subscription cap, download direction, in Mbps (decimal).
    pub cap_down: Option<f32>,
    /// Subscription cap, upload direction, in Mbps (decimal).
    pub cap_up: Option<f32>,
    /// Summed subscriber plans, download direction, in Mbps (decimal).
    pub sub_down: Option<f32>,
    /// Summed subscriber plans, upload direction, in Mbps (decimal).
    pub sub_up: Option<f32>,
    /// Download subscription multiple: `2.0` means twice the cap.
    /// Dimensionless.
    pub ratio_down: Option<f32>,
    /// Upload subscription multiple. Dimensionless.
    pub ratio_up: Option<f32>,
    /// The larger of `ratio_down` and `ratio_up`. Dimensionless.
    pub ratio_max: Option<f32>,
    /// Average download utilization, in percent of plan (0–100).
    pub avg_down_util: Option<f32>,
    /// Average upload utilization, in percent of plan (0–100).
    pub avg_up_util: Option<f32>,
    /// Median TCP retransmit, in percent (0–100).
    pub median_retransmit_pct: Option<f32>,
    /// Estimated ASN traffic over the retained window, in bytes.
    pub total_bytes_15m: Option<u64>,
}

/// One paged executive heatmap document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExecutiveHeatmapPage {
    /// `ok`, `partial` or `unavailable`, following the mount's status
    /// convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable
    /// order.
    pub unavailable_reasons: Vec<String>,
    /// Unix epoch milliseconds when the daemon's cache built this snapshot.
    /// `null` = no snapshot was read.
    pub generated_at_unix_ms: Option<u64>,
    /// The normalized query these rows were produced from.
    pub query: ExecutiveHeatmapPageQuery,
    /// Number of matching rows before paging. `null` = the source is
    /// unavailable, so no count was measured.
    pub total_rows: Option<usize>,
    /// The requested page of rows, or `null` when the source is unavailable. A
    /// page past the end is an empty list, not an error.
    pub rows: Option<Vec<HeatRow>>,
}

/// The normalized heatmap query echoed in the response body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExecutiveHeatmapPageQuery {
    /// The metric that was read.
    pub metric: ExecutiveMetric,
    /// The single entity kind that was read.
    pub kind: ExecutiveEntityKind,
    /// Zero-based page index that was served.
    pub page: usize,
    /// Rows per page that was applied, clamped to 1..=250.
    pub page_size: usize,
    /// The search text that was applied, trimmed and lowercased; `null` = no
    /// filter.
    pub search: Option<String>,
    /// The order that was applied.
    pub sort: ExecutiveHeatmapSort,
    /// Whether the order runs from largest/last to smallest/first.
    pub descending: bool,
}

/// One paged executive leaderboard document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExecutiveLeaderboardPage {
    /// `ok`, `partial` or `unavailable`, following the mount's status
    /// convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable
    /// order.
    pub unavailable_reasons: Vec<String>,
    /// Unix epoch milliseconds when the daemon's cache built this snapshot.
    /// `null` = no snapshot was read.
    pub generated_at_unix_ms: Option<u64>,
    /// The normalized query these rows were produced from.
    pub query: ExecutiveLeaderboardPageQuery,
    /// Number of matching rows before paging. `null` = the source is
    /// unavailable, so no count was measured.
    pub total_rows: Option<usize>,
    /// The requested page of rows, or `null` when the source is unavailable. A
    /// page past the end is an empty list, not an error.
    pub rows: Option<Vec<BoardRow>>,
}

/// The normalized leaderboard query echoed in the response body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExecutiveLeaderboardPageQuery {
    /// The view that was read.
    pub kind: ExecutiveLeaderboardKind,
    /// Zero-based page index that was served.
    pub page: usize,
    /// Rows per page that was applied, clamped to 1..=250.
    pub page_size: usize,
    /// The search text that was applied, trimmed and lowercased; `null` = no
    /// filter.
    pub search: Option<String>,
}

/// The executive dashboard summary document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExecutiveSummary {
    /// `ok`, `partial` or `unavailable`, following the mount's status
    /// convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable
    /// order.
    pub unavailable_reasons: Vec<String>,
    /// Unix epoch milliseconds when the daemon's cache built this snapshot.
    /// `null` = no snapshot was read.
    pub generated_at_unix_ms: Option<u64>,
    /// The catalog counts, or `null` when the daemon has not loaded a catalog.
    pub header: Option<DashboardHeader>,
    /// The global heatmap, or `null` when the bridge source has not delivered a
    /// first poll.
    pub global: Option<HeatBlocks>,
    /// The global QoO/QoQ history (0–100 score points per slot), or `null` when
    /// the source has not delivered a first poll.
    pub global_qoo: Option<QooBlocksTransit>,
    /// The daemon's top ten ASNs by estimated traffic. `[]` = measured empty.
    pub top_asns: Option<Vec<BoardRow>>,
    /// Sites whose subscription exceeds their cap, in the daemon's order.
    /// `[]` = measured empty.
    pub oversubscribed_sites: Option<Vec<BoardRow>>,
}

/// A validated, paged heatmap read handed to the daemon's reader.
#[derive(Clone, Debug, PartialEq)]
pub struct ExecutiveHeatmapRequest {
    /// The metric to read.
    pub metric: ExecutiveMetric,
    /// The single entity kind to read.
    pub kind: ExecutiveEntityKind,
    /// Zero-based page index.
    pub page: usize,
    /// Rows per page, already clamped to 1..=250.
    pub page_size: usize,
    /// Search text, already trimmed; `None` = no filter.
    pub search: Option<String>,
    /// The requested order.
    pub sort: ExecutiveHeatmapSort,
    /// Whether the order runs from largest/last to smallest/first.
    pub descending: bool,
}

/// A validated, paged leaderboard read handed to the daemon's reader.
#[derive(Clone, Debug, PartialEq)]
pub struct ExecutiveLeaderboardRequest {
    /// The view to read.
    pub kind: ExecutiveLeaderboardKind,
    /// Zero-based page index.
    pub page: usize,
    /// Rows per page, already clamped to 1..=250.
    pub page_size: usize,
    /// Search text, already trimmed; `None` = no filter.
    pub search: Option<String>,
}

impl From<&ExecutiveHeatmapRequest> for ExecutiveHeatmapPageQuery {
    fn from(request: &ExecutiveHeatmapRequest) -> Self {
        Self {
            metric: request.metric,
            kind: request.kind,
            page: request.page,
            page_size: request.page_size,
            search: request.search.clone(),
            sort: request.sort,
            descending: request.descending,
        }
    }
}

impl From<&ExecutiveLeaderboardRequest> for ExecutiveLeaderboardPageQuery {
    fn from(request: &ExecutiveLeaderboardRequest) -> Self {
        Self {
            kind: request.kind,
            page: request.page,
            page_size: request.page_size,
            search: request.search.clone(),
        }
    }
}

impl ExecutiveSummary {
    /// A summary this mount cannot produce, naming why.
    pub fn unavailable(reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            generated_at_unix_ms: None,
            header: None,
            global: None,
            global_qoo: None,
            top_asns: None,
            oversubscribed_sites: None,
        }
    }
}

impl ExecutiveHeatmapPage {
    /// A page this mount cannot produce, naming why. The normalized query is
    /// still echoed so a client can tell what it asked for.
    pub fn unavailable(request: &ExecutiveHeatmapRequest, reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            generated_at_unix_ms: None,
            query: ExecutiveHeatmapPageQuery::from(request),
            total_rows: None,
            rows: None,
        }
    }
}

impl ExecutiveLeaderboardPage {
    /// A page this mount cannot produce, naming why.
    pub fn unavailable(request: &ExecutiveLeaderboardRequest, reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            generated_at_unix_ms: None,
            query: ExecutiveLeaderboardPageQuery::from(request),
            total_rows: None,
            rows: None,
        }
    }
}

/// The raw `GET /executive/heatmap` query. Enum-shaped values arrive as text so
/// this module can name the accepted values in its 400.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
pub struct ExecutiveHeatmapQuery {
    /// Metric to read: `download`, `upload`, `rtt` or `retransmit`. Required.
    pub metric: Option<String>,
    /// Entity kind to read: `site`, `circuit` or `asn`. Required.
    pub kind: Option<String>,
    /// Zero-based page index. Defaults to 0.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    pub page_size: Option<usize>,
    /// Case-insensitive text matched against the row's label, circuit id or ASN.
    pub search: Option<String>,
    /// Order: `latest_value` (default), `label` or `sample_count`.
    pub sort: Option<String>,
    /// Whether the order runs from largest/last to smallest/first. Defaults to
    /// `true`.
    pub descending: Option<bool>,
}

/// The raw `GET /executive/leaderboard` query.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
pub struct ExecutiveLeaderboardQuery {
    /// View to read: `worst_sites_by_rtt`, `oversubscribed_sites`,
    /// `sites_due_upgrade`, `circuits_due_upgrade` or `top_asns_by_traffic`.
    /// Required.
    pub kind: Option<String>,
    /// Zero-based page index. Defaults to 0.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    pub page_size: Option<usize>,
    /// Case-insensitive text matched against the row's searchable fields.
    pub search: Option<String>,
}

/// Validates the heatmap query into the read handed to the daemon.
fn heatmap_request(query: ExecutiveHeatmapQuery) -> Result<ExecutiveHeatmapRequest, String> {
    let Some(metric) = query.metric.as_deref() else {
        return Err(
            "metric is required and must be one of download, upload, rtt or retransmit".to_string(),
        );
    };
    let Some(kind) = query.kind.as_deref() else {
        return Err("kind is required and must be one of site, circuit or asn".to_string());
    };
    let sort = match query.sort.as_deref() {
        Some(raw) => ExecutiveHeatmapSort::parse(raw)?,
        None => ExecutiveHeatmapSort::LatestValue,
    };
    Ok(ExecutiveHeatmapRequest {
        metric: ExecutiveMetric::parse(metric)?,
        kind: ExecutiveEntityKind::parse(kind)?,
        page: query.page.unwrap_or(0),
        page_size: normalized_page_size(query.page_size),
        search: normalized_search(query.search.as_deref()),
        sort,
        descending: query.descending.unwrap_or(true),
    })
}

/// Validates the leaderboard query into the read handed to the daemon.
fn leaderboard_request(
    query: ExecutiveLeaderboardQuery,
) -> Result<ExecutiveLeaderboardRequest, String> {
    let Some(kind) = query.kind.as_deref() else {
        return Err(
            "kind is required and must be one of worst_sites_by_rtt, oversubscribed_sites, \
             sites_due_upgrade, circuits_due_upgrade or top_asns_by_traffic"
                .to_string(),
        );
    };
    Ok(ExecutiveLeaderboardRequest {
        kind: ExecutiveLeaderboardKind::parse(kind)?,
        page: query.page.unwrap_or(0),
        page_size: normalized_page_size(query.page_size),
        search: normalized_search(query.search.as_deref()),
    })
}

#[utoipa::path(
    get,
    path = "/executive/summary",
    summary = "Executive dashboard summary",
    description = "Return the executive dashboard header, the global 15-minute heatmap (download and upload as a percentage of configured plan, RTT in milliseconds, retransmit in percent), the global QoO history (0-100 score points), the top ten ASNs by estimated traffic, and the oversubscribed sites. Values are the daemon's own once-per-second executive snapshot; this route does not sample, rank or aggregate anything. Each block carries an explicit `unit` because the publisher mixes utilization percentages (sites and circuits) with Mbps (ASNs); no total is summed across kinds. A section the source cannot produce is `null` with a reason in `unavailable_reasons`, never zeros.",
    responses(
        (status = 200, description = "The executive summary document, with `state` set to ok, partial or unavailable.", body = ExecutiveSummary),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon's reader fails.", body = String),
    ),
    tag = "Monitoring",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
    ),
)]
pub async fn executive_summary(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ExecutiveSummary>, (StatusCode, String)> {
    let Some(read) = state.coverage().executive_summary else {
        return Ok(Json(ExecutiveSummary::unavailable(
            REASON_READER_UNAVAILABLE,
        )));
    };
    let summary = read_on_blocking_pool(read, "Executive summary").await?;
    Ok(Json(summary))
}

#[utoipa::path(
    get,
    path = "/executive/heatmap",
    summary = "Paged executive heatmap for one entity kind",
    description = "Return one page of the daemon's per-entity executive history for a single entity kind (`site`, `circuit` or `asn`) and one metric (`download`, `upload`, `rtt` or `retransmit`). Each row carries a `unit`: `utilization_percent` (percent of configured plan) for site and circuit throughput, `mbps` (decimal) for ASN throughput, `ms` for RTT and `percent` for retransmit. Rows are filtered by `search` (case-insensitive substring over the label, circuit id and ASN), ordered by `sort` (`latest_value`, `label` or `sample_count`) and `descending`, then paged; `page` is zero-based, `page_size` defaults to 100 and clamps to 1..=250, `total_rows` counts the matches before paging, and a page past the end is an empty list. The normalized query is echoed in the body.",
    responses(
        (status = 200, description = "The filtered page and the total row count before paging.", body = ExecutiveHeatmapPage),
        (status = 400, description = "Return 400 Bad Request when `metric` or `kind` is missing or not one of the documented values, `sort` is unknown, or a parameter is not a number or boolean.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon's reader fails.", body = String),
    ),
    tag = "Monitoring",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("metric" = String, Query, description = "Metric to read: download, upload, rtt or retransmit. Required.", example = "download"),
        ("kind" = String, Query, description = "Entity kind to read: site, circuit or asn. Required.", example = "site"),
        ("page" = Option<usize>, Query, description = "Zero-based page index. Defaults to 0.", example = 0),
        ("page_size" = Option<usize>, Query, description = "Rows per page, clamped to 1..=250. Defaults to 100.", example = 100),
        ("search" = Option<String>, Query, description = "Case-insensitive text matched against the row label, circuit id and ASN.", example = "tower"),
        ("sort" = Option<String>, Query, description = "Order: latest_value (default), label or sample_count.", example = "latest_value"),
        ("descending" = Option<bool>, Query, description = "Whether the order runs from largest/last to smallest/first. Defaults to true.", example = true),
    ),
)]
pub async fn executive_heatmap(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<ExecutiveHeatmapQuery>,
) -> Result<Json<ExecutiveHeatmapPage>, (StatusCode, String)> {
    let request = heatmap_request(params).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let Some(read) = state.coverage().executive_heatmap else {
        return Ok(Json(ExecutiveHeatmapPage::unavailable(
            &request,
            REASON_READER_UNAVAILABLE,
        )));
    };
    let page = read_on_blocking_pool(move || read(request), "Executive heatmap").await?;
    Ok(Json(page))
}

#[utoipa::path(
    get,
    path = "/executive/leaderboard",
    summary = "Paged executive leaderboard for one ranked view",
    description = "Return one page of one of the daemon's five ranked executive views: `worst_sites_by_rtt`, `oversubscribed_sites`, `sites_due_upgrade`, `circuits_due_upgrade` or `top_asns_by_traffic`. Rows keep the daemon's rank order and publish into one row shape whose inapplicable fields are `null`, never zero: caps and subscriber plans in Mbps (decimal), subscription multiples dimensionless (`2.0` means twice the cap), utilization in percent of plan, median RTT in milliseconds, median retransmit in percent, and the ASN-only traffic estimate in bytes. Rows are filtered by `search`, then paged; `page` is zero-based, `page_size` defaults to 100 and clamps to 1..=250, `total_rows` counts the matches before paging, and a page past the end is an empty list. The normalized query is echoed in the body.",
    responses(
        (status = 200, description = "The filtered page and the total row count before paging.", body = ExecutiveLeaderboardPage),
        (status = 400, description = "Return 400 Bad Request when `kind` is missing or not one of the documented values, or a parameter is not a number.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon's reader fails.", body = String),
    ),
    tag = "Monitoring",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("kind" = String, Query, description = "View to read: worst_sites_by_rtt, oversubscribed_sites, sites_due_upgrade, circuits_due_upgrade or top_asns_by_traffic. Required.", example = "oversubscribed_sites"),
        ("page" = Option<usize>, Query, description = "Zero-based page index. Defaults to 0.", example = 0),
        ("page_size" = Option<usize>, Query, description = "Rows per page, clamped to 1..=250. Defaults to 100.", example = 100),
        ("search" = Option<String>, Query, description = "Case-insensitive text matched against the row's site, circuit or ASN fields.", example = "tower"),
    ),
)]
pub async fn executive_leaderboard(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<ExecutiveLeaderboardQuery>,
) -> Result<Json<ExecutiveLeaderboardPage>, (StatusCode, String)> {
    let request =
        leaderboard_request(params).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let Some(read) = state.coverage().executive_leaderboard else {
        return Ok(Json(ExecutiveLeaderboardPage::unavailable(
            &request,
            REASON_READER_UNAVAILABLE,
        )));
    };
    let page = read_on_blocking_pool(move || read(request), "Executive leaderboard").await?;
    Ok(Json(page))
}

#[cfg(test)]
mod tests {
    use super::{
        ExecutiveEntityKind, ExecutiveHeatmapQuery, ExecutiveHeatmapSort, ExecutiveLeaderboardKind,
        ExecutiveLeaderboardQuery, ExecutiveMetric, heatmap_request, leaderboard_request,
    };

    fn heatmap(query: ExecutiveHeatmapQuery) -> super::ExecutiveHeatmapRequest {
        heatmap_request(query).expect("the query is valid")
    }

    #[test]
    fn the_metric_and_kind_allowlists_name_their_values() {
        assert_eq!(
            ExecutiveMetric::parse("retransmit").expect("retransmit is a metric"),
            ExecutiveMetric::Retransmit
        );
        let refusal = ExecutiveMetric::parse("Retransmit").expect_err("spelling is exact");
        assert!(
            refusal.contains("download, upload, rtt or retransmit"),
            "the refusal names the accepted values: {refusal}"
        );
        let refusal = ExecutiveEntityKind::parse("").expect_err("no empty kind");
        assert!(refusal.contains("site, circuit or asn"));
        assert_eq!(
            ExecutiveLeaderboardKind::parse("top_asns_by_traffic").expect("the ASN view is a view"),
            ExecutiveLeaderboardKind::TopAsnsByTraffic
        );
    }

    #[test]
    fn the_heatmap_query_defaults_and_clamps() {
        let request = heatmap(ExecutiveHeatmapQuery {
            metric: Some("download".to_string()),
            kind: Some("circuit".to_string()),
            ..ExecutiveHeatmapQuery::default()
        });
        assert_eq!(request.page, 0);
        assert_eq!(request.page_size, 100);
        assert_eq!(request.sort, ExecutiveHeatmapSort::LatestValue);
        assert!(request.descending, "the default order is largest first");
        assert_eq!(request.search, None);

        let clamped = heatmap(ExecutiveHeatmapQuery {
            metric: Some("rtt".to_string()),
            kind: Some("site".to_string()),
            page: Some(3),
            page_size: Some(1_000),
            search: Some("  tower  ".to_string()),
            sort: Some("label".to_string()),
            descending: Some(false),
        });
        assert_eq!(clamped.page, 3);
        assert_eq!(clamped.page_size, 250);
        assert_eq!(clamped.search.as_deref(), Some("tower"));
        assert_eq!(clamped.sort, ExecutiveHeatmapSort::Label);
        assert!(!clamped.descending);
    }

    #[test]
    fn a_missing_metric_or_kind_is_a_named_refusal() {
        let refusal = heatmap_request(ExecutiveHeatmapQuery {
            kind: Some("site".to_string()),
            ..ExecutiveHeatmapQuery::default()
        })
        .expect_err("metric is required");
        assert!(refusal.starts_with("metric is required"), "{refusal}");

        let refusal = heatmap_request(ExecutiveHeatmapQuery {
            metric: Some("rtt".to_string()),
            ..ExecutiveHeatmapQuery::default()
        })
        .expect_err("kind is required");
        assert!(refusal.starts_with("kind is required"), "{refusal}");
    }

    #[test]
    fn an_unknown_sort_is_a_named_refusal() {
        let refusal = heatmap_request(ExecutiveHeatmapQuery {
            metric: Some("rtt".to_string()),
            kind: Some("asn".to_string()),
            sort: Some("median".to_string()),
            ..ExecutiveHeatmapQuery::default()
        })
        .expect_err("median is not a sort");
        assert!(refusal.contains("latest_value, label or sample_count"));
    }

    #[test]
    fn the_unit_follows_the_metric_and_kind() {
        assert_eq!(
            ExecutiveMetric::Download.unit_for(ExecutiveEntityKind::Site),
            "utilization_percent"
        );
        assert_eq!(
            ExecutiveMetric::Upload.unit_for(ExecutiveEntityKind::Asn),
            "mbps"
        );
        assert_eq!(
            ExecutiveMetric::Rtt.unit_for(ExecutiveEntityKind::Circuit),
            "ms"
        );
        assert_eq!(
            ExecutiveMetric::Retransmit.unit_for(ExecutiveEntityKind::Asn),
            "percent"
        );
    }

    #[test]
    fn the_leaderboard_query_keeps_the_page_and_search() {
        let request = leaderboard_request(ExecutiveLeaderboardQuery {
            kind: Some("circuits_due_upgrade".to_string()),
            page: Some(2),
            page_size: Some(40),
            search: Some(" c12 ".to_string()),
        })
        .expect("the query is valid");
        assert_eq!(request.kind, ExecutiveLeaderboardKind::CircuitsDueUpgrade);
        assert_eq!(request.page, 2);
        assert_eq!(request.page_size, 40);
        assert_eq!(request.search.as_deref(), Some("c12"));
    }
}
