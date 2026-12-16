use crate::node_manager::local_api::network_tree_lite::NetworkTreeLiteNode;
use anyhow::Result;
use arc_swap::ArcSwap;
use fxhash::{FxHashMap, FxHashSet};
use lqos_bus::{BusResponse, Circuit};
#[cfg(test)]
use lqos_config::load_active_runtime_shaping_inputs;
use lqos_config::{
    NetworkJsonNode, NetworkJsonTransport, ShapedDevice, TopologyRuntimeShapingPayloadIdentity,
    TopologyRuntimeStatusFile, TopologyShapingInputsFile,
    load_active_runtime_shaping_inputs_from_status, load_config, topology_runtime_status_path,
};
use lqos_utils::file_watcher::FileWatcher;
use lqos_utils::hash_to_i64;
use lqos_utils::rtt::{FlowbeeEffectiveDirection, RttBucket};
use lqos_utils::units::{DownUpOrder, down_up_retransmit_sample};
use lqos_utils::unix_time::time_since_boot;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;
use tracing::{debug, error, warn};

#[cfg(test)]
use anyhow::Context;
#[cfg(test)]
use lqos_config::ConfigShapedDevices;
#[cfg(test)]
use std::net::{Ipv4Addr, Ipv6Addr};

pub mod circuit_live;
use crate::throughput_tracker::THROUGHPUT_TRACKER;
pub use circuit_live::CircuitLiveSnapshot;

pub static CIRCUIT_LIVE_SNAPSHOT: Lazy<ArcSwap<CircuitLiveSnapshot>> =
    Lazy::new(|| ArcSwap::new(Arc::new(CircuitLiveSnapshot::default())));
pub static CIRCUIT_LIVE_LAST_REFRESH_SECS: AtomicU64 = AtomicU64::new(0);
pub static CIRCUIT_LIVE_REFRESH_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));
pub static EFFECTIVE_CIRCUIT_PARENTS: Lazy<ArcSwap<FxHashMap<String, RuntimeCircuitParent>>> =
    Lazy::new(|| ArcSwap::new(Arc::new(FxHashMap::default())));
static LAST_TOPOLOGY_STATUS_IDENTITY: Lazy<Mutex<Option<TopologyRuntimeShapingPayloadIdentity>>> =
    Lazy::new(|| Mutex::new(None));
#[cfg(test)]
static CIRCUIT_SNAPSHOT_TEST_HOOK: Lazy<
    Mutex<Option<(std::thread::ThreadId, std::sync::mpsc::Sender<()>)>>,
> = Lazy::new(|| Mutex::new(None));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeCircuitParent {
    pub name: String,
    pub id: Option<String>,
}

pub(crate) fn invalidate_circuit_live_snapshot() {
    CIRCUIT_LIVE_LAST_REFRESH_SECS.store(0, std::sync::atomic::Ordering::Release);
}

pub(crate) fn invalidate_executive_cache_snapshot() {
    crate::node_manager::invalidate_executive_cache_snapshot();
}

fn non_empty_circuit_id_key(circuit_id: &str) -> Option<String> {
    let key = lqos_utils::normalize_circuit_id_key(circuit_id);
    if key.is_empty() {
        None
    } else {
        Some(key)
    }
}

fn optional_trimmed_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn build_effective_circuit_parent_map(
    shaping_inputs: &TopologyShapingInputsFile,
) -> FxHashMap<String, RuntimeCircuitParent> {
    let mut by_circuit_id = FxHashMap::default();
    by_circuit_id.reserve(shaping_inputs.circuits.len());
    for circuit in &shaping_inputs.circuits {
        let Some(circuit_key) = non_empty_circuit_id_key(&circuit.circuit_id) else {
            continue;
        };
        let Some(parent_name) = optional_trimmed_string(&circuit.effective_parent_node_name) else {
            continue;
        };
        by_circuit_id
            .entry(circuit_key)
            .or_insert_with(|| RuntimeCircuitParent {
                name: parent_name,
                id: optional_trimmed_string(&circuit.effective_parent_node_id),
            });
    }
    by_circuit_id
}

fn publish_shaping_inputs(shaping_inputs: TopologyShapingInputsFile) {
    let effective_parents = build_effective_circuit_parent_map(&shaping_inputs);
    EFFECTIVE_CIRCUIT_PARENTS.store(Arc::new(effective_parents));
    invalidate_circuit_live_snapshot();
    invalidate_executive_cache_snapshot();
}

fn topology_status_identity(
    status: &TopologyRuntimeStatusFile,
) -> TopologyRuntimeShapingPayloadIdentity {
    status.shaping_payload_identity()
}

fn topology_status_identity_changed(identity: &TopologyRuntimeShapingPayloadIdentity) -> bool {
    LAST_TOPOLOGY_STATUS_IDENTITY.lock().as_ref() != Some(identity)
}

fn remember_topology_status_identity(identity: TopologyRuntimeShapingPayloadIdentity) {
    *LAST_TOPOLOGY_STATUS_IDENTITY.lock() = Some(identity);
}

#[cfg(test)]
fn parse_ipv4_entry(value: &str) -> Option<(Ipv4Addr, u32)> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (ip, cidr) = if let Some((ip, cidr)) = trimmed.split_once('/') {
        (ip.trim(), cidr.trim().parse().ok()?)
    } else {
        (trimmed, 32)
    };
    Some((ip.parse().ok()?, cidr))
}

#[cfg(test)]
fn parse_ipv6_entry(value: &str) -> Option<(Ipv6Addr, u32)> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (ip, cidr) = if let Some((ip, cidr)) = trimmed.split_once('/') {
        (ip.trim(), cidr.trim().parse().ok()?)
    } else {
        (trimmed, 128)
    };
    Some((ip.parse().ok()?, cidr))
}

#[cfg(test)]
fn parse_ipv4_list(values: &[String]) -> Vec<(Ipv4Addr, u32)> {
    values
        .iter()
        .filter_map(|value| parse_ipv4_entry(value))
        .collect()
}

#[cfg(test)]
fn parse_ipv6_list(values: &[String]) -> Vec<(Ipv6Addr, u32)> {
    values
        .iter()
        .filter_map(|value| parse_ipv6_entry(value))
        .collect()
}

#[cfg(test)]
fn shaped_devices_from_runtime_inputs(
    shaping_inputs: &TopologyShapingInputsFile,
) -> ConfigShapedDevices {
    let mut devices = Vec::new();
    for circuit in &shaping_inputs.circuits {
        let parent_node = optional_trimmed_string(&circuit.effective_parent_node_name)
            .or_else(|| circuit.logical_parent_node_name.clone())
            .unwrap_or_default();
        let parent_node_id = optional_trimmed_string(&circuit.effective_parent_node_id)
            .or_else(|| circuit.logical_parent_node_id.clone());
        for device in &circuit.devices {
            devices.push(ShapedDevice {
                circuit_id: circuit.circuit_id.clone(),
                circuit_name: circuit.circuit_name.clone(),
                device_id: device.device_id.clone(),
                device_name: device.device_name.clone(),
                parent_node: parent_node.clone(),
                parent_node_id: parent_node_id.clone(),
                anchor_node_id: circuit.anchor_node_id.clone(),
                mac: device.mac.clone(),
                ipv4: parse_ipv4_list(&device.ipv4),
                ipv6: parse_ipv6_list(&device.ipv6),
                download_min_mbps: circuit.download_min_mbps,
                upload_min_mbps: circuit.upload_min_mbps,
                download_max_mbps: circuit.download_max_mbps,
                upload_max_mbps: circuit.upload_max_mbps,
                comment: if device.comment.trim().is_empty() {
                    circuit.comment.clone()
                } else {
                    device.comment.clone()
                },
                sqm_override: circuit.sqm_override.clone(),
                ..ShapedDevice::default()
            });
        }
    }

    let mut shaped = ConfigShapedDevices::default();
    shaped.replace_with_new_data(devices);
    shaped
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(test)]
enum ShapedDevicesLoadSource {
    RuntimeShapingInputs,
    TopologyImport,
    ShapedDevicesCsv,
}

#[cfg(test)]
fn load_ready_runtime_shaping_inputs(
    config: &lqos_config::Config,
) -> Result<Option<TopologyShapingInputsFile>> {
    load_active_runtime_shaping_inputs(config)
        .context("Unable to load active runtime shaping inputs")
}

#[cfg(test)]
fn load_shaped_devices_from_preferred_source(
    config: &lqos_config::Config,
) -> Result<(ConfigShapedDevices, ShapedDevicesLoadSource)> {
    if let Some(shaping_inputs) = load_ready_runtime_shaping_inputs(config)? {
        return Ok((
            shaped_devices_from_runtime_inputs(&shaping_inputs),
            ShapedDevicesLoadSource::RuntimeShapingInputs,
        ));
    }

    // Phase C S4: the compiled import is the ONE source; the CSV is only the
    // bootstrap fallback while the runtime materializes the import.
    match lqos_topology_compile::TopologyImportFile::load(config) {
        Ok(Some(topology_import)) => {
            let shaped_devices = topology_import.into_imported_bundle().shaped_devices;
            if !shaped_devices.devices.is_empty() {
                return Ok((shaped_devices, ShapedDevicesLoadSource::TopologyImport));
            }
            debug!(
                "topology_import.json contained 0 shaped devices; falling back to ShapedDevices.csv"
            );
        }
        Ok(None) => {
            debug!("topology_import.json missing; falling back to ShapedDevices.csv");
        }
        Err(err) => {
            debug!(
                "Unable to load topology_import.json ({err}); falling back to ShapedDevices.csv"
            );
        }
    }

    let shaped_devices =
        ConfigShapedDevices::load_for_config(config).context("Unable to load ShapedDevices.csv")?;
    Ok((shaped_devices, ShapedDevicesLoadSource::ShapedDevicesCsv))
}
fn load_topology_runtime_status_payload() {
    let Ok(config) = load_config() else {
        warn!("Unable to load LibreQoS config while loading topology runtime status");
        return;
    };
    // Rung 1.5 §1.5: refresh the E2-backed effective-rate caches alongside the
    // status payload (E2 is published in the same round).
    crate::e2_rates::refresh(config.as_ref());
    let status = match TopologyRuntimeStatusFile::load(config.as_ref()) {
        Ok(status) => status,
        Err(err) => {
            warn!(
                "Unable to load topology_runtime_status.json: {err}; keeping last-known-good effective parent cache"
            );
            return;
        }
    };
    let identity = topology_status_identity(&status);
    if !topology_status_identity_changed(&identity) {
        debug!("Topology runtime status changed without shaping payload identity change");
        return;
    }
    let custody = lqos_topology::verify_published_shaping_generation(config.as_ref());
    let custody_ok = matches!(
        &custody,
        Ok(lqos_topology::ShapingGenerationVerification {
            verified: Some(true),
            ..
        })
    );
    if !custody_ok {
        // §0b (the coordinator rev 2996; the reviewer R1-R4): NAME the failing custody leg + the
        // two compared values so the residual is attributable (measurement-only).
        match &custody {
            Ok(verification) => warn!(
                "Topology custody verify failed (world/generation/artifact); failed_leg={} expected={:?} actual={:?}; keeping last-known-good effective parent cache",
                verification
                    .failed_leg
                    .map(|leg| leg.as_str())
                    .unwrap_or("none"),
                verification.expected_value,
                verification.actual_value,
            ),
            Err(err) => warn!(
                "Topology custody verify failed (world/generation/artifact); failed_leg=verify_error ({err}); keeping last-known-good effective parent cache"
            ),
        }
        remember_topology_status_identity(identity);
        return;
    }
    match load_active_runtime_shaping_inputs_from_status(config.as_ref(), &status) {
        Ok(Some(shaping_inputs)) => {
            debug!("Loaded shaping inputs from active runtime status");
            publish_shaping_inputs(shaping_inputs);
            remember_topology_status_identity(identity);
        }
        Ok(None) => {
            // Preserve the last known-good parent map so a transient publication
            // race or temporary read failure does not blank topology overlays
            // between runtime writes. Phase C S4: always preserve — the clear
            // arm retired with the mode.
            debug!(
                "No active runtime shaping inputs published; keeping last-known-good effective parent cache"
            );
            remember_topology_status_identity(identity);
        }
        Err(err) => {
            warn!(
                "Unable to load shaping_inputs.json: {err}; keeping last-known-good effective parent cache"
            );
        }
    }
}

pub fn topology_runtime_status_watcher() -> Result<()> {
    std::thread::Builder::new()
        .name("Topology Runtime Status Watcher".to_string())
        .spawn(|| {
            debug!("Watching for topology_runtime_status.json changes");
            if let Err(e) = watch_for_topology_runtime_status_changing() {
                error!("Error watching topology_runtime_status.json: {:?}", e);
            }
        })?;
    Ok(())
}

fn watch_for_topology_runtime_status_changing() -> Result<()> {
    let Ok(config) = load_config() else {
        error!("Unable to load LibreQoS config to watch topology_runtime_status.json");
        return Err(anyhow::Error::msg(
            "Unable to load LibreQoS config for topology_runtime_status.json",
        ));
    };
    let watch_path = topology_runtime_status_path(config.as_ref());

    let mut watcher = FileWatcher::new("topology_runtime_status.json", watch_path);
    watcher.set_file_exists_callback(load_topology_runtime_status_payload);
    watcher.set_file_created_callback(load_topology_runtime_status_payload);
    watcher.set_file_changed_callback(load_topology_runtime_status_payload);
    loop {
        let result = watcher.watch();
        debug!("topology_runtime_status.json watcher returned: {result:?}");
    }
}

/// Returns the current effective-parent snapshot.
///
/// `publish_shaping_inputs` replaces the map wholesale, so `Arc` identity
/// identifies a publication: it is the invalidation signal for any cache
/// derived from this map.
pub(crate) fn effective_circuit_parents_snapshot() -> Arc<FxHashMap<String, RuntimeCircuitParent>> {
    EFFECTIVE_CIRCUIT_PARENTS.load_full()
}

/// Looks an effective parent up in a snapshot obtained from
/// [`effective_circuit_parents_snapshot`], normalizing the circuit id exactly
/// as the global lookup does.
pub(crate) fn effective_parent_for_circuit_in<'a>(
    parents: &'a FxHashMap<String, RuntimeCircuitParent>,
    circuit_id: &str,
) -> Option<&'a RuntimeCircuitParent> {
    let circuit_key = non_empty_circuit_id_key(circuit_id)?;
    parents.get(&circuit_key)
}

pub fn effective_parent_for_circuit(circuit_id: &str) -> Option<RuntimeCircuitParent> {
    let parents = effective_circuit_parents_snapshot();
    effective_parent_for_circuit_in(&parents, circuit_id).cloned()
}

#[derive(Clone, Copy, Debug, Default)]
struct NetworkTreeSummary {
    subtree_site_count: u32,
    subtree_circuit_count: u32,
    subtree_device_count: u32,
}

/// Clones a network node into its transport form and overlays effective inherited limits when
/// the active queue structure contains a matching node entry.
pub fn node_to_transport(node: &NetworkJsonNode) -> NetworkJsonTransport {
    node_to_transport_with_summary(node, NetworkTreeSummary::default())
}

fn node_to_transport_with_summary(
    node: &NetworkJsonNode,
    summary: NetworkTreeSummary,
) -> NetworkJsonTransport {
    let mut transport = node.clone_to_transit();
    transport.configured_max_throughput = node.max_throughput;
    // Rung 1.5 §1.5: the effective-rate overlay reads E2 (the Rust-native
    // source) via the e2_rates cache, keyed on the E2 display name/id — the
    // zero-CSV world now populates. The legacy queuingStructure.json
    // effective-rate overlay was retired in K2 slice 0.
    transport.effective_max_throughput = crate::e2_rates::node_rate(&node.name);
    transport.subtree_site_count = summary.subtree_site_count;
    transport.subtree_circuit_count = summary.subtree_circuit_count;
    transport.subtree_device_count = summary.subtree_device_count;
    // §`lqos-74t.47.1.4`: unify the full tree QoQ onto `circuit_qoo` too.
    transport.qoo = tree_node_qoo(node);
    // The synthetic Root carries (0, 0) from the builder; display the
    // configured link rate (`Config::bandwidth_mbps`, the documented single
    // source) instead of "Unlimited".
    let root_rates = is_synthetic_root(node)
        .then(|| load_config().ok().map(|config| config.bandwidth_mbps()))
        .flatten();
    apply_root_display_limit(&mut transport, node, root_rates);
    transport
}

/// Whether `node` is the synthetic index-0 Root the `NetworkJson` builders
/// insert (named "Root", no parents), not an operator-defined node.
///
/// Side effects: none.
fn is_synthetic_root(node: &NetworkJsonNode) -> bool {
    node.name == "Root" && node.parents.is_empty() && node.immediate_parent.is_none()
}

/// Display-only overlay for the synthetic Root: its configured limit becomes
/// the link rates, and its effective limit takes them only when no E2 value is
/// present (`get_or_insert`; an E2 value is never overwritten). Non-root nodes
/// and `rates == None` are untouched.
///
/// Side effects: none (pure; the caller supplies the rates).
fn apply_root_display_limit(
    transport: &mut NetworkJsonTransport,
    node: &NetworkJsonNode,
    rates: Option<(f64, f64)>,
) {
    let Some(rates) = rates else {
        return;
    };
    if !is_synthetic_root(node) {
        return;
    }
    transport.configured_max_throughput = rates;
    transport.effective_max_throughput.get_or_insert(rates);
}

fn build_network_tree_summaries(
    nodes: &[NetworkJsonNode],
    shaped_devices: &lqos_network_devices::NetworkDevicesCatalog,
) -> Vec<NetworkTreeSummary> {
    let mut summaries = vec![NetworkTreeSummary::default(); nodes.len()];
    let mut direct_circuits = vec![FxHashSet::default(); nodes.len()];
    let mut node_index_by_name = FxHashMap::default();
    node_index_by_name.reserve(nodes.len());

    for (idx, node) in nodes.iter().enumerate() {
        node_index_by_name.entry(node.name.as_str()).or_insert(idx);
    }

    for device in shaped_devices.iter_all_devices() {
        let Some(node_idx) = node_index_by_name.get(device.parent_node.as_str()).copied() else {
            continue;
        };
        summaries[node_idx].subtree_device_count =
            summaries[node_idx].subtree_device_count.saturating_add(1);
        direct_circuits[node_idx].insert(device.circuit_hash);
    }

    for (idx, circuits) in direct_circuits.iter().enumerate() {
        summaries[idx].subtree_circuit_count = circuits.len() as u32;
    }

    for idx in (1..nodes.len()).rev() {
        let Some(parent_idx) = nodes[idx].immediate_parent else {
            continue;
        };
        summaries[parent_idx].subtree_site_count = summaries[parent_idx]
            .subtree_site_count
            .saturating_add(1)
            .saturating_add(summaries[idx].subtree_site_count);
        summaries[parent_idx].subtree_circuit_count = summaries[parent_idx]
            .subtree_circuit_count
            .saturating_add(summaries[idx].subtree_circuit_count);
        summaries[parent_idx].subtree_device_count = summaries[parent_idx]
            .subtree_device_count
            .saturating_add(summaries[idx].subtree_device_count);
    }

    summaries
}

pub fn get_one_network_map_layer(parent_idx: usize) -> BusResponse {
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes_ref = net_json.get_nodes_when_ready();
        let shaped_devices = lqos_network_devices::network_devices_catalog();
        let summaries = build_network_tree_summaries(nodes_ref, &shaped_devices);
        if let Some(parent) = nodes_ref.get(parent_idx) {
            let mut nodes = vec![(
                parent_idx,
                node_to_transport_with_summary(
                    parent,
                    summaries.get(parent_idx).copied().unwrap_or_default(),
                ),
            )];
            nodes.extend(
                nodes_ref
                    .iter()
                    .enumerate()
                    .filter(|(_, node)| node.immediate_parent == Some(parent_idx))
                    .map(|(i, node)| {
                        let mut transport = node_to_transport_with_summary(
                            node,
                            summaries.get(i).copied().unwrap_or_default(),
                        );
                        crate::bridge_analytics::overlay_live_fields(i, &mut transport);
                        (i, transport)
                    }),
            );
            BusResponse::NetworkMap(nodes)
        } else {
            BusResponse::Fail("No such node".to_string())
        }
    })
}

pub fn full_network_map_snapshot() -> Vec<(usize, NetworkJsonTransport)> {
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes = net_json.get_nodes_when_ready();
        let shaped_devices = lqos_network_devices::network_devices_catalog();
        let summaries = build_network_tree_summaries(nodes, &shaped_devices);
        nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let mut transport = node_to_transport_with_summary(
                    n,
                    summaries.get(i).copied().unwrap_or_default(),
                );
                // T2b: E2 tree live-view overlay (current_* only, active
                // actor only — see bridge_analytics::overlay_live_fields).
                crate::bridge_analytics::overlay_live_fields(i, &mut transport);
                (i, transport)
            })
            .collect()
    })
}

/// §`lqos-74t.47.1.4`: the tree node QoQ, read from the unified `circuit_qoo`
/// snapshot (site/ancestor → `by_node` by name; circuit → `by_circuit` by its
/// (normalized) id; root/global → `global_qoq`; absent → UNKNOWN). There is **no**
/// device-kind tree row — a device's QoQ is its circuit's `by_circuit`.
fn tree_node_qoo(node: &NetworkJsonNode) -> (Option<f32>, Option<f32>) {
    crate::bridge_analytics::circuit_qoo_snapshot()
        .map(|snapshot| tree_node_qoo_from(&snapshot, node))
        .unwrap_or((None, None))
}

/// Pure mapping (unit-testable): `circuit_qoo` snapshot + node → tree `qoo`.
fn tree_node_qoo_from(
    snapshot: &crate::bridge_analytics::circuit_qoo::CircuitQooSnapshot,
    node: &NetworkJsonNode,
) -> (Option<f32>, Option<f32>) {
    // §`lqos-74t.47.1.4` bounded: the synthetic ORPHAN umbrella is a non-entity —
    // never read `global_qoq`/`by_node`; it stays UNKNOWN.
    if node.id.as_deref() == Some(lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID) {
        return (None, None);
    }
    let latest = |blocks: &lqos_utils::qoq_heatmap::QoqHeatmapBlocks| {
        let latest = |values: &[Option<f32>]| values.iter().rev().find_map(|v| *v);
        (latest(&blocks.download_total), latest(&blocks.upload_total))
    };
    // Circuit-typed node: the node's id (fallback name) is a circuit id.
    for candidate in [node.id.as_deref(), Some(node.name.as_str())]
        .into_iter()
        .flatten()
    {
        if let Some(blocks) = snapshot.by_circuit.get(candidate) {
            return latest(blocks);
        }
        let normalized = lqos_utils::normalize_circuit_id_key(candidate);
        if let Some(blocks) = snapshot.by_circuit.get(&normalized) {
            return latest(blocks);
        }
    }
    // Root / global node (no parent).
    if node.immediate_parent.is_none() && node.parents.is_empty() {
        return latest(&snapshot.global_qoq);
    }
    // Site / AP / ancestor node, keyed by name.
    if let Some(blocks) = snapshot.by_node.get(&node.name) {
        return latest(blocks);
    }
    (None, None)
}

fn node_to_transport_lite(
    node: &NetworkJsonNode,
    summary: NetworkTreeSummary,
) -> NetworkTreeLiteNode {
    let download =
        node.rtt_buffer
            .percentile(RttBucket::Current, FlowbeeEffectiveDirection::Download, 50);
    let upload =
        node.rtt_buffer
            .percentile(RttBucket::Current, FlowbeeEffectiveDirection::Upload, 50);

    let rtts = match (download, upload) {
        (None, None) => Vec::new(),
        (Some(d), None) => vec![d.as_millis() as f32; 2],
        (None, Some(u)) => vec![u.as_millis() as f32; 2],
        (Some(d), Some(u)) => vec![d.as_millis() as f32, u.as_millis() as f32],
    };

    // §`lqos-74t.47.1.4`: the tree QoQ is READ from the unified `circuit_qoo`
    // snapshot — the never-populated `node.qoq_heatmap` third engine is retired.
    let qoo = tree_node_qoo(node);

    NetworkTreeLiteNode {
        name: node.name.clone(),
        id: node.id.clone(),
        max_throughput: node.max_throughput,
        current_throughput: (
            node.current_throughput.get_down(),
            node.current_throughput.get_up(),
        ),
        current_tcp_packets: (
            node.current_tcp_packets.get_down(),
            node.current_tcp_packets.get_up(),
        ),
        current_tcp_retransmit_packets: (
            node.current_tcp_retransmit_packets.get_down(),
            node.current_tcp_retransmit_packets.get_up(),
        ),
        current_retransmits: (
            node.current_tcp_retransmits.get_down(),
            node.current_tcp_retransmits.get_up(),
        ),
        rtts,
        qoo,
        parents: node.parents.clone(),
        immediate_parent: node.immediate_parent,
        node_type: node.node_type.clone(),
        latitude: node.latitude,
        longitude: node.longitude,
        subtree_circuit_count: summary.subtree_circuit_count,
    }
}

/// Returns a lightweight live snapshot of the network tree for pages that do not need the full
/// `NetworkJsonTransport` payload.
pub fn full_network_map_lite_snapshot() -> Vec<(usize, NetworkTreeLiteNode)> {
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes = net_json.get_nodes_when_ready();
        // `.67.5`: attach the site's structural circuit footprint. The full
        // transport already carries `subtree_circuit_count` via these summaries;
        // the lite snapshot is what the Site Map consumes, so it must too.
        // Bounded: the summaries + catalog are O(devices), recomputed per lite
        // request (the full snapshot already pays it); caching is a follow-up.
        let shaped_devices = lqos_network_devices::network_devices_catalog();
        let summaries = build_network_tree_summaries(nodes, &shaped_devices);
        nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let summary = summaries.get(i).copied().unwrap_or_default();
                let mut node = node_to_transport_lite(n, summary);
                // Cluster 5 (kernel_gating_audit_card §2.5): the lite tree
                // payload overlays its live fields like the full transport.
                crate::bridge_analytics::overlay_live_fields_lite(i, &mut node);
                (i, node)
            })
            .collect()
    })
}

pub fn get_full_network_map() -> BusResponse {
    BusResponse::NetworkMap(full_network_map_snapshot())
}

pub fn get_top_n_root_queues(n_queues: usize) -> BusResponse {
    lqos_network_devices::with_network_json_read(|net_json| {
        let nodes_ref = net_json.get_nodes_when_ready();
        let shaped_devices = lqos_network_devices::network_devices_catalog();
        let summaries = build_network_tree_summaries(nodes_ref, &shaped_devices);
        if let Some(parent) = nodes_ref.first() {
            let mut nodes = vec![(
                0,
                node_to_transport_with_summary(
                    parent,
                    summaries.first().copied().unwrap_or_default(),
                ),
            )];
            nodes.extend(
                nodes_ref
                    .iter()
                    .enumerate()
                    .filter(|(idx, node)| *idx != 0 && node.immediate_parent == Some(0))
                    .map(|(idx, node)| {
                        let mut transport = node_to_transport_with_summary(
                            node,
                            summaries.get(idx).copied().unwrap_or_default(),
                        );
                        // Cluster 5 (kernel_gating_audit_card §2.5): the
                        // TopMapQueues bus arm overlays like the tree tickers.
                        crate::bridge_analytics::overlay_live_fields(idx, &mut transport);
                        (idx, transport)
                    }),
            );
            // Remove the top-level entry for root
            nodes.remove(0);
            // Sort by total bandwidth (up + down) descending
            nodes.sort_by(|a, b| {
                let total_a = a.1.current_throughput.0 + a.1.current_throughput.1;
                let total_b = b.1.current_throughput.0 + b.1.current_throughput.1;
                total_b.cmp(&total_a)
            });
            // Summarize everything after n_queues
            if nodes.len() > n_queues {
                let mut other_bw = (0, 0);
                let mut other_packets = (0, 0);
                let mut other_tcp_packets = (0, 0);
                let mut other_tcp_retransmit_packets = (0, 0);
                let mut other_rtt_flows = (0, 0);
                let mut other_udp_packets = (0, 0);
                let mut other_icmp_packets = (0, 0);
                let mut other_xmit = (0, 0);
                let mut other_marks = (0, 0);
                let mut other_drops = (0, 0);
                nodes.drain(n_queues..).for_each(|n| {
                    other_bw.0 += n.1.current_throughput.0;
                    other_bw.1 += n.1.current_throughput.1;
                    other_packets.0 += n.1.current_packets.0;
                    other_packets.1 += n.1.current_packets.1;
                    other_tcp_packets.0 += n.1.current_tcp_packets.0;
                    other_tcp_packets.1 += n.1.current_tcp_packets.1;
                    other_tcp_retransmit_packets.0 += n.1.current_tcp_retransmit_packets.0;
                    other_tcp_retransmit_packets.1 += n.1.current_tcp_retransmit_packets.1;
                    other_rtt_flows.0 += n.1.current_rtt_flows.0;
                    other_rtt_flows.1 += n.1.current_rtt_flows.1;
                    other_udp_packets.0 += n.1.current_udp_packets.0;
                    other_udp_packets.1 += n.1.current_udp_packets.1;
                    other_icmp_packets.0 += n.1.current_icmp_packets.0;
                    other_icmp_packets.1 += n.1.current_icmp_packets.1;
                    other_xmit.0 += n.1.current_retransmits.0;
                    other_xmit.1 += n.1.current_retransmits.1;
                    other_marks.0 += n.1.current_marks.0;
                    other_marks.1 += n.1.current_marks.1;
                    other_drops.0 += n.1.current_drops.0;
                    other_drops.1 += n.1.current_drops.1;
                });

                nodes.push((
                    0,
                    NetworkJsonTransport {
                        name: "Others".into(),
                        id: None,
                        max_throughput: (0.0, 0.0),
                        configured_max_throughput: (0.0, 0.0),
                        effective_max_throughput: None,
                        current_throughput: other_bw,
                        current_packets: other_packets,
                        current_tcp_packets: other_tcp_packets,
                        current_tcp_retransmit_packets: other_tcp_retransmit_packets,
                        current_rtt_flows: other_rtt_flows,
                        current_udp_packets: other_udp_packets,
                        current_icmp_packets: other_icmp_packets,
                        current_retransmits: other_xmit,
                        current_marks: other_marks,
                        current_drops: other_drops,
                        rtts: Vec::new(),
                        qoo: (None, None),
                        parents: Vec::new(),
                        immediate_parent: None,
                        node_type: None,
                        latitude: None,
                        longitude: None,
                        active_attachment_name: None,
                        subtree_site_count: 0,
                        subtree_circuit_count: 0,
                        subtree_device_count: 0,
                    },
                ));
            }
            BusResponse::NetworkMap(nodes)
        } else {
            BusResponse::Fail("No such node".to_string())
        }
    })
}

pub fn map_node_names(nodes: &[usize]) -> BusResponse {
    lqos_network_devices::with_network_json_read(|net_json| {
        let mut result = Vec::new();
        nodes.iter().for_each(|id| {
            if let Some(node) = net_json.get_nodes_when_ready().get(*id) {
                result.push((*id, node.name.clone()));
            }
        });
        BusResponse::NodeNames(result)
    })
}

pub fn get_funnel(circuit_id: &str) -> BusResponse {
    lqos_network_devices::with_network_json_read(|net_json| {
        // T4 amendment 4 audit: this name-keyed lookup is LOUD on
        // miss — `BusResponse::Fail("Unknown Node")` (bus-fail), it
        // never silently zeros. Post-T4 the tree names are the
        // catalog human strings, so catalog-sourced circuit ids/names
        // keep resolving natively.
        if let Some(index) = net_json.get_index_for_name(circuit_id) {
            // Reverse the scanning order and skip the last entry (the parent)
            let mut result = Vec::new();
            for idx in net_json.get_nodes_when_ready()[index]
                .parents
                .iter()
                .rev()
                .skip(1)
            {
                let mut transport = node_to_transport(&net_json.get_nodes_when_ready()[*idx]);
                // Cluster 5 (kernel_gating_audit_card §2.5): the funnel
                // parent rows overlay like the tree tickers.
                crate::bridge_analytics::overlay_live_fields(*idx, &mut transport);
                result.push((*idx, transport));
            }
            return BusResponse::NetworkMap(result);
        }

        BusResponse::Fail("Unknown Node".into())
    })
}

struct PendingCircuitParent {
    circuit: Circuit,
    configured_parent: Option<String>,
}

fn snapshot_circuits(desired_circuit_id: Option<&str>) -> Vec<PendingCircuitParent> {
    let Ok(kernel_now) = time_since_boot() else {
        return Vec::new();
    };
    let since_boot_nanos = Duration::from(kernel_now).as_nanos();
    let desired_hash = desired_circuit_id.map(hash_to_i64);
    let catalog = lqos_network_devices::network_devices_catalog();

    let pending = {
        let raw_data = THROUGHPUT_TRACKER.raw_data.lock();
        raw_data
            .iter()
            .filter_map(|(ip, entry)| {
                let device = catalog
                    .device_by_hashes(entry.device_hash, entry.circuit_hash)
                    .or_else(|| {
                        catalog
                            .device_longest_match_for_ip(ip)
                            .map(|(_, device)| device)
                    });
                if let Some(desired_circuit_id) = desired_circuit_id {
                    let desired_hash = desired_hash.expect("desired hash accompanies desired id");
                    let matches_desired = entry.circuit_hash == Some(desired_hash)
                        || entry.circuit_id.as_deref() == Some(desired_circuit_id)
                        || device.is_some_and(|device| device.circuit_hash == desired_hash)
                        || device.is_some_and(|device| device.circuit_id == desired_circuit_id);
                    if !matches_desired {
                        return None;
                    }
                }

                let mut circuit_id = entry.circuit_id.clone();
                let mut circuit_name = None;
                let mut device_id = None;
                let mut device_name = None;
                let mut parent_node = None;
                let mut configured_parent = None;
                let mut plan = DownUpOrder { down: 0.0, up: 0.0 };
                if let Some(device) = device {
                    if circuit_id.as_deref().unwrap_or_default().is_empty() {
                        circuit_id = Some(device.circuit_id.clone());
                    }
                    circuit_name = Some(device.circuit_name.clone());
                    device_id = Some(device.device_id.clone());
                    device_name = Some(device.device_name.clone());
                    if let Some(effective_parent) = effective_parent_for_circuit(&device.circuit_id)
                    {
                        parent_node = Some(effective_parent.name);
                    } else {
                        configured_parent = Some(device.parent_node.clone());
                    }
                    plan.down = device.download_max_mbps.round();
                    plan.up = device.upload_max_mbps.round();
                }
                if circuit_id.is_none() {
                    circuit_id = desired_circuit_id.map(str::to_string);
                }

                let last_seen_nanos = if entry.last_seen > 0 {
                    since_boot_nanos.saturating_sub(entry.last_seen as u128) as u64
                } else {
                    u64::MAX
                };
                let percentile = |bucket, direction, percentile| {
                    entry
                        .rtt_buffer
                        .percentile(bucket, direction, percentile)
                        .map(|rtt| rtt.as_nanos())
                };

                Some(PendingCircuitParent {
                    circuit: Circuit {
                        ip: ip.as_ip(),
                        bytes_per_second: entry.bytes_per_second,
                        actual_bytes_per_second: entry.actual_bytes_per_second,
                        median_latency: entry.median_latency(),
                        rtt_current_p50_nanos: DownUpOrder {
                            down: percentile(
                                RttBucket::Current,
                                FlowbeeEffectiveDirection::Download,
                                50,
                            ),
                            up: percentile(
                                RttBucket::Current,
                                FlowbeeEffectiveDirection::Upload,
                                50,
                            ),
                        },
                        rtt_current_p95_nanos: DownUpOrder {
                            down: percentile(
                                RttBucket::Current,
                                FlowbeeEffectiveDirection::Download,
                                95,
                            ),
                            up: percentile(
                                RttBucket::Current,
                                FlowbeeEffectiveDirection::Upload,
                                95,
                            ),
                        },
                        rtt_total_p50_nanos: DownUpOrder {
                            down: percentile(
                                RttBucket::Total,
                                FlowbeeEffectiveDirection::Download,
                                50,
                            ),
                            up: percentile(RttBucket::Total, FlowbeeEffectiveDirection::Upload, 50),
                        },
                        rtt_total_p95_nanos: DownUpOrder {
                            down: percentile(
                                RttBucket::Total,
                                FlowbeeEffectiveDirection::Download,
                                95,
                            ),
                            up: percentile(RttBucket::Total, FlowbeeEffectiveDirection::Upload, 95),
                        },
                        qoo: DownUpOrder {
                            down: entry.qoq.download_total_f32(),
                            up: entry.qoq.upload_total_f32(),
                        },
                        tcp_retransmit_sample: down_up_retransmit_sample(
                            entry.tcp_retransmits,
                            entry.tcp_retransmit_packets,
                        ),
                        circuit_id,
                        device_id,
                        circuit_name,
                        device_name,
                        parent_node,
                        plan,
                        last_seen_nanos,
                    },
                    configured_parent,
                })
            })
            .collect()
    };
    #[cfg(test)]
    {
        let mut hook = CIRCUIT_SNAPSHOT_TEST_HOOK.lock();
        if hook
            .as_ref()
            .is_some_and(|(thread_id, _)| *thread_id == std::thread::current().id())
            && let Some((_, sender)) = hook.take()
        {
            let _ = sender.send(());
        }
    }
    pending
}

fn resolve_pending_circuit_parents_with(
    pending: Vec<PendingCircuitParent>,
    mut resolve_parent: impl FnMut(&str) -> Option<String>,
) -> Vec<Circuit> {
    let mut resolved_parents: FxHashMap<String, String> = FxHashMap::default();
    pending
        .into_iter()
        .map(|mut pending| {
            if let Some(configured_parent) = pending.configured_parent {
                let resolved_parent =
                    if let Some(resolved) = resolved_parents.get(&configured_parent) {
                        resolved.clone()
                    } else {
                        let resolved = resolve_parent(&configured_parent)
                            .unwrap_or_else(|| configured_parent.clone());
                        resolved_parents.insert(configured_parent, resolved.clone());
                        resolved
                    };
                pending.circuit.parent_node = Some(resolved_parent);
            }
            pending.circuit
        })
        .collect()
}

fn resolve_pending_circuit_parents(pending: Vec<PendingCircuitParent>) -> Vec<Circuit> {
    if pending
        .iter()
        .all(|pending| pending.configured_parent.is_none())
    {
        return pending.into_iter().map(|pending| pending.circuit).collect();
    }

    let configured_parents = pending
        .iter()
        .filter_map(|pending| pending.configured_parent.as_deref())
        .collect::<FxHashSet<_>>();
    let resolved_parents = lqos_network_devices::with_network_json_read(|network_json| {
        let lookup =
            lqos_network_devices::ParentNodeLookup::from_nodes(network_json.get_nodes_when_ready());
        configured_parents
            .into_iter()
            .filter_map(|parent| {
                lookup
                    .resolve(parent, None)
                    .map(|resolved| (parent.to_string(), resolved.name))
            })
            .collect::<FxHashMap<_, _>>()
    });
    resolve_pending_circuit_parents_with(pending, |parent| resolved_parents.get(parent).cloned())
}

/// Identity rows from the shaped-devices catalog (CSV plan included); rates
/// stay ZERO here — [`overlay_device_rates_with_catalog`] fills them from the
/// analytics actor's by-IP join. Devices whose IP has no rate row this interval keep the
/// honest zeros. Shared by the circuit WS/dashlet path and the bus arms.
pub(crate) fn catalog_rows_to_circuits(devices: &[ShapedDevice]) -> Vec<Circuit> {
    devices
        .iter()
        .map(|device| {
            let ip = device
                .ipv4
                .first()
                .map(|(ip, _)| std::net::IpAddr::V4(*ip))
                .or_else(|| device.ipv6.first().map(|(ip, _)| std::net::IpAddr::V6(*ip)))
                .unwrap_or_else(|| "0.0.0.0".parse().expect("ipv4 anyaddr parses"));
            Circuit {
                ip,
                bytes_per_second: DownUpOrder::zeroed(),
                actual_bytes_per_second: DownUpOrder::zeroed(),
                median_latency: None,
                rtt_current_p50_nanos: DownUpOrder::default(),
                rtt_current_p95_nanos: DownUpOrder::default(),
                rtt_total_p50_nanos: DownUpOrder::default(),
                rtt_total_p95_nanos: DownUpOrder::default(),
                qoo: DownUpOrder::default(),
                tcp_retransmit_sample: down_up_retransmit_sample(
                    DownUpOrder { down: 0, up: 0 },
                    DownUpOrder { down: 0, up: 0 },
                ),
                circuit_id: Some(device.circuit_id.clone()),
                device_id: Some(device.device_id.clone()),
                parent_node: Some(device.parent_node.clone()),
                circuit_name: Some(device.circuit_name.clone()),
                device_name: Some(device.device_name.clone()),
                plan: DownUpOrder {
                    down: device.download_max_mbps,
                    up: device.upload_max_mbps,
                },
                last_seen_nanos: 0,
            }
        })
        .collect()
}

#[derive(Default, Clone, Copy)]
struct DeviceRateAccumulator {
    bytes_per_second: DownUpOrder<u64>,
    actual_bytes_per_second: DownUpOrder<u64>,
    tcp_packets: u64,
    tcp_retransmits: u64,
    rtt_sum_nanos: u128,
    rtt_samples: u64,
    last_seen_nanos: Option<u64>,
}

#[derive(Default)]
struct DeviceRateOverlayCache {
    snapshot: Option<Arc<crate::bridge_analytics::BridgeStatsSnapshot>>,
    catalog_generation: u64,
    by_device: FxHashMap<(String, String), DeviceRateAccumulator>,
}

/// Per-device aggregates derived from one bridge snapshot and one catalog
/// generation. The cache is invalidated by snapshot pointer identity (which
/// changes each actor poll) or catalog reload.
static DEVICE_RATE_OVERLAY_CACHE: Lazy<Mutex<DeviceRateOverlayCache>> =
    Lazy::new(|| Mutex::new(DeviceRateOverlayCache::default()));

/// One pass over `by_ip` longest-prefix-matching each observed host IP to its
/// owning catalog device and accumulating rates/packets/retransmits/RTT/
/// last-seen per `(circuit_id, device_id)`.
fn build_device_rate_aggregates(
    by_ip: &FxHashMap<std::net::IpAddr, crate::bridge_analytics::IpLiveRow>,
    catalog: &lqos_network_devices::ShapedDevicesCatalog,
) -> FxHashMap<(String, String), DeviceRateAccumulator> {
    let mut by_device: FxHashMap<(String, String), DeviceRateAccumulator> = FxHashMap::default();
    for (ip, row) in by_ip {
        if ip.is_unspecified() {
            continue;
        }
        let Some((_, device)) = catalog
            .device_longest_match_for_ip(&lqos_utils::XdpIpAddress::from_ip(*ip))
        else {
            continue;
        };
        let acc = by_device
            .entry((device.circuit_id.clone(), device.device_id.clone()))
            .or_default();
        acc.bytes_per_second.down = acc
            .bytes_per_second
            .down
            .saturating_add(row.shaped_bytes_per_second.down);
        acc.bytes_per_second.up = acc
            .bytes_per_second
            .up
            .saturating_add(row.shaped_bytes_per_second.up);
        acc.actual_bytes_per_second.down = acc
            .actual_bytes_per_second
            .down
            .saturating_add(row.bytes_per_second.down);
        acc.actual_bytes_per_second.up = acc
            .actual_bytes_per_second
            .up
            .saturating_add(row.bytes_per_second.up);
        acc.tcp_packets = acc.tcp_packets.saturating_add(row.tcp_packets);
        acc.tcp_retransmits = acc.tcp_retransmits.saturating_add(row.tcp_retransmits);
        if let Some(rtt) = row.rtt_current_p50_nanos {
            acc.rtt_sum_nanos = acc.rtt_sum_nanos.saturating_add(u128::from(rtt));
            acc.rtt_samples = acc.rtt_samples.saturating_add(1);
        }
        acc.last_seen_nanos = Some(match acc.last_seen_nanos {
            Some(current) => current.min(row.last_seen_nanos),
            None => row.last_seen_nanos,
        });
    }
    by_device
}

fn apply_device_rate_overlay(
    devices: &mut [Circuit],
    by_ip: &FxHashMap<std::net::IpAddr, crate::bridge_analytics::IpLiveRow>,
    by_circuit_id: &FxHashMap<String, crate::bridge_analytics::translate::CircuitLiveRow>,
    by_device: &FxHashMap<(String, String), DeviceRateAccumulator>,
) {
    let mut device_count_by_circuit: FxHashMap<String, usize> = FxHashMap::default();
    for device in devices.iter() {
        if let Some(circuit_id) = device.circuit_id.as_deref() {
            *device_count_by_circuit
                .entry(circuit_id.to_string())
                .or_default() += 1;
        }
    }

    for device in devices.iter_mut() {
        let key = match (
            device.circuit_id.as_deref(),
            device.device_id.as_deref(),
        ) {
            (Some(circuit_id), Some(device_id)) => Some((circuit_id.to_string(), device_id.to_string())),
            _ => None,
        };
        if let Some(acc) = key.as_ref().and_then(|key| by_device.get(key)) {
            device.bytes_per_second = acc.bytes_per_second;
            device.actual_bytes_per_second = acc.actual_bytes_per_second;
            device.tcp_retransmit_sample = down_up_retransmit_sample(
                DownUpOrder {
                    down: acc.tcp_retransmits,
                    up: acc.tcp_retransmits,
                },
                DownUpOrder {
                    down: acc.tcp_packets,
                    up: acc.tcp_packets,
                },
            );
            if acc.rtt_samples > 0 {
                // Mean of per-host p50s (kept deliberately simple; no raw
                // per-host sample copies are retained in the snapshot).
                let rtt = (acc.rtt_sum_nanos / u128::from(acc.rtt_samples)) as u64;
                device.rtt_current_p50_nanos = DownUpOrder {
                    down: Some(rtt),
                    up: Some(rtt),
                };
            }
            if let Some(age) = acc.last_seen_nanos {
                device.last_seen_nanos = age;
            }
            continue;
        }
        // Legacy/fallback path for a row whose device_id is empty or whose
        // observed host did not resolve through the LPM (preserve exact-IP
        // behavior for direct synthetic rows).
        if !device.ip.is_unspecified()
            && let Some(row) = by_ip.get(&device.ip)
        {
            device.bytes_per_second = row.shaped_bytes_per_second;
            device.actual_bytes_per_second = row.bytes_per_second;
            device.tcp_retransmit_sample = down_up_retransmit_sample(
                DownUpOrder {
                    down: row.tcp_retransmits,
                    up: row.tcp_retransmits,
                },
                DownUpOrder {
                    down: row.tcp_packets,
                    up: row.tcp_packets,
                },
            );
            if let Some(rtt) = row.rtt_current_p50_nanos {
                device.rtt_current_p50_nanos = DownUpOrder {
                    down: Some(rtt),
                    up: Some(rtt),
                };
            }
            device.last_seen_nanos = row.last_seen_nanos;
            continue;
        }
        let Some(circuit_id) = device.circuit_id.as_deref() else {
            continue;
        };
        if device_count_by_circuit.get(circuit_id).copied() != Some(1) {
            continue;
        }
        // A single-device tunnel circuit has no catalog IP; the circuit row is
        // exactly that device's rate, RTT and last-seen.
        let Some(row) = by_circuit_id.get(circuit_id) else {
            continue;
        };
        device.bytes_per_second = row.shaped_bytes_per_second;
        device.actual_bytes_per_second = row.bytes_per_second;
        device.rtt_current_p50_nanos = row.rtt_current_p50_nanos;
        device.tcp_retransmit_sample = row.tcp_retransmit_sample;
        device.last_seen_nanos = row.last_seen_nanos;
    }
}

/// Multi-subnet device overlay: joins every observed host IP to its owning
/// device through the catalog's longest-prefix match. The host->device fold
/// is built once per bridge snapshot/catalog generation and reused by all
/// device-shaped endpoints (never one full `by_ip` scan per WS/snapshot call),
/// while preserving the single-device tunnel fallback.
pub(crate) fn overlay_device_rates_with_catalog(
    devices: &mut [Circuit],
    snapshot: &Arc<crate::bridge_analytics::BridgeStatsSnapshot>,
    catalog: &lqos_network_devices::ShapedDevicesCatalog,
) {
    let mut cache = DEVICE_RATE_OVERLAY_CACHE.lock();
    let generation = catalog.generation();
    let refresh = match cache.snapshot.as_ref() {
        Some(cached) => !Arc::ptr_eq(cached, snapshot) || cache.catalog_generation != generation,
        None => true,
    };
    if refresh {
        cache.by_device = build_device_rate_aggregates(&snapshot.by_ip, catalog);
        cache.snapshot = Some(Arc::clone(snapshot));
        cache.catalog_generation = generation;
    }
    apply_device_rate_overlay(
        devices,
        &snapshot.by_ip,
        &snapshot.by_circuit_id,
        &cache.by_device,
    );
}

/// K2 slice-3 3a: the bridge-box circuit snapshot for the two bus arms. The
/// kernel `raw_data` is never written post-K3, so identity + plan come from the
/// shaped-devices catalog and the live rates from the analytics actor's by-IP
/// overlay; the effective-parent resolution matches the kernel path.
fn snapshot_circuits_from_catalog(desired_circuit_id: Option<&str>) -> Vec<PendingCircuitParent> {
    let catalog = lqos_network_devices::shaped_devices_catalog();
    let devices = match desired_circuit_id {
        Some(circuit_id) => catalog.devices_for_circuit_id(circuit_id),
        None => catalog.clone_all_devices(),
    };
    let mut rows = catalog_rows_to_circuits(&devices);
    let snapshot = crate::bridge_analytics::snapshot_arc();
    overlay_device_rates_with_catalog(&mut rows, &snapshot, &catalog);
    pending_from_catalog_rows(rows)
}

fn pending_from_catalog_rows(rows: Vec<Circuit>) -> Vec<PendingCircuitParent> {
    rows.into_iter()
        .map(|mut circuit| {
            let configured_parent = match circuit.circuit_id.as_deref() {
                Some(circuit_id) => match effective_parent_for_circuit(circuit_id) {
                    Some(parent) => {
                        circuit.parent_node = Some(parent.name);
                        None
                    }
                    None => circuit.parent_node.take(),
                },
                None => circuit.parent_node.take(),
            };
            PendingCircuitParent {
                circuit,
                configured_parent,
            }
        })
        .collect()
}

pub fn get_all_circuits() -> BusResponse {
    let pending = if crate::bridge_analytics::is_active() {
        snapshot_circuits_from_catalog(None)
    } else {
        snapshot_circuits(None)
    };
    BusResponse::CircuitData(resolve_pending_circuit_parents(pending))
}

pub fn get_circuit_by_id(desired_circuit_id: String) -> BusResponse {
    let pending = if crate::bridge_analytics::is_active() {
        snapshot_circuits_from_catalog(Some(&desired_circuit_id))
    } else {
        snapshot_circuits(Some(&desired_circuit_id))
    };
    BusResponse::CircuitData(resolve_pending_circuit_parents(pending))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{network_json_test_lock, runtime_config_test_lock};
    use crate::throughput_tracker::{
        RawThroughputTestEntry, RttBuffer, replace_raw_throughput_for_test,
    };
    use lqos_config::{
        Config, ConfigShapedDevices, ShapedDevice, TOPOLOGY_RUNTIME_STATUS_FILENAME,
        TopologyShapingCircuitInput, TopologyShapingDeviceInput, TopologyShapingInputsFile,
        compute_effective_network_file_generation,
    };
    use lqos_utils::XdpIpAddress;
    use std::cell::Cell;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct CircuitLookupStateGuard {
        old_shaped_devices: Option<Arc<ConfigShapedDevices>>,
        old_network_nodes: Option<Vec<NetworkJsonNode>>,
        old_effective_parents: Option<Arc<FxHashMap<String, RuntimeCircuitParent>>>,
    }

    struct CircuitSnapshotTestHookGuard;

    impl Drop for CircuitSnapshotTestHookGuard {
        fn drop(&mut self) {
            CIRCUIT_SNAPSHOT_TEST_HOOK.lock().take();
        }
    }

    impl Drop for CircuitLookupStateGuard {
        fn drop(&mut self) {
            if let Some(nodes) = self.old_network_nodes.take() {
                lqos_network_devices::with_network_json_write(|network_json| {
                    network_json.nodes = nodes;
                });
            }
            if let Some(shaped_devices) = self.old_shaped_devices.take() {
                lqos_network_devices::swap_shaped_devices_snapshot(
                    "circuit-lookup-test-restore",
                    shaped_devices,
                );
            }
            if let Some(effective_parents) = self.old_effective_parents.take() {
                EFFECTIVE_CIRCUIT_PARENTS.store(effective_parents);
            }
        }
    }

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be monotonic enough for tests")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}-{unique}"));
        fs::create_dir_all(&path).expect("temp directory should be creatable");
        path
    }

    fn write_runtime_status(
        path: &std::path::Path,
        ready: bool,
        shaping_inputs_path: &std::path::Path,
        source_generation: &str,
    ) {
        let effective_network_path = path
            .parent()
            .expect("runtime status path should have a parent")
            .join("network.effective.json");
        fs::write(&effective_network_path, "{}\n").expect("effective network should write");
        let shaping_inputs = lqos_config::load_shaping_inputs_at_path(shaping_inputs_path)
            .expect("shaping inputs should load");
        let shaping_generation = shaping_inputs
            .compute_shaping_generation_with_export(None)
            .expect("shaping generation should compute");
        let effective_generation =
            compute_effective_network_file_generation(&effective_network_path)
                .expect("effective generation should compute");

        fs::write(
            path,
            serde_json::json!({
                "schema_version": 1,
                "ready": ready,
                "shaping_inputs_path": shaping_inputs_path,
                "effective_state_path": "",
                "operator_view_path": effective_network_path,
                "effective_network_path": effective_network_path,
                "source_generation": source_generation,
                "shaping_generation": shaping_generation,
                "effective_generation": effective_generation,
            })
            .to_string(),
        )
        .expect("status should write");
    }

    fn pending_circuit(
        parent_node: Option<&str>,
        configured_parent: Option<&str>,
    ) -> PendingCircuitParent {
        PendingCircuitParent {
            circuit: Circuit {
                ip: "192.0.2.1".parse().expect("test IP should parse"),
                bytes_per_second: DownUpOrder::default(),
                actual_bytes_per_second: DownUpOrder::default(),
                median_latency: None,
                rtt_current_p50_nanos: DownUpOrder::default(),
                rtt_current_p95_nanos: DownUpOrder::default(),
                rtt_total_p50_nanos: DownUpOrder::default(),
                rtt_total_p95_nanos: DownUpOrder::default(),
                qoo: DownUpOrder::default(),
                tcp_retransmit_sample: DownUpOrder::default(),
                circuit_id: Some("test-circuit".to_string()),
                device_id: Some("test-device".to_string()),
                parent_node: parent_node.map(str::to_string),
                circuit_name: Some("Test Circuit".to_string()),
                device_name: Some("Test Device".to_string()),
                plan: DownUpOrder::default(),
                last_seen_nanos: 0,
            },
            configured_parent: configured_parent.map(str::to_string),
        }
    }

    #[test]
    fn pending_circuit_parent_resolution_is_cached_and_fallback_safe() {
        let pending = vec![
            pending_circuit(None, Some("Tower Alias")),
            pending_circuit(None, Some("Tower Alias")),
            pending_circuit(None, Some("Unknown Parent")),
            pending_circuit(Some("Effective Parent"), None),
        ];
        let resolution_calls = Cell::new(0usize);

        let circuits = resolve_pending_circuit_parents_with(pending, |parent| {
            resolution_calls.set(resolution_calls.get() + 1);
            (parent == "Tower Alias").then(|| "Canonical Tower".to_string())
        });

        assert_eq!(resolution_calls.get(), 2);
        assert_eq!(circuits[0].parent_node.as_deref(), Some("Canonical Tower"));
        assert_eq!(circuits[1].parent_node.as_deref(), Some("Canonical Tower"));
        assert_eq!(circuits[2].parent_node.as_deref(), Some("Unknown Parent"));
        assert_eq!(circuits[3].parent_node.as_deref(), Some("Effective Parent"));
    }

    #[test]
    fn circuit_bus_readers_release_raw_data_before_resolving_parents() {
        // These readers branch on `is_active()`; this test asserts the raw-tracker
        // path, so it pins the fallback side of that split.
        let _mode = crate::bridge_analytics::with_bridge_mode(false);
        let _runtime_guard = runtime_config_test_lock()
            .lock()
            .expect("runtime config test lock should not be poisoned");
        let _network_guard = network_json_test_lock()
            .lock()
            .expect("network.json test lock should not be poisoned");
        let effective_circuit_id = "deadlock-effective-circuit";
        let effective_device_id = "deadlock-effective-device";
        let alias_circuit_id = "deadlock-alias-circuit";
        let alias_device_id = "deadlock-alias-device";
        let effective_circuit_hash = hash_to_i64(effective_circuit_id);
        let effective_device_hash = hash_to_i64(effective_device_id);
        let alias_circuit_hash = hash_to_i64(alias_circuit_id);
        let alias_device_hash = hash_to_i64(alias_device_id);
        let mut shaped_devices = ConfigShapedDevices::default();
        shaped_devices.replace_with_new_data(vec![
            ShapedDevice {
                circuit_id: effective_circuit_id.to_string(),
                circuit_name: "Effective Parent Circuit".to_string(),
                device_id: effective_device_id.to_string(),
                device_name: "Effective Parent Device".to_string(),
                parent_node: "Tower Alias".to_string(),
                circuit_hash: effective_circuit_hash,
                device_hash: effective_device_hash,
                download_max_mbps: 100.0,
                upload_max_mbps: 20.0,
                ..ShapedDevice::default()
            },
            ShapedDevice {
                circuit_id: alias_circuit_id.to_string(),
                circuit_name: "Alias Parent Circuit".to_string(),
                device_id: alias_device_id.to_string(),
                device_name: "Alias Parent Device".to_string(),
                parent_node: "Tower Alias".to_string(),
                circuit_hash: alias_circuit_hash,
                device_hash: alias_device_hash,
                download_max_mbps: 200.0,
                upload_max_mbps: 40.0,
                ..ShapedDevice::default()
            },
        ]);
        let old_shaped_devices = lqos_network_devices::swap_shaped_devices_snapshot(
            "circuit-lookup-test",
            Arc::new(shaped_devices),
        );
        let old_network_nodes =
            lqos_network_devices::with_network_json_read(|network_json| network_json.nodes.clone());
        let mut effective_parents = FxHashMap::default();
        effective_parents.insert(
            effective_circuit_id.to_string(),
            RuntimeCircuitParent {
                name: "Effective Tower".to_string(),
                id: Some("effective-tower-id".to_string()),
            },
        );
        let old_effective_parents = EFFECTIVE_CIRCUIT_PARENTS.swap(Arc::new(effective_parents));
        let _state_guard = CircuitLookupStateGuard {
            old_shaped_devices: Some(old_shaped_devices),
            old_network_nodes: Some(old_network_nodes),
            old_effective_parents: Some(old_effective_parents),
        };
        lqos_network_devices::with_network_json_write(|network_json| {
            network_json.nodes = vec![NetworkJsonNode {
                name: "Canonical Tower".to_string(),
                id: Some("canonical-tower-id".to_string()),
                max_throughput: (0.0, 0.0),
                current_throughput: DownUpOrder::default(),
                current_packets: DownUpOrder::default(),
                current_tcp_packets: DownUpOrder::default(),
                current_udp_packets: DownUpOrder::default(),
                current_icmp_packets: DownUpOrder::default(),
                current_tcp_retransmits: DownUpOrder::default(),
                current_tcp_retransmit_packets: DownUpOrder::default(),
                current_rtt_flows: DownUpOrder::default(),
                current_marks: DownUpOrder::default(),
                current_drops: DownUpOrder::default(),
                rtt_buffer: RttBuffer::default(),
                parents: Vec::new(),
                immediate_parent: None,
                node_type: None,
                latitude: None,
                longitude: None,
                active_attachment_name: Some("Tower Alias".to_string()),
                heatmap: None,
            }];
        });
        let _raw_guard = replace_raw_throughput_for_test(
            1,
            vec![
                RawThroughputTestEntry {
                    ip: XdpIpAddress::from_ip("192.0.2.10".parse().expect("test IP should parse")),
                    circuit_hash: Some(effective_circuit_hash),
                    device_hash: Some(effective_device_hash),
                    most_recent_cycle: 1,
                    bytes_per_second: DownUpOrder::new(1_000, 200),
                    tcp_packets: DownUpOrder::default(),
                    tcp_retransmits: DownUpOrder::default(),
                },
                RawThroughputTestEntry {
                    ip: XdpIpAddress::from_ip("192.0.2.11".parse().expect("test IP should parse")),
                    circuit_hash: Some(alias_circuit_hash),
                    device_hash: Some(alias_device_hash),
                    most_recent_cycle: 1,
                    bytes_per_second: DownUpOrder::new(2_000, 400),
                    tcp_packets: DownUpOrder::default(),
                    tcp_retransmits: DownUpOrder::default(),
                },
            ],
        );

        let (network_locked_tx, network_locked_rx) = mpsc::channel();
        let (release_network_tx, release_network_rx) = mpsc::channel();
        let network_writer = thread::spawn(move || {
            lqos_network_devices::with_network_json_write(|_| {
                network_locked_tx
                    .send(())
                    .expect("test should signal network lock acquisition");
                let _ = release_network_rx.recv_timeout(Duration::from_secs(2));
            });
        });
        network_locked_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("network writer should acquire the lock");

        let (start_reader_tx, start_reader_rx) = mpsc::channel();
        let (snapshot_complete_tx, snapshot_complete_rx) = mpsc::channel();
        let circuit_reader = thread::spawn(move || {
            start_reader_rx
                .recv()
                .expect("test should start the circuit reader");
            get_all_circuits()
        });
        *CIRCUIT_SNAPSHOT_TEST_HOOK.lock() =
            Some((circuit_reader.thread().id(), snapshot_complete_tx));
        let _hook_guard = CircuitSnapshotTestHookGuard;
        start_reader_tx
            .send(())
            .expect("test should start the circuit reader");
        snapshot_complete_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("circuit reader should finish its raw-data snapshot");
        let raw_data_was_released = THROUGHPUT_TRACKER.raw_data.try_lock().is_some();

        release_network_tx
            .send(())
            .expect("test should release the network writer");
        network_writer
            .join()
            .expect("network writer should finish cleanly");
        let BusResponse::CircuitData(all_circuits) = circuit_reader
            .join()
            .expect("circuit reader should finish cleanly")
        else {
            panic!("GetAllCircuits should return circuit data");
        };
        assert!(
            raw_data_was_released,
            "raw_data must be unlocked before waiting for network.json"
        );
        assert_eq!(all_circuits.len(), 2);
        let effective_circuit = all_circuits
            .iter()
            .find(|circuit| circuit.circuit_id.as_deref() == Some(effective_circuit_id))
            .expect("effective-parent circuit should be present");
        assert_eq!(
            effective_circuit.parent_node.as_deref(),
            Some("Effective Tower")
        );
        let alias_circuit = all_circuits
            .iter()
            .find(|circuit| circuit.circuit_id.as_deref() == Some(alias_circuit_id))
            .expect("alias-parent circuit should be present");
        assert_eq!(
            alias_circuit.parent_node.as_deref(),
            Some("Canonical Tower")
        );

        let BusResponse::CircuitData(selected_circuits) =
            get_circuit_by_id(alias_circuit_id.to_string())
        else {
            panic!("GetCircuitById should return circuit data");
        };
        assert_eq!(selected_circuits.len(), 1);
        assert_eq!(
            selected_circuits[0].circuit_id.as_deref(),
            Some(alias_circuit_id)
        );
        assert_eq!(
            selected_circuits[0].parent_node.as_deref(),
            Some("Canonical Tower")
        );
    }

    #[test]
    fn effective_circuit_parent_map_uses_effective_parent_fields() {
        let shaping_inputs = TopologyShapingInputsFile {
            circuits: vec![TopologyShapingCircuitInput {
                circuit_id: "Circuit-100".to_string(),
                effective_parent_node_name: "Live Parent".to_string(),
                effective_parent_node_id: "node-100".to_string(),
                ..TopologyShapingCircuitInput::default()
            }],
            ..TopologyShapingInputsFile::default()
        };

        let map = build_effective_circuit_parent_map(&shaping_inputs);
        let parent = map
            .get("circuit-100")
            .expect("expected normalized circuit id entry");
        assert_eq!(parent.name, "Live Parent");
        assert_eq!(parent.id.as_deref(), Some("node-100"));
    }

    #[test]
    fn effective_circuit_parent_map_skips_empty_parent_names() {
        let shaping_inputs = TopologyShapingInputsFile {
            circuits: vec![TopologyShapingCircuitInput {
                circuit_id: "Circuit-200".to_string(),
                effective_parent_node_name: "   ".to_string(),
                effective_parent_node_id: "node-200".to_string(),
                ..TopologyShapingCircuitInput::default()
            }],
            ..TopologyShapingInputsFile::default()
        };

        let map = build_effective_circuit_parent_map(&shaping_inputs);
        assert!(map.is_empty());
    }

    #[test]
    fn load_active_runtime_shaping_inputs_prefers_runtime_status_path_over_state_fallback() {
        let lqos_directory = unique_temp_dir("lqosd-shaped-devices-runtime-status");
        let state_directory = lqos_directory.join("state");
        fs::create_dir_all(state_directory.join("topology")).expect("topology dir should exist");
        fs::create_dir_all(state_directory.join("shaping")).expect("shaping dir should exist");

        let active_shaping_path = lqos_directory.join("shaping_inputs.json");
        let stale_state_path = state_directory.join("shaping").join("shaping_inputs.json");
        let status_path = state_directory
            .join("topology")
            .join(TOPOLOGY_RUNTIME_STATUS_FILENAME);

        let active_inputs = TopologyShapingInputsFile {
            circuits: vec![TopologyShapingCircuitInput {
                circuit_id: "active-circuit".to_string(),
                effective_parent_node_name: "Parent-A".to_string(),
                devices: vec![TopologyShapingDeviceInput {
                    device_id: "device-1".to_string(),
                    device_name: "Device Alpha".to_string(),
                    ipv4: vec!["192.168.10.5/32".to_string()],
                    ..TopologyShapingDeviceInput::default()
                }],
                ..TopologyShapingCircuitInput::default()
            }],
            ..TopologyShapingInputsFile::default()
        };
        let stale_inputs = TopologyShapingInputsFile {
            circuits: vec![TopologyShapingCircuitInput {
                circuit_id: "stale-circuit".to_string(),
                effective_parent_node_name: "Stale Parent".to_string(),
                ..TopologyShapingCircuitInput::default()
            }],
            ..TopologyShapingInputsFile::default()
        };

        fs::write(
            &active_shaping_path,
            serde_json::to_string_pretty(&active_inputs).expect("active shaping should encode"),
        )
        .expect("active shaping should write");
        fs::write(
            &stale_state_path,
            serde_json::to_string_pretty(&stale_inputs).expect("stale shaping should encode"),
        )
        .expect("stale shaping should write");

        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: Some(state_directory.to_string_lossy().to_string()),
            ..Config::default()
        };
        let mut config = config;
        config.uisp_integration.enable_uisp = true;
        let source_generation = lqos_config::compute_topology_source_generation(&config)
            .expect("generation should compute");
        write_runtime_status(&status_path, true, &active_shaping_path, &source_generation);

        let loaded = load_active_runtime_shaping_inputs(&config)
            .expect("runtime shaping should load")
            .expect("runtime shaping inputs should be active");
        assert_eq!(loaded.circuits.len(), 1);
        assert_eq!(loaded.circuits[0].circuit_id, "active-circuit");
    }

    #[test]
    fn load_shaped_devices_from_preferred_source_uses_runtime_inputs_before_csv() {
        let lqos_directory = unique_temp_dir("lqosd-shaped-devices-source-order");
        let state_directory = lqos_directory.join("state");
        fs::create_dir_all(state_directory.join("topology")).expect("topology dir should exist");
        fs::create_dir_all(state_directory.join("shaping")).expect("shaping dir should exist");

        let active_shaping_path = lqos_directory.join("shaping_inputs.json");
        let status_path = state_directory
            .join("topology")
            .join(TOPOLOGY_RUNTIME_STATUS_FILENAME);
        let csv_path = lqos_directory.join("ShapedDevices.csv");

        let active_inputs = TopologyShapingInputsFile {
            circuits: vec![TopologyShapingCircuitInput {
                circuit_id: "runtime-circuit".to_string(),
                circuit_name: "Runtime Circuit".to_string(),
                effective_parent_node_name: "Runtime Parent".to_string(),
                effective_parent_node_id: "runtime-parent-id".to_string(),
                devices: vec![TopologyShapingDeviceInput {
                    device_id: "runtime-device".to_string(),
                    device_name: "Runtime Device".to_string(),
                    ipv4: vec!["192.168.44.9/32".to_string()],
                    ipv6: vec!["2001:db8::44/128".to_string()],
                    ..TopologyShapingDeviceInput::default()
                }],
                ..TopologyShapingCircuitInput::default()
            }],
            ..TopologyShapingInputsFile::default()
        };

        fs::write(
            &active_shaping_path,
            serde_json::to_string_pretty(&active_inputs).expect("active shaping should encode"),
        )
        .expect("active shaping should write");
        fs::write(
            &csv_path,
            "Circuit ID,Circuit Name,Device ID,Device Name,Parent Node,MAC,IPv4,IPv6,Download Min Mbps,Upload Min Mbps,Download Max Mbps,Upload Max Mbps,Comment\ncsv-circuit,CSV Circuit,csv-device,CSV Device,CSV Parent,aa:bb:cc:dd:ee:ff,192.168.55.10/32,,0,0,100,100,\n",
        )
        .expect("csv should write");

        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: Some(state_directory.to_string_lossy().to_string()),
            ..Config::default()
        };
        let source_generation = lqos_config::compute_topology_source_generation(&config)
            .expect("generation should compute");
        write_runtime_status(&status_path, true, &active_shaping_path, &source_generation);

        let (loaded, source) = load_shaped_devices_from_preferred_source(&config)
            .expect("preferred source should load");

        assert_eq!(source, ShapedDevicesLoadSource::RuntimeShapingInputs);
        assert_eq!(loaded.devices.len(), 1);
        assert_eq!(loaded.devices[0].circuit_id, "runtime-circuit");
        assert_eq!(loaded.devices[0].parent_node, "Runtime Parent");
        assert_eq!(
            loaded.devices[0].parent_node_id.as_deref(),
            Some("runtime-parent-id")
        );
        assert_eq!(
            loaded.devices[0].ipv4,
            vec![(Ipv4Addr::new(192, 168, 44, 9), 32)]
        );
        assert_eq!(
            loaded.devices[0].ipv6,
            vec![("2001:db8::44".parse::<Ipv6Addr>().expect("valid ipv6"), 128)]
        );
    }
}

/// K2 slice-3 3a: field oracles for the catalog→`Circuit` mapping shared by the
/// circuit WS/dashlet path and the GetAllCircuits/GetCircuitById bus arms.
#[cfg(test)]
mod bridge_catalog_tests {
    use super::*;
    use crate::bridge_analytics::IpLiveRow;
    use std::net::IpAddr;

    fn catalog_device(circuit_id: &str, ip_v4: &str) -> ShapedDevice {
        ShapedDevice {
            circuit_id: circuit_id.to_string(),
            circuit_name: "Bench Client 1".to_string(),
            device_id: "d1".to_string(),
            device_name: "dev1".to_string(),
            parent_node: "s10-a-ap0".to_string(),
            ipv4: vec![(ip_v4.parse().expect("ipv4 fixture"), 32)],
            ipv6: vec![],
            download_max_mbps: 200.0,
            upload_max_mbps: 100.0,
            ..Default::default()
        }
    }

    fn overlay_for_test(
        rows: &mut [Circuit],
        catalog_devices: &[ShapedDevice],
        by_ip: &FxHashMap<IpAddr, IpLiveRow>,
        by_circuit_id: &FxHashMap<
            String,
            crate::bridge_analytics::translate::CircuitLiveRow,
        >,
    ) {
        let mut shaped = ConfigShapedDevices::default();
        shaped.replace_with_new_data(catalog_devices.to_vec());
        let catalog = lqos_network_devices::ShapedDevicesCatalog::from_shaped_devices(Arc::new(shaped));
        let snapshot = Arc::new(crate::bridge_analytics::BridgeStatsSnapshot {
            by_ip: by_ip.clone(),
            by_circuit_id: by_circuit_id.clone(),
            ..Default::default()
        });
        overlay_device_rates_with_catalog(rows, &snapshot, &catalog);
    }

    fn live_ip(
        shaped_down: u64,
        shaped_up: u64,
        actual_down: u64,
        actual_up: u64,
        packets: u64,
        rtt_nanos: Option<u64>,
        last_seen_nanos: u64,
    ) -> IpLiveRow {
        IpLiveRow {
            bytes_per_second: DownUpOrder {
                down: actual_down,
                up: actual_up,
            },
            shaped_bytes_per_second: DownUpOrder {
                down: shaped_down,
                up: shaped_up,
            },
            tcp_packets: packets,
            rtt_current_p50_nanos: rtt_nanos,
            last_seen_nanos,
            ..Default::default()
        }
    }

    fn circuit_live_row(
        shaped_down: u64,
        shaped_up: u64,
        last_seen_nanos: u64,
    ) -> crate::bridge_analytics::translate::CircuitLiveRow {
        crate::bridge_analytics::translate::CircuitLiveRow {
            bytes_per_second: DownUpOrder {
                down: shaped_down + 150,
                up: shaped_up + 75,
            },
            shaped_bytes_per_second: DownUpOrder {
                down: shaped_down,
                up: shaped_up,
            },
            rtt_current_p50_nanos: DownUpOrder {
                down: Some(2_807_000),
                up: Some(1_500_000),
            },
            tcp_retransmit_sample: down_up_retransmit_sample(
                DownUpOrder { down: 4, up: 2 },
                DownUpOrder { down: 140, up: 90 },
            ),
            last_seen_nanos,
            ..Default::default()
        }
    }

    /// The catalog rows carry IDENTITY + plan and HONEST ZERO rates; the
    /// production overlay fills the live shaped headline + actual companion.
    #[test]
    fn catalog_rows_carry_identity_and_overlay_fills_rates() {
        let devices = [catalog_device("c1", "100.97.0.1")];
        let mut rows = catalog_rows_to_circuits(&devices);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ip, "100.97.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(rows[0].circuit_id.as_deref(), Some("c1"));
        assert_eq!(rows[0].device_id.as_deref(), Some("d1"));
        assert_eq!(rows[0].device_name.as_deref(), Some("dev1"));
        assert_eq!(rows[0].parent_node.as_deref(), Some("s10-a-ap0"));
        assert_eq!(rows[0].plan.down, 200.0);
        assert_eq!(rows[0].plan.up, 100.0);
        assert_eq!(rows[0].bytes_per_second.down, 0, "honest zero before overlay");
        assert_eq!(
            rows[0].actual_bytes_per_second.up, 0,
            "honest zero before overlay"
        );

        let mut by_ip = FxHashMap::default();
        by_ip.insert(
            "100.97.0.1".parse::<IpAddr>().unwrap(),
            live_ip(800, 400, 1000, 500, 31_399, None, 7_000_000),
        );
        overlay_for_test(&mut rows, &devices, &by_ip, &FxHashMap::default());
        assert_eq!(
            rows[0].bytes_per_second.down, 800,
            "shaped headline from by_ip"
        );
        assert_eq!(
            rows[0].actual_bytes_per_second.down, 1000,
            "actual companion from by_ip"
        );
        assert_eq!(rows[0].tcp_retransmit_sample.down.packets.get(), 31_399);
        assert_eq!(rows[0].tcp_retransmit_sample.down.retransmits.get(), 0);
        assert_eq!(rows[0].last_seen_nanos, 7_000_000);

        // An unknown-IP device keeps the honest zeros (no fabrication).
        let unmapped_devices = [catalog_device("c1", "0.0.0.0")];
        let mut unmapped = catalog_rows_to_circuits(&unmapped_devices);
        overlay_for_test(&mut unmapped, &unmapped_devices, &by_ip, &FxHashMap::default());
        assert_eq!(unmapped[0].bytes_per_second.down, 0);
    }

    /// Multiple subnets owned by one device aggregate into the device row:
    /// rates, packets, retransmits, RTT and freshest last-seen.
    #[test]
    fn multi_subnet_device_aggregates_all_subnets_and_last_seen() {
        let device = ShapedDevice {
            circuit_id: "c1".to_string(),
            circuit_name: "Multi Subnet".to_string(),
            device_id: "d1".to_string(),
            device_name: "dev1".to_string(),
            parent_node: "s10-a-ap0".to_string(),
            ipv4: vec![
                (Ipv4Addr::new(100, 97, 0, 10), 32),
                (Ipv4Addr::new(10, 20, 0, 0), 24),
            ],
            download_max_mbps: 200.0,
            upload_max_mbps: 100.0,
            ..Default::default()
        };
        let devices = [device];
        let mut rows = catalog_rows_to_circuits(&devices);
        let mut by_ip = FxHashMap::default();
        by_ip.insert(
            "100.97.0.10".parse().unwrap(),
            live_ip(100, 50, 120, 60, 10, Some(2_000_000), 9_000_000),
        );
        by_ip.insert(
            "10.20.0.55".parse().unwrap(),
            live_ip(300, 150, 340, 170, 20, Some(4_000_000), 4_000_000),
        );
        overlay_for_test(&mut rows, &devices, &by_ip, &FxHashMap::default());
        assert_eq!(rows[0].bytes_per_second, DownUpOrder { down: 400, up: 200 });
        assert_eq!(
            rows[0].actual_bytes_per_second,
            DownUpOrder { down: 460, up: 230 }
        );
        assert_eq!(rows[0].tcp_retransmit_sample.down.packets.get(), 30);
        assert_eq!(rows[0].rtt_current_p50_nanos.down, Some(3_000_000));
        assert_eq!(
            rows[0].last_seen_nanos, 4_000_000,
            "the freshest (smallest age) host wins"
        );
    }

    /// Longest-prefix precedence: a /32 host belongs to its own device while
    /// another host under the same /24 belongs to the /24 device.
    #[test]
    fn lpm_overlap_precedence_attributes_hosts_to_the_longest_prefix() {
        let specific = ShapedDevice {
            circuit_id: "c1".to_string(),
            device_id: "d-specific".to_string(),
            ipv4: vec![(Ipv4Addr::new(10, 0, 0, 5), 32)],
            ..Default::default()
        };
        let network = ShapedDevice {
            circuit_id: "c1".to_string(),
            device_id: "d-network".to_string(),
            ipv4: vec![(Ipv4Addr::new(10, 0, 0, 0), 24)],
            ..Default::default()
        };
        let devices = [specific, network];
        let mut rows = catalog_rows_to_circuits(&devices);
        let mut by_ip = FxHashMap::default();
        by_ip.insert(
            "10.0.0.5".parse().unwrap(),
            live_ip(500, 0, 500, 0, 1, None, 1_000_000),
        );
        by_ip.insert(
            "10.0.0.6".parse().unwrap(),
            live_ip(600, 0, 600, 0, 1, None, 1_000_000),
        );
        overlay_for_test(&mut rows, &devices, &by_ip, &FxHashMap::default());
        let specific_row = rows
            .iter()
            .find(|row| row.device_id.as_deref() == Some("d-specific"))
            .unwrap();
        let network_row = rows
            .iter()
            .find(|row| row.device_id.as_deref() == Some("d-network"))
            .unwrap();
        assert_eq!(specific_row.bytes_per_second.down, 500);
        assert_eq!(network_row.bytes_per_second.down, 600);
    }

    /// A single-device tunnel circuit has no catalog IP; the circuit row is
    /// exactly that device's rate, RTT and last-seen.
    #[test]
    fn single_device_tunnel_circuit_uses_circuit_row() {
        let devices = [catalog_device("c1", "0.0.0.0")];
        let mut rows = catalog_rows_to_circuits(&devices);
        let mut by_circuit_id = FxHashMap::default();
        by_circuit_id.insert("c1".to_string(), circuit_live_row(1250, 625, 1_000_000));

        overlay_for_test(&mut rows, &devices, &FxHashMap::default(), &by_circuit_id);
        assert_eq!(rows[0].bytes_per_second.down, 1250);
        assert_eq!(rows[0].bytes_per_second.up, 625);
        assert_eq!(rows[0].actual_bytes_per_second.down, 1400);
        assert_eq!(rows[0].actual_bytes_per_second.up, 700);
        assert_eq!(
            rows[0].rtt_current_p50_nanos,
            DownUpOrder {
                down: Some(2_807_000),
                up: Some(1_500_000),
            }
        );
        assert_eq!(rows[0].tcp_retransmit_sample.down.retransmits.get(), 4);
        assert_eq!(rows[0].tcp_retransmit_sample.up.packets.get(), 90);
        assert_eq!(rows[0].last_seen_nanos, 1_000_000);
    }

    /// With more than one device, copying the circuit aggregate onto each row
    /// would invent per-device rates. Leave them at honest zero.
    #[test]
    fn multi_device_tunnel_circuit_does_not_duplicate_circuit_row() {
        let devices = [
            catalog_device("c1", "0.0.0.0"),
            catalog_device("c1", "0.0.0.0"),
        ];
        let mut rows = catalog_rows_to_circuits(&devices);
        let mut by_circuit_id = FxHashMap::default();
        by_circuit_id.insert("c1".to_string(), circuit_live_row(1250, 625, 1_000_000));

        overlay_for_test(&mut rows, &devices, &FxHashMap::default(), &by_circuit_id);
        for row in &rows {
            assert_eq!(row.bytes_per_second.down, 0);
            assert_eq!(row.bytes_per_second.up, 0);
            assert_eq!(row.actual_bytes_per_second.down, 0);
            assert_eq!(row.last_seen_nanos, 0);
        }
    }

    /// DHCP Discover / ARP / L2 frames inside a VXLAN+VLAN tunnel legitimately
    /// populate `by_ip` with `0.0.0.0` (or `::`). The catalog sentinel IP on a
    /// single-device tunnel circuit must never match those rows and shadow the
    /// `by_circuit_id` fallback.
    #[test]
    fn single_device_tunnel_circuit_ignores_unspecified_by_ip_row() {
        let mut by_ip = FxHashMap::default();
        for addr in ["0.0.0.0", "::"] {
            by_ip.insert(
                addr.parse().expect("unspecified ip"),
                live_ip(0, 632, 0, 632, 0, None, 0),
            );
        }
        let mut by_circuit_id = FxHashMap::default();
        by_circuit_id.insert("c1".to_string(), circuit_live_row(1250, 625, 46_000_000));

        let devices = [catalog_device("c1", "0.0.0.0")];
        let mut v4_rows = catalog_rows_to_circuits(&devices);
        overlay_for_test(&mut v4_rows, &devices, &by_ip, &by_circuit_id);
        assert_eq!(v4_rows[0].bytes_per_second.down, 1250);
        assert_eq!(v4_rows[0].bytes_per_second.up, 625);
        assert_eq!(v4_rows[0].rtt_current_p50_nanos.down, Some(2_807_000));
        assert_eq!(v4_rows[0].last_seen_nanos, 46_000_000);

        // IPv6 unspecified (`::`) must also bypass `by_ip`.
        let mut v6_rows = catalog_rows_to_circuits(&devices);
        v6_rows[0].ip = "::".parse().expect("ipv6 unspecified");
        overlay_for_test(&mut v6_rows, &devices, &by_ip, &by_circuit_id);
        assert_eq!(v6_rows[0].bytes_per_second.down, 1250);
        assert_eq!(v6_rows[0].last_seen_nanos, 46_000_000);
    }

    /// A multi-device tunnel circuit must stay at honest zero even when `by_ip`
    /// contains a `0.0.0.0` DHCP/ARP host row.
    #[test]
    fn multi_device_tunnel_circuit_ignores_unspecified_by_ip_row() {
        let mut by_ip = FxHashMap::default();
        by_ip.insert(
            "0.0.0.0".parse().expect("unspecified ip"),
            live_ip(0, 632, 0, 632, 0, None, 0),
        );
        let mut by_circuit_id = FxHashMap::default();
        by_circuit_id.insert("c1".to_string(), circuit_live_row(1250, 625, 1_000_000));

        let devices = [
            catalog_device("c1", "0.0.0.0"),
            catalog_device("c1", "0.0.0.0"),
        ];
        let mut rows = catalog_rows_to_circuits(&devices);
        overlay_for_test(&mut rows, &devices, &by_ip, &by_circuit_id);
        for row in &rows {
            assert_eq!(row.bytes_per_second.down, 0);
            assert_eq!(row.bytes_per_second.up, 0);
            assert_eq!(row.actual_bytes_per_second.up, 0);
            assert_eq!(row.last_seen_nanos, 0);
        }
    }

    /// A catalog row with no effective parent hands its configured parent to
    /// the resolution pass (the kernel path's shape) — the catalog path never
    /// fabricates a resolved name.
    #[test]
    fn pending_catalog_rows_hand_the_configured_parent_to_resolution() {
        let rows = catalog_rows_to_circuits(&[catalog_device("bridge-catalog-1", "100.97.0.9")]);
        let pending = pending_from_catalog_rows(rows);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].configured_parent.as_deref(), Some("s10-a-ap0"));
        assert!(pending[0].circuit.parent_node.is_none());
    }

    /// §`lqos-74t.47.1.4`: the tree-node QoQ mapping (site → `by_node` by name;
    /// circuit → `by_circuit` by id; root → `global_qoq`; absent → UNKNOWN). There
    /// is no device-kind row; a device's QoQ is its circuit's `by_circuit`.
    #[test]
    fn tree_node_qoo_maps_site_circuit_root_and_unknown() {
        use crate::bridge_analytics::circuit_qoo::CircuitQooSnapshot;
        use lqos_utils::qoq_heatmap::QoqHeatmapBlocks;

        let mut download = [None; 15];
        download[14] = Some(90.0);
        let mut upload = [None; 15];
        upload[14] = Some(80.0);
        let blocks = QoqHeatmapBlocks {
            download_total: download,
            upload_total: upload,
        };
        let mut snapshot = CircuitQooSnapshot::default();
        snapshot.by_node.insert("Site A".to_string(), blocks.clone());
        snapshot.by_circuit.insert("circ-1".to_string(), blocks.clone());
        snapshot.global_qoq = blocks.clone();

        let site = qoo_map_node("Site A", Some("site-a"), Some(0), vec![0]);
        assert_eq!(
            tree_node_qoo_from(&snapshot, &site),
            (Some(90.0), Some(80.0)),
            "site node reads by_node by name"
        );
        let circuit = qoo_map_node("Circuit 1", Some("circ-1"), Some(1), vec![1, 0]);
        assert_eq!(
            tree_node_qoo_from(&snapshot, &circuit),
            (Some(90.0), Some(80.0)),
            "circuit node reads by_circuit by id"
        );
        let root = qoo_map_node("Root", Some("root"), None, Vec::new());
        assert_eq!(
            tree_node_qoo_from(&snapshot, &root),
            (Some(90.0), Some(80.0)),
            "root reads global_qoq"
        );
        let unknown = qoo_map_node("Bogus", Some("bogus"), Some(2), vec![2]);
        assert_eq!(
            tree_node_qoo_from(&snapshot, &unknown),
            (None, None),
            "absent ⇒ UNKNOWN, never 0"
        );
        // Bounded: the ORPHAN umbrella is parentless — it must NOT read
        // `global_qoq` via the root branch; it stays UNKNOWN.
        let orphan = qoo_map_node(
            "Orphans",
            Some(lqos_dataplane_types::ORPHANS_UMBRELLA_NODE_ID),
            None,
            Vec::new(),
        );
        assert_eq!(
            tree_node_qoo_from(&snapshot, &orphan),
            (None, None),
            "ORPHAN umbrella (parentless) ⇒ UNKNOWN, never global_qoq"
        );
    }

    fn qoo_map_node(
        name: &str,
        id: Option<&str>,
        immediate_parent: Option<usize>,
        parents: Vec<usize>,
    ) -> NetworkJsonNode {
        let zeroed = lqos_utils::units::DownUpOrder::zeroed();
        NetworkJsonNode {
            name: name.to_string(),
            id: id.map(str::to_string),
            max_throughput: (0.0, 0.0),
            current_throughput: zeroed,
            current_packets: zeroed,
            current_tcp_packets: zeroed,
            current_udp_packets: zeroed,
            current_icmp_packets: zeroed,
            current_tcp_retransmits: zeroed,
            current_tcp_retransmit_packets: zeroed,
            current_rtt_flows: lqos_utils::units::DownUpOrder::<u32>::zeroed(),
            current_marks: zeroed,
            current_drops: zeroed,
            rtt_buffer: lqos_utils::rtt::RttBuffer::default(),
            parents,
            immediate_parent,
            node_type: None,
            latitude: None,
            longitude: None,
            active_attachment_name: None,
            heatmap: None,
        }
    }

    #[test]
    fn root_display_limit_sets_configured_and_effective_on_the_synthetic_root_only() {
        let root = qoo_map_node("Root", None, None, Vec::new());
        let site = qoo_map_node("SiteA", Some("site-a"), Some(0), vec![0]);
        let rates = Some((2000.0, 1000.0));

        // The synthetic Root with link rates: both fields shown.
        let mut root_t = root.clone_to_transit();
        root_t.configured_max_throughput = root.max_throughput;
        root_t.effective_max_throughput = None;
        apply_root_display_limit(&mut root_t, &root, rates);
        assert_eq!(root_t.configured_max_throughput, (2000.0, 1000.0));
        assert_eq!(root_t.effective_max_throughput, Some((2000.0, 1000.0)));

        // A non-root node is untouched, even with rates supplied.
        let mut site_t = site.clone_to_transit();
        site_t.configured_max_throughput = (0.0, 0.0);
        site_t.effective_max_throughput = None;
        apply_root_display_limit(&mut site_t, &site, rates);
        assert_eq!(site_t.configured_max_throughput, (0.0, 0.0));
        assert_eq!(site_t.effective_max_throughput, None);

        // No rates (config unreadable): the Root is untouched.
        let mut none_t = root.clone_to_transit();
        none_t.configured_max_throughput = (0.0, 0.0);
        none_t.effective_max_throughput = None;
        apply_root_display_limit(&mut none_t, &root, None);
        assert_eq!(none_t.configured_max_throughput, (0.0, 0.0));
        assert_eq!(none_t.effective_max_throughput, None);

        // An existing (E2) effective value is preserved, never overwritten.
        let mut e2_t = root.clone_to_transit();
        e2_t.configured_max_throughput = (0.0, 0.0);
        e2_t.effective_max_throughput = Some((1500.0, 750.0));
        apply_root_display_limit(&mut e2_t, &root, rates);
        assert_eq!(e2_t.configured_max_throughput, (2000.0, 1000.0));
        assert_eq!(e2_t.effective_max_throughput, Some((1500.0, 750.0)));
    }

    #[test]
    fn synthetic_root_requires_the_root_name_and_no_parents() {
        assert!(is_synthetic_root(&qoo_map_node("Root", None, None, Vec::new())));
        assert!(!is_synthetic_root(&qoo_map_node("Root", None, Some(0), vec![0])));
        assert!(!is_synthetic_root(&qoo_map_node("SiteA", None, None, Vec::new())));
    }
}
