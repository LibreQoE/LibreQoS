//! `GET /impact`: the fleet-wide Shaping Impact report — KPIs, CAKE tins, QoO
//! distribution, congestion attribution, the StormGuard and Ethernet-cap layers,
//! the peak-versus-idle comparison, a paged protected-subscriber table, and an
//! optional rolling timeline.
//!
//! Everything is produced by the daemon's once-per-second Impact tracker, the
//! same snapshot the node manager's Impact page renders, reached through
//! [`crate::api::CoverageReaders`]. This module owns the wire contract only: which
//! numbers are published, in which unit, and how the subscriber table is paged.
//! It never re-folds, re-ranks or repairs a producer value.
//!
//! Units (the producer's own, not re-derived here):
//! * rates are **bits per second**; event counters are per-second rates and
//!   `_24h` totals of those events;
//! * RTT and DNS are **milliseconds** in the summary and in history;
//! * CAKE sojourn is **microseconds** in the summary but **milliseconds** in the
//!   history points — that mismatch is the producer's real behaviour and is
//!   published as-is rather than silently converted on one side;
//! * `ImpactTin::throughput_bps` is bits per second: the producer's
//!   `bytes_per_sec` field already multiplies each tick's bytes by eight, so the
//!   new name states the unit that was always there;
//! * `active_flows`, circuit counts, backlog bytes and packet-count gauges are
//!   counts/bytes as produced.
//!
//! Every history `*_p95` value is the **median of that bucket's per-tick p95
//! samples**, not a pooled p95 over the whole window.
//!
//! Not measured here: nothing is sampled or cached by this module, and the
//! tracker's per-circuit map is never serialized — the subscriber table exists
//! only as the producer's ranked, bounded list. `observe_mode` means the tracker
//! is watching without enforcing, so `overflow_free_pct_24h` stays `null` rather
//! than reporting a flawless loss rate. `history_uptime_secs` bounds every `_24h`
//! field: they cover process uptime, not a wall-clock day.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::ApiState;
use crate::api::coverage::{
    REASON_READER_UNAVAILABLE, normalized_page_size, read_on_blocking_pool,
};
use crate::api::virtual_lanes::parse_window_mins;

/// The fleet's headline numbers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactKpis {
    /// Circuits the tracker is monitoring right now (circuit count).
    pub monitored_circuits: u32,
    /// Active flows observed in the current tick (flow count).
    pub active_flows: u64,
    /// Delivered throughput, download direction, in bits per second.
    pub throughput_down_bps: u64,
    /// Delivered throughput, upload direction, in bits per second.
    pub throughput_up_bps: u64,
    /// Fleet RTT p50, in milliseconds.
    pub fleet_rtt_p50_ms: f32,
    /// Fleet RTT p90, in milliseconds.
    pub fleet_rtt_p90_ms: f32,
    /// DNS resolution p50, in milliseconds.
    pub dns_p50_ms: f32,
    /// DNS resolution p90, in milliseconds.
    pub dns_p90_ms: f32,
    /// CAKE sojourn p50, in microseconds (the summary's unit; history is in ms).
    pub cake_sojourn_p50_us: u32,
    /// CAKE sojourn p95, in microseconds (the summary's unit; history is in ms).
    pub cake_sojourn_p95_us: u32,
    /// Voice-tin sojourn p95, in microseconds.
    pub voice_sojourn_p95_us: u32,
    /// RT-video-tin sojourn p95, in microseconds.
    pub video_sojourn_p95_us: u32,
    /// Voice-plus-video sojourn p95, in microseconds.
    pub voice_video_sojourn_p95_us: u32,
    /// Circuits with an active CAKE qdisc right now (circuit count).
    pub cake_active_circuits_now: u32,
    /// Distinct circuits CAKE paced in the retained window (circuit count).
    pub cake_paced_circuits_24h: u32,
    /// Distinct circuits protected in the retained window (circuit count).
    pub total_protected_circuits_24h: u32,
    /// ECN marks per second in the current tick (events per second).
    pub ecn_marks_per_sec: u64,
    /// CoDel drops per second in the current tick (events per second).
    pub codel_drops_per_sec: u64,
    /// Overflow drops per second in the current tick (events per second).
    pub overflow_drops_per_sec: u64,
    /// ECN marks recorded over the retained window (event total).
    pub ecn_marks_24h: u64,
    /// CoDel drops recorded over the retained window (event total).
    pub codel_drops_24h: u64,
    /// Overflow drops recorded over the retained window (event total).
    pub overflow_drops_24h: u64,
    /// Share of the retained window with zero ECN marks, in percent. `null` =
    /// not computable (too little history).
    pub zero_loss_ecn_pct_24h: Option<f32>,
    /// Share of the retained window free of overflow drops, in percent. `null` =
    /// not computable, or the tracker is in observe mode and is not enforcing.
    pub overflow_free_pct_24h: Option<f32>,
    /// Seconds the tracker has been recording. Every `_24h` field above covers
    /// this span, which is process uptime — not a wall-clock day.
    pub history_uptime_secs: u64,
}

/// One CAKE tin's protection telemetry, in display priority order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactTin {
    /// Tin key: `voice`, `video`, `best_effort` or `bulk`.
    pub tin_key: String,
    /// Tin throughput, in bits per second, at the tracker's nominal 1 Hz cadence.
    pub throughput_bps: u64,
    /// Share of the tick's total tin traffic, in percent (0–100).
    pub traffic_share_pct: f32,
    /// Tin sojourn p50, in microseconds.
    pub sojourn_p50_us: u32,
    /// Tin sojourn p95, in microseconds.
    pub sojourn_p95_us: u32,
    /// Tin backlog, in bytes (a gauge, not a rate).
    pub backlog_bytes: u64,
    /// Circuits with traffic in this tin this tick (circuit count).
    pub active_circuits: u32,
}

/// Fleet Quality-of-Outcome tier distribution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactQoo {
    /// Circuits scoring 90 or better (circuit count).
    pub excellent: u32,
    /// Circuits scoring 70–90 (circuit count).
    pub good: u32,
    /// Circuits scoring 50–70 (circuit count).
    pub fair: u32,
    /// Circuits scoring below 50 (circuit count).
    pub poor: u32,
    /// Circuits with no QoO score this tick (circuit count).
    pub unscored: u32,
    /// Circuits with a score this tick (circuit count).
    pub scored_total: u32,
    /// Healthy share of the scored circuits now, in percent. `null` = nothing
    /// scored.
    pub healthy_pct: Option<f32>,
    /// Circuits above the busy-utilisation threshold now (circuit count).
    pub busy_circuits_now: u32,
    /// Of those busy circuits, the healthy ones now (circuit count).
    pub busy_healthy_now: u32,
    /// Distinct circuits that were busy in the retained window (circuit count).
    pub busy_circuits_24h: u32,
    /// Of those, the ones that stayed healthy (circuit count).
    pub busy_healthy_24h: u32,
    /// Healthy share of the busy circuits over the retained window, in percent.
    /// `null` = no busy circuits recorded.
    pub busy_healthy_pct_24h: Option<f32>,
}

/// Where congestion lives, by bottleneck attribution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactAttribution {
    /// Circuits attributed to local Wi-Fi (circuit count).
    pub local_wifi: u32,
    /// Circuits attributed to a shared AP/OLT (circuit count).
    pub shared_ap: u32,
    /// Circuits limited by their own plan (circuit count).
    pub plan_limit: u32,
    /// Circuits attributed as healthy (circuit count).
    pub healthy: u32,
    /// Circuits the classifier could not separate (circuit count).
    pub ambiguous: u32,
    /// Circuits the classifier did not classify (circuit count).
    pub unclassified: u32,
}

/// The StormGuard layer's contribution to the report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StormGuardLayer {
    /// Whether StormGuard is enabled on this node.
    pub enabled: bool,
    /// Sites StormGuard is monitoring (site count).
    pub monitored_sites: u32,
    /// Sites StormGuard has clamped right now (site count).
    pub clamped_sites_now: u32,
    /// Rate interventions made over the retained window (event total).
    pub interventions_24h: u32,
}

/// The Ethernet-cap layer's contribution to the report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EthernetCapsLayer {
    /// Capped targets recorded (target count).
    pub total_capped: u32,
    /// Capped targets that are circuits (circuit count).
    pub circuits_capped: u32,
    /// Capped targets that are topology nodes (node count).
    pub nodes_capped: u32,
    /// Targets capped at 10M (target count).
    pub ten_m_count: u32,
    /// Targets capped at 100M (target count).
    pub hundred_m_count: u32,
    /// Download rate the caps prevented from being driven, in Mbps (decimal).
    pub prevented_overdrive_down_mbps: f64,
}

/// The peak-hour versus off-peak comparison, available once enough history has
/// accumulated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactPeakComparison {
    /// Unix seconds at the start of the peak bucket (a timestamp).
    pub peak_window_start_unix: u64,
    /// Throughput measured in the peak bucket, in bits per second.
    pub peak_throughput_bps: u64,
    /// RTT p90 in the peak bucket, in milliseconds.
    pub peak_rtt_p90_ms: f32,
    /// CAKE sojourn p95 in the peak bucket, in milliseconds.
    pub peak_sojourn_p95_ms: f32,
    /// RTT p90 while idle, in milliseconds.
    pub idle_rtt_p90_ms: f32,
    /// CAKE sojourn p95 while idle, in milliseconds.
    pub idle_sojourn_p95_ms: f32,
    /// Peak minus idle RTT p90, in milliseconds.
    pub peak_vs_idle_rtt_delta_ms: f32,
}

/// One protected subscriber, as the tracker ranks them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactSubscriber {
    /// Circuit id from `ShapedDevices.csv`.
    pub circuit_id: String,
    /// Circuit name from `ShapedDevices.csv`.
    pub circuit_name: String,
    /// Effective parent node name for display.
    pub parent_node: String,
    /// Delivered download rate, in bits per second.
    pub down_bps: u64,
    /// The circuit's configured download plan, in bits per second.
    pub plan_down_bps: u64,
    /// Local sojourn p99, in microseconds.
    pub sojourn_p99_us: u32,
    /// ECN marks per second (events per second).
    pub ecn_marks_per_sec: u64,
    /// CoDel drops per second (events per second).
    pub codel_drops_per_sec: u64,
    /// Virtual-lane AQM marks per second (events per second).
    pub vl_aqm_marks_per_sec: u64,
    /// Virtual-lane AQM drops per second (events per second).
    pub vl_aqm_drops_per_sec: u64,
    /// Whether this circuit is inside a virtual lane right now.
    pub vl_active: bool,
    /// Sojourn saved by the virtual lane, in microseconds.
    pub vl_delta_saved_us: u32,
    /// Sojourn delta before the virtual lane engaged, in microseconds.
    pub vl_before_delta_us: u32,
    /// Sojourn delta after the virtual lane engaged, in microseconds.
    pub vl_after_delta_us: u32,
    /// Circuit QoO score, in 0–100 points. `null` = no score.
    pub qoo_score: Option<f32>,
    /// The ACM bottleneck class the tracker attributed.
    pub acm_class: String,
    /// Whether an Ethernet cap applies to this circuit.
    pub ethernet_capped: bool,
}

/// One rolling Impact history point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactHistoryPoint {
    /// Unix seconds this bucket closes on (a timestamp, not a duration).
    pub unix_secs: u64,
    /// Delivered download throughput for the bucket, in bits per second.
    pub throughput_down_bps: u64,
    /// Delivered upload throughput for the bucket, in bits per second.
    pub throughput_up_bps: u64,
    /// RTT p50 for the bucket, in milliseconds.
    pub rtt_p50_ms: f32,
    /// RTT p90 for the bucket, in milliseconds.
    pub rtt_p90_ms: f32,
    /// CAKE sojourn p50 for the bucket, in **milliseconds** (the summary reports
    /// the same statistic in microseconds).
    pub cake_sojourn_p50_ms: f32,
    /// CAKE sojourn p95 for the bucket, in **milliseconds**, as the median of the
    /// bucket's per-tick p95 samples (not a pooled p95).
    pub cake_sojourn_p95_ms: f32,
    /// Greatest number of circuits protected in the bucket (circuit count).
    pub active_protected_circuits: u32,
    /// ECN marks per second, averaged over the bucket (events per second).
    pub ecn_marks_per_sec: u64,
    /// CoDel drops per second, averaged over the bucket (events per second).
    pub codel_drops_per_sec: u64,
    /// Overflow drops per second, averaged over the bucket (events per second).
    pub overflow_drops_per_sec: u64,
}

/// The normalized query echoed in the response body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactQueryEcho {
    /// Zero-based page index that was served.
    pub page: usize,
    /// Rows per page that was applied, clamped to 1..=250.
    pub page_size: usize,
    /// The history window that was requested, in minutes, or `null` when no
    /// history was asked for (and none was computed).
    pub window_mins: Option<u32>,
}

/// The fleet Shaping Impact report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ImpactReport {
    /// `ok` or `unavailable`, following the mount's status convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable order.
    pub unavailable_reasons: Vec<String>,
    /// Whether the tracker is watching without enforcing. `null` = no tracker
    /// sample.
    pub observe_mode: Option<bool>,
    /// Whether the tracker is serving last-good data. `null` = no tracker sample.
    pub stale: Option<bool>,
    /// The headline numbers.
    pub kpis: Option<ImpactKpis>,
    /// One row per CAKE tin, in display priority order.
    pub tins: Option<Vec<ImpactTin>>,
    /// The QoO tier distribution.
    pub qoo: Option<ImpactQoo>,
    /// Where congestion lives.
    pub congestion_attribution: Option<ImpactAttribution>,
    /// The StormGuard layer.
    pub stormguard: Option<StormGuardLayer>,
    /// The Ethernet-cap layer.
    pub ethernet_caps: Option<EthernetCapsLayer>,
    /// The peak-versus-idle comparison, or `null` until enough history has
    /// accumulated.
    pub peak_comparison: Option<ImpactPeakComparison>,
    /// The normalized query these rows were produced from.
    pub query: ImpactQueryEcho,
    /// Number of subscribers the tracker ranked before paging. `null` = the
    /// source is unavailable.
    pub total_rows: Option<usize>,
    /// The requested page of the source-ranked protected subscribers, or `null`
    /// when the source is unavailable. The list is bounded by the producer, so a
    /// page past its end is an empty list.
    pub subscribers: Option<Vec<ImpactSubscriber>>,
    /// The rolling timeline for `window_mins`, or `null` when no window was
    /// requested.
    pub history: Option<Vec<ImpactHistoryPoint>>,
}

/// The raw `GET /impact` query.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
pub struct ImpactQuery {
    /// Zero-based page index for the subscriber table. Defaults to 0.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    pub page_size: Option<usize>,
    /// Optional history window in minutes: `15`, `60` or `1440`. Omit for no
    /// history work at all.
    pub window_mins: Option<u32>,
}

/// A validated Impact read handed to the daemon's reader.
#[derive(Clone, Debug, PartialEq)]
pub struct ImpactRequest {
    /// Zero-based page index.
    pub page: usize,
    /// Rows per page, already clamped to 1..=250.
    pub page_size: usize,
    /// The history window, when one was asked for.
    pub window_mins: Option<u32>,
}

impl From<&ImpactRequest> for ImpactQueryEcho {
    fn from(request: &ImpactRequest) -> Self {
        Self {
            page: request.page,
            page_size: request.page_size,
            window_mins: request.window_mins,
        }
    }
}

impl ImpactReport {
    /// A report this mount cannot produce, naming why.
    pub fn unavailable(request: &ImpactRequest, reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            observe_mode: None,
            stale: None,
            kpis: None,
            tins: None,
            qoo: None,
            congestion_attribution: None,
            stormguard: None,
            ethernet_caps: None,
            peak_comparison: None,
            query: ImpactQueryEcho::from(request),
            total_rows: None,
            subscribers: None,
            history: None,
        }
    }
}

/// Validates the query into the read handed to the daemon.
fn impact_request(query: ImpactQuery) -> Result<ImpactRequest, String> {
    Ok(ImpactRequest {
        page: query.page.unwrap_or(0),
        page_size: normalized_page_size(query.page_size),
        window_mins: parse_window_mins(query.window_mins)?,
    })
}

#[utoipa::path(
    get,
    path = "/impact",
    summary = "Fleet Shaping Impact: KPIs, CAKE tins, QoO and protected subscribers",
    description = "Return the daemon's fleet-wide Shaping Impact report: headline KPIs (monitored circuits, active flows, throughput in bits per second, fleet RTT and DNS in milliseconds, CAKE sojourn in microseconds, protection and loss counters as per-second rates plus 24h totals); one row per CAKE tin in display priority order with its share in percent, sojourn percentiles in microseconds, backlog in bytes and its throughput in bits per second; the QoO tier distribution with its healthy and busy shares in percent; the congestion-attribution counts; the StormGuard and Ethernet-cap layer summaries; the peak-versus-idle comparison; and the tracker's ranked protected-subscriber table, server-paged with `page`/`page_size` (default 100, max 250) and `total_rows` counted before slicing. Pass `window_mins` (15, 60 or 1440) to add the rolling timeline, whose sojourn values are in milliseconds and whose p95 values are medians of per-tick p95s; omit it and no history work happens and `history` is null. Every 24h field covers `history_uptime_secs` of process uptime, not a wall-clock day. A source that has not measured answers `unavailable` with a reason and null sections, never zeros; in observe mode `overflow_free_pct_24h` stays null because nothing was enforced.",
    responses(
        (status = 200, description = "The Impact report with the subscriber table paged.", body = ImpactReport),
        (status = 400, description = "Return 400 Bad Request when `window_mins` is not 15, 60 or 1440, or a paging parameter is not a number.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon reader fails.", body = String),
    ),
    tag = "Monitoring",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("page" = Option<usize>, Query, description = "Zero-based page index for the subscriber table. Defaults to 0.", example = 0),
        ("page_size" = Option<usize>, Query, description = "Rows per page, clamped to 1..=250. Defaults to 100.", example = 100),
        ("window_mins" = Option<u32>, Query, description = "Optional history window in minutes: 15, 60 or 1440. Omit to skip history entirely.", example = 60),
    ),
)]
pub async fn impact(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<ImpactQuery>,
) -> Result<Json<ImpactReport>, (StatusCode, String)> {
    let request = impact_request(params).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let Some(read) = state.coverage().impact else {
        return Ok(Json(ImpactReport::unavailable(
            &request,
            REASON_READER_UNAVAILABLE,
        )));
    };
    let report = read_on_blocking_pool(move || read(request), "Impact").await?;
    Ok(Json(report))
}

#[cfg(test)]
mod tests {
    use super::{ImpactQuery, impact_request};

    #[test]
    fn the_impact_query_defaults_and_clamps() {
        let request = impact_request(ImpactQuery::default()).expect("defaults");
        assert_eq!(request.page, 0);
        assert_eq!(request.page_size, 100);
        assert_eq!(request.window_mins, None);

        let request = impact_request(ImpactQuery {
            page: Some(1),
            page_size: Some(0),
            window_mins: Some(15),
        })
        .expect("the query is valid");
        assert_eq!(request.page, 1);
        assert_eq!(
            request.page_size, 1,
            "a page size below one clamps up to one"
        );
        assert_eq!(request.window_mins, Some(15));
    }

    #[test]
    fn an_unsupported_window_is_refused_with_the_accepted_values() {
        let refusal = impact_request(ImpactQuery {
            window_mins: Some(30),
            ..ImpactQuery::default()
        })
        .expect_err("30 is not a supported window");
        assert!(
            refusal.contains("window_mins must be one of 15, 60 or 1440"),
            "{refusal}"
        );
    }
}
