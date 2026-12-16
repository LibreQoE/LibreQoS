use crate::shaped_devices_tracker::circuit_live::{
    CircuitLiveSnapshot, fresh_circuit_live_snapshot,
};
use crate::shaped_devices_tracker::effective_parent_for_circuit;
use fxhash::{FxHashMap, FxHashSet};
use lqos_api::api::{EthernetCapBadge, ethernet_cap_badge_map};
use lqos_config::ShapedDevice;
use lqos_utils::normalize_circuit_id_key;
use lqos_utils::units::{DownUpOrder, TcpRetransmitSample};
use serde::{Deserialize, Deserializer, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};

const DEFAULT_ATTACHED_CIRCUITS_PAGE_SIZE: usize = 100;
const MAX_ATTACHED_CIRCUITS_PAGE_SIZE: usize = 250;

fn deserialize_optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum MaybeString {
        String(String),
        Null,
    }

    Ok(match Option::<MaybeString>::deserialize(deserializer)? {
        Some(MaybeString::String(value)) => Some(value),
        Some(MaybeString::Null) | None => None,
    })
}

/// Sort options for the tree page's attached-circuits table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum TreeAttachedCircuitsSort {
    CircuitName,
    LastSeen,
    ThroughputDown,
    ThroughputUp,
}

/// Query for the selected node's attached-circuits table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TreeAttachedCircuitsQuery {
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub node_id: Option<String>,
    pub node_path: Option<Vec<String>>,
    pub page: Option<usize>,
    pub page_size: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub search: Option<String>,
    pub sort: Option<TreeAttachedCircuitsSort>,
    pub descending: Option<bool>,
}

/// One aggregated circuit row for the tree page's attached-circuits table.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TreeAttachedCircuitRow {
    pub circuit_id: String,
    pub circuit_name: String,
    /// Optional Ethernet speed-cap advisory badge when this circuit was auto-capped.
    pub ethernet_cap_badge: Option<EthernetCapBadge>,
    pub parent_node: String,
    pub device_names: Vec<String>,
    pub ip_addrs: Vec<String>,
    pub plan_mbps: DownUpOrder<f32>,
    pub bytes_per_second: DownUpOrder<u64>,
    pub rtt_current_p50_nanos: DownUpOrder<Option<u64>>,
    pub qoo: DownUpOrder<Option<f32>>,
    pub tcp_retransmit_sample: DownUpOrder<TcpRetransmitSample>,
    pub last_seen_nanos: u64,
}

/// One server-paged response for the selected node's attached circuits.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TreeAttachedCircuitsPage {
    pub query: TreeAttachedCircuitsQuery,
    pub total_rows: usize,
    pub rows: Vec<TreeAttachedCircuitRow>,
}

#[derive(Clone, Debug, Default)]
struct SelectedNodeMatcher {
    node_name: String,
    node_id: Option<String>,
    /// The selected node IS a circuit-type tree node (the T1 tree
    /// carries one per circuit): the panel should show that circuit
    /// itself, not circuits parented under it.
    is_circuit_node: bool,
}

#[derive(Clone, Debug, Default)]
struct CircuitRowAccumulator {
    circuit_id: String,
    circuit_name: String,
    parent_node: String,
    device_names: FxHashSet<String>,
    ip_addrs: FxHashSet<String>,
    plan_mbps: DownUpOrder<f32>,
}

fn normalized_page_size(query: &TreeAttachedCircuitsQuery) -> usize {
    query
        .page_size
        .unwrap_or(DEFAULT_ATTACHED_CIRCUITS_PAGE_SIZE)
        .clamp(1, MAX_ATTACHED_CIRCUITS_PAGE_SIZE)
}

fn build_selected_node_matcher(query: &TreeAttachedCircuitsQuery) -> Option<SelectedNodeMatcher> {
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes = net_json.get_nodes_when_ready();

        if let Some(node_id) = query.node_id.as_deref()
            && let Some(node) = nodes
                .iter()
                .find(|node| node.id.as_deref() == Some(node_id))
        {
            return Some(SelectedNodeMatcher {
                node_name: node.name.clone(),
                node_id: node.id.clone(),
                is_circuit_node: node.node_type.as_deref() == Some("circuit"),
            });
        }

        let node_path = query.node_path.as_ref()?;
        if node_path.is_empty() {
            return None;
        }

        nodes.iter().find_map(|node| {
            let path = if node.name == "Root" {
                vec!["Root".to_string()]
            } else {
                let parent_indexes = if node.parents.is_empty() {
                    vec![node.immediate_parent.unwrap_or(0)]
                } else {
                    node.parents.clone()
                };
                let mut names = Vec::new();
                for idx in parent_indexes {
                    let parent = nodes.get(idx)?;
                    names.push(parent.name.clone());
                }
                if names.last() != Some(&node.name) {
                    names.push(node.name.clone());
                }
                names
            };

            if &path == node_path {
                Some(SelectedNodeMatcher {
                    node_name: node.name.clone(),
                    node_id: node.id.clone(),
                    is_circuit_node: node.node_type.as_deref() == Some("circuit"),
                })
            } else {
                None
            }
        })
    })
}

fn format_ipv4(addr: Ipv4Addr, prefix: u32) -> String {
    if prefix >= 32 {
        addr.to_string()
    } else {
        format!("{addr}/{prefix}")
    }
}

fn format_ipv6(addr: Ipv6Addr, prefix: u32) -> String {
    if prefix >= 128 {
        addr.to_string()
    } else {
        format!("{addr}/{prefix}")
    }
}

fn circuit_parent_matches_selected_node(
    matcher: &SelectedNodeMatcher,
    parent_name: &str,
    parent_id: Option<&str>,
) -> bool {
    let trimmed_id = parent_id.map(str::trim).filter(|id| !id.is_empty());
    let matcher_id = matcher
        .node_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let (Some(parent_id), Some(selected_id)) = (trimmed_id, matcher_id) {
        return parent_id == selected_id;
    }

    let trimmed_name = parent_name.trim();
    !trimmed_name.is_empty() && trimmed_name == matcher.node_name
}

/// Circuit-node tree fallback (driver demo finding 2026-09-08): the
/// T1 tree carries a circuit-type node per circuit whose immediate
/// parent IS the circuit's tree parent — even when NAME resolution
/// misses (artifact-id node names vs legacy CSV names). Returns the
/// human CSV parent name for display + the resolved parent id for
/// matching.
fn circuit_node_tree_parent(
    circuit_id: &str,
    human_parent_name: &str,
) -> Option<(String, Option<String>)> {
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes = net_json.get_nodes_when_ready();
        let circuit_node = nodes.iter().find(|node| {
            node.node_type.as_deref() == Some("circuit")
                && (node.name == circuit_id || node.id.as_deref() == Some(circuit_id))
        })?;
        let parent = nodes.get(circuit_node.immediate_parent?)?;
        Some((human_parent_name.to_string(), parent.id.clone()))
    })
}

fn effective_or_canonical_parent(device: &ShapedDevice) -> Option<(String, Option<String>)> {
    if let Some(runtime_parent) = effective_parent_for_circuit(&device.circuit_id) {
        return Some((runtime_parent.name, runtime_parent.id));
    }

    lqos_network_devices::resolve_parent_node_reference(
        &device.parent_node,
        device.parent_node_id.as_deref(),
    )
    .map(|resolved| (resolved.name, resolved.id))
    .or_else(|| {
        let trimmed = device.parent_node.trim();
        if trimmed.is_empty() {
            return circuit_node_tree_parent(&device.circuit_id, "");
        }
        if device.parent_node_id.is_some() {
            return Some((trimmed.to_string(), device.parent_node_id.clone()));
        }
        // Name known, id unknown: the tree fallback supplies the id
        // (matching), keeping the human CSV name for display; if even
        // the tree lacks the circuit node, degrade to name-only.
        circuit_node_tree_parent(&device.circuit_id, trimmed)
            .or_else(|| Some((trimmed.to_string(), None)))
    })
}

fn aggregate_attached_circuit_rows<'a>(
    matcher: &SelectedNodeMatcher,
    shaped_devices: impl IntoIterator<Item = &'a ShapedDevice>,
) -> Vec<CircuitRowAccumulator> {
    let mut rows: FxHashMap<String, CircuitRowAccumulator> = FxHashMap::default();

    for device in shaped_devices {
        if device.circuit_id.trim().is_empty() {
            continue;
        }
        let Some((parent_name, parent_id)) = effective_or_canonical_parent(device) else {
            continue;
        };
        // Driver demo finding (2026-09-08): a CIRCUIT-type tree node
        // represents the circuit itself — show it even though no
        // circuit is *parented under* it.
        let circuit_itself = matcher.is_circuit_node
            && (matcher.node_id.as_deref() == Some(device.circuit_id.as_str())
                || matcher.node_name == device.circuit_id);
        if !circuit_itself
            && !circuit_parent_matches_selected_node(matcher, &parent_name, parent_id.as_deref())
        {
            continue;
        }

        let entry =
            rows.entry(device.circuit_id.clone())
                .or_insert_with(|| CircuitRowAccumulator {
                    circuit_id: device.circuit_id.clone(),
                    circuit_name: device.circuit_name.clone(),
                    parent_node: parent_name.clone(),
                    ..CircuitRowAccumulator::default()
                });
        if entry.circuit_name.is_empty() {
            entry.circuit_name = device.circuit_name.clone();
        }
        if entry.parent_node.is_empty() {
            entry.parent_node = parent_name;
        }
        if !device.device_name.trim().is_empty() {
            entry.device_names.insert(device.device_name.clone());
        }
        for (addr, prefix) in &device.ipv4 {
            entry.ip_addrs.insert(format_ipv4(*addr, *prefix));
        }
        for (addr, prefix) in &device.ipv6 {
            entry.ip_addrs.insert(format_ipv6(*addr, *prefix));
        }
        entry.plan_mbps.down = entry.plan_mbps.down.max(device.download_max_mbps.round());
        entry.plan_mbps.up = entry.plan_mbps.up.max(device.upload_max_mbps.round());
    }

    let mut rows: Vec<CircuitRowAccumulator> = rows.into_values().collect();
    rows.sort_by(|left, right| {
        left.circuit_name
            .cmp(&right.circuit_name)
            .then_with(|| left.circuit_id.cmp(&right.circuit_id))
    });
    rows
}

/// What the loaded network map says about one selected node id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeCircuitNodeLookup {
    /// No network map has been loaded yet, so the id cannot be judged.
    NotReady,
    /// A network map is loaded and no node carries this stable id.
    Unknown,
    /// A node in the loaded map carries this stable id.
    Known,
}

/// The classification decision, pure over the stable ids a loaded map carries.
///
/// No ids at all means the map has not loaded (a loaded `network.json` always has
/// at least its synthetic root), which is "not ready" — never "unknown", because
/// answering 404 at boot would be wrong. Node identity is the stable id only,
/// exactly as [`build_selected_node_matcher`] tests it.
pub fn classify_node<'a>(
    mut known_ids: impl Iterator<Item = Option<&'a str>>,
    node_id: &str,
) -> TreeCircuitNodeLookup {
    let Some(first) = known_ids.next() else {
        return TreeCircuitNodeLookup::NotReady;
    };
    if first == Some(node_id) || known_ids.any(|id| id == Some(node_id)) {
        TreeCircuitNodeLookup::Known
    } else {
        TreeCircuitNodeLookup::Unknown
    }
}

/// Classifies a selected node id against the loaded network map.
///
/// The attached-circuits page cannot answer this itself: an unknown id and a node
/// with no attached circuits both produce an empty row list, and the API must
/// answer 404 for the first and an empty page for the second.
pub fn tree_node_lookup(node_id: &str) -> TreeCircuitNodeLookup {
    lqos_network_devices::with_network_json_read(|net_json| {
        classify_node(
            net_json
                .get_nodes_when_ready()
                .iter()
                .map(|node| node.id.as_deref()),
            node_id,
        )
    })
}

/// One page of the selected node's attached circuits, plus which of its circuits
/// the daemon's live snapshot actually carried a row for.
///
/// The page's columns default an absent live row to zero (the table renders a
/// dash), so presence cannot be recovered from the page. A consumer that must
/// publish "not measured" as `null` — the `/api/v3` tree document — reads it here,
/// from the same snapshot the rows were built from.
pub struct TreeAttachedCircuitsPageWithLive {
    /// The page exactly as the tree table receives it.
    pub page: TreeAttachedCircuitsPage,
    /// Circuit ids among `page.rows` that had a live row in the snapshot.
    pub live_circuit_ids: FxHashSet<String>,
}

/// Returns one filtered, sorted page of circuits attached to the selected tree node.
pub fn tree_attached_circuits(query: TreeAttachedCircuitsQuery) -> TreeAttachedCircuitsPage {
    let snapshot = fresh_circuit_live_snapshot();
    build_attached_page(query, &snapshot)
}

/// [`tree_attached_circuits`], with the live presence of each published row.
///
/// Side effects: may refresh the shared circuit-live snapshot if it is stale, as
/// the page does.
pub fn tree_attached_circuits_with_live(
    query: TreeAttachedCircuitsQuery,
) -> TreeAttachedCircuitsPageWithLive {
    let snapshot = fresh_circuit_live_snapshot();
    let page = build_attached_page(query, &snapshot);
    let live_circuit_ids = page
        .rows
        .iter()
        .map(|row| row.circuit_id.as_str())
        .filter(|circuit_id| snapshot.by_circuit_id.contains_key(*circuit_id))
        .map(ToOwned::to_owned)
        .collect();
    TreeAttachedCircuitsPageWithLive {
        page,
        live_circuit_ids,
    }
}

fn build_attached_page(
    query: TreeAttachedCircuitsQuery,
    snapshot: &CircuitLiveSnapshot,
) -> TreeAttachedCircuitsPage {
    let page = query.page.unwrap_or(0);
    let page_size = normalized_page_size(&query);
    let search = query.search.as_deref().unwrap_or("").trim().to_lowercase();
    let sort = query
        .sort
        .clone()
        .unwrap_or(TreeAttachedCircuitsSort::CircuitName);
    let descending = query.descending.unwrap_or(false);
    let matcher = build_selected_node_matcher(&query);

    let ethernet_badges = ethernet_cap_badge_map();
    let catalog = lqos_network_devices::network_devices_catalog();
    let mut rows: Vec<TreeAttachedCircuitRow> = matcher
        .as_ref()
        .map(|matcher| {
            aggregate_attached_circuit_rows(matcher, catalog.iter_all_devices())
                .into_iter()
                .map(|row| {
                    let live = snapshot.by_circuit_id.get(&row.circuit_id);
                    TreeAttachedCircuitRow {
                        circuit_id: row.circuit_id.clone(),
                        circuit_name: row.circuit_name.clone(),
                        ethernet_cap_badge: ethernet_badges
                            .get(&normalize_circuit_id_key(&row.circuit_id))
                            .cloned(),
                        parent_node: live
                            .map(|live| live.parent_node.clone())
                            .filter(|parent| !parent.trim().is_empty())
                            .unwrap_or(row.parent_node),
                        device_names: live.map(|live| live.device_names.clone()).unwrap_or_else(
                            || {
                                let mut names: Vec<String> = row.device_names.into_iter().collect();
                                names.sort_unstable();
                                names
                            },
                        ),
                        ip_addrs: live.map(|live| live.ip_addrs.clone()).unwrap_or_else(|| {
                            let mut addrs: Vec<String> = row.ip_addrs.into_iter().collect();
                            addrs.sort_unstable();
                            addrs
                        }),
                        plan_mbps: live.map(|live| live.plan_mbps).unwrap_or(row.plan_mbps),
                        bytes_per_second: live
                            .map(|live| live.bytes_per_second)
                            .unwrap_or_default(),
                        rtt_current_p50_nanos: live
                            .map(|live| live.rtt_current_p50_nanos)
                            .unwrap_or_default(),
                        qoo: live.map(|live| live.qoo).unwrap_or_default(),
                        tcp_retransmit_sample: live
                            .map(|live| live.tcp_retransmit_sample)
                            .unwrap_or_default(),
                        last_seen_nanos: live.map(|live| live.last_seen_nanos).unwrap_or(u64::MAX),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    if !search.is_empty() {
        rows.retain(|row| {
            row.circuit_name.to_lowercase().contains(&search)
                || row.circuit_id.to_lowercase().contains(&search)
                || row.parent_node.to_lowercase().contains(&search)
                || row
                    .device_names
                    .iter()
                    .any(|name| name.to_lowercase().contains(&search))
                || row
                    .ip_addrs
                    .iter()
                    .any(|ip| ip.to_lowercase().contains(&search))
        });
    }

    rows.sort_by(|left, right| match sort {
        TreeAttachedCircuitsSort::CircuitName => left
            .circuit_name
            .cmp(&right.circuit_name)
            .then_with(|| left.circuit_id.cmp(&right.circuit_id)),
        TreeAttachedCircuitsSort::LastSeen => left
            .last_seen_nanos
            .cmp(&right.last_seen_nanos)
            .then_with(|| left.circuit_name.cmp(&right.circuit_name)),
        TreeAttachedCircuitsSort::ThroughputDown => left
            .bytes_per_second
            .down
            .cmp(&right.bytes_per_second.down)
            .then_with(|| left.circuit_name.cmp(&right.circuit_name)),
        TreeAttachedCircuitsSort::ThroughputUp => left
            .bytes_per_second
            .up
            .cmp(&right.bytes_per_second.up)
            .then_with(|| left.circuit_name.cmp(&right.circuit_name)),
    });
    if descending {
        rows.reverse();
    }

    let total_rows = rows.len();
    let start = page.saturating_mul(page_size);
    let rows = if start >= total_rows {
        Vec::new()
    } else {
        let end = (start + page_size).min(total_rows);
        rows[start..end].to_vec()
    };

    TreeAttachedCircuitsPage {
        query: TreeAttachedCircuitsQuery {
            node_id: query.node_id,
            node_path: query.node_path,
            page: Some(page),
            page_size: Some(page_size),
            search: if search.is_empty() {
                None
            } else {
                query.search
            },
            sort: Some(sort),
            descending: Some(descending),
        },
        total_rows,
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lqos_config::ConfigShapedDevices;
    use std::str::FromStr;

    fn sample_device(
        circuit_id: &str,
        circuit_name: &str,
        device_id: &str,
        device_name: &str,
        parent_node: &str,
        parent_node_id: Option<&str>,
        ipv4: &[&str],
    ) -> ShapedDevice {
        ShapedDevice {
            circuit_id: circuit_id.to_string(),
            circuit_name: circuit_name.to_string(),
            device_id: device_id.to_string(),
            device_name: device_name.to_string(),
            parent_node: parent_node.to_string(),
            parent_node_id: parent_node_id.map(str::to_string),
            ipv4: ipv4
                .iter()
                .map(|value| {
                    (
                        Ipv4Addr::from_str(value).expect("test IPv4 addresses should parse"),
                        32,
                    )
                })
                .collect(),
            download_max_mbps: 100.0,
            upload_max_mbps: 50.0,
            ..ShapedDevice::default()
        }
    }

    /// An unloaded map is `NotReady`, never `Unknown`: the API must not answer
    /// 404 for a valid node during startup or a `network.json` reload.
    #[test]
    fn an_unloaded_map_is_not_ready_and_never_unknown() {
        let empty: [Option<&str>; 0] = [];
        assert_eq!(
            classify_node(empty.iter().copied(), "site-1"),
            TreeCircuitNodeLookup::NotReady
        );

        let loaded = [None, Some("site-1"), Some("site-2")];
        assert_eq!(
            classify_node(loaded.iter().copied(), "site-1"),
            TreeCircuitNodeLookup::Known
        );
        assert_eq!(
            classify_node(loaded.iter().copied(), "site-9"),
            TreeCircuitNodeLookup::Unknown,
            "a loaded map that lacks the id is a genuine unknown"
        );
        let nameless_root = [None];
        assert_eq!(
            classify_node(nameless_root.iter().copied(), "site-1"),
            TreeCircuitNodeLookup::Unknown,
            "a map with no ids is still loaded, so the id is genuinely absent"
        );
    }

    #[test]
    fn aggregate_attached_rows_include_only_directly_attached_circuits() {
        let matcher = SelectedNodeMatcher {
            node_name: "Parent A".to_string(),
            node_id: Some("node-a".to_string()),
            is_circuit_node: false,
        };
        let shaped_devices = ConfigShapedDevices {
            devices: vec![
                sample_device(
                    "circuit-1",
                    "Circuit One",
                    "device-1",
                    "Device One",
                    "Parent A",
                    Some("node-a"),
                    &["100.64.0.1"],
                ),
                sample_device(
                    "circuit-1",
                    "Circuit One",
                    "device-2",
                    "Device Two",
                    "Parent A",
                    Some("node-a"),
                    &["100.64.0.2"],
                ),
                sample_device(
                    "circuit-child",
                    "Circuit Child",
                    "device-child",
                    "Device Child",
                    "Child A",
                    Some("node-child"),
                    &["100.64.0.9"],
                ),
                sample_device(
                    "circuit-2",
                    "Circuit Two",
                    "device-3",
                    "Device Three",
                    "Elsewhere",
                    Some("node-b"),
                    &["100.64.0.3"],
                ),
            ],
            ..ConfigShapedDevices::default()
        };

        let rows = aggregate_attached_circuit_rows(&matcher, shaped_devices.devices.iter());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].circuit_id, "circuit-1");
        assert_eq!(rows[0].circuit_name, "Circuit One");
        assert_eq!(rows[0].parent_node, "Parent A");
        assert_eq!(rows[0].device_names.len(), 2);
        assert_eq!(rows[0].ip_addrs.len(), 2);
    }

    /// Driver demo finding (2026-09-08): a CIRCUIT-type tree node
    /// represents the circuit itself — the panel shows it even though
    /// no circuit is parented UNDER that node.
    #[test]
    fn circuit_node_matcher_shows_the_circuit_itself() {
        let matcher = SelectedNodeMatcher {
            node_name: "circuit-1".to_string(),
            node_id: Some("circuit-1".to_string()),
            is_circuit_node: true,
        };
        let shaped_devices = ConfigShapedDevices {
            devices: vec![
                sample_device(
                    "circuit-1",
                    "Circuit One",
                    "device-1",
                    "Device One",
                    "Parent A",
                    Some("node-a"),
                    &["100.64.0.1"],
                ),
                sample_device(
                    "circuit-2",
                    "Circuit Two",
                    "device-3",
                    "Device Three",
                    "Elsewhere",
                    Some("node-b"),
                    &["100.64.0.3"],
                ),
            ],
            ..ConfigShapedDevices::default()
        };

        let rows = aggregate_attached_circuit_rows(&matcher, shaped_devices.devices.iter());
        assert_eq!(rows.len(), 1, "the circuit node shows its own circuit only");
        assert_eq!(rows[0].circuit_id, "circuit-1");
        assert!(rows[0].device_names.contains("Device One"));
    }
}
