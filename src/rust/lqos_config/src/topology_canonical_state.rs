use crate::{
    Config, DeviceRef, TOPOLOGY_ATTACHMENT_AUTO_ID, TOPOLOGY_ATTACHMENT_HEALTH_STATE_FILENAME,
    TOPOLOGY_COMPILED_SHAPING_FILENAME,
    TOPOLOGY_EFFECTIVE_NETWORK_FILENAME, TOPOLOGY_EFFECTIVE_STATE_FILENAME,
    TOPOLOGY_IMPORT_FILENAME, TOPOLOGY_RUNTIME_STATUS_FILENAME, TOPOLOGY_SHAPING_INPUTS_FILENAME,
    TopologyAllowedParent, TopologyEditorNode, TopologyEditorStateError, TopologyEditorStateFile,
    TopologyParentCandidatesError, TopologyParentCandidatesFile,
};
use lqos_utils::hash_to_i64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tracing::warn;

/// Runtime filename carrying canonical topology state used by `lqos_topology`.
pub const TOPOLOGY_CANONICAL_STATE_FILENAME: &str = "topology_canonical_state.json";

/// Builds the DEDUPED display-name assignment for a node set: the
/// human node names (for the dict-keyed legacy import the import
/// fallback already carries the dict key), deduped by the global
/// export-name machinery, plus the AMBIGUOUS base names (raw keys
/// claimed by >1 distinct node — the loud-miss doctrine: a catalog
/// reference to an ambiguous base must never silently pick a
/// winner). Deterministic — `globally_unique_export_names` sorts its
/// input by (name, id), so any node order produces the same result;
/// stable per-INPUT: a same-name sibling flips existing nodes
/// plain↔suffixed. T5 rung 1: the transport for these names is the
/// E2 operator view (the T4 file side-channel retired — names ride
/// E2 natively).
pub fn deduped_display_names(
    nodes: &[TopologyCanonicalNode],
) -> (std::collections::BTreeMap<String, String>, std::collections::BTreeSet<String>)
{
    let base_names_by_id: HashMap<String, String> = nodes
        .iter()
        .map(|node| (node.node_id.clone(), node.node_name.clone()))
        .collect();
    let mut ids_by_base: HashMap<&str, std::collections::BTreeSet<&str>> = HashMap::new();
    for node in nodes {
        if node.node_id.trim().is_empty() {
            continue;
        }
        ids_by_base
            .entry(node.node_name.as_str())
            .or_default()
            .insert(node.node_id.as_str());
    }
    let ambiguous_bases = ids_by_base
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(base, _)| base.to_string())
        .collect();
    (
        globally_unique_export_names(nodes, &base_names_by_id)
            .into_iter()
            .collect(),
        ambiguous_bases,
    )
}

/// Validates the model invariants (T5 ruling 6): unique non-empty
/// ids, parent-exists, acyclic. Evaluated at import AND publish — a
/// failed validate is a LOUD reject, never a silent pass-through.
/// Names may collide (dedupe handles them); ids may not.
///
/// "Single root" interpretation (recorded): the canonical model is a
/// FOREST whose parentless nodes are root-level sites under the
/// implicit topology root — the single synthetic root is added by the
/// projections (E1's DATA_PLANE_ROOT_NODE_ID, E2's tree builder Root),
/// so parentless nodes are legal here by construction. What the model
/// must reject is any chain that does not terminate: dangling parents,
/// self-parents, and cycles.
pub fn validate_topology_nodes(
    nodes: &[TopologyCanonicalNode],
) -> Result<(), Vec<String>> {
    let mut errors: Vec<String> = Vec::new();
    let mut ids_by_node: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for (index, node) in nodes.iter().enumerate() {
        if node.node_id.trim().is_empty() {
            errors.push(format!("node #{index} has an empty id"));
            continue;
        }
        if let Some(first) = ids_by_node.insert(node.node_id.as_str(), index) {
            errors.push(format!(
                "duplicate node id {}: nodes #{first} and #{index}",
                node.node_id
            ));
        }
        if node.current_parent_node_id.as_deref() == Some(node.node_id.as_str()) {
            errors.push(format!("node {} is its own parent", node.node_id));
        }
    }
    for node in nodes {
        let Some(parent) = node.current_parent_node_id.as_deref() else {
            continue;
        };
        if parent.is_empty() || parent == node.node_id {
            continue;
        }
        if !ids_by_node.contains_key(parent) {
            errors.push(format!(
                "node {} has dangling parent {parent}",
                node.node_id
            ));
        }
    }
    // Cycle check: walk each node's ancestry to a root, bounding the
    // walk by the node count.
    let count = nodes.len();
    for node in nodes {
        let mut current = node.current_parent_node_id.as_deref();
        let mut steps = 0;
        while let Some(parent) = current {
            if parent.is_empty() {
                break;
            }
            steps += 1;
            if steps > count {
                errors.push(format!(
                    "cycle detected through node {}",
                    node.node_id
                ));
                break;
            }
            current = nodes
                .iter()
                .find(|candidate| candidate.node_id == parent)
                .and_then(|candidate| candidate.current_parent_node_id.as_deref());
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Source category for canonical topology state ingestion.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TopologyCanonicalIngressKind {
    /// Canonical topology was emitted directly by an integration.
    #[default]
    NativeIntegration,
    /// Canonical topology was imported from a legacy `network.json` file.
    LegacyNetworkJson,
}

/// Classification of where canonical node rate inputs came from.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TopologyCanonicalRateInputSource {
    /// The canonical node rate input came from the richest available attachment metadata.
    AttachmentMax,
    /// The canonical node rate input came from an operator-saved rate override.
    OperatorOverride,
    /// The canonical node rate input came from an imported legacy `network.json`.
    ImportedNetworkJson,
    /// The canonical node rate input came from the compatibility export tree.
    CompatibilityExport,
    /// The source could not be classified.
    #[default]
    Unknown,
}

/// Canonical per-node rate inputs used when compiling effective inherited rates.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TopologyCanonicalRateInput {
    /// Best available canonical intrinsic download cap in Mbps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intrinsic_download_mbps: Option<u64>,
    /// Best available canonical intrinsic upload cap in Mbps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intrinsic_upload_mbps: Option<u64>,
    /// Download cap imported from legacy `network.json`, when canonical IR lacked richer data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_imported_download_mbps: Option<u64>,
    /// Upload cap imported from legacy `network.json`, when canonical IR lacked richer data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_imported_upload_mbps: Option<u64>,
    /// Operator node minimum imported from legacy `network.json`
    /// (`downloadBandwidthMbpsMin`; 74t166 Bug A carry-through). `None` =
    /// the file had no operator minimum; the 1-Mbps floor is applied when
    /// the insight entry is built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_imported_download_mbps_min: Option<u64>,
    /// Operator node minimum imported from legacy `network.json`
    /// (`uploadBandwidthMbpsMin`); see the download field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_imported_upload_mbps_min: Option<u64>,
    /// Where the chosen canonical rate inputs came from.
    #[serde(default)]
    pub source: TopologyCanonicalRateInputSource,
    /// lqos-74t.209: the rate is a value the INTEGRATION filled in (no
    /// operator/CRM rate existed), marked `"rateSource": "integration_default"`
    /// on the network.json node. Provenance only: shaping reads the rate
    /// exactly as before; AP polling may replace a defaulted rate. A separate
    /// flag (not a `source` variant) because `source` already drives shaping
    /// (`network_bandwidth.rs` CompatibilityExport handling).
    #[serde(default, skip_serializing_if = "is_false")]
    pub integration_default: bool,
}

/// The network.json node marker for an integration-filled rate (lqos-74t.209).
pub const RATE_SOURCE_INTEGRATION_DEFAULT: &str = "integration_default";

/// True when a network.json node carries the integration-default rate marker.
pub fn network_node_rate_is_integration_default(node: &Map<String, Value>) -> bool {
    node.get("rateSource").and_then(Value::as_str) == Some(RATE_SOURCE_INTEGRATION_DEFAULT)
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Canonical topology metadata for one node.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TopologyCanonicalNode {
    /// Stable node identifier.
    pub node_id: String,
    /// Display name for the node.
    pub node_name: String,
    /// Optional geographic latitude.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f32>,
    /// Optional geographic longitude.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f32>,
    /// Node kind or type label.
    #[serde(default)]
    pub node_kind: String,
    /// Current canonical logical parent node ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_parent_node_id: Option<String>,
    /// Current canonical logical parent node name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_parent_node_name: Option<String>,
    /// Current canonical concrete attachment ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_attachment_id: Option<String>,
    /// Current canonical concrete attachment label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_attachment_name: Option<String>,
    /// Whether operators may move this node.
    #[serde(default)]
    pub can_move: bool,
    /// Allowed logical parents and their attachment choices.
    #[serde(default)]
    pub allowed_parents: Vec<TopologyAllowedParent>,
    /// Canonical rate inputs used for effective rate compilation.
    #[serde(default)]
    pub rate_input: TopologyCanonicalRateInput,
}

/// Canonical topology state consumed by runtime topology compilation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TopologyCanonicalStateFile {
    /// Schema version for compatibility checks.
    #[serde(default = "default_topology_canonical_schema_version")]
    pub schema_version: u32,
    /// Human-readable source such as `uisp/full2` or `legacy/network.json`.
    #[serde(default)]
    pub source: String,
    /// Unix timestamp when the state was generated, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_unix: Option<u64>,
    /// Stable identity of the imported topology facts plus selected compile mode, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_identity: Option<String>,
    /// How this canonical state entered LibreQoS.
    #[serde(default)]
    pub ingress_kind: TopologyCanonicalIngressKind,
    /// Canonical node metadata.
    #[serde(default)]
    pub nodes: Vec<TopologyCanonicalNode>,
    /// Compatibility canonical tree export preserved for legacy readers and exporters.
    #[serde(default = "empty_json_object")]
    pub compatibility_network_json: Value,
}

impl Default for TopologyCanonicalStateFile {
    fn default() -> Self {
        Self {
            schema_version: default_topology_canonical_schema_version(),
            source: String::new(),
            generated_unix: None,
            ingress_identity: None,
            ingress_kind: TopologyCanonicalIngressKind::NativeIntegration,
            nodes: Vec::new(),
            compatibility_network_json: empty_json_object(),
        }
    }
}

/// Errors returned while reading or writing canonical topology state.
#[derive(Debug, Error)]
pub enum TopologyCanonicalStateError {
    /// Reading or writing the snapshot file failed.
    #[error("Unable to access topology canonical state file: {0}")]
    Io(#[from] std::io::Error),
    /// Serializing or deserializing the snapshot failed.
    #[error("Unable to parse topology canonical state JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// The model failed its invariants (T5 ruling 6) — the payload is
    /// a LOUD reject at import AND publish.
    #[error("Topology canonical state failed validation: {0:?}")]
    Validation(Vec<String>),
}

#[derive(Clone)]
struct NetworkNodeSnapshot {
    export_name: String,
    node_type: String,
    download_mbps: Option<u64>,
    upload_mbps: Option<u64>,
    /// lqos-74t.209: the node's rate is an integration default.
    rate_is_integration_default: bool,
    latitude: Option<f32>,
    longitude: Option<f32>,
}

fn default_topology_canonical_schema_version() -> u32 {
    1
}

fn empty_json_object() -> Value {
    Value::Object(Map::new())
}

pub(crate) fn topology_ingress_fingerprint_from_tokens<I>(tokens: I) -> Option<String>
where
    I: IntoIterator<Item = String>,
{
    let mut identifiers = tokens
        .into_iter()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    if identifiers.is_empty() {
        return None;
    }
    identifiers.sort_unstable();
    identifiers.dedup();

    let mut hasher = Sha256::new();
    hasher.update(b"libreqos-topology-ingress-v1");
    for identifier in identifiers {
        hasher.update([0]);
        hasher.update(identifier.as_bytes());
    }
    Some(crate::hex_encoding::encode_hex_lower(hasher.finalize()))
}

/// Returns a stable identity hash for imported topology facts and compile mode selection.
pub fn topology_ingress_identity_from_tokens<I>(tokens: I) -> Option<String>
where
    I: IntoIterator<Item = String>,
{
    let mut identifiers = tokens
        .into_iter()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    if identifiers.is_empty() {
        return None;
    }
    identifiers.sort_unstable();
    identifiers.dedup();

    let mut hasher = Sha256::new();
    hasher.update(b"libreqos-topology-ingress-identity-v1");
    for identifier in identifiers {
        hasher.update([0]);
        hasher.update(identifier.as_bytes());
    }
    Some(crate::hex_encoding::encode_hex_lower(hasher.finalize()))
}

fn collect_network_json_ingress_tokens(map: &Map<String, Value>, out: &mut Vec<String>) {
    for (key, value) in map {
        let Some(node) = value.as_object() else {
            continue;
        };
        let node_name = node
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(key)
            .to_string();
        out.push(legacy_node_id(node, &node_name));
        if let Some(children) = node.get("children").and_then(Value::as_object) {
            collect_network_json_ingress_tokens(children, out);
        }
    }
}

pub(crate) fn topology_ingress_fingerprint_for_network_json(
    network_json: &Value,
) -> Option<String> {
    let map = network_json.as_object()?;
    let mut tokens = Vec::new();
    collect_network_json_ingress_tokens(map, &mut tokens);
    topology_ingress_fingerprint_from_tokens(tokens)
}

pub(crate) fn current_topology_ingress_identity(
    config: &Config,
) -> Result<Option<String>, TopologyCanonicalStateError> {
    // Phase C S4: the materialized import is the ONE ingress identity source.
    let topology_import_path = config.topology_state_file_path(TOPOLOGY_IMPORT_FILENAME);
    if topology_import_path.exists() {
        let raw = std::fs::read_to_string(topology_import_path)?;
        let imported = serde_json::from_str::<Value>(&raw)?;
        if let Some(identity) = imported
            .get("ingress_identity")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(Some(identity.to_string()));
        }
    }

    let parent_candidates =
        TopologyParentCandidatesFile::load(config).map_err(|err| match err {
            TopologyParentCandidatesError::Io(inner) => TopologyCanonicalStateError::Io(inner),
            TopologyParentCandidatesError::Json(inner) => TopologyCanonicalStateError::Json(inner),
        })?;
    if let Some(identity) = parent_candidates
        .ingress_identity
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(Some(identity.to_string()));
    }

    Ok(None)
}

fn quarantine_target_path(config: &Config, path: &Path, stamp: u64, attempt: usize) -> PathBuf {
    let quarantine_directory = topology_stale_directory_path(config);
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if attempt == 0 {
        quarantine_directory.join(format!("{filename}.stale-{stamp}"))
    } else {
        quarantine_directory.join(format!("{filename}.stale-{stamp}-{attempt}"))
    }
}

fn topology_stale_directory_path(config: &Config) -> PathBuf {
    config.quarantine_state_directory_path()
}

/// Phase D: read-only currency check shared by the loader and the repair entry.
fn canonical_state_is_current(state: &TopologyCanonicalStateFile, config: &Config) -> bool {
    if state.nodes.is_empty() {
        return false;
    }
    state.ingress_kind == TopologyCanonicalIngressKind::NativeIntegration
        && match state.matches_current_ingress(config) {
            Ok(is_current) => is_current,
            Err(err) => {
                warn!(
                    "Unable to validate topology canonical state against current ingress; preserving existing state: {err}"
                );
                true
            }
        }
}

/// Phase D: the explicit stale-canonical quarantine, moved out of the read-only
/// loader. Called by `repair_runtime_state` only — never by a read/verify path.
pub fn repair_stale_topology_state(
    config: &Config,
) -> Result<(), TopologyCanonicalStateError> {
    let state = TopologyCanonicalStateFile::load(config)?;
    if state.nodes.is_empty() || canonical_state_is_current(&state, config) {
        return Ok(());
    }
    quarantine_stale_topology_state(
        config,
        &format!(
            "canonical topology source '{}' does not match current topology ingress identity",
            state.source
        ),
    )
}

pub(crate) fn quarantine_stale_topology_state(
    config: &Config,
    reason: &str,
) -> Result<(), TopologyCanonicalStateError> {
    let quarantine_directory = topology_stale_directory_path(config);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let mut moved = Vec::new();
    let paths = [
        config.topology_state_read_path(TOPOLOGY_CANONICAL_STATE_FILENAME),
        config.shaping_state_read_path(TOPOLOGY_COMPILED_SHAPING_FILENAME),
        config.topology_state_read_path(TOPOLOGY_ATTACHMENT_HEALTH_STATE_FILENAME),
        config.topology_state_read_path(TOPOLOGY_EFFECTIVE_NETWORK_FILENAME),
        config.topology_state_read_path(TOPOLOGY_EFFECTIVE_STATE_FILENAME),
        config.topology_state_read_path(TOPOLOGY_RUNTIME_STATUS_FILENAME),
        config.shaping_state_read_path(TOPOLOGY_SHAPING_INPUTS_FILENAME),
    ];

    std::fs::create_dir_all(&quarantine_directory)?;

    for path in paths {
        if !path.exists() {
            continue;
        }

        let mut attempt = 0usize;
        loop {
            let target = quarantine_target_path(config, &path, stamp, attempt);
            if target.exists() {
                attempt += 1;
                continue;
            }
            std::fs::rename(&path, &target)?;
            moved.push((
                path.file_name()
                    .and_then(|name| name.to_str())
                    .or_else(|| path.to_str())
                    .unwrap_or_default()
                    .to_string(),
                target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_string(),
            ));
            break;
        }
    }

    if !moved.is_empty() {
        let summary = moved
            .iter()
            .map(|(from, to)| format!("{from} -> {to}"))
            .collect::<Vec<_>>()
            .join(", ");
        warn!(
            "Quarantined stale topology state because it does not match current ingress: {reason}. {summary}"
        );
    }

    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
struct InsightLogicalNodeEntry {
    node_id: String,
    export_name: String,
    node_kind: String,
    download_mbps: Option<u64>,
    upload_mbps: Option<u64>,
    /// Operator node minimum (74t166): carries `downloadBandwidthMbpsMin`
    /// through the rebuilt network json so `write_node_commits` sees it.
    /// Serde default 1 for states persisted before the fields existed
    /// (commit stays max(1, circuit sum) = the pre-74t166 behavior).
    #[serde(default = "default_node_mbps_min")]
    download_mbps_min: u64,
    #[serde(default = "default_node_mbps_min")]
    upload_mbps_min: u64,
    latitude: Option<f32>,
    longitude: Option<f32>,
}

fn default_node_mbps_min() -> u64 {
    1
}

fn canonical_node_rates(node: &TopologyCanonicalNode) -> (Option<u64>, Option<u64>) {
    (
        node.rate_input
            .intrinsic_download_mbps
            .or(node.rate_input.legacy_imported_download_mbps),
        node.rate_input
            .intrinsic_upload_mbps
            .or(node.rate_input.legacy_imported_upload_mbps),
    )
}

fn normalized_insight_node_kind(kind: &str) -> String {
    if kind.eq_ignore_ascii_case("ap") {
        "AP".to_string()
    } else if kind.is_empty() || kind.eq_ignore_ascii_case("site") {
        "Site".to_string()
    } else {
        kind.to_string()
    }
}

fn short_node_suffix(node_id: &str) -> String {
    let short = node_id.rsplit(':').next().unwrap_or(node_id);
    short.chars().take(8).collect()
}

fn unique_export_name(name: &str, node_id: &str, used_names: &mut HashSet<String>) -> String {
    if used_names.insert(name.to_string()) {
        return name.to_string();
    }

    let short = format!("{name} [{}]", short_node_suffix(node_id));
    if used_names.insert(short.clone()) {
        return short;
    }

    let fallback = format!("{name} [{node_id}]");
    used_names.insert(fallback.clone());
    fallback
}

fn duplicate_export_name(name: &str, node_id: &str, used_names: &mut HashSet<String>) -> String {
    let short = format!("{name} [{}]", short_node_suffix(node_id));
    if used_names.insert(short.clone()) {
        return short;
    }

    let fallback = format!("{name} [{node_id}]");
    used_names.insert(fallback.clone());
    fallback
}

fn globally_unique_export_names(
    nodes: &[TopologyCanonicalNode],
    base_names_by_id: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut node_ids_by_name = HashMap::<&str, HashSet<&str>>::new();
    let mut site_name_owner_by_base = HashMap::<&str, Option<&str>>::new();
    for node in nodes {
        let Some(base_name) = base_names_by_id.get(&node.node_id) else {
            continue;
        };
        node_ids_by_name
            .entry(base_name.as_str())
            .or_default()
            .insert(node.node_id.as_str());
        if normalized_insight_node_kind(&node.node_kind) == "Site" {
            match site_name_owner_by_base.entry(base_name.as_str()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Some(node.node_id.as_str()));
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if *entry.get() != Some(node.node_id.as_str()) {
                        entry.insert(None);
                    }
                }
            }
        }
    }

    let mut ordered_nodes = nodes.iter().collect::<Vec<_>>();
    ordered_nodes.sort_unstable_by(|left, right| {
        let left_name = base_names_by_id
            .get(&left.node_id)
            .map(String::as_str)
            .unwrap_or(left.node_name.as_str());
        let right_name = base_names_by_id
            .get(&right.node_id)
            .map(String::as_str)
            .unwrap_or(right.node_name.as_str());
        left_name
            .cmp(right_name)
            .then_with(|| left.node_id.cmp(&right.node_id))
    });

    let mut used_names = HashSet::new();
    let mut assigned_node_ids = HashSet::new();
    let mut export_names = HashMap::new();
    for node in ordered_nodes {
        if !assigned_node_ids.insert(node.node_id.as_str()) {
            continue;
        }
        let base_name = base_names_by_id
            .get(&node.node_id)
            .map(String::as_str)
            .unwrap_or(node.node_name.as_str());
        let duplicate_count = node_ids_by_name
            .get(base_name)
            .map(HashSet::len)
            .unwrap_or_default();
        let plain_site_owner = site_name_owner_by_base.get(base_name).copied().flatten();
        let export_name = if duplicate_count > 1 && plain_site_owner != Some(node.node_id.as_str())
        {
            duplicate_export_name(base_name, &node.node_id, &mut used_names)
        } else {
            unique_export_name(base_name, &node.node_id, &mut used_names)
        };
        export_names.insert(node.node_id.clone(), export_name);
    }
    export_names
}

fn build_insight_logical_entry_json(
    entry_id: &str,
    entries: &HashMap<String, InsightLogicalNodeEntry>,
    children_by_parent: &HashMap<String, Vec<String>>,
    visiting: &mut HashSet<String>,
) -> (Value, u64, u64) {
    let Some(entry) = entries.get(entry_id) else {
        return (Value::Object(Map::new()), 1, 1);
    };

    if !visiting.insert(entry_id.to_string()) {
        let download = entry.download_mbps.unwrap_or(1);
        let upload = entry.upload_mbps.unwrap_or(1);
        let mut map = Map::new();
        map.insert("name".into(), entry.export_name.clone().into());
        map.insert("id".into(), entry.node_id.clone().into());
        map.insert(
            "type".into(),
            normalized_insight_node_kind(&entry.node_kind).into(),
        );
        if let Some(latitude) = entry.latitude {
            map.insert("latitude".into(), serde_json::json!(latitude));
        }
        if let Some(longitude) = entry.longitude {
            map.insert("longitude".into(), serde_json::json!(longitude));
        }
        map.insert("downloadBandwidthMbps".into(), download.into());
        map.insert("uploadBandwidthMbps".into(), upload.into());
        // 74t166: the operator minimum rides the rebuilt json so
        // `write_node_commits` sees it (Bug A carry-through).
        map.insert(
            "downloadBandwidthMbpsMin".into(),
            entry.download_mbps_min.into(),
        );
        map.insert(
            "uploadBandwidthMbpsMin".into(),
            entry.upload_mbps_min.into(),
        );
        map.insert("children".into(), Value::Object(Map::new()));
        return (Value::Object(map), download, upload);
    }

    let mut child_ids = children_by_parent
        .get(entry_id)
        .cloned()
        .unwrap_or_default();
    child_ids.sort_unstable_by(|left_id, right_id| {
        let left = entries
            .get(left_id)
            .expect("child entry should exist when sorting Insight logical tree");
        let right = entries
            .get(right_id)
            .expect("child entry should exist when sorting Insight logical tree");
        left.export_name
            .cmp(&right.export_name)
            .then_with(|| left.node_id.cmp(&right.node_id))
    });

    let mut children = Map::new();
    let mut used_names = HashSet::new();
    let mut max_child_download = 0u64;
    let mut max_child_upload = 0u64;
    for child_id in child_ids {
        let child = entries
            .get(&child_id)
            .expect("child entry should exist when building Insight logical tree");
        let child_key = unique_export_name(&child.export_name, &child.node_id, &mut used_names);
        let (child_value, child_download, child_upload) =
            build_insight_logical_entry_json(&child_id, entries, children_by_parent, visiting);
        max_child_download = max_child_download.max(child_download);
        max_child_upload = max_child_upload.max(child_upload);
        children.insert(child_key, child_value);
    }

    visiting.remove(entry_id);

    let download = entry
        .download_mbps
        .or_else(|| (max_child_download > 0).then_some(max_child_download))
        .unwrap_or(1);
    let upload = entry
        .upload_mbps
        .or_else(|| (max_child_upload > 0).then_some(max_child_upload))
        .unwrap_or(1);

    let mut map = Map::new();
    map.insert("name".into(), entry.export_name.clone().into());
    map.insert("id".into(), entry.node_id.clone().into());
    map.insert(
        "type".into(),
        normalized_insight_node_kind(&entry.node_kind).into(),
    );
    if let Some(latitude) = entry.latitude {
        map.insert("latitude".into(), serde_json::json!(latitude));
    }
    if let Some(longitude) = entry.longitude {
        map.insert("longitude".into(), serde_json::json!(longitude));
    }
    map.insert("downloadBandwidthMbps".into(), download.into());
    map.insert("uploadBandwidthMbps".into(), upload.into());
    // 74t166: the operator minimum rides the rebuilt json so
    // `write_node_commits` sees it (Bug A carry-through).
    map.insert(
        "downloadBandwidthMbpsMin".into(),
        entry.download_mbps_min.into(),
    );
    map.insert(
        "uploadBandwidthMbpsMin".into(),
        entry.upload_mbps_min.into(),
    );
    map.insert("children".into(), Value::Object(children));

    (Value::Object(map), download, upload)
}

fn atomic_write_json<T: Serialize>(
    path: &Path,
    value: &T,
) -> Result<(), TopologyCanonicalStateError> {
    let raw = serde_json::to_string_pretty(value)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp_path = path.with_extension("tmp");
    let mut file = File::create(&temp_path)?;
    file.write_all(raw.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temp_path, path)?;
    Ok(())
}

fn canonical_rate_input_from_network_snapshot(
    node: &TopologyEditorNode,
    snapshot: Option<&NetworkNodeSnapshot>,
) -> TopologyCanonicalRateInput {
    let mut explicit_download = None;
    let mut explicit_upload = None;
    for attachment in node
        .allowed_parents
        .iter()
        .flat_map(|parent| parent.attachment_options.iter())
        .filter(|attachment| attachment.attachment_id != TOPOLOGY_ATTACHMENT_AUTO_ID)
    {
        if let Some(download) = attachment
            .download_bandwidth_mbps
            .or(attachment.capacity_mbps)
        {
            explicit_download =
                Some(explicit_download.map_or(download, |current: u64| current.max(download)));
        }
        if let Some(upload) = attachment
            .upload_bandwidth_mbps
            .or(attachment.capacity_mbps)
        {
            explicit_upload =
                Some(explicit_upload.map_or(upload, |current: u64| current.max(upload)));
        }
    }

    if explicit_download.is_some() || explicit_upload.is_some() {
        return TopologyCanonicalRateInput {
            intrinsic_download_mbps: explicit_download,
            intrinsic_upload_mbps: explicit_upload,
            legacy_imported_download_mbps: snapshot.and_then(|node| node.download_mbps),
            legacy_imported_upload_mbps: snapshot.and_then(|node| node.upload_mbps),
                legacy_imported_download_mbps_min: None,
                legacy_imported_upload_mbps_min: None,
                integration_default: false,
            source: TopologyCanonicalRateInputSource::AttachmentMax,
        };
    }

    TopologyCanonicalRateInput {
        intrinsic_download_mbps: snapshot.and_then(|node| node.download_mbps),
        intrinsic_upload_mbps: snapshot.and_then(|node| node.upload_mbps),
        legacy_imported_download_mbps: snapshot.and_then(|node| node.download_mbps),
        legacy_imported_upload_mbps: snapshot.and_then(|node| node.upload_mbps),
                legacy_imported_download_mbps_min: None,
                legacy_imported_upload_mbps_min: None,
                integration_default: snapshot.is_some_and(|node| node.rate_is_integration_default),
        source: if snapshot.is_some() {
            TopologyCanonicalRateInputSource::CompatibilityExport
        } else {
            TopologyCanonicalRateInputSource::Unknown
        },
    }
}

fn read_u64_field(node: &Map<String, Value>, key: &str) -> Option<u64> {
    node.get(key).and_then(|value| match value {
        Value::Number(number) => {
            if let Some(value) = number.as_u64() {
                Some(value)
            } else if let Some(value) = number.as_f64() {
                (value >= 0.0).then_some(value.round() as u64)
            } else {
                None
            }
        }
        _ => None,
    })
}

fn read_f32_field(node: &Map<String, Value>, key: &str) -> Option<f32> {
    node.get(key).and_then(|value| match value {
        Value::Number(number) => number.as_f64().map(|value| value as f32),
        _ => None,
    })
}

fn build_network_node_index(
    map: &Map<String, Value>,
    by_id: &mut HashMap<String, NetworkNodeSnapshot>,
    by_name: &mut HashMap<String, NetworkNodeSnapshot>,
) {
    for (key, value) in map {
        let Some(node) = value.as_object() else {
            continue;
        };
        let name = node
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(key)
            .to_string();
        let snapshot = NetworkNodeSnapshot {
            export_name: key.to_string(),
            node_type: node
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            download_mbps: read_u64_field(node, "downloadBandwidthMbps"),
            upload_mbps: read_u64_field(node, "uploadBandwidthMbps"),
            rate_is_integration_default: network_node_rate_is_integration_default(node),
            latitude: read_f32_field(node, "latitude"),
            longitude: read_f32_field(node, "longitude"),
        };
        by_name.insert(name.clone(), snapshot.clone());
        if let Some(node_id) = node.get("id").and_then(Value::as_str) {
            by_id.insert(node_id.to_string(), snapshot.clone());
        }
        if let Some(children) = node.get("children").and_then(Value::as_object) {
            build_network_node_index(children, by_id, by_name);
        }
    }
}

fn network_node_snapshot_for_editor_node<'a>(
    node: &TopologyEditorNode,
    by_id: &'a HashMap<String, NetworkNodeSnapshot>,
    by_name: &'a HashMap<String, NetworkNodeSnapshot>,
) -> Option<&'a NetworkNodeSnapshot> {
    by_id
        .get(&node.node_id)
        .or_else(|| by_name.get(&node.node_name))
}

pub(crate) fn legacy_id_for_name(name: &str) -> String {
    format!(
        "libreqos:legacy-network-json:node:{:016x}",
        hash_to_i64(name) as u64
    )
}

fn legacy_node_id(node: &Map<String, Value>, fallback_name: &str) -> String {
    node.get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| legacy_id_for_name(fallback_name))
}

type LegacyIdByTreeParent<'a> = HashMap<(&'a str, &'a str), Option<&'a str>>;
type LegacyIdByParentName<'a> = HashMap<(&'a str, Option<&'a str>), Option<&'a str>>;
type LegacyIdByName<'a> = HashMap<&'a str, Option<&'a str>>;

fn legacy_node_id_lookups(
    nodes: &[TopologyCanonicalNode],
) -> (
    LegacyIdByTreeParent<'_>,
    LegacyIdByParentName<'_>,
    LegacyIdByName<'_>,
) {
    let mut by_tree_parent_id = HashMap::new();
    let mut by_parent_name = HashMap::new();
    let mut by_name = HashMap::new();

    for node in nodes {
        let node_id = (!node.node_id.trim().is_empty()).then_some(node.node_id.as_str());
        if let Some(tree_parent_id) = node.current_attachment_id.as_deref() {
            by_tree_parent_id
                .entry((node.node_name.as_str(), tree_parent_id))
                .and_modify(|entry| *entry = None)
                .or_insert(node_id);
        }
        by_parent_name
            .entry((
                node.node_name.as_str(),
                node.current_parent_node_name.as_deref(),
            ))
            .and_modify(|entry| *entry = None)
            .or_insert(node_id);
        by_name
            .entry(node.node_name.as_str())
            .and_modify(|entry| *entry = None)
            .or_insert(node_id);
    }

    (by_tree_parent_id, by_parent_name, by_name)
}

fn legacy_node_id_from_lookups<'a>(
    node_name: &str,
    tree_parent_id: Option<&str>,
    parent_node_name: Option<&str>,
    by_tree_parent_id: &LegacyIdByTreeParent<'a>,
    by_parent_name: &LegacyIdByParentName<'a>,
    by_name: &LegacyIdByName<'a>,
) -> Option<&'a str> {
    tree_parent_id
        .and_then(|parent_id| by_tree_parent_id.get(&(node_name, parent_id)))
        .copied()
        .flatten()
        .or_else(|| {
            by_parent_name
                .get(&(node_name, parent_node_name))
                .copied()
                .flatten()
        })
        .or_else(|| by_name.get(node_name).copied().flatten())
}

fn add_missing_legacy_node_ids(
    map: &mut Map<String, Value>,
    parent_node_id: Option<&str>,
    parent_node_name: Option<&str>,
    by_tree_parent_id: &LegacyIdByTreeParent<'_>,
    by_parent_name: &LegacyIdByParentName<'_>,
    by_name: &LegacyIdByName<'_>,
) {
    for (key, value) in map {
        let Some(node) = value.as_object_mut() else {
            continue;
        };
        let node_name = node
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(key)
            .to_string();
        if node
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|id| id.trim().is_empty())
        {
            let node_id = legacy_node_id_from_lookups(
                &node_name,
                parent_node_id,
                parent_node_name,
                by_tree_parent_id,
                by_parent_name,
                by_name,
            )
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| legacy_id_for_name(&node_name));
            node.insert("id".to_string(), Value::String(node_id));
        }
        let node_id = node
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(children) = node.get_mut("children").and_then(Value::as_object_mut) {
            add_missing_legacy_node_ids(
                children,
                node_id.as_deref(),
                Some(&node_name),
                by_tree_parent_id,
                by_parent_name,
                by_name,
            );
        }
    }
}

fn normalize_legacy_canonical_node_ids(nodes: &mut [TopologyCanonicalNode]) {
    for node in nodes.iter_mut() {
        if node.node_id.trim().is_empty() {
            node.node_id = legacy_id_for_name(&node.node_name);
        }
    }
}

fn normalize_legacy_network_json_node_ids(
    network_json: &mut Value,
    canonical_nodes: &[TopologyCanonicalNode],
) {
    if let Some(map) = network_json.as_object_mut() {
        let (by_tree_parent_id, by_parent_name, by_name) = legacy_node_id_lookups(canonical_nodes);
        add_missing_legacy_node_ids(
            map,
            None,
            None,
            &by_tree_parent_id,
            &by_parent_name,
            &by_name,
        );
    }
}

fn import_legacy_network_children(
    map: &Map<String, Value>,
    logical_parent: Option<(String, String)>,
    attachment_context: Option<(String, String)>,
    out: &mut Vec<TopologyCanonicalNode>,
) {
    for (key, value) in map {
        let Some(node) = value.as_object() else {
            continue;
        };
        let node_name = node
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(key)
            .to_string();
        let node_id = legacy_node_id(node, &node_name);
        let node_kind = node
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let download = read_u64_field(node, "downloadBandwidthMbps");
        let upload = read_u64_field(node, "uploadBandwidthMbps");
        // 74t166 Bug A: carry the operator node minimums through the import
        // (absent => None; the 1-Mbps floor is applied at the insight entry).
        let download_min = read_u64_field(node, "downloadBandwidthMbpsMin");
        let upload_min = read_u64_field(node, "uploadBandwidthMbpsMin");
        let latitude = read_f32_field(node, "latitude");
        let longitude = read_f32_field(node, "longitude");

        let (
            current_parent_node_id,
            current_parent_node_name,
            current_attachment_id,
            current_attachment_name,
        ) = if node_kind.eq_ignore_ascii_case("site") {
            let logical = logical_parent.clone();
            let attachment = attachment_context.clone().or_else(|| logical.clone());
            (
                logical.as_ref().map(|entry| entry.0.clone()),
                logical.as_ref().map(|entry| entry.1.clone()),
                attachment.as_ref().map(|entry| entry.0.clone()),
                attachment.as_ref().map(|entry| entry.1.clone()),
            )
        } else {
            let parent = logical_parent.clone();
            let attachment = attachment_context.clone().or_else(|| parent.clone());
            (
                parent.as_ref().map(|entry| entry.0.clone()),
                parent.as_ref().map(|entry| entry.1.clone()),
                attachment.as_ref().map(|entry| entry.0.clone()),
                attachment.as_ref().map(|entry| entry.1.clone()),
            )
        };

        out.push(TopologyCanonicalNode {
            node_id: node_id.clone(),
            node_name: node_name.clone(),
            latitude,
            longitude,
            node_kind: node_kind.clone(),
            current_parent_node_id,
            current_parent_node_name,
            current_attachment_id,
            current_attachment_name,
            can_move: false,
            allowed_parents: Vec::new(),
            rate_input: TopologyCanonicalRateInput {
                intrinsic_download_mbps: download,
                intrinsic_upload_mbps: upload,
                legacy_imported_download_mbps: download,
                legacy_imported_upload_mbps: upload,
                legacy_imported_download_mbps_min: download_min,
                legacy_imported_upload_mbps_min: upload_min,
                integration_default: network_node_rate_is_integration_default(node),
                source: TopologyCanonicalRateInputSource::ImportedNetworkJson,
            },
        });

        // 74t166 Bug B: a node WITH CHILDREN is a logical parent regardless
        // of Site/AP type — the operator's kind label is kept verbatim (no
        // re-label); only the parent assignment changes, so an AP's children
        // stay its own and its ceiling covers them.
        let has_children = node
            .get("children")
            .and_then(Value::as_object)
            .is_some_and(|children| !children.is_empty());
        let next_logical_parent = if node_kind.eq_ignore_ascii_case("site") || has_children {
            Some((node_id.clone(), node_name.clone()))
        } else {
            logical_parent.clone()
        };
        let next_attachment_context = Some((node_id.clone(), node_name.clone()));
        if let Some(children) = node.get("children").and_then(Value::as_object) {
            import_legacy_network_children(
                children,
                next_logical_parent,
                next_attachment_context,
                out,
            );
        }
    }
}

/// Returns the path of the topology canonical state runtime file.
///
/// This function is pure: it has no side effects.
pub fn topology_canonical_state_path(config: &Config) -> PathBuf {
    config.topology_state_read_path(TOPOLOGY_CANONICAL_STATE_FILENAME)
}

/// Returns true when a compatibility network value is a non-empty object.
fn compatibility_is_sited(compatibility: &Value) -> bool {
    compatibility
        .as_object()
        .map(|object| !object.is_empty())
        .unwrap_or(false)
}

/// Loads the staged integration import's `(source, compatibility_network_json)`.
///
/// Used by the fresh-box fallback when the canonical file is absent: the cold
/// box has no canonical compat to extract from, only the import it was seeded
/// with.
fn load_import_compat(
    config: &Config,
) -> Result<Option<(String, Value)>, TopologyCanonicalStateError> {
    let path = config.topology_state_file_path(TOPOLOGY_IMPORT_FILENAME);
    if !path.exists() {
        return Ok(None);
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) => {
            warn!(
                "topology import {} is unreadable ({err}); the canonical state may compile flat",
                path.display()
            );
            return Ok(None);
        }
    };
    let imported: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(err) => {
            warn!(
                "topology import {} is not valid JSON ({err}); the canonical state may compile flat",
                path.display()
            );
            return Ok(None);
        }
    };
    let source = imported
        .get("source")
        .and_then(Value::as_str)
        .or_else(|| {
            imported
                .get("imported")
                .and_then(|value| value.get("source"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .to_string();
    let compatibility = imported
        .get("imported")
        .and_then(|value| value.get("compatibility_network_json"))
        .cloned()
        .or_else(|| imported.get("compatibility_network_json").cloned());
    if !compatibility.as_ref().is_some_and(compatibility_is_sited) {
        warn!(
            "topology import {} carries no sited compatibility_network_json; the canonical state may compile flat",
            path.display()
        );
        return Ok(None);
    }
    Ok(compatibility.map(|value| (source, value)))
}

/// Rebuilds a native-node canonical from the compatibility network when the
/// loaded canonical has empty `nodes`.
///
/// The rebuilt state is RE-STAMPED as `NativeIntegration` with the integration's
/// `source`/`ingress_identity` so `canonical_state_is_current` holds on the next
/// load — a bare [`TopologyCanonicalStateFile::from_legacy_network_json`] stamps
/// `LegacyNetworkJson` and would be discarded again.
fn rebuild_canonical_from_compat(
    state: &TopologyCanonicalStateFile,
    config: &Config,
) -> Result<Option<TopologyCanonicalStateFile>, TopologyCanonicalStateError> {
    if !state.nodes.is_empty() {
        return Ok(None);
    }
    let mut source = state.source.clone();
    let mut compatibility = state.compatibility_network_json.clone();
    if !compatibility_is_sited(&compatibility) {
        if let Some((import_source, import_compat)) = load_import_compat(config)? {
            if source.trim().is_empty() {
                source = import_source;
            }
            if compatibility_is_sited(&import_compat) {
                compatibility = import_compat;
            }
        }
    }
    if !compatibility_is_sited(&compatibility) {
        return Ok(None);
    }
    let rebuilt = TopologyCanonicalStateFile::from_legacy_network_json(&compatibility);
    if rebuilt.nodes.is_empty() {
        return Ok(None);
    }
    let ingress_identity = state
        .ingress_identity
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| current_topology_ingress_identity(config).ok().flatten());
    Ok(Some(TopologyCanonicalStateFile {
        schema_version: rebuilt.schema_version,
        source,
        generated_unix: rebuilt.generated_unix,
        ingress_identity,
        ingress_kind: TopologyCanonicalIngressKind::NativeIntegration,
        nodes: rebuilt.nodes,
        compatibility_network_json: compatibility,
    }))
}

fn collect_device_refs(map: &Map<String, Value>, refs: &mut Vec<DeviceRef>) {
    for value in map.values() {
        let Some(node) = value.as_object() else {
            continue;
        };
        if let Some(reference) = node.get("device_ref") {
            if let Ok(mut reference) = serde_json::from_value::<DeviceRef>(reference.clone()) {
                let node_id = node
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        let id = reference.node_id.trim();
                        (!id.is_empty()).then(|| id.to_owned())
                    });
                if let Some(node_id) = node_id {
                    reference.node_id = node_id;
                    refs.push(reference);
                }
            }
        }
        if let Some(children) = node.get("children").and_then(Value::as_object) {
            collect_device_refs(children, refs);
        }
    }
}

impl TopologyCanonicalStateFile {
    /// Loads the canonical topology state if it exists.
    ///
    /// Side effects: reads `topology_canonical_state.json` from `config.lqos_directory`.
    pub fn load(config: &Config) -> Result<Self, TopologyCanonicalStateError> {
        let path = topology_canonical_state_path(config);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        let mut state: Self = serde_json::from_str(&raw)?;
        state.normalize_legacy_compatibility_network_json_ids();
        // 74t166 §2 migration: carry operator minimums into states persisted
        // before the min fields existed (cold path, load-time only).
        state.rederive_min_blind_nodes_from_compatibility();
        Ok(state)
    }

    /// Loads canonical topology state, keeping it only when its ingress kind and
    /// identity match the current materialized import (the integration and
    /// manual producers both persist a `NativeIntegration` canonical).
    ///
    /// Phase D: READ-ONLY — the stale-state quarantine moved to
    /// [`repair_stale_topology_state`], an explicit repair entry.
    ///
    /// Side effects: reads `topology_canonical_state.json`.
    pub fn load_with_legacy_fallback(config: &Config) -> Result<Self, TopologyCanonicalStateError> {
        let state = Self::load(config)?;
        if canonical_state_is_current(&state, config) {
            return Ok(state);
        }
        // Fresh-box / native-empty fallback (docs/classifier_snapshot_selftest_card.md
        // §flat-world): a canonical whose native `nodes` are empty (or an absent
        // file) but whose compatibility network is sited must still yield a usable
        // canonical — the integration import wrote the compat tree without native
        // nodes, so the runtime load would otherwise compile a flat world.
        if let Some(rebuilt) = rebuild_canonical_from_compat(&state, config)? {
            return Ok(rebuilt);
        }
        Ok(Self::default())
    }

    /// Saves the canonical topology state atomically.
    ///
    /// Side effects: writes `topology_canonical_state.json` into `config.lqos_directory`.
    pub fn save(&self, config: &Config) -> Result<(), TopologyCanonicalStateError> {
        // T5 ruling 6: validate at the persistence boundary — a model
        // violation is a LOUD reject, never a silent pass-through.
        validate_topology_nodes(&self.nodes)
            .map_err(TopologyCanonicalStateError::Validation)?;
        atomic_write_json(
            &config.topology_state_file_path(TOPOLOGY_CANONICAL_STATE_FILENAME),
            self,
        )
    }

    /// Finds canonical metadata for `node_id`.
    ///
    /// This function is pure: it has no side effects.
    pub fn find_node(&self, node_id: &str) -> Option<&TopologyCanonicalNode> {
        self.nodes.iter().find(|node| node.node_id == node_id)
    }

    /// Enumerates typed `device_ref` metadata carried in the compatibility
    /// network tree. This is read-only: the canonical state is not mutated and
    /// malformed/absent refs are skipped.
    pub fn device_refs(&self) -> Vec<DeviceRef> {
        let mut refs = Vec::new();
        if let Some(root) = self.compatibility_network_json.as_object() {
            collect_device_refs(root, &mut refs);
        }
        refs
    }

    /// Returns a stable fingerprint of the topology ingress this canonical state represents.
    ///
    /// This function is pure: it has no side effects.
    pub fn topology_ingress_fingerprint(&self) -> Option<String> {
        topology_ingress_fingerprint_from_tokens(self.nodes.iter().map(|node| {
            let node_id = node.node_id.trim();
            if node_id.is_empty() {
                legacy_id_for_name(&node.node_name)
            } else {
                node_id.to_string()
            }
        }))
    }

    /// Returns true if this canonical state still matches the current topology ingress identity.
    ///
    /// Side effects: reads topology ingress inputs from `config.lqos_directory`.
    pub fn matches_current_ingress(
        &self,
        config: &Config,
    ) -> Result<bool, TopologyCanonicalStateError> {
        if let Some(saved_identity) = self
            .ingress_identity
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let Some(current_identity) = current_topology_ingress_identity(config)? else {
                return Ok(true);
            };
            return Ok(saved_identity == current_identity);
        }

        let Some(current_fingerprint) = current_topology_ingress_identity(config)? else {
            return Ok(true);
        };
        let Some(saved_fingerprint) = self.topology_ingress_fingerprint() else {
            return Ok(false);
        };
        Ok(saved_fingerprint == current_fingerprint)
    }

    /// Converts canonical topology state into the UI-facing topology editor projection.
    ///
    /// This function is pure: it has no side effects.
    pub fn to_editor_state(&self) -> TopologyEditorStateFile {
        TopologyEditorStateFile {
            schema_version: self.schema_version,
            source: self.source.clone(),
            generated_unix: self.generated_unix,
            ingress_identity: self.ingress_identity.clone(),
            nodes: self
                .nodes
                .iter()
                .map(|node| TopologyEditorNode {
                    node_id: node.node_id.clone(),
                    node_name: node.node_name.clone(),
                    latitude: node.latitude,
                    longitude: node.longitude,
                    current_parent_node_id: node.current_parent_node_id.clone(),
                    current_parent_node_name: node.current_parent_node_name.clone(),
                    current_attachment_id: node.current_attachment_id.clone(),
                    current_attachment_name: node.current_attachment_name.clone(),
                    can_move: node.can_move,
                    allowed_parents: node.allowed_parents.clone(),
                    preferred_attachment_id: None,
                    preferred_attachment_name: None,
                    effective_attachment_id: None,
                    effective_attachment_name: None,
                })
                .collect(),
        }
    }

    /// Returns the compatibility canonical `network.json` tree.
    ///
    /// This function is pure: it has no side effects.
    pub fn compatibility_network_json(&self) -> &Value {
        &self.compatibility_network_json
    }

    /// Builds an Insight-only logical topology tree from canonical parent relationships.
    ///
    /// This function is pure: it has no side effects.
    pub fn insight_topology_network_json(&self) -> Value {
        if self.nodes.is_empty() {
            return self.compatibility_network_json.clone();
        }

        let mut by_id = HashMap::new();
        let mut by_name = HashMap::new();
        if let Some(network_map) = self.compatibility_network_json.as_object() {
            build_network_node_index(network_map, &mut by_id, &mut by_name);
        }

        let mut base_names_by_id = HashMap::<String, String>::new();
        for node in &self.nodes {
            let export_name = by_id
                .get(&node.node_id)
                .or_else(|| by_name.get(&node.node_name))
                .map(|snapshot| snapshot.export_name.clone())
                .unwrap_or_else(|| node.node_name.clone());
            base_names_by_id.insert(node.node_id.clone(), export_name);
        }
        let export_names_by_id = globally_unique_export_names(&self.nodes, &base_names_by_id);

        let mut entries = HashMap::<String, InsightLogicalNodeEntry>::new();
        for node in &self.nodes {
            // the reviewer `#12` R3: the SECOND `"" -> "Site"` home
            // (`normalized_insight_node_kind`). A DEVICE canonical node with an
            // EMPTY kind is an attachment-only link (no network.json source); it
            // must not be fabricated as a `Site` in the compat/Insight network.
            if node.node_id.starts_with("uisp:device:") && node.node_kind.trim().is_empty() {
                continue;
            }
            let (download_mbps, upload_mbps) = canonical_node_rates(node);
            let download_mbps_min = node
                .rate_input
                .legacy_imported_download_mbps_min
                .unwrap_or(1);
            let upload_mbps_min = node
                .rate_input
                .legacy_imported_upload_mbps_min
                .unwrap_or(1);
            let export_name = export_names_by_id
                .get(&node.node_id)
                .cloned()
                .unwrap_or_else(|| node.node_name.clone());
            entries.insert(
                node.node_id.clone(),
                InsightLogicalNodeEntry {
                    node_id: node.node_id.clone(),
                    export_name,
                    node_kind: node.node_kind.clone(),
                    download_mbps,
                    upload_mbps,
                    download_mbps_min,
                    upload_mbps_min,
                    latitude: node.latitude,
                    longitude: node.longitude,
                },
            );
        }

        let mut children_by_parent = HashMap::<String, Vec<String>>::new();
        let mut seen_children = HashSet::<String>::new();
        for node in &self.nodes {
            let Some(parent_id) = node.current_parent_node_id.as_ref() else {
                continue;
            };
            // L4/R3 regression (jackrabbit panic `topology_canonical_state.rs:711`):
            // a node SKIPPED from `entries` above (an empty-kind DEVICE, the
            // attachment-only link) must NOT be added as a child either — the
            // child sort's `entries.get(child).expect(...)` would panic. A child
            // must itself be an entry.
            if !entries.contains_key(&node.node_id)
                || !entries.contains_key(parent_id)
                || parent_id == &node.node_id
            {
                continue;
            }
            children_by_parent
                .entry(parent_id.clone())
                .or_default()
                .push(node.node_id.clone());
            seen_children.insert(node.node_id.clone());
        }

        let mut root_ids = entries
            .keys()
            .filter(|entry_id| !seen_children.contains(*entry_id))
            .cloned()
            .collect::<Vec<_>>();
        root_ids.sort_unstable_by(|left_id, right_id| {
            let left = entries
                .get(left_id)
                .expect("root entry should exist when sorting Insight logical tree");
            let right = entries
                .get(right_id)
                .expect("root entry should exist when sorting Insight logical tree");
            left.export_name
                .cmp(&right.export_name)
                .then_with(|| left.node_id.cmp(&right.node_id))
        });

        let mut out = Map::new();
        let mut used_names = HashSet::new();
        let mut visiting = HashSet::new();
        for root_id in root_ids {
            let root = entries
                .get(&root_id)
                .expect("root entry should exist when building Insight logical tree");
            let export_name = unique_export_name(&root.export_name, &root.node_id, &mut used_names);
            let (value, _, _) = build_insight_logical_entry_json(
                &root_id,
                &entries,
                &children_by_parent,
                &mut visiting,
            );
            out.insert(export_name, value);
        }

        Value::Object(out)
    }

    /// Builds canonical state from integration-emitted editor state plus compatibility `network.json`.
    ///
    /// This function is pure: it has no side effects.
    pub fn from_editor_and_network(
        editor_state: &TopologyEditorStateFile,
        compatibility_network_json: &Value,
        ingress_kind: TopologyCanonicalIngressKind,
    ) -> Self {
        let mut by_id = HashMap::new();
        let mut by_name = HashMap::new();
        if let Some(network_map) = compatibility_network_json.as_object() {
            build_network_node_index(network_map, &mut by_id, &mut by_name);
        }

        let mut nodes = editor_state
            .nodes
            .iter()
            .map(|node| {
                let snapshot = network_node_snapshot_for_editor_node(node, &by_id, &by_name);
                TopologyCanonicalNode {
                    node_id: node.node_id.clone(),
                    node_name: node.node_name.clone(),
                    latitude: node
                        .latitude
                        .or_else(|| snapshot.and_then(|snapshot| snapshot.latitude)),
                    longitude: node
                        .longitude
                        .or_else(|| snapshot.and_then(|snapshot| snapshot.longitude)),
                    node_kind: snapshot
                        .map(|snapshot| snapshot.node_type.clone())
                        .unwrap_or_default(),
                    current_parent_node_id: node.current_parent_node_id.clone(),
                    current_parent_node_name: node.current_parent_node_name.clone(),
                    current_attachment_id: node.current_attachment_id.clone(),
                    current_attachment_name: node.current_attachment_name.clone(),
                    can_move: node.can_move,
                    allowed_parents: node.allowed_parents.clone(),
                    rate_input: canonical_rate_input_from_network_snapshot(node, snapshot),
                }
            })
            .collect::<Vec<_>>();
        nodes.sort_unstable_by(|left, right| left.node_id.cmp(&right.node_id));

        Self {
            schema_version: editor_state.schema_version,
            source: editor_state.source.clone(),
            generated_unix: editor_state.generated_unix,
            ingress_identity: editor_state.ingress_identity.clone(),
            ingress_kind,
            nodes,
            compatibility_network_json: compatibility_network_json.clone(),
        }
    }

    /// Builds canonical state by importing a legacy `network.json` file.
    ///
    /// This function is pure: it has no side effects.
    pub fn from_legacy_network_json(network_json: &Value) -> Self {
        let mut nodes = Vec::new();
        if let Some(map) = network_json.as_object() {
            import_legacy_network_children(map, None, None, &mut nodes);
        }
        normalize_legacy_canonical_node_ids(&mut nodes);
        nodes.sort_unstable_by(|left, right| left.node_id.cmp(&right.node_id));
        let mut compatibility_network_json = network_json.clone();
        normalize_legacy_network_json_node_ids(&mut compatibility_network_json, &nodes);
        Self {
            schema_version: default_topology_canonical_schema_version(),
            source: "legacy/network.json".to_string(),
            generated_unix: None,
            ingress_identity: topology_ingress_fingerprint_for_network_json(network_json),
            ingress_kind: TopologyCanonicalIngressKind::LegacyNetworkJson,
            nodes,
            compatibility_network_json,
        }
    }

    /// 74t166 §2 migration: a canonical state persisted BEFORE the node-minimum
    /// fields existed carries none of them (`serde` default 1 applies on
    /// deserialize — safe, commit stays max(1, circuit sum), but NOT truthful:
    /// the operator minimums survive only in `compatibility_network_json`).
    /// When the state is min-blind AND the compatibility json carries at least
    /// one operator minimum, re-run the legacy import over it once and keep the
    /// re-derived node records. Idempotent: a min-carrying state early-returns,
    /// so the same persisted digest re-derives the same records. A min-blind
    /// compatibility json (non-legacy producers) stays on the serde default —
    /// those nodes never had operator minimums.
    fn rederive_min_blind_nodes_from_compatibility(&mut self) {
        fn json_tree_has_operator_min(node: &serde_json::Value) -> bool {
            let Some(obj) = node.as_object() else {
                return false;
            };
            if obj.contains_key("downloadBandwidthMbpsMin")
                || obj.contains_key("uploadBandwidthMbpsMin")
            {
                return true;
            }
            obj.get("children")
                .and_then(serde_json::Value::as_object)
                .map(|children| children.values().any(json_tree_has_operator_min))
                .unwrap_or(false)
        }
        let min_blind = !self.nodes.is_empty()
            && self.nodes.iter().all(|node| {
                node.rate_input
                    .legacy_imported_download_mbps_min
                    .is_none()
                    && node.rate_input.legacy_imported_upload_mbps_min.is_none()
            });
        if !min_blind {
            return;
        }
        if !self
            .compatibility_network_json
            .as_object()
            .map(|root| root.values().any(json_tree_has_operator_min))
            .unwrap_or(false)
        {
            return; // absent or itself min-blind: stay on the serde default
        }
        let rederived = Self::from_legacy_network_json(&self.compatibility_network_json);
        if rederived.nodes.iter().any(|node| {
            node.rate_input
                .legacy_imported_download_mbps_min
                .is_some()
                || node.rate_input.legacy_imported_upload_mbps_min.is_some()
        }) {
            self.nodes = rederived.nodes;
        }
    }

    fn normalize_legacy_compatibility_network_json_ids(&mut self) {
        if self.ingress_kind == TopologyCanonicalIngressKind::LegacyNetworkJson
            || self.source == "legacy/network.json"
        {
            self.ingress_kind = TopologyCanonicalIngressKind::LegacyNetworkJson;
            normalize_legacy_canonical_node_ids(&mut self.nodes);
            self.nodes
                .sort_unstable_by(|left, right| left.node_id.cmp(&right.node_id));
            normalize_legacy_network_json_node_ids(
                &mut self.compatibility_network_json,
                &self.nodes,
            );
        }
    }
}

impl From<TopologyCanonicalStateError> for TopologyEditorStateError {
    fn from(value: TopologyCanonicalStateError) -> Self {
        match value {
            TopologyCanonicalStateError::Io(err) => TopologyEditorStateError::Io(err),
            TopologyCanonicalStateError::Json(err) => TopologyEditorStateError::Json(err),
            TopologyCanonicalStateError::Validation(errors) => {
                TopologyEditorStateError::Custom(format!(
                    "topology canonical state failed validation: {errors:?}"
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        TOPOLOGY_CANONICAL_STATE_FILENAME, TopologyCanonicalIngressKind,
        TopologyCanonicalRateInputSource, TopologyCanonicalStateFile,
        canonical_state_is_current, current_topology_ingress_identity, legacy_id_for_name,
        repair_stale_topology_state, topology_ingress_identity_from_tokens,
    };
    use crate::{
        Config, TOPOLOGY_EDITOR_STATE_FILENAME, TOPOLOGY_EFFECTIVE_NETWORK_FILENAME,
        TOPOLOGY_IMPORT_FILENAME, TOPOLOGY_PARENT_CANDIDATES_FILENAME, TopologyAllowedParent,
        TopologyAttachmentHealthStatus, TopologyAttachmentOption, TopologyAttachmentRateSource,
        TopologyAttachmentRole, TopologyCanonicalNode, TopologyEditorNode, TopologyEditorStateFile,
        TopologyParentCandidatesFile,
    };
    use serde_json::{Value, json};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be monotonic enough for tests")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}-{unique}"));
        fs::create_dir_all(&path).expect("temp directory should be creatable");
        path
    }

    fn sample_attachment_option(
        attachment_id: &str,
        attachment_name: &str,
        download_bandwidth_mbps: u64,
        upload_bandwidth_mbps: u64,
    ) -> TopologyAttachmentOption {
        TopologyAttachmentOption {
            attachment_id: attachment_id.to_string(),
            attachment_name: attachment_name.to_string(),
            attachment_kind: "device".to_string(),
            attachment_role: TopologyAttachmentRole::PtpBackhaul,
            pair_id: None,
            peer_attachment_id: None,
            peer_attachment_name: None,
            capacity_mbps: Some(download_bandwidth_mbps.min(upload_bandwidth_mbps)),
            download_bandwidth_mbps: Some(download_bandwidth_mbps),
            upload_bandwidth_mbps: Some(upload_bandwidth_mbps),
            transport_cap_mbps: None,
            transport_cap_reason: None,
            rate_source: TopologyAttachmentRateSource::Static,
            can_override_rate: false,
            rate_override_disabled_reason: None,
            has_rate_override: false,
            local_probe_ip: None,
            remote_probe_ip: None,
            probe_enabled: false,
            probeable: false,
            health_status: TopologyAttachmentHealthStatus::Healthy,
            health_reason: None,
            suppressed_until_unix: None,
            effective_selected: false,
        }
    }

    #[test]
    fn from_editor_and_network_prefers_attachment_rate_inputs() {
        let editor_state = TopologyEditorStateFile {
            schema_version: 1,
            source: "uisp/full2".to_string(),
            generated_unix: Some(123),
            ingress_identity: None,
            nodes: vec![TopologyEditorNode {
                node_id: "child-site".to_string(),
                node_name: "Child Site".to_string(),
                latitude: None,
                longitude: None,
                current_parent_node_id: Some("parent-site".to_string()),
                current_parent_node_name: Some("Parent Site".to_string()),
                current_attachment_id: Some("child-attachment".to_string()),
                current_attachment_name: Some("Child Attachment".to_string()),
                can_move: true,
                allowed_parents: vec![TopologyAllowedParent {
                    parent_node_id: "parent-site".to_string(),
                    parent_node_name: "Parent Site".to_string(),
                    attachment_options: vec![sample_attachment_option(
                        "child-attachment",
                        "Child Attachment",
                        350,
                        275,
                    )],
                    all_attachments_suppressed: false,
                    has_probe_unavailable_attachments: false,
                }],
                preferred_attachment_id: None,
                preferred_attachment_name: None,
                effective_attachment_id: None,
                effective_attachment_name: None,
            }],
        };

        let compatibility_network = json!({
            "Child Site": {
                "children": {},
                "downloadBandwidthMbps": 900,
                "id": "child-site",
                "name": "Child Site",
                "parent_site": "Parent Site",
                "type": "Site",
                "uploadBandwidthMbps": 800
            }
        });

        let canonical = TopologyCanonicalStateFile::from_editor_and_network(
            &editor_state,
            &compatibility_network,
            TopologyCanonicalIngressKind::NativeIntegration,
        );
        let node = canonical
            .find_node("child-site")
            .expect("expected canonical node");
        assert_eq!(node.rate_input.intrinsic_download_mbps, Some(350));
        assert_eq!(node.rate_input.intrinsic_upload_mbps, Some(275));
        assert_eq!(node.rate_input.legacy_imported_download_mbps, Some(900));
        assert_eq!(node.rate_input.legacy_imported_upload_mbps, Some(800));
        assert_eq!(
            node.rate_input.source,
            TopologyCanonicalRateInputSource::AttachmentMax
        );
    }

    #[test]
    fn from_editor_and_network_preserves_site_coordinates_for_runtime_export() {
        let editor_state = TopologyEditorStateFile {
            schema_version: 1,
            source: "uisp/full2".to_string(),
            generated_unix: Some(123),
            ingress_identity: None,
            nodes: vec![TopologyEditorNode {
                node_id: "site-a".to_string(),
                node_name: "Site A".to_string(),
                latitude: None,
                longitude: None,
                current_parent_node_id: None,
                current_parent_node_name: None,
                current_attachment_id: None,
                current_attachment_name: None,
                can_move: false,
                allowed_parents: Vec::new(),
                preferred_attachment_id: None,
                preferred_attachment_name: None,
                effective_attachment_id: None,
                effective_attachment_name: None,
            }],
        };

        let compatibility_network = json!({
            "Site A": {
                "children": {},
                "downloadBandwidthMbps": 900,
                "id": "site-a",
                "latitude": 31.86102867126465,
                "longitude": -106.5494613647461,
                "name": "Site A",
                "type": "Site",
                "uploadBandwidthMbps": 800
            }
        });

        let canonical = TopologyCanonicalStateFile::from_editor_and_network(
            &editor_state,
            &compatibility_network,
            TopologyCanonicalIngressKind::NativeIntegration,
        );
        let node = canonical
            .find_node("site-a")
            .expect("expected canonical node");
        assert_eq!(node.latitude, Some(31.861_029_f32));
        assert_eq!(node.longitude, Some(-106.549_46_f32));

        let logical = canonical.insight_topology_network_json();
        let site = logical
            .get("Site A")
            .and_then(Value::as_object)
            .expect("expected logical Site A export");
        assert_eq!(
            site.get("latitude").and_then(Value::as_f64),
            Some(31.86102867126465_f64)
        );
        assert_eq!(
            site.get("longitude").and_then(Value::as_f64),
            Some(-106.5494613647461_f64)
        );
    }

    #[test]
    fn native_integration_export_suffixes_duplicate_node_names() {
        let canonical = TopologyCanonicalStateFile {
            schema_version: 1,
            source: "uisp/ap_site".to_string(),
            generated_unix: Some(123),
            ingress_identity: None,
            ingress_kind: TopologyCanonicalIngressKind::NativeIntegration,
            nodes: vec![
                TopologyCanonicalNode {
                    node_id: "uisp:site:site-a".to_string(),
                    node_name: "Site A".to_string(),
                    node_kind: "Site".to_string(),
                    rate_input: super::TopologyCanonicalRateInput {
                        intrinsic_download_mbps: Some(1000),
                        intrinsic_upload_mbps: Some(1000),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                TopologyCanonicalNode {
                    node_id: "uisp:site:site-b".to_string(),
                    node_name: "Site B".to_string(),
                    node_kind: "Site".to_string(),
                    rate_input: super::TopologyCanonicalRateInput {
                        intrinsic_download_mbps: Some(1000),
                        intrinsic_upload_mbps: Some(1000),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                TopologyCanonicalNode {
                    node_id: "uisp:device:7c57e383-d0c4-47ac-af78-7b626a20d0a3".to_string(),
                    node_name: "Nanoswitch".to_string(),
                    node_kind: "AP".to_string(),
                    current_parent_node_id: Some("uisp:site:site-a".to_string()),
                    current_parent_node_name: Some("Site A".to_string()),
                    rate_input: super::TopologyCanonicalRateInput {
                        intrinsic_download_mbps: Some(95),
                        intrinsic_upload_mbps: Some(33),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                TopologyCanonicalNode {
                    node_id: "uisp:device:01557d07-8a17-4263-98fb-80606c7dc613".to_string(),
                    node_name: "Nanoswitch".to_string(),
                    node_kind: "AP".to_string(),
                    current_parent_node_id: Some("uisp:site:site-b".to_string()),
                    current_parent_node_name: Some("Site B".to_string()),
                    rate_input: super::TopologyCanonicalRateInput {
                        intrinsic_download_mbps: Some(47),
                        intrinsic_upload_mbps: Some(28),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ],
            compatibility_network_json: json!({}),
        };

        let logical = canonical.insight_topology_network_json();
        let site_a_children = logical["Site A"]["children"]
            .as_object()
            .expect("Site A should have child map");
        let site_b_children = logical["Site B"]["children"]
            .as_object()
            .expect("Site B should have child map");

        assert!(site_a_children.get("Nanoswitch").is_none());
        assert!(site_b_children.get("Nanoswitch").is_none());
        assert!(site_a_children.get("Nanoswitch [7c57e383]").is_some());
        assert!(site_b_children.get("Nanoswitch [01557d07]").is_some());
        assert_eq!(
            site_a_children["Nanoswitch [7c57e383]"]["name"].as_str(),
            Some("Nanoswitch [7c57e383]")
        );
        assert_eq!(
            site_b_children["Nanoswitch [01557d07]"]["name"].as_str(),
            Some("Nanoswitch [01557d07]")
        );
    }

    #[test]
    fn legacy_network_json_import_is_read_only_with_imported_rate_inputs() {
        let canonical = TopologyCanonicalStateFile::from_legacy_network_json(&json!({
            "Parent Site": {
                "children": {
                    "Child Site": {
                        "children": {},
                        "downloadBandwidthMbps": 466,
                        "id": "child-site",
                        "name": "Child Site",
                        "parent_site": "Parent Site",
                        "type": "Site",
                        "uploadBandwidthMbps": 179
                    }
                },
                "downloadBandwidthMbps": 1000,
                "id": "parent-site",
                "name": "Parent Site",
                "type": "Site",
                "uploadBandwidthMbps": 1000
            }
        }));

        assert_eq!(
            canonical.ingress_kind,
            TopologyCanonicalIngressKind::LegacyNetworkJson
        );
        let child = canonical
            .find_node("child-site")
            .expect("expected child site");
        assert!(!child.can_move);
        assert!(child.allowed_parents.is_empty());
        assert_eq!(child.current_parent_node_id.as_deref(), Some("parent-site"));
        assert_eq!(
            child.rate_input.source,
            TopologyCanonicalRateInputSource::ImportedNetworkJson
        );
        assert_eq!(child.rate_input.intrinsic_download_mbps, Some(466));
        assert_eq!(child.rate_input.intrinsic_upload_mbps, Some(179));
        assert_eq!(child.rate_input.legacy_imported_download_mbps, Some(466));
        assert_eq!(child.rate_input.legacy_imported_upload_mbps, Some(179));
    }

    #[test]
    fn legacy_network_json_import_hashes_missing_node_ids_from_name() {
        let canonical = TopologyCanonicalStateFile::from_legacy_network_json(&json!({
            "Parent Site": {
                "children": {
                    "Child Site": {
                        "children": {},
                        "downloadBandwidthMbps": 466,
                        "name": "Child Site",
                        "parent_site": "Parent Site",
                        "type": "Site",
                        "uploadBandwidthMbps": 179
                    }
                },
                "downloadBandwidthMbps": 1000,
                "name": "Parent Site",
                "type": "Site",
                "uploadBandwidthMbps": 1000
            }
        }));

        let parent = canonical
            .nodes
            .iter()
            .find(|node| node.node_name == "Parent Site")
            .expect("expected parent site");
        let child = canonical
            .nodes
            .iter()
            .find(|node| node.node_name == "Child Site")
            .expect("expected child site");

        assert_eq!(parent.node_id, legacy_id_for_name("Parent Site"));
        assert_eq!(child.node_id, legacy_id_for_name("Child Site"));
        assert_eq!(
            child.current_parent_node_id.as_deref(),
            Some(parent.node_id.as_str())
        );
    }

    #[test]
    fn legacy_network_json_import_adds_missing_ids_to_compatibility_tree() {
        let canonical = TopologyCanonicalStateFile::from_legacy_network_json(&json!({
            "Globe": {
                "children": {},
                "downloadBandwidthMbps": 500,
                "type": "site",
                "uploadBandwidthMbps": 500
            },
            "PLDT": {
                "children": {
                    "Existing AP": {
                        "children": {},
                        "id": "operator-ap-id",
                        "type": "ap"
                    },
                    "Nested AP": {
                        "children": {
                            "Leaf Site": {
                                "children": {},
                                "id": null,
                                "type": "site"
                            }
                        },
                        "type": "ap"
                    },
                    "Bad ID AP": {
                        "children": {},
                        "id": 0,
                        "type": "ap"
                    },
                    "Blank ID AP": {
                        "children": {},
                        "id": "",
                        "type": "ap"
                    }
                },
                "downloadBandwidthMbps": 500,
                "type": "site",
                "uploadBandwidthMbps": 500
            }
        }));

        assert_eq!(
            canonical.compatibility_network_json["Globe"]["id"].as_str(),
            Some(legacy_id_for_name("Globe").as_str())
        );
        assert_eq!(
            canonical.compatibility_network_json["PLDT"]["id"].as_str(),
            Some(legacy_id_for_name("PLDT").as_str())
        );
        assert_eq!(
            canonical.compatibility_network_json["PLDT"]["children"]["Existing AP"]["id"].as_str(),
            Some("operator-ap-id")
        );
        assert_eq!(
            canonical.compatibility_network_json["PLDT"]["children"]["Nested AP"]["id"].as_str(),
            Some(legacy_id_for_name("Nested AP").as_str())
        );
        assert_eq!(
            canonical.compatibility_network_json["PLDT"]["children"]["Nested AP"]["children"]
                ["Leaf Site"]["id"]
                .as_str(),
            Some(legacy_id_for_name("Leaf Site").as_str())
        );
        assert_eq!(
            canonical.compatibility_network_json["PLDT"]["children"]["Bad ID AP"]["id"].as_str(),
            Some(legacy_id_for_name("Bad ID AP").as_str())
        );
        assert_eq!(
            canonical.compatibility_network_json["PLDT"]["children"]["Blank ID AP"]["id"].as_str(),
            Some(legacy_id_for_name("Blank ID AP").as_str())
        );
    }

    #[test]
    fn load_normalizes_old_legacy_canonical_state_missing_compatibility_ids() {
        let lqos_directory = unique_temp_dir("lqos-config-canonical-id-heal");
        let topology_state_dir = lqos_directory.join("state/topology");
        fs::create_dir_all(&topology_state_dir).expect("topology state dir should exist");
        fs::write(
            topology_state_dir.join(TOPOLOGY_CANONICAL_STATE_FILENAME),
            serde_json::to_string_pretty(&json!({
                "schema_version": 1,
                "source": "legacy/network.json",
                "nodes": [
                    {
                        "node_id": "operator-globe-id",
                        "node_name": "Globe",
                        "node_kind": "site"
                    },
                    {
                        "node_id": "operator-nested-ap-id",
                        "node_name": "Nested AP",
                        "node_kind": "ap",
                        "current_parent_node_name": "Globe"
                    },
                    {
                        "node_id": "operator-pldt-id",
                        "node_name": "PLDT",
                        "node_kind": "site"
                    },
                    {
                        "node_id": "operator-pldt-nested-ap-id",
                        "node_name": "Nested AP",
                        "node_kind": "ap",
                        "current_parent_node_name": "PLDT"
                    },
                    {
                        "node_id": "operator-alpha-id",
                        "node_name": "Alpha",
                        "node_kind": "site"
                    },
                    {
                        "node_id": "operator-beta-id",
                        "node_name": "Beta",
                        "node_kind": "site"
                    },
                    {
                        "node_id": "operator-alpha-relay-id",
                        "node_name": "Relay",
                        "node_kind": "ap",
                        "current_parent_node_id": "operator-alpha-id",
                        "current_parent_node_name": "Alpha",
                        "current_attachment_id": "operator-alpha-id"
                    },
                    {
                        "node_id": "operator-beta-relay-id",
                        "node_name": "Relay",
                        "node_kind": "ap",
                        "current_parent_node_id": "operator-beta-id",
                        "current_parent_node_name": "Beta",
                        "current_attachment_id": "operator-beta-id"
                    },
                    {
                        "node_id": "operator-alpha-shared-ap-id",
                        "node_name": "Shared AP",
                        "node_kind": "ap",
                        "current_parent_node_id": "operator-alpha-id",
                        "current_parent_node_name": "Alpha",
                        "current_attachment_id": "operator-alpha-relay-id",
                        "current_attachment_name": "Relay"
                    },
                    {
                        "node_id": "operator-beta-shared-ap-id",
                        "node_name": "Shared AP",
                        "node_kind": "ap",
                        "current_parent_node_id": "operator-beta-id",
                        "current_parent_node_name": "Beta",
                        "current_attachment_id": "operator-beta-relay-id",
                        "current_attachment_name": "Relay"
                    },
                    {
                        "node_id": "",
                        "node_name": "Blank Canonical",
                        "node_kind": "site"
                    }
                ],
                "compatibility_network_json": {
                    "Globe": {
                        "children": {
                            "Nested AP": {
                                "children": {},
                                "id": false,
                                "type": "ap"
                            }
                        },
                        "downloadBandwidthMbps": 500,
                        "type": "site",
                        "uploadBandwidthMbps": 500
                    },
                    "PLDT": {
                        "children": {
                            "Nested AP": {
                                "children": {},
                                "type": "ap"
                            }
                        },
                        "downloadBandwidthMbps": 500,
                        "type": "site",
                        "uploadBandwidthMbps": 500
                    },
                    "Alpha": {
                        "children": {
                            "Relay": {
                                "children": {
                                    "Shared AP": {
                                        "children": {},
                                        "type": "ap"
                                    }
                                },
                                "type": "ap"
                            }
                        },
                        "downloadBandwidthMbps": 500,
                        "type": "site",
                        "uploadBandwidthMbps": 500
                    },
                    "Beta": {
                        "children": {
                            "Relay": {
                                "children": {
                                    "Shared AP": {
                                        "children": {},
                                        "type": "ap"
                                    }
                                },
                                "type": "ap"
                            }
                        },
                        "downloadBandwidthMbps": 500,
                        "type": "site",
                        "uploadBandwidthMbps": 500
                    },
                    "Blank Canonical": {
                        "children": {},
                        "id": "",
                        "downloadBandwidthMbps": 500,
                        "type": "site",
                        "uploadBandwidthMbps": 500
                    }
                }
            }))
            .expect("canonical state should serialize"),
        )
        .expect("canonical state should write");

        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };

        let loaded =
            TopologyCanonicalStateFile::load(&config).expect("canonical state should load");
        assert_eq!(
            loaded.ingress_kind,
            TopologyCanonicalIngressKind::LegacyNetworkJson
        );
        assert_eq!(
            loaded.compatibility_network_json["Globe"]["id"].as_str(),
            Some("operator-globe-id")
        );
        assert_eq!(
            loaded.compatibility_network_json["Globe"]["children"]["Nested AP"]["id"].as_str(),
            Some("operator-nested-ap-id")
        );
        assert_eq!(
            loaded.compatibility_network_json["PLDT"]["id"].as_str(),
            Some("operator-pldt-id")
        );
        assert_eq!(
            loaded.compatibility_network_json["PLDT"]["children"]["Nested AP"]["id"].as_str(),
            Some("operator-pldt-nested-ap-id")
        );
        assert_eq!(
            loaded.compatibility_network_json["Alpha"]["children"]["Relay"]["id"].as_str(),
            Some("operator-alpha-relay-id")
        );
        assert_eq!(
            loaded.compatibility_network_json["Beta"]["children"]["Relay"]["id"].as_str(),
            Some("operator-beta-relay-id")
        );
        assert_eq!(
            loaded.compatibility_network_json["Alpha"]["children"]["Relay"]["children"]
                ["Shared AP"]["id"]
                .as_str(),
            Some("operator-alpha-shared-ap-id")
        );
        assert_eq!(
            loaded.compatibility_network_json["Beta"]["children"]["Relay"]["children"]["Shared AP"]
                ["id"]
                .as_str(),
            Some("operator-beta-shared-ap-id")
        );
        let blank_canonical_id = legacy_id_for_name("Blank Canonical");
        assert!(
            loaded
                .nodes
                .iter()
                .any(|node| node.node_name == "Blank Canonical"
                    && node.node_id == blank_canonical_id)
        );
        assert_eq!(
            loaded.compatibility_network_json["Blank Canonical"]["id"].as_str(),
            Some(blank_canonical_id.as_str())
        );
    }

    #[test]
    fn legacy_id_healing_uses_hash_when_name_only_lookup_is_ambiguous() {
        let lqos_directory = unique_temp_dir("lqos-config-canonical-id-ambiguous");
        let topology_state_dir = lqos_directory.join("state/topology");
        fs::create_dir_all(&topology_state_dir).expect("topology state dir should exist");
        fs::write(
            topology_state_dir.join(TOPOLOGY_CANONICAL_STATE_FILENAME),
            serde_json::to_string_pretty(&json!({
                "schema_version": 1,
                "source": "legacy/network.json",
                "nodes": [
                    {
                        "node_id": "operator-shared-ap-a",
                        "node_name": "Shared AP",
                        "node_kind": "ap",
                        "current_parent_node_id": "parent-a",
                        "current_parent_node_name": "Parent A"
                    },
                    {
                        "node_id": "operator-shared-ap-b",
                        "node_name": "Shared AP",
                        "node_kind": "ap",
                        "current_parent_node_id": "parent-b",
                        "current_parent_node_name": "Parent B"
                    }
                ],
                "compatibility_network_json": {
                    "Shared AP": {
                        "children": {},
                        "type": "ap"
                    }
                }
            }))
            .expect("canonical state should serialize"),
        )
        .expect("canonical state should write");

        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };
        let loaded =
            TopologyCanonicalStateFile::load(&config).expect("canonical state should load");

        assert_eq!(
            loaded.compatibility_network_json["Shared AP"]["id"].as_str(),
            Some(legacy_id_for_name("Shared AP").as_str())
        );
    }

    #[test]
    fn stale_canonical_state_is_quarantined_when_network_ingress_changes() {
        let lqos_directory = unique_temp_dir("lqos-config-canonical-quarantine");
        fs::write(
            lqos_directory.join("network.json"),
            serde_json::to_string_pretty(&json!({
                "Current AP": {
                    "children": {},
                    "id": "uisp:device:current-ap",
                    "type": "AP",
                    "downloadBandwidthMbps": 100,
                    "uploadBandwidthMbps": 100
                }
            }))
            .expect("network json should serialize"),
        )
        .expect("network json should write");
        let topology_state_dir = lqos_directory.join("state/topology");
        fs::create_dir_all(&topology_state_dir).expect("topology state dir should exist");
        fs::write(
            topology_state_dir.join(TOPOLOGY_CANONICAL_STATE_FILENAME),
            serde_json::to_string_pretty(&TopologyCanonicalStateFile::from_legacy_network_json(
                &json!({
                    "Old AP": {
                        "children": {},
                        "id": "uisp:device:old-ap",
                        "type": "AP",
                        "downloadBandwidthMbps": 50,
                        "uploadBandwidthMbps": 50
                    }
                }),
            ))
            .expect("canonical state should serialize"),
        )
        .expect("canonical state should write");
        fs::write(
            topology_state_dir.join(TOPOLOGY_EDITOR_STATE_FILENAME),
            "{\"schema_version\":1,\"source\":\"legacy:test\",\"nodes\":[{\"node_id\":\"uisp:device:old-ap\",\"node_name\":\"Old AP\"}]}",
        )
        .expect("editor state should write");
        fs::write(
            topology_state_dir.join(TOPOLOGY_EFFECTIVE_NETWORK_FILENAME),
            "{\"Old AP\":{\"children\":{}}}",
        )
        .expect("effective network should write");

        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };

        let loaded = TopologyCanonicalStateFile::load_with_legacy_fallback(&config)
            .expect("load with fallback should succeed");

        // Phase D: the loader is READ-ONLY — a stale canonical yields the
        // default and is NOT quarantined.
        assert!(loaded.nodes.is_empty());
        assert!(loaded.find_node("uisp:device:current-ap").is_none());
        assert!(
            topology_state_dir
                .join(TOPOLOGY_CANONICAL_STATE_FILENAME)
                .exists(),
            "the read-only loader must not quarantine"
        );

        // The explicit repair entry quarantines it.
        repair_stale_topology_state(&config)
            .expect("repair should quarantine the stale canonical");
        assert!(
            !topology_state_dir
                .join(TOPOLOGY_CANONICAL_STATE_FILENAME)
                .exists()
        );

        let quarantine_directory = config.quarantine_state_directory_path();
        let quarantined = fs::read_dir(&quarantine_directory)
            .expect("directory should read")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert!(
            quarantined
                .iter()
                .any(|name| name.starts_with("topology_canonical_state.json.stale-"))
        );
    }

    #[test]
    fn current_native_canonical_matching_the_import_identity_is_preserved() {
        let lqos_directory = unique_temp_dir("lqos-config-canonical-ingress-identity");
        let ingress_identity = topology_ingress_identity_from_tokens([
            "import:uisp/full2".to_string(),
            "mode:ap_site".to_string(),
            "node:uisp:device:current-ap".to_string(),
        ])
        .expect("identity should hash");
        fs::write(
            lqos_directory.join("network.json"),
            serde_json::to_string_pretty(&json!({
                "Current AP": {
                    "children": {
                        "Orphans": {
                            "children": {},
                            "id": "libreqos:generated:uisp:site:orphans",
                            "type": "Site",
                            "downloadBandwidthMbps": 100,
                            "uploadBandwidthMbps": 100
                        }
                    },
                    "id": "uisp:device:current-ap",
                    "type": "AP",
                    "downloadBandwidthMbps": 100,
                    "uploadBandwidthMbps": 100
                }
            }))
            .expect("network json should serialize"),
        )
        .expect("network json should write");
        let topology_state_dir = lqos_directory.join("state/topology");
        fs::create_dir_all(&topology_state_dir).expect("topology state dir should exist");
        fs::write(
            topology_state_dir.join(TOPOLOGY_PARENT_CANDIDATES_FILENAME),
            serde_json::to_string_pretty(&TopologyParentCandidatesFile {
                source: "uisp/full2".to_string(),
                ingress_identity: Some(ingress_identity.clone()),
                nodes: Vec::new(),
            })
            .expect("parent candidates should serialize"),
        )
        .expect("parent candidates should write");

        let canonical = TopologyCanonicalStateFile {
            schema_version: 1,
            source: "uisp/ap_site".to_string(),
            generated_unix: Some(1),
            ingress_identity: Some(ingress_identity.clone()),
            ingress_kind: TopologyCanonicalIngressKind::NativeIntegration,
            nodes: vec![TopologyCanonicalNode {
                node_id: "uisp:device:current-ap".to_string(),
                node_name: "Current AP".to_string(),
                latitude: None,
                longitude: None,
                node_kind: "AP".to_string(),
                current_parent_node_id: None,
                current_parent_node_name: None,
                current_attachment_id: None,
                current_attachment_name: None,
                can_move: false,
                allowed_parents: Vec::new(),
                rate_input: super::TopologyCanonicalRateInput {
                    intrinsic_download_mbps: Some(100),
                    intrinsic_upload_mbps: Some(100),
                    legacy_imported_download_mbps: None,
                    legacy_imported_upload_mbps: None,
                legacy_imported_download_mbps_min: None,
                legacy_imported_upload_mbps_min: None,
                integration_default: false,
                    source: TopologyCanonicalRateInputSource::AttachmentMax,
                },
            }],
            compatibility_network_json: json!({}),
        };
        fs::write(
            topology_state_dir.join(TOPOLOGY_CANONICAL_STATE_FILENAME),
            serde_json::to_string_pretty(&canonical).expect("canonical should serialize"),
        )
        .expect("canonical should write");
        fs::write(
            topology_state_dir.join(TOPOLOGY_EDITOR_STATE_FILENAME),
            serde_json::to_string_pretty(&TopologyEditorStateFile {
                schema_version: 1,
                source: "uisp/ap_site".to_string(),
                generated_unix: Some(1),
                ingress_identity: Some(ingress_identity),
                nodes: vec![TopologyEditorNode {
                    node_id: "uisp:device:current-ap".to_string(),
                    node_name: "Current AP".to_string(),
                    latitude: None,
                    longitude: None,
                    current_parent_node_id: None,
                    current_parent_node_name: None,
                    current_attachment_id: None,
                    current_attachment_name: None,
                    can_move: false,
                    allowed_parents: Vec::new(),
                    preferred_attachment_id: None,
                    preferred_attachment_name: None,
                    effective_attachment_id: None,
                    effective_attachment_name: None,
                }],
            })
            .expect("editor should serialize"),
        )
        .expect("editor should write");

        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };

        let loaded = TopologyCanonicalStateFile::load_with_legacy_fallback(&config)
            .expect("load with fallback should succeed");

        assert!(loaded.find_node("uisp:device:current-ap").is_some());
        assert_eq!(
            loaded.ingress_kind,
            TopologyCanonicalIngressKind::NativeIntegration
        );
        assert!(
            topology_state_dir
                .join(TOPOLOGY_CANONICAL_STATE_FILENAME)
                .exists()
        );
    }

    #[test]
    fn manual_mode_preserves_existing_canonical_when_network_json_is_missing() {
        let lqos_directory = unique_temp_dir("lqos-config-missing-manual-network-json");
        let topology_state_dir = lqos_directory.join("state/topology");
        fs::create_dir_all(&topology_state_dir).expect("topology state dir should exist");
        let canonical = TopologyCanonicalStateFile {
            schema_version: 1,
            source: "legacy/manual".to_string(),
            generated_unix: Some(1),
            ingress_identity: Some("previous-manual-identity".to_string()),
            ingress_kind: TopologyCanonicalIngressKind::NativeIntegration,
            nodes: vec![TopologyCanonicalNode {
                node_id: "tower-1".to_string(),
                node_name: "Tower 1".to_string(),
                latitude: None,
                longitude: None,
                node_kind: "Site".to_string(),
                current_parent_node_id: None,
                current_parent_node_name: None,
                current_attachment_id: None,
                current_attachment_name: None,
                can_move: false,
                allowed_parents: Vec::new(),
                rate_input: super::TopologyCanonicalRateInput {
                    intrinsic_download_mbps: Some(100),
                    intrinsic_upload_mbps: Some(100),
                    legacy_imported_download_mbps: Some(100),
                    legacy_imported_upload_mbps: Some(100),
                legacy_imported_download_mbps_min: None,
                legacy_imported_upload_mbps_min: None,
                integration_default: false,
                    source: TopologyCanonicalRateInputSource::ImportedNetworkJson,
                },
            }],
            compatibility_network_json: json!({
                "Tower 1": {
                    "id": "tower-1",
                    "children": {},
                    "type": "Site"
                }
            }),
        };
        fs::write(
            topology_state_dir.join(TOPOLOGY_CANONICAL_STATE_FILENAME),
            serde_json::to_string_pretty(&canonical).expect("canonical should serialize"),
        )
        .expect("canonical should write");
        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };

        let loaded = TopologyCanonicalStateFile::load_with_legacy_fallback(&config)
            .expect("load with missing network.json should preserve state");

        assert_eq!(
            loaded.ingress_kind,
            TopologyCanonicalIngressKind::NativeIntegration
        );
        assert!(loaded.find_node("tower-1").is_some());
        assert!(
            topology_state_dir
                .join(TOPOLOGY_CANONICAL_STATE_FILENAME)
                .exists()
        );
        assert!(!config.quarantine_state_directory_path().exists());
    }

    #[test]
    fn current_topology_ingress_identity_prefers_topology_import_artifact() {
        let lqos_directory = unique_temp_dir("lqos-config-topology-import-identity");
        let topology_state_dir = lqos_directory.join("state/topology");
        fs::create_dir_all(&topology_state_dir).expect("topology state dir should exist");
        fs::write(
            topology_state_dir.join(TOPOLOGY_IMPORT_FILENAME),
            serde_json::to_string_pretty(&json!({
                "schema_version": 1,
                "source": "uisp/full2",
                "compile_mode": "ap_site",
                "generated_unix": 1,
                "ingress_identity": "import-identity",
                "imported": {
                    "source": "uisp/full2",
                    "generated_unix": 1,
                    "compatibility_network_json": {},
                    "shaped_devices": [],
                    "circuit_anchors": {
                        "schema_version": 1,
                        "source": "uisp/ap_site",
                        "generated_unix": 1,
                        "anchors": []
                    },
                    "ethernet_advisories": []
                }
            }))
            .expect("topology import should serialize"),
        )
        .expect("topology import should write");
        fs::write(
            lqos_directory.join(TOPOLOGY_PARENT_CANDIDATES_FILENAME),
            serde_json::to_string_pretty(&TopologyParentCandidatesFile {
                source: "uisp/ap_site".to_string(),
                ingress_identity: Some("parent-candidates-identity".to_string()),
                nodes: Vec::new(),
            })
            .expect("parent candidates should serialize"),
        )
        .expect("parent candidates should write");
        fs::write(
            lqos_directory.join("network.json"),
            serde_json::to_string_pretty(&json!({
                "Legacy Tower": {
                    "children": {},
                    "id": "legacy-tower",
                    "type": "Site",
                    "downloadBandwidthMbps": 100,
                    "uploadBandwidthMbps": 100
                }
            }))
            .expect("network json should serialize"),
        )
        .expect("network json should write");

        let mut config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };
        config.uisp_integration.enable_uisp = true;

        let identity = current_topology_ingress_identity(&config)
            .expect("ingress identity should load")
            .expect("ingress identity should be present");
        assert_eq!(identity, "import-identity");
    }

    #[test]
    fn current_topology_ingress_identity_does_not_fallback_to_network_json_for_integrations() {
        let lqos_directory = unique_temp_dir("lqos-config-topology-import-no-network-fallback");
        fs::write(
            lqos_directory.join("network.json"),
            serde_json::to_string_pretty(&json!({
                "Legacy Tower": {
                    "children": {},
                    "id": "legacy-tower",
                    "type": "Site",
                    "downloadBandwidthMbps": 100,
                    "uploadBandwidthMbps": 100
                }
            }))
            .expect("network json should serialize"),
        )
        .expect("network json should write");

        let mut config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };
        config.uisp_integration.enable_uisp = true;

        let identity =
            current_topology_ingress_identity(&config).expect("ingress identity should load");
        assert!(identity.is_none());
    }

    #[test]
    fn current_topology_ingress_identity_ignores_manual_network_json() {
        // Phase C S4: the materialized import is the ONE identity source; the
        // legacy network.json fingerprint retired, so a manual network.json
        // alone yields no identity (the producer persists the import first).
        let lqos_directory = unique_temp_dir("lqos-config-manual-network-json-identity");
        fs::write(
            lqos_directory.join("network.json"),
            serde_json::to_string_pretty(&json!({
                "Legacy Tower": {
                    "children": {},
                    "type": "Site",
                    "downloadBandwidthMbps": 100,
                    "uploadBandwidthMbps": 100
                }
            }))
            .expect("network json should serialize"),
        )
        .expect("network json should write");
        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };

        let identity =
            current_topology_ingress_identity(&config).expect("ingress identity should load");
        assert!(identity.is_none());
    }

    #[test]
    fn load_with_legacy_fallback_skips_network_json_for_integration_ingress() {
        let lqos_directory = unique_temp_dir("lqos-config-no-legacy-fallback-integration");
        fs::write(
            lqos_directory.join("network.json"),
            serde_json::to_string_pretty(&json!({
                "Legacy Tower": {
                    "children": {},
                    "id": "legacy-tower",
                    "type": "Site",
                    "downloadBandwidthMbps": 100,
                    "uploadBandwidthMbps": 100
                }
            }))
            .expect("network json should serialize"),
        )
        .expect("network json should write");

        let mut config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };
        config.uisp_integration.enable_uisp = true;

        let loaded = TopologyCanonicalStateFile::load_with_legacy_fallback(&config)
            .expect("load with fallback should succeed");
        assert!(loaded.nodes.is_empty());
    }

    /// Regression (jackrabbit panic `topology_canonical_state.rs:711`): an
    /// empty-kind DEVICE is SKIPPED from `entries` (the R3 attachment-only-link
    /// guard), so it must NOT be added as a `children_by_parent` child either —
    /// the child sort's `entries.get(child).expect(...)` panicked when such a
    /// device's parent WAS a valid entry (the jackrabbit canonical shape; `.12`
    /// did not hit it).
    #[test]
    fn insight_topology_network_json_skips_an_empty_kind_device_child() {
        let canonical = TopologyCanonicalStateFile {
            nodes: vec![
                TopologyCanonicalNode {
                    node_id: "uisp:site:root".to_string(),
                    node_name: "WestRedd".to_string(),
                    node_kind: "Site".to_string(),
                    ..Default::default()
                },
                TopologyCanonicalNode {
                    node_id: "uisp:device:ap".to_string(),
                    node_name: "JR_AP".to_string(),
                    node_kind: "AP".to_string(),
                    current_parent_node_id: Some("uisp:site:root".to_string()),
                    ..Default::default()
                },
                // The attachment-only LINK: a DEVICE with an EMPTY kind whose
                // parent IS a valid entry — the exact panicking shape.
                TopologyCanonicalNode {
                    node_id: "uisp:device:link".to_string(),
                    node_name: "4600C_MRE_To_ROCH".to_string(),
                    node_kind: String::new(),
                    current_parent_node_id: Some("uisp:device:ap".to_string()),
                    ..Default::default()
                },
                // A site parented to the (skipped) link.
                TopologyCanonicalNode {
                    node_id: "uisp:site:child".to_string(),
                    node_name: "MRE".to_string(),
                    node_kind: "Site".to_string(),
                    current_parent_node_id: Some("uisp:device:link".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        // Must NOT panic.
        let json = canonical.insight_topology_network_json();
        let text = json.to_string();
        assert!(
            !text.contains("uisp:device:link"),
            "the empty-kind link is not emitted: {text}"
        );
        assert!(
            text.contains("uisp:device:ap"),
            "a valid device still emits: {text}"
        );
    }

    #[test]
    fn insight_topology_network_json_uses_logical_parent_hierarchy() {
        let editor_state = TopologyEditorStateFile {
            schema_version: 1,
            source: "uisp/full2".to_string(),
            generated_unix: Some(123),
            ingress_identity: None,
            nodes: vec![
                TopologyEditorNode {
                    node_id: "site-router".to_string(),
                    node_name: "WestRedd-SiteRouter".to_string(),
                    latitude: None,
                    longitude: None,
                    current_parent_node_id: Some("root-west".to_string()),
                    current_parent_node_name: Some("WestRedd".to_string()),
                    current_attachment_id: Some("site-router".to_string()),
                    current_attachment_name: Some("WestRedd-SiteRouter".to_string()),
                    can_move: false,
                    allowed_parents: Vec::new(),
                    preferred_attachment_id: None,
                    preferred_attachment_name: None,
                    effective_attachment_id: None,
                    effective_attachment_name: None,
                },
                TopologyEditorNode {
                    node_id: "core-west".to_string(),
                    node_name: "Core-WestRedd".to_string(),
                    latitude: None,
                    longitude: None,
                    current_parent_node_id: Some("site-router".to_string()),
                    current_parent_node_name: Some("WestRedd-SiteRouter".to_string()),
                    current_attachment_id: Some("core-west".to_string()),
                    current_attachment_name: Some("Core-WestRedd".to_string()),
                    can_move: false,
                    allowed_parents: Vec::new(),
                    preferred_attachment_id: None,
                    preferred_attachment_name: None,
                    effective_attachment_id: None,
                    effective_attachment_name: None,
                },
                TopologyEditorNode {
                    node_id: "tuscany".to_string(),
                    node_name: "Tuscany Ridge".to_string(),
                    latitude: None,
                    longitude: None,
                    current_parent_node_id: Some("root-west".to_string()),
                    current_parent_node_name: Some("WestRedd".to_string()),
                    current_attachment_id: Some("aviat-west".to_string()),
                    current_attachment_name: Some("AVIAT_WestRedd".to_string()),
                    can_move: false,
                    allowed_parents: Vec::new(),
                    preferred_attachment_id: None,
                    preferred_attachment_name: None,
                    effective_attachment_id: None,
                    effective_attachment_name: None,
                },
                TopologyEditorNode {
                    node_id: "monte".to_string(),
                    node_name: "Monte Del Sol".to_string(),
                    latitude: None,
                    longitude: None,
                    current_parent_node_id: Some("tuscany".to_string()),
                    current_parent_node_name: Some("Tuscany Ridge".to_string()),
                    current_attachment_id: Some("monte-ap".to_string()),
                    current_attachment_name: Some("AF60LR-MonteDelSOl".to_string()),
                    can_move: false,
                    allowed_parents: Vec::new(),
                    preferred_attachment_id: None,
                    preferred_attachment_name: None,
                    effective_attachment_id: None,
                    effective_attachment_name: None,
                },
            ],
        };

        let compatibility_network = json!({
            "WestRedd-SiteRouter": {
                "children": {
                    "Core-WestRedd": {
                        "children": {},
                        "downloadBandwidthMbps": 5000,
                        "id": "core-west",
                        "name": "Core-WestRedd",
                        "type": "AP",
                        "uploadBandwidthMbps": 5000
                    }
                },
                "downloadBandwidthMbps": 5000,
                "id": "site-router",
                "name": "WestRedd-SiteRouter",
                "type": "AP",
                "uploadBandwidthMbps": 5000
            },
            "AVIAT_WestRedd": {
                "children": {
                    "AVIAT_TuscanyRidge": {
                        "children": {
                            "Tuscany Ridge": {
                                "children": {
                                    "AF60LR-MonteDelSOl": {
                                        "children": {
                                            "Monte Del Sol": {
                                                "children": {},
                                                "downloadBandwidthMbps": 900,
                                                "id": "monte",
                                                "name": "Monte Del Sol",
                                                "type": "Site",
                                                "uploadBandwidthMbps": 900
                                            }
                                        },
                                        "downloadBandwidthMbps": 1200,
                                        "id": "monte-ap",
                                        "name": "AF60LR-MonteDelSOl",
                                        "type": "AP",
                                        "uploadBandwidthMbps": 1200
                                    }
                                },
                                "downloadBandwidthMbps": 1200,
                                "id": "tuscany",
                                "name": "Tuscany Ridge",
                                "type": "Site",
                                "uploadBandwidthMbps": 1200
                            }
                        },
                        "downloadBandwidthMbps": 1200,
                        "id": "aviat-tuscany",
                        "name": "AVIAT_TuscanyRidge",
                        "type": "AP",
                        "uploadBandwidthMbps": 1200
                    }
                },
                "downloadBandwidthMbps": 5000,
                "id": "aviat-west",
                "name": "AVIAT_WestRedd",
                "type": "AP",
                "uploadBandwidthMbps": 5000
            }
        });

        let canonical = TopologyCanonicalStateFile::from_editor_and_network(
            &editor_state,
            &compatibility_network,
            TopologyCanonicalIngressKind::NativeIntegration,
        );

        let insight_tree = canonical.insight_topology_network_json();
        let root_children = insight_tree
            .as_object()
            .expect("expected top-level logical roots");
        assert!(root_children.contains_key("WestRedd-SiteRouter"));
        assert!(root_children.contains_key("Tuscany Ridge"));

        let site_router_children = root_children
            .get("WestRedd-SiteRouter")
            .and_then(Value::as_object)
            .and_then(|node| node.get("children"))
            .and_then(Value::as_object)
            .expect("expected site-router children");
        assert!(site_router_children.contains_key("Core-WestRedd"));

        let tuscany_children = root_children
            .get("Tuscany Ridge")
            .and_then(Value::as_object)
            .and_then(|node| node.get("children"))
            .and_then(Value::as_object)
            .expect("expected Tuscany Ridge children");
        assert!(tuscany_children.contains_key("Monte Del Sol"));
    }

    fn fallback_test_sited_network() -> Value {
        json!({
            "WestRedd-SiteRouter": {
                "type": "site",
                "id": "uisp:site:westredd",
                "children": {
                    "Core-WestRedd": {
                        "type": "AP",
                        "id": "uisp:device:core-westredd",
                        "downloadBandwidthMbps": 100,
                        "uploadBandwidthMbps": 100,
                        "children": {}
                    }
                }
            }
        })
    }

    #[test]
    fn native_empty_canonical_rebuilds_from_sited_compat_and_stays_current() {
        let lqos_directory = unique_temp_dir("lqos-config-canonical-native-empty");
        let topology_state_dir = lqos_directory.join("state/topology");
        fs::create_dir_all(&topology_state_dir).expect("topology state dir should exist");
        let mut canonical =
            TopologyCanonicalStateFile::from_legacy_network_json(&fallback_test_sited_network());
        // The fresh-box defect: the integration wrote the compat tree but left
        // the native nodes empty.
        canonical.nodes.clear();
        canonical.ingress_kind = TopologyCanonicalIngressKind::NativeIntegration;
        canonical.source = "integration:test".to_string();
        canonical.ingress_identity = Some("identity-native-empty".to_string());
        fs::write(
            topology_state_dir.join(TOPOLOGY_CANONICAL_STATE_FILENAME),
            serde_json::to_string_pretty(&canonical).expect("canonical should serialize"),
        )
        .expect("canonical should write");

        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };
        let loaded = TopologyCanonicalStateFile::load_with_legacy_fallback(&config)
            .expect("canonical should load");
        assert!(
            !loaded.nodes.is_empty(),
            "empty-native/sited-compat must rebuild native nodes"
        );
        assert_eq!(
            loaded.ingress_kind,
            TopologyCanonicalIngressKind::NativeIntegration
        );
        assert_eq!(
            loaded.ingress_identity.as_deref(),
            Some("identity-native-empty")
        );
        assert!(
            canonical_state_is_current(&loaded, &config),
            "the rebuilt canonical must stay current on reload"
        );
        let _ = std::fs::remove_dir_all(&lqos_directory);
    }

    #[test]
    fn absent_canonical_rebuilds_from_import_compat() {
        let lqos_directory = unique_temp_dir("lqos-config-canonical-absent");
        let topology_state_dir = lqos_directory.join("state/topology");
        fs::create_dir_all(&topology_state_dir).expect("topology state dir should exist");
        // No canonical file — the cold box only has the staged import.
        let import = json!({
            "schema_version": 1,
            "source": "integration:import",
            "ingress_identity": "identity-absent",
            "imported": {
                "compatibility_network_json": fallback_test_sited_network()
            }
        });
        fs::write(
            topology_state_dir.join(TOPOLOGY_IMPORT_FILENAME),
            serde_json::to_string_pretty(&import).expect("import should serialize"),
        )
        .expect("import should write");

        let config = Config {
            lqos_directory: lqos_directory.to_string_lossy().to_string(),
            state_directory: None,
            ..Config::default()
        };
        let loaded = TopologyCanonicalStateFile::load_with_legacy_fallback(&config)
            .expect("canonical should load");
        assert!(
            !loaded.nodes.is_empty(),
            "file-absent must rebuild native nodes from the import compat"
        );
        assert_eq!(
            loaded.ingress_kind,
            TopologyCanonicalIngressKind::NativeIntegration
        );
        assert_eq!(loaded.ingress_identity.as_deref(), Some("identity-absent"));
        let _ = std::fs::remove_dir_all(&lqos_directory);
    }
}

#[cfg(test)]
mod t4_display_name_map_tests {
    use super::*;

    fn t4_node(id: &str, name: &str) -> TopologyCanonicalNode {
        TopologyCanonicalNode {
            node_id: id.to_string(),
            node_name: name.to_string(),
            ..Default::default()
        }
    }

    fn t4_site(id: &str, name: &str) -> TopologyCanonicalNode {
        TopologyCanonicalNode {
            node_id: id.to_string(),
            node_name: name.to_string(),
            node_kind: "Site".to_string(),
            ..Default::default()
        }
    }

    fn t4_ap(id: &str, name: &str) -> TopologyCanonicalNode {
        TopologyCanonicalNode {
            node_id: id.to_string(),
            node_name: name.to_string(),
            node_kind: "ap".to_string(),
            ..Default::default()
        }
    }

    /// T4 pin 1: dedupe is deterministic — SORTED input order drives
    /// name assignment, so any node permutation yields the identical
    /// map and ambiguous set (HashMap iteration must never pick the
    /// duplicate-suffix winner).
    #[test]
    fn display_names_deterministic_under_shuffled_input() {
        let ids = ["id-a", "id-b", "id-c", "id-d"];
        let nodes = vec![
            t4_node(ids[0], "tower-1"),
            t4_node(ids[1], "tower-1"),
            t4_node(ids[2], "s10-a"),
            t4_node(ids[3], "tower-1"),
        ];

        let (ordered_names, ordered_ambiguous) = deduped_display_names(&nodes);
        let (reversed_names, reversed_ambiguous) = {
            let mut shuffled = nodes.clone();
            shuffled.reverse();
            deduped_display_names(&shuffled)
        };
        let (rotated_names, rotated_ambiguous) = {
            let mut shuffled = nodes.clone();
            shuffled.rotate_left(2);
            shuffled.swap(0, 3);
            deduped_display_names(&shuffled)
        };

        assert_eq!(ordered_names, reversed_names);
        assert_eq!(ordered_names, rotated_names);
        assert_eq!(ordered_ambiguous, reversed_ambiguous);
        assert_eq!(ordered_ambiguous, rotated_ambiguous);
        assert!(ordered_ambiguous.contains("tower-1"));
        assert!(!ordered_ambiguous.contains("s10-a"));
    }

    /// T4 amendment 5: dedupe is stable per-INPUT — the same input
    /// file always yields the same names — and a same-name sibling
    /// FLIPS existing nodes plain↔suffixed (membership change, not
    /// generation change). The suffix shape is `{name} [hash8]`.
    #[test]
    fn dedupe_stable_per_input_and_sibling_flip() {
        let lone = vec![t4_node("id-b", "tower-1")];
        let (first_names, _) = deduped_display_names(&lone);
        let (again_names, _) = deduped_display_names(&lone);
        assert_eq!(first_names.get("id-b").expect("map entry present"), "tower-1");
        assert_eq!(first_names, again_names, "same input ⇒ same names");

        // A same-name sibling arrives: BOTH non-Site claimants end up
        // SUFFIXED (duplicate_count > 1 with no unique Site owner ⇒
        // duplicate_export_name for each) — the existing id-b node
        // FLIPS plain→suffixed purely from the membership change
        // (amendment 5), and the raw base becomes ambiguous (pin 2's
        // loud-miss safety).
        let with_sibling = vec![t4_node("id-b", "tower-1"), t4_node("id-a", "tower-1")];
        let (flipped_names, flipped_ambiguous) = deduped_display_names(&with_sibling);
        assert_eq!(flipped_names.get("id-a").expect("map entry present"), "tower-1 [id-a]");
        // short_node_suffix takes the first 8 chars of the last
        // ':'-segment: "id-b" stays "id-b" — the exact `{name} [hash8]`
        // shape.
        assert_eq!(flipped_names.get("id-b").expect("map entry present"), "tower-1 [id-b]");
        assert!(flipped_ambiguous.contains("tower-1"));

        // A SITE keeps the plain name when the only OTHER claimant is
        // a non-Site kind (the unique site owner wins the plain
        // slot). Note an empty/unknown kind normalizes to Site — the
        // AP must be a real "ap" here.
        let site_vs_ap = vec![t4_site("site-1", "pop-1"), t4_ap("ap-1", "pop-1")];
        let (mixed_names, _) = deduped_display_names(&site_vs_ap);
        assert_eq!(mixed_names.get("site-1").expect("map entry present"), "pop-1");
        assert_eq!(mixed_names.get("ap-1").expect("map entry present"), "pop-1 [ap-1]");

        // Per-input stability on the flipped world too.
        let (flipped_again_names, _) = deduped_display_names(&with_sibling);
        assert_eq!(flipped_names, flipped_again_names);
    }


}


#[cfg(test)]
mod t5_validate_tests {
    use super::*;

    fn t4_temp_dir() -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock should be monotonic enough for tests")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("t5-validate-{unique}"));
        std::fs::create_dir_all(&path).expect("temp directory should be creatable");
        path
    }

    fn node(id: &str, parent: Option<&str>) -> TopologyCanonicalNode {
        TopologyCanonicalNode {
            node_id: id.to_string(),
            node_name: id.to_string(),
            current_parent_node_id: parent.map(str::to_string),
            ..Default::default()
        }
    }

    /// T5 ruling 6 gate: each model violation is a LOUD reject.
    #[test]
    fn validate_rejects_each_violation_class() {
        // Duplicate id.
        let dup = vec![node("a", None), node("a", None)];
        assert!(validate_topology_nodes(&dup).is_err());
        // Dangling parent.
        let dangling = vec![node("a", Some("missing"))];
        assert!(validate_topology_nodes(&dangling).is_err());
        // Cycle.
        let cyclic = vec![node("a", Some("b")), node("b", Some("a"))];
        assert!(validate_topology_nodes(&cyclic).is_err());
        // Self-parent.
        let self_parent = vec![node("a", Some("a"))];
        assert!(validate_topology_nodes(&self_parent).is_err());
        // Empty id.
        let empty = vec![node("  ", None)];
        assert!(validate_topology_nodes(&empty).is_err());
        // A clean forest (multiple parentless root-level sites) is
        // LEGAL — the projections add the single synthetic root.
        let forest = vec![node("s1", None), node("s2", None), node("ap", Some("s1"))];
        assert!(validate_topology_nodes(&forest).is_ok());
    }

    /// T5 ruling 6: validate fires at the IMPORT persistence
    /// boundary — a model violation rejects the save LOUDLY.
    #[test]
    fn save_rejects_an_invalid_model() {
        let root = t4_temp_dir();
        let config = Config {
            lqos_directory: root.display().to_string(),
            state_directory: Some(root.join("state").display().to_string()),
            ..Config::default()
        };
        let state = TopologyCanonicalStateFile {
            nodes: vec![node("a", Some("dangling"))],
            ..Default::default()
        };
        let result = state.save(&config);
        assert!(result.is_err(), "save rejects a dangling parent");
        match result {
            Err(TopologyCanonicalStateError::Validation(errors)) => {
                assert!(errors.iter().any(|e| e.contains("dangling")), "{errors:?}");
            }
            other => panic!("expected the Validation reject, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// 74t166: node-minimum carry-through + nested-AP normalization (the card is
/// `docs/74t166_node_minimums_nested_aps_card.md` @ df1f19b37; the fixture is
/// the driver's verbatim client network.json).
#[cfg(test)]
mod t166_node_minimums_tests {
    use super::*;

    /// The driver's verbatim client network.json (the acceptance fixture),
    /// with explicit ids for deterministic assertions.
    fn t166_network_json() -> Value {
        serde_json::json!({
            "Ship-232200": {
                "id": "ship-232200",
                "name": "Ship-232200",
                "downloadBandwidthMbps": 12,
                "uploadBandwidthMbps": 12,
                "downloadBandwidthMbpsMin": 12,
                "uploadBandwidthMbpsMin": 12,
                "type": "Site",
                "children": {
                    "Ship-232200-Crew": {
                        "id": "ship-232200-crew",
                        "name": "Ship-232200-Crew",
                        "downloadBandwidthMbps": 10,
                        "uploadBandwidthMbps": 10,
                        "downloadBandwidthMbpsMin": 8,
                        "uploadBandwidthMbpsMin": 8,
                        "type": "AP"
                    },
                    "Ship-232200-Guest": {
                        "id": "ship-232200-guest",
                        "name": "Ship-232200-Guest",
                        "downloadBandwidthMbps": 12,
                        "uploadBandwidthMbps": 12,
                        "downloadBandwidthMbpsMin": 1,
                        "uploadBandwidthMbpsMin": 1,
                        "type": "AP"
                    }
                }
            }
        })
    }

    #[test]
    fn t166_import_carries_operator_minimums_into_the_canonical_records() {
        let canonical = TopologyCanonicalStateFile::from_legacy_network_json(&t166_network_json());
        let crew = canonical
            .nodes
            .iter()
            .find(|node| node.node_id == "ship-232200-crew")
            .expect("Crew imports");
        assert_eq!(
            crew.rate_input.legacy_imported_download_mbps_min,
            Some(8),
            "Bug A: the operator minimum is no longer dropped at import"
        );
        assert_eq!(
            crew.rate_input.legacy_imported_upload_mbps_min,
            Some(8)
        );
        let guest = canonical
            .nodes
            .iter()
            .find(|node| node.node_id == "ship-232200-guest")
            .expect("Guest imports");
        assert_eq!(
            guest.rate_input.legacy_imported_download_mbps_min,
            Some(1)
        );
    }

    #[test]
    fn t166_ap_with_children_keeps_its_children_on_import() {
        // Bug B: an AP WITH CHILDREN is a logical parent — the children keep
        // the AP as their parent (the old Site-only promotion silently
        // re-parented them to the enclosing Site, leaving the AP childless
        // with commit 0 and an unarmed ceiling).
        let canonical = TopologyCanonicalStateFile::from_legacy_network_json(&serde_json::json!({
            "Site": {
                "id": "site",
                "name": "Site",
                "downloadBandwidthMbps": 30,
                "uploadBandwidthMbps": 30,
                "type": "Site",
                "children": {
                    "Crew AP": {
                        "id": "crew-ap",
                        "name": "Crew AP",
                        "downloadBandwidthMbps": 10,
                        "uploadBandwidthMbps": 10,
                        "type": "AP",
                        "children": {
                            "Crew radio": {
                                "id": "crew-radio",
                                "name": "Crew radio",
                                "downloadBandwidthMbps": 5,
                                "uploadBandwidthMbps": 5,
                                "type": "AP"
                            }
                        }
                    }
                }
            }
        }));
        let radio = canonical
            .nodes
            .iter()
            .find(|node| node.node_id == "crew-radio")
            .expect("the nested radio imports");
        assert_eq!(
            radio.current_parent_node_id.as_deref(),
            Some("crew-ap"),
            "no silent re-parenting to the enclosing Site"
        );
    }

    #[test]
    fn t166_insight_rebuild_emits_the_operator_minimums() {
        let canonical = TopologyCanonicalStateFile::from_legacy_network_json(&t166_network_json());
        let rebuilt = canonical.insight_topology_network_json();
        let crew = &rebuilt["Ship-232200"]["children"]["Ship-232200-Crew"];
        assert_eq!(crew["downloadBandwidthMbpsMin"], 8, "Bug A: the writer emits the operator minimum");
        assert_eq!(crew["uploadBandwidthMbpsMin"], 8);
        let site = &rebuilt["Ship-232200"];
        assert_eq!(site["downloadBandwidthMbpsMin"], 12);
    }

    #[test]
    fn t166_old_state_defaults_to_min_blind_then_migration_rederives() {
        // A pre-min persisted state: rate_input WITHOUT the min fields (the
        // serde default leaves them None). The compatibility json still holds
        // the operator minimums (retention verified on the client's VM).
        let old_state = serde_json::json!({
            "schema_version": default_topology_canonical_schema_version(),
            "source": "legacy/network.json",
            "ingress_kind": "legacy_network_json",
            "nodes": [
                {
                    "node_id": "ship-232200",
                    "node_name": "Ship-232200",
                    "node_kind": "Site",
                    "rate_input": {
                        "intrinsic_download_mbps": 12,
                        "intrinsic_upload_mbps": 12,
                        "legacy_imported_download_mbps": 12,
                        "legacy_imported_upload_mbps": 12,
                        "source": "imported_network_json"
                    }
                },
                {
                    "node_id": "ship-232200-crew",
                    "node_name": "Ship-232200-Crew",
                    "node_kind": "AP",
                    "current_parent_node_id": "ship-232200",
                    "current_parent_node_name": "Ship-232200",
                    "rate_input": {
                        "intrinsic_download_mbps": 10,
                        "intrinsic_upload_mbps": 10,
                        "legacy_imported_download_mbps": 10,
                        "legacy_imported_upload_mbps": 10,
                        "source": "imported_network_json"
                    }
                }
            ],
            "compatibility_network_json": t166_network_json()
        });
        let mut state: TopologyCanonicalStateFile = serde_json::from_value(old_state)
            .expect("a pre-min state deserializes (serde defaults)");
        assert!(
            state
                .nodes
                .iter()
                .all(|node| node.rate_input.legacy_imported_download_mbps_min.is_none()),
            "the pre-min state is min-blind on deserialize"
        );
        state.rederive_min_blind_nodes_from_compatibility();
        let crew = state
            .nodes
            .iter()
            .find(|node| node.node_id == "ship-232200-crew")
            .expect("Crew survives the re-derivation");
        assert_eq!(
            crew.rate_input.legacy_imported_download_mbps_min,
            Some(8),
            "the migration re-derives the operator minimums from the compatibility json"
        );
        // Idempotence (card §2: same canonical digest in => same digest out):
        let before = serde_json::to_string(&state.nodes).expect("serialize");
        state.rederive_min_blind_nodes_from_compatibility();
        let after = serde_json::to_string(&state.nodes).expect("serialize");
        assert_eq!(before, after, "the migration must be re-run safe");
    }

    #[test]
    fn t166_min_blind_state_without_compatibility_mins_stays_on_the_default() {
        let old_state = serde_json::json!({
            "schema_version": default_topology_canonical_schema_version(),
            "source": "legacy/network.json",
            "ingress_kind": "legacy_network_json",
            "nodes": [
                {
                    "node_id": "ship-232200",
                    "node_name": "Ship-232200",
                    "node_kind": "Site",
                    "rate_input": {
                        "intrinsic_download_mbps": 12,
                        "intrinsic_upload_mbps": 12,
                        "legacy_imported_download_mbps": 12,
                        "legacy_imported_upload_mbps": 12,
                        "source": "imported_network_json"
                    }
                }
            ],
            "compatibility_network_json": {
                "Ship-232200": {
                    "downloadBandwidthMbps": 12,
                    "uploadBandwidthMbps": 12,
                    "type": "Site"
                }
            }
        });
        let mut state: TopologyCanonicalStateFile = serde_json::from_value(old_state)
            .expect("a pre-min state deserializes");
        state.rederive_min_blind_nodes_from_compatibility();
        assert!(
            state.nodes[0]
                .rate_input
                .legacy_imported_download_mbps_min
                .is_none(),
            "a min-blind compatibility json stays on the serde default (those nodes never had operator mins)"
        );
    }

    #[test]
    fn t166_insight_entry_serde_defaults_the_minimums_to_one() {
        // An entry serialized BEFORE the min fields existed round-trips with
        // the driver-specified 1-Mbps floor.
        let legacy_entry_json = serde_json::json!({
            "node_id": "ship-232200-crew",
            "export_name": "Ship-232200-Crew",
            "node_kind": "AP",
            "download_mbps": 10,
            "upload_mbps": 10,
            "latitude": null,
            "longitude": null
        });
        let entry: InsightLogicalNodeEntry = serde_json::from_value(legacy_entry_json)
            .expect("a pre-min entry deserializes");
        assert_eq!(entry.download_mbps_min, 1, "the driver-specified floor");
        assert_eq!(entry.upload_mbps_min, 1);
    }
}

#[cfg(test)]
mod device_ref_tests {
    use super::TopologyCanonicalStateFile;
    use crate::DeviceRef;
    use serde_json::{Value, json};
    use std::net::IpAddr;

    fn payload(device_ref: Option<Value>) -> Value {
        let mut ap = json!({
            "id": "ap-1",
            "type": "AP",
            "downloadBandwidthMbps": 100,
            "uploadBandwidthMbps": 100
        });
        if let Some(reference) = device_ref {
            ap["device_ref"] = reference;
        }
        json!({
            "Site": {
                "id": "site-1",
                "type": "Site",
                "downloadBandwidthMbps": 1000,
                "uploadBandwidthMbps": 1000,
                "children": {"AP": ap}
            }
        })
    }

    fn refs_for(device_ref: Option<Value>) -> Vec<DeviceRef> {
        TopologyCanonicalStateFile::from_legacy_network_json(&payload(device_ref)).device_refs()
    }

    #[test]
    fn payload_with_ip_and_model_is_typed() {
        let refs = refs_for(Some(json!({
            "node_id": "ap-1",
            "mgmt_ip": "10.0.0.1",
            "vendor_hint": "Cambium",
            "model": "ePMP 3000",
            "family_hint": "blackBox"
        })));
        assert_eq!(
            refs,
            vec![DeviceRef {
                node_id: "ap-1".to_owned(),
                mgmt_ip: Some(IpAddr::from([10, 0, 0, 1])),
                vendor_hint: Some("Cambium".to_owned()),
                model: Some("ePMP 3000".to_owned()),
                family_hint: Some("blackBox".to_owned()),
            }]
        );
    }

    #[test]
    fn null_ip_is_none() {
        let refs = refs_for(Some(json!({
            "node_id": "ap-1",
            "mgmt_ip": null,
            "model": "ePMP 3000"
        })));
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].mgmt_ip, None);
        assert_eq!(refs[0].model.as_deref(), Some("ePMP 3000"));
    }

    #[test]
    fn malformed_ip_string_is_none() {
        let refs = refs_for(Some(json!({
            "node_id": "ap-1",
            "mgmt_ip": "not-an-ip",
            "model": "ePMP 3000"
        })));
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].mgmt_ip, None);
        assert_eq!(refs[0].model.as_deref(), Some("ePMP 3000"));
    }

    #[test]
    fn absent_key_is_none() {
        assert!(refs_for(None).is_empty());
    }

    #[test]
    fn accessor_does_not_change_canonical_output() {
        let with_ref = TopologyCanonicalStateFile::from_legacy_network_json(&payload(Some(json!({
            "node_id": "ap-1",
            "mgmt_ip": "10.0.0.1",
            "model": "ePMP 3000"
        }))));
        let baseline = TopologyCanonicalStateFile::from_legacy_network_json(&payload(None));
        assert_eq!(with_ref.nodes, baseline.nodes);

        let before = with_ref.compatibility_network_json.clone();
        assert_eq!(with_ref.device_refs().len(), 1);
        assert_eq!(with_ref.compatibility_network_json, before);

        let mut stripped = with_ref.compatibility_network_json.clone();
        strip_device_ref(&mut stripped);
        assert_eq!(stripped, baseline.compatibility_network_json);
    }

    fn strip_device_ref(value: &mut Value) {
        if let Some(object) = value.as_object_mut() {
            object.remove("device_ref");
            for child in object.values_mut() {
                strip_device_ref(child);
            }
        }
    }
}

/// lqos-74t.209: the integration-default rate marker survives both canonical
/// import paths, and never changes the rate or its `source`.
#[cfg(test)]
mod integration_default_rate_tests {
    use super::*;
    use crate::{TopologyEditorNode, TopologyEditorStateFile};
    use serde_json::json;

    fn tree(marked: bool) -> Value {
        let mut ap = json!({
            "id": "ap0", "name": "AP 0", "type": "AP",
            "downloadBandwidthMbps": 10000, "uploadBandwidthMbps": 10000,
            "children": {}
        });
        if marked {
            ap["rateSource"] = json!(RATE_SOURCE_INTEGRATION_DEFAULT);
        }
        json!({ "AP 0": ap })
    }

    #[test]
    fn the_legacy_import_carries_the_marker() {
        for marked in [true, false] {
            let canonical = TopologyCanonicalStateFile::from_legacy_network_json(&tree(marked));
            let node = canonical.nodes.iter().find(|n| n.node_id == "ap0").expect("ap0");
            assert_eq!(node.rate_input.integration_default, marked);
            assert_eq!(node.rate_input.intrinsic_download_mbps, Some(10000));
            assert_eq!(
                node.rate_input.source,
                TopologyCanonicalRateInputSource::ImportedNetworkJson
            );
        }
    }

    #[test]
    fn the_editor_and_network_import_carries_the_marker() {
        for marked in [true, false] {
            let editor = TopologyEditorStateFile {
                schema_version: 1,
                source: "python/integration_common".to_string(),
                generated_unix: None,
                ingress_identity: None,
                nodes: vec![TopologyEditorNode {
                    node_id: "ap0".to_string(),
                    node_name: "AP 0".to_string(),
                    ..TopologyEditorNode::default()
                }],
            };
            let canonical = TopologyCanonicalStateFile::from_editor_and_network(
                &editor,
                &tree(marked),
                TopologyCanonicalIngressKind::NativeIntegration,
            );
            let node = canonical.nodes.iter().find(|n| n.node_id == "ap0").expect("ap0");
            assert_eq!(node.rate_input.integration_default, marked);
            assert_eq!(node.rate_input.intrinsic_download_mbps, Some(10000));
            assert_eq!(
                node.rate_input.source,
                TopologyCanonicalRateInputSource::CompatibilityExport,
                "provenance never changes the shaping source"
            );
        }
    }

    #[test]
    fn the_flag_is_omitted_from_json_when_false() {
        let text = serde_json::to_string(&TopologyCanonicalRateInput::default()).unwrap();
        assert!(!text.contains("integration_default"));
    }
}
