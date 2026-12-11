//! Contract tests for `GET /ethernet_caps`.
//!
//! The data is a JSON advisory file the topology import writes. These tests
//! point the process-wide test config at a temp tree, write that file, and drive
//! the route through `api_routes` — the table the daemon mounts. The row rules
//! themselves are unit-tested beside the handler.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lqos_config::{
    CircuitEthernetMetadata, CircuitEthernetMetadataFile, EthernetCapTargetKind, load_config,
};
use serde_json::{Value, json};
use serial_test::serial;
use std::os::unix::fs::PermissionsExt;
use tower::ServiceExt;

/// The advisory path the handler reads, from the same config the tests seeded.
fn caps_path() -> std::path::PathBuf {
    // The first call also seeds `LQOS_CONFIG`; a test that only touches the
    // corrupt-file arm must not depend on another test running first.
    common::env();
    let config = load_config().expect("the test config loads");
    lqos_config::circuit_ethernet_metadata_path(config.as_ref())
}

/// Writes the advisory file, creating its state directory.
fn write_caps(file: &CircuitEthernetMetadataFile) {
    let path = caps_path();
    std::fs::create_dir_all(path.parent().expect("the caps path has a parent"))
        .expect("create the caps state dir");
    std::fs::write(&path, serde_json::to_vec(file).expect("serialize the advisories"))
        .expect("write the advisories");
}

/// Removes the advisory file: the import has never capped anything.
fn remove_caps() {
    let path = caps_path();
    if path.exists() {
        std::fs::remove_file(&path).expect("remove the advisories");
    }
}

/// One advisory row, auto-capped unless the caller says otherwise.
fn advisory(
    target_kind: EthernetCapTargetKind,
    target_id: &str,
    target_name: &str,
    negotiated_mbps: u64,
    limiting_device: &str,
    limiting_interface: &str,
) -> CircuitEthernetMetadata {
    CircuitEthernetMetadata {
        target_kind: target_kind.clone(),
        target_id: target_id.to_string(),
        target_name: target_name.to_string(),
        circuit_id: target_id.to_string(),
        circuit_name: target_name.to_string(),
        device_ids: vec![format!("dev-{target_id}")],
        source: "test".to_string(),
        negotiated_ethernet_mbps: negotiated_mbps,
        requested_download_mbps: 1000.0,
        requested_upload_mbps: 200.0,
        applied_download_mbps: 94.0,
        applied_upload_mbps: 94.0,
        auto_capped: true,
        limiting_device_name: Some(limiting_device.to_string()),
        limiting_interface_name: Some(limiting_interface.to_string()),
        ..CircuitEthernetMetadata::default()
    }
}

/// The three-row fixture: a 10M circuit, a 100M circuit and a 100M node.
fn sample_caps() -> CircuitEthernetMetadataFile {
    CircuitEthernetMetadataFile {
        circuits: vec![
            advisory(
                EthernetCapTargetKind::Circuit,
                "circ-alpha",
                "Alpha Tower",
                10,
                "Alpha radio",
                "eth1",
            ),
            advisory(
                EthernetCapTargetKind::Circuit,
                "circ-bravo",
                "Bravo Retail",
                100,
                "Bravo switch",
                "eth2",
            ),
            advisory(
                EthernetCapTargetKind::Node,
                "libreqos:test:node:3",
                "Bravo Rooftop AP",
                100,
                "Bravo rooftop radio",
                "eth3",
            ),
        ],
    }
}

/// Writes `ShapedDevices.csv` with the three fixture circuits and a parent node.
fn write_shaped_devices() {
    let header = "Circuit ID,Circuit Name,Device ID,Device Name,Parent Node,Parent Node ID,Anchor Node ID,MAC,IPv4,IPv6,Download Min Mbps,Upload Min Mbps,Download Max Mbps,Upload Max Mbps,Comment,sqm\n";
    let mut csv = String::from(header);
    for (circuit_id, circuit_name) in [
        ("circ-alpha", "Alpha Tower"),
        ("circ-bravo", "Bravo Retail"),
    ] {
        csv.push_str(&format!(
            "{circuit_id},{circuit_name},dev-{circuit_id},device,North Ridge,,,AA:BB:CC:DD:EE:01,10.0.0.1,,10,10,1000,200,,\n"
        ));
    }
    std::fs::write(&common::env().shaped_devices_path, csv)
        .expect("write the shaped-device fixture");
}

/// The API's data mount, as `lqosd` wires it (authentication lives in the host).
fn router() -> axum::Router {
    common::router()
}

async fn get_json(uri: &str) -> (StatusCode, Value) {
    let (status, body) = get_text(uri).await;
    let json = serde_json::from_str(&body).unwrap_or_else(|err| {
        panic!("{uri} answered {status} with a non-JSON body ({err}): {body}")
    });
    (status, json)
}

async fn get_text(uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("build request");
    let response = router().oneshot(request).await.expect("send request");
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

/// Restores a fixture file's mode on drop, so a failing assertion cannot leave
/// the shared `ShapedDevices.csv` unreadable for the next test in this process.
struct ModeGuard {
    path: std::path::PathBuf,
    mode: u32,
}

impl ModeGuard {
    fn new(path: std::path::PathBuf) -> Self {
        let mode = std::fs::metadata(&path)
            .expect("the fixture's metadata")
            .permissions()
            .mode();
        Self { path, mode }
    }

    /// Restores the recorded mode now; `Drop` repeats it for a test that panics
    /// first.
    fn restore(&self) {
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// The default page: every auto-capped row, lowest tier first, with the parent
/// node joined from the shaped devices.
#[tokio::test]
#[serial]
async fn ethernet_caps_lists_every_capped_row_with_its_tier_and_parent() {
    write_shaped_devices();
    write_caps(&sample_caps());

    let (status, json) = get_json("/ethernet_caps").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["total_rows"], 3, "{json}");
    assert_eq!(json["query"]["page"], 0);
    assert_eq!(json["query"]["page_size"], 100);

    let rows = json["rows"].as_array().expect("rows is an array");
    assert_eq!(rows.len(), 3, "{json}");
    // Lowest tier first, then the folded name: Alpha (10M), Bravo Retail
    // (100M), Bravo Rooftop AP (100M).
    assert_eq!(rows[0]["circuit_id"], "circ-alpha");
    assert_eq!(rows[0]["target_kind"], "Circuit");
    assert_eq!(rows[0]["target_name"], "Alpha Tower");
    assert_eq!(rows[0]["parent_node"], "North Ridge");
    assert_eq!(rows[0]["badge"]["tier"], "TenM");
    assert_eq!(rows[0]["badge"]["tier_label"], "10M");
    assert_eq!(rows[0]["badge"]["negotiated_ethernet_mbps"], 10);
    assert_eq!(rows[0]["badge"]["requested_download_mbps"], 1000.0);
    assert_eq!(rows[0]["limiting_device_name"], "Alpha radio");
    assert_eq!(rows[0]["limiting_interface_name"], "eth1");

    assert_eq!(rows[1]["target_id"], "circ-bravo");
    assert_eq!(rows[1]["badge"]["tier"], "HundredM");
    assert_eq!(rows[2]["target_kind"], "Node");
    assert_eq!(rows[2]["target_id"], "libreqos:test:node:3");
    assert_eq!(
        rows[2]["parent_node"], "",
        "a topology node carries no shaped-device parent"
    );
}

/// `tier` filters exactly, `search` matches the documented fields, and paging
/// reports the total before slicing.
#[tokio::test]
#[serial]
async fn ethernet_caps_filters_and_pages() {
    write_shaped_devices();
    write_caps(&sample_caps());

    let (status, json) = get_json("/ethernet_caps?tier=TenM").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["total_rows"], 1);
    assert_eq!(json["rows"][0]["target_id"], "circ-alpha");
    assert_eq!(json["query"]["tier"], "TenM");

    let (status, json) = get_json("/ethernet_caps?tier=HundredM").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["total_rows"], 2, "{json}");

    // The limiting device is one of the searchable fields.
    let (status, json) = get_json("/ethernet_caps?search=switch").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["total_rows"], 1, "{json}");
    assert_eq!(json["rows"][0]["target_id"], "circ-bravo");

    // The tier label is searchable too.
    let (status, json) = get_json("/ethernet_caps?search=10m").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["total_rows"], 1, "{json}");

    // Paging: the total stays whole, the slice is one row.
    let (status, json) = get_json("/ethernet_caps?page=1&page_size=1").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["total_rows"], 3);
    assert_eq!(json["query"]["page"], 1);
    assert_eq!(json["query"]["page_size"], 1);
    assert_eq!(json["rows"].as_array().map(Vec::len), Some(1));
    assert_eq!(json["rows"][0]["target_id"], "circ-bravo");

    // A page past the end is an empty slice, not an error.
    let (status, json) = get_json("/ethernet_caps?page=9").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["total_rows"], 3);
    assert_eq!(json["rows"], json!([]));
}

/// A tier outside the three names is refused with the accepted values named.
#[tokio::test]
#[serial]
async fn ethernet_caps_rejects_an_unknown_tier() {
    write_caps(&sample_caps());

    let (status, body) = get_text("/ethernet_caps?tier=10m").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("TenM, HundredM or GigPlus"),
        "the refusal names the accepted tiers: {body}"
    );
}

/// A re-import is picked up: the parent column is cached, not frozen, so the
/// next request after `ShapedDevices.csv` changes answers the new parent.
#[tokio::test]
#[serial]
async fn ethernet_caps_reads_a_rewritten_shaped_devices() {
    write_shaped_devices();
    write_caps(&sample_caps());

    let (status, json) = get_json("/ethernet_caps").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["rows"][0]["parent_node"], "North Ridge");

    // The import rewrites the file: the parent moves and the bytes change.
    let path = &common::env().shaped_devices_path;
    let csv = std::fs::read_to_string(path).expect("read the shaped-device fixture");
    let rewritten = csv.replacen("North Ridge", "South Ridge", 1) + "# re-imported\n";
    std::fs::write(path, rewritten).expect("rewrite the shaped-device fixture");

    let (status, json) = get_json("/ethernet_caps").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["rows"][0]["parent_node"], "South Ridge",
        "a changed ShapedDevices.csv must be read again: {json}"
    );
}

/// An absent advisory file means nothing was capped: 200 with an empty page.
#[tokio::test]
#[serial]
async fn ethernet_caps_is_empty_when_no_advisory_file_exists() {
    remove_caps();

    let (status, json) = get_json("/ethernet_caps").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["total_rows"], 0);
    assert_eq!(json["rows"], json!([]));
}

/// An advisory file to name, but no `ShapedDevices.csv` to join from: 200 with
/// an empty parent column, never an error and never a lost row.
///
/// This is the entry point's metadata-missing arm at the route level (the file
/// is gone, so the parent column is answered empty without a read). The
/// "advisory loaded first" ordering itself is pinned in the module tests, where
/// the loader's call is observable: the served page is identical under either
/// order, so only the seam can witness it.
#[tokio::test]
#[serial]
async fn ethernet_caps_answers_an_empty_parent_column_without_shaped_devices() {
    write_caps(&sample_caps());
    let csv_path = &common::env().shaped_devices_path;
    if csv_path.exists() {
        std::fs::remove_file(csv_path).expect("remove the shaped-device fixture");
    }

    let (status, json) = get_json("/ethernet_caps").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["total_rows"], 3,
        "the caps rows do not need the CSV: {json}"
    );
    assert_eq!(json["rows"][0]["circuit_id"], "circ-alpha");
    assert_eq!(
        json["rows"][0]["parent_node"], "",
        "a missing ShapedDevices.csv leaves the parent column empty: {json}"
    );

    common::reset_shaped_devices();
}

/// A read failure of `ShapedDevices.csv` is retried on the next request: the
/// empty column is not cached until the file changes identity.
#[tokio::test]
#[serial]
async fn ethernet_caps_retries_an_unreadable_shaped_devices() {
    write_shaped_devices();
    write_caps(&sample_caps());
    let csv_path = common::env().shaped_devices_path.clone();
    // A trailing comment changes the length, so the first request is a definite
    // cache miss regardless of what earlier tests left cached.
    let csv = std::fs::read_to_string(&csv_path).expect("read the shaped-device fixture");
    std::fs::write(&csv_path, csv + "# unreadable-read test\n")
        .expect("rewrite the shaped-device fixture");
    // The mode changes, not the length or the mtime, so both requests below
    // carry the same cache identity.
    let mode_guard = ModeGuard::new(csv_path.clone());
    std::fs::set_permissions(&csv_path, std::fs::Permissions::from_mode(0o000))
        .expect("make the shaped-device fixture unreadable");

    // Root ignores mode bits, so the unreadable premise does not hold there.
    // Detect it from the read itself rather than a uid check (no libc dep): if
    // the file still reads, skip loudly instead of failing at the route.
    if std::fs::read_to_string(&csv_path).is_ok() {
        eprintln!(
            "skipping ethernet_caps_retries_an_unreadable_shaped_devices: \
             mode 000 does not make {} unreadable (running as root?)",
            csv_path.display()
        );
        mode_guard.restore();
        common::reset_shaped_devices();
        return;
    }

    let (status, json) = get_json("/ethernet_caps").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unreadable CSV is not a failed page: {json}"
    );
    assert_eq!(json["total_rows"], 3, "{json}");
    assert_eq!(json["rows"][0]["parent_node"], "", "{json}");

    // The same identity, now readable again.
    mode_guard.restore();

    let (status, json) = get_json("/ethernet_caps").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["rows"][0]["parent_node"], "North Ridge",
        "a fixed CSV is read again without waiting for an mtime change: {json}"
    );

    // Leave the shared fixture as the baseline header-only file.
    common::reset_shaped_devices();
}

/// A file that exists but cannot be parsed is a real failure, never an empty
/// page: the caller must be able to tell "nothing capped" from "cannot read".
#[tokio::test]
#[serial]
async fn ethernet_caps_reports_a_corrupt_advisory_file() {
    let path = caps_path();
    std::fs::create_dir_all(path.parent().expect("the caps path has a parent"))
        .expect("create the caps state dir");
    std::fs::write(&path, b"{ this is not json").expect("write the corrupt advisories");

    let (status, body) = get_text("/ethernet_caps").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body.contains("unable to parse"),
        "the parse failure is reported: {body}"
    );
    assert!(
        body.contains("circuit_ethernet_metadata.json"),
        "the failing path is named: {body}"
    );
}

/// A non-numeric page or size is the extractor's 400, not a silent default.
#[tokio::test]
#[serial]
async fn ethernet_caps_rejects_non_numeric_paging() {
    for uri in [
        "/ethernet_caps?page=abc",
        "/ethernet_caps?page_size=abc",
    ] {
        let (status, body) = get_text(uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    }
}
