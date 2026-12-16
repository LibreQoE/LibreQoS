//! Shared Insight ingest protocol v3 wire module.
//!
//! This tree is canonical in the shaper repo and copied byte-identically to
//! `lts2/rust/lts2_server/helpers/ingest_common/src/protocol_v3/` by
//! `scripts/sync_protocol_v3.sh`. [`DIGEST`] pins `mod.rs` + `wire.rs`.
//!
//! `wire.rs` and the tests below import the shared v2 row types through a
//! host-provided `wire_rows` alias (`super::super::wire_rows`) because the
//! same tree is compiled in two hosts: the shaper exposes
//! `lts2_sys::shared_types as wire_rows`, while lts2 exposes
//! `crate as wire_rows` in `ingest_common`. Any host embedding this tree must
//! keep that alias in its parent module; it is intentionally outside the
//! synced files.
//!
//! All existing v2 families are mandatory baseline support. Every protocol v3
//! connection carries every populated family without per-family negotiation:
//! each optional family is identified by its field name on [`wire::Session`],
//! absent data is omitted, and old servers ignore unknown future fields.

pub mod device_telemetry;
pub mod wire;
pub use device_telemetry::DeviceTelemetry;
pub use wire::*;

/// Leading payload byte identifying a v3 session.
pub const WIRE_VERSION_V3: u8 = 3;
/// Maximum inflated v3 session payload size in bytes, including the leading
/// [`WIRE_VERSION_V3`] byte.
pub const MAX_SESSION_BYTES: usize = 4 * 1024 * 1024;
/// Lowercase SHA-256 of `mod.rs` (with this 64-hex literal replaced by 64 ASCII
/// zeros) followed by the raw bytes of `wire.rs` and `device_telemetry.rs`.
pub const DIGEST: &str = "64850c167767d0b78b55e2e95c8782e6d32bebbaf07d62a5c86a6883b750e6df";

#[cfg(test)]
pub(crate) mod fixture_data {
    use serde::Serialize;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    pub(crate) const LICENSE_KEY: &str = "12345678-1234-5678-9abc-def012345678";
    pub(crate) const NODE_ID: &str = "node-p1a";
    pub(crate) const NODE_NAME: &str = "P1A Fixture Node";
    pub(crate) const TICK: u64 = 1_700_000_000;

    pub(crate) fn license_key() -> Uuid {
        Uuid::parse_str(LICENSE_KEY).expect("fixed fixture UUID")
    }

    #[derive(Serialize)]
    struct FixtureDevice {
        device_id: String,
        device_name: String,
        device_hash: i64,
        mac: String,
        ipv4: Vec<([u8; 4], u8)>,
        ipv6: Vec<([u8; 16], u8)>,
        comment: String,
    }

    #[derive(Serialize)]
    struct FixtureCircuit {
        circuit_id: String,
        circuit_name: String,
        circuit_hash: i64,
        download_min_mbps: u32,
        upload_min_mbps: u32,
        download_max_mbps: u32,
        upload_max_mbps: u32,
        download_min_mbps_exact: Option<f32>,
        upload_min_mbps_exact: Option<f32>,
        download_max_mbps_exact: Option<f32>,
        upload_max_mbps_exact: Option<f32>,
        parent_node: i64,
        parent_node_name: Option<String>,
        devices: Vec<FixtureDevice>,
    }

    /// Valid CBOR `Vec<Lts2Circuit>` blob bytes, deterministic (no maps).
    pub(crate) fn shaped_devices_blob() -> Vec<u8> {
        let circuit = FixtureCircuit {
            circuit_id: "circuit-p1a".to_string(),
            circuit_name: "P1A Fixture Circuit".to_string(),
            circuit_hash: 1001,
            download_min_mbps: 50,
            upload_min_mbps: 10,
            download_max_mbps: 100,
            upload_max_mbps: 20,
            download_min_mbps_exact: Some(50.5),
            upload_min_mbps_exact: Some(10.25),
            download_max_mbps_exact: Some(100.0),
            upload_max_mbps_exact: Some(20.5),
            parent_node: 2001,
            parent_node_name: Some("Fixture Site".to_string()),
            devices: vec![FixtureDevice {
                device_id: "device-p1a".to_string(),
                device_name: "P1A Fixture Device".to_string(),
                device_hash: 3001,
                mac: "02:00:00:00:00:01".to_string(),
                ipv4: vec![([192, 0, 2, 10], 24)],
                ipv6: vec![],
                comment: "fixture device".to_string(),
            }],
        };
        serde_cbor::to_vec(&vec![circuit]).expect("fixture shaped devices blob encodes")
    }

    #[derive(Serialize)]
    struct FixtureNetNode {
        name: String,
        site_hash: i64,
        site_type: Option<String>,
        latitude: Option<f64>,
        longitude: Option<f64>,
        download_bandwidth_mbps: u32,
        upload_bandwidth_mbps: u32,
        children: Vec<FixtureNetNode>,
    }

    /// Valid CBOR `Vec<Lts2NetJs>` blob bytes, deterministic (no maps).
    pub(crate) fn network_tree_blob() -> Vec<u8> {
        let root = FixtureNetNode {
            name: "Fixture Site".to_string(),
            site_hash: 2001,
            site_type: Some("site".to_string()),
            latitude: Some(41.5),
            longitude: Some(-93.5),
            download_bandwidth_mbps: 1000,
            upload_bandwidth_mbps: 200,
            children: vec![],
        };
        serde_cbor::to_vec(&vec![root]).expect("fixture network tree blob encodes")
    }

    #[derive(Serialize)]
    struct FixtureBlackboard {
        system: BTreeMap<String, String>,
        sites: BTreeMap<String, String>,
        circuits: BTreeMap<String, String>,
        devices: BTreeMap<String, String>,
        blobs: BTreeMap<String, Vec<u8>>,
    }

    /// CBOR `Blackboard` bytes built from ordered maps with fixed literal
    /// inner values (no randomized `HashMap` iteration).
    pub(crate) fn blackboard_cbor() -> Vec<u8> {
        let mut system = BTreeMap::new();
        system.insert("version".to_string(), "fixture-1".to_string());
        let mut sites = BTreeMap::new();
        sites.insert(
            "site:2001".to_string(),
            r#"{"name":"Fixture Site"}"#.to_string(),
        );
        let mut circuits = BTreeMap::new();
        circuits.insert(
            "circuit:1001".to_string(),
            r#"{"name":"P1A Fixture Circuit"}"#.to_string(),
        );
        let mut devices = BTreeMap::new();
        devices.insert(
            "uisp-1".to_string(),
            r#"{"identification":{"id":"uisp-0001","name":"UISP Test Gateway","role":"gateway"},"overview":{"cpu":12.5,"uptime":3600},"interfaces":[]}"#
                .to_string(),
        );
        let mut blobs = BTreeMap::new();
        blobs.insert("uisp_devices".to_string(), b"fixture-uisp-devices".to_vec());
        let board = FixtureBlackboard {
            system,
            sites,
            circuits,
            devices,
            blobs,
        };
        serde_cbor::to_vec(&board).expect("fixture blackboard encodes")
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire_rows::IngestSession;
    use super::super::wire_rows::{
        CircuitCakeDrops, CircuitCakeMarks, CircuitRetransmits, CircuitRtt, CircuitThroughput,
        FlowCount, OneWayFlow, ShaperThroughput, ShaperUtilization, SiteCakeDrops, SiteCakeMarks,
        SiteRetransmits, SiteRtt, SiteThroughput, TwoWayFlow,
    };
    use super::device_telemetry::DeviceTelemetry;
    use super::fixture_data;
    use super::wire::{
        ActiveCircuit, BlobRow, CakeTin, CircuitRttV3, DeviceCount, Direction, DnsLatency,
        DnsResolver, DnsScope, ImpactCongestion, ImpactKpi, ImpactQoo, ImpactStormguard, ImpactTin,
        Session, ShaperThroughputV3, SiteRttV3, TwoWayFlowV3,
    };
    use super::{DIGEST, MAX_SESSION_BYTES, WIRE_VERSION_V3};
    use serde_cbor::Value;
    use sha2::{Digest as _, Sha256};

    const V2_FIXTURE: &[u8] = include_bytes!("fixtures/v2-3.0.18.cbor");
    const V3_EXISTING_FIXTURE: &[u8] = include_bytes!("fixtures/v3-existing.cbor");
    const V3_ALL_FIXTURE: &[u8] = include_bytes!("fixtures/v3-all.cbor");
    const V3_P2_DEVICE_TELEMETRY_FIXTURE: &[u8] =
        include_bytes!("fixtures/v3-p2-device-telemetry.cbor");
    const V3_P3_FIXTURE: &[u8] = include_bytes!("fixtures/v3-p3.cbor");
    const V3_P4_IMPACT_KPI_FIXTURE: &[u8] = include_bytes!("fixtures/v3-p4-impact-kpi.cbor");
    const V3_P4_DNS_LATENCY_FIXTURE: &[u8] = include_bytes!("fixtures/v3-p4-dns-latency.cbor");
    const V3_P4_CAKE_TIN_FIXTURE: &[u8] = include_bytes!("fixtures/v3-p4-cake-tin.cbor");
    // Frozen v2 fixture provenance: shaper 3.0.18 at revision
    // b060340bb0722fb40bd3460f95f2a3ca1bd6bb99.
    const FROZEN_V2_SHA256: &str =
        "07d523b4b596f4b13295b4159c45b156d1b1456f3bcefee64837d60db97aea85";
    // Old v3 fixtures predate the P3/P4 transport work and must stay
    // byte-identical: new fields may only appear in new fixtures.
    const V3_EXISTING_SHA256: &str =
        "28fe98593c59e75639cb604e4d588d72ab67f8d271881bcb9565a804e47bff75";
    const V3_ALL_SHA256: &str = "f7ed19d2244f310160c8efc29d95672ca34f92e5a97f9716f9d8bbb58cc7647f";
    const V3_P2_DEVICE_TELEMETRY_SHA256: &str =
        "dd9977a503eb1c335265d78f57c6e9ecdfcac46df3001ef87011874835196048";

    fn expected_existing_session() -> Session {
        let tick = fixture_data::TICK;
        Session {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            shaper_throughput: vec![ShaperThroughputV3 {
                tick,
                bytes_per_second_down: 125_000,
                bytes_per_second_up: 45_000,
                shaped_bytes_per_second_down: 100_000,
                shaped_bytes_per_second_up: 40_000,
                packets_down: 1_200,
                packets_up: 900,
                tcp_packets_down: 800,
                tcp_packets_up: 600,
                udp_packets_down: 300,
                udp_packets_up: 250,
                icmp_packets_down: 20,
                icmp_packets_up: 10,
                max_rtt: Some(18.5),
                min_rtt: Some(4.25),
                median_rtt: Some(9.75),
                tcp_retransmits_down: 3,
                tcp_retransmits_up: 2,
                cake_marks_down: 7,
                cake_marks_up: 5,
                cake_drops_down: 4,
                cake_drops_up: 1,
                p95_rtt: None,
            }],
            shaped_devices: vec![BlobRow {
                tick,
                blob: fixture_data::shaped_devices_blob().into(),
            }],
            network_tree: vec![BlobRow {
                tick,
                blob: fixture_data::network_tree_blob().into(),
            }],
            circuit_throughput: vec![CircuitThroughput {
                timestamp: tick,
                circuit_hash: 1001,
                download_bytes: 900_000,
                upload_bytes: 120_000,
                packets_down: 800,
                packets_up: 500,
                tcp_packets_down: 600,
                tcp_packets_up: 400,
                udp_packets_down: 150,
                udp_packets_up: 90,
                icmp_packets_down: 50,
                icmp_packets_up: 10,
            }],
            circuit_retransmits: vec![CircuitRetransmits {
                timestamp: tick,
                circuit_hash: 1001,
                tcp_retransmits_down: 11,
                tcp_retransmits_up: 4,
            }],
            circuit_rtt: vec![CircuitRttV3 {
                timestamp: tick,
                circuit_hash: 1001,
                median_rtt: 14.5,
                p95_rtt: None,
            }],
            circuit_cake_drops: vec![CircuitCakeDrops {
                timestamp: tick,
                circuit_hash: 1001,
                cake_drops_down: 3,
                cake_drops_up: 2,
            }],
            circuit_cake_marks: vec![CircuitCakeMarks {
                timestamp: tick,
                circuit_hash: 1001,
                cake_marks_down: 6,
                cake_marks_up: 5,
            }],
            site_cake_drops: vec![SiteCakeDrops {
                timestamp: tick,
                site_hash: 2001,
                cake_drops_down: 8,
                cake_drops_up: 7,
            }],
            site_cake_marks: vec![SiteCakeMarks {
                timestamp: tick,
                site_hash: 2001,
                cake_marks_down: 12,
                cake_marks_up: 10,
            }],
            site_retransmits: vec![SiteRetransmits {
                timestamp: tick,
                site_hash: 2001,
                tcp_retransmits_down: 21,
                tcp_retransmits_up: 8,
            }],
            site_rtt: vec![SiteRttV3 {
                timestamp: tick,
                site_hash: 2001,
                median_rtt: 22.25,
                p95_rtt: None,
            }],
            site_throughput: vec![SiteThroughput {
                timestamp: tick,
                site_hash: 2001,
                download_bytes: 1_200_000,
                upload_bytes: 300_000,
                packets_down: 1_000,
                packets_up: 700,
                packets_tcp_down: 700,
                packets_tcp_up: 500,
                packets_udp_down: 200,
                packets_udp_up: 150,
                packets_icmp_down: 60,
                packets_icmp_up: 25,
            }],
            shaper_utilization: Some(vec![ShaperUtilization {
                tick,
                average_cpu: 23.5,
                peak_cpu: 61.25,
                memory_percent: 42.75,
            }]),
            one_way_flows: Some(vec![OneWayFlow {
                start_time: tick,
                end_time: tick + 15,
                local_ip: "192.0.2.10".parse().expect("valid fixture IP address"),
                remote_ip: "198.51.100.20".parse().expect("valid fixture IP address"),
                protocol: 17,
                dst_port: 53,
                src_port: 40001,
                bytes: 512,
                circuit_hash: 1001,
            }]),
            two_way_flows: Some(vec![TwoWayFlowV3 {
                start_time: tick,
                end_time: tick + 10,
                local_ip: "192.0.2.10".parse().expect("valid fixture IP address"),
                remote_ip: "198.51.100.20".parse().expect("valid fixture IP address"),
                protocol: 6,
                dst_port: 443,
                src_port: 40002,
                bytes_down: 1_500_000,
                bytes_up: 250_000,
                retransmit_times_down: vec![1_000, 2_000, 3_000],
                retransmit_times_up: vec![500, 1_500],
                rtt: [12_000.0, 15_000.0],
                circuit_hash: 1001,
                packets_down: Some(1_200),
                packets_up: Some(300),
                retransmit_count_down: None,
                retransmit_count_up: None,
            }]),
            allowed_ips: Some(vec!["10.0.0.0/8".to_string(), "192.168.0.0/16".to_string()]),
            ignored_ips: None,
            blackboard_json: Some(fixture_data::blackboard_cbor().into()),
            flow_count: Some(vec![FlowCount {
                timestamp: tick,
                count: 321,
            }]),
            device_count: None,
            device_telemetry: None,
            active_circuit_hashes: None,
            impact_kpi: None,
            dns_latency: None,
            cake_tin: None,
        }
    }

    fn expected_all_session() -> Session {
        let mut session = expected_existing_session();
        session.ignored_ips = Some(vec!["172.16.0.0/12".to_string()]);
        session.device_count = Some(vec![
            DeviceCount {
                timestamp: fixture_data::TICK + 60,
                count: 15,
            },
            DeviceCount {
                timestamp: fixture_data::TICK,
                count: 14,
            },
        ]);
        session
    }

    fn expected_p2_device_telemetry() -> Vec<DeviceTelemetry> {
        vec![
            DeviceTelemetry {
                device_id: "device-p2a".to_string(),
                role: Some("client".to_string()),
                model: Some("G5".to_string()),
                model_name: Some("Wave".to_string()),
                vendor: Some("Ubiquiti".to_string()),
                mode: Some("ptp".to_string()),
                firmware_version: Some("8.7.11".to_string()),
                is_connected: true,
                uptime_seconds: Some(86_400),
                outage_score: Some(1.5),
                cpu_percent: Some(12.5),
                memory_percent: Some(42.25),
                temperature_celsius: Some(48.5),
                distance_meters: Some(1_250),
                channel_width: Some(80.0),
                uplink_capacity: Some(1_000_000_000),
                downlink_capacity: Some(500_000_000),
                noise_floor: Some(-96.0),
                wireless_latency: Some(7),
                rx_signal: Some(-61),
                tx_signal: Some(-64),
                rx_modulation: Some("256QAM".to_string()),
                link_score: Some(0.75),
                link_hint: Some("good".to_string()),
                display_name: Some("P2 Endpoint".to_string()),
                latitude: Some(38.9315217),
                longitude: Some(-92.3156245),
            },
            DeviceTelemetry {
                device_id: "device-p2b".to_string(),
                is_connected: false,
                ..DeviceTelemetry::default()
            },
        ]
    }

    fn hex_lower(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    #[test]
    fn wire_constants_are_pinned() {
        assert_eq!(WIRE_VERSION_V3, 3);
        assert_eq!(MAX_SESSION_BYTES, 4 * 1024 * 1024);
        assert_eq!(DIGEST.len(), 64);
        assert!(
            DIGEST
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "DIGEST must be lowercase hex"
        );
    }

    #[test]
    fn digest_matches_module_sources() {
        let mod_src = include_bytes!("mod.rs");
        let wire_src = include_bytes!("wire.rs");
        let device_telemetry_src = include_bytes!("device_telemetry.rs");
        let marker = b"pub const DIGEST: &str = \"";
        let start = mod_src
            .windows(marker.len())
            .position(|window| window == marker)
            .expect("DIGEST literal present in mod.rs")
            + marker.len();
        let mut edited = mod_src.to_vec();
        assert_eq!(edited[start + 64], b'"');
        edited[start..start + 64].fill(b'0');

        let mut hasher = Sha256::new();
        hasher.update(&edited);
        hasher.update(wire_src);
        hasher.update(device_telemetry_src);
        assert_eq!(hex_lower(&hasher.finalize()), DIGEST);
    }

    #[test]
    fn frozen_v2_fixture_is_pinned_and_replays() {
        let mut hasher = Sha256::new();
        hasher.update(V2_FIXTURE);
        assert_eq!(hex_lower(&hasher.finalize()), FROZEN_V2_SHA256);
        assert_ne!(
            V2_FIXTURE.first().copied(),
            Some(WIRE_VERSION_V3),
            "v2 payload starts with a CBOR map header, never the v3 version byte"
        );
        let decoded: IngestSession =
            serde_cbor::from_slice(V2_FIXTURE).expect("frozen v2 fixture decodes");
        assert_eq!(decoded.license_key, fixture_data::license_key());
        assert_eq!(decoded.node_id, fixture_data::NODE_ID);
        assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
        assert_eq!(decoded.shaper_throughput.len(), 1);
        assert_eq!(decoded.shaped_devices.len(), 1);
        assert_eq!(decoded.two_way_flows.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn frozen_v3_fixtures_are_byte_identical() {
        for (name, fixture, expected) in [
            ("v3-existing", V3_EXISTING_FIXTURE, V3_EXISTING_SHA256),
            ("v3-all", V3_ALL_FIXTURE, V3_ALL_SHA256),
            (
                "v3-p2-device-telemetry",
                V3_P2_DEVICE_TELEMETRY_FIXTURE,
                V3_P2_DEVICE_TELEMETRY_SHA256,
            ),
        ] {
            let mut hasher = Sha256::new();
            hasher.update(fixture);
            assert_eq!(
                hex_lower(&hasher.finalize()),
                expected,
                "{name} fixture changed; old v3 fixtures must stay byte-identical"
            );
        }
    }

    fn assert_byte_strings(fixture: &[u8]) {
        let value: Value = serde_cbor::from_slice(fixture).expect("fixture is valid CBOR");
        let Value::Map(map) = value else {
            panic!("session payload must be a CBOR map");
        };
        let field = |name: &str| {
            map.get(&Value::Text(name.to_string()))
                .unwrap_or_else(|| panic!("missing fixture field {name}"))
        };
        for list_name in ["shaped_devices", "network_tree"] {
            let Value::Array(rows) = field(list_name) else {
                panic!("{list_name} must be an array");
            };
            assert!(!rows.is_empty(), "{list_name} must be nonempty");
            for row in rows {
                let Value::Map(row_map) = row else {
                    panic!("{list_name} row must be a map");
                };
                let blob = row_map
                    .get(&Value::Text("blob".to_string()))
                    .expect("blob row has a blob field");
                assert!(
                    matches!(blob, Value::Bytes(_)),
                    "{list_name}.blob must be a CBOR byte string, got {blob:?}"
                );
            }
        }
        assert!(
            matches!(field("blackboard_json"), Value::Bytes(_)),
            "blackboard_json must be a CBOR byte string"
        );
    }

    fn assert_existing_rows_nonempty(session: &Session) {
        assert_eq!(session.shaper_throughput.len(), 1);
        assert_eq!(session.shaped_devices.len(), 1);
        assert_eq!(session.network_tree.len(), 1);
        assert_eq!(session.circuit_throughput.len(), 1);
        assert_eq!(session.circuit_retransmits.len(), 1);
        assert_eq!(session.circuit_rtt.len(), 1);
        assert_eq!(session.circuit_cake_drops.len(), 1);
        assert_eq!(session.circuit_cake_marks.len(), 1);
        assert_eq!(session.site_cake_drops.len(), 1);
        assert_eq!(session.site_cake_marks.len(), 1);
        assert_eq!(session.site_retransmits.len(), 1);
        assert_eq!(session.site_rtt.len(), 1);
        assert_eq!(session.site_throughput.len(), 1);
        assert_eq!(session.shaper_utilization.as_ref().map(Vec::len), Some(1));
        assert_eq!(session.one_way_flows.as_ref().map(Vec::len), Some(1));
        let two_way = session.two_way_flows.as_ref().expect("two-way flows");
        assert_eq!(two_way.len(), 1);
        assert_eq!(two_way[0].retransmit_times_down, vec![1_000, 2_000, 3_000]);
        assert_eq!(two_way[0].retransmit_times_up, vec![500, 1_500]);
        assert_eq!(session.allowed_ips.as_ref().map(Vec::len), Some(2));
        let board = session
            .blackboard_json
            .as_ref()
            .expect("blackboard present");
        assert!(!board.is_empty());
        assert_eq!(session.flow_count.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn v3_existing_fixture_decodes_to_expected_session() {
        let decoded: Session =
            serde_cbor::from_slice(V3_EXISTING_FIXTURE).expect("golden v3 existing decodes");
        assert_eq!(decoded.license_key, fixture_data::license_key());
        assert_eq!(decoded.node_id, fixture_data::NODE_ID);
        assert_eq!(decoded.node_name, fixture_data::NODE_NAME);
        assert_existing_rows_nonempty(&decoded);
        assert_eq!(decoded.shaper_throughput[0].bytes_per_second_down, 125_000);
        assert_eq!(decoded.shaper_throughput[0].median_rtt, Some(9.75));
        assert_eq!(
            decoded.shaped_devices[0].blob.as_slice(),
            fixture_data::shaped_devices_blob().as_slice()
        );
        assert_eq!(
            decoded.network_tree[0].blob.as_slice(),
            fixture_data::network_tree_blob().as_slice()
        );
        assert_eq!(
            decoded
                .blackboard_json
                .as_ref()
                .expect("blackboard")
                .as_slice(),
            fixture_data::blackboard_cbor().as_slice()
        );
        assert!(decoded.ignored_ips.is_none());
        assert!(decoded.device_count.is_none());
        assert!(decoded.device_telemetry.is_none());
        assert_byte_strings(V3_EXISTING_FIXTURE);
        assert_ne!(V3_EXISTING_FIXTURE.first().copied(), Some(WIRE_VERSION_V3));
        assert_eq!(
            serde_cbor::to_vec(&decoded).expect("decoded re-encodes"),
            serde_cbor::to_vec(&expected_existing_session()).expect("expected encodes"),
        );
    }

    #[test]
    fn v3_all_fixture_decodes_every_row_including_device_count() {
        let decoded: Session =
            serde_cbor::from_slice(V3_ALL_FIXTURE).expect("golden v3 all decodes");
        assert_existing_rows_nonempty(&decoded);
        assert_eq!(decoded.ignored_ips, Some(vec!["172.16.0.0/12".to_string()]));
        let device_count = decoded.device_count.as_ref().expect("device_count present");
        assert_eq!(device_count.len(), 2);
        // Order is preserved as emitted (not sorted): newer tick first.
        assert_eq!(device_count[0].timestamp, fixture_data::TICK + 60);
        assert_eq!(device_count[0].count, 15);
        assert_eq!(device_count[1].timestamp, fixture_data::TICK);
        assert_eq!(device_count[1].count, 14);
        assert_byte_strings(V3_ALL_FIXTURE);
        assert_ne!(V3_ALL_FIXTURE.first().copied(), Some(WIRE_VERSION_V3));
        assert_eq!(
            serde_cbor::to_vec(&decoded).expect("decoded re-encodes"),
            serde_cbor::to_vec(&expected_all_session()).expect("expected encodes"),
        );
    }

    #[test]
    fn v3_p2_prefixed_golden_includes_missing_and_populated_device_telemetry() {
        assert_eq!(
            V3_P2_DEVICE_TELEMETRY_FIXTURE.first().copied(),
            Some(WIRE_VERSION_V3),
            "P2 golden carries the v3 payload prefix"
        );
        let decoded: Session = serde_cbor::from_slice(&V3_P2_DEVICE_TELEMETRY_FIXTURE[1..])
            .expect("prefixed P2 golden decodes");
        let telemetry = decoded
            .device_telemetry
            .as_ref()
            .expect("populated P2 golden has device_telemetry");
        assert_eq!(telemetry, &expected_p2_device_telemetry());
        assert!(telemetry[0].uptime_seconds.is_some());
        assert!(telemetry[1].uptime_seconds.is_none());
        assert_eq!(
            serde_cbor::to_vec(&decoded).expect("decoded re-encodes"),
            V3_P2_DEVICE_TELEMETRY_FIXTURE[1..]
        );

        // The P1 golden omits the family entirely; missing decodes to None.
        let p1: Session = serde_cbor::from_slice(V3_EXISTING_FIXTURE).expect("P1 golden decodes");
        assert!(p1.device_telemetry.is_none());
    }

    #[test]
    fn v3_device_telemetry_none_is_omitted_and_empty_is_present() {
        let with_none = Session::default();
        let encoded_none = serde_cbor::to_vec(&with_none).expect("session encodes");
        let Value::Map(none_map) = serde_cbor::from_slice(&encoded_none).expect("valid CBOR")
        else {
            panic!("session must be a CBOR map");
        };
        assert!(
            !none_map.contains_key(&Value::Text("device_telemetry".to_string())),
            "None must be omitted from the wire map"
        );

        let with_empty = Session {
            device_telemetry: Some(Vec::new()),
            ..Default::default()
        };
        let encoded_empty = serde_cbor::to_vec(&with_empty).expect("session encodes");
        let Value::Map(empty_map) = serde_cbor::from_slice(&encoded_empty).expect("valid CBOR")
        else {
            panic!("session must be a CBOR map");
        };
        assert_eq!(
            empty_map.get(&Value::Text("device_telemetry".to_string())),
            Some(&Value::Array(Vec::new()))
        );
        let decoded: Session = serde_cbor::from_slice(&encoded_empty).expect("session decodes");
        assert_eq!(decoded.device_telemetry, Some(Vec::new()));

        let with_populated = Session {
            device_telemetry: Some(expected_p2_device_telemetry()),
            ..Default::default()
        };
        let encoded_populated = serde_cbor::to_vec(&with_populated).expect("session encodes");
        let decoded: Session = serde_cbor::from_slice(&encoded_populated).expect("session decodes");
        assert_eq!(
            decoded.device_telemetry,
            Some(expected_p2_device_telemetry())
        );
    }

    #[test]
    fn v3_session_preserves_ordered_blackboard_fragments_as_byte_string() {
        let fragments: [&[u8]; 3] = [b"frag-a|", b"frag-b|", b"frag-c"];
        let mut board = Vec::new();
        for fragment in fragments {
            board.extend_from_slice(fragment);
        }
        let session = Session {
            blackboard_json: Some(board.clone().into()),
            ..Default::default()
        };
        let encoded = serde_cbor::to_vec(&session).expect("session encodes");
        let value: Value = serde_cbor::from_slice(&encoded).expect("valid CBOR");
        let Value::Map(map) = value else {
            panic!("session must be a CBOR map");
        };
        let stored = map
            .get(&Value::Text("blackboard_json".to_string()))
            .expect("blackboard_json field");
        let Value::Bytes(stored_bytes) = stored else {
            panic!("blackboard_json must be a CBOR byte string, got {stored:?}");
        };
        assert_eq!(stored_bytes, &board);
        let decoded: Session = serde_cbor::from_slice(&encoded).expect("session decodes");
        assert_eq!(
            decoded.blackboard_json.expect("blackboard").as_slice(),
            board.as_slice()
        );
    }

    fn dns_histogram(bins: &[(usize, u64)]) -> Vec<u64> {
        let mut histogram = vec![0u64; 50];
        for &(index, count) in bins {
            histogram[index] = count;
        }
        histogram
    }

    fn expected_p3_session() -> Session {
        let tick = fixture_data::TICK;
        let mut session = expected_existing_session();
        session.shaper_throughput[0].p95_rtt = Some(14.25);
        session.circuit_rtt[0].p95_rtt = Some(21.75);
        session.site_rtt[0].p95_rtt = Some(31.5);
        let flows = session.two_way_flows.as_mut().expect("two-way flows");
        flows[0].retransmit_count_down = Some(3);
        flows[0].retransmit_count_up = Some(2);
        flows.push(TwoWayFlowV3 {
            start_time: tick,
            end_time: tick + 10,
            local_ip: "192.0.2.11".parse().expect("valid fixture IP address"),
            remote_ip: "198.51.100.21".parse().expect("valid fixture IP address"),
            protocol: 6,
            dst_port: 8443,
            src_port: 40003,
            bytes_down: 4_096,
            bytes_up: 1_024,
            retransmit_times_down: Vec::new(),
            retransmit_times_up: Vec::new(),
            rtt: [5_000.0, 6_000.0],
            circuit_hash: 1002,
            packets_down: Some(10),
            packets_up: Some(5),
            retransmit_count_down: Some(0),
            retransmit_count_up: Some(0),
        });
        session.active_circuit_hashes = Some(vec![
            ActiveCircuit {
                timestamp: tick,
                circuit_hash: 1001,
            },
            ActiveCircuit {
                timestamp: tick + 60,
                circuit_hash: 1002,
            },
        ]);
        session
    }

    fn expected_p4_impact_kpi_session() -> Session {
        let tick = fixture_data::TICK;
        Session {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            impact_kpi: Some(vec![
                ImpactKpi {
                    timestamp: tick,
                    observe_mode: false,
                    stale: false,
                    monitored_circuits: 4,
                    active_flows: 12,
                    throughput_down_bps: 250_000_000,
                    throughput_up_bps: 40_000_000,
                    fleet_rtt_p50_ms: Some(8.5),
                    fleet_rtt_p90_ms: Some(17.25),
                    dns_p50_ms: Some(11.0),
                    dns_p90_ms: Some(23.5),
                    cake_sojourn_p50_us: Some(450),
                    cake_sojourn_p95_us: Some(1_800),
                    voice_sojourn_p95_us: Some(900),
                    video_sojourn_p95_us: Some(1_200),
                    voice_video_sojourn_p95_us: Some(1_500),
                    cake_active_circuits_now: 3,
                    cake_paced_circuits_24h: 2,
                    total_protected_circuits_24h: 5,
                    ecn_marks_per_sec: 40,
                    codel_drops_per_sec: 3,
                    overflow_drops_per_sec: 1,
                    ecn_marks_24h: 1_200,
                    codel_drops_24h: 90,
                    overflow_drops_24h: 30,
                    zero_loss_ecn_pct_24h: Some(97.5),
                    overflow_free_pct_24h: Some(99.0),
                    tins: vec![
                        ImpactTin {
                            tin_key: "voice".to_string(),
                            bytes_per_sec: 100_000_000,
                            traffic_share_pct: 25.0,
                            sojourn_p50_us: Some(120),
                            sojourn_p95_us: Some(900),
                            backlog_bytes: 1_500,
                            active_circuits: 2,
                        },
                        ImpactTin {
                            tin_key: "bulk".to_string(),
                            bytes_per_sec: 300_000_000,
                            traffic_share_pct: 75.0,
                            sojourn_p50_us: Some(450),
                            sojourn_p95_us: Some(1_800),
                            backlog_bytes: 0,
                            active_circuits: 2,
                        },
                    ],
                    qoo: Some(ImpactQoo {
                        excellent: 2,
                        good: 1,
                        fair: 0,
                        poor: 1,
                        unscored: 0,
                        scored_total: 4,
                        healthy_pct: Some(75.0),
                        busy_circuits_now: 1,
                        busy_healthy_now: 1,
                        busy_circuits_24h: 2,
                        busy_healthy_24h: 2,
                        busy_healthy_pct_24h: Some(100.0),
                    }),
                    congestion_attribution: Some(ImpactCongestion {
                        local_wifi: 1,
                        shared_ap: 0,
                        plan_limit: 2,
                        healthy: 1,
                        ambiguous: 0,
                        unclassified: 0,
                    }),
                    stormguard: Some(ImpactStormguard {
                        enabled: true,
                        monitored_sites: 2,
                        clamped_sites_now: 1,
                        interventions_24h: 4,
                    }),
                    history_uptime_secs: 3_600,
                },
                ImpactKpi {
                    timestamp: tick + 60,
                    observe_mode: true,
                    stale: false,
                    monitored_circuits: 0,
                    active_flows: 0,
                    throughput_down_bps: 0,
                    throughput_up_bps: 0,
                    fleet_rtt_p50_ms: None,
                    fleet_rtt_p90_ms: None,
                    dns_p50_ms: None,
                    dns_p90_ms: None,
                    cake_sojourn_p50_us: None,
                    cake_sojourn_p95_us: None,
                    voice_sojourn_p95_us: None,
                    video_sojourn_p95_us: None,
                    voice_video_sojourn_p95_us: None,
                    cake_active_circuits_now: 0,
                    cake_paced_circuits_24h: 0,
                    total_protected_circuits_24h: 0,
                    ecn_marks_per_sec: 0,
                    codel_drops_per_sec: 0,
                    overflow_drops_per_sec: 0,
                    ecn_marks_24h: 0,
                    codel_drops_24h: 0,
                    overflow_drops_24h: 0,
                    zero_loss_ecn_pct_24h: None,
                    overflow_free_pct_24h: None,
                    tins: Vec::new(),
                    qoo: None,
                    congestion_attribution: None,
                    stormguard: None,
                    history_uptime_secs: 0,
                },
            ]),
            ..Session::default()
        }
    }

    fn expected_p4_dns_latency_session() -> Session {
        let tick = fixture_data::TICK;
        Session {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            dns_latency: Some(vec![
                DnsLatency {
                    timestamp: tick,
                    scope: DnsScope::Network,
                    samples: 4,
                    p50_ms: Some(5.0),
                    p90_ms: Some(20.0),
                    histogram: dns_histogram(&[(0, 1), (1, 2), (2, 1)]),
                    resolvers: vec![
                        DnsResolver {
                            resolver_ip: "8.8.8.8".parse().expect("valid resolver IP"),
                            samples: 3,
                            median_us: 4_500,
                        },
                        DnsResolver {
                            resolver_ip: "1.1.1.1".parse().expect("valid resolver IP"),
                            samples: 1,
                            median_us: 2_000,
                        },
                    ],
                },
                DnsLatency {
                    timestamp: tick,
                    scope: DnsScope::Circuit(1001),
                    samples: 2,
                    p50_ms: Some(12.5),
                    // Histogram bucket lower bounds may sit below exact p50.
                    p90_ms: Some(10.0),
                    histogram: dns_histogram(&[(1, 2)]),
                    resolvers: vec![
                        DnsResolver {
                            resolver_ip: "8.8.8.8".parse().expect("valid resolver IP"),
                            samples: 1,
                            median_us: 12_000,
                        },
                        DnsResolver {
                            resolver_ip: "1.1.1.1".parse().expect("valid resolver IP"),
                            samples: 1,
                            median_us: 13_000,
                        },
                    ],
                },
                DnsLatency {
                    timestamp: tick + 60,
                    scope: DnsScope::Site(2001),
                    samples: 1,
                    p50_ms: None,
                    p90_ms: None,
                    histogram: dns_histogram(&[(4, 1)]),
                    resolvers: vec![DnsResolver {
                        resolver_ip: "9.9.9.9".parse().expect("valid resolver IP"),
                        samples: 1,
                        median_us: 40_000,
                    }],
                },
            ]),
            ..Session::default()
        }
    }

    fn expected_p4_cake_tin_session() -> Session {
        let tick = fixture_data::TICK;
        Session {
            license_key: fixture_data::license_key(),
            node_id: fixture_data::NODE_ID.to_string(),
            node_name: fixture_data::NODE_NAME.to_string(),
            cake_tin: Some(vec![
                CakeTin {
                    timestamp: tick,
                    circuit_hash: 1001,
                    direction: Direction::Download,
                    tin_index: 0,
                    sent_bytes: 900_000,
                    backlog_bytes: 12_000,
                    sojourn_p50_ns: Some(45_000),
                    sojourn_p99_ns: Some(180_000),
                    drops: Some(3),
                    marks: Some(7),
                    sparse_flows: Some(2),
                    bulk_flows: Some(5),
                    unresponsive_flows: Some(1),
                },
                CakeTin {
                    timestamp: tick,
                    circuit_hash: 1001,
                    direction: Direction::Upload,
                    tin_index: 3,
                    sent_bytes: 120_000,
                    backlog_bytes: 0,
                    sojourn_p50_ns: None,
                    sojourn_p99_ns: None,
                    drops: None,
                    marks: None,
                    sparse_flows: None,
                    bulk_flows: None,
                    unresponsive_flows: None,
                },
                CakeTin {
                    timestamp: tick,
                    circuit_hash: 1002,
                    direction: Direction::Download,
                    tin_index: 1,
                    sent_bytes: 0,
                    backlog_bytes: 0,
                    sojourn_p50_ns: Some(0),
                    sojourn_p99_ns: Some(0),
                    drops: Some(0),
                    marks: Some(0),
                    sparse_flows: Some(0),
                    bulk_flows: Some(0),
                    unresponsive_flows: Some(0),
                },
            ]),
            ..Session::default()
        }
    }

    #[test]
    fn v3_p3_prefixed_golden_pins_p3_shapes() {
        assert_eq!(V3_P3_FIXTURE.first().copied(), Some(WIRE_VERSION_V3));
        let decoded: Session =
            serde_cbor::from_slice(&V3_P3_FIXTURE[1..]).expect("prefixed P3 golden decodes");
        assert_eq!(decoded.shaper_throughput[0].p95_rtt, Some(14.25));
        assert_eq!(decoded.circuit_rtt[0].p95_rtt, Some(21.75));
        assert_eq!(decoded.site_rtt[0].p95_rtt, Some(31.5));
        let flows = decoded.two_way_flows.as_ref().expect("two-way flows");
        assert_eq!(flows.len(), 2);
        assert_eq!(flows[0].retransmit_count_down, Some(3));
        assert_eq!(flows[0].retransmit_count_up, Some(2));
        assert_eq!(flows[0].retransmit_times_down, vec![1_000, 2_000, 3_000]);
        assert_eq!(flows[0].retransmit_times_up, vec![500, 1_500]);
        assert_eq!(flows[1].retransmit_count_down, Some(0));
        assert_eq!(flows[1].retransmit_count_up, Some(0));
        assert!(flows[1].retransmit_times_down.is_empty());
        assert_eq!(
            decoded.active_circuit_hashes,
            Some(vec![
                ActiveCircuit {
                    timestamp: fixture_data::TICK,
                    circuit_hash: 1001,
                },
                ActiveCircuit {
                    timestamp: fixture_data::TICK + 60,
                    circuit_hash: 1002,
                },
            ])
        );
        assert_eq!(
            serde_cbor::to_vec(&decoded).expect("decoded P3 golden re-encodes"),
            V3_P3_FIXTURE[1..]
        );
        assert_eq!(
            serde_cbor::to_vec(&expected_p3_session()).expect("expected P3 session encodes"),
            V3_P3_FIXTURE[1..]
        );
    }

    #[test]
    fn v3_p4_impact_kpi_prefixed_golden_pins_shape() {
        assert_eq!(
            V3_P4_IMPACT_KPI_FIXTURE.first().copied(),
            Some(WIRE_VERSION_V3)
        );
        let decoded: Session = serde_cbor::from_slice(&V3_P4_IMPACT_KPI_FIXTURE[1..])
            .expect("prefixed P4 impact_kpi golden decodes");
        let rows = decoded.impact_kpi.as_ref().expect("impact_kpi present");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].throughput_down_bps, 250_000_000);
        assert_eq!(rows[0].fleet_rtt_p50_ms, Some(8.5));
        assert_eq!(rows[0].tins.len(), 2);
        assert_eq!(rows[0].tins[0].tin_key, "voice");
        assert_eq!(rows[0].tins[0].sojourn_p50_us, Some(120));
        let qoo = rows[0].qoo.as_ref().expect("qoo row");
        assert_eq!(
            qoo.excellent + qoo.good + qoo.fair + qoo.poor,
            qoo.scored_total
        );
        assert_eq!(
            rows[0]
                .congestion_attribution
                .as_ref()
                .map(|c| c.plan_limit),
            Some(2)
        );
        assert_eq!(rows[0].stormguard.as_ref().map(|s| s.enabled), Some(true));
        assert_eq!(rows[1].timestamp, fixture_data::TICK + 60);
        assert!(rows[1].fleet_rtt_p50_ms.is_none());
        assert!(rows[1].qoo.is_none());
        assert_eq!(
            serde_cbor::to_vec(&decoded).expect("decoded impact_kpi golden re-encodes"),
            V3_P4_IMPACT_KPI_FIXTURE[1..]
        );
        assert_eq!(
            serde_cbor::to_vec(&expected_p4_impact_kpi_session())
                .expect("expected impact_kpi session encodes"),
            V3_P4_IMPACT_KPI_FIXTURE[1..]
        );
    }

    #[test]
    fn v3_p4_dns_latency_prefixed_golden_pins_shape() {
        assert_eq!(
            V3_P4_DNS_LATENCY_FIXTURE.first().copied(),
            Some(WIRE_VERSION_V3)
        );
        let decoded: Session = serde_cbor::from_slice(&V3_P4_DNS_LATENCY_FIXTURE[1..])
            .expect("prefixed P4 dns_latency golden decodes");
        let rows = decoded.dns_latency.as_ref().expect("dns_latency present");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].scope, DnsScope::Network);
        assert_eq!(rows[0].histogram.len(), 50);
        assert_eq!(rows[0].histogram.iter().sum::<u64>(), rows[0].samples);
        assert_eq!(rows[0].resolvers.len(), 2);
        assert_eq!(rows[1].scope, DnsScope::Circuit(1001));
        assert!(rows[1].p90_ms.expect("p90") < rows[1].p50_ms.expect("p50"));
        assert_eq!(rows[2].scope, DnsScope::Site(2001));
        assert!(rows[2].p50_ms.is_none());
        assert!(rows[2].p90_ms.is_none());
        assert_eq!(
            serde_cbor::to_vec(&decoded).expect("decoded dns_latency golden re-encodes"),
            V3_P4_DNS_LATENCY_FIXTURE[1..]
        );
        assert_eq!(
            serde_cbor::to_vec(&expected_p4_dns_latency_session())
                .expect("expected dns_latency session encodes"),
            V3_P4_DNS_LATENCY_FIXTURE[1..]
        );
    }

    #[test]
    fn v3_p4_cake_tin_prefixed_golden_pins_shape() {
        assert_eq!(
            V3_P4_CAKE_TIN_FIXTURE.first().copied(),
            Some(WIRE_VERSION_V3)
        );
        let decoded: Session = serde_cbor::from_slice(&V3_P4_CAKE_TIN_FIXTURE[1..])
            .expect("prefixed P4 cake_tin golden decodes");
        let rows = decoded.cake_tin.as_ref().expect("cake_tin present");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].direction, Direction::Download);
        assert_eq!(rows[0].tin_index, 0);
        assert_eq!(rows[0].sojourn_p99_ns, Some(180_000));
        assert_eq!(rows[1].direction, Direction::Upload);
        assert_eq!(rows[1].tin_index, 3);
        assert!(rows[1].drops.is_none());
        assert_eq!(rows[2].tin_index, 1);
        assert_eq!(rows[2].sojourn_p99_ns, Some(0));
        assert_eq!(rows[2].drops, Some(0));
        assert_eq!(
            serde_cbor::to_vec(&decoded).expect("decoded cake_tin golden re-encodes"),
            V3_P4_CAKE_TIN_FIXTURE[1..]
        );
        assert_eq!(
            serde_cbor::to_vec(&expected_p4_cake_tin_session())
                .expect("expected cake_tin session encodes"),
            V3_P4_CAKE_TIN_FIXTURE[1..]
        );
    }

    #[test]
    fn v3_new_optional_keys_omit_none_and_preserve_some_zero() {
        let encoded = serde_cbor::to_vec(&Session::default()).expect("default session encodes");
        let Value::Map(default_map) =
            serde_cbor::from_slice(&encoded).expect("default session is CBOR")
        else {
            panic!("session must be a CBOR map");
        };
        for key in [
            "active_circuit_hashes",
            "impact_kpi",
            "dns_latency",
            "cake_tin",
        ] {
            assert!(
                !default_map.contains_key(&Value::Text(key.to_string())),
                "None must omit {key}"
            );
        }

        let with_empty = Session {
            active_circuit_hashes: Some(Vec::new()),
            impact_kpi: Some(Vec::new()),
            dns_latency: Some(Vec::new()),
            cake_tin: Some(Vec::new()),
            ..Default::default()
        };
        let encoded_empty = serde_cbor::to_vec(&with_empty).expect("empty families encode");
        let Value::Map(empty_map) =
            serde_cbor::from_slice(&encoded_empty).expect("empty families are CBOR")
        else {
            panic!("session must be a CBOR map");
        };
        for key in [
            "active_circuit_hashes",
            "impact_kpi",
            "dns_latency",
            "cake_tin",
        ] {
            assert_eq!(
                empty_map.get(&Value::Text(key.to_string())),
                Some(&Value::Array(Vec::new())),
                "Some([]) must stay present for {key}"
            );
        }

        let mut row = expected_existing_session()
            .shaper_throughput
            .pop()
            .expect("existing shaper row");
        assert!(row.p95_rtt.is_none());
        let encoded_row = serde_cbor::to_vec(&row).expect("shaper row encodes");
        let Value::Map(row_map) = serde_cbor::from_slice(&encoded_row).expect("shaper row is CBOR")
        else {
            panic!("shaper row must be a CBOR map");
        };
        assert!(!row_map.contains_key(&Value::Text("p95_rtt".to_string())));
        row.p95_rtt = Some(0.0);
        let encoded_zero = serde_cbor::to_vec(&row).expect("zero p95 row encodes");
        let decoded_zero: ShaperThroughputV3 =
            serde_cbor::from_slice(&encoded_zero).expect("zero p95 row decodes");
        assert_eq!(decoded_zero.p95_rtt, Some(0.0));
    }

    #[test]
    fn v3_enum_shapes_use_serde_external_tags() {
        let encoded = serde_cbor::to_vec(&Direction::Download).expect("direction encodes");
        let tag: Value = serde_cbor::from_slice(&encoded).expect("direction is CBOR");
        assert_eq!(tag, Value::Text("Download".to_string()));

        let encoded = serde_cbor::to_vec(&DnsScope::Circuit(1001)).expect("scope encodes");
        let Value::Map(map) = serde_cbor::from_slice(&encoded).expect("scope is CBOR") else {
            panic!("newtype enum variant must be a CBOR map");
        };
        assert_eq!(
            map.get(&Value::Text("Circuit".to_string())),
            Some(&Value::Integer(1001))
        );
    }

    #[test]
    fn v3_row_conversions_round_trip_base_fields_and_set_or_drop_extras() {
        let tick = fixture_data::TICK;

        let shaper: ShaperThroughput = ShaperThroughput {
            tick,
            bytes_per_second_down: 1_000,
            bytes_per_second_up: 500,
            shaped_bytes_per_second_down: 900,
            shaped_bytes_per_second_up: 450,
            packets_down: 10,
            packets_up: 5,
            tcp_packets_down: 8,
            tcp_packets_up: 4,
            udp_packets_down: 2,
            udp_packets_up: 1,
            icmp_packets_down: 0,
            icmp_packets_up: 0,
            max_rtt: Some(20.0),
            min_rtt: Some(2.0),
            median_rtt: Some(5.0),
            tcp_retransmits_down: 1,
            tcp_retransmits_up: 0,
            cake_marks_down: 2,
            cake_marks_up: 1,
            cake_drops_down: 0,
            cake_drops_up: 0,
        };
        let shaper_bytes = serde_cbor::to_vec(&shaper).expect("v2 shaper row encodes");
        let mut shaper_v3 = ShaperThroughputV3::from(shaper);
        assert_eq!(
            shaper_v3,
            ShaperThroughputV3 {
                tick,
                bytes_per_second_down: 1_000,
                bytes_per_second_up: 500,
                shaped_bytes_per_second_down: 900,
                shaped_bytes_per_second_up: 450,
                packets_down: 10,
                packets_up: 5,
                tcp_packets_down: 8,
                tcp_packets_up: 4,
                udp_packets_down: 2,
                udp_packets_up: 1,
                icmp_packets_down: 0,
                icmp_packets_up: 0,
                max_rtt: Some(20.0),
                min_rtt: Some(2.0),
                median_rtt: Some(5.0),
                tcp_retransmits_down: 1,
                tcp_retransmits_up: 0,
                cake_marks_down: 2,
                cake_marks_up: 1,
                cake_drops_down: 0,
                cake_drops_up: 0,
                p95_rtt: None,
            }
        );
        shaper_v3.p95_rtt = Some(11.5);
        let shaper_back: ShaperThroughput = shaper_v3.into();
        assert_eq!(
            serde_cbor::to_vec(&shaper_back).expect("converted shaper row encodes"),
            shaper_bytes
        );

        let circuit_rtt: CircuitRtt = CircuitRtt {
            timestamp: tick,
            circuit_hash: 1001,
            median_rtt: 12.5,
        };
        let circuit_rtt_bytes =
            serde_cbor::to_vec(&circuit_rtt).expect("v2 circuit RTT row encodes");
        let mut circuit_rtt_v3 = CircuitRttV3::from(circuit_rtt);
        assert_eq!(
            circuit_rtt_v3,
            CircuitRttV3 {
                timestamp: tick,
                circuit_hash: 1001,
                median_rtt: 12.5,
                p95_rtt: None,
            }
        );
        circuit_rtt_v3.p95_rtt = Some(33.25);
        let circuit_rtt_back: CircuitRtt = circuit_rtt_v3.into();
        assert_eq!(
            serde_cbor::to_vec(&circuit_rtt_back).expect("converted circuit RTT row encodes"),
            circuit_rtt_bytes
        );

        let site_rtt: SiteRtt = SiteRtt {
            timestamp: tick,
            site_hash: 2001,
            median_rtt: 24.5,
        };
        let site_rtt_bytes = serde_cbor::to_vec(&site_rtt).expect("v2 site RTT row encodes");
        let mut site_rtt_v3 = SiteRttV3::from(site_rtt);
        assert_eq!(
            site_rtt_v3,
            SiteRttV3 {
                timestamp: tick,
                site_hash: 2001,
                median_rtt: 24.5,
                p95_rtt: None,
            }
        );
        site_rtt_v3.p95_rtt = Some(44.75);
        let site_rtt_back: SiteRtt = site_rtt_v3.into();
        assert_eq!(
            serde_cbor::to_vec(&site_rtt_back).expect("converted site RTT row encodes"),
            site_rtt_bytes
        );

        let flow: TwoWayFlow = TwoWayFlow {
            start_time: tick,
            end_time: tick + 10,
            local_ip: "192.0.2.10".parse().expect("valid fixture IP address"),
            remote_ip: "198.51.100.20".parse().expect("valid fixture IP address"),
            protocol: 6,
            dst_port: 443,
            src_port: 40002,
            bytes_down: 1_500,
            bytes_up: 250,
            retransmit_times_down: vec![1_000, 2_000],
            retransmit_times_up: vec![500],
            rtt: [12_000.0, 15_000.0],
            circuit_hash: 1001,
            packets_down: Some(12),
            packets_up: Some(3),
        };
        let flow_bytes = serde_cbor::to_vec(&flow).expect("v2 two-way flow row encodes");
        let mut flow_v3 = TwoWayFlowV3::from(flow);
        assert_eq!(
            flow_v3,
            TwoWayFlowV3 {
                start_time: tick,
                end_time: tick + 10,
                local_ip: "192.0.2.10".parse().expect("valid fixture IP address"),
                remote_ip: "198.51.100.20".parse().expect("valid fixture IP address"),
                protocol: 6,
                dst_port: 443,
                src_port: 40002,
                bytes_down: 1_500,
                bytes_up: 250,
                retransmit_times_down: vec![1_000, 2_000],
                retransmit_times_up: vec![500],
                rtt: [12_000.0, 15_000.0],
                circuit_hash: 1001,
                packets_down: Some(12),
                packets_up: Some(3),
                retransmit_count_down: None,
                retransmit_count_up: None,
            }
        );
        flow_v3.retransmit_count_down = Some(2);
        flow_v3.retransmit_count_up = Some(1);
        let flow_back: TwoWayFlow = flow_v3.into();
        assert_eq!(
            serde_cbor::to_vec(&flow_back).expect("converted two-way flow row encodes"),
            flow_bytes
        );
    }
}
