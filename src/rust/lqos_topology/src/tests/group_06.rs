fn flat_test_config(prefix: &str, queue_count: u32) -> Config {
    let lqos_directory = unique_temp_dir(prefix);
    let mut config = Config {
        lqos_directory: lqos_directory.to_string_lossy().to_string(),
        state_directory: None,
        ..Config::default()
    };
    config.topology.compile_mode = "flat".to_string();
    config.queues.override_available_queues = Some(queue_count);
    config.queues.use_binpacking = true;
    config
}

fn write_flat_test_devices(config: &Config, circuits: &[(&str, f32)]) {
    let mut csv = String::from(
        "Circuit ID,Circuit Name,Device ID,Device Name,Parent Node,Parent Node ID,Anchor Node ID,MAC,IPv4,IPv6,Download Min Mbps,Upload Min Mbps,Download Max Mbps,Upload Max Mbps,Comment\n",
    );
    for (index, (circuit_id, rate)) in circuits.iter().enumerate() {
        csv.push_str(&format!(
            "\"{circuit_id}\",\"{circuit_id}\",\"device-{index}\",\"Device {index}\",\"\",\"\",\"\",\"02:00:00:00:00:{index:02x}\",\"192.0.2.{}/32\",\"\",\"10\",\"10\",\"{rate}\",\"{rate}\",\"\"\n",
            index + 1,
        ));
    }
    fs::write(
        PathBuf::from(&config.lqos_directory).join("ShapedDevices.csv"),
        csv,
    )
    .expect("flat ShapedDevices.csv should write");
}

fn flat_test_artifacts(config: &Config) -> EffectiveTopologyArtifacts {
    let canonical = TopologyCanonicalStateFile::from_legacy_network_json(&json!({}));
    build_effective_topology_artifacts_from_canonical(
        config,
        &canonical,
        &TopologyOverridesFile::default(),
        &TopologyAttachmentHealthStateFile::default(),
    )
    .expect("flat mode effective artifacts should build")
}

fn flat_assignment(inputs: &TopologyShapingInputsFile) -> BTreeMap<String, String> {
    inputs
        .circuits
        .iter()
        .map(|circuit| {
            (
                circuit.circuit_id.clone(),
                circuit.effective_parent_node_name.clone(),
            )
        })
        .collect()
}

fn changed_existing_assignments(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> usize {
    before
        .iter()
        .filter(|(circuit_id, bucket)| {
            after
                .get(*circuit_id)
                .is_some_and(|next_bucket| next_bucket != *bucket)
        })
        .count()
}

#[test]
fn flat_binpacking_reuses_assignments_for_identical_input() {
    let config = flat_test_config("lqos-topology-flat-stable-identical", 2);
    write_flat_test_devices(
        &config,
        &[
            ("circuit-a", 100.0),
            ("circuit-b", 80.0),
            ("circuit-c", 60.0),
            ("circuit-d", 40.0),
        ],
    );
    let artifacts = flat_test_artifacts(&config);
    publish_effective_topology_artifacts(&config, &artifacts)
        .expect("initial flat topology should publish");
    let before =
        TopologyShapingInputsFile::load(&config).expect("published shaping inputs should load");

    let after = build_shaping_inputs(&config, &artifacts)
        .expect("repeated flat shaping inputs should build")
        .expect("repeated flat shaping inputs should be present");

    assert_eq!(flat_assignment(&before), flat_assignment(&after));
}

#[test]
fn flat_binpacking_bounds_existing_moves_when_circuits_change() {
    let config = flat_test_config("lqos-topology-flat-stable-membership", 2);
    let initial_circuits = [
        ("circuit-b", 100.0),
        ("circuit-c", 80.0),
        ("circuit-d", 60.0),
        ("circuit-e", 40.0),
    ];
    write_flat_test_devices(&config, &initial_circuits);
    let artifacts = flat_test_artifacts(&config);
    publish_effective_topology_artifacts(&config, &artifacts)
        .expect("initial flat topology should publish");
    let before_add = flat_assignment(
        &TopologyShapingInputsFile::load(&config).expect("initial shaping inputs should load"),
    );

    let with_added_circuit = [
        ("circuit-a", 120.0),
        ("circuit-b", 100.0),
        ("circuit-c", 80.0),
        ("circuit-d", 60.0),
        ("circuit-e", 40.0),
    ];
    write_flat_test_devices(&config, &with_added_circuit);
    let after_add_inputs = build_shaping_inputs(&config, &artifacts)
        .expect("flat shaping inputs with an added circuit should build")
        .expect("flat shaping inputs with an added circuit should be present");
    let after_add = flat_assignment(&after_add_inputs);
    assert!(changed_existing_assignments(&before_add, &after_add) <= 1);

    publish_effective_topology_artifacts(&config, &artifacts)
        .expect("flat topology with the added circuit should publish");
    let after_add_published = flat_assignment(
        &TopologyShapingInputsFile::load(&config)
            .expect("added-circuit shaping inputs should load"),
    );
    write_flat_test_devices(
        &config,
        &[
            ("circuit-a", 120.0),
            ("circuit-b", 100.0),
            ("circuit-d", 60.0),
            ("circuit-e", 40.0),
        ],
    );
    let after_remove = flat_assignment(
        &build_shaping_inputs(&config, &artifacts)
            .expect("flat shaping inputs with a removed circuit should build")
            .expect("flat shaping inputs with a removed circuit should be present"),
    );

    assert!(changed_existing_assignments(&after_add_published, &after_remove) <= 1);
}

#[test]
fn flat_binpacking_discards_invalid_or_wrong_queue_count_history() {
    let mut config = flat_test_config("lqos-topology-flat-invalid-history", 2);
    let circuits = [
        ("circuit-a", 100.0),
        ("circuit-b", 80.0),
        ("circuit-c", 60.0),
        ("circuit-d", 40.0),
    ];
    write_flat_test_devices(&config, &circuits);
    let artifacts = flat_test_artifacts(&config);
    let cold_assignment = flat_assignment(
        &build_shaping_inputs(&config, &artifacts)
            .expect("cold flat shaping inputs should build")
            .expect("cold flat shaping inputs should be present"),
    );
    publish_effective_topology_artifacts(&config, &artifacts)
        .expect("initial flat topology should publish");

    let mut invalid_history =
        TopologyShapingInputsFile::load(&config).expect("published shaping inputs should load");
    for circuit in &mut invalid_history.circuits {
        let (bucket_name, bucket_id) = if circuit.effective_parent_node_name == "Generated_PN_1" {
            ("Generated_PN_2", "libreqos:generated:flat:bucket:1")
        } else {
            ("Generated_PN_1", "libreqos:generated:flat:bucket:0")
        };
        circuit.effective_parent_node_name = bucket_name.to_string();
        circuit.effective_parent_node_id = bucket_id.to_string();
    }
    invalid_history
        .circuits
        .iter_mut()
        .find(|circuit| circuit.circuit_id == "circuit-a")
        .expect("circuit-a should exist")
        .effective_parent_node_id = "wrong-bucket-id".to_string();
    invalid_history
        .circuits
        .iter_mut()
        .find(|circuit| circuit.circuit_id == "circuit-b")
        .expect("circuit-b should exist")
        .resolution_source = TopologyShapingResolutionSource::RuntimeFallback;
    let deliberately_retained_assignment = flat_assignment(&invalid_history);
    invalid_history
        .save(&config)
        .expect("invalid shaping history should save");

    let rebuilt_assignment = flat_assignment(
        &build_shaping_inputs(&config, &artifacts)
            .expect("flat shaping inputs should rebuild from invalid history")
            .expect("rebuilt flat shaping inputs should be present"),
    );
    assert_eq!(
        rebuilt_assignment["circuit-a"],
        cold_assignment["circuit-a"]
    );
    assert_eq!(
        rebuilt_assignment["circuit-b"],
        cold_assignment["circuit-b"]
    );
    assert_eq!(
        rebuilt_assignment["circuit-c"],
        deliberately_retained_assignment["circuit-c"]
    );
    assert_eq!(
        rebuilt_assignment["circuit-d"],
        deliberately_retained_assignment["circuit-d"]
    );

    config.queues.override_available_queues = Some(3);
    let three_bucket_artifacts = flat_test_artifacts(&config);
    let after_queue_change = flat_assignment(
        &build_shaping_inputs(&config, &three_bucket_artifacts)
            .expect("flat shaping inputs should rebuild after queue-count change")
            .expect("queue-count rebuild should produce shaping inputs"),
    );

    let cold_three_bucket_config = flat_test_config("lqos-topology-flat-cold-three-buckets", 3);
    write_flat_test_devices(&cold_three_bucket_config, &circuits);
    let cold_three_bucket_artifacts = flat_test_artifacts(&cold_three_bucket_config);
    let cold_three_bucket_assignment = flat_assignment(
        &build_shaping_inputs(&cold_three_bucket_config, &cold_three_bucket_artifacts)
            .expect("cold three-bucket shaping inputs should build")
            .expect("cold three-bucket shaping inputs should be present"),
    );

    assert_eq!(after_queue_change, cold_three_bucket_assignment);
}

#[test]
fn debug_flat_bucket_e2_reads() {
    use crate::{current_flat_bucket_names, previous_flat_bucket_assignments};
    let config = flat_test_config("lqos-topology-flat-debug-e2", 2);
    write_flat_test_devices(
        &config,
        &[("circuit-a", 100.0), ("circuit-b", 80.0)],
    );
    let artifacts = flat_test_artifacts(&config);
    publish_effective_topology_artifacts(&config, &artifacts)
        .expect("publish");
    let view = lqos_config::TopologyOperatorViewFile::load(&config).expect("e2 loads");
    eprintln!("E2 nodes: {:?}", view.nodes.iter().map(|n| (n.id.clone(), n.name.clone(), n.node_type.clone(), n.parent_id.clone())).collect::<Vec<_>>());
    eprintln!("current_flat_bucket_names: {:?}", current_flat_bucket_names(&config));
    eprintln!("history: {:?}", previous_flat_bucket_assignments(&config, &["Generated_PN_1".to_string(), "Generated_PN_2".to_string()]));
}

/// U2 (`limpo_r3_capacity_flat_lpm_card_20261211.md`): with `use_binpacking = false`,
/// adding or removing circuits at the front of sorted `circuit_id` order MUST
/// move ZERO surviving circuits — both when previous state is persisted and on
/// a stateless cold compile.
#[test]
fn flat_non_binpacking_cold_and_churn_moves_zero_existing_circuits() {
    let mut config = flat_test_config("lqos-topology-flat-nonbp-churn", 8);
    config.queues.use_binpacking = false;

    let initial: Vec<(String, f32)> = (10010..10030)
        .map(|id| (id.to_string(), 100.0))
        .collect();
    let initial_refs: Vec<(&str, f32)> = initial.iter().map(|(s, r)| (s.as_str(), *r)).collect();
    write_flat_test_devices(&config, &initial_refs);
    let artifacts = flat_test_artifacts(&config);
    publish_effective_topology_artifacts(&config, &artifacts).expect("publish initial");
    let before = flat_assignment(
        &build_shaping_inputs(&config, &artifacts)
            .expect("initial inputs")
            .expect("initial inputs present"),
    );
    assert_eq!(before.len(), 20);
    assert!(
        before.values().all(|b| b.starts_with("Generated_PN_")),
        "every circuit maps to a generated bucket"
    );

    // Remove the very first sorted circuit ("10010") and insert a new circuit
    // before all remaining ones ("10001") — stateless RoundRobin shifted 100%
    // of surviving circuits on this exact edit.
    let mut churned: Vec<(String, f32)> = vec![("10001".to_string(), 100.0)];
    churned.extend((10011..10030).map(|id| (id.to_string(), 100.0)));
    let churned_refs: Vec<(&str, f32)> = churned.iter().map(|(s, r)| (s.as_str(), *r)).collect();
    write_flat_test_devices(&config, &churned_refs);
    lqos_topology_compile::materialize_manual_topology(&config)
        .expect("rematerialize churned ShapedDevices.csv");
    let after = flat_assignment(
        &build_shaping_inputs(&config, &artifacts)
            .expect("churned inputs")
            .expect("churned inputs present"),
    );
    assert!(after.contains_key("10001"), "newly added front circuit must appear");
    assert!(!after.contains_key("10010"), "removed front circuit must disappear");
    assert_eq!(
        changed_existing_assignments(&before, &after),
        0,
        "persisted non-binpacking flat compile must move 0 surviving circuits"
    );

    // Also verify a completely stateless (cold) compile of the churned set
    // produces identical bucket assignments for all 19 surviving circuits.
    let mut cold_cfg = flat_test_config("lqos-topology-flat-nonbp-cold-churn", 8);
    cold_cfg.queues.use_binpacking = false;
    write_flat_test_devices(&cold_cfg, &churned_refs);
    let cold_artifacts = flat_test_artifacts(&cold_cfg);
    let cold_after = flat_assignment(
        &build_shaping_inputs(&cold_cfg, &cold_artifacts)
            .expect("cold churned inputs")
            .expect("cold churned inputs present"),
    );
    assert_eq!(
        changed_existing_assignments(&before, &cold_after),
        0,
        "stateless cold non-binpacking flat compile must move 0 surviving circuits"
    );
}

/// U2 upgrade-stickiness + bucket-count-change oracle: existing persisted
/// assignments (e.g. from legacy RoundRobin) are preserved verbatim with 0
/// moves under `use_binpacking = false`, while a queue-count change cleanly
/// re-hashes to the new bucket set.
#[test]
fn flat_non_binpacking_preserves_prior_assignments_and_rehashes_on_bucket_change() {
    let mut config = flat_test_config("lqos-topology-flat-nonbp-sticky", 2);
    config.queues.use_binpacking = false;
    let circuits = [
        ("circuit-a", 100.0),
        ("circuit-b", 80.0),
        ("circuit-c", 60.0),
        ("circuit-d", 40.0),
    ];
    write_flat_test_devices(&config, &circuits);
    let artifacts = flat_test_artifacts(&config);
    publish_effective_topology_artifacts(&config, &artifacts).expect("publish baseline");

    // Flip every circuit's persisted bucket (simulating legacy RoundRobin
    // assignments prior to upgrade) and verify they stay pinned when a new
    // circuit is added.
    let mut persisted = TopologyShapingInputsFile::load(&config).expect("load shaping_inputs");
    for circuit in &mut persisted.circuits {
        let (name, id) = if circuit.effective_parent_node_name == "Generated_PN_1" {
            ("Generated_PN_2", "libreqos:generated:flat:bucket:1")
        } else {
            ("Generated_PN_1", "libreqos:generated:flat:bucket:0")
        };
        circuit.effective_parent_node_name = name.to_string();
        circuit.effective_parent_node_id = id.to_string();
    }
    persisted.save(&config).expect("save flipped shaping_inputs");
    let expected_pinned = flat_assignment(&persisted);

    let with_new = [
        ("circuit-a", 100.0),
        ("circuit-b", 80.0),
        ("circuit-c", 60.0),
        ("circuit-d", 40.0),
        ("circuit-e", 50.0),
    ];
    write_flat_test_devices(&config, &with_new);
    lqos_topology_compile::materialize_manual_topology(&config)
        .expect("rematerialize ShapedDevices.csv with circuit-e");
    let rebuilt = flat_assignment(
        &build_shaping_inputs(&config, &artifacts)
            .expect("rebuild with new circuit")
            .expect("rebuilt inputs present"),
    );
    assert_eq!(
        changed_existing_assignments(&expected_pinned, &rebuilt),
        0,
        "upgrade under use_binpacking=false must preserve all prior assignments"
    );
    assert!(rebuilt.contains_key("circuit-e"));

    // Changing bucket count invalidates prior bucket set and matches a cold compile.
    config.queues.override_available_queues = Some(3);
    let three_artifacts = flat_test_artifacts(&config);
    let after_resize = flat_assignment(
        &build_shaping_inputs(&config, &three_artifacts)
            .expect("resize inputs")
            .expect("resize inputs present"),
    );
    let mut cold_three = flat_test_config("lqos-topology-flat-nonbp-cold-3", 3);
    cold_three.queues.use_binpacking = false;
    write_flat_test_devices(&cold_three, &with_new);
    let cold_three_artifacts = flat_test_artifacts(&cold_three);
    let cold_three_map = flat_assignment(
        &build_shaping_inputs(&cold_three, &cold_three_artifacts)
            .expect("cold 3 inputs")
            .expect("cold 3 inputs present"),
    );
    assert_eq!(after_resize, cold_three_map);
}
