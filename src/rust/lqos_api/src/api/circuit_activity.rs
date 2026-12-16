//! `GET /circuit/{circuit_id}/activity`: one circuit's live traffic, either as a
//! paged flow table or as its top autonomous systems.
//!
//! Both views come from the daemon's circuit-activity producers — the same ones
//! the circuit page's `Traffic Flows` and `Top ASNs` tabs read — reached through
//! [`crate::api::CoverageReaders`]. This module owns the wire contract: the sort
//! allowlist, the paging, and the unit of every number. It runs exactly one flow
//! scan per request; there is no second walk of the active-flow set.
//!
//! Units:
//! * flow and ASN rates are **bits per second**, converted from the wire's bytes
//!   by the daemon's own translation (this module never multiplies by eight);
//! * byte and packet counters are as produced (bytes, packet counts);
//! * TCP retransmits are published as **percent 0–100**: the producer's value is
//!   a fraction 0–1, multiplied by 100 exactly once here, and `null` when the
//!   direction had no packet denominator (an unmeasured rate, never 0 %);
//! * RTT is **nanoseconds**, with the producer's zero sentinel published as
//!   `null`;
//! * QoO is **0–100 score points**, `null` when the direction has no score.
//!
//! Not measured here: nothing is sampled or cached by this module, there is no
//! history, and the flow set is exactly the daemon's recent-window snapshot. A
//! known circuit with no live flows answers an empty page, never an error; a
//! circuit the daemon does not know answers 404.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::ApiState;
use crate::api::coverage::{
    DEFAULT_PAGE_SIZE, REASON_READER_UNAVAILABLE, normalized_page_size, read_on_blocking_pool,
};

/// Which view of the circuit's activity a request selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActivityView {
    /// One row per live flow, paged and sorted.
    Flows,
    /// The circuit's top autonomous systems, capped at ten by the daemon.
    TopAsns,
}

impl ActivityView {
    /// Parses the `view` query value, or says which values are accepted.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "flows" => Ok(Self::Flows),
            "top_asns" => Ok(Self::TopAsns),
            other => Err(format!(
                "view must be one of flows or top_asns; got {other:?}"
            )),
        }
    }
}

/// The flow table's sort allowlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FlowSort {
    /// By the flow's current rate.
    Rate,
    /// By protocol label.
    Protocol,
    /// By bytes sent, both directions summed.
    Bytes,
    /// By packets sent, both directions summed.
    Packets,
    /// By retransmit fraction, both directions summed.
    Retransmits,
    /// By RTT, both directions summed.
    Rtt,
    /// By QoO, both directions summed.
    Qoo,
    /// By ASN name.
    Asn,
    /// By ASN country.
    Country,
    /// By remote IP.
    Ip,
}

impl FlowSort {
    /// Parses the `sort` query value, or says which values are accepted.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "rate" => Ok(Self::Rate),
            "protocol" => Ok(Self::Protocol),
            "bytes" => Ok(Self::Bytes),
            "packets" => Ok(Self::Packets),
            "retransmits" => Ok(Self::Retransmits),
            "rtt" => Ok(Self::Rtt),
            "qoo" => Ok(Self::Qoo),
            "asn" => Ok(Self::Asn),
            "country" => Ok(Self::Country),
            "ip" => Ok(Self::Ip),
            other => Err(format!(
                "sort must be one of rate, protocol, bytes, packets, retransmits, rtt, qoo, asn, \
                 country or ip; got {other:?}"
            )),
        }
    }

    /// The daemon producer's sort-column spelling for this order.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rate => "rate",
            Self::Protocol => "protocol",
            Self::Bytes => "bytes",
            Self::Packets => "packets",
            Self::Retransmits => "retransmits",
            Self::Rtt => "rtt",
            Self::Qoo => "qoo",
            Self::Asn => "asn",
            Self::Country => "country",
            Self::Ip => "ip",
        }
    }
}

/// One live flow on the circuit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ActivityFlowRow {
    /// Current download rate, in bits per second.
    pub down_bps: u64,
    /// Current upload rate, in bits per second.
    pub up_bps: u64,
    /// Download bytes sent, in bytes.
    pub bytes_sent_down: u64,
    /// Upload bytes sent, in bytes.
    pub bytes_sent_up: u64,
    /// Download packets sent (packet count).
    pub packets_sent_down: u64,
    /// Upload packets sent (packet count).
    pub packets_sent_up: u64,
    /// Download TCP retransmissions (retry count).
    pub tcp_retransmits_down: u64,
    /// Upload TCP retransmissions (retry count).
    pub tcp_retransmits_up: u64,
    /// Download TCP retransmit rate, in percent (0–100). `null` = the direction
    /// had no packet denominator, which is not the same as 0 %.
    pub retransmit_down_percent: Option<f32>,
    /// Upload TCP retransmit rate, in percent (0–100), or `null` as above.
    pub retransmit_up_percent: Option<f32>,
    /// Download-direction RTT p50, in nanoseconds. `null` = no RTT sample.
    pub rtt_down_nanos: Option<u64>,
    /// Upload-direction RTT p50, in nanoseconds. `null` = no RTT sample.
    pub rtt_up_nanos: Option<u64>,
    /// Download QoO score, in 0–100 points. `null` = no score for this flow.
    pub qoo_down: Option<f32>,
    /// Upload QoO score, in 0–100 points. `null` = no score for this flow.
    pub qoo_up: Option<f32>,
    /// Protocol label as the daemon names it (for example `TCP/443`).
    pub protocol_name: String,
    /// Remote autonomous-system name, or empty when unresolved.
    pub asn_name: String,
    /// Remote autonomous-system country name, or empty when unresolved.
    pub asn_country: String,
    /// Remote (internet-side) address of the flow.
    pub remote_ip: String,
    /// Whether this flow is isolated inside an ACM virtual lane.
    pub virtual_lane: bool,
}

/// One autonomous system of the circuit, ranked by the daemon.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ActivityAsnRow {
    /// Autonomous-system name, or `Unknown ASN` when unresolved.
    pub asn_name: String,
    /// Autonomous-system country name, or empty when unresolved.
    pub asn_country: String,
    /// Current download rate, in bits per second.
    pub down_bps: u64,
    /// Current upload rate, in bits per second.
    pub up_bps: u64,
    /// Subscriber-side RTT leg, in nanoseconds. `null` = no sample on that leg.
    pub subscriber_rtt_nanos: Option<u64>,
    /// Internet-side RTT leg, in nanoseconds. `null` = no sample on that leg.
    pub internet_rtt_nanos: Option<u64>,
    /// The estimated full round trip, in nanoseconds: the sum of the two legs,
    /// published only when both exist. `null` otherwise.
    pub full_rtt_nanos: Option<u64>,
    /// Download QoO score, in 0–100 points.
    pub qoo_down: Option<f32>,
    /// Upload QoO score, in 0–100 points.
    pub qoo_up: Option<f32>,
    /// Download TCP retransmit rate, in percent (0–100), or `null` when the
    /// direction had no packet denominator.
    pub retransmit_down_percent: Option<f32>,
    /// Upload TCP retransmit rate, in percent (0–100), or `null` as above.
    pub retransmit_up_percent: Option<f32>,
    /// Live flows folded into this ASN (flow count).
    pub flow_count: usize,
}

/// The normalized query echoed in the response body.
///
/// The fields a view does not take are `null`: `top_asns` is not paged and not
/// sorted by the caller.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CircuitActivityQueryEcho {
    /// The view that was served.
    pub view: ActivityView,
    /// Whether sub-megabit flows were hidden.
    pub hide_small: bool,
    /// The flow-table order that was applied; `null` for the ASN view.
    pub sort: Option<FlowSort>,
    /// Whether the flow table ran from largest to smallest; `null` for the ASN
    /// view.
    pub descending: Option<bool>,
    /// Zero-based page index that was served; `null` for the ASN view.
    pub page: Option<usize>,
    /// Rows per page that was applied; `null` for the ASN view.
    pub page_size: Option<usize>,
}

/// One circuit's activity document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CircuitActivity {
    /// `ok` or `unavailable`, following the mount's status convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable order.
    pub unavailable_reasons: Vec<String>,
    /// The circuit this document describes.
    pub circuit_id: String,
    /// The view that was served.
    pub view: ActivityView,
    /// The normalized query these rows were produced from.
    pub query: CircuitActivityQueryEcho,
    /// The number of rows this document publishes, counted before paging: the
    /// flow view's matching flows, or the ASN view's published ASN rows. `null` =
    /// the source is unavailable.
    pub total_rows: Option<usize>,
    /// The ASN view's ASN count before the ten-row cap (ASN view only); it is the
    /// only place the pre-cap total is published.
    pub total_asns: Option<usize>,
    /// The flow view's page of rows, or `null` when this is the ASN view or the
    /// source is unavailable. A page past the end is an empty list.
    pub rows: Option<Vec<ActivityFlowRow>>,
    /// The ASN view's top ten rows, or `null` when this is the flow view or the
    /// source is unavailable.
    pub asns: Option<Vec<ActivityAsnRow>>,
}

/// The raw `GET /circuit/{circuit_id}/activity` query.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
pub struct CircuitActivityQuery {
    /// View to serve: `flows` (default) or `top_asns`.
    pub view: Option<String>,
    /// Hide flows below the daemon's small-flow threshold. Defaults to false.
    pub hide_small: Option<bool>,
    /// Flow-table order: `rate` (default), `protocol`, `bytes`, `packets`,
    /// `retransmits`, `rtt`, `qoo`, `asn`, `country` or `ip`. Flow view only.
    pub sort: Option<String>,
    /// Whether the flow table runs from largest to smallest. Defaults to true.
    /// Flow view only.
    pub descending: Option<bool>,
    /// Zero-based page index. Defaults to 0. Flow view only.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100. Flow view only.
    pub page_size: Option<usize>,
}

/// A validated activity read handed to the daemon's reader.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivityRequest {
    /// The view to serve.
    pub view: ActivityView,
    /// Whether sub-megabit flows are hidden.
    pub hide_small: bool,
    /// The flow-table order (ignored by the ASN view).
    pub sort: FlowSort,
    /// Whether the flow table runs from largest to smallest.
    pub descending: bool,
    /// Zero-based page index (ignored by the ASN view).
    pub page: usize,
    /// Rows per page (ignored by the ASN view).
    pub page_size: usize,
}

impl From<&ActivityRequest> for CircuitActivityQueryEcho {
    fn from(request: &ActivityRequest) -> Self {
        let flows = request.view == ActivityView::Flows;
        Self {
            view: request.view,
            hide_small: request.hide_small,
            sort: flows.then_some(request.sort),
            descending: flows.then_some(request.descending),
            page: flows.then_some(request.page),
            page_size: flows.then_some(request.page_size),
        }
    }
}

impl CircuitActivity {
    /// An activity document this mount cannot produce, naming why.
    pub fn unavailable(circuit_id: &str, request: &ActivityRequest, reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            circuit_id: circuit_id.to_string(),
            view: request.view,
            query: CircuitActivityQueryEcho::from(request),
            total_rows: None,
            total_asns: None,
            rows: None,
            asns: None,
        }
    }
}

/// Validates the query into the read handed to the daemon.
///
/// The ASN view takes `hide_small` and nothing else: a flow-only option is a
/// named refusal rather than a silently ignored parameter.
fn activity_request(query: CircuitActivityQuery) -> Result<ActivityRequest, String> {
    let view = match query.view.as_deref() {
        Some(raw) => ActivityView::parse(raw)?,
        None => ActivityView::Flows,
    };
    let hide_small = query.hide_small.unwrap_or(false);

    if view == ActivityView::TopAsns {
        if query.sort.is_some()
            || query.descending.is_some()
            || query.page.is_some()
            || query.page_size.is_some()
        {
            return Err(
                "view=top_asns takes hide_small only; sort, descending, page and page_size are \
                 flow-view options"
                    .to_string(),
            );
        }
        return Ok(ActivityRequest {
            view,
            hide_small,
            sort: FlowSort::Rate,
            descending: true,
            page: 0,
            page_size: DEFAULT_PAGE_SIZE,
        });
    }

    let sort = match query.sort.as_deref() {
        Some(raw) => FlowSort::parse(raw)?,
        None => FlowSort::Rate,
    };
    Ok(ActivityRequest {
        view,
        hide_small,
        sort,
        descending: query.descending.unwrap_or(true),
        page: query.page.unwrap_or(0),
        page_size: normalized_page_size(query.page_size),
    })
}

#[utoipa::path(
    get,
    path = "/circuit/{circuit_id}/activity",
    summary = "Live traffic for one circuit: its flows or its top ASNs",
    description = "Return one circuit's live traffic in one of two views. `view=flows` (the default) is the server-paged, server-sorted live flow table: each row carries both directions' rates in bits per second, byte and packet counters, TCP retransmit percentages (null when a direction had no packet denominator), RTT in nanoseconds (null without a sample), QoO in 0-100 score points, the protocol label, the remote address and ASN, and whether the flow is isolated in an ACM virtual lane. `view=top_asns` returns the circuit's top ten autonomous systems with the subscriber-side, internet-side and estimated full RTT legs (the full leg only when both legs exist), plus the ASN count before the cap; it takes `hide_small` only. Flow rows are filtered by `hide_small`, ordered by `sort` and `descending`, then paged with a zero-based `page` and `page_size` clamped to 1..=250 (default 100); `total_rows` counts the matches before paging and a page past the end is an empty list. A known circuit with no live flows answers an empty page; an unknown circuit answers 404.",
    responses(
        (status = 200, description = "The requested view, with `state` set to ok or unavailable.", body = CircuitActivity),
        (status = 400, description = "Return 400 Bad Request when `view` or `sort` is not one of the documented values, a flow-only option is sent with `view=top_asns`, or a parameter is not a number or boolean.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 404, description = "Return 404 Not Found if the circuit id is not a known circuit.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon reader fails.", body = String),
    ),
    tag = "Flow Analysis",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("circuit_id" = String, Path, description = "The circuit id to report.", example = "circuit123"),
        ("view" = Option<String>, Query, description = "View to serve: flows (default) or top_asns.", example = "flows"),
        ("hide_small" = Option<bool>, Query, description = "Hide flows below the daemon's small-flow threshold. Defaults to false.", example = false),
        ("sort" = Option<String>, Query, description = "Flow-table order: rate (default), protocol, bytes, packets, retransmits, rtt, qoo, asn, country or ip. Flow view only.", example = "rate"),
        ("descending" = Option<bool>, Query, description = "Whether the flow table runs from largest to smallest. Defaults to true. Flow view only.", example = true),
        ("page" = Option<usize>, Query, description = "Zero-based page index. Defaults to 0. Flow view only.", example = 0),
        ("page_size" = Option<usize>, Query, description = "Rows per page, clamped to 1..=250. Defaults to 100. Flow view only.", example = 100),
    ),
)]
pub async fn circuit_activity(
    Path(circuit_id): Path<String>,
    State(state): State<Arc<ApiState>>,
    Query(params): Query<CircuitActivityQuery>,
) -> Result<Json<CircuitActivity>, (StatusCode, String)> {
    let request = activity_request(params).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let Some(read) = state.coverage().circuit_activity else {
        return Ok(Json(CircuitActivity::unavailable(
            &circuit_id,
            &request,
            REASON_READER_UNAVAILABLE,
        )));
    };
    let lookup_id = circuit_id.clone();
    let answer =
        read_on_blocking_pool(move || read(&lookup_id, request), "Circuit activity").await?;
    match answer {
        Some(document) => Ok(Json(document)),
        None => Err((
            StatusCode::NOT_FOUND,
            format!("No circuit data found for '{circuit_id}'"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{ActivityView, CircuitActivityQuery, FlowSort, activity_request};
    use crate::api::coverage::MAX_PAGE_SIZE;

    #[test]
    fn the_flow_view_defaults_and_clamps() {
        let request =
            activity_request(CircuitActivityQuery::default()).expect("defaults are valid");
        assert_eq!(request.view, ActivityView::Flows);
        assert!(!request.hide_small);
        assert_eq!(request.sort, FlowSort::Rate);
        assert!(request.descending);
        assert_eq!(request.page, 0);
        assert_eq!(request.page_size, 100);

        let request = activity_request(CircuitActivityQuery {
            view: Some("flows".to_string()),
            hide_small: Some(true),
            sort: Some("retransmits".to_string()),
            descending: Some(false),
            page: Some(3),
            page_size: Some(999),
        })
        .expect("the query is valid");
        assert_eq!(request.sort, FlowSort::Retransmits);
        assert!(!request.descending);
        assert_eq!(request.page, 3);
        assert_eq!(request.page_size, MAX_PAGE_SIZE);
        assert!(request.hide_small);
    }

    #[test]
    fn the_asn_view_takes_hide_small_only() {
        let request = activity_request(CircuitActivityQuery {
            view: Some("top_asns".to_string()),
            hide_small: Some(true),
            ..CircuitActivityQuery::default()
        })
        .expect("the ASN view takes hide_small");
        assert_eq!(request.view, ActivityView::TopAsns);
        assert!(request.hide_small);

        for (query, needle) in [
            (
                CircuitActivityQuery {
                    view: Some("top_asns".to_string()),
                    sort: Some("rate".to_string()),
                    ..CircuitActivityQuery::default()
                },
                "sort",
            ),
            (
                CircuitActivityQuery {
                    view: Some("top_asns".to_string()),
                    page: Some(1),
                    ..CircuitActivityQuery::default()
                },
                "page",
            ),
            (
                CircuitActivityQuery {
                    view: Some("top_asns".to_string()),
                    descending: Some(false),
                    ..CircuitActivityQuery::default()
                },
                "descending",
            ),
        ] {
            let refusal = activity_request(query).expect_err("a flow-only option is refused");
            assert!(refusal.contains("hide_small only"), "{refusal}");
            assert!(refusal.contains(needle), "{refusal}");
        }
    }

    #[test]
    fn an_unknown_view_or_sort_names_the_accepted_values() {
        let refusal = activity_request(CircuitActivityQuery {
            view: Some("sankey".to_string()),
            ..CircuitActivityQuery::default()
        })
        .expect_err("sankey is not a view");
        assert!(refusal.contains("flows or top_asns"), "{refusal}");

        let refusal = activity_request(CircuitActivityQuery {
            sort: Some("median".to_string()),
            ..CircuitActivityQuery::default()
        })
        .expect_err("median is not a sort");
        assert!(
            refusal.contains(
                "rate, protocol, bytes, packets, retransmits, rtt, qoo, asn, country or ip"
            ),
            "{refusal}"
        );
    }

    #[test]
    fn the_sort_spelling_is_the_producers_own() {
        assert_eq!(FlowSort::Rate.as_str(), "rate");
        assert_eq!(FlowSort::Country.as_str(), "country");
        assert_eq!(FlowSort::Ip.as_str(), "ip");
    }
}
