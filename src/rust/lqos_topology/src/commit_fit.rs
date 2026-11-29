// Compile-time commitment fit: keep the sum of every node's descendant circuit
// minimums inside that node's ceil. Control plane only; the dataplane HTB tree
// and its Linux mapping are unchanged.
//
// Rule (docs/commit_fit_minimal_fix.md): for every inner node, demand = the raw
// positive minimums of its descendant circuits. If demand > the node's ceil,
// each descendant circuit is scaled by `ceil / demand` — the leaf-demand rule,
// so allocation is depth-neutral (a circuit nine levels down scales exactly
// like one attached to the node). A circuit takes the strictest ancestor ratio.
// Soft floor 1 Mbps, never increase, 0/disabled stays 0, exact integer kbps.

/// Soft floor applied to a scaled circuit minimum, in kbps.
const FIT_FLOOR_KBPS: i64 = 1_000;

/// Maximum ancestor walk depth (defensive against a malformed tree).
const FIT_MAX_DEPTH: usize = 256;

/// One direction of the tree.
#[derive(Clone, Copy)]
enum FitDirection {
    Download,
    Upload,
}

impl FitDirection {
    fn raw(self, circuit: &TopologyShapingCircuitInput) -> i64 {
        let mbps = match self {
            Self::Download => circuit.download_min_mbps,
            Self::Upload => circuit.upload_min_mbps,
        };
        mbps_to_kbps(f64::from(mbps))
    }

    fn set(self, circuit: &mut TopologyShapingCircuitInput, kbps: i64) {
        let value = kbps as f32 / 1000.0;
        match self {
            Self::Download => circuit.download_min_mbps = value,
            Self::Upload => circuit.upload_min_mbps = value,
        }
    }

    fn ceil(self, node: &FitNode) -> i64 {
        match self {
            Self::Download => node.ceil_download_kbps,
            Self::Upload => node.ceil_upload_kbps,
        }
    }
}

/// Counters for the one DEBUG line per generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CommitFitStats {
    /// Node-direction pairs whose demand exceeded their ceil.
    pub(crate) nodes_scaled: u64,
    /// Circuits whose minimum was reduced.
    pub(crate) circuits_scaled: u64,
    /// Node-direction pairs still above their ceil because the 1 Mbps floor bound.
    pub(crate) floor_bound_nodes: u64,
    /// Circuits whose effective parent is not in the effective tree (left alone).
    pub(crate) circuits_unfit: u64,
}

impl CommitFitStats {
    /// Logs the fit result once per distinct outcome. The read-only generation
    /// mint re-runs the fit every tick, so an undeduped line would spam; a
    /// no-op fit never logs.
    pub(crate) fn log_once(&self) {
        use std::sync::Mutex;
        static LAST: Mutex<Option<(u64, u64, u64, u64)>> = Mutex::new(None);
        if self.is_empty() {
            return;
        }
        let key = (
            self.nodes_scaled,
            self.circuits_scaled,
            self.floor_bound_nodes,
            self.circuits_unfit,
        );
        let Ok(mut last) = LAST.lock() else {
            return;
        };
        if last.as_ref() == Some(&key) {
            return;
        }
        *last = Some(key);
        tracing::info!(
            nodes_scaled = self.nodes_scaled,
            circuits_scaled = self.circuits_scaled,
            floor_bound_nodes = self.floor_bound_nodes,
            circuits_unfit = self.circuits_unfit,
            "commit fit: circuit minimums scaled to fit node ceilings"
        );
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.nodes_scaled == 0
            && self.circuits_scaled == 0
            && self.floor_bound_nodes == 0
            && self.circuits_unfit == 0
    }
}

/// The parts of an effective-network node the fit needs.
#[derive(Clone, Debug, Default)]
struct FitNode {
    parent: Option<String>,
    children: Vec<String>,
    ceil_download_kbps: i64,
    ceil_upload_kbps: i64,
}

fn mbps_to_kbps(mbps: f64) -> i64 {
    if !mbps.is_finite() || mbps <= 0.0 {
        return 0;
    }
    (mbps * 1000.0).round() as i64
}

fn json_rate_kbps(value: Option<&Value>) -> i64 {
    value.and_then(Value::as_f64).map(mbps_to_kbps).unwrap_or(0)
}

fn collect_fit_nodes(
    object: &Map<String, Value>,
    parent: Option<&str>,
    nodes: &mut HashMap<String, FitNode>,
    depth: usize,
) {
    if depth > FIT_MAX_DEPTH {
        return;
    }
    for (key, value) in object {
        if key == "children" {
            continue;
        }
        let Some(node) = value.as_object() else {
            continue;
        };
        let id = node
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(key)
            .to_string();
        let mut children = Vec::new();
        if let Some(child_map) = node.get("children").and_then(Value::as_object) {
            for (child_key, child) in child_map {
                if let Some(child) = child.as_object() {
                    children.push(
                        child
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or(child_key)
                            .to_string(),
                    );
                }
            }
        }
        nodes.insert(
            id.clone(),
            FitNode {
                parent: parent.map(str::to_string),
                children: children.clone(),
                ceil_download_kbps: json_rate_kbps(node.get("downloadBandwidthMbps")),
                ceil_upload_kbps: json_rate_kbps(node.get("uploadBandwidthMbps")),
            },
        );
        if let Some(child_map) = node.get("children").and_then(Value::as_object) {
            collect_fit_nodes(child_map, Some(&id), nodes, depth + 1);
        }
    }
}

/// Sum of the raw positive circuit minimums attached at or below `node_id`.
fn subtree_demand(
    node_id: &str,
    direction: FitDirection,
    nodes: &HashMap<String, FitNode>,
    circuits_by_parent: &HashMap<String, Vec<usize>>,
    circuits: &[TopologyShapingCircuitInput],
    memo: &mut HashMap<String, i64>,
    depth: usize,
) -> i64 {
    if depth > FIT_MAX_DEPTH {
        return 0;
    }
    if let Some(value) = memo.get(node_id) {
        return *value;
    }
    let Some(node) = nodes.get(node_id) else {
        return 0;
    };
    let mut total = 0i64;
    if let Some(indices) = circuits_by_parent.get(node_id) {
        for &index in indices {
            let raw = direction.raw(&circuits[index]);
            if raw > 0 {
                total = total.saturating_add(raw);
            }
        }
    }
    for child in &node.children {
        total = total.saturating_add(subtree_demand(
            child,
            direction,
            nodes,
            circuits_by_parent,
            circuits,
            memo,
            depth + 1,
        ));
    }
    memo.insert(node_id.to_string(), total);
    total
}

/// The strictest ancestor ratio applied to one leaf's raw minimum.
fn fit_leaf(
    raw: i64,
    start: &str,
    direction: FitDirection,
    nodes: &HashMap<String, FitNode>,
    demand: &HashMap<String, i64>,
) -> i64 {
    let mut fitted = raw;
    let mut cursor = Some(start);
    let mut depth = 0usize;
    while let Some(node_id) = cursor {
        depth += 1;
        if depth > FIT_MAX_DEPTH {
            break;
        }
        let Some(node) = nodes.get(node_id) else {
            break;
        };
        let ceil = direction.ceil(node);
        let demand_value = demand.get(node_id).copied().unwrap_or(0);
        // A zero/absent ceiling is unconstrained: never treat it as a zero cap.
        if ceil > 0 && demand_value > ceil && raw > 0 {
            let term = ((i128::from(raw) * i128::from(ceil)) / i128::from(demand_value)) as i64;
            fitted = fitted.min(term);
        }
        cursor = node.parent.as_deref();
    }
    // Soft floor on the scaled output; never increase a configured minimum.
    fitted.max(FIT_FLOOR_KBPS).min(raw)
}

/// Scales descendant circuit minimums so each node's commit demand fits its
/// ceil. Depth-neutral (leaf-demand) allocation; see the module docs.
pub(crate) fn fit_circuit_minimums(
    network: Option<&Value>,
    circuits: &mut [TopologyShapingCircuitInput],
    apply: bool,
) -> CommitFitStats {
    let mut stats = CommitFitStats::default();
    if !apply {
        return stats;
    }
    if circuits.is_empty() {
        return stats;
    }
    let Some(network) = network.and_then(Value::as_object) else {
        stats.circuits_unfit = circuits.len() as u64;
        return stats;
    };
    let mut nodes = HashMap::new();
    collect_fit_nodes(network, None, &mut nodes, 0);
    if nodes.is_empty() {
        stats.circuits_unfit = circuits.len() as u64;
        return stats;
    }

    let mut circuits_by_parent: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, circuit) in circuits.iter().enumerate() {
        let parent = circuit.effective_parent_node_id.as_str();
        if parent.is_empty() || !nodes.contains_key(parent) {
            stats.circuits_unfit += 1;
        } else {
            circuits_by_parent
                .entry(circuit.effective_parent_node_id.clone())
                .or_default()
                .push(index);
        }
    }

    let mut changed: HashSet<usize> = HashSet::new();
    for direction in [FitDirection::Download, FitDirection::Upload] {
        let mut demand = HashMap::new();
        for node_id in nodes.keys() {
            subtree_demand(
                node_id,
                direction,
                &nodes,
                &circuits_by_parent,
                circuits,
                &mut demand,
                0,
            );
        }

        for (index, circuit) in circuits.iter_mut().enumerate() {
            let parent = circuit.effective_parent_node_id.clone();
            if parent.is_empty() || !nodes.contains_key(&parent) {
                continue;
            }
            let raw = direction.raw(circuit);
            if raw <= 0 {
                continue;
            }
            let fitted = fit_leaf(raw, &parent, direction, &nodes, &demand);
            if fitted != raw {
                direction.set(circuit, fitted);
                changed.insert(index);
            }
        }

        // Post-fit subtree sums, for the floor-residual diagnostic.
        let mut fitted_sums = HashMap::new();
        for node_id in nodes.keys() {
            subtree_demand(
                node_id,
                direction,
                &nodes,
                &circuits_by_parent,
                circuits,
                &mut fitted_sums,
                0,
            );
        }
        for (node_id, node) in &nodes {
            let ceil = direction.ceil(node);
            if ceil <= 0 {
                continue;
            }
            let demand_value = demand.get(node_id).copied().unwrap_or(0);
            if demand_value <= ceil {
                continue;
            }
            stats.nodes_scaled += 1;
            if fitted_sums.get(node_id).copied().unwrap_or(0) > ceil {
                stats.floor_bound_nodes += 1;
            }
        }
    }

    stats.circuits_scaled = changed.len() as u64;
    stats
}

#[cfg(test)]
mod commit_fit_tests {
    use super::*;
    use serde_json::json;

    fn circuit(id: &str, parent: &str, down: f32, up: f32) -> TopologyShapingCircuitInput {
        TopologyShapingCircuitInput {
            circuit_id: id.to_string(),
            circuit_name: id.to_string(),
            effective_parent_node_id: parent.to_string(),
            effective_parent_node_name: parent.to_string(),
            download_min_mbps: down,
            download_max_mbps: down.max(10.0),
            upload_min_mbps: up,
            upload_max_mbps: up.max(10.0),
            ..Default::default()
        }
    }

    fn kbps(mbps: f32) -> i64 {
        (f64::from(mbps) * 1000.0).round() as i64
    }

    fn ab_tree(b_ceil: u64) -> Value {
        json!({
            "A": {
                "id": "node-a", "name": "A",
                "downloadBandwidthMbps": 15, "uploadBandwidthMbps": 15,
                "children": {
                    "B": {
                        "id": "node-b", "name": "B",
                        "downloadBandwidthMbps": b_ceil, "uploadBandwidthMbps": b_ceil
                    }
                }
            }
        })
    }

    /// The worked example: A 15/15, B 15/15 with 3 x 10 Mbps, plus A's own
    /// 10 Mbps circuit. Leaf-demand rule: all four scale by 15/40.
    #[test]
    fn scales_all_four_leaves_by_the_strictest_ancestor() {
        let mut circuits = vec![
            circuit("c1", "node-b", 10.0, 10.0),
            circuit("c2", "node-b", 10.0, 10.0),
            circuit("c3", "node-b", 10.0, 10.0),
            circuit("c4", "node-a", 10.0, 10.0),
        ];
        let stats = fit_circuit_minimums(Some(&ab_tree(15)), &mut circuits, true);
        for c in &circuits {
            assert_eq!(kbps(c.download_min_mbps), 3_750, "{}", c.circuit_id);
            assert_eq!(kbps(c.upload_min_mbps), 3_750, "{}", c.circuit_id);
            assert_eq!(kbps(c.download_max_mbps), 10_000, "max never moves");
        }
        assert_eq!(stats.circuits_scaled, 4);
        assert_eq!(stats.nodes_scaled, 4, "A and B, both directions");
        assert_eq!(stats.floor_bound_nodes, 0);
    }

    #[test]
    fn a_tighter_descendant_ceil_wins_for_its_subtree_only() {
        let mut circuits = vec![
            circuit("c1", "node-b", 10.0, 10.0),
            circuit("c2", "node-b", 10.0, 10.0),
            circuit("c3", "node-b", 10.0, 10.0),
            circuit("c4", "node-a", 10.0, 10.0),
        ];
        let _ = fit_circuit_minimums(Some(&ab_tree(10)), &mut circuits, true);
        for c in &circuits[..3] {
            assert_eq!(kbps(c.download_min_mbps), 3_333, "{}", c.circuit_id);
        }
        assert_eq!(kbps(circuits[3].download_min_mbps), 3_750);
    }

    #[test]
    fn leaves_a_fitting_tree_byte_identical() {
        let mut circuits = vec![
            circuit("c1", "node-b", 5.0, 5.0),
            circuit("c2", "node-a", 5.0, 5.0),
        ];
        let before: Vec<(u32, u32)> = circuits
            .iter()
            .map(|c| (c.download_min_mbps.to_bits(), c.upload_min_mbps.to_bits()))
            .collect();
        let stats = fit_circuit_minimums(Some(&ab_tree(15)), &mut circuits, true);
        let after: Vec<(u32, u32)> = circuits
            .iter()
            .map(|c| (c.download_min_mbps.to_bits(), c.upload_min_mbps.to_bits()))
            .collect();
        assert_eq!(before, after);
        assert!(stats.is_empty());
    }

    #[test]
    fn skips_a_node_without_a_ceiling() {
        let mut circuits = vec![
            circuit("c1", "node-x", 10.0, 10.0),
            circuit("c2", "node-x", 10.0, 10.0),
        ];
        let tree = json!({ "X": { "id": "node-x", "name": "X" } });
        let stats = fit_circuit_minimums(Some(&tree), &mut circuits, true);
        assert_eq!(kbps(circuits[0].download_min_mbps), 10_000);
        assert!(stats.is_empty());
    }

    #[test]
    fn floor_residual_is_counted_not_refused() {
        // Ten 1 Mbps circuits under a 5 Mbps node: each term is 500 kbps, the
        // floor keeps them at 1 Mbps, so the node stays over its ceil.
        let mut circuits: Vec<_> = (0..10)
            .map(|index| circuit(&format!("c{index}"), "node-a", 1.0, 1.0))
            .collect();
        let tree = json!({
            "A": { "id": "node-a", "name": "A",
                   "downloadBandwidthMbps": 5, "uploadBandwidthMbps": 5 }
        });
        let stats = fit_circuit_minimums(Some(&tree), &mut circuits, true);
        assert_eq!(kbps(circuits[0].download_min_mbps), 1_000);
        assert_eq!(stats.circuits_scaled, 0);
        assert!(stats.floor_bound_nodes >= 1);
        assert!(!stats.is_empty());
    }

    #[test]
    fn zero_minimums_stay_zero_and_do_not_count() {
        let mut circuits = vec![
            circuit("off", "node-a", 0.0, 0.0),
            circuit("big", "node-a", 10.0, 10.0),
        ];
        let tree = json!({
            "A": { "id": "node-a", "name": "A",
                   "downloadBandwidthMbps": 5, "uploadBandwidthMbps": 5 }
        });
        let _ = fit_circuit_minimums(Some(&tree), &mut circuits, true);
        assert_eq!(kbps(circuits[0].download_min_mbps), 0);
        assert_eq!(kbps(circuits[1].download_min_mbps), 5_000);
    }

    #[test]
    fn sub_mbps_minimums_are_never_increased() {
        let mut circuits = vec![
            circuit("tiny", "node-a", 0.5, 0.5),
            circuit("big", "node-a", 10.0, 10.0),
        ];
        let tree = json!({
            "A": { "id": "node-a", "name": "A",
                   "downloadBandwidthMbps": 1, "uploadBandwidthMbps": 1 }
        });
        let _ = fit_circuit_minimums(Some(&tree), &mut circuits, true);
        assert_eq!(kbps(circuits[0].download_min_mbps), 500);
        assert_eq!(kbps(circuits[1].download_min_mbps), 1_000);
    }

    #[test]
    fn upload_fits_independently() {
        let mut circuits = vec![circuit("c1", "node-a", 1.0, 10.0)];
        let tree = json!({
            "A": { "id": "node-a", "name": "A",
                   "downloadBandwidthMbps": 100, "uploadBandwidthMbps": 5 }
        });
        let _ = fit_circuit_minimums(Some(&tree), &mut circuits, true);
        assert_eq!(kbps(circuits[0].download_min_mbps), 1_000);
        assert_eq!(kbps(circuits[0].upload_min_mbps), 5_000);
    }

    #[test]
    fn apply_false_is_a_no_op() {
        let mut circuits = vec![circuit("c1", "node-a", 10.0, 10.0)];
        let stats = fit_circuit_minimums(Some(&ab_tree(15)), &mut circuits, false);
        assert_eq!(kbps(circuits[0].download_min_mbps), 10_000);
        assert!(stats.is_empty());
    }

    #[test]
    fn unresolved_parents_are_counted() {
        let mut circuits = vec![circuit("c1", "", 10.0, 10.0)];
        let stats = fit_circuit_minimums(Some(&ab_tree(15)), &mut circuits, true);
        assert_eq!(stats.circuits_unfit, 1);
        assert_eq!(kbps(circuits[0].download_min_mbps), 10_000);
    }
}
