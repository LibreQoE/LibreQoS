//! `GET /virtual_lanes`: the ACM v2 fleet, its active lanes, its shared AP/OLT
//! nodes, the operator overrides, and the rolling Virtual Lanes impact.
//!
//! Every field comes from the daemon's own ACM v2 producers — the resolved
//! bridge snapshot, the once-per-second Virtual Lanes tracker, and the operator
//! override store — mapped by the same pure function the node manager's Virtual
//! Lanes page uses, so the API and the page cannot disagree. This module owns the
//! wire contract: one section per request, paging, and the unit of each number.
//!
//! Units: lane and plan rates are **bits per second**; every `*_us` value is
//! **microseconds**; `latency_reduction_pct` is a **percent**; `active_secs` is
//! elapsed seconds; `history_uptime_secs` is elapsed seconds and bounds every
//! `_24h` counter (they cover process uptime, not a wall-clock day); history
//! points are Unix seconds.
//!
//! Sections (exactly one per request, paged independently):
//! * `active_lanes` (default) — one row per circuit currently inside a virtual
//!   lane, sorted by circuit id then lane epoch;
//! * `shared_nodes` — one row per AP/OLT currently firing the shared-node signal,
//!   sorted by the bridge's numeric node id;
//! * `overrides` — the explicit per-circuit opt-in/exclude choices, sorted by
//!   circuit id.
//!
//! Not measured here: nothing is sampled or cached by this module, the tracker's
//! internal maps are never serialized (they are reachable only through these
//! paged shapes), and an ACM v2 fleet that is legitimately switched off answers
//! `enabled: false` with empty sections rather than an error. A bridge that is
//! not running, or that has not delivered its first poll, answers `unavailable`
//! with a reason — never a zeroed summary.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::ApiState;
use crate::api::circuit_queue::CircuitAcmVirtualLane;
use crate::api::coverage::{
    REASON_READER_UNAVAILABLE, normalized_page_size, read_on_blocking_pool,
};

/// The reason a fleet document answers when the ACM v2 override store could not
/// be read: the counts and the override list are unknown, the rest is measured.
pub const REASON_ACM_OVERRIDES_UNREADABLE: &str = "acm_overrides_unreadable";

/// Which Virtual Lanes table a request selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LaneSection {
    /// Circuits currently inside a virtual lane.
    ActiveLanes,
    /// AP/OLT nodes currently firing the shared-node signal.
    SharedNodes,
    /// Explicit per-circuit ACM v2 overrides.
    Overrides,
}

impl LaneSection {
    /// Parses the `section` query value, or says which values are accepted.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "active_lanes" => Ok(Self::ActiveLanes),
            "shared_nodes" => Ok(Self::SharedNodes),
            "overrides" => Ok(Self::Overrides),
            other => Err(format!(
                "section must be one of active_lanes, shared_nodes or overrides; got {other:?}"
            )),
        }
    }
}

/// One circuit currently inside an ACM v2 virtual lane.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LaneRow {
    /// Circuit id from `ShapedDevices.csv`.
    pub circuit_id: String,
    /// Circuit name from `ShapedDevices.csv`.
    pub circuit_name: String,
    /// Effective parent node name for display.
    pub parent_node: String,
    /// The controller's reason code for opening the lane.
    pub reason: String,
    /// Why this lane needs an operator's attention, when the tracker flagged it.
    pub attention_reason: Option<String>,
    /// How long this lane has been active, in elapsed seconds.
    pub active_secs: u64,
    /// The lane's entry-peak RTT delta, in microseconds.
    pub entry_peak_delta_us: u32,
    /// Packets dropped because the lane overflowed (drop count).
    pub overflow_drops: u64,
    /// The live lane sample: rates in bits per second, RTT deltas in
    /// microseconds, queue and member gauges as counts.
    pub lane: Option<CircuitAcmVirtualLane>,
}

/// One AP/OLT node currently firing the ACM shared-node signal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SharedNodeRow {
    /// The bridge's numeric node identifier (not a `network.json` id).
    pub node_id: u32,
    /// Node name as the bridge reports it.
    pub node_name: String,
    /// Signals observed for this node in the current interval (signal count).
    pub signals: u64,
}

/// One explicit per-circuit ACM v2 override.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LaneOverrideRow {
    /// Circuit id the override applies to.
    pub circuit_id: String,
    /// `true` = force virtual lanes on for this circuit, `false` = exclude it.
    pub enabled: bool,
}

/// Fleet-wide Virtual Lanes impact counters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LaneImpact {
    /// Median entry RTT delta across active lanes, in microseconds.
    pub median_entry_delta_us: u32,
    /// Median current RTT delta across active lanes, in microseconds.
    pub median_current_delta_us: u32,
    /// Latency reduction from the entry peak to the current delta, in percent.
    /// `null` = not computable from the retained samples.
    pub latency_reduction_pct: Option<f32>,
    /// Distinct circuits that used a virtual lane in the retained window
    /// (circuit count).
    pub unique_circuits_24h: u32,
    /// Virtual-lane episodes started in the retained window (episode count).
    pub episodes_24h: u32,
    /// Subscriber plan rate preserved while a lane absorbed congestion, in bits
    /// per second.
    pub preserved_plan_bps: u64,
    /// AP/OLT nodes whose shared-node veto fired in the retained window (node
    /// count).
    pub shared_veto_nodes_24h: u32,
    /// Seconds the tracker has been recording. Every `_24h` counter above covers
    /// this span, which is process uptime — not a wall-clock day.
    pub history_uptime_secs: u64,
}

/// One rolling Virtual Lanes history point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LaneHistoryPoint {
    /// Unix seconds this bucket closes on (a timestamp, not a duration).
    pub unix_secs: u64,
    /// Greatest number of simultaneously active lanes in the bucket (lane count).
    pub active_lanes_max: u32,
    /// Median entry RTT delta over the bucket, in microseconds.
    pub median_entry_delta_us: u32,
    /// Median current RTT delta over the bucket, in microseconds.
    pub median_current_delta_us: u32,
    /// Greatest number of shared-node vetoes in the bucket (node count).
    pub shared_veto_nodes: u32,
}

/// The normalized query echoed in the response body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct VirtualLanesQueryEcho {
    /// The section that was served.
    pub section: LaneSection,
    /// Zero-based page index that was served.
    pub page: usize,
    /// Rows per page that was applied, clamped to 1..=250.
    pub page_size: usize,
    /// The history window that was requested, in minutes, or `null` when no
    /// history was asked for (and none was computed).
    pub window_mins: Option<u32>,
}

/// The whole ACM v2 fleet document for one section.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct VirtualLanesReport {
    /// `ok` or `unavailable`, following the mount's status convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable order.
    pub unavailable_reasons: Vec<String>,
    /// Whether the bridge reports ACM v2 as enabled right now. `false` with empty
    /// sections is a legitimately switched-off fleet, not an error. `null` = no
    /// fleet state was read.
    pub enabled: Option<bool>,
    /// The node's configured default for virtual lanes. `null` = not read.
    pub global_default_enabled: Option<bool>,
    /// Whether the override store could not be read. `overrides_opt_in` and
    /// `overrides_exclude` are `null` when this is true or when nothing was read.
    pub overrides_load_failed: Option<bool>,
    /// Explicit opt-in overrides (circuit count).
    pub overrides_opt_in: Option<u32>,
    /// Explicit exclude overrides (circuit count).
    pub overrides_exclude: Option<u32>,
    /// Directional rate pairs the bridge is tracking (count).
    pub tracked_dirs: Option<u32>,
    /// Circuits the bridge is monitoring for ACM (circuit count).
    pub monitored_circuits: Option<u32>,
    /// Shared-node signals observed this interval (signal count).
    pub shared_node_signals: Option<u64>,
    /// Lanes flagged for attention right now (lane count).
    pub flagged_lanes_now: Option<u32>,
    /// Fleet-wide impact counters.
    pub impact: Option<LaneImpact>,
    /// The normalized query these rows were produced from.
    pub query: VirtualLanesQueryEcho,
    /// Number of rows in the selected section before paging. `null` = the source
    /// is unavailable.
    pub total_rows: Option<usize>,
    /// The `active_lanes` section's page, or `null` for another section or an
    /// unavailable source.
    pub lanes: Option<Vec<LaneRow>>,
    /// The `shared_nodes` section's page, or `null` for another section or an
    /// unavailable source.
    pub shared_nodes: Option<Vec<SharedNodeRow>>,
    /// The `overrides` section's page, or `null` for another section, an
    /// unavailable source, or a failed override read.
    pub overrides: Option<Vec<LaneOverrideRow>>,
    /// The rolling history for `window_mins`, or `null` when no window was
    /// requested.
    pub history: Option<Vec<LaneHistoryPoint>>,
}

/// The raw `GET /virtual_lanes` query.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
pub struct VirtualLanesQuery {
    /// Section to serve: `active_lanes` (default), `shared_nodes` or
    /// `overrides`.
    pub section: Option<String>,
    /// Zero-based page index. Defaults to 0.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    pub page_size: Option<usize>,
    /// Optional history window in minutes: `15`, `60` or `1440`. Omit for no
    /// history work at all.
    pub window_mins: Option<u32>,
}

/// A validated Virtual Lanes read handed to the daemon's reader.
#[derive(Clone, Debug, PartialEq)]
pub struct VirtualLanesRequest {
    /// The section to serve.
    pub section: LaneSection,
    /// Zero-based page index.
    pub page: usize,
    /// Rows per page, already clamped to 1..=250.
    pub page_size: usize,
    /// The history window, when one was asked for.
    pub window_mins: Option<u32>,
}

impl From<&VirtualLanesRequest> for VirtualLanesQueryEcho {
    fn from(request: &VirtualLanesRequest) -> Self {
        Self {
            section: request.section,
            page: request.page,
            page_size: request.page_size,
            window_mins: request.window_mins,
        }
    }
}

impl VirtualLanesReport {
    /// A fleet document this mount cannot produce, naming why.
    pub fn unavailable(request: &VirtualLanesRequest, reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            enabled: None,
            global_default_enabled: None,
            overrides_load_failed: None,
            overrides_opt_in: None,
            overrides_exclude: None,
            tracked_dirs: None,
            monitored_circuits: None,
            shared_node_signals: None,
            flagged_lanes_now: None,
            impact: None,
            query: VirtualLanesQueryEcho::from(request),
            total_rows: None,
            lanes: None,
            shared_nodes: None,
            overrides: None,
            history: None,
        }
    }
}

/// The history window a request asked for, if it is one of the three supported
/// spans.
///
/// Only `15`, `60` and `1440` minutes are accepted: the tracker keeps 10-second
/// buckets to 15 minutes and one-minute buckets beyond that, so any other span
/// would silently mean a different resolution.
pub fn parse_window_mins(raw: Option<u32>) -> Result<Option<u32>, String> {
    match raw {
        None => Ok(None),
        Some(mins) if matches!(mins, 15 | 60 | 1_440) => Ok(Some(mins)),
        Some(other) => Err(format!(
            "window_mins must be one of 15, 60 or 1440; got {other}"
        )),
    }
}

/// Validates the query into the read handed to the daemon.
fn virtual_lanes_request(query: VirtualLanesQuery) -> Result<VirtualLanesRequest, String> {
    let section = match query.section.as_deref() {
        Some(raw) => LaneSection::parse(raw)?,
        None => LaneSection::ActiveLanes,
    };
    Ok(VirtualLanesRequest {
        section,
        page: query.page.unwrap_or(0),
        page_size: normalized_page_size(query.page_size),
        window_mins: parse_window_mins(query.window_mins)?,
    })
}

#[utoipa::path(
    get,
    path = "/virtual_lanes",
    summary = "ACM virtual lanes: the fleet, its active lanes and its impact",
    description = "Return the node's ACM v2 virtual-lane fleet as one paged section at a time. `active_lanes` (the default) lists the circuits currently inside a virtual lane with the controller's reason, how long the lane has been active in seconds, its entry-peak RTT delta in microseconds, overflow drop count and the live lane sample (rates in bits per second, RTT deltas in microseconds). `shared_nodes` lists the AP/OLT nodes currently firing the shared-node signal by the bridge's numeric node id. `overrides` lists the explicit per-circuit opt-in and exclude choices. Every response carries the fleet flags (`enabled`, the configured default, whether the override store could be read), the tracked/monitored/flagged counters, the rolling impact counters (deltas in microseconds, preserved plan in bits per second, a latency reduction percentage, and `history_uptime_secs` bounding every 24h counter), and the echoed query. Pass `window_mins` (15, 60 or 1440) to add the rolling timeline; omit it and no history work happens and `history` is null. A fleet that is legitimately switched off answers `enabled: false` with empty sections; an ACM source that has not measured answers `unavailable` with a reason.",
    responses(
        (status = 200, description = "The fleet document with the requested section paged.", body = VirtualLanesReport),
        (status = 400, description = "Return 400 Bad Request when `section` is unknown, `window_mins` is not 15, 60 or 1440, or a paging parameter is not a number.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon reader fails.", body = String),
    ),
    tag = "Monitoring",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("section" = Option<String>, Query, description = "Section to serve: active_lanes (default), shared_nodes or overrides.", example = "active_lanes"),
        ("page" = Option<usize>, Query, description = "Zero-based page index. Defaults to 0.", example = 0),
        ("page_size" = Option<usize>, Query, description = "Rows per page, clamped to 1..=250. Defaults to 100.", example = 100),
        ("window_mins" = Option<u32>, Query, description = "Optional history window in minutes: 15, 60 or 1440. Omit to skip history entirely.", example = 60),
    ),
)]
pub async fn virtual_lanes(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<VirtualLanesQuery>,
) -> Result<Json<VirtualLanesReport>, (StatusCode, String)> {
    let request =
        virtual_lanes_request(params).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let Some(read) = state.coverage().virtual_lanes else {
        return Ok(Json(VirtualLanesReport::unavailable(
            &request,
            REASON_READER_UNAVAILABLE,
        )));
    };
    let report = read_on_blocking_pool(move || read(request), "Virtual lanes").await?;
    Ok(Json(report))
}

#[cfg(test)]
mod tests {
    use super::{LaneSection, VirtualLanesQuery, virtual_lanes_request};

    #[test]
    fn the_section_defaults_and_the_page_clamps() {
        let request = virtual_lanes_request(VirtualLanesQuery::default()).expect("defaults");
        assert_eq!(request.section, LaneSection::ActiveLanes);
        assert_eq!(request.page, 0);
        assert_eq!(request.page_size, 100);
        assert_eq!(request.window_mins, None, "no window means no history work");

        let request = virtual_lanes_request(VirtualLanesQuery {
            section: Some("overrides".to_string()),
            page: Some(4),
            page_size: Some(900),
            window_mins: Some(1_440),
        })
        .expect("the query is valid");
        assert_eq!(request.section, LaneSection::Overrides);
        assert_eq!(request.page, 4);
        assert_eq!(request.page_size, 250);
        assert_eq!(request.window_mins, Some(1_440));
    }

    #[test]
    fn only_the_three_windows_are_accepted() {
        for accepted in [15, 60, 1_440] {
            assert_eq!(
                virtual_lanes_request(VirtualLanesQuery {
                    window_mins: Some(accepted),
                    ..VirtualLanesQuery::default()
                })
                .expect("a supported window")
                .window_mins,
                Some(accepted)
            );
        }
        let refusal = virtual_lanes_request(VirtualLanesQuery {
            window_mins: Some(30),
            ..VirtualLanesQuery::default()
        })
        .expect_err("30 is not a supported window");
        assert!(
            refusal.contains("window_mins must be one of 15, 60 or 1440"),
            "{refusal}"
        );
    }

    #[test]
    fn an_unknown_section_names_the_sections() {
        let refusal = virtual_lanes_request(VirtualLanesQuery {
            section: Some("fleet".to_string()),
            ..VirtualLanesQuery::default()
        })
        .expect_err("fleet is not a section");
        assert!(
            refusal.contains("active_lanes, shared_nodes or overrides"),
            "{refusal}"
        );
    }
}
