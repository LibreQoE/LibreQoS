//! Contract tests for `GET /ap_polling`.
//!
//! `/api/v3/ap_polling` serves the document `lqosd` assembles from its
//! AP-polling snapshot; the mount reads it through `ApiState::ap_polling` and
//! shapes nothing itself. These tests therefore inject the daemon's handle and
//! drive the mounted route, exactly as `lqosd` mounts it, with no bus and no
//! poller. The shaping rules (which reason goes with which lifecycle, how the
//! aggregate sums) are `lqosd` unit tests; what is pinned here is what a
//! key-authenticated client receives.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use lqos_api::api::{ApPollingAggregate, ApPollingDevice, ApPollingResponse};
use tower::ServiceExt;

/// A completed sweep's timestamp, distinct from the per-device poll times.
const LAST_SWEEP_AT: u64 = 1_700_000_000;

fn device(node_id: &str) -> ApPollingDevice {
    ApPollingDevice {
        node_id: node_id.to_string(),
        model: Some("ePMP 4500L".to_string()),
        mgmt_ip: Some("100.124.6.121".to_string()),
        capacity_mbps: Some(192.5),
        capacity_source: Some("per_sm_rate".to_string()),
        station_count: Some(3),
        crm_pinned_count: Some(2),
        drift_delta: Some(1),
        last_poll: Some(LAST_SWEEP_AT),
        last_ok: Some(LAST_SWEEP_AT),
        consecutive_failures: 0,
        adapter_id: Some("cambium_epmp".to_string()),
        not_polled_reason: None,
        state: "ok".to_string(),
    }
}

/// `[ap_polling].enabled = false`: the task never started, so there is no
/// sweep to report.
fn disabled() -> ApPollingResponse {
    ApPollingResponse {
        state: "unavailable".to_string(),
        unavailable_reasons: vec!["ap_polling_disabled".to_string()],
        service_state: Some("disabled".to_string()),
        interval_s: Some(300),
        failures_before_alert: Some(3),
        last_sweep_at: None,
        devices: None,
        aggregate: None,
    }
}

/// A completed sweep over two devices, one of which is failing.
fn partial() -> ApPollingResponse {
    let mut failing = device("node-ap-2");
    failing.state = "failing".to_string();
    failing.consecutive_failures = 2;
    // The last good poll is older than the sweep; its station count is stale.
    failing.last_ok = Some(LAST_SWEEP_AT - 1_000);
    ApPollingResponse {
        state: "partial".to_string(),
        unavailable_reasons: vec!["devices_failing".to_string()],
        service_state: Some("running".to_string()),
        interval_s: Some(300),
        failures_before_alert: Some(3),
        last_sweep_at: Some(LAST_SWEEP_AT),
        devices: Some(vec![device("node-ap-1"), failing]),
        aggregate: Some(ApPollingAggregate {
            devices_total: 2,
            ok: 1,
            failing: 1,
            observing: 0,
            not_polled: 0,
            // Only the healthy device's count is fresh; the failing device's
            // retained 3 stations are stale and are not summed.
            stations_total: 3,
        }),
    }
}

/// Running, but the first sweep has not completed yet.
fn first_sweep_pending() -> ApPollingResponse {
    ApPollingResponse {
        state: "unavailable".to_string(),
        unavailable_reasons: vec!["first_sweep_pending".to_string()],
        service_state: Some("running".to_string()),
        interval_s: Some(300),
        failures_before_alert: Some(3),
        last_sweep_at: None,
        devices: None,
        aggregate: None,
    }
}

/// The mounted route with the daemon's AP-polling handle replaced by `fixture`.
async fn get_ap_polling(fixture: fn() -> ApPollingResponse) -> (StatusCode, serde_json::Value) {
    let app = lqos_api::api_routes(common::api_state_with_ap_polling(fixture));
    let request = Request::builder()
        .method(Method::GET)
        .uri("/ap_polling")
        .body(Body::empty())
        .expect("build request");
    let response = app.oneshot(request).await.expect("send request");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let json = serde_json::from_slice(&body).expect("the route must answer JSON");
    (status, json)
}

/// A disabled poller is an explicit unavailable document, not an empty sweep.
#[tokio::test]
async fn disabled_poller_answers_unavailable_with_no_device_list() {
    let (status, json) = get_ap_polling(disabled).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["state"], "unavailable");
    assert_eq!(
        json["unavailable_reasons"],
        serde_json::json!(["ap_polling_disabled"])
    );
    assert_eq!(json["service_state"], "disabled");
    assert!(json["last_sweep_at"].is_null());
    assert!(json["devices"].is_null());
    assert!(json["aggregate"].is_null());
}

/// A completed sweep serves its device rows and the daemon's exact sums.
#[tokio::test]
async fn a_completed_sweep_serves_the_devices_and_their_sums() {
    let (status, json) = get_ap_polling(partial).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["state"], "partial");
    assert_eq!(
        json["unavailable_reasons"],
        serde_json::json!(["devices_failing"])
    );
    assert_eq!(json["last_sweep_at"], LAST_SWEEP_AT);

    let devices = json["devices"].as_array().expect("two device rows");
    assert_eq!(devices.len(), 2, "both rows are preserved: {json}");
    assert_eq!(devices[0]["node_id"], "node-ap-1");
    assert_eq!(devices[0]["state"], "ok");
    assert_eq!(devices[0]["station_count"], 3);
    assert_eq!(devices[0]["drift_delta"], 1);
    assert_eq!(devices[1]["node_id"], "node-ap-2");
    assert_eq!(devices[1]["state"], "failing");
    assert_eq!(devices[1]["consecutive_failures"], 2);

    let aggregate = &json["aggregate"];
    assert_eq!(aggregate["devices_total"], 2);
    assert_eq!(aggregate["ok"], 1);
    assert_eq!(aggregate["failing"], 1);
    assert_eq!(aggregate["observing"], 0);
    assert_eq!(aggregate["not_polled"], 0);
    assert_eq!(
        aggregate["stations_total"], 3,
        "only the healthy device's fresh station count is summed"
    );
}

/// A running poller with no completed sweep is pending, not empty.
#[tokio::test]
async fn a_running_poller_without_a_sweep_is_pending() {
    let (status, json) = get_ap_polling(first_sweep_pending).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["state"], "unavailable");
    assert_eq!(
        json["unavailable_reasons"],
        serde_json::json!(["first_sweep_pending"])
    );
    assert_eq!(json["service_state"], "running");
    assert_eq!(json["interval_s"], 300, "a known interval is not withheld");
    assert!(json["last_sweep_at"].is_null());
    assert!(json["devices"].is_null());
    assert!(json["aggregate"].is_null());
}

/// An absent section is `null`: a count is never a zero the client would read
/// as a measurement, and a device list is never an empty array.
#[tokio::test]
async fn absent_data_is_null_never_zero_or_empty() {
    let fixtures: [fn() -> ApPollingResponse; 2] = [disabled, first_sweep_pending];
    for fixture in fixtures {
        let (_, json) = get_ap_polling(fixture).await;
        let text = json.to_string();
        assert!(json["devices"].is_null(), "{text}");
        assert!(json["aggregate"].is_null(), "{text}");
        assert!(!text.contains("\"devices\":[]"), "{text}");
        for count in [
            "devices_total",
            "ok",
            "failing",
            "observing",
            "not_polled",
            "stations_total",
        ] {
            assert!(
                !text.contains(&format!("\"{count}\":0")),
                "an absent {count} must stay null, got {text}"
            );
        }
    }
}
