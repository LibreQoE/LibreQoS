//! Producer-side UISP device telemetry snapshot for protocol v3.
//!
//! Typed UISP devices are joined with their raw JSON rows by normalized
//! `identification.id`, mapped to the shared serde-only `DeviceTelemetry`
//! contract, filtered to the shaped-device set and submitted through the
//! ordered `DeviceTelemetryBlob` bus path.

use lqos_bus::{
    BusRequest, DEVICE_TELEMETRY_BLOB_CHUNK_BYTES, DEVICE_TELEMETRY_BLOB_MAX_BYTES,
    DEVICE_TELEMETRY_BLOB_MAX_PARTS,
};
use lqos_config::ConfigShapedDevices;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};
use uisp::Device;

#[path = "../../lqosd/src/lts2_sys/protocol_v3/device_telemetry.rs"]
mod shared;
pub(crate) use shared::DeviceTelemetry;

type JsonMap = serde_json::Map<String, Value>;

fn normalize_device_id(id: &str) -> String {
    id.to_lowercase().trim().to_string()
}

fn str_key<'a>(map: &'a JsonMap, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn f64_key(map: &JsonMap, key: &str) -> Option<f64> {
    map.get(key).and_then(Value::as_f64)
}

fn i64_key(map: &JsonMap, key: &str) -> Option<i64> {
    map.get(key).and_then(Value::as_i64)
}

/// The v2 server maps a present null/non-string `vendor` to `"Ubiquiti"` and
/// leaves an absent `vendor` as the default string-table ID (`None` here).
fn extract_vendor(identification: Option<&JsonMap>) -> Option<String> {
    let identification = identification?;
    if !identification.contains_key("vendor") {
        return None;
    }
    match identification.get("vendor") {
        Some(Value::String(value)) => Some(value.clone()),
        _ => Some("Ubiquiti".to_string()),
    }
}

/// Extract the complete endpoint display name and coordinates triple.
///
/// Mirrors the v2 location extractor's field checks: raw type is exactly
/// `endpoint`, the top-level `/id` is a nonblank string, the trimmed
/// identification name is nonempty, and both location coordinates are finite
/// numbers. All three fields are populated together or left absent together.
fn endpoint_location(raw: &Value) -> Option<(String, f64, f64)> {
    if raw
        .pointer("/identification/type")
        .and_then(Value::as_str)
        != Some("endpoint")
    {
        return None;
    }
    let top_level_id = raw.get("id")?.as_str()?;
    if top_level_id.trim().is_empty() {
        return None;
    }
    let name = raw.pointer("/identification/name")?.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let latitude = raw
        .pointer("/description/location/latitude")?
        .as_f64()
        .filter(|value| value.is_finite())?;
    let longitude = raw
        .pointer("/description/location/longitude")?
        .as_f64()
        .filter(|value| value.is_finite())?;
    Some((name.to_string(), latitude, longitude))
}

fn map_device_telemetry(device: &Device, raw: &Value) -> DeviceTelemetry {
    let normalized_id = normalize_device_id(&device.identification.id);
    let identification = raw.get("identification").and_then(Value::as_object);
    let overview = raw.get("overview").and_then(Value::as_object);

    let mut telemetry = DeviceTelemetry {
        device_id: normalized_id,
        role: identification
            .and_then(|map| str_key(map, "role"))
            .map(str::to_string),
        model: identification
            .and_then(|map| str_key(map, "model"))
            .map(str::to_string),
        model_name: identification
            .and_then(|map| str_key(map, "modelName"))
            .map(str::to_string),
        vendor: extract_vendor(identification),
        mode: raw
            .get("mode")
            .and_then(Value::as_str)
            .map(str::to_string),
        firmware_version: identification
            .and_then(|map| str_key(map, "firmwareVersion"))
            .map(str::to_string),
        is_connected: overview
            .and_then(|map| str_key(map, "status"))
            .is_some_and(|status| status == "active"),
        ..DeviceTelemetry::default()
    };

    if let Some(overview) = overview {
        telemetry.uptime_seconds = i64_key(overview, "uptime");
        telemetry.outage_score = f64_key(overview, "outageScore");
        telemetry.cpu_percent = f64_key(overview, "cpu").map(|value| value as f32);
        telemetry.memory_percent = f64_key(overview, "ram").map(|value| value as f32);
        telemetry.temperature_celsius =
            f64_key(overview, "temperature").map(|value| value as f32);
        telemetry.distance_meters = i64_key(overview, "distance").map(|value| value as i32);
        telemetry.channel_width = f64_key(overview, "channelWidth").map(|value| value as f32);
        telemetry.uplink_capacity = i64_key(overview, "uplinkCapacity");
        telemetry.downlink_capacity = i64_key(overview, "downlinkCapacity");
        telemetry.rx_signal = i64_key(overview, "signal");
        if let Some(link_score) = overview.get("linkScore").and_then(Value::as_object) {
            telemetry.link_score = f64_key(link_score, "score").map(|value| value as f32);
            telemetry.link_hint = str_key(link_score, "linkScoreHint").map(str::to_string);
        }
    }

    if let Some(interfaces) = raw.get("interfaces").and_then(Value::as_array) {
        for interface in interfaces {
            let Some(interface) = interface.as_object() else {
                continue;
            };
            if let Some(wireless) = interface.get("wireless").and_then(Value::as_object)
                && let Some(noise_floor) = f64_key(wireless, "noiseFloor")
            {
                telemetry.noise_floor = Some(noise_floor);
            }
            let Some(stations) = interface.get("stations").and_then(Value::as_array) else {
                continue;
            };
            if stations.len() != 1 {
                continue;
            }
            let Some(station) = stations[0].as_object() else {
                continue;
            };
            if let Some(latency) = i64_key(station, "latency") {
                telemetry.wireless_latency = Some(latency);
            }
            // Station signals are reported from the AP point of view and are
            // reversed here (v2 `uisp_device_info.rs` stores the same swap):
            // station rxSignal becomes server tx_signal and vice versa.
            if let Some(rx_signal) = i64_key(station, "rxSignal") {
                telemetry.tx_signal = Some(rx_signal);
            }
            if let Some(tx_signal) = i64_key(station, "txSignal") {
                telemetry.rx_signal = Some(tx_signal);
            }
            if let Some(rx_modulation) = str_key(station, "rxModulation") {
                telemetry.rx_modulation = Some(rx_modulation.to_string());
            }
        }
    }

    if let Some((display_name, latitude, longitude)) = endpoint_location(raw) {
        telemetry.display_name = Some(display_name);
        telemetry.latitude = Some(latitude);
        telemetry.longitude = Some(longitude);
    }

    telemetry
}

/// Join typed devices and raw JSON rows by normalized `identification.id`
/// before the legacy positional dedup. Raw rows may still contain sites
/// excluded from the typed list, so positional alignment must never be
/// assumed.
pub(crate) fn join_device_telemetry_candidates(
    devices: &[Device],
    raw_devices: &[Value],
) -> Vec<DeviceTelemetry> {
    let mut raw_by_id: HashMap<String, &Value> = HashMap::new();
    for raw in raw_devices {
        let Some(raw_id) = raw
            .pointer("/identification/id")
            .and_then(Value::as_str)
        else {
            continue;
        };
        let normalized = normalize_device_id(raw_id);
        raw_by_id.entry(normalized).or_insert(raw);
    }

    let mut candidates = Vec::new();
    for device in devices {
        let typed_normalized = normalize_device_id(&device.identification.id);
        let Some(raw) = raw_by_id.get(&typed_normalized) else {
            continue;
        };
        let Some(raw_id) = raw
            .pointer("/identification/id")
            .and_then(Value::as_str)
        else {
            continue;
        };
        if normalize_device_id(raw_id) != typed_normalized {
            continue;
        }
        candidates.push(map_device_telemetry(device, raw));
    }
    candidates
}

/// Build the deterministic shaped-device snapshot: intersect the candidates
/// with the bundle's generated shaped device IDs (lowercased then trimmed),
/// deduplicate by key (first candidate wins) and sort by key.
pub(crate) fn build_shaped_device_telemetry_snapshot(
    candidates: &[DeviceTelemetry],
    shaped_devices: &ConfigShapedDevices,
) -> Vec<DeviceTelemetry> {
    let shaped_ids: HashSet<String> = shaped_devices
        .devices
        .iter()
        .map(|device| normalize_device_id(&device.device_id))
        .collect();
    let mut by_id: BTreeMap<String, DeviceTelemetry> = BTreeMap::new();
    for candidate in candidates {
        let key = normalize_device_id(&candidate.device_id);
        if !shaped_ids.contains(&key) {
            continue;
        }
        by_id.entry(key.clone()).or_insert_with(|| {
            let mut value = candidate.clone();
            value.device_id = key;
            value
        });
    }
    by_id.into_values().collect()
}

/// Decide whether a poll produces a snapshot to submit. A failed poll emits
/// nothing (`None`); a successful poll always emits, including an empty `[]`.
pub(crate) fn telemetry_snapshot_for_poll(
    poll_shaped_devices: Option<&ConfigShapedDevices>,
    candidates: &[DeviceTelemetry],
) -> Option<Vec<DeviceTelemetry>> {
    poll_shaped_devices.map(|shaped_devices| {
        build_shaped_device_telemetry_snapshot(candidates, shaped_devices)
    })
}

fn next_snapshot_id() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0)
        .max(1)
}

/// Encode one snapshot into ordered bus chunk requests. All chunks share
/// `snapshot_id`; the CBOR vector is split at 128 KiB boundaries.
pub(crate) fn device_telemetry_blob_requests(
    snapshot_id: u64,
    snapshot: &[DeviceTelemetry],
) -> anyhow::Result<Vec<BusRequest>> {
    let bytes = serde_cbor::to_vec(&snapshot)?;
    if bytes.len() > DEVICE_TELEMETRY_BLOB_MAX_BYTES {
        anyhow::bail!(
            "device telemetry snapshot is {} bytes, exceeding the {}-byte bus limit",
            bytes.len(),
            DEVICE_TELEMETRY_BLOB_MAX_BYTES
        );
    }
    let total_parts = bytes
        .chunks(DEVICE_TELEMETRY_BLOB_CHUNK_BYTES)
        .len();
    if total_parts > DEVICE_TELEMETRY_BLOB_MAX_PARTS {
        anyhow::bail!(
            "device telemetry snapshot needs {} chunks, exceeding the {}-chunk bus limit",
            total_parts,
            DEVICE_TELEMETRY_BLOB_MAX_PARTS
        );
    }
    let requests = bytes
        .chunks(DEVICE_TELEMETRY_BLOB_CHUNK_BYTES)
        .enumerate()
        .map(|(part, chunk)| BusRequest::DeviceTelemetryBlob {
            snapshot_id,
            part: part as u32,
            total_parts: total_parts as u32,
            blob: chunk.to_vec(),
        })
        .collect();
    Ok(requests)
}

/// Submit one snapshot to lqosd's dedicated device-telemetry bus path.
pub(crate) async fn submit_device_telemetry_snapshot(
    snapshot: &[DeviceTelemetry],
) -> anyhow::Result<()> {
    let _ = lqos_config::load_config()?;
    let snapshot_id = next_snapshot_id();
    let requests = device_telemetry_blob_requests(snapshot_id, snapshot)?;
    for request in requests {
        lqos_bus::bus_request(vec![request])
            .await
            .map_err(|error| anyhow::anyhow!("Unable to submit device telemetry chunk: {error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lqos_config::{ConfigShapedDevices, ShapedDevice};
    use serde_json::json;

    fn minimal_device(id: &str) -> Device {
        serde_json::from_value(json!({
            "identification": { "id": id }
        }))
        .expect("minimal typed device deserializes")
    }

    fn shaped_with_ids(ids: &[&str]) -> ConfigShapedDevices {
        let mut shaped = ConfigShapedDevices::default();
        shaped.replace_with_new_data(
            ids.iter()
                .map(|id| ShapedDevice {
                    circuit_id: format!("circuit-{id}"),
                    circuit_name: format!("Circuit {id}"),
                    device_id: (*id).to_string(),
                    device_name: format!("Device {id}"),
                    parent_node: "Root".to_string(),
                    parent_node_id: None,
                    anchor_node_id: None,
                    mac: String::new(),
                    ipv4: vec![],
                    ipv6: vec![],
                    download_min_mbps: 1.0,
                    upload_min_mbps: 1.0,
                    download_max_mbps: 10.0,
                    upload_max_mbps: 10.0,
                    comment: String::new(),
                    sqm_override: None,
                    circuit_hash: 0,
                    device_hash: 0,
                    parent_hash: 0,
                })
                .collect(),
        );
        shaped
    }

    #[test]
    fn maps_typed_and_raw_fields_with_v2_numeric_conversions() {
        let device = minimal_device(" ABC-1 ");
        let raw = json!({
            "id": "ABC-1",
            "identification": {
                "id": " ABC-1 ",
                "name": "  Endpoint One  ",
                "type": "endpoint",
                "role": "client",
                "model": "G5",
                "modelName": "Wave",
                "vendor": null,
                "firmwareVersion": "8.7.11"
            },
            "mode": "ptp",
            "overview": {
                "status": "active",
                "uptime": 86400,
                "outageScore": 1.5,
                "cpu": 12.5,
                "ram": 42.25,
                "temperature": 48.5,
                "distance": 1250,
                "channelWidth": 80.0,
                "uplinkCapacity": 1000000000i64,
                "downlinkCapacity": 500000000i64,
                "signal": -70,
                "linkScore": { "score": 0.75, "linkScoreHint": "good" }
            },
            "description": {
                "location": { "latitude": 38.9315217, "longitude": -92.3156245 }
            }
        });
        let telemetry = map_device_telemetry(&device, &raw);
        assert_eq!(telemetry.device_id, "abc-1");
        assert_eq!(telemetry.role.as_deref(), Some("client"));
        assert_eq!(telemetry.model.as_deref(), Some("G5"));
        assert_eq!(telemetry.model_name.as_deref(), Some("Wave"));
        assert_eq!(telemetry.vendor.as_deref(), Some("Ubiquiti"));
        assert_eq!(telemetry.mode.as_deref(), Some("ptp"));
        assert_eq!(telemetry.firmware_version.as_deref(), Some("8.7.11"));
        assert!(telemetry.is_connected);
        assert_eq!(telemetry.uptime_seconds, Some(86400));
        assert_eq!(telemetry.outage_score, Some(1.5));
        assert_eq!(telemetry.cpu_percent, Some(12.5));
        assert_eq!(telemetry.memory_percent, Some(42.25));
        assert_eq!(telemetry.temperature_celsius, Some(48.5));
        assert_eq!(telemetry.distance_meters, Some(1250));
        assert_eq!(telemetry.channel_width, Some(80.0));
        assert_eq!(telemetry.uplink_capacity, Some(1_000_000_000));
        assert_eq!(telemetry.downlink_capacity, Some(500_000_000));
        assert_eq!(telemetry.link_score, Some(0.75));
        assert_eq!(telemetry.link_hint.as_deref(), Some("good"));
        assert_eq!(telemetry.display_name.as_deref(), Some("Endpoint One"));
        assert_eq!(telemetry.latitude, Some(38.9315217));
        assert_eq!(telemetry.longitude, Some(-92.3156245));
    }

    #[test]
    fn missing_fields_stay_none_and_vendor_absence_differs_from_null() {
        let device = minimal_device("dev-1");
        let raw = json!({
            "identification": { "id": "dev-1", "role": "ap" }
        });
        let telemetry = map_device_telemetry(&device, &raw);
        assert_eq!(telemetry.device_id, "dev-1");
        assert_eq!(telemetry.role.as_deref(), Some("ap"));
        assert_eq!(telemetry.vendor, None);
        assert!(!telemetry.is_connected);
        assert_eq!(telemetry.uptime_seconds, None);
        assert_eq!(telemetry.outage_score, None);
        assert_eq!(telemetry.cpu_percent, None);
        assert_eq!(telemetry.memory_percent, None);
        assert_eq!(telemetry.temperature_celsius, None);
        assert_eq!(telemetry.distance_meters, None);
        assert_eq!(telemetry.channel_width, None);
        assert_eq!(telemetry.uplink_capacity, None);
        assert_eq!(telemetry.downlink_capacity, None);
        assert_eq!(telemetry.noise_floor, None);
        assert_eq!(telemetry.wireless_latency, None);
        assert_eq!(telemetry.rx_signal, None);
        assert_eq!(telemetry.tx_signal, None);
        assert_eq!(telemetry.rx_modulation, None);
        assert_eq!(telemetry.link_score, None);
        assert_eq!(telemetry.link_hint, None);
        assert_eq!(telemetry.display_name, None);
        assert_eq!(telemetry.latitude, None);
        assert_eq!(telemetry.longitude, None);

        let null_vendor = json!({
            "identification": { "id": "dev-1", "vendor": null }
        });
        assert_eq!(
            map_device_telemetry(&device, &null_vendor).vendor.as_deref(),
            Some("Ubiquiti")
        );
        let named_vendor = json!({
            "identification": { "id": "dev-1", "vendor": "Other" }
        });
        assert_eq!(
            map_device_telemetry(&device, &named_vendor)
                .vendor
                .as_deref(),
            Some("Other")
        );
    }

    #[test]
    fn joins_typed_and_raw_by_normalized_id_not_position() {
        let typed = vec![minimal_device("Keep-Me"), minimal_device("drop-me")];
        let raw = vec![
            json!({
                "id": "keep-me",
                "identification": { "id": "Keep-Me", "type": "endpoint", "name": "Kept" },
                "description": { "location": { "latitude": 1.25, "longitude": -2.5 } }
            }),
            json!({
                "identification": { "id": "Excluded-Site-Device", "type": "endpoint" }
            }),
            json!({
                "identification": { "id": "drop-me", "role": "ap" }
            }),
        ];
        let candidates = join_device_telemetry_candidates(&typed, &raw);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].device_id, "keep-me");
        assert_eq!(candidates[0].display_name.as_deref(), Some("Kept"));
        assert_eq!(candidates[1].device_id, "drop-me");
        assert_eq!(candidates[1].role.as_deref(), Some("ap"));
    }

    #[test]
    fn single_station_reverses_signals_and_multi_station_keeps_overview_only() {
        let device = minimal_device("station-dev");
        let single_raw = json!({
            "identification": { "id": "station-dev" },
            "overview": { "signal": -70 },
            "interfaces": [
                {
                    "wireless": { "noiseFloor": -96 },
                    "stations": [{
                        "latency": 7,
                        "rxSignal": -61,
                        "txSignal": -64,
                        "rxModulation": "256QAM"
                    }]
                }
            ]
        });
        let single = map_device_telemetry(&device, &single_raw);
        assert_eq!(single.rx_signal, Some(-64));
        assert_eq!(single.tx_signal, Some(-61));
        assert_eq!(single.wireless_latency, Some(7));
        assert_eq!(single.rx_modulation.as_deref(), Some("256QAM"));
        assert_eq!(single.noise_floor, Some(-96.0));

        let multi_raw = json!({
            "identification": { "id": "station-dev" },
            "overview": { "signal": -70 },
            "interfaces": [
                {
                    "wireless": { "noiseFloor": -95 },
                    "stations": [
                        { "latency": 3, "rxSignal": -50, "txSignal": -51, "rxModulation": "QAM" },
                        { "latency": 4, "rxSignal": -60, "txSignal": -61, "rxModulation": "QAM" }
                    ]
                }
            ]
        });
        let multi = map_device_telemetry(&device, &multi_raw);
        assert_eq!(multi.rx_signal, Some(-70), "overview signal survives");
        assert_eq!(multi.tx_signal, None);
        assert_eq!(multi.wireless_latency, None);
        assert_eq!(multi.rx_modulation, None);
        assert_eq!(multi.noise_floor, Some(-95.0), "noise floor is independent");
    }

    #[test]
    fn endpoint_location_requires_every_valid_component_together() {
        let device = minimal_device("endpoint-1");
        let valid = json!({
            "id": "Endpoint-Top-Id",
            "identification": {
                "id": "endpoint-1",
                "type": "endpoint",
                "name": "  Customer Home  "
            },
            "description": {
                "location": { "latitude": 38.9315217123456, "longitude": -92.3156245987654 }
            }
        });
        let telemetry = map_device_telemetry(&device, &valid);
        assert_eq!(telemetry.display_name.as_deref(), Some("Customer Home"));
        assert_eq!(telemetry.latitude, Some(38.9315217123456));
        assert_eq!(telemetry.longitude, Some(-92.3156245987654));

        let invalid_cases = [
            json!({
                "id": "top",
                "identification": { "id": "endpoint-1", "type": "site", "name": "N" },
                "description": { "location": { "latitude": 1.0, "longitude": 2.0 } }
            }),
            json!({
                "identification": { "id": "endpoint-1", "type": "endpoint", "name": "N" },
                "description": { "location": { "latitude": 1.0, "longitude": 2.0 } }
            }),
            json!({
                "id": "   ",
                "identification": { "id": "endpoint-1", "type": "endpoint", "name": "N" },
                "description": { "location": { "latitude": 1.0, "longitude": 2.0 } }
            }),
            json!({
                "id": "top",
                "identification": { "id": "endpoint-1", "type": "endpoint", "name": "   " },
                "description": { "location": { "latitude": 1.0, "longitude": 2.0 } }
            }),
            json!({
                "id": "top",
                "identification": { "id": "endpoint-1", "type": "endpoint", "name": "N" },
                "description": { "location": { "latitude": 1.0 } }
            }),
            json!({
                "id": "top",
                "identification": { "id": "endpoint-1", "type": "endpoint", "name": "N" },
                "description": { "location": { "latitude": "1.0", "longitude": 2.0 } }
            }),
        ];
        for raw in invalid_cases {
            let telemetry = map_device_telemetry(&device, &raw);
            assert_eq!(telemetry.display_name, None, "case: {raw}");
            assert_eq!(telemetry.latitude, None, "case: {raw}");
            assert_eq!(telemetry.longitude, None, "case: {raw}");
        }
        // Role alone is never substituted for the identification type.
        let role_endpoint = json!({
            "id": "top",
            "identification": { "id": "endpoint-1", "role": "endpoint", "name": "N" },
            "description": { "location": { "latitude": 1.0, "longitude": 2.0 } }
        });
        assert_eq!(map_device_telemetry(&device, &role_endpoint).latitude, None);
    }

    #[test]
    fn shaped_filter_dedups_and_sorts_deterministically() {
        let candidates = vec![
            DeviceTelemetry {
                device_id: "DEV-B".to_string(),
                ..DeviceTelemetry::default()
            },
            DeviceTelemetry {
                device_id: "unshaped".to_string(),
                ..DeviceTelemetry::default()
            },
            DeviceTelemetry {
                device_id: " Dev-A ".to_string(),
                ..DeviceTelemetry::default()
            },
            DeviceTelemetry {
                device_id: "dev-b".to_string(),
                role: Some("duplicate".to_string()),
                ..DeviceTelemetry::default()
            },
        ];
        let shaped = shaped_with_ids(&[" DEV-B ", "dev-a"]);
        let snapshot = build_shaped_device_telemetry_snapshot(&candidates, &shaped);
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].device_id, "dev-a");
        assert_eq!(snapshot[1].device_id, "dev-b");
        assert_eq!(snapshot[1].role, None, "first duplicate candidate wins");
    }

    #[test]
    fn failed_poll_sends_nothing_and_successful_empty_poll_sends_empty_snapshot() {
        let candidates = Vec::new();
        assert_eq!(
            telemetry_snapshot_for_poll(None, &candidates),
            None,
            "failed poll emits nothing"
        );
        let empty_shaped = ConfigShapedDevices::default();
        assert_eq!(
            telemetry_snapshot_for_poll(Some(&empty_shaped), &candidates),
            Some(Vec::new()),
            "successful empty poll emits []"
        );
    }

    #[test]
    fn blob_requests_chunk_at_128kb_and_round_trip_empty_and_large() {
        let empty_requests = device_telemetry_blob_requests(9, &[]).expect("empty snapshot encodes");
        assert_eq!(empty_requests.len(), 1);
        let mut bytes = Vec::new();
        for request in &empty_requests {
            let BusRequest::DeviceTelemetryBlob {
                snapshot_id,
                part,
                total_parts,
                blob,
            } = request
            else {
                panic!("expected DeviceTelemetryBlob");
            };
            assert_eq!((*snapshot_id, *part, *total_parts), (9, 0, 1));
            bytes.extend_from_slice(blob);
        }
        let decoded: Vec<DeviceTelemetry> =
            serde_cbor::from_slice(&bytes).expect("empty snapshot decodes");
        assert!(decoded.is_empty());

        let big_snapshot = vec![
            DeviceTelemetry {
                device_id: "x".repeat(40_000),
                ..DeviceTelemetry::default()
            },
            DeviceTelemetry {
                device_id: "y".repeat(40_000),
                ..DeviceTelemetry::default()
            },
            DeviceTelemetry {
                device_id: "z".repeat(40_000),
                ..DeviceTelemetry::default()
            },
            DeviceTelemetry {
                device_id: "w".repeat(40_000),
                ..DeviceTelemetry::default()
            },
        ];
        let requests =
            device_telemetry_blob_requests(42, &big_snapshot).expect("large snapshot chunks");
        assert!(requests.len() > 1);
        let total = requests.len() as u32;
        let mut rebuilt = Vec::new();
        for (index, request) in requests.iter().enumerate() {
            let BusRequest::DeviceTelemetryBlob {
                snapshot_id,
                part,
                total_parts,
                blob,
            } = request
            else {
                panic!("expected DeviceTelemetryBlob");
            };
            assert_eq!(*snapshot_id, 42);
            assert_eq!(*part, index as u32);
            assert_eq!(*total_parts, total);
            assert!(blob.len() <= DEVICE_TELEMETRY_BLOB_CHUNK_BYTES);
            rebuilt.extend_from_slice(blob);
        }
        let decoded: Vec<DeviceTelemetry> =
            serde_cbor::from_slice(&rebuilt).expect("chunks reassemble");
        assert_eq!(decoded.len(), big_snapshot.len());
        assert_eq!(decoded[0].device_id, big_snapshot[0].device_id);
    }
}
