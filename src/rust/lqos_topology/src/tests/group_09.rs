// Shared tunnel-world test helpers (used by groups 08/13), plus the
// `vxlan+ip` compiler pin. lqos-74t.207.5 retired `tunnel_circuits.json`; its
// ingestion tests went with it (VNI circuits now ride libreqos_network.json).

fn tunnel_test_config(prefix: &str) -> Config {
    let lqos_directory = unique_temp_dir(prefix);
    Config {
        lqos_directory: lqos_directory.to_string_lossy().to_string(),
        state_directory: None,
        ..Config::default()
    }
}

fn tunnel_canonical(sites: &[&str]) -> TopologyCanonicalStateFile {
    let mut canonical = TopologyCanonicalStateFile::default();
    for site in sites {
        canonical.nodes.push(TopologyCanonicalNode {
            node_id: format!("tunnel-circuits:site:{site}"),
            node_name: (*site).to_string(),
            node_kind: "site".to_string(),
            ..TopologyCanonicalNode::default()
        });
    }
    canonical
}

fn tunnel_artifacts(config: &Config, canonical: &TopologyCanonicalStateFile) -> EffectiveTopologyArtifacts {
    build_effective_topology_artifacts_from_canonical(
        config,
        canonical,
        &TopologyOverridesFile::default(),
        &TopologyAttachmentHealthStateFile::default(),
    )
    .expect("tunnel effective artifacts should build")
}

/// lqos-74t.207.3 (`vxlan+ip`): a circuit's VNI-scoped prefixes compile to
/// `MapTunnelPrefix` ops ONLY — never a global `Map` (where two MDUs' reused
/// /24 would collide).
#[test]
fn vxlan_ip_prefixes_compile_to_map_tunnel_prefix_only() {
    let shaping_inputs = lqos_config::TopologyShapingInputsFile {
        schema_version: 1,
        shaping_generation: String::new(),
        circuits: vec![lqos_config::TopologyShapingCircuitInput {
            circuit_id: "unit-1000".to_string(),
            circuit_name: "Unit 1000".to_string(),
            effective_parent_node_id: "mdu-a".to_string(),
            effective_parent_node_name: "MDU A".to_string(),
            download_min_mbps: 10.0,
            upload_min_mbps: 5.0,
            download_max_mbps: 100.0,
            upload_max_mbps: 50.0,
            tunnel_prefixes: Some(lqos_config::TunnelPrefixScope {
                vni: 14400,
                prefixes: vec!["10.1.1.0/24".to_string(), "2001:db8:100::/56".to_string()],
            }),
            devices: vec![lqos_config::TopologyShapingDeviceInput {
                device_id: "unit-1000".to_string(),
                device_name: "Unit 1000".to_string(),
                ..lqos_config::TopologyShapingDeviceInput::default()
            }],
            ..lqos_config::TopologyShapingCircuitInput::default()
        }],
        ..lqos_config::TopologyShapingInputsFile::default()
    };
    let network = serde_json::json!({
        "MDU A": {
            "id": "mdu-a",
            "name": "MDU A",
            "type": "Site",
            "downloadBandwidthMbps": 1_000u64,
            "uploadBandwidthMbps": 1_000u64,
            "children": {}
        }
    });
    let tx = compile_dataplane_transaction(&network, &shaping_inputs);
    let prefixes: Vec<_> = tx
        .mapping_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneMappingOp::MapTunnelPrefix {
                vni,
                prefix_len,
                ip,
                circuit,
            } => Some((*vni, *prefix_len, ip.to_string(), circuit.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        prefixes,
        vec![
            (14400, 24, "10.1.1.0".to_string(), "unit-1000".to_string()),
            (14400, 56, "2001:db8:100::".to_string(), "unit-1000".to_string()),
        ]
    );
    assert!(
        !tx.mapping_ops
            .iter()
            .any(|op| matches!(op, DataplaneMappingOp::Map { .. })),
        "VNI-scoped prefixes must never become global Maps"
    );
}
