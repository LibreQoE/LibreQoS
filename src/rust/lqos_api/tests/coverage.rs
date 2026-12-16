//! Contract tests for the executive trio: `GET /executive/summary`,
//! `GET /executive/heatmap` and `GET /executive/leaderboard`.
//!
//! The daemon produces these documents; these tests hand the mount a reader of
//! their own through [`CoverageReaders`] and drive the routes through
//! `api_routes` — the table the daemon mounts — so the wire contract (query
//! allowlists, normalization, the echoed query, the empty-versus-unavailable
//! rule, and the paging parameters) is asserted against the real handlers. The
//! daemon's conversion of its own producers into these documents is unit-tested
//! beside that adapter (`lqosd`'s `local_api/coverage.rs`).

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lqos_api::api::{
    BoardRow, CoverageReaders, DashboardHeader, ExecutiveHeatmapPage, ExecutiveHeatmapPageQuery,
    ExecutiveHeatmapRequest, ExecutiveLeaderboardKind, ExecutiveLeaderboardPage,
    ExecutiveLeaderboardPageQuery, ExecutiveLeaderboardRequest, ExecutiveMetric, ExecutiveSummary,
    HeatBlocks, HeatRow, HeatScalarBlocks, TreeLocator,
};
use lqos_api::transit_types::QooBlocksTransit;
use serde_json::{Value, json};
use tower::ServiceExt;

/// The mount's routes with the given coverage readers.
fn router_with(coverage: CoverageReaders) -> axum::Router {
    lqos_api::api_routes(common::api_state_with_coverage(coverage))
}

/// One GET, returning the status and the raw body.
async fn get_text(router: axum::Router, uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("build request");
    let response = router.oneshot(request).await.expect("send request");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes()
        .to_vec();
    (status, String::from_utf8_lossy(&body).to_string())
}

/// One GET, returning the status and the parsed body.
async fn get_json(router: axum::Router, uri: &str) -> (StatusCode, Value) {
    let (status, text) = get_text(router, uri).await;
    let json = serde_json::from_str(&text).unwrap_or_else(|err| {
        panic!("{uri} answered {status} with a non-JSON body ({err}): {text}")
    });
    (status, json)
}

/// Every route answers on the table the daemon serves: not a 404, and a 200.
///
/// The 404 assertion is what catches a route registered in the document but never
/// added to `route_table`; the 200 assertion catches a handler that only fails.
async fn assert_routes_mounted(router: axum::Router, uris: &[&str]) {
    for uri in uris {
        let (status, body) = get_json(router.clone(), uri).await;
        assert_ne!(
            status,
            StatusCode::NOT_FOUND,
            "{uri} is not mounted on api_routes: {body}"
        );
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
}

/// Fifteen one-minute slots holding `value`.
fn slots(value: Option<f32>) -> Vec<Option<f32>> {
    vec![value; 15]
}

/// The header of a node shaping three sites, twelve circuits and forty devices.
fn dashboard_header() -> DashboardHeader {
    DashboardHeader {
        circuit_count: 12,
        device_count: 40,
        site_count: 3,
        mapped_ip_count: 44,
        unmapped_ip_count: 6,
        htb_queue_count: 40,
        cake_queue_count: 0,
        fq_codel_queue_count: 40,
        queue_stats_stale: true,
    }
}

/// A summary document in the producer's shape: three sites, fifteen slots, 25%
/// global utilization, a global QoO of 87 in the newest slot, stale queue
/// counts, and ranked lists that are present but empty (measured empty).
fn summary_fixture() -> ExecutiveSummary {
    ExecutiveSummary {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        generated_at_unix_ms: Some(1_700_000_000_000),
        header: Some(dashboard_header()),
        global: Some(HeatBlocks {
            unit: "utilization_percent".to_string(),
            download: {
                let mut values = slots(Some(25.0));
                values[14] = Some(25.0);
                values
            },
            upload: slots(Some(25.0)),
            rtt: slots(Some(12.0)),
            rtt_p50_down: slots(Some(12.0)),
            rtt_p50_up: slots(Some(12.0)),
            rtt_p90_down: slots(Some(18.0)),
            rtt_p90_up: slots(Some(18.0)),
            retransmit: slots(Some(2.0)),
            retransmit_down: slots(Some(2.0)),
            retransmit_up: slots(Some(2.0)),
        }),
        global_qoo: Some(QooBlocksTransit {
            download_total: {
                let mut values = slots(None);
                values[14] = Some(87.0);
                values
            },
            upload_total: slots(None),
        }),
        top_asns: Some(Vec::new()),
        oversubscribed_sites: Some(Vec::new()),
    }
}

/// A heatmap page echoing the request the route normalized, with one row whose
/// value and unit follow the requested metric and kind.
fn heatmap_fixture(request: ExecutiveHeatmapRequest) -> ExecutiveHeatmapPage {
    let unit = request.metric.unit_for(request.kind).to_string();
    let value = match request.metric {
        ExecutiveMetric::Download | ExecutiveMetric::Upload => 25.0,
        ExecutiveMetric::Rtt => 12.0,
        ExecutiveMetric::Retransmit => 2.0,
    };
    let row = HeatRow {
        row_key: "site:tower-1".to_string(),
        label: "Tower One".to_string(),
        entity_kind: request.kind,
        circuit_id: None,
        asn: None,
        tree: Some(TreeLocator {
            node_id: Some("site-1".to_string()),
            node_path: Some(vec!["Root".to_string(), "Tower One".to_string()]),
            parent_index: Some(0),
        }),
        unit,
        scalar: Some(HeatScalarBlocks {
            values: slots(Some(value)),
        }),
        split: None,
        rtt: None,
    };
    ExecutiveHeatmapPage {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        generated_at_unix_ms: Some(1_700_000_000_000),
        query: ExecutiveHeatmapPageQuery {
            metric: request.metric,
            kind: request.kind,
            page: request.page,
            page_size: request.page_size,
            search: request.search.clone(),
            sort: request.sort,
            descending: request.descending,
        },
        total_rows: Some(17),
        rows: Some(vec![row]),
    }
}

/// One leaderboard row for the requested view, carrying only the fields that
/// view publishes. The rest stay `null`, never zero.
fn leaderboard_row(kind: ExecutiveLeaderboardKind) -> BoardRow {
    let mut row = BoardRow {
        row_key: "site:tower-1".to_string(),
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
    match kind {
        ExecutiveLeaderboardKind::WorstSitesByRtt => {
            row.site_name = Some("Tower One".to_string());
            row.median_rtt_ms = Some(12.0);
        }
        ExecutiveLeaderboardKind::OversubscribedSites => {
            row.site_name = Some("Tower One".to_string());
            row.cap_down = Some(100.0);
            row.cap_up = Some(100.0);
            row.sub_down = Some(200.0);
            row.sub_up = Some(150.0);
            row.ratio_down = Some(2.0);
            row.ratio_up = Some(1.5);
            row.ratio_max = Some(2.0);
        }
        ExecutiveLeaderboardKind::SitesDueUpgrade => {
            row.site_name = Some("Tower One".to_string());
            row.avg_down_util = Some(85.0);
            row.avg_up_util = Some(80.0);
        }
        ExecutiveLeaderboardKind::CircuitsDueUpgrade => {
            row.circuit_id = Some("circuit-1".to_string());
            row.circuit_name = Some("Circuit One".to_string());
            row.avg_down_util = Some(92.0);
            row.avg_up_util = Some(81.0);
        }
        ExecutiveLeaderboardKind::TopAsnsByTraffic => {
            row.asn = Some(64_500);
            row.asn_name = Some("Example Transit".to_string());
            row.total_bytes_15m = Some(60_000_000);
            row.median_rtt_ms = Some(12.0);
            row.median_retransmit_pct = Some(2.0);
        }
    }
    row
}

fn leaderboard_fixture(request: ExecutiveLeaderboardRequest) -> ExecutiveLeaderboardPage {
    ExecutiveLeaderboardPage {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        generated_at_unix_ms: Some(1_700_000_000_000),
        query: ExecutiveLeaderboardPageQuery {
            kind: request.kind,
            page: request.page,
            page_size: request.page_size,
            search: request.search.clone(),
        },
        total_rows: Some(5),
        rows: Some(vec![leaderboard_row(request.kind)]),
    }
}

/// Every reader wired to the fixtures above.
fn coverage() -> CoverageReaders {
    CoverageReaders {
        parent_node_id: None,
        executive_summary: Some(summary_fixture),
        executive_heatmap: Some(heatmap_fixture),
        executive_leaderboard: Some(leaderboard_fixture),
        // This step's documents are declared by `coverage_with_network`, so the
        // executive fixtures stay exactly the executive surface.
        network_topology: None,
        circuit_ancestors: None,
        tree_circuits: None,
        circuits_live: None,
        circuit_activity: None,
        virtual_lanes: None,
        impact: None,
    }
}

/// The three routes are mounted on the table the daemon serves.
#[tokio::test]
async fn the_executive_routes_are_mounted() {
    assert_routes_mounted(
        router_with(coverage()),
        &[
            "/executive/summary",
            "/executive/heatmap?metric=download&kind=site",
            "/executive/leaderboard?kind=oversubscribed_sites",
        ],
    )
    .await;
}

#[tokio::test]
async fn the_summary_route_serves_the_daemons_document() {
    let (status, body) = get_json(router_with(coverage()), "/executive/summary").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["unavailable_reasons"], json!([]));
    assert_eq!(body["generated_at_unix_ms"], 1_700_000_000_000_u64);
    assert_eq!(body["header"]["site_count"], 3);
    assert_eq!(body["header"]["circuit_count"], 12);
    assert_eq!(body["header"]["queue_stats_stale"], true);
    assert!(
        body["header"].get("insight_connected").is_none(),
        "the connection flag is not published by this mount"
    );
    assert_eq!(body["global"]["unit"], "utilization_percent");
    assert_eq!(
        body["global"]["download"].as_array().map(Vec::len),
        Some(15),
        "the global heatmap is fifteen one-minute slots"
    );
    assert_eq!(body["global"]["download"][14], 25.0);
    assert_eq!(body["global"]["rtt"][14], 12.0);
    assert_eq!(body["global"]["retransmit"][14], 2.0);
    assert_eq!(body["global_qoo"]["download_total"][14], 87.0);
    assert!(body["global_qoo"]["download_total"][0].is_null());
    assert_eq!(body["top_asns"], json!([]));
    assert_eq!(body["oversubscribed_sites"], json!([]));
}

/// A host that mounts the API without the daemon's readers answers one honest
/// unavailable document: nulls and a reason, never zeros.
#[tokio::test]
async fn an_unwired_summary_reader_answers_unavailable_never_zeros() {
    let (status, body) = get_json(
        router_with(CoverageReaders::default()),
        "/executive/summary",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "unavailable");
    assert_eq!(body["unavailable_reasons"], json!(["reader_unavailable"]));
    for section in [
        "generated_at_unix_ms",
        "header",
        "global",
        "global_qoo",
        "top_asns",
        "oversubscribed_sites",
    ] {
        assert!(body[section].is_null(), "{section} must be null: {body}");
    }
}

/// The request is normalized before the reader sees it: the page is zero-based
/// by default, the page size clamps to 250, the search text is trimmed, and the
/// order defaults to descending. The body echoes exactly that.
#[tokio::test]
async fn the_heatmap_route_echoes_the_normalized_query() {
    let (status, body) = get_json(
        router_with(coverage()),
        "/executive/heatmap?metric=download&kind=circuit&page=3&page_size=900&search=%20tower%20",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"]["metric"], "download");
    assert_eq!(body["query"]["kind"], "circuit");
    assert_eq!(body["query"]["page"], 3);
    assert_eq!(body["query"]["page_size"], 250);
    assert_eq!(body["query"]["search"], "tower");
    assert_eq!(body["query"]["sort"], "latest_value");
    assert_eq!(body["query"]["descending"], true);
    assert_eq!(body["total_rows"], 17);
    assert_eq!(body["rows"][0]["row_key"], "site:tower-1");
    assert_eq!(body["rows"][0]["tree"]["node_id"], "site-1");
    assert_eq!(body["rows"][0]["tree"]["parent_index"], 0);

    let (status, body) = get_json(
        router_with(coverage()),
        "/executive/heatmap?metric=download&kind=circuit&page_size=0&sort=label&descending=false",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["query"]["page_size"], 1,
        "a page size below one clamps up to one"
    );
    assert_eq!(body["query"]["page"], 0);
    assert_eq!(body["query"]["sort"], "label");
    assert_eq!(body["query"]["descending"], false);
}

/// A page past the end is the daemon's answer, not the route's error: a huge
/// offset is passed through untouched and the document echoes it.
#[tokio::test]
async fn a_page_past_the_end_is_served_not_rejected() {
    let (status, body) = get_json(
        router_with(coverage()),
        "/executive/heatmap?metric=rtt&kind=asn&page=4294967295",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"]["page"], 4_294_967_295_u64);
    assert_eq!(body["query"]["metric"], "rtt");
    assert_eq!(body["query"]["kind"], "asn");
}

/// The unit follows the requested metric and kind, and the ASN kind publishes
/// Mbps while the site kind publishes a utilization percentage.
#[tokio::test]
async fn the_heatmap_unit_follows_the_metric_and_kind() {
    let (_, body) = get_json(
        router_with(coverage()),
        "/executive/heatmap?metric=download&kind=site",
    )
    .await;
    assert_eq!(body["rows"][0]["unit"], "utilization_percent");
    assert_eq!(body["rows"][0]["scalar"]["values"][0], 25.0);

    let (_, body) = get_json(
        router_with(coverage()),
        "/executive/heatmap?metric=download&kind=asn",
    )
    .await;
    assert_eq!(body["rows"][0]["unit"], "mbps");

    let (_, body) = get_json(
        router_with(coverage()),
        "/executive/heatmap?metric=rtt&kind=site",
    )
    .await;
    assert_eq!(body["rows"][0]["unit"], "ms");

    let (_, body) = get_json(
        router_with(coverage()),
        "/executive/heatmap?metric=retransmit&kind=circuit",
    )
    .await;
    assert_eq!(body["rows"][0]["unit"], "percent");
}

/// A malformed or unknown parameter is a 400 that names the accepted values —
/// never a silently different report.
#[tokio::test]
async fn a_bad_heatmap_query_is_a_named_400() {
    let cases = [
        (
            "/executive/heatmap?kind=site",
            "metric is required and must be one of download, upload, rtt or retransmit",
        ),
        (
            "/executive/heatmap?metric=rtt",
            "kind is required and must be one of site, circuit or asn",
        ),
        (
            "/executive/heatmap?metric=median&kind=site",
            "metric must be one of download, upload, rtt or retransmit",
        ),
        (
            "/executive/heatmap?metric=rtt&kind=tower",
            "kind must be one of site, circuit or asn",
        ),
        (
            "/executive/heatmap?metric=rtt&kind=site&sort=median",
            "sort must be one of latest_value, label or sample_count",
        ),
        (
            "/executive/heatmap?metric=rtt&kind=site&page_size=many",
            "Failed to deserialize query string",
        ),
    ];
    for (uri, expected) in cases {
        let (status, text) = get_text(router_with(coverage()), uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {text}");
        assert!(
            text.contains(expected),
            "{uri} must name the accepted values, got {text}"
        );
    }
}

/// Each of the five views publishes the fields it carries and leaves the rest
/// null, never zero.
#[tokio::test]
async fn the_leaderboard_route_serves_every_view() {
    for (kind, field, value) in [
        ("worst_sites_by_rtt", "median_rtt_ms", json!(12.0)),
        ("oversubscribed_sites", "ratio_max", json!(2.0)),
        ("sites_due_upgrade", "avg_down_util", json!(85.0)),
        ("circuits_due_upgrade", "circuit_id", json!("circuit-1")),
        ("top_asns_by_traffic", "total_bytes_15m", json!(60_000_000)),
    ] {
        let uri = format!("/executive/leaderboard?kind={kind}");
        let (status, body) = get_json(router_with(coverage()), &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body["query"]["kind"], kind);
        assert_eq!(body["rows"][0]["kind"], kind);
        assert_eq!(body["rows"][0][field], value, "{uri}");
        assert!(body["rows"][0]["row_key"].is_string());
    }

    let (_, body) = get_json(
        router_with(coverage()),
        "/executive/leaderboard?kind=top_asns_by_traffic",
    )
    .await;
    assert_eq!(body["rows"][0]["asn"], 64_500);
    assert!(
        body["rows"][0]["site_name"].is_null(),
        "an ASN row has no site"
    );
    assert!(
        body["rows"][0]["cap_down"].is_null(),
        "an ASN row has no cap; null is not zero"
    );

    let (status, body) = get_json(
        router_with(CoverageReaders::default()),
        "/executive/leaderboard?kind=oversubscribed_sites",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "unavailable");
    assert!(body["rows"].is_null());
    assert!(body["total_rows"].is_null());
    assert_eq!(
        body["query"]["kind"], "oversubscribed_sites",
        "the query is still echoed when the source is absent"
    );
}

#[tokio::test]
async fn a_bad_leaderboard_query_is_a_named_400() {
    let (status, text) = get_text(
        router_with(coverage()),
        "/executive/leaderboard?kind=slowest",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(
        text.contains("worst_sites_by_rtt, oversubscribed_sites, sites_due_upgrade"),
        "the refusal names the accepted views: {text}"
    );

    let (status, text) = get_text(router_with(coverage()), "/executive/leaderboard").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.starts_with("kind is required"), "{text}");
}

// ---------------------------------------------------------------------------
// Topology, ancestors, tree-attached circuits and the live batch.
// ---------------------------------------------------------------------------

use lqos_api::api::{
    AttachedPage, AttachedRow, CircuitAncestors, LiveBatch, LiveCircuitRow, LiveRow, SiteHop,
    TopologyNode, TopologyPage, TopologyPageQuery, TopologyRequest, TreeCircuitsPageQuery,
    TreeCircuitsRequest,
};
use lqos_api::transit_types::{
    DownUpF32Transit, DownUpOptionalU64Transit, DownUpTransit, QooLatestTransit,
};

/// One topology node with the two parents the document must keep distinct.
fn topology_node(
    node_id: &str,
    node_name: &str,
    current_parent: &str,
    effective_parent: &str,
) -> TopologyNode {
    TopologyNode {
        node_id: node_id.to_string(),
        node_name: node_name.to_string(),
        current_parent_node_id: Some(current_parent.to_string()),
        current_parent_node_name: Some(format!("{current_parent}-name")),
        current_attachment_id: Some(format!("{node_id}-current-attachment")),
        current_attachment_name: Some("Current Attachment".to_string()),
        effective_parent_node_id: Some(effective_parent.to_string()),
        effective_parent_node_name: Some(format!("{effective_parent}-name")),
        preferred_attachment_id: Some(format!("{node_id}-preferred-attachment")),
        preferred_attachment_name: Some("Preferred Attachment".to_string()),
        effective_attachment_id: Some(format!("{node_id}-effective-attachment")),
        effective_attachment_name: Some("Effective Attachment".to_string()),
        has_override: true,
        override_parent_node_id: Some("site-moved".to_string()),
        override_parent_node_name: Some("Moved Site".to_string()),
        override_mode: Some("preferred_order".to_string()),
        override_attachment_preference_ids: vec!["att-2".to_string(), "att-1".to_string()],
        override_attachment_preference_names: vec![
            "Attachment Two".to_string(),
            "Attachment One".to_string(),
        ],
        override_live: true,
        warnings: vec!["a saved preference is gone".to_string()],
    }
}

/// The topology document the daemon produces for a page: ordered by node id, the
/// page already sliced, `writable` false because the mount is read-only.
fn topology_fixture(request: TopologyRequest) -> Result<TopologyPage, String> {
    let mut nodes = vec![
        topology_node("site-b", "Site B", "site-c", "site-root"),
        topology_node("site-a", "Site A", "site-root", "site-b"),
        topology_node("site-c", "Site C", "site-root", "site-root"),
    ];
    nodes.sort_by(|left, right| left.node_id.cmp(&right.node_id));
    let total_rows = nodes.len();
    let start = request.page.saturating_mul(request.page_size);
    let nodes = if start >= total_rows {
        Vec::new()
    } else {
        nodes
            .into_iter()
            .skip(start)
            .take(request.page_size)
            .collect()
    };
    Ok(TopologyPage {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        source: Some("libreqos".to_string()),
        schema_version: Some(3),
        warnings: vec!["a saved override names a missing node".to_string()],
        writable: false,
        query: TopologyPageQuery {
            page: request.page,
            page_size: request.page_size,
        },
        total_rows: Some(total_rows),
        nodes: Some(nodes),
    })
}

fn unreadable_topology(_request: TopologyRequest) -> Result<TopologyPage, String> {
    Err("topology_state_unreadable".to_string())
}

/// The ancestor chain of a circuit whose parent sits at tree index 2, above a
/// site at 1 and the synthetic root at 0.
fn ancestors_fixture(circuit_id: &str) -> Option<CircuitAncestors> {
    if circuit_id != "circuit-1" {
        return None;
    }
    Some(CircuitAncestors {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        circuit_id: "circuit-1".to_string(),
        parent_node_id: Some("site-child".to_string()),
        effective_rate_mbps: Some(DownUpF32Transit {
            down: 12.5,
            up: 2.5,
        }),
        sites: Some(vec![
            SiteHop {
                node_id: Some("site-child".to_string()),
                name: "Child Site".to_string(),
                tree_index: 2,
                hash: lqos_utils::hash_to_i64("site-child"),
                lts_site_hash: Some(lqos_utils::hash_to_i64("Child Site")),
                synthetic: false,
            },
            SiteHop {
                node_id: Some("site-middle".to_string()),
                name: "Middle Site".to_string(),
                tree_index: 1,
                hash: lqos_utils::hash_to_i64("site-middle"),
                lts_site_hash: Some(lqos_utils::hash_to_i64("Middle Site")),
                synthetic: false,
            },
            SiteHop {
                node_id: None,
                name: "Root".to_string(),
                tree_index: 0,
                hash: lqos_utils::hash_to_i64("Root"),
                lts_site_hash: None,
                synthetic: true,
            },
        ]),
    })
}

fn unresolved_ancestors(circuit_id: &str) -> Option<CircuitAncestors> {
    Some(CircuitAncestors::unavailable(
        circuit_id,
        "effective_parent_unresolved",
    ))
}

fn live_row(bytes_per_second: u64, last_seen_age_nanos: Option<u64>) -> LiveRow {
    LiveRow::new(
        // 125 bytes per second stays 125: this is a delivered rate in bytes.
        DownUpTransit {
            down: bytes_per_second,
            up: 62,
        },
        DownUpOptionalU64Transit {
            down: Some(2_000_000),
            up: None,
        },
        QooLatestTransit {
            down: Some(87.0),
            up: None,
        },
        DownUpTransit { down: 40, up: 20 },
        DownUpTransit { down: 2, up: 1 },
        last_seen_age_nanos,
    )
}

fn attached_row(circuit_id: &str, live: Option<LiveRow>) -> AttachedRow {
    AttachedRow {
        circuit_id: circuit_id.to_string(),
        circuit_name: format!("Circuit {circuit_id}"),
        parent_node: "Tower One".to_string(),
        plan_mbps: DownUpF32Transit {
            down: 100.5,
            up: 20.25,
        },
        device_names: vec!["Device One".to_string(), "Device Two".to_string()],
        device_names_truncated: false,
        ip_addrs: vec!["100.64.0.1/32".to_string()],
        ip_addrs_truncated: false,
        ethernet_cap_badge: None,
        live,
    }
}

/// The tree page the daemon produces: one circuit with a live row, one without.
fn tree_fixture(request: TreeCircuitsRequest) -> Option<AttachedPage> {
    match request.node_id.as_str() {
        "site-1" => Some(AttachedPage {
            state: "ok".to_string(),
            unavailable_reasons: Vec::new(),
            query: TreeCircuitsPagesQueryEcho::echo(&request),
            total_rows: Some(2),
            rows: Some(vec![
                attached_row("circuit-1", Some(live_row(125, Some(2_000_000)))),
                attached_row("circuit-2", None),
            ]),
        }),
        "empty-node" => Some(AttachedPage {
            state: "ok".to_string(),
            unavailable_reasons: Vec::new(),
            query: TreeCircuitsPagesQueryEcho::echo(&request),
            total_rows: Some(0),
            rows: Some(Vec::new()),
        }),
        "not-ready" => Some(AttachedPage::unavailable(&request, "tree_not_ready")),
        _ => None,
    }
}

/// The echo the daemon builds from the request it was given.
struct TreeCircuitsPagesQueryEcho;

impl TreeCircuitsPagesQueryEcho {
    fn echo(request: &TreeCircuitsRequest) -> TreeCircuitsPageQuery {
        TreeCircuitsPageQuery {
            node_id: request.node_id.clone(),
            page: request.page,
            page_size: request.page_size,
            search: request.search.clone(),
            sort: request.sort,
            descending: request.descending,
        }
    }
}

/// A live batch that resolves ids starting with `c` and reports the rest missing.
fn live_fixture(ids: Vec<String>) -> LiveBatch {
    let mut rows = Vec::new();
    let mut missing_ids = Vec::new();
    for id in &ids {
        if id.starts_with('c') {
            let mut row = live_row(125, Some(2_000_000));
            row.source = Some("kernel".to_string());
            row.stale = Some(false);
            rows.push(LiveCircuitRow {
                circuit_id: id.clone(),
                live: row,
            });
        } else {
            missing_ids.push(id.clone());
        }
    }
    LiveBatch {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        missing_ids: Some(missing_ids),
        rows: Some(rows),
    }
}

fn pending_live_batch(_ids: Vec<String>) -> LiveBatch {
    LiveBatch {
        state: "unavailable".to_string(),
        unavailable_reasons: vec!["bridge_first_poll_pending".to_string()],
        missing_ids: None,
        rows: None,
    }
}

/// Every reader wired, including the four documents of this step.
fn coverage_with_network() -> CoverageReaders {
    CoverageReaders {
        network_topology: Some(topology_fixture),
        circuit_ancestors: Some(ancestors_fixture),
        tree_circuits: Some(tree_fixture),
        circuits_live: Some(live_fixture),
        ..coverage()
    }
}

#[tokio::test]
async fn the_network_coverage_routes_are_mounted() {
    assert_routes_mounted(
        router_with(coverage_with_network()),
        &[
            "/network/topology",
            "/circuit/circuit-1/ancestors",
            "/tree/circuits?node_id=site-1",
            "/circuits/live?ids=%5B%22circuit-1%22%5D",
        ],
    )
    .await;
}

#[tokio::test]
async fn the_topology_route_serves_the_daemons_read_model() {
    let (status, body) = get_json(router_with(coverage_with_network()), "/network/topology").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["source"], "libreqos");
    assert_eq!(body["schema_version"], 3);
    assert_eq!(body["writable"], false, "this mount is read-only");
    assert_eq!(body["query"]["page"], 0);
    assert_eq!(body["query"]["page_size"], 100);
    assert_eq!(body["total_rows"], 3);
    assert_eq!(
        body["warnings"],
        json!(["a saved override names a missing node"])
    );

    // Ordered by stable node id, and the two parents stay distinct.
    let nodes = body["nodes"].as_array().expect("nodes is an array");
    let ids: Vec<&str> = nodes
        .iter()
        .map(|node| node["node_id"].as_str().expect("node_id"))
        .collect();
    assert_eq!(ids, vec!["site-a", "site-b", "site-c"]);
    assert_eq!(nodes[0]["current_parent_node_id"], "site-root");
    assert_eq!(nodes[0]["effective_parent_node_id"], "site-b");
    assert_eq!(nodes[1]["current_parent_node_id"], "site-c");
    assert_eq!(nodes[1]["effective_parent_node_id"], "site-root");
    assert_eq!(nodes[0]["override_mode"], "preferred_order");
    assert_eq!(nodes[0]["override_live"], true);
    assert_eq!(
        nodes[0]["override_attachment_preference_ids"],
        json!(["att-2", "att-1"])
    );
    assert!(nodes[0]["current_attachment_id"].is_string());
    assert!(nodes[0]["effective_attachment_name"].is_string());
    assert!(
        nodes[0].get("can_move").is_none() && nodes[0].get("allowed_parents").is_none(),
        "edit affordances are not published: {nodes:?}"
    );
}

#[tokio::test]
async fn the_topology_route_clamps_the_page_and_echoes_it() {
    let (status, body) = get_json(
        router_with(coverage_with_network()),
        "/network/topology?page=1&page_size=900",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"]["page_size"], 250);
    assert_eq!(body["query"]["page"], 1);
    assert_eq!(body["total_rows"], 3);
    assert_eq!(
        body["nodes"].as_array().map(Vec::len),
        Some(0),
        "a page past the end is an empty list"
    );
}

/// A required topology file that cannot be read is a sanitized 500, not an empty
/// topology that looks clean.
#[tokio::test]
async fn an_unreadable_topology_file_is_a_500() {
    let coverage = CoverageReaders {
        network_topology: Some(unreadable_topology),
        ..coverage_with_network()
    };
    let (status, text) = get_text(router_with(coverage), "/network/topology").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
    assert!(text.contains("Topology unavailable"), "{text}");
    assert!(text.contains("topology_state_unreadable"), "{text}");
}

#[tokio::test]
async fn an_unwired_topology_reader_answers_unavailable() {
    let (status, body) =
        get_json(router_with(CoverageReaders::default()), "/network/topology").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "unavailable");
    assert_eq!(body["writable"], false);
    assert!(body["nodes"].is_null());
    assert!(body["total_rows"].is_null());
    assert!(body["source"].is_null());
}

#[tokio::test]
async fn the_ancestors_route_walks_parent_to_root() {
    let (status, body) = get_json(
        router_with(coverage_with_network()),
        "/circuit/circuit-1/ancestors",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["circuit_id"], "circuit-1");
    assert_eq!(body["parent_node_id"], "site-child");
    assert_eq!(body["effective_rate_mbps"]["down"], 12.5);
    assert_eq!(body["effective_rate_mbps"]["up"], 2.5);

    let sites = body["sites"].as_array().expect("sites is an array");
    let indexes: Vec<u64> = sites
        .iter()
        .map(|hop| hop["tree_index"].as_u64().expect("tree_index"))
        .collect();
    assert_eq!(
        indexes,
        vec![2, 1, 0],
        "the chain runs parent to root inclusive"
    );
    assert_eq!(sites[0]["hash"], lqos_utils::hash_to_i64("site-child"));
    assert_eq!(
        sites[0]["lts_site_hash"],
        lqos_utils::hash_to_i64("Child Site")
    );
    assert_eq!(sites[2]["synthetic"], true);
    assert!(
        sites[2]["lts_site_hash"].is_null(),
        "the synthetic root has no statistics join"
    );
}

#[tokio::test]
async fn an_unknown_circuit_is_a_404() {
    let (status, text) = get_text(
        router_with(coverage_with_network()),
        "/circuit/no-such-circuit/ancestors",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    assert!(text.contains("No circuit data found for 'no-such-circuit'"));
}

#[tokio::test]
async fn an_unresolvable_parent_is_unavailable_with_a_null_path() {
    let coverage = CoverageReaders {
        circuit_ancestors: Some(unresolved_ancestors),
        ..coverage_with_network()
    };
    let (status, body) = get_json(router_with(coverage), "/circuit/circuit-1/ancestors").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "unavailable");
    assert_eq!(
        body["unavailable_reasons"],
        json!(["effective_parent_unresolved"])
    );
    assert!(body["sites"].is_null(), "no partial chain, no fake root");
    assert!(body["effective_rate_mbps"].is_null());
}

#[tokio::test]
async fn the_tree_route_serves_attached_circuits_with_nullable_live() {
    let (status, body) = get_json(
        router_with(coverage_with_network()),
        "/tree/circuits?node_id=site-1",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["total_rows"], 2);
    assert_eq!(body["query"]["node_id"], "site-1");
    assert_eq!(body["query"]["sort"], "circuit_name");
    assert_eq!(body["query"]["descending"], true);

    let rows = body["rows"].as_array().expect("rows is an array");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["circuit_id"], "circuit-1");
    assert_eq!(rows[0]["plan_mbps"]["down"], 100.5);
    assert_eq!(rows[0]["device_names"], json!(["Device One", "Device Two"]));
    assert_eq!(rows[0]["device_names_truncated"], false);
    assert_eq!(
        rows[0]["live"]["bytes_per_second"]["down"], 125,
        "125 bytes per second stays 125; the rate is never multiplied by eight"
    );
    assert_eq!(
        rows[0]["live"]["rtt_current_p50_nanos"]["down"], 2_000_000,
        "nanoseconds stay nanoseconds"
    );
    assert!(rows[0]["live"]["rtt_current_p50_nanos"]["up"].is_null());
    assert_eq!(rows[0]["live"]["qoo"]["down"], 87.0);
    assert_eq!(rows[0]["live"]["last_seen_age_nanos"], 2_000_000);
    assert!(
        rows[0]["live"]["source"].is_null(),
        "the tree producer serves one dataplane and reports no staleness"
    );
    assert!(
        rows[1]["live"].is_null(),
        "a circuit with no live row is null, never a zeroed measurement"
    );

    let (status, body) = get_json(
        router_with(coverage_with_network()),
        "/tree/circuits?node_id=site-1&page_size=900&search=%20Tower%20",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"]["page_size"], 250);
    assert_eq!(
        body["query"]["search"], "tower",
        "the echoed search is the trimmed, lowercased value that was applied"
    );
}

#[tokio::test]
async fn a_known_node_with_no_circuits_is_an_empty_page() {
    let (status, body) = get_json(
        router_with(coverage_with_network()),
        "/tree/circuits?node_id=empty-node",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["total_rows"], 0);
    assert_eq!(body["rows"], json!([]));
}

#[tokio::test]
async fn an_unknown_tree_node_is_a_404_and_an_unloaded_tree_is_unavailable() {
    let (status, text) = get_text(
        router_with(coverage_with_network()),
        "/tree/circuits?node_id=no-such-node",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    assert!(text.contains("Unknown tree node id 'no-such-node'"));

    let (status, body) = get_json(
        router_with(coverage_with_network()),
        "/tree/circuits?node_id=not-ready",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "unavailable");
    assert_eq!(body["unavailable_reasons"], json!(["tree_not_ready"]));
    assert!(body["rows"].is_null());
}

#[tokio::test]
async fn a_bad_tree_query_is_a_named_400() {
    let (status, text) = get_text(router_with(coverage_with_network()), "/tree/circuits").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.starts_with("node_id is required"), "{text}");

    let (status, text) = get_text(
        router_with(coverage_with_network()),
        "/tree/circuits?node_id=site-1&sort=median",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(
        text.contains("circuit_name, last_seen, throughput_down or throughput_up"),
        "{text}"
    );
}

#[tokio::test]
async fn the_live_route_keeps_request_order_and_reports_missing_ids() {
    let (status, body) = get_json(
        router_with(coverage_with_network()),
        "/circuits/live?ids=%5B%22c2%22%2C%22missing%22%2C%22c1%22%5D",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["missing_ids"], json!(["missing"]));
    let rows = body["rows"].as_array().expect("rows is an array");
    assert_eq!(
        rows.iter()
            .map(|row| row["circuit_id"].as_str().expect("circuit_id"))
            .collect::<Vec<_>>(),
        vec!["c2", "c1"],
        "resolved rows keep the request's order"
    );
    assert_eq!(rows[0]["live"]["bytes_per_second"]["down"], 125);
    assert_eq!(rows[0]["live"]["source"], "kernel");
    assert_eq!(rows[0]["live"]["stale"], false);
}

#[tokio::test]
async fn a_live_row_past_the_cap_and_a_blank_id_are_refused() {
    let too_many = format!(
        "[{}]",
        (0..=250)
            .map(|index| format!("\"c{index}\""))
            .collect::<Vec<_>>()
            .join(",")
    )
    .replace('[', "%5B")
    .replace(']', "%5D")
    .replace('"', "%22")
    .replace(',', "%2C");
    let (status, text) = get_text(
        router_with(coverage_with_network()),
        &format!("/circuits/live?ids={too_many}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("at most 250"), "{text}");

    let (status, text) = get_text(router_with(coverage_with_network()), "/circuits/live").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.starts_with("ids is required"), "{text}");

    let (status, text) = get_text(
        router_with(coverage_with_network()),
        "/circuits/live?ids=%5B%22c1%22%2C%22%20%22%5D",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("blank circuit ids"), "{text}");
}

#[tokio::test]
async fn an_unavailable_live_batch_is_nulls_not_zeros() {
    let coverage = CoverageReaders {
        circuits_live: Some(pending_live_batch),
        ..coverage_with_network()
    };
    let (status, body) = get_json(router_with(coverage), "/circuits/live?ids=%5B%22c1%22%5D").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "unavailable");
    assert_eq!(
        body["unavailable_reasons"],
        json!(["bridge_first_poll_pending"])
    );
    assert!(body["rows"].is_null());
    assert!(body["missing_ids"].is_null());
}

// ---------------------------------------------------------------------------
// Circuit activity.
// ---------------------------------------------------------------------------

use lqos_api::api::{
    ActivityAsnRow, ActivityFlowRow, ActivityRequest, CircuitActivity, CircuitActivityQueryEcho,
};

fn flow_row(virtual_lane: bool) -> ActivityFlowRow {
    ActivityFlowRow {
        down_bps: 1_000,
        up_bps: 250,
        bytes_sent_down: 4_096,
        bytes_sent_up: 1_024,
        packets_sent_down: 40,
        packets_sent_up: 10,
        tcp_retransmits_down: 2,
        tcp_retransmits_up: 0,
        retransmit_down_percent: Some(5.0),
        retransmit_up_percent: None,
        rtt_down_nanos: Some(2_000_000),
        rtt_up_nanos: None,
        qoo_down: Some(87.0),
        qoo_up: None,
        protocol_name: "TCP/443".to_string(),
        asn_name: "Example Transit".to_string(),
        asn_country: "United States".to_string(),
        remote_ip: "203.0.113.9".to_string(),
        virtual_lane,
    }
}

/// The flow view's document: two rows, the second inside a virtual lane.
fn activity_flows_fixture(circuit_id: &str, request: ActivityRequest) -> Option<CircuitActivity> {
    if circuit_id != "circuit-1" {
        return None;
    }
    Some(CircuitActivity {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        circuit_id: "circuit-1".to_string(),
        view: request.view,
        query: CircuitActivityQueryEcho::from(&request),
        total_rows: Some(2),
        total_asns: None,
        rows: Some(vec![flow_row(false), flow_row(true)]),
        asns: None,
    })
}

/// The ASN view's document: the ten-row cap and the count before it.
fn activity_asns_fixture(circuit_id: &str, request: ActivityRequest) -> Option<CircuitActivity> {
    if circuit_id != "circuit-1" {
        return None;
    }
    Some(CircuitActivity {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        circuit_id: "circuit-1".to_string(),
        view: request.view,
        query: CircuitActivityQueryEcho::from(&request),
        total_rows: Some(1),
        total_asns: Some(14),
        rows: None,
        asns: Some(vec![ActivityAsnRow {
            asn_name: "Example Transit".to_string(),
            asn_country: "United States".to_string(),
            down_bps: 8_000_000,
            up_bps: 1_000_000,
            subscriber_rtt_nanos: Some(2),
            internet_rtt_nanos: Some(3),
            full_rtt_nanos: Some(5),
            qoo_down: Some(87.0),
            qoo_up: None,
            retransmit_down_percent: Some(12.0),
            retransmit_up_percent: None,
            flow_count: 4,
        }]),
    })
}

/// A known circuit with no live flows: an empty page, not an error.
fn activity_empty_fixture(circuit_id: &str, request: ActivityRequest) -> Option<CircuitActivity> {
    if circuit_id != "circuit-idle" {
        return None;
    }
    Some(CircuitActivity {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        circuit_id: "circuit-idle".to_string(),
        view: request.view,
        query: CircuitActivityQueryEcho::from(&request),
        total_rows: Some(0),
        total_asns: None,
        rows: Some(Vec::new()),
        asns: None,
    })
}

fn coverage_with_activity() -> CoverageReaders {
    CoverageReaders {
        circuit_activity: Some(activity_flows_fixture),
        ..coverage_with_network()
    }
}

#[tokio::test]
async fn the_activity_route_is_mounted_and_serves_the_flow_page() {
    let uri = "/circuit/circuit-1/activity";
    let (status, body) = get_json(router_with(coverage_with_activity()), uri).await;
    assert_ne!(
        status,
        StatusCode::NOT_FOUND,
        "{uri} is not mounted on api_routes: {body}"
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["circuit_id"], "circuit-1");
    assert_eq!(body["view"], "flows");
    assert_eq!(body["query"]["view"], "flows");
    assert_eq!(body["query"]["sort"], "rate");
    assert_eq!(body["query"]["descending"], true);
    assert_eq!(body["query"]["page"], 0);
    assert_eq!(body["query"]["page_size"], 100);
    assert_eq!(body["total_rows"], 2);

    let rows = body["rows"].as_array().expect("rows is an array");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["down_bps"], 1_000, "rates are bits per second");
    assert_eq!(
        rows[0]["retransmit_down_percent"], 5.0,
        "percent, not fraction"
    );
    assert!(
        rows[0]["retransmit_up_percent"].is_null(),
        "no denominator is null, not 0 %"
    );
    assert_eq!(
        rows[0]["rtt_down_nanos"], 2_000_000,
        "nanoseconds stay nanoseconds"
    );
    assert!(rows[0]["rtt_up_nanos"].is_null());
    assert_eq!(rows[0]["virtual_lane"], false);
    assert_eq!(rows[1]["virtual_lane"], true);
    assert!(
        body["asns"].is_null(),
        "the flow view publishes no ASN rows"
    );
}

#[tokio::test]
async fn the_activity_route_clamps_and_echoes_the_flow_page() {
    let (status, body) = get_json(
        router_with(coverage_with_activity()),
        "/circuit/circuit-1/activity?page=2&page_size=999&sort=retransmits&descending=false&hide_small=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"]["page"], 2);
    assert_eq!(body["query"]["page_size"], 250);
    assert_eq!(body["query"]["sort"], "retransmits");
    assert_eq!(body["query"]["descending"], false);
    assert_eq!(body["query"]["hide_small"], true);
}

#[tokio::test]
async fn the_activity_asn_view_carries_the_cap_and_the_three_legs() {
    let coverage = CoverageReaders {
        circuit_activity: Some(activity_asns_fixture),
        ..coverage_with_activity()
    };
    let (status, body) = get_json(
        router_with(coverage),
        "/circuit/circuit-1/activity?view=top_asns&hide_small=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["view"], "top_asns");
    assert_eq!(body["total_asns"], 14, "the count before the ten-row cap");
    assert_eq!(body["query"]["view"], "top_asns");
    assert!(
        body["query"]["sort"].is_null(),
        "the ASN view is not sorted"
    );
    assert!(body["query"]["page"].is_null(), "the ASN view is not paged");
    assert!(body["rows"].is_null());

    let asns = body["asns"].as_array().expect("asns is an array");
    assert_eq!(asns[0]["subscriber_rtt_nanos"], 2);
    assert_eq!(asns[0]["internet_rtt_nanos"], 3);
    assert_eq!(
        asns[0]["full_rtt_nanos"], 5,
        "the full leg is the two-leg sum"
    );
    assert_eq!(asns[0]["retransmit_down_percent"], 12.0);
    assert!(asns[0]["retransmit_up_percent"].is_null());
}

#[tokio::test]
async fn an_idle_circuit_is_an_empty_page_and_an_unknown_one_is_a_404() {
    let coverage = CoverageReaders {
        circuit_activity: Some(activity_empty_fixture),
        ..coverage_with_activity()
    };
    let (status, body) = get_json(router_with(coverage), "/circuit/circuit-idle/activity").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["total_rows"], 0);
    assert_eq!(body["rows"], json!([]));

    let (status, text) = get_text(
        router_with(coverage_with_activity()),
        "/circuit/no-such-circuit/activity",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    assert!(text.contains("No circuit data found for 'no-such-circuit'"));
}

#[tokio::test]
async fn an_unmeasured_activity_source_is_unavailable_never_zeros() {
    let coverage = CoverageReaders {
        circuit_activity: Some(|_: &str, request: ActivityRequest| {
            Some(CircuitActivity::unavailable(
                "circuit-1",
                &request,
                "bridge_first_poll_pending",
            ))
        }),
        ..coverage_with_activity()
    };
    let (status, body) = get_json(router_with(coverage), "/circuit/circuit-1/activity").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "unavailable");
    assert_eq!(
        body["unavailable_reasons"],
        json!(["bridge_first_poll_pending"])
    );
    assert!(body["rows"].is_null());
    assert!(body["total_rows"].is_null());
}

#[tokio::test]
async fn a_bad_activity_query_is_a_named_400() {
    for (uri, expected) in [
        (
            "/circuit/circuit-1/activity?view=sankey",
            "view must be one of flows or top_asns",
        ),
        (
            "/circuit/circuit-1/activity?sort=median",
            "sort must be one of rate, protocol, bytes, packets, retransmits, rtt, qoo, asn, country or ip",
        ),
        (
            "/circuit/circuit-1/activity?view=top_asns&sort=rate",
            "view=top_asns takes hide_small only",
        ),
    ] {
        let (status, text) = get_text(router_with(coverage_with_activity()), uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {text}");
        assert!(text.contains(expected), "{uri}: {text}");
    }
}

// ---------------------------------------------------------------------------
// Fleet: virtual lanes and impact.
// ---------------------------------------------------------------------------

use lqos_api::api::{
    ImpactHistoryPoint, ImpactKpis, ImpactPeakComparison, ImpactQoo, ImpactReport, ImpactRequest,
    ImpactSubscriber, ImpactTin, LaneHistoryPoint, LaneImpact, LaneOverrideRow, LaneRow,
    LaneSection, SharedNodeRow, VirtualLanesQueryEcho, VirtualLanesReport, VirtualLanesRequest,
};

fn lane_row(circuit_id: &str, lane_epoch: u64) -> LaneRow {
    LaneRow {
        circuit_id: circuit_id.to_string(),
        circuit_name: format!("Circuit {circuit_id}"),
        parent_node: "AP-North".to_string(),
        reason: "LocalMultiFlowSiblingFlow".to_string(),
        attention_reason: Some("shared_node_veto".to_string()),
        // µs and seconds exactly as the tracker measures them.
        active_secs: 42,
        entry_peak_delta_us: 25_000,
        overflow_drops: 3,
        lane: Some(lqos_api::api::CircuitAcmVirtualLane {
            lane_epoch,
            lane_rate_bps: 25_000_000,
            plan_rate_bps: 100_000_000,
            achieved_bps: 24_000_000,
            base_rtt_us: 10_000,
            delta_rtt_us: 15_000,
            member_flows: 4,
            ..lqos_api::api::CircuitAcmVirtualLane::default()
        }),
    }
}

/// A fleet whose ACM is on, with one lane, one shared node and two overrides.
fn virtual_lanes_fixture(request: VirtualLanesRequest) -> VirtualLanesReport {
    let mut report = VirtualLanesReport {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        enabled: Some(true),
        global_default_enabled: Some(false),
        overrides_load_failed: Some(false),
        overrides_opt_in: Some(2),
        overrides_exclude: Some(1),
        tracked_dirs: Some(42),
        monitored_circuits: Some(500),
        shared_node_signals: Some(7),
        flagged_lanes_now: Some(1),
        impact: Some(LaneImpact {
            median_entry_delta_us: 25_000,
            median_current_delta_us: 15_000,
            latency_reduction_pct: Some(40.0),
            unique_circuits_24h: 12,
            episodes_24h: 19,
            preserved_plan_bps: 100_000_000,
            shared_veto_nodes_24h: 2,
            history_uptime_secs: 3_600,
        }),
        query: VirtualLanesQueryEcho::from(&request),
        total_rows: Some(0),
        lanes: None,
        shared_nodes: None,
        overrides: None,
        history: None,
    };
    fn slice<T>(rows: Vec<T>, page: usize, page_size: usize) -> (Vec<T>, usize) {
        let total_rows = rows.len();
        let start = page.saturating_mul(page_size);
        let page = if start >= total_rows {
            Vec::new()
        } else {
            rows.into_iter().skip(start).take(page_size).collect()
        };
        (page, total_rows)
    }
    match request.section {
        LaneSection::ActiveLanes => {
            let (rows, total) = slice(
                vec![lane_row("cust-101", 3), lane_row("cust-202", 5)],
                request.page,
                request.page_size,
            );
            report.lanes = Some(rows);
            report.total_rows = Some(total);
        }
        LaneSection::SharedNodes => {
            let (rows, total) = slice(
                vec![SharedNodeRow {
                    node_id: 2,
                    node_name: "AP-South-2".to_string(),
                    signals: 7,
                }],
                request.page,
                request.page_size,
            );
            report.shared_nodes = Some(rows);
            report.total_rows = Some(total);
        }
        LaneSection::Overrides => {
            let (rows, total) = slice(
                vec![
                    LaneOverrideRow {
                        circuit_id: "cust-1".to_string(),
                        enabled: true,
                    },
                    LaneOverrideRow {
                        circuit_id: "cust-3".to_string(),
                        enabled: false,
                    },
                ],
                request.page,
                request.page_size,
            );
            report.overrides = Some(rows);
            report.total_rows = Some(total);
        }
    }
    if let Some(window_mins) = request.window_mins {
        report.history = Some(vec![LaneHistoryPoint {
            unix_secs: 1_700_000_000,
            active_lanes_max: 3,
            median_entry_delta_us: 25_000,
            median_current_delta_us: 15_000,
            shared_veto_nodes: 2,
        }]);
        report.query.window_mins = Some(window_mins);
    }
    report
}

/// A fleet that is legitimately switched off after being observed.
fn virtual_lanes_disabled_fixture(request: VirtualLanesRequest) -> VirtualLanesReport {
    let mut report = virtual_lanes_fixture(request);
    report.enabled = Some(false);
    report.lanes = Some(Vec::new());
    report.shared_nodes = Some(Vec::new());
    report.overrides = Some(Vec::new());
    report.total_rows = Some(0);
    report
}

fn impact_report(
    page: Vec<ImpactSubscriber>,
    total_rows: usize,
    request: &ImpactRequest,
) -> ImpactReport {
    ImpactReport {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        observe_mode: Some(false),
        stale: Some(false),
        kpis: Some(ImpactKpis {
            monitored_circuits: 500,
            active_flows: 4_000,
            throughput_down_bps: 800_000_000,
            throughput_up_bps: 50_000_000,
            fleet_rtt_p50_ms: 12.0,
            fleet_rtt_p90_ms: 18.0,
            dns_p50_ms: 20.0,
            dns_p90_ms: 40.0,
            cake_sojourn_p50_us: 2_500,
            cake_sojourn_p95_us: 9_000,
            voice_sojourn_p95_us: 1_200,
            video_sojourn_p95_us: 4_000,
            voice_video_sojourn_p95_us: 4_000,
            cake_active_circuits_now: 400,
            cake_paced_circuits_24h: 410,
            total_protected_circuits_24h: 480,
            ecn_marks_per_sec: 12,
            codel_drops_per_sec: 1,
            overflow_drops_per_sec: 0,
            ecn_marks_24h: 43_200,
            codel_drops_24h: 3_600,
            overflow_drops_24h: 0,
            zero_loss_ecn_pct_24h: Some(95.0),
            overflow_free_pct_24h: None,
            history_uptime_secs: 3_600,
        }),
        tins: Some(vec![ImpactTin {
            tin_key: "voice".to_string(),
            // 100 bytes in one 1 Hz tick = 800 bits per second.
            throughput_bps: 800,
            traffic_share_pct: 5.0,
            sojourn_p50_us: 900,
            sojourn_p95_us: 1_200,
            backlog_bytes: 1_500,
            active_circuits: 120,
        }]),
        qoo: Some(ImpactQoo {
            excellent: 300,
            good: 80,
            fair: 15,
            poor: 5,
            unscored: 100,
            scored_total: 400,
            healthy_pct: Some(95.0),
            busy_circuits_now: 200,
            busy_healthy_now: 180,
            busy_circuits_24h: 300,
            busy_healthy_24h: 250,
            busy_healthy_pct_24h: Some(83.3),
        }),
        congestion_attribution: Some(lqos_api::api::ImpactAttribution {
            local_wifi: 10,
            shared_ap: 20,
            plan_limit: 30,
            healthy: 400,
            ambiguous: 5,
            unclassified: 35,
        }),
        stormguard: Some(lqos_api::api::StormGuardLayer {
            enabled: true,
            monitored_sites: 12,
            clamped_sites_now: 1,
            interventions_24h: 4,
        }),
        ethernet_caps: Some(lqos_api::api::EthernetCapsLayer {
            total_capped: 9,
            circuits_capped: 8,
            nodes_capped: 1,
            ten_m_count: 2,
            hundred_m_count: 5,
            prevented_overdrive_down_mbps: 250.5,
        }),
        peak_comparison: Some(ImpactPeakComparison {
            peak_window_start_unix: 1_700_000_000,
            peak_throughput_bps: 800_000_000,
            peak_rtt_p90_ms: 18.0,
            peak_sojourn_p95_ms: 9.0,
            idle_rtt_p90_ms: 11.0,
            idle_sojourn_p95_ms: 4.0,
            peak_vs_idle_rtt_delta_ms: 7.0,
        }),
        query: lqos_api::api::ImpactQueryEcho::from(request),
        total_rows: Some(total_rows),
        subscribers: Some(page),
        history: request.window_mins.map(|_| {
            vec![ImpactHistoryPoint {
                unix_secs: 1_700_000_000,
                throughput_down_bps: 800_000_000,
                throughput_up_bps: 50_000_000,
                rtt_p50_ms: 12.0,
                rtt_p90_ms: 18.0,
                // History sojourn is MILLISECONDS; the summary reports µs.
                cake_sojourn_p50_ms: 2.5,
                cake_sojourn_p95_ms: 9.0,
                active_protected_circuits: 400,
                ecn_marks_per_sec: 12,
                codel_drops_per_sec: 1,
                overflow_drops_per_sec: 0,
            }]
        }),
    }
}

fn subscriber(circuit_id: &str) -> ImpactSubscriber {
    ImpactSubscriber {
        circuit_id: circuit_id.to_string(),
        circuit_name: format!("Circuit {circuit_id}"),
        parent_node: "Tower One".to_string(),
        down_bps: 8_000_000,
        plan_down_bps: 10_000_000,
        sojourn_p99_us: 2_500,
        ecn_marks_per_sec: 3,
        codel_drops_per_sec: 0,
        vl_aqm_marks_per_sec: 0,
        vl_aqm_drops_per_sec: 0,
        vl_active: false,
        vl_delta_saved_us: 0,
        vl_before_delta_us: 0,
        vl_after_delta_us: 0,
        qoo_score: Some(91.0),
        acm_class: "local".to_string(),
        ethernet_capped: false,
    }
}

fn impact_fixture(request: ImpactRequest) -> ImpactReport {
    // The producer ranks and bounds the table; the reader pages it.
    let ranked = vec![subscriber("cust-1"), subscriber("cust-2")];
    let total = ranked.len();
    let start = request.page.saturating_mul(request.page_size);
    let page = if start >= total {
        Vec::new()
    } else {
        ranked
            .into_iter()
            .skip(start)
            .take(request.page_size)
            .collect()
    };
    impact_report(page, total, &request)
}

fn fleet_coverage() -> CoverageReaders {
    CoverageReaders {
        virtual_lanes: Some(virtual_lanes_fixture),
        impact: Some(impact_fixture),
        ..coverage_with_activity()
    }
}

#[tokio::test]
async fn the_fleet_routes_are_mounted() {
    assert_routes_mounted(
        router_with(fleet_coverage()),
        &["/virtual_lanes", "/impact"],
    )
    .await;
}

#[tokio::test]
async fn the_virtual_lanes_route_serves_one_section_at_a_time() {
    let (status, body) = get_json(router_with(fleet_coverage()), "/virtual_lanes").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["enabled"], true);
    assert_eq!(body["global_default_enabled"], false);
    assert_eq!(body["overrides_opt_in"], 2);
    assert_eq!(body["overrides_exclude"], 1);
    assert_eq!(body["tracked_dirs"], 42);
    assert_eq!(body["monitored_circuits"], 500);
    assert_eq!(body["query"]["section"], "active_lanes");
    assert_eq!(body["total_rows"], 2);
    assert!(
        body["history"].is_null(),
        "no window means no history work and a null history"
    );
    assert!(body["query"]["window_mins"].is_null());

    let lanes = body["lanes"].as_array().expect("lanes is an array");
    assert_eq!(lanes.len(), 2);
    assert_eq!(lanes[0]["circuit_id"], "cust-101");
    assert_eq!(
        lanes[0]["entry_peak_delta_us"], 25_000,
        "deltas are microseconds"
    );
    assert_eq!(lanes[0]["active_secs"], 42);
    assert_eq!(
        lanes[0]["lane"]["lane_rate_bps"], 25_000_000,
        "rates are bits per second"
    );
    assert_eq!(lanes[0]["attention_reason"], "shared_node_veto");
    assert_eq!(body["impact"]["preserved_plan_bps"], 100_000_000);
    assert_eq!(body["impact"]["latency_reduction_pct"], 40.0);
    assert_eq!(body["impact"]["history_uptime_secs"], 3_600);
    assert!(body["shared_nodes"].is_null(), "one section per request");

    let (_, body) = get_json(
        router_with(fleet_coverage()),
        "/virtual_lanes?section=shared_nodes",
    )
    .await;
    assert_eq!(body["query"]["section"], "shared_nodes");
    assert_eq!(body["shared_nodes"][0]["node_id"], 2);
    assert_eq!(body["shared_nodes"][0]["signals"], 7);
    assert!(body["lanes"].is_null());

    let (_, body) = get_json(
        router_with(fleet_coverage()),
        "/virtual_lanes?section=overrides",
    )
    .await;
    assert_eq!(body["overrides"][0]["circuit_id"], "cust-1");
    assert_eq!(body["overrides"][0]["enabled"], true);
    assert_eq!(body["overrides"][1]["enabled"], false);
}

#[tokio::test]
async fn the_virtual_lanes_route_pages_and_echoes_the_window() {
    let (status, body) = get_json(
        router_with(fleet_coverage()),
        "/virtual_lanes?section=active_lanes&page_size=999&window_mins=60",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"]["page_size"], 250);
    assert_eq!(body["query"]["window_mins"], 60);
    assert_eq!(body["history"][0]["active_lanes_max"], 3);
    assert_eq!(body["history"][0]["median_entry_delta_us"], 25_000);
    assert_eq!(body["history"][0]["unix_secs"], 1_700_000_000_u64);
}

#[tokio::test]
async fn a_disabled_fleet_is_empty_not_an_error() {
    let coverage = CoverageReaders {
        virtual_lanes: Some(virtual_lanes_disabled_fixture),
        ..fleet_coverage()
    };
    let (status, body) = get_json(router_with(coverage), "/virtual_lanes").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["lanes"], json!([]));
    assert_eq!(body["total_rows"], 0);
}

#[tokio::test]
async fn an_unavailable_fleet_is_nulls_with_a_reason() {
    let coverage = CoverageReaders {
        virtual_lanes: Some(|request: VirtualLanesRequest| {
            VirtualLanesReport::unavailable(&request, "bridge_inactive")
        }),
        impact: Some(|request: ImpactRequest| {
            ImpactReport::unavailable(&request, "bridge_inactive")
        }),
        ..fleet_coverage()
    };
    for uri in ["/virtual_lanes", "/impact"] {
        let (status, body) = get_json(router_with(coverage), uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body["state"], "unavailable", "{uri}");
        assert_eq!(
            body["unavailable_reasons"],
            json!(["bridge_inactive"]),
            "{uri}"
        );
        assert!(body["total_rows"].is_null(), "{uri}");
        assert!(body["enabled"].is_null(), "{uri}: no zeroed fleet summary");
        assert!(body["impact"].is_null(), "{uri}");
    }
    let (_, body) = get_json(router_with(coverage), "/impact").await;
    assert!(body["kpis"].is_null());
    assert!(body["subscribers"].is_null());
    assert!(body["observe_mode"].is_null());
}

#[tokio::test]
async fn the_impact_route_serves_the_report_and_pages_the_subscribers() {
    let (status, body) = get_json(router_with(fleet_coverage()), "/impact").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ok");
    assert_eq!(body["observe_mode"], false);
    assert_eq!(body["stale"], false);
    assert_eq!(body["kpis"]["throughput_down_bps"], 800_000_000);
    assert_eq!(
        body["kpis"]["fleet_rtt_p50_ms"], 12.0,
        "RTT is milliseconds"
    );
    assert_eq!(
        body["kpis"]["cake_sojourn_p50_us"], 2_500,
        "summary sojourn is microseconds"
    );
    assert_eq!(body["kpis"]["history_uptime_secs"], 3_600);
    assert!(
        body["kpis"]["overflow_free_pct_24h"].is_null(),
        "an unenforced window has no overflow-free percentage"
    );
    assert_eq!(body["tins"][0]["tin_key"], "voice");
    assert_eq!(
        body["tins"][0]["throughput_bps"], 800,
        "one 100-byte tick at 1 Hz is 800 bits per second"
    );
    assert_eq!(body["qoo"]["scored_total"], 400);
    assert_eq!(body["congestion_attribution"]["shared_ap"], 20);
    assert_eq!(body["stormguard"]["interventions_24h"], 4);
    assert_eq!(
        body["ethernet_caps"]["prevented_overdrive_down_mbps"],
        250.5
    );
    assert_eq!(body["peak_comparison"]["peak_vs_idle_rtt_delta_ms"], 7.0);
    assert_eq!(body["total_rows"], 2);
    assert_eq!(body["subscribers"][0]["circuit_id"], "cust-1");
    assert_eq!(body["subscribers"][0]["plan_down_bps"], 10_000_000);
    assert!(body["history"].is_null(), "no window means no history");

    let (status, body) = get_json(
        router_with(fleet_coverage()),
        "/impact?page_size=1&page=1&window_mins=15",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["query"]["page"], 1);
    assert_eq!(body["query"]["page_size"], 1);
    assert_eq!(body["query"]["window_mins"], 15);
    assert_eq!(body["total_rows"], 2, "the total is counted before slicing");
    assert_eq!(
        body["subscribers"][0]["circuit_id"], "cust-2",
        "the second page of a one-row page is the second ranked row"
    );
    assert_eq!(
        body["history"][0]["cake_sojourn_p50_ms"], 2.5,
        "history sojourn is milliseconds"
    );

    let (status, body) =
        get_json(router_with(fleet_coverage()), "/impact?page_size=1&page=9").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total_rows"], 2);
    assert_eq!(
        body["subscribers"],
        json!([]),
        "a page past the end is empty"
    );
}

#[tokio::test]
async fn a_bad_fleet_query_is_a_named_400() {
    for (uri, expected) in [
        (
            "/virtual_lanes?section=fleet",
            "section must be one of active_lanes, shared_nodes or overrides",
        ),
        (
            "/virtual_lanes?window_mins=30",
            "window_mins must be one of 15, 60 or 1440",
        ),
        (
            "/impact?window_mins=1441",
            "window_mins must be one of 15, 60 or 1440",
        ),
    ] {
        let (status, text) = get_text(router_with(fleet_coverage()), uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {text}");
        assert!(text.contains(expected), "{uri}: {text}");
    }
}
