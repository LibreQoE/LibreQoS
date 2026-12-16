//! Contract tests for the UI → `/api/v3` parity unit.
//!
//! These pin the two wire surfaces this unit adds: the circuit rows' RTT p95
//! legs, and `/circuit/{circuit_id}/queue`. The queue tests exercise the
//! payload mapping directly, because the map is pure and the daemon's cache is
//! the only source: a fixture is the whole input to the mapping.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use lqos_api::transit_types::CircuitTransit;
use lqos_bus::{
    AcmCircuitSample, AcmClass, AcmDirectionSample, Circuit, QueueSampleDirection,
    QueueSampleSnapshot, QueueSampleTin, QueueStoreTransit,
};
use lqos_utils::units::DownUpOrder;
use lqos_utils::units::TcpRetransmitSample;
use tower::ServiceExt;
use utoipa::OpenApi;

/// A bus circuit row with distinct p50/p95 legs on the download side and an
/// unmeasured upload side.
fn circuit_with_rtt_percentiles() -> Circuit {
    Circuit {
        ip: "192.0.2.10".parse().expect("test ip"),
        bytes_per_second: DownUpOrder::zeroed(),
        actual_bytes_per_second: DownUpOrder::zeroed(),
        median_latency: Some(12.5),
        rtt_current_p50_nanos: DownUpOrder {
            down: Some(1_000_000),
            up: None,
        },
        rtt_current_p95_nanos: DownUpOrder {
            down: Some(4_000_000),
            up: None,
        },
        rtt_total_p50_nanos: DownUpOrder {
            down: Some(2_000_000),
            up: None,
        },
        rtt_total_p95_nanos: DownUpOrder {
            down: Some(9_000_000),
            up: None,
        },
        qoo: DownUpOrder::default(),
        tcp_retransmit_sample: DownUpOrder {
            down: TcpRetransmitSample::new(1, 100),
            up: TcpRetransmitSample::new(0, 50),
        },
        circuit_id: Some("circuit-1".to_string()),
        device_id: Some("device-1".to_string()),
        parent_node: Some("site-1".to_string()),
        circuit_name: Some("Circuit One".to_string()),
        device_name: Some("Device One".to_string()),
        plan: DownUpOrder {
            down: 100.0,
            up: 20.0,
        },
        last_seen_nanos: 42,
    }
}

/// The row's four RTT legs stay distinct, and an unmeasured direction is
/// `null` — never the p50 value, never zero.
#[test]
fn circuit_transit_carries_all_four_rtt_legs_per_direction() {
    let transit = CircuitTransit::from(circuit_with_rtt_percentiles());

    assert_eq!(transit.rtt_current_p50_nanos.down, Some(1_000_000));
    assert_eq!(transit.rtt_current_p95_nanos.down, Some(4_000_000));
    assert_eq!(transit.rtt_total_p50_nanos.down, Some(2_000_000));
    assert_eq!(transit.rtt_total_p95_nanos.down, Some(9_000_000));
    assert_eq!(transit.rtt_current_p50_nanos.up, None);
    assert_eq!(transit.rtt_current_p95_nanos.up, None);
    assert_eq!(transit.rtt_total_p50_nanos.up, None);
    assert_eq!(transit.rtt_total_p95_nanos.up, None);

    let json = serde_json::to_value(&transit).expect("serialize circuit transit");
    assert_eq!(json["rtt_current_p95_nanos"]["down"], 4_000_000);
    assert_eq!(json["rtt_total_p50_nanos"]["down"], 2_000_000);
    assert_eq!(json["rtt_total_p95_nanos"]["down"], 9_000_000);
    assert!(json["rtt_current_p95_nanos"]["up"].is_null());
    assert!(json["rtt_total_p50_nanos"]["up"].is_null());
    assert!(json["rtt_total_p95_nanos"]["up"].is_null());
}

/// One CAKE direction with every gauge and counter distinct, so a mapping that
/// mixes fields or drops one is visible.
fn measured_direction() -> QueueSampleDirection {
    QueueSampleDirection {
        kind: "cake".to_string(),
        tins_available: true,
        counters_available: true,
        diffserv_mode: lqos_bus::QueueDiffservMode::Diffserv4,
        tin_count: 4,
        sojourn_window_ms: 1_000,
        per_tin_counters: true,
        sent_bytes: Some(123_456_789),
        drop_pkts: Some(7),
        aqm_marks: Some(11),
        backlog_bytes: 65_536,
        queue_depth_pkts: 42,
        memory_used: 98_304,
        tins: vec![
            QueueSampleTin {
                tin: 0,
                sent_bytes: 100_000_000,
                backlog_bytes: 49_152,
                sojourn_p99_ns: 3_500_000,
                sojourn_samples: Some(4),
                drop_pkts: Some(3),
                aqm_marks: Some(2),
            },
            QueueSampleTin {
                tin: 1,
                sent_bytes: 23_456_789,
                backlog_bytes: 16_384,
                sojourn_p99_ns: 1_250_000,
                sojourn_samples: Some(2),
                drop_pkts: Some(1),
                aqm_marks: Some(1),
            },
        ],
    }
}

/// A direction the bridge marked non-CAKE/unavailable: the wire still carries
/// the legacy numbers, and none of them may surface.
fn unmeasured_direction() -> QueueSampleDirection {
    QueueSampleDirection {
        kind: "fq_codel".to_string(),
        tins_available: false,
        counters_available: false,
        sent_bytes: Some(999),
        drop_pkts: Some(5),
        aqm_marks: Some(6),
        backlog_bytes: 2_048,
        queue_depth_pkts: 3,
        memory_used: 4_096,
        tins: Vec::new(),
        ..QueueSampleDirection::default()
    }
}

/// A direction the bridge marked tin-less while the wire still carries tin
/// rows: the rows are unattributable and must not surface. Counters stay
/// available, so only the tin gate is under test.
fn direction_with_tins_but_no_tin_attribution() -> QueueSampleDirection {
    QueueSampleDirection {
        kind: "cake".to_string(),
        tins_available: false,
        counters_available: true,
        sent_bytes: Some(1_000),
        drop_pkts: Some(1),
        aqm_marks: Some(2),
        backlog_bytes: 512,
        queue_depth_pkts: 4,
        memory_used: 8_192,
        tins: vec![QueueSampleTin {
            sent_bytes: 900,
            backlog_bytes: 256,
            sojourn_p99_ns: 1_000_000,
            ..Default::default()
        }],
        ..QueueSampleDirection::default()
    }
}

fn snapshot_with(
    download: QueueSampleDirection,
    upload: QueueSampleDirection,
) -> QueueStoreTransit {
    QueueStoreTransit {
        kind_down: "cake".to_string(),
        kind_up: "cake".to_string(),
        per_direction: true,
        snapshot: Some(QueueSampleSnapshot {
            sampled_at_unix_ms: 1_700_000_000_000,
            now_unix_ms: 1_700_000_000_250,
            sample_age_ms: Some(250),
            cache_age_ms: Some(200),
            clock_step: false,
            invalid_window: false,
            elapsed_ms: Some(1_000),
            cadence_ms: 1_000,
            stale_after_ms: 5_000,
            sample_epoch_unix_ms: 1_699_999_000_000,
            sample_seq: 17,
            actor_gap: false,
            stale: true,
            counter_reset: false,
            download,
            upload,
        }),
        ..QueueStoreTransit::default()
    }
}

/// Gauges, counters, availability flags and per-tin sojourn survive the map
/// unchanged; the snapshot's own provenance reaches the payload.
#[test]
fn queue_sample_maps_gauges_counters_flags_and_tins() {
    let payload = lqos_api::api::CircuitQueueResponse::from_bus(
        "circuit-1".to_string(),
        Some(snapshot_with(measured_direction(), measured_direction())),
    );

    assert!(payload.available);
    assert_eq!(payload.circuit_id, "circuit-1");
    assert_eq!(payload.sampled_at_unix_ms, Some(1_700_000_000_000));
    assert_eq!(payload.now_unix_ms, Some(1_700_000_000_250));
    assert_eq!(payload.sample_age_ms, Some(250));
    assert_eq!(payload.cache_age_ms, Some(200));
    assert_eq!(payload.elapsed_ms, Some(1_000));
    assert_eq!(payload.cadence_ms, Some(1_000));
    assert_eq!(payload.stale, Some(true));
    assert_eq!(payload.clock_step, Some(false));
    assert_eq!(payload.invalid_window, Some(false));
    assert_eq!(payload.counter_reset, Some(false));
    assert_eq!(payload.per_direction, Some(true));

    let download = payload.download.as_ref().expect("download direction");
    assert_eq!(download.kind, "cake");
    assert!(download.tins_available);
    assert!(download.counters_available);
    assert_eq!(download.sent_bytes, Some(123_456_789));
    assert_eq!(download.drop_pkts, Some(7));
    assert_eq!(download.aqm_marks, Some(11));
    assert_eq!(download.backlog_bytes, 65_536);
    assert_eq!(download.queue_depth_pkts, 42);
    assert_eq!(download.memory_used, 98_304);
    assert_eq!(download.diffserv_mode, lqos_api::api::CircuitQueueDiffservMode::Diffserv4);
    assert_eq!(download.tin_count, 4);
    assert_eq!(download.sojourn_window_ms, 1_000);
    assert!(download.per_tin_counters);
    assert_eq!(download.tins.len(), 2);
    assert_eq!(download.tins[0].tin, 0);
    assert_eq!(download.tins[0].name, "best_effort");
    assert_eq!(download.tins[0].sojourn_p99_ns, Some(3_500_000));
    assert_eq!(download.tins[0].sojourn_samples, Some(4));
    assert_eq!(download.tins[0].drop_pkts, Some(3));
    assert_eq!(download.tins[0].aqm_marks, Some(2));
    assert_eq!(download.tins[0].sent_bytes, 100_000_000);
    assert_eq!(download.tins[1].backlog_bytes, 16_384);

    // The JSON shape is the contract too: the counters are numbers, not
    // strings, and the direction is null-free while a sample exists.
    let json = serde_json::to_value(&payload).expect("serialize queue payload");
    assert_eq!(json["available"], true);
    assert_eq!(json["download"]["backlog_bytes"], 65_536);
    assert_eq!(json["download"]["tins"][0]["sojourn_p99_ns"], 3_500_000);
}

/// `counters_available = false` means no counters, even when the daemon's wire
/// still carries numbers: the payload reports `null`, never an invented zero.
#[test]
fn queue_sample_without_counters_reports_null_counters() {
    let payload = lqos_api::api::CircuitQueueResponse::from_bus(
        "circuit-1".to_string(),
        Some(snapshot_with(measured_direction(), unmeasured_direction())),
    );

    let upload = payload.upload.as_ref().expect("upload direction");
    assert_eq!(upload.kind, "fq_codel");
    assert!(!upload.tins_available);
    assert!(!upload.counters_available);
    assert_eq!(upload.sent_bytes, None);
    assert_eq!(upload.drop_pkts, None);
    assert_eq!(upload.aqm_marks, None);
    // Gauges are still measured, so they survive.
    assert_eq!(upload.backlog_bytes, 2_048);
    assert_eq!(upload.queue_depth_pkts, 3);

    let json = serde_json::to_value(&payload).expect("serialize queue payload");
    assert!(json["upload"]["sent_bytes"].is_null());
    assert!(json["upload"]["drop_pkts"].is_null());
    assert!(json["upload"]["aqm_marks"].is_null());
    assert_eq!(json["upload"]["backlog_bytes"], 2_048);
}

/// `tins_available = false` drops the per-tin rows even when the wire carries
/// them: the flag is authoritative, so a tin-less direction never leaks rows.
#[test]
fn queue_sample_without_tins_drops_wire_rows() {
    let payload = lqos_api::api::CircuitQueueResponse::from_bus(
        "circuit-1".to_string(),
        Some(snapshot_with(
            measured_direction(),
            direction_with_tins_but_no_tin_attribution(),
        )),
    );

    let upload = payload.upload.as_ref().expect("upload direction");
    assert!(!upload.tins_available);
    assert!(upload.tins.is_empty());
    // The tin gate must not touch the direction's counters.
    assert!(upload.counters_available);
    assert_eq!(upload.sent_bytes, Some(1_000));
    assert_eq!(upload.drop_pkts, Some(1));
    assert_eq!(upload.aqm_marks, Some(2));

    let json = serde_json::to_value(&payload).expect("serialize queue payload");
    assert_eq!(json["upload"]["tins"], serde_json::json!([]));
}

/// ACM Phase-0: the detector row reaches the local payload with its class,
/// confidence and per-direction values; an absent row stays `null` (never a
/// fabricated "unclassified" with zeros).
#[test]
fn queue_acm_maps_the_detector_row_and_stays_optional() {
    let acm = AcmCircuitSample {
        class: AcmClass::Local,
        confidence: 70,
        download: AcmDirectionSample {
            class: AcmClass::AppLimited,
            samples: 24,
            flows: 3,
            inflated_flows: 2,
            base_rtt_us: 17,
            p50_rtt_us: 58,
            p90_rtt_us: 126,
            fastest_flow_p50_us: 45,
            slowest_flow_p50_us: 848,
            fastest_flow_bps: 451_500_000,
            slowest_flow_bps: 19_900_000,
            local_sojourn_p99_us: 8_388,
            delivered_bytes: 490_354_878,
            offered_bytes: 490_270_147,
            delivered_bps: 430_000_000,
            offered_bps: 460_000_000,
            retransmits: 6,
            cake_active_flows: 1,
            flow_buckets: 4_096,
            way_directs: 1_303_171,
            way_hits: 0,
            way_misses: 6_129,
            way_collisions: 0,
            leaf_memory_bytes: 1_734_368,
        },
        upload: AcmDirectionSample::default(),
        virtual_lane: None,
        virtual_lane_upload: None,
    };
    let mut store = snapshot_with(measured_direction(), measured_direction());
    store.acm = Some(acm);
    let payload = lqos_api::api::CircuitQueueResponse::from_bus(
        "circuit-1".to_string(),
        Some(store),
    );
    let mapped = payload.acm.expect("acm row");
    assert_eq!(mapped.class, lqos_api::api::CircuitAcmClass::Local);
    assert_eq!(mapped.confidence, 70);
    assert_eq!(mapped.download.base_rtt_us, 17);
    assert_eq!(mapped.download.p50_rtt_us, 58);
    assert_eq!(mapped.download.fastest_flow_bps, 451_500_000);
    assert_eq!(mapped.download.cake_active_flows, 1);

    let json = serde_json::to_value(&payload).expect("serialize queue payload");
    assert_eq!(json["acm"]["class"], "local");
    assert_eq!(json["acm"]["confidence"], 70);
    assert_eq!(json["acm"]["download"]["p50_rtt_us"], 58);
    assert!(json["acm"]["virtual_lane"].is_null());

    // ACM v2 active virtual lanes (download + upload) map cleanly through API JSON.
    let mut acm_with_lane = acm;
    acm_with_lane.virtual_lane = Some(lqos_bus::AcmVirtualLaneSample {
        direction: lqos_bus::AcmDirection::Download,
        lane_epoch: 2,
        state: lqos_bus::AcmVirtualLaneState::Hold,
        lane_rate_bps: 34_200_000,
        plan_rate_bps: 500_000_000,
        achieved_bps: 33_900_000,
        base_rtt_us: 10_200,
        delta_rtt_us: 14_100,
        member_flows: 2,
        member_ipv6_hosts: 1,
        queued_pkts: 3,
        aqm_marks: 10,
        aqm_drops: 4,
        overflow_drops: 0,
        deq_bytes: 1_200_000,
        drain_pulses: 2,
        probe_steps: 6,
    });
    acm_with_lane.virtual_lane_upload = Some(lqos_bus::AcmVirtualLaneSample {
        direction: lqos_bus::AcmDirection::Upload,
        lane_epoch: 3,
        lane_rate_bps: 12_000_000,
        plan_rate_bps: 100_000_000,
        achieved_bps: 11_500_000,
        ..acm_with_lane.virtual_lane.unwrap()
    });
    let mut store_lane = snapshot_with(measured_direction(), measured_direction());
    store_lane.acm = Some(acm_with_lane);
    let payload_lane = lqos_api::api::CircuitQueueResponse::from_bus(
        "circuit-1".to_string(),
        Some(store_lane),
    );
    let json_lane = serde_json::to_value(&payload_lane).expect("serialize lane payload");
    assert_eq!(json_lane["acm"]["virtual_lane"]["direction"], "download");
    assert_eq!(json_lane["acm"]["virtual_lane"]["state"], "hold");
    assert_eq!(json_lane["acm"]["virtual_lane"]["lane_rate_bps"], 34_200_000);
    assert_eq!(json_lane["acm"]["virtual_lane_upload"]["direction"], "upload");
    assert_eq!(json_lane["acm"]["virtual_lane_upload"]["lane_rate_bps"], 12_000_000);

    // Detector off / no row: the field is null and must not be fabricated.
    let absent = lqos_api::api::CircuitQueueResponse::from_bus(
        "circuit-1".to_string(),
        Some(snapshot_with(measured_direction(), measured_direction())),
    );
    assert!(absent.acm.is_none());
    let json = serde_json::to_value(&absent).expect("serialize queue payload");
    assert!(json["acm"].is_null());
}

/// Neither a missing cache entry nor a queue store without a bridge sample is
/// an error or a set of zeros: both are `available: false` with null fields.
#[test]
fn queue_without_a_sample_is_explicitly_unavailable() {
    let missing = lqos_api::api::CircuitQueueResponse::from_bus("circuit-1".to_string(), None);
    assert!(!missing.available);
    assert_eq!(missing.circuit_id, "circuit-1");
    assert_eq!(missing.sampled_at_unix_ms, None);
    assert_eq!(missing.download, None);
    assert_eq!(missing.upload, None);

    // A kernel/observe store has no bridge sample to report.
    let no_bridge_sample = QueueStoreTransit {
        snapshot: None,
        ..QueueStoreTransit::default()
    };
    let unavailable = lqos_api::api::CircuitQueueResponse::from_bus(
        "circuit-2".to_string(),
        Some(no_bridge_sample),
    );
    assert!(!unavailable.available);
    assert_eq!(unavailable.download, None);

    let json = serde_json::to_value(&unavailable).expect("serialize queue payload");
    assert_eq!(json["available"], false);
    assert_eq!(json["circuit_id"], "circuit-2");
    assert!(json["download"].is_null());
    assert!(json["upload"].is_null());
}

/// The mount's authentication is the daemon's, not this crate's
/// (`tests/common/mod.rs` mounts `api_routes` with no verifier at all, exactly
/// as `lqosd` does: `run.rs` layers `api_key_auth::require_api_key` in front).
///
/// So the 401 this endpoint must answer cannot be produced inside this crate.
/// What is checkable here is the contract that produces it: the new path is in
/// the document, carries the same key-only 401 every neighbouring operation
/// carries, is covered by the document's global `x-bearer` requirement, and is
/// actually routed. The daemon-side 401 is a `lqosd` test (outside this
/// unit's owned paths).
#[test]
fn queue_route_is_documented_with_the_key_only_401_contract() {
    let document = serde_json::to_value(lqos_api::ApiDoc::openapi()).expect("serialize openapi");
    let neighbour =
        &document["paths"]["/circuit/{circuit_id}"]["get"]["responses"]["401"]["description"];
    let queue = &document["paths"]["/circuit/{circuit_id}/queue"]["get"]["responses"]["401"];
    assert_eq!(
        &queue["description"], neighbour,
        "the queue route must document the mount's one 401, not its own"
    );
    assert_eq!(
        document["security"],
        serde_json::json!([{ "x-bearer": [] }])
    );
    assert_eq!(
        document["paths"]["/circuit/{circuit_id}/queue"]["get"]["parameters"][0]["name"],
        "x-bearer"
    );
}

/// The queue route is mounted, and with no daemon it fails like its neighbours
/// (a bus connect error, not a 404): the route exists but has no data source.
#[tokio::test]
async fn queue_route_is_mounted_and_reports_a_missing_bus() {
    let _env = common::env();

    let app = common::router();
    let req = Request::builder()
        .method(Method::GET)
        .uri("/circuit/circuit-1/queue")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    // The mount assertion runs on every host, bus socket or not: an unmounted
    // route answers 404, so losing the `route_table()` entry cannot pass.
    assert_ne!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "`GET /circuit/{{circuit_id}}/queue` is not mounted on api_routes"
    );

    // Same guard as `health_requires_bus`: a developer machine with lqosd
    // running has a bus, so the connect-error path is not reachable there.
    if std::path::Path::new(lqos_bus::BUS_SOCKET_PATH).exists() {
        return;
    }

    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains("Failed to connect to bus"),
        "unexpected /circuit/{{circuit_id}}/queue error message: {text}"
    );

    // An unknown path under the same mount answers JSON 404, so the 500 above
    // is the handler's bus answer, not the fallback.
    let unknown = Request::builder()
        .method(Method::GET)
        .uri("/circuit/circuit-1/queue/extra")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(unknown).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
