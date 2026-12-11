fn runtime_flat_mode(config: &Config) -> bool {
    config.shared_topology_compile_mode() == Some("flat")
}

fn count_interface_tx_queues(interface_name: &str) -> Option<usize> {
    let path = Path::new("/sys/class/net")
        .join(interface_name)
        .join("queues");
    let entries = std::fs::read_dir(path).ok()?;
    let mut count = 0usize;
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with("tx-") {
            count += 1;
        }
    }
    Some(count)
}

fn runtime_flat_bucket_count(config: &Config) -> usize {
    let mut queues_available = config
        .queues
        .override_available_queues
        .map(|value| value as usize);
    if queues_available.is_none() {
        queues_available = if config.queues.dry_run {
            Some(16)
        } else {
            let internet_queues = count_interface_tx_queues(&config.internet_interface());
            let isp_queues = count_interface_tx_queues(&config.isp_interface());
            internet_queues
                .zip(isp_queues)
                .map(|(left, right)| left.min(right))
        };
    }

    let shaping_cpu_count = detect_shaping_cpus(config).shaping.len();
    let mut queue_count = queues_available.unwrap_or(shaping_cpu_count.max(1));
    if shaping_cpu_count > 0 {
        queue_count = queue_count.min(shaping_cpu_count);
    }
    if config.single_interface.is_some() {
        queue_count = (queue_count / 2).max(1);
    }
    queue_count.max(1)
}

fn runtime_flat_bucket_name(index: usize) -> String {
    format!("Generated_PN_{}", index + 1)
}

fn runtime_flat_bucket_id(index: usize) -> String {
    format!("libreqos:generated:flat:bucket:{index}")
}

fn current_flat_bucket_names(config: &Config) -> Option<BTreeSet<String>> {
    // T5 rung 1: the bucket-stability check reads the E2 operator
    // view (the network.effective.json interchange is retired). The
    // check translates: every node in the view is a generated bucket
    // whose name matches Generated_PN_{index+1} and which is a LEAF —
    // no SITE/AP node claims it as parent (the dict shape's
    // `children: {}`). Circuits are NOT dict children; they attach to
    // buckets by parent id and must not count as children here.
    let view = match TopologyOperatorViewFile::load(config) {
        Ok(view) => view,
        Err(_) => return None,
    };
    if view.nodes.is_empty() {
        return None;
    }

    let parent_ids: HashSet<&str> = view
        .nodes
        .iter()
        .filter(|node| !node.is_circuit())
        .filter_map(|node| node.parent_id.as_deref())
        .collect();
    let mut bucket_names = BTreeSet::new();
    let mut site_or_ap_count = 0usize;
    for node in &view.nodes {
        if node.is_circuit() {
            // Circuits ride in E2 (they attach to buckets by parent
            // id) but are not dict children — skip them.
            continue;
        }
        let index = node
            .id
            .strip_prefix("libreqos:generated:flat:bucket:")
            .and_then(|suffix| suffix.parse().ok())?;
        let bucket_name = runtime_flat_bucket_name(index);
        let expected_id = runtime_flat_bucket_id(index);
        if node.id != expected_id || node.name != bucket_name {
            return None;
        }
        if parent_ids.contains(node.id.as_str()) {
            return None;
        }
        bucket_names.insert(bucket_name);
        site_or_ap_count += 1;
    }
    (!bucket_names.is_empty()
        && bucket_names.len() == site_or_ap_count)
    .then_some(bucket_names)
}

fn previous_flat_bucket_assignments(
    config: &Config,
    bucket_names: &[String],
) -> BTreeMap<String, String> {
    let expected_bucket_names = bucket_names.iter().cloned().collect::<BTreeSet<_>>();
    if current_flat_bucket_names(config).as_ref() != Some(&expected_bucket_names) {
        return BTreeMap::new();
    }

    let bucket_ids_by_name = bucket_names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), runtime_flat_bucket_id(index)))
        .collect::<HashMap<_, _>>();
    let Ok(previous_inputs) = TopologyShapingInputsFile::load(config) else {
        return BTreeMap::new();
    };

    previous_inputs
        .circuits
        .into_iter()
        .filter_map(|circuit| {
            if circuit.resolution_source != TopologyShapingResolutionSource::FlatBucket {
                return None;
            }
            let expected_bucket_id =
                bucket_ids_by_name.get(circuit.effective_parent_node_name.as_str())?;
            (circuit.effective_parent_node_id == *expected_bucket_id)
                .then_some((circuit.circuit_id, circuit.effective_parent_node_name))
        })
        .collect()
}

fn runtime_flat_bucket_network(config: &Config) -> Value {
    let mut root = Map::new();
    for index in 0..runtime_flat_bucket_count(config) {
        let mut node = Map::new();
        node.insert("children".to_string(), Value::Object(Map::new()));
        node.insert(
            "downloadBandwidthMbps".to_string(),
            Value::Number(config.queues.generated_pn_download_mbps.into()),
        );
        node.insert(
            "uploadBandwidthMbps".to_string(),
            Value::Number(config.queues.generated_pn_upload_mbps.into()),
        );
        node.insert(
            "id".to_string(),
            Value::String(runtime_flat_bucket_id(index)),
        );
        node.insert(
            "name".to_string(),
            Value::String(runtime_flat_bucket_name(index)),
        );
        node.insert("type".to_string(), Value::String("Site".to_string()));
        root.insert(runtime_flat_bucket_name(index), Value::Object(node));
    }
    Value::Object(root)
}

/// Stable 64-bit FNV-1a hash + splitmix64 finalizer for flat-mode bucket
/// placement when `use_binpacking = false`.
///
/// Deterministic across compiles/restarts and independent of `BTreeMap` sort
/// order, so adding or removing a circuit never shifts surviving circuits into
/// different `libreqos:generated:flat:bucket:<k>` nodes. The splitmix64
/// finalizer eliminates raw FNV-1a's low-bit parity correlation on short ASCII
/// suffixes (e.g. `c0, c2, c4` at `bucket_count = 2`).
fn stable_flat_bucket_hash(circuit_id: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in circuit_id.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58476d1ce4e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d049bb133111eb);
    hash ^ (hash >> 31)
}

fn build_flat_bucket_assignments(
    config: &Config,
    devices: &[lqos_config::ShapedDevice],
) -> HashMap<String, (String, String)> {
    let bucket_count = runtime_flat_bucket_count(config);
    if bucket_count == 0 {
        return HashMap::new();
    }

    let bucket_names = (0..bucket_count)
        .map(runtime_flat_bucket_name)
        .collect::<Vec<_>>();
    let bucket_ids_by_name = bucket_names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.clone(), runtime_flat_bucket_id(index)))
        .collect::<HashMap<_, _>>();
    let previous_assignments = previous_flat_bucket_assignments(config, &bucket_names);

    if !config.queues.use_binpacking {
        let mut assignments = HashMap::new();
        for device in devices {
            if assignments.contains_key(&device.circuit_id) {
                continue;
            }
            let bucket_name = previous_assignments
                .get(&device.circuit_id)
                .cloned()
                .unwrap_or_else(|| {
                    let index = (stable_flat_bucket_hash(&device.circuit_id) as usize) % bucket_count;
                    bucket_names[index].clone()
                });
            if let Some(bucket_id) = bucket_ids_by_name.get(&bucket_name) {
                assignments.insert(device.circuit_id.clone(), (bucket_id.clone(), bucket_name));
            }
        }
        return assignments;
    }

    let mut item_weights = BTreeMap::<String, f64>::new();
    for device in devices {
        let weight = f64::from(device.download_max_mbps.max(0.0) + device.upload_max_mbps.max(0.0));
        let sanitized = if weight.is_finite() && weight > 0.0 {
            weight
        } else {
            1.0
        };
        item_weights
            .entry(device.circuit_id.clone())
            .and_modify(|current| {
                if sanitized > *current {
                    *current = sanitized;
                }
            })
            .or_insert(sanitized);
    }

    let items = item_weights
        .into_iter()
        .map(|(id, weight)| TopLevelPlannerItem { id, weight })
        .collect::<Vec<_>>();
    let planner = plan_top_level_assignments(
        &items,
        &bucket_names,
        &previous_assignments,
        &BTreeMap::new(),
        lqos_utils::unix_time::unix_now()
            .map(|timestamp| timestamp as f64)
            .unwrap_or(0.0),
        &TopLevelPlannerParams {
            mode: TopLevelPlannerMode::StableGreedy,
            hysteresis_threshold: 0.03,
            cooldown_seconds: 0.0,
            move_budget_per_run: 1,
        },
    );

    planner
        .assignment
        .into_iter()
        .filter_map(|(circuit_id, bucket_name)| {
            bucket_ids_by_name
                .get(&bucket_name)
                .map(|bucket_id| (circuit_id, (bucket_id.clone(), bucket_name)))
        })
        .collect()
}
