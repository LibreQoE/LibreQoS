//! Contract tests for `GET /identify`.
//!
//! The ranking rules themselves are unit-tested beside the handler; these tests
//! pin the wire: the statuses, the body shape, and the two failure arms a caller
//! can observe (a bad request and an unreadable inventory). The inventory is
//! injected through `ApiState`, so no test reads a CSV, an operator view or a
//! config.

mod common;

use std::net::Ipv4Addr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lqos_api::api::IdentifyInventory;
use lqos_config::{ConfigShapedDevices, ShapedDevice};
use lqos_utils::hash_to_i64;
use tower::ServiceExt;

/// One device row with the given IPv4 prefixes.
fn device(circuit_id: &str, circuit_name: &str, ipv4: &[(&str, u32)]) -> ShapedDevice {
    ShapedDevice {
        circuit_id: circuit_id.to_string(),
        circuit_name: circuit_name.to_string(),
        ipv4: ipv4
            .iter()
            .map(|(ip, prefix)| (ip.parse::<Ipv4Addr>().expect("test IPv4"), *prefix))
            .collect(),
        ..ShapedDevice::default()
    }
}

/// The fixture: two circuits (one IP-mapped), and a site whose name is also a
/// circuit name.
fn fixture_inventory() -> Result<IdentifyInventory, String> {
    let mut circuits = ConfigShapedDevices::default();
    circuits.replace_with_new_data(vec![
        device("circ-100", "Tower A Circuit", &[]),
        device("circ-101", "Backbone Uplink", &[("10.20.30.40", 32)]),
    ]);
    Ok(IdentifyInventory {
        circuits: Arc::new(circuits),
        sites: vec![
            lqos_api::api::IdentifySite {
                id: "libreqos:test:node:1".to_string(),
                name: "Tower A".to_string(),
            },
            lqos_api::api::IdentifySite {
                id: "libreqos:test:node:2".to_string(),
                name: "Backbone Uplink".to_string(),
            },
        ],
    })
}

/// A node whose catalog and operator view have not loaded yet.
fn first_boot_inventory() -> Result<IdentifyInventory, String> {
    Ok(IdentifyInventory {
        circuits: Arc::new(ConfigShapedDevices::default()),
        sites: Vec::new(),
    })
}

/// An inventory whose backing artifact cannot be read.
fn unreadable_inventory() -> Result<IdentifyInventory, String> {
    Err("topology operator view is not valid JSON".to_string())
}

fn router(inventory: fn() -> Result<IdentifyInventory, String>) -> axum::Router {
    lqos_api::api_routes(common::api_state_with_identify_inventory(inventory))
}

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Vec<u8>) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("build request");
    let response = app.clone().oneshot(request).await.expect("send request");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes()
        .to_vec();
    (status, body)
}

/// GET `path` and parse a JSON body.
async fn get_json(app: &axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let (status, body) = get(app, uri).await;
    let json = serde_json::from_slice(&body).unwrap_or_else(|err| {
        panic!(
            "{uri} answered {status} with a non-JSON body ({err}): {}",
            String::from_utf8_lossy(&body)
        )
    });
    (status, json)
}

/// A name is searched with its best tier: the site's exact name outranks the
/// circuit's prefix, and each row says which one it was.
#[tokio::test]
async fn identify_ranks_the_best_tier_first() {
    let app = router(fixture_inventory);

    let (status, json) = get_json(&app, "/identify?query=Tower%20A").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json,
        serde_json::json!([
            {
                "type": "site",
                "id": "libreqos:test:node:1",
                "hash": hash_to_i64("libreqos:test:node:1"),
                "name": "Tower A",
                "match": "name"
            },
            {
                "type": "circuit",
                "id": "circ-100",
                "hash": hash_to_i64("circ-100"),
                "name": "Tower A Circuit",
                "match": "name_prefix"
            }
        ])
    );
}

/// A circuit id and an IP address both resolve, at their own tiers.
#[tokio::test]
async fn identify_resolves_an_exact_circuit_id_and_an_exact_ip() {
    let app = router(fixture_inventory);

    let (status, json) = get_json(&app, "/identify?query=%20circ-101%20").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json.as_array().map(Vec::len), Some(1));
    assert_eq!(json[0]["id"], "circ-101");
    assert_eq!(json[0]["match"], "circuit_id");

    let (status, json) = get_json(&app, "/identify?query=10.20.30.40").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json[0]["id"], "circ-101");
    assert_eq!(json[0]["match"], "ip");
}

/// A site's stable node id resolves through the endpoint, not only its name.
///
/// The id is what an earlier answer returned, so a client that keeps it must not
/// have to fall back to the display name to ask again.
#[tokio::test]
async fn identify_resolves_an_exact_site_id() {
    let app = router(fixture_inventory);

    let (status, json) = get_json(&app, "/identify?query=libreqos%3Atest%3Anode%3A2").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json.as_array().map(Vec::len), Some(1), "{json}");
    assert_eq!(json[0]["type"], "site");
    assert_eq!(json[0]["id"], "libreqos:test:node:2");
    assert_eq!(json[0]["hash"], hash_to_i64("libreqos:test:node:2"));
    assert_eq!(json[0]["match"], "site_id");

    // Case and surrounding whitespace follow the circuit-id rule.
    let (status, json) =
        get_json(&app, "/identify?query=%20LIBREQOS%3ATEST%3ANODE%3A2%20").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json[0]["id"], "libreqos:test:node:2");
    assert_eq!(json[0]["match"], "site_id");
}

/// `limit` bounds the answer after de-duplication, and an out-of-range value is
/// refused rather than clamped.
#[tokio::test]
async fn identify_applies_the_limit_to_the_ranked_list() {
    let app = router(fixture_inventory);

    let (status, json) = get_json(&app, "/identify?query=Tower%20A&limit=1").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json.as_array().map(Vec::len), Some(1));
    assert_eq!(
        json[0]["type"], "site",
        "the exact name outranks the prefix"
    );

    let (status, body) = get(&app, "/identify?query=Tower%20A&limit=51").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
}

/// An empty query, an over-long query and an out-of-range limit are all
/// refusals, never an empty 200.
#[tokio::test]
async fn identify_rejects_bad_parameters() {
    let app = router(fixture_inventory);

    for uri in [
        "/identify",
        "/identify?query=",
        "/identify?query=%20%20",
        "/identify?query=Uplink&limit=0",
        "/identify?query=Uplink&limit=51",
        "/identify?query=Uplink&limit=abc",
    ] {
        let (status, body) = get(&app, uri).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{uri} must be refused, got {status}: {}",
            String::from_utf8_lossy(&body)
        );
    }

    let too_long = format!("/identify?query={}", "a".repeat(257));
    let (status, body) = get(&app, &too_long).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
}

/// A query with no candidate is a successful empty list, not a 404: the answer
/// to "what matches" is "nothing".
#[tokio::test]
async fn identify_answers_an_empty_list_when_nothing_matches() {
    let app = router(fixture_inventory);

    let (status, json) = get_json(&app, "/identify?query=no-such-tower").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json, serde_json::json!([]));
}

/// A boot with no catalog and no operator view answers an empty list.
#[tokio::test]
async fn identify_answers_an_empty_list_for_a_first_boot_inventory() {
    let app = router(first_boot_inventory);

    for uri in ["/identify?query=Tower", "/identify?query=10.20.30.40"] {
        let (status, json) = get_json(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(json, serde_json::json!([]), "{uri}");
    }
}

/// An unreadable inventory is reported, never dressed up as "no matches".
#[tokio::test]
async fn identify_reports_an_unreadable_inventory() {
    let app = router(unreadable_inventory);

    let (status, body) = get(&app, "/identify?query=Tower").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let message = String::from_utf8(body).expect("the error body is UTF-8 text");
    assert!(
        message.contains("topology operator view is not valid JSON"),
        "the source's own error must reach the caller, got {message}"
    );
}

/// The thread the inventory loader last ran on, recorded by
/// [`thread_recording_inventory`].
static LOADER_THREAD: std::sync::Mutex<Option<std::thread::ThreadId>> =
    std::sync::Mutex::new(None);

/// The fixture inventory, recording which thread assembled it.
fn thread_recording_inventory() -> Result<IdentifyInventory, String> {
    *LOADER_THREAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::thread::current().id());
    fixture_inventory()
}

/// An inventory loader that panics, which surfaces as a `spawn_blocking` join
/// failure rather than as the loader's own `Err`.
fn panicking_inventory() -> Result<IdentifyInventory, String> {
    panic!("the sentinel inventory loader panicked")
}

/// A loader panic is answered as a failure, never as an empty ranking.
///
/// The join-failure arm is a different failure from the loader's own `Err`, and it
/// is the one a regression would quietly turn into an answer: an empty list would
/// tell the caller "nothing matches" for a daemon whose inventory never loaded.
#[tokio::test]
async fn identify_reports_a_loader_panic() {
    let app = router(panicking_inventory);

    let (status, body) = get(&app, "/identify?query=Tower").await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a panicked loader is a server error: {}",
        String::from_utf8_lossy(&body)
    );
    let message = String::from_utf8(body).expect("the error body is UTF-8 text");
    assert!(
        message.contains("the loader failed"),
        "the join failure is reported as such, not as a bad query: {message}"
    );
    assert_ne!(
        message.trim(),
        "[]",
        "a failed load is never an empty ranking: {message}"
    );
}

/// The daemon's loader reaches the filesystem, so it is offloaded: the inventory
/// is assembled on a blocking-pool thread, never on the async worker that is
/// answering the request.
#[tokio::test]
async fn identify_assembles_the_inventory_off_the_request_thread() {
    *LOADER_THREAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    let app = router(thread_recording_inventory);
    let request_thread = std::thread::current().id();

    let (status, json) = get_json(&app, "/identify?query=Tower%20A").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let loader_thread = LOADER_THREAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .expect("the handler ran the inventory loader");
    assert_ne!(
        loader_thread, request_thread,
        "the inventory load runs on the blocking pool, not on the request's thread"
    );
}
