use crate::bundle::{CompiledTopologyBundle, ImportedTopologyBundle};
use crate::validation::validate_compiled_bundle;
use anyhow::Result;
use lqos_config::{
    CircuitAnchor, CircuitAnchorsFile, ConfigShapedDevices, ShapedDevice,
    TopologyCanonicalIngressKind, TopologyCanonicalNode, TopologyCanonicalStateFile,
    TopologyEditorNode, TopologyEditorStateFile, TopologyParentCandidatesFile,
    topology_ingress_identity_from_tokens,
};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Selects which topology projection to compile from the imported bundle.
pub enum TopologyCompileMode {
    /// Preserve the richest imported topology representation.
    Full2,
    /// Preserve the legacy full topology representation.
    Full,
    /// Project to a site -> AP tree.
    ApSite,
    /// Project to AP-only nodes.
    ApOnly,
    /// Collapse all topology structure.
    Flat,
}

#[derive(Debug, Error)]
/// Errors returned while compiling one topology mode.
pub enum TopologyCompileError {
    /// The imported topology bundle was missing required facts.
    #[error("Unable to compile topology mode: {0}")]
    Compile(String),
}

#[derive(Clone, Debug)]
struct ExportedNode {
    id: String,
    name: String,
    kind: String,
    parent_id: Option<String>,
    download_mbps: Option<u64>,
    upload_mbps: Option<u64>,
}

#[derive(Clone)]
struct CircuitProjection {
    node_id: String,
    node_name: String,
}

fn empty_parent_candidates(source: &str) -> TopologyParentCandidatesFile {
    TopologyParentCandidatesFile {
        source: source.to_string(),
        ingress_identity: None,
        nodes: Vec::new(),
    }
}

fn mode_name(mode: TopologyCompileMode) -> &'static str {
    match mode {
        TopologyCompileMode::Full2 => "full2",
        TopologyCompileMode::Full => "full",
        TopologyCompileMode::ApSite => "ap_site",
        TopologyCompileMode::ApOnly => "ap_only",
        TopologyCompileMode::Flat => "flat",
    }
}

fn compiled_source(import_source: &str, mode: TopologyCompileMode) -> String {
    let prefix = import_source
        .split('/')
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or("compiled");
    let mode_name = match mode {
        TopologyCompileMode::Full2 => "full2",
        TopologyCompileMode::Full => "full",
        TopologyCompileMode::ApSite => "ap_site",
        TopologyCompileMode::ApOnly => "ap_only",
        TopologyCompileMode::Flat => "flat",
    };
    format!("{prefix}/{mode_name}")
}

fn compiled_ingress_identity(
    imported: &ImportedTopologyBundle,
    mode: TopologyCompileMode,
) -> Option<String> {
    let base = imported.ingress_identity()?;
    topology_ingress_identity_from_tokens([
        format!("import:{base}"),
        format!("mode:{}", mode_name(mode)),
    ])
}

fn u64_field(node: &Map<String, Value>, key: &str) -> Option<u64> {
    match node.get(key) {
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|value| value.round() as u64)),
        _ => None,
    }
}

fn collect_exported_nodes(
    map: &Map<String, Value>,
    parent: Option<(&str, &str)>,
    by_id: &mut HashMap<String, ExportedNode>,
    by_name: &mut HashMap<String, String>,
) {
    for (key, value) in map {
        let Some(node) = value.as_object() else {
            continue;
        };
        let Some(node_id) = node
            .get("id")
            .and_then(Value::as_str)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let node_name = node
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(key)
            .to_string();
        let node_kind = node
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        by_name
            .entry(node_name.clone())
            .or_insert_with(|| node_id.to_string());
        by_id.insert(
            node_id.to_string(),
            ExportedNode {
                id: node_id.to_string(),
                name: node_name.clone(),
                kind: node_kind,
                parent_id: parent.map(|entry| entry.0.to_string()),
                download_mbps: u64_field(node, "downloadBandwidthMbps"),
                upload_mbps: u64_field(node, "uploadBandwidthMbps"),
            },
        );
        if let Some(children) = node.get("children").and_then(Value::as_object) {
            collect_exported_nodes(
                children,
                Some((node_id, node_name.as_str())),
                by_id,
                by_name,
            );
        }
    }
}

fn exported_index(
    network_json: &Value,
) -> (HashMap<String, ExportedNode>, HashMap<String, String>) {
    let mut by_id = HashMap::new();
    let mut by_name = HashMap::new();
    if let Some(map) = network_json.as_object() {
        collect_exported_nodes(map, None, &mut by_id, &mut by_name);
    }
    (by_id, by_name)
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

fn native_projection_index(
    imported: &ImportedTopologyBundle,
) -> (HashMap<String, ExportedNode>, HashMap<String, String>) {
    let Some(canonical) = imported.native_canonical.as_ref() else {
        return exported_index(&imported.compatibility_network_json);
    };

    let mut by_id = HashMap::new();
    let mut by_name = HashMap::new();
    for node in &canonical.nodes {
        let (download_mbps, upload_mbps) = canonical_node_rates(node);
        let exported = ExportedNode {
            id: node.node_id.clone(),
            name: node.node_name.clone(),
            kind: node.node_kind.clone(),
            parent_id: node.current_parent_node_id.clone(),
            download_mbps,
            upload_mbps,
        };
        by_name
            .entry(exported.name.clone())
            .or_insert_with(|| exported.id.clone());
        by_id.insert(exported.id.clone(), exported);
    }

    if by_id.is_empty() {
        exported_index(&imported.compatibility_network_json)
    } else {
        (by_id, by_name)
    }
}

fn nearest_kind(
    nodes_by_id: &HashMap<String, ExportedNode>,
    start_id: &str,
    expected_kind: &str,
) -> Option<String> {
    let mut current = Some(start_id);
    let mut seen = HashSet::new();
    while let Some(candidate) = current {
        if !seen.insert(candidate.to_string()) {
            return None;
        }
        let node = nodes_by_id.get(candidate)?;
        if node.kind.eq_ignore_ascii_case(expected_kind) {
            return Some(node.id.clone());
        }
        current = node.parent_id.as_deref();
    }
    None
}

fn nearest_site_parent(
    nodes_by_id: &HashMap<String, ExportedNode>,
    start_id: &str,
) -> Option<String> {
    let mut current = nodes_by_id.get(start_id)?.parent_id.clone();
    let mut seen = HashSet::new();
    while let Some(candidate) = current {
        if !seen.insert(candidate.clone()) {
            return None;
        }
        let node = nodes_by_id.get(&candidate)?;
        if node.kind.eq_ignore_ascii_case("site") {
            return Some(node.id.clone());
        }
        current = node.parent_id.clone();
    }
    None
}

fn resolve_reference(
    parent_node_id: Option<&str>,
    parent_node_name: &str,
    nodes_by_id: &HashMap<String, ExportedNode>,
    ids_by_name: &HashMap<String, String>,
) -> Option<String> {
    if let Some(parent_id) = parent_node_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && nodes_by_id.contains_key(parent_id)
    {
        return Some(parent_id.to_string());
    }
    let trimmed_name = parent_node_name.trim();
    if trimmed_name.is_empty() {
        None
    } else {
        ids_by_name.get(trimmed_name).cloned()
    }
}

fn circuit_anchor_map(anchors: &CircuitAnchorsFile) -> HashMap<String, CircuitAnchor> {
    anchors
        .anchors
        .iter()
        .map(|anchor| (anchor.circuit_id.clone(), anchor.clone()))
        .collect()
}

fn circuit_projection_map<F>(
    imported: &ImportedTopologyBundle,
    transform: F,
) -> HashMap<String, CircuitProjection>
where
    F: Fn(&HashMap<String, ExportedNode>, &str) -> Option<String>,
{
    let (nodes_by_id, ids_by_name) = native_projection_index(imported);
    let anchors = circuit_anchor_map(&imported.circuit_anchors);
    let mut circuits = HashMap::<String, CircuitProjection>::new();
    for device in &imported.shaped_devices.devices {
        let anchor = anchors.get(&device.circuit_id);
        let candidate = anchor
            .and_then(|anchor| {
                resolve_reference(
                    Some(anchor.anchor_node_id.as_str()),
                    anchor.anchor_node_name.as_deref().unwrap_or_default(),
                    &nodes_by_id,
                    &ids_by_name,
                )
            })
            .or_else(|| {
                resolve_reference(
                    device.parent_node_id.as_deref(),
                    &device.parent_node,
                    &nodes_by_id,
                    &ids_by_name,
                )
            });
        let Some(target_id) = candidate.and_then(|node_id| transform(&nodes_by_id, &node_id))
        else {
            continue;
        };
        let Some(target) = nodes_by_id.get(&target_id) else {
            continue;
        };
        circuits
            .entry(device.circuit_id.clone())
            .or_insert_with(|| CircuitProjection {
                node_id: target.id.clone(),
                node_name: target.name.clone(),
            });
    }
    circuits
}

fn set_number(map: &mut Map<String, Value>, key: &str, value: Option<u64>, fallback: u64) {
    map.insert(
        key.to_string(),
        Value::Number(Number::from(value.unwrap_or(fallback))),
    );
}

/// 74t174 M1: unique DISPLAY names over the DISTINCT projection node ids,
/// sorted by (name, node_id) — never HashMap iteration order. The base name
/// when unique; on collision `{base} [AP <short>]`, then `{base} [{node_id}]`;
/// a blank base always yields a NON-EMPTY name (`AP <short>`).
fn unique_export_names<'a>(
    nodes: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> HashMap<String, String> {
    let mut entries: Vec<(&str, &str)> = nodes.into_iter().collect();
    // DISTINCT ids only (the projection may repeat one AP many times).
    entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    entries.dedup_by(|(left, _), (right, _)| left == right);
    // Deterministic order: (name, node_id).
    entries.sort_unstable_by(|(left_id, left_name), (right_id, right_name)| {
        left_name.cmp(right_name).then_with(|| left_id.cmp(right_id))
    });
    let mut counts = HashMap::<&str, usize>::new();
    for (_, name) in &entries {
        *counts.entry(*name).or_insert(0) += 1;
    }
    let mut used = HashSet::new();
    let mut out = HashMap::with_capacity(entries.len());
    for (node_id, base) in entries {
        let short = node_id.rsplit(':').next().unwrap_or(node_id);
        let short = &short[..short.len().min(8)];
        let export = if !base.is_empty() && counts.get(base).copied().unwrap_or(0) <= 1 {
            base.to_string()
        } else if base.is_empty() {
            let candidates = [format!("AP {short}"), format!("AP {node_id}")];
            candidates
                .into_iter()
                .find(|candidate| !used.contains(candidate))
                .unwrap_or_else(|| format!("AP {node_id}"))
        } else {
            let candidates = [
                format!("{base} [AP {short}]"),
                format!("{base} [{node_id}]"),
            ];
            candidates
                .into_iter()
                .find(|candidate| !used.contains(candidate))
                .unwrap_or_else(|| format!("{base} [{node_id}]"))
        };
        used.insert(export.clone());
        out.insert(node_id.to_string(), export);
    }
    out
}

/// 74t174 M1: the AP object with the DISAMBIGUATED display name (the id stays
/// the anchor identity).
fn ap_object_named(node: &ExportedNode, parent_site: Option<&str>, name: &str) -> Value {
    let mut out = ap_object(node, parent_site);
    if let Value::Object(map) = &mut out {
        map.insert("name".to_string(), Value::String(name.to_string()));
    }
    out
}

fn ap_object(node: &ExportedNode, parent_site: Option<&str>) -> Value {
    let mut out = Map::new();
    out.insert("children".to_string(), Value::Object(Map::new()));
    out.insert("id".to_string(), node.id.clone().into());
    out.insert("name".to_string(), node.name.clone().into());
    out.insert("type".to_string(), "AP".into());
    set_number(&mut out, "downloadBandwidthMbps", node.download_mbps, 1);
    set_number(&mut out, "uploadBandwidthMbps", node.upload_mbps, 1);
    if let Some(parent_site) = parent_site.filter(|value| !value.is_empty()) {
        out.insert("parent_site".to_string(), parent_site.to_string().into());
    }
    Value::Object(out)
}

fn site_object(
    node_id: String,
    node_name: String,
    download_mbps: Option<u64>,
    upload_mbps: Option<u64>,
    children: Map<String, Value>,
) -> Value {
    let mut out = Map::new();
    out.insert("children".to_string(), Value::Object(children));
    out.insert("id".to_string(), node_id.into());
    out.insert("name".to_string(), node_name.into());
    out.insert("type".to_string(), "Site".into());
    set_number(&mut out, "downloadBandwidthMbps", download_mbps, 1);
    set_number(&mut out, "uploadBandwidthMbps", upload_mbps, 1);
    Value::Object(out)
}

fn make_shaped_devices(devices: Vec<ShapedDevice>) -> ConfigShapedDevices {
    let mut shaped_devices = ConfigShapedDevices::default();
    shaped_devices.replace_with_new_data(devices);
    shaped_devices
}

struct SanitizedTopologyIndex {
    exported_node_names_by_id: HashMap<String, String>,
    exported_parent_by_node_id: HashMap<String, Option<String>>,
    node_names_by_id: HashMap<String, String>,
}

fn sanitized_topology_index(imported: &ImportedTopologyBundle) -> SanitizedTopologyIndex {
    let (nodes_by_id, _) = exported_index(&imported.compatibility_network_json);
    let mut node_names_by_id = nodes_by_id
        .iter()
        .map(|(node_id, node)| (node_id.clone(), node.name.clone()))
        .collect::<HashMap<_, _>>();
    let exported_node_names_by_id = node_names_by_id.clone();
    let exported_parent_by_node_id = nodes_by_id
        .iter()
        .map(|(node_id, node)| (node_id.clone(), node.parent_id.clone()))
        .collect::<HashMap<_, _>>();

    if let Some(native) = imported.native_canonical.as_ref() {
        for node in &native.nodes {
            node_names_by_id.insert(node.node_id.clone(), node.node_name.clone());
        }
    }

    SanitizedTopologyIndex {
        exported_node_names_by_id,
        exported_parent_by_node_id,
        node_names_by_id,
    }
}

fn sanitize_editor_nodes(
    nodes: Vec<TopologyEditorNode>,
    topology_index: &SanitizedTopologyIndex,
    trusted_native_current_parents: &HashMap<String, String>,
    suppress_exported_device_attachment_parent: bool,
) -> Vec<TopologyEditorNode> {
    nodes
        .into_iter()
        .filter_map(|mut node| {
            if node.node_id.starts_with("libreqos:generated:graph:") {
                return None;
            }
            let exported_name = topology_index
                .exported_node_names_by_id
                .get(&node.node_id)
                .or_else(|| topology_index.node_names_by_id.get(&node.node_id))?;
            node.allowed_parents.retain(|parent| {
                topology_index
                    .node_names_by_id
                    .contains_key(parent.parent_node_id.as_str())
            });
            let legal_current_parent =
                node.current_parent_node_id
                    .as_deref()
                    .and_then(|parent_id| {
                        if (node.allowed_parents.is_empty()
                            && topology_index.node_names_by_id.contains_key(parent_id))
                            || (trusted_native_current_parents
                                .get(&node.node_id)
                                .is_some_and(|trusted_parent_id| trusted_parent_id == parent_id)
                                && topology_index.node_names_by_id.contains_key(parent_id))
                            || node
                                .allowed_parents
                                .iter()
                                .any(|parent| parent.parent_node_id == parent_id)
                        {
                            Some(parent_id.to_string())
                        } else {
                            None
                        }
                    });
            let exported_parent = topology_index
                .exported_parent_by_node_id
                .get(&node.node_id)
                .and_then(|parent| parent.as_deref())
                .and_then(|parent_id| {
                    if suppress_exported_device_attachment_parent
                        && parent_id.starts_with("uisp:device:")
                        && node.current_attachment_id.as_deref() == Some(parent_id)
                    {
                        return None;
                    }
                    if (node.allowed_parents.is_empty()
                        && topology_index.node_names_by_id.contains_key(parent_id))
                        || node
                            .allowed_parents
                            .iter()
                            .any(|parent| parent.parent_node_id == parent_id)
                    {
                        Some(parent_id.to_string())
                    } else {
                        None
                    }
                });
            let selected_parent = legal_current_parent.or(exported_parent);
            node.current_parent_node_name = selected_parent.as_deref().and_then(|parent_id| {
                node.allowed_parents
                    .iter()
                    .find(|parent| parent.parent_node_id == parent_id)
                    .map(|parent| parent.parent_node_name.clone())
                    .or_else(|| topology_index.node_names_by_id.get(parent_id).cloned())
            });
            node.current_parent_node_id = selected_parent;

            if node
                .current_attachment_id
                .as_deref()
                .is_some_and(|attachment_id| {
                    !topology_index.node_names_by_id.contains_key(attachment_id)
                })
            {
                node.current_attachment_id = None;
                node.current_attachment_name = None;
            }

            node.node_name = exported_name.clone();
            Some(node)
        })
        .collect()
}

fn sanitized_editor_state(
    source: &str,
    generated_unix: Option<u64>,
    imported: &ImportedTopologyBundle,
) -> TopologyEditorStateFile {
    // Rung 1.5 §1.3: the editor view is ALWAYS the canonical projection —
    // the embedded editor payload is dead (#12-HIGH), so the trusted-parent
    // seed and the editor domain object both derive from canonical only.
    let has_native_topology = imported
        .native_canonical
        .as_ref()
        .is_some_and(|canonical| !canonical.nodes.is_empty());
    let mut trusted_native_current_parents = HashMap::new();
    if let Some(canonical) = imported.native_canonical.as_ref() {
        for node in &canonical.nodes {
            if let Some(parent_id) = node.current_parent_node_id.as_ref() {
                trusted_native_current_parents.insert(node.node_id.clone(), parent_id.clone());
            }
        }
    }
    let editor = imported
        .native_canonical
        .clone()
        .unwrap_or_else(|| {
            TopologyCanonicalStateFile::from_legacy_network_json(
                &imported.compatibility_network_json,
            )
        })
        .to_editor_state();
    let editor = merge_legacy_parent_candidates(editor, imported.parent_candidates.as_ref());
    let topology_index = sanitized_topology_index(imported);

    TopologyEditorStateFile {
        source: source.to_string(),
        generated_unix,
        nodes: sanitize_editor_nodes(
            editor.nodes,
            &topology_index,
            &trusted_native_current_parents,
            has_native_topology,
        ),
        ..editor
    }
}

fn merge_legacy_parent_candidates(
    mut editor: TopologyEditorStateFile,
    parent_candidates: Option<&TopologyParentCandidatesFile>,
) -> TopologyEditorStateFile {
    let Some(parent_candidates) = parent_candidates else {
        return editor;
    };
    let legacy_editor = TopologyEditorStateFile::from_legacy_parent_candidates(parent_candidates);
    let legacy_by_id = legacy_editor
        .nodes
        .into_iter()
        .map(|node| (node.node_id.clone(), node))
        .collect::<HashMap<_, _>>();

    for node in &mut editor.nodes {
        let Some(legacy) = legacy_by_id.get(&node.node_id) else {
            continue;
        };
        if node.current_parent_node_id.is_none() {
            node.current_parent_node_id = legacy.current_parent_node_id.clone();
            node.current_parent_node_name = legacy.current_parent_node_name.clone();
        }
        if !node.can_move && node.allowed_parents.is_empty() {
            node.can_move = legacy.can_move;
            node.allowed_parents = legacy.allowed_parents.clone();
        }
    }

    editor
}

fn projected_outputs(
    imported: ImportedTopologyBundle,
    projection: HashMap<String, CircuitProjection>,
    network_json: Value,
    source: String,
    mode: TopologyCompileMode,
) -> CompiledTopologyBundle {
    let ingress_identity = compiled_ingress_identity(&imported, mode);
    let mut shaped_devices = Vec::with_capacity(imported.shaped_devices.devices.len());
    let circuit_names = imported
        .shaped_devices
        .devices
        .iter()
        .map(|device| (device.circuit_id.clone(), device.circuit_name.clone()))
        .collect::<HashMap<_, _>>();
    for mut device in imported.shaped_devices.devices {
        if let Some(parent) = projection.get(&device.circuit_id) {
            device.parent_node = parent.node_name.clone();
            device.parent_node_id = Some(parent.node_id.clone());
        } else {
            device.parent_node.clear();
            device.parent_node_id = None;
        }
        device.anchor_node_id = None;
        shaped_devices.push(device);
    }

    let mut anchors = projection
        .into_iter()
        .map(|(circuit_id, parent)| CircuitAnchor {
            circuit_name: circuit_names.get(&circuit_id).cloned(),
            circuit_id,
            anchor_node_id: parent.node_id,
            anchor_node_name: Some(parent.node_name),
        })
        .collect::<Vec<_>>();
    anchors.sort_unstable_by(|left, right| left.circuit_id.cmp(&right.circuit_id));
    anchors.dedup_by(|left, right| left.circuit_id == right.circuit_id);

    let editor =
        TopologyCanonicalStateFile::from_legacy_network_json(&network_json).to_editor_state();
    let mut canonical = TopologyCanonicalStateFile::from_legacy_network_json(&network_json);
    canonical.source = source.clone();
    canonical.generated_unix = imported.generated_unix;
    canonical.ingress_identity = ingress_identity.clone();
    canonical.ingress_kind = TopologyCanonicalIngressKind::NativeIntegration;
    let mut editor = editor;
    editor.source = source.clone();
    editor.generated_unix = imported.generated_unix;
    editor.ingress_identity = ingress_identity.clone();

    CompiledTopologyBundle {
        source: source.clone(),
        generated_unix: imported.generated_unix,
        ingress_identity: ingress_identity.clone(),
        canonical,
        editor,
        parent_candidates: TopologyParentCandidatesFile {
            source: source.clone(),
            ingress_identity,
            nodes: Vec::new(),
        },
        compatibility_network_json: network_json,
        shaped_devices: make_shaped_devices(shaped_devices),
        circuit_anchors: CircuitAnchorsFile {
            schema_version: 1,
            source,
            generated_unix: imported.generated_unix,
            anchors,
        },
        ethernet_advisories: imported.ethernet_advisories,
        circuit_matches: imported.circuit_matches,
    }
}

/// For a world whose compatibility tree is empty (the `libreqos_network.json`
/// v2 format), copies each imported canonical node's `rate_input` — and its
/// `node_kind` when the rebuild left it blank — onto the rebuilt canonical
/// node with the same id. Nodes the import did not rate are left as they are.
fn carry_imported_canonical_rates(
    canonical: &mut TopologyCanonicalStateFile,
    imported: &TopologyCanonicalStateFile,
) {
    let by_id: HashMap<&str, &TopologyCanonicalNode> = imported
        .nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect();
    for node in &mut canonical.nodes {
        let Some(source) = by_id.get(node.node_id.as_str()) else {
            continue;
        };
        let rated = source.rate_input.intrinsic_download_mbps.is_some()
            || source.rate_input.intrinsic_upload_mbps.is_some()
            || source.rate_input.legacy_imported_download_mbps.is_some()
            || source.rate_input.legacy_imported_upload_mbps.is_some();
        if rated {
            node.rate_input = source.rate_input.clone();
        }
        if node.node_kind.trim().is_empty() && !source.node_kind.trim().is_empty() {
            node.node_kind = source.node_kind.clone();
        }
    }
}

fn compile_full_like(
    imported: ImportedTopologyBundle,
    mode: TopologyCompileMode,
) -> Result<CompiledTopologyBundle> {
    let source = compiled_source(&imported.source, mode);
    let ingress_identity = compiled_ingress_identity(&imported, mode);
    let mut editor = sanitized_editor_state(&source, imported.generated_unix, &imported);
    editor.ingress_identity = ingress_identity.clone();
    let mut compatibility_network_json = imported.compatibility_network_json.clone();
    let mut canonical = TopologyCanonicalStateFile::from_editor_and_network(
        &editor,
        &compatibility_network_json,
        TopologyCanonicalIngressKind::NativeIntegration,
    );
    canonical.source = source.clone();
    canonical.generated_unix = imported.generated_unix;
    canonical.ingress_identity = ingress_identity.clone();
    // lqos-74t.150 #110 (re-applied after #109's split removed it): the v2
    // format targets native_canonical and leaves the compatibility tree
    // empty. Full mode must still export the canonical world, or its anchors
    // cannot resolve.
    if compatibility_network_json
        .as_object()
        .map(|map| map.is_empty())
        .unwrap_or(true)
    {
        // The rebuild above reads node rates from the (empty) compatibility
        // tree, so every node lost the rate the import carried and exported
        // at the 1-Mbps floor — every circuit then clamped to ~1 Mbps (found
        // on .12 with a vxlan+ip world). Carry the imported canonical rate
        // input (and kind) over before exporting.
        if let Some(imported_canonical) = imported.native_canonical.as_ref() {
            carry_imported_canonical_rates(&mut canonical, imported_canonical);
        }
        compatibility_network_json = canonical.insight_topology_network_json();
        canonical.compatibility_network_json = compatibility_network_json.clone();
    }
    let mut parent_candidates = imported
        .parent_candidates
        .unwrap_or_else(|| empty_parent_candidates(&source));
    parent_candidates.source = source.clone();
    parent_candidates.ingress_identity = ingress_identity.clone();
    Ok(CompiledTopologyBundle {
        source: source.clone(),
        generated_unix: imported.generated_unix,
        ingress_identity,
        canonical,
        editor,
        parent_candidates,
        compatibility_network_json,
        shaped_devices: make_shaped_devices(imported.shaped_devices.devices),
        circuit_anchors: CircuitAnchorsFile {
            schema_version: imported.circuit_anchors.schema_version,
            source,
            generated_unix: imported.generated_unix,
            anchors: imported.circuit_anchors.anchors,
        },
        ethernet_advisories: imported.ethernet_advisories,
        circuit_matches: imported.circuit_matches,
    })
}

fn compile_flat(imported: ImportedTopologyBundle) -> CompiledTopologyBundle {
    let source = compiled_source(&imported.source, TopologyCompileMode::Flat);
    projected_outputs(
        imported,
        HashMap::new(),
        Value::Object(Map::new()),
        source,
        TopologyCompileMode::Flat,
    )
}

fn compile_ap_only(imported: ImportedTopologyBundle) -> Result<CompiledTopologyBundle> {
    let source = compiled_source(&imported.source, TopologyCompileMode::ApOnly);
    let mut projection = circuit_projection_map(&imported, |nodes_by_id, node_id| {
        nearest_kind(nodes_by_id, node_id, "AP")
    });
    let (nodes_by_id, _) = native_projection_index(&imported);
    // 74t174 M1: disambiguate the AP display names over the DISTINCT projection
    // node ids; propagate to the root key, the ap_object name, and the
    // projection node_name (parent_node/anchor_node_name). The anchor id is
    // unchanged.
    let ap_names = unique_export_names(
        projection
            .values()
            .filter_map(|parent| {
                nodes_by_id
                    .get(&parent.node_id)
                    .map(|node| (parent.node_id.as_str(), node.name.as_str()))
            }),
    );
    for parent in projection.values_mut() {
        if let Some(name) = ap_names.get(&parent.node_id) {
            parent.node_name = name.clone();
        }
    }
    let mut root = BTreeMap::<String, Value>::new();
    let mut seen = HashSet::new();
    for parent in projection.values() {
        if !seen.insert(parent.node_id.clone()) {
            continue;
        }
        let Some(node) = nodes_by_id.get(&parent.node_id) else {
            continue;
        };
        let name = ap_names
            .get(&parent.node_id)
            .cloned()
            .unwrap_or_else(|| node.name.clone());
        root.insert(name.clone(), ap_object_named(node, None, &name));
    }
    Ok(projected_outputs(
        imported,
        projection,
        Value::Object(root.into_iter().collect()),
        source,
        TopologyCompileMode::ApOnly,
    ))
}

/// The generated parent-site id for an AP with no site ancestor:
/// `libreqos:generated:ap_site:<AP stable id>`. A pure function of the AP id,
/// so it is identical across compiles, processes and input orderings.
fn synthetic_ap_site_id(ap_id: &str) -> String {
    format!("libreqos:generated:ap_site:{ap_id}")
}

/// Projects the imported topology onto a site -> AP tree.
///
/// A circuit resolves to its nearest AP ancestor when it has one; only when no
/// AP exists does a circuit resolved directly to a `site` keep that real site
/// as its projection target. That fallback keeps a site-only
/// `libreqos_network` (no AP at all) from dropping every circuit and exporting
/// an empty tree (lqos-74t.220). AP-under-site nesting is preserved.
///
/// Residual limits of this projection (unchanged here):
/// - `site`-under-`site` is flattened: each projected site becomes its own
///   root group, so the intermediate site hierarchy is not re-exported (the
///   existing `ap_site` semantics).
/// - A circuit whose resolved parent is an intermediate `node`-kind node
///   (a site above it, but no AP) still drops: only AP and site targets are
///   projected, and this mode has no site -> node -> circuit nesting.
fn compile_ap_site(imported: ImportedTopologyBundle) -> Result<CompiledTopologyBundle> {
    let source = compiled_source(&imported.source, TopologyCompileMode::ApSite);
    let mut projection = circuit_projection_map(&imported, |nodes_by_id, node_id| {
        // lqos-74t.220: AP-first precedence is preserved; a site anchor is the
        // fallback only when the resolved node itself is a site (no AP above).
        nearest_kind(nodes_by_id, node_id, "AP").or_else(|| {
            nodes_by_id
                .get(node_id)
                .filter(|node| node.kind.eq_ignore_ascii_case("site"))
                .map(|node| node.id.clone())
        })
    });
    let (nodes_by_id, _) = native_projection_index(&imported);
    // 74t174 M1: the SAME disambiguation for the per-site AP children + the
    // ap_object name (the identical collapse class). Site targets are excluded:
    // `site_object` exports the site's OWN name, so a disambiguated projection
    // name would disagree with it and `validate_shaped_device` would reject the
    // shaped row.
    let ap_names = unique_export_names(projection.values().filter_map(|parent| {
        let node = nodes_by_id.get(&parent.node_id)?;
        node.kind
            .eq_ignore_ascii_case("AP")
            .then(|| (parent.node_id.as_str(), node.name.as_str()))
    }));
    for parent in projection.values_mut() {
        if let Some(name) = ap_names.get(&parent.node_id) {
            parent.node_name = name.clone();
        }
    }
    let mut groups = BTreeMap::<String, (ExportedNode, BTreeMap<String, Value>)>::new();
    let mut seen = HashSet::new();
    for parent in projection.values() {
        if !seen.insert(parent.node_id.clone()) {
            continue;
        }
        let Some(target) = nodes_by_id.get(&parent.node_id).cloned() else {
            continue;
        };
        // lqos-74t.220: a directly-anchored site is inserted as a childless
        // group BEFORE the nearest-site/synthetic branch. A root site has no
        // site ancestor (`nearest_site_parent` starts at its parent and returns
        // None), so that branch would re-type the site as an AP child under a
        // synthetic site — a wrong-shaped tree. The AP-only name filter above
        // prevents the name-disambiguation mismatch that would otherwise make
        // `validate_shaped_device` reject the shaped row.
        if target.kind.eq_ignore_ascii_case("site") {
            groups
                .entry(target.id.clone())
                .or_insert_with(|| (target.clone(), BTreeMap::new()));
            continue;
        }
        let ap = target;
        let site_entry = nearest_site_parent(&nodes_by_id, &ap.id)
            .and_then(|site_id| nodes_by_id.get(&site_id).cloned())
            .unwrap_or_else(|| {
                // lqos-74t (deterministic synthetic site id): keyed on the AP's
                // stable id, never a counter over `projection` (a HashMap with a
                // per-process random seed). A counter made two siteless APs swap
                // `:1`/`:2` between refreshes, forcing a reparent rebuild that
                // defeated the maintenance gate (the PLACEMENT_STALE latch).
                ExportedNode {
                    id: synthetic_ap_site_id(&ap.id),
                    name: ap.name.clone(),
                    kind: "Site".to_string(),
                    parent_id: None,
                    download_mbps: ap.download_mbps,
                    upload_mbps: ap.upload_mbps,
                }
            });
        let entry = groups
            .entry(site_entry.id.clone())
            .or_insert_with(|| (site_entry.clone(), BTreeMap::new()));
        let ap_name = ap_names
            .get(&ap.id)
            .cloned()
            .unwrap_or_else(|| ap.name.clone());
        entry.1.insert(
            ap_name.clone(),
            ap_object_named(&ap, Some(site_entry.name.as_str()), &ap_name),
        );
    }
    let mut root = BTreeMap::<String, Value>::new();
    for (_site_id, (site, children)) in groups {
        root.insert(
            site.name.clone(),
            site_object(
                site.id,
                site.name,
                site.download_mbps,
                site.upload_mbps,
                children.into_iter().collect(),
            ),
        );
    }
    Ok(projected_outputs(
        imported,
        projection,
        Value::Object(root.into_iter().collect()),
        source,
        TopologyCompileMode::ApSite,
    ))
}

/// Compiles one selectable topology mode from imported topology facts.
pub fn compile_topology(
    imported: ImportedTopologyBundle,
    mode: TopologyCompileMode,
) -> Result<CompiledTopologyBundle, TopologyCompileError> {
    let bundle = match mode {
        TopologyCompileMode::Full2 => compile_full_like(imported, TopologyCompileMode::Full2),
        TopologyCompileMode::Full => compile_full_like(imported, TopologyCompileMode::Full),
        TopologyCompileMode::ApOnly => compile_ap_only(imported),
        TopologyCompileMode::ApSite => compile_ap_site(imported),
        TopologyCompileMode::Flat => Ok(compile_flat(imported)),
    }
    .map_err(|err| TopologyCompileError::Compile(err.to_string()))?;
    validate_compiled_bundle(&bundle)
        .map_err(|err| TopologyCompileError::Compile(err.to_string()))?;
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::{TopologyCompileMode, compile_topology};
    use crate::bundle::ImportedTopologyBundle;
    use lqos_config::{
        CircuitAnchor, CircuitAnchorsFile, ConfigShapedDevices, ShapedDevice,
        TopologyAllowedParent, TopologyAttachmentHealthStatus, TopologyAttachmentOption,
        TopologyAttachmentRateSource, TopologyAttachmentRole, TopologyCanonicalIngressKind,
        TopologyCanonicalNode, TopologyCanonicalStateFile, TopologyEditorNode,
        TopologyEditorStateFile,
        TopologyParentCandidate, TopologyParentCandidatesFile, TopologyParentCandidatesNode,
        topology_auto_attachment_option,
    };
    use serde_json::{Value, json};

    fn shaped_devices(rows: Vec<ShapedDevice>) -> ConfigShapedDevices {
        let mut shaped = ConfigShapedDevices::default();
        shaped.replace_with_new_data(rows);
        shaped
    }

    fn sample_device(circuit_id: &str, parent_name: &str, parent_id: Option<&str>) -> ShapedDevice {
        ShapedDevice {
            circuit_id: circuit_id.to_string(),
            circuit_name: format!("Circuit {circuit_id}"),
            device_id: format!("device-{circuit_id}"),
            device_name: format!("Device {circuit_id}"),
            parent_node: parent_name.to_string(),
            parent_node_id: parent_id.map(ToOwned::to_owned),
            anchor_node_id: None,
            mac: String::new(),
            ipv4: Vec::new(),
            ipv6: Vec::new(),
            download_min_mbps: 10.0,
            upload_min_mbps: 10.0,
            download_max_mbps: 20.0,
            upload_max_mbps: 20.0,
            comment: String::new(),
            sqm_override: None,
            circuit_hash: 0,
            device_hash: 0,
            parent_hash: 0,
        }
    }

    fn queue_auto_device_parent_network_json() -> Value {
        json!({
            "Root Site": {
                "children": {
                    "Root Switch": {
                        "children": {
                            "Child Switch": {
                                "children": {},
                                "id": "uisp:device:child-switch",
                                "name": "Child Switch",
                                "type": "AP"
                            }
                        },
                        "id": "uisp:device:root-switch",
                        "name": "Root Switch",
                        "type": "AP"
                    }
                },
                "id": "uisp:site:site-root",
                "name": "Root Site",
                "type": "Site"
            }
        })
    }

    fn root_site_editor_node() -> TopologyEditorNode {
        TopologyEditorNode {
            node_id: "uisp:site:site-root".to_string(),
            node_name: "Root Site".to_string(),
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
        }
    }

    fn root_switch_editor_node() -> TopologyEditorNode {
        TopologyEditorNode {
            node_id: "uisp:device:root-switch".to_string(),
            node_name: "Root Switch".to_string(),
            latitude: None,
            longitude: None,
            current_parent_node_id: Some("uisp:site:site-root".to_string()),
            current_parent_node_name: Some("Root Site".to_string()),
            current_attachment_id: Some("uisp:site:site-root".to_string()),
            current_attachment_name: Some("Root Site".to_string()),
            can_move: true,
            allowed_parents: Vec::new(),
            preferred_attachment_id: None,
            preferred_attachment_name: None,
            effective_attachment_id: None,
            effective_attachment_name: None,
        }
    }

    fn allowed_parent(parent_node_id: &str, parent_node_name: &str) -> TopologyAllowedParent {
        TopologyAllowedParent {
            parent_node_id: parent_node_id.to_string(),
            parent_node_name: parent_node_name.to_string(),
            attachment_options: vec![topology_auto_attachment_option()],
            all_attachments_suppressed: false,
            has_probe_unavailable_attachments: false,
        }
    }

    fn child_switch_editor_node(
        current_attachment_id: &str,
        current_attachment_name: &str,
        allowed_parents: Vec<TopologyAllowedParent>,
    ) -> TopologyEditorNode {
        TopologyEditorNode {
            node_id: "uisp:device:child-switch".to_string(),
            node_name: "Child Switch".to_string(),
            latitude: None,
            longitude: None,
            current_parent_node_id: Some("uisp:site:site-root".to_string()),
            current_parent_node_name: Some("Root Site".to_string()),
            current_attachment_id: Some(current_attachment_id.to_string()),
            current_attachment_name: Some(current_attachment_name.to_string()),
            can_move: true,
            allowed_parents,
            preferred_attachment_id: None,
            preferred_attachment_name: None,
            effective_attachment_id: None,
            effective_attachment_name: None,
        }
    }

    fn queue_auto_device_parent_editor(
        child_attachment_id: &str,
        child_attachment_name: &str,
        child_allowed_parents: Vec<TopologyAllowedParent>,
    ) -> TopologyEditorStateFile {
        TopologyEditorStateFile {
            schema_version: 1,
            source: "uisp/full2".to_string(),
            generated_unix: Some(1),
            ingress_identity: None,
            nodes: vec![
                root_site_editor_node(),
                root_switch_editor_node(),
                child_switch_editor_node(
                    child_attachment_id,
                    child_attachment_name,
                    child_allowed_parents,
                ),
            ],
        }
    }

    /// Rung 1.5 test bridge: the bundle no longer carries a native editor, so
    /// legacy editor-shaped test inputs fold into the canonical object.
    fn editor_node_to_canonical(node: TopologyEditorNode) -> TopologyCanonicalNode {
        TopologyCanonicalNode {
            node_id: node.node_id,
            node_name: node.node_name,
            latitude: node.latitude,
            longitude: node.longitude,
            node_kind: String::new(),
            current_parent_node_id: node.current_parent_node_id,
            current_parent_node_name: node.current_parent_node_name,
            current_attachment_id: node.current_attachment_id,
            current_attachment_name: node.current_attachment_name,
            can_move: node.can_move,
            allowed_parents: node.allowed_parents,
            rate_input: Default::default(),
        }
    }

    fn canonical_from_editor(editor: TopologyEditorStateFile) -> TopologyCanonicalStateFile {
        TopologyCanonicalStateFile {
            schema_version: editor.schema_version,
            source: editor.source,
            generated_unix: editor.generated_unix,
            ingress_identity: editor.ingress_identity,
            ingress_kind: TopologyCanonicalIngressKind::NativeIntegration,
            nodes: editor
                .nodes
                .into_iter()
                .map(editor_node_to_canonical)
                .collect(),
            compatibility_network_json: serde_json::Value::Object(serde_json::Map::new()),
        }
    }

    fn merge_editor_into_canonical(
        editor: Option<TopologyEditorStateFile>,
        canonical: Option<TopologyCanonicalStateFile>,
    ) -> Option<TopologyCanonicalStateFile> {
        match (editor, canonical) {
            // HEAD precedence: the editor supplies the node set/structure, the
            // canonical supplies authoritative names + queue policy for shared ids.
            (Some(editor), Some(canonical)) => {
                let canonical_by_id: std::collections::HashMap<String, TopologyCanonicalNode> =
                    canonical
                        .nodes
                        .into_iter()
                        .map(|node| (node.node_id.clone(), node))
                        .collect();
                let TopologyEditorStateFile {
                    schema_version,
                    source,
                    generated_unix,
                    ingress_identity,
                    nodes: editor_nodes,
                } = editor;
                let nodes = editor_nodes
                    .into_iter()
                    .map(|editor_node| {
                        let mut node = editor_node_to_canonical(editor_node);
                        if let Some(canonical_node) = canonical_by_id.get(&node.node_id) {
                            node.node_name = canonical_node.node_name.clone();
                        }
                        node
                    })
                    .collect();
                Some(TopologyCanonicalStateFile {
                    schema_version,
                    source,
                    generated_unix,
                    ingress_identity,
                    ingress_kind: TopologyCanonicalIngressKind::NativeIntegration,
                    nodes,
                    compatibility_network_json: canonical.compatibility_network_json,
                })
            }
            (Some(editor), None) => Some(canonical_from_editor(editor)),
            (None, canonical) => canonical,
        }
    }

    fn queue_auto_device_parent_bundle(
        native_editor: Option<TopologyEditorStateFile>,
        native_canonical: Option<TopologyCanonicalStateFile>,
    ) -> ImportedTopologyBundle {
        ImportedTopologyBundle {
            source: "uisp/full2".to_string(),
            generated_unix: Some(1),
            ingress_identity: None,
            native_canonical: merge_editor_into_canonical(native_editor, native_canonical),
            parent_candidates: None,
            compatibility_network_json: queue_auto_device_parent_network_json(),
            shaped_devices: shaped_devices(Vec::new()),
            circuit_anchors: CircuitAnchorsFile::default(),
            ethernet_advisories: Vec::new(),
            circuit_matches: Default::default(),
        }
    }

    fn imported_bundle() -> ImportedTopologyBundle {
        let network = json!({
            "Site Alpha": {
                "children": {
                    "AP North": {
                        "children": {},
                        "id": "ap-north",
                        "name": "AP North",
                        "type": "AP",
                        "downloadBandwidthMbps": 100,
                        "uploadBandwidthMbps": 50
                    },
                    "AP South": {
                        "children": {},
                        "id": "ap-south",
                        "name": "AP South",
                        "type": "AP",
                        "downloadBandwidthMbps": 90,
                        "uploadBandwidthMbps": 45
                    }
                },
                "id": "site-alpha",
                "name": "Site Alpha",
                "type": "Site",
                "downloadBandwidthMbps": 1000,
                "uploadBandwidthMbps": 1000
            }
        });
        ImportedTopologyBundle {
            source: "uisp/full2".to_string(),
            generated_unix: Some(1),
            ingress_identity: None,
            native_canonical: Some(TopologyCanonicalStateFile {
                schema_version: 1,
                source: "uisp/full2".to_string(),
                generated_unix: Some(1),
                ingress_identity: None,
                ingress_kind: TopologyCanonicalIngressKind::NativeIntegration,
                nodes: Vec::new(),
                compatibility_network_json: network.clone(),
            }),
            parent_candidates: None,
            compatibility_network_json: network,
            shaped_devices: shaped_devices(vec![
                sample_device("circuit-1", "AP North", Some("ap-north")),
                sample_device("circuit-2", "AP South", Some("ap-south")),
                sample_device("circuit-3", "Orphans", None),
            ]),
            circuit_anchors: CircuitAnchorsFile {
                schema_version: 1,
                source: "uisp/full2".to_string(),
                generated_unix: Some(1),
                anchors: vec![
                    CircuitAnchor {
                        circuit_id: "circuit-1".to_string(),
                        circuit_name: Some("Circuit circuit-1".to_string()),
                        anchor_node_id: "ap-north".to_string(),
                        anchor_node_name: Some("AP North".to_string()),
                    },
                    CircuitAnchor {
                        circuit_id: "circuit-2".to_string(),
                        circuit_name: Some("Circuit circuit-2".to_string()),
                        anchor_node_id: "ap-south".to_string(),
                        anchor_node_name: Some("AP South".to_string()),
                    },
                ],
            },
            ethernet_advisories: Vec::new(),
            circuit_matches: Default::default(),
        }
    }

    fn imported_bundle_with_hidden_logical_parent() -> ImportedTopologyBundle {
        let mut bundle = imported_bundle();
        let editor = TopologyEditorStateFile {
            schema_version: 1,
            source: "uisp/full2".to_string(),
            generated_unix: Some(1),
            ingress_identity: None,
            nodes: vec![TopologyEditorNode {
                node_id: "ap-north".to_string(),
                node_name: "Wrong Name".to_string(),
                latitude: None,
                longitude: None,
                current_parent_node_id: Some("missing-site".to_string()),
                current_parent_node_name: Some("Missing Site".to_string()),
                current_attachment_id: Some("missing-attachment".to_string()),
                current_attachment_name: Some("Missing Attachment".to_string()),
                can_move: false,
                allowed_parents: Vec::new(),
                preferred_attachment_id: None,
                preferred_attachment_name: None,
                effective_attachment_id: None,
                effective_attachment_name: None,
            }],
        };
        bundle.native_canonical = merge_editor_into_canonical(Some(editor), bundle.native_canonical);
        bundle
    }

    #[test]
    fn ap_only_leaves_unresolved_orphan_parents_unattached() {
        let compiled = compile_topology(imported_bundle(), TopologyCompileMode::ApOnly)
            .expect("ap_only compilation should succeed");
        assert_eq!(compiled.circuit_anchors.anchors.len(), 2);
        assert!(
            compiled
                .compatibility_network_json
                .get("LibreQoS Unattached [AP]")
                .is_none()
        );
        let device = compiled
            .shaped_devices
            .devices
            .iter()
            .find(|device| device.circuit_id == "circuit-3")
            .expect("unresolved circuit should still be emitted");
        assert!(device.parent_node.is_empty());
        assert!(device.parent_node_id.is_none());
    }

    #[test]
    fn ap_site_groups_aps_under_nearest_site() {
        let compiled = compile_topology(imported_bundle(), TopologyCompileMode::ApSite)
            .expect("ap_site compilation should succeed");
        let root = compiled
            .compatibility_network_json
            .as_object()
            .expect("compiled ap_site network should be an object");
        assert!(root.get("Site Alpha").is_some());
        let site = root["Site Alpha"]
            .as_object()
            .expect("site should be an object");
        let children = site["children"]
            .as_object()
            .expect("site should have children");
        assert!(children.get("AP North").is_some());
        assert!(children.get("AP South").is_some());
        assert!(root.get("LibreQoS Unattached [Site]").is_none());
        let device = compiled
            .shaped_devices
            .devices
            .iter()
            .find(|device| device.circuit_id == "circuit-3")
            .expect("unresolved circuit should still be emitted");
        assert!(device.parent_node.is_empty());
        assert!(device.parent_node_id.is_none());
    }

    /// Two APs with no site ancestor, as root nodes.
    fn siteless_aps_bundle(reverse: bool) -> ImportedTopologyBundle {
        let network = json!({
            "AP East": {
                "children": {}, "id": "uisp:device:ap-east", "name": "AP East", "type": "AP",
                "downloadBandwidthMbps": 100, "uploadBandwidthMbps": 50
            },
            "AP West": {
                "children": {}, "id": "uisp:device:ap-west", "name": "AP West", "type": "AP",
                "downloadBandwidthMbps": 80, "uploadBandwidthMbps": 40
            }
        });
        let mut canonical = TopologyCanonicalStateFile::from_legacy_network_json(&network);
        let mut rows = vec![
            sample_device("circuit-e", "AP East", Some("uisp:device:ap-east")),
            sample_device("circuit-w", "AP West", Some("uisp:device:ap-west")),
        ];
        if reverse {
            canonical.nodes.reverse();
            rows.reverse();
        }
        let mut imported = imported_bundle();
        imported.native_canonical = Some(canonical);
        imported.compatibility_network_json = json!({});
        imported.shaped_devices = shaped_devices(rows);
        imported.circuit_anchors.anchors.clear();
        imported
    }

    /// The generated site ids of a compiled ap_site world, by site name.
    fn generated_site_ids(imported: ImportedTopologyBundle) -> Vec<(String, String)> {
        let compiled = compile_topology(imported, TopologyCompileMode::ApSite)
            .expect("ap_site compilation should succeed");
        let mut ids: Vec<(String, String)> = compiled
            .compatibility_network_json
            .as_object()
            .expect("compiled ap_site network should be an object")
            .iter()
            .filter_map(|(name, site)| {
                let id = site.get("id")?.as_str()?;
                id.starts_with("libreqos:generated:ap_site:")
                    .then(|| (name.clone(), id.to_string()))
            })
            .collect();
        ids.sort();
        ids
    }

    /// Two siteless APs get ids keyed on their own stable id — not a counter
    /// over HashMap order — so they never swap between compiles.
    #[test]
    fn siteless_aps_get_stable_generated_site_ids() {
        let expected = vec![
            (
                "AP East".to_string(),
                "libreqos:generated:ap_site:uisp:device:ap-east".to_string(),
            ),
            (
                "AP West".to_string(),
                "libreqos:generated:ap_site:uisp:device:ap-west".to_string(),
            ),
        ];
        assert_eq!(generated_site_ids(siteless_aps_bundle(false)), expected);
        assert_eq!(
            generated_site_ids(siteless_aps_bundle(false)),
            expected,
            "a second compile of the same projection keeps every id"
        );
    }

    /// Every compile builds fresh HashMaps (a new random seed each), and the
    /// shuffled variant reverses the node and device insertion order: the
    /// generated ids must not move.
    #[test]
    fn generated_site_ids_ignore_map_and_insertion_order() {
        let first = generated_site_ids(siteless_aps_bundle(false));
        assert_eq!(first.len(), 2);
        for round in 0..32 {
            assert_eq!(generated_site_ids(siteless_aps_bundle(round % 2 == 1)), first);
        }
    }

    #[test]
    fn ap_site_projects_from_native_canonical_when_compatibility_tree_is_empty() {
        let mut imported = imported_bundle();
        imported.native_canonical = Some(TopologyCanonicalStateFile::from_legacy_network_json(
            &imported.compatibility_network_json,
        ));
        imported.compatibility_network_json = json!({});
        let compiled = compile_topology(imported, TopologyCompileMode::ApSite)
            .expect("ap_site compilation should succeed from native canonical data");
        let root = compiled
            .compatibility_network_json
            .as_object()
            .expect("compiled ap_site network should be an object");
        assert!(root.get("Site Alpha").is_some());
        let site = root["Site Alpha"]
            .as_object()
            .expect("site should be an object");
        let children = site["children"]
            .as_object()
            .expect("site should have children");
        assert!(children.get("AP North").is_some());
        assert!(children.get("AP South").is_some());
    }

    #[test]
    fn full_mode_sanitizes_hidden_logical_parent_references() {
        let compiled = compile_topology(
            imported_bundle_with_hidden_logical_parent(),
            TopologyCompileMode::Full,
        )
        .expect("full compilation should succeed");
        let node = compiled
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == "ap-north")
            .expect("compiled editor should retain exported node");
        assert_eq!(node.node_name, "AP North");
        assert_eq!(node.current_parent_node_id.as_deref(), Some("site-alpha"));
        assert_eq!(node.current_parent_node_name.as_deref(), Some("Site Alpha"));
        assert!(node.current_attachment_id.is_none());
        assert!(node.current_attachment_name.is_none());
    }

    #[test]
    fn full_mode_preserves_legal_native_logical_parent_over_export_hop() {
        let imported = ImportedTopologyBundle {
            source: "uisp/full2".to_string(),
            generated_unix: Some(1),
            ingress_identity: None,
            native_canonical: merge_editor_into_canonical(
                Some(TopologyEditorStateFile {
                schema_version: 1,
                source: "uisp/full2".to_string(),
                generated_unix: Some(1),
                ingress_identity: None,
                nodes: vec![TopologyEditorNode {
                    node_id: "site-beta".to_string(),
                    node_name: "Site Beta".to_string(),
                    latitude: None,
                    longitude: None,
                    current_parent_node_id: Some("site-alpha".to_string()),
                    current_parent_node_name: Some("Site Alpha".to_string()),
                    current_attachment_id: Some("ap-alpha".to_string()),
                    current_attachment_name: Some("AP Alpha".to_string()),
                    can_move: true,
                    allowed_parents: vec![TopologyAllowedParent {
                        parent_node_id: "site-alpha".to_string(),
                        parent_node_name: "Site Alpha".to_string(),
                        attachment_options: vec![TopologyAttachmentOption {
                            attachment_id: "ap-alpha".to_string(),
                            attachment_name: "AP Alpha".to_string(),
                            attachment_kind: "wireless".to_string(),
                            attachment_role: TopologyAttachmentRole::PtpBackhaul,
                            pair_id: None,
                            peer_attachment_id: None,
                            peer_attachment_name: None,
                            capacity_mbps: None,
                            download_bandwidth_mbps: None,
                            upload_bandwidth_mbps: None,
                            transport_cap_mbps: None,
                            transport_cap_reason: None,
                            rate_source: TopologyAttachmentRateSource::Unknown,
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
                        }],
                        all_attachments_suppressed: false,
                        has_probe_unavailable_attachments: false,
                    }],
                    preferred_attachment_id: None,
                    preferred_attachment_name: None,
                    effective_attachment_id: None,
                    effective_attachment_name: None,
                }],
            }),
                None,
            ),
            parent_candidates: None,
            compatibility_network_json: json!({
                "Site Alpha": {
                    "children": {
                        "AP Alpha": {
                            "children": {
                                "Site Beta": {
                                    "children": {},
                                    "id": "site-beta",
                                    "name": "Site Beta",
                                    "type": "Site"
                                }
                            },
                            "id": "ap-alpha",
                            "name": "AP Alpha",
                            "type": "AP"
                        }
                    },
                    "id": "site-alpha",
                    "name": "Site Alpha",
                    "type": "Site"
                }
            }),
            shaped_devices: shaped_devices(Vec::new()),
            circuit_anchors: CircuitAnchorsFile::default(),
            ethernet_advisories: Vec::new(),
            circuit_matches: Default::default(),
        };

        let compiled = compile_topology(imported, TopologyCompileMode::Full)
            .expect("full compilation should preserve imported logical parent");
        let node = compiled
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == "site-beta")
            .expect("site beta should remain in editor state");

        assert_eq!(node.current_parent_node_id.as_deref(), Some("site-alpha"));
        assert_eq!(node.current_parent_node_name.as_deref(), Some("Site Alpha"));
        assert_eq!(node.current_attachment_id.as_deref(), Some("ap-alpha"));
        assert_eq!(node.current_attachment_name.as_deref(), Some("AP Alpha"));
    }

        #[test]
    fn full_mode_does_not_infer_matching_device_attachment_parent() {
        let mut editor = queue_auto_device_parent_editor(
            "uisp:device:root-switch",
            "Root Switch",
            Vec::new(),
        );
        let child_switch = editor
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "uisp:device:child-switch")
            .expect("editor fixture should include the child switch");
        child_switch.current_parent_node_id = None;
        child_switch.current_parent_node_name = None;
        let imported = queue_auto_device_parent_bundle(Some(editor), None);

        let compiled = compile_topology(imported, TopologyCompileMode::Full)
            .expect("full compilation should not infer native parents from compatibility output");
        let child_switch = compiled
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == "uisp:device:child-switch")
            .expect("child switch should remain in editor state");

        assert!(child_switch.current_parent_node_id.is_none());
        assert!(child_switch.current_parent_node_name.is_none());
        assert_eq!(
            child_switch.current_attachment_id.as_deref(),
            Some("uisp:device:root-switch")
        );
        assert_eq!(
            child_switch.current_attachment_name.as_deref(),
            Some("Root Switch")
        );
        assert!(child_switch.allowed_parents.is_empty());
    }

    #[test]
    fn full_mode_can_use_exported_device_parent_for_different_attachment() {
        let mut editor = queue_auto_device_parent_editor(
            "uisp:device:child-switch",
            "Child Switch",
            vec![allowed_parent("uisp:device:root-switch", "Root Switch")],
        );
        let child_switch = editor
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "uisp:device:child-switch")
            .expect("editor fixture should include the child switch");
        child_switch.current_parent_node_id = None;
        child_switch.current_parent_node_name = None;
        let canonical = TopologyCanonicalStateFile::from_editor_and_network(
            &editor,
            &queue_auto_device_parent_network_json(),
            TopologyCanonicalIngressKind::NativeIntegration,
        );
        let imported = queue_auto_device_parent_bundle(Some(editor), Some(canonical));

        let compiled = compile_topology(imported, TopologyCompileMode::Full)
            .expect("full compilation should preserve legal non-device parent");
        let child_switch = compiled
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == "uisp:device:child-switch")
            .expect("child switch should remain in editor state");

        assert_eq!(
            child_switch.current_parent_node_id.as_deref(),
            Some("uisp:device:root-switch")
        );
        assert_eq!(
            child_switch.current_parent_node_name.as_deref(),
            Some("Root Switch")
        );
        assert_eq!(
            child_switch.current_attachment_id.as_deref(),
            Some("uisp:device:child-switch")
        );
        assert!(
            child_switch
                .allowed_parents
                .iter()
                .any(|parent| parent.parent_node_id == "uisp:device:root-switch")
        );
    }

    #[test]
    fn full_mode_preserves_explicit_native_device_parent_missing_from_allowed_parents() {
        let mut editor = queue_auto_device_parent_editor(
            "uisp:device:root-switch",
            "Root Switch",
            vec![allowed_parent("uisp:site:site-root", "Root Site")],
        );
        let child_switch = editor
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "uisp:device:child-switch")
            .expect("editor fixture should include the child switch");
        child_switch.current_parent_node_id = Some("uisp:device:root-switch".to_string());
        child_switch.current_parent_node_name = Some("Root Switch".to_string());
        let imported = queue_auto_device_parent_bundle(Some(editor), None);

        let compiled = compile_topology(imported, TopologyCompileMode::Full)
            .expect("full compilation should preserve explicit native device parent");
        let child_switch = compiled
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == "uisp:device:child-switch")
            .expect("child switch should remain in editor state");

        assert_eq!(
            child_switch.current_parent_node_id.as_deref(),
            Some("uisp:device:root-switch")
        );
        assert_eq!(
            child_switch.current_parent_node_name.as_deref(),
            Some("Root Switch")
        );
        assert_eq!(
            child_switch.current_attachment_id.as_deref(),
            Some("uisp:device:root-switch")
        );
        assert_eq!(
            child_switch.current_attachment_name.as_deref(),
            Some("Root Switch")
        );
        assert!(
            !child_switch
                .allowed_parents
                .iter()
                .any(|parent| parent.parent_node_id == "uisp:device:root-switch")
        );
    }

    #[test]
    fn full_mode_preserves_explicit_native_device_parent_without_duplicate_allowed_parent() {
        let mut editor = queue_auto_device_parent_editor(
            "uisp:device:root-switch",
            "Root Switch",
            vec![
                allowed_parent("uisp:site:site-root", "Root Site"),
                allowed_parent("uisp:device:root-switch", "Root Switch"),
            ],
        );
        let child_switch = editor
            .nodes
            .iter_mut()
            .find(|node| node.node_id == "uisp:device:child-switch")
            .expect("editor fixture should include the child switch");
        child_switch.current_parent_node_id = Some("uisp:device:root-switch".to_string());
        child_switch.current_parent_node_name = Some("Root Switch".to_string());
        let imported = queue_auto_device_parent_bundle(Some(editor), None);

        let compiled = compile_topology(imported, TopologyCompileMode::Full)
            .expect("full compilation should preserve explicit native queue-auto device parent");
        let child_switch = compiled
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == "uisp:device:child-switch")
            .expect("child switch should remain in editor state");

        assert_eq!(
            child_switch.current_parent_node_id.as_deref(),
            Some("uisp:device:root-switch")
        );
        assert_eq!(
            child_switch.current_parent_node_name.as_deref(),
            Some("Root Switch")
        );
        assert_eq!(
            child_switch.current_attachment_id.as_deref(),
            Some("uisp:device:root-switch")
        );
        assert_eq!(
            child_switch.current_attachment_name.as_deref(),
            Some("Root Switch")
        );
        assert_eq!(
            child_switch
                .allowed_parents
                .iter()
                .filter(|parent| parent.parent_node_id == "uisp:device:root-switch")
                .count(),
            1
        );
    }

    #[test]
    fn full_mode_keeps_native_parent_when_compatibility_tree_flattens_backhaul_hops() {
        let imported = ImportedTopologyBundle {
            source: "uisp/full2".to_string(),
            generated_unix: Some(1),
            ingress_identity: None,
            native_canonical: merge_editor_into_canonical(
                Some(TopologyEditorStateFile {
                schema_version: 1,
                source: "uisp/full2".to_string(),
                generated_unix: Some(1),
                ingress_identity: None,
                nodes: vec![
                    TopologyEditorNode {
                        node_id: "site-west".to_string(),
                        node_name: "WestRedd".to_string(),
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
                    },
                    TopologyEditorNode {
                        node_id: "aviat-west".to_string(),
                        node_name: "AVIAT_WestRedd".to_string(),
                        latitude: None,
                        longitude: None,
                        current_parent_node_id: Some("site-west".to_string()),
                        current_parent_node_name: Some("WestRedd".to_string()),
                        current_attachment_id: Some("site-west".to_string()),
                        current_attachment_name: Some("WestRedd".to_string()),
                        can_move: true,
                        allowed_parents: vec![TopologyAllowedParent {
                            parent_node_id: "site-west".to_string(),
                            parent_node_name: "WestRedd".to_string(),
                            attachment_options: vec![topology_auto_attachment_option()],
                            all_attachments_suppressed: false,
                            has_probe_unavailable_attachments: false,
                        }],
                        preferred_attachment_id: None,
                        preferred_attachment_name: None,
                        effective_attachment_id: None,
                        effective_attachment_name: None,
                    },
                ],
            }),
                None,
            ),
            parent_candidates: None,
            compatibility_network_json: json!({
                "AVIAT_WestRedd": {
                    "children": {},
                    "id": "aviat-west",
                    "name": "AVIAT_WestRedd",
                    "parent_site": "WestRedd",
                    "type": "AP"
                }
            }),
            shaped_devices: shaped_devices(Vec::new()),
            circuit_anchors: CircuitAnchorsFile::default(),
            ethernet_advisories: Vec::new(),
            circuit_matches: Default::default(),
        };

        let compiled = compile_topology(imported, TopologyCompileMode::Full)
            .expect("full compilation should preserve native site parent");
        let node = compiled
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == "aviat-west")
            .expect("backhaul AP should remain in editor state");

        assert_eq!(node.current_parent_node_id.as_deref(), Some("site-west"));
        assert_eq!(node.current_parent_node_name.as_deref(), Some("WestRedd"));
    }

    #[test]
    fn full_mode_leaves_blank_parent_circuits_unattached() {
        let mut imported = imported_bundle();
        imported.compatibility_network_json = json!({
            "Site Alpha": {
                "children": {
                    "AP North": {
                        "children": {},
                        "id": "ap-north",
                        "name": "AP North",
                        "type": "AP"
                    },
                    "AP South": {
                        "children": {},
                        "id": "ap-south",
                        "name": "AP South",
                        "type": "AP"
                    }
                },
                "id": "site-alpha",
                "name": "Site Alpha",
                "type": "Site"
            },
            "LibreQoS Unattached [Site]": {
                "children": {},
                "id": "libreqos:generated:splynx:site:unattached",
                "name": "LibreQoS Unattached [Site]",
                "type": "Site"
            }
        });
        imported.native_canonical = Some(TopologyCanonicalStateFile::from_legacy_network_json(
            &imported.compatibility_network_json,
        ));
        if let Some(device) = imported
            .shaped_devices
            .devices
            .iter_mut()
            .find(|device| device.circuit_id == "circuit-3")
        {
            device.parent_node.clear();
            device.parent_node_id = None;
            device.anchor_node_id = None;
        }

        let compiled = compile_topology(imported, TopologyCompileMode::Full)
            .expect("full compilation should succeed");
        let device = compiled
            .shaped_devices
            .devices
            .iter()
            .find(|device| device.circuit_id == "circuit-3")
            .expect("unresolved circuit should still be emitted");

        assert!(device.parent_node.is_empty());
        assert!(device.parent_node_id.is_none());
    }

    #[test]
    fn full_mode_merges_legacy_parent_candidates_into_editor_state() {
        let mut imported = imported_bundle();
        imported.native_canonical = None;
        imported.parent_candidates = Some(TopologyParentCandidatesFile {
            source: "python/integration_common".to_string(),
            ingress_identity: None,
            nodes: vec![TopologyParentCandidatesNode {
                node_id: "ap-north".to_string(),
                node_name: "AP North".to_string(),
                current_parent_node_id: Some("site-alpha".to_string()),
                current_parent_node_name: Some("Site Alpha".to_string()),
                candidate_parents: vec![TopologyParentCandidate {
                    node_id: "site-alpha".to_string(),
                    node_name: "Site Alpha".to_string(),
                }],
            }],
        });

        let compiled =
            compile_topology(imported, TopologyCompileMode::Full).expect("full should compile");
        let node = compiled
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == "ap-north")
            .expect("ap north should remain in editor state");

        assert!(node.can_move);
        assert_eq!(node.allowed_parents.len(), 1);
        assert_eq!(node.current_parent_node_id.as_deref(), Some("site-alpha"));
        assert_eq!(node.current_parent_node_name.as_deref(), Some("Site Alpha"));
    }

    #[test]
    fn full_mode_excludes_generated_graph_sites_from_editor_state() {
        let network = json!({
            "Site Alpha": {
                "children": {
                    "(Generated Site) Customer Alpha": {
                        "children": {},
                        "id": "libreqos:generated:graph:site:customer-alpha",
                        "name": "(Generated Site) Customer Alpha",
                        "type": "Site"
                    },
                    "AP North": {
                        "children": {},
                        "id": "ap-north",
                        "name": "AP North",
                        "type": "AP"
                    }
                },
                "id": "site-alpha",
                "name": "Site Alpha",
                "type": "Site"
            }
        });
        let imported = ImportedTopologyBundle {
            source: "python/splynx".to_string(),
            generated_unix: Some(1),
            ingress_identity: None,
            native_canonical: None,
            parent_candidates: None,
            compatibility_network_json: network,
            shaped_devices: shaped_devices(Vec::new()),
            circuit_anchors: CircuitAnchorsFile::default(),
            ethernet_advisories: Vec::new(),
            circuit_matches: Default::default(),
        };

        let compiled =
            compile_topology(imported, TopologyCompileMode::Full).expect("full should compile");

        assert!(
            compiled
                .editor
                .nodes
                .iter()
                .all(|node| !node.node_id.starts_with("libreqos:generated:graph:"))
        );
        assert!(compiled.editor.find_node("site-alpha").is_some());
        assert!(compiled.editor.find_node("ap-north").is_some());
    }
}

/// 74t174 M1: the producer-disambiguation unit pins (the review's test list
/// 1-5 at the helper level; the end-to-end fixtures ride the compile suite).
#[cfg(test)]
mod m1_name_disambiguation_tests {
    use super::*;

    #[test]
    fn duplicate_names_disambiguate_deterministically() {
        let names = unique_export_names([
            ("uisp:device:1001", "Wave AP"),
            ("uisp:device:1002", "Wave AP"),
        ]);
        assert_eq!(names["uisp:device:1001"], "Wave AP [AP 1001]");
        assert_eq!(names["uisp:device:1002"], "Wave AP [AP 1002]");
        // Insertion-order permutation => the SAME names (sorted (name, id)).
        let permuted = unique_export_names([
            ("uisp:device:1002", "Wave AP"),
            ("uisp:device:1001", "Wave AP"),
        ]);
        assert_eq!(names, permuted);
    }

    #[test]
    fn empty_names_are_never_exported_empty() {
        let names =
            unique_export_names([("uisp:device:1", ""), ("uisp:device:2", "")]);
        assert!(!names["uisp:device:1"].is_empty());
        assert!(!names["uisp:device:2"].is_empty());
        assert_ne!(names["uisp:device:1"], names["uisp:device:2"]);
        // A lone empty name is also non-empty (the hostname-only source).
        let lone = unique_export_names([("uisp:device:9", "")]);
        assert!(!lone["uisp:device:9"].is_empty());
    }

    #[test]
    fn unique_names_are_byte_identical() {
        let names = unique_export_names([("a", "AP One"), ("b", "AP Two")]);
        assert_eq!(names["a"], "AP One");
        assert_eq!(names["b"], "AP Two");
    }

    #[test]
    fn the_short_id_is_the_tail_at_most_eight_chars() {
        let names = unique_export_names([
            ("x:device:abcdef123456", "Same"),
            ("x:device:zzz", "Same"),
        ]);
        assert!(names["x:device:abcdef123456"].contains("[AP abcdef12]"));
    }
}

/// lqos-74t.220: a site-only `libreqos_network` (v2, `native_canonical`, empty
/// compatibility tree) must project its declared site instead of dropping every
/// circuit. Fixtures use the v2 reader shape (`world()` / `circuit()` in
/// `libreqos_network` tests), but with no AP at all.
#[cfg(test)]
mod site_projection_tests {
    use super::{TopologyCompileMode, compile_topology};
    use crate::parse_libreqos_network;
    use serde_json::json;

    fn v2_circuit(id: &str, vni: u32, prefix: &str) -> String {
        format!(
            r#"{{ "id": "{id}", "parent": "demo-lab",
                 "plan": {{ "commit_down_mbps": 10.0, "commit_up_mbps": 5.0, "ceil_down_mbps": 100.0, "ceil_up_mbps": 50.0 }},
                 "match": {{ "vni": {vni}, "prefixes": ["{prefix}"] }} }}"#
        )
    }

    fn site_only_world(site_rate: &str) -> String {
        format!(
            r#"{{
                "schema_version": 2,
                "match": {{ "mode": "vxlan+ip" }},
                "topology": [ {{ "id": "demo-lab", "type": "site", "name": "demo-lab"{site_rate} }} ],
                "circuits": [ {}, {} ]
            }}"#,
            v2_circuit("circuit-a", 14400, "10.1.1.0/24"),
            v2_circuit("circuit-b", 14401, "10.1.2.0/24"),
        )
    }

    fn mixed_site_ap_world() -> String {
        r#"{
            "schema_version": 2,
            "match": { "mode": "vxlan+ip" },
            "topology": [
                { "id": "demo-lab", "type": "site", "name": "Demo Lab",
                  "rate": { "commit_down_mbps": 1000.0, "commit_up_mbps": 900.0, "ceil_down_mbps": 1000.0, "ceil_up_mbps": 900.0 } },
                { "id": "ap-1", "type": "ap", "name": "AP One", "parent": "demo-lab",
                  "rate": { "commit_down_mbps": 100.0, "commit_up_mbps": 50.0, "ceil_down_mbps": 100.0, "ceil_up_mbps": 50.0 } }
            ],
            "circuits": [
                { "id": "c-site", "parent": "demo-lab",
                  "plan": { "commit_down_mbps": 10.0, "commit_up_mbps": 5.0, "ceil_down_mbps": 100.0, "ceil_up_mbps": 50.0 },
                  "match": { "vni": 14400, "prefixes": ["10.1.1.0/24"] } },
                { "id": "c-ap", "parent": "ap-1",
                  "plan": { "commit_down_mbps": 10.0, "commit_up_mbps": 5.0, "ceil_down_mbps": 100.0, "ceil_up_mbps": 50.0 },
                  "match": { "vni": 14401, "prefixes": ["10.1.2.0/24"] } }
            ]
        }"#
        .to_string()
    }

    fn compile_v2(raw: &str, mode: TopologyCompileMode) -> crate::CompiledTopologyBundle {
        let bundle = parse_libreqos_network(raw)
            .expect("valid libreqos_network world")
            .into_imported_bundle("libreqos_network")
            .expect("imported bundle");
        compile_topology(bundle, mode).expect("compile should succeed")
    }

    const RATED_SITE: &str = r#", "rate": { "commit_down_mbps": 1000.0, "commit_up_mbps": 900.0, "ceil_down_mbps": 1000.0, "ceil_up_mbps": 900.0 }"#;

    #[test]
    fn ap_site_projects_a_site_only_network_to_its_declared_site() {
        let compiled = compile_v2(&site_only_world(RATED_SITE), TopologyCompileMode::ApSite);

        let root = compiled
            .compatibility_network_json
            .as_object()
            .expect("compiled ap_site network should be an object");
        assert_eq!(root.len(), 1, "site-only world projects one root group");
        let site = root
            .get("demo-lab")
            .expect("site exported under its own name");
        assert_eq!(site["id"], "demo-lab");
        assert_eq!(site["type"], "Site");
        assert_eq!(
            site["children"].as_object().expect("children object").len(),
            0,
            "a directly-anchored site is a childless group"
        );
        assert_eq!(site["downloadBandwidthMbps"].as_u64(), Some(1000));
        assert_eq!(site["uploadBandwidthMbps"].as_u64(), Some(900));

        let canonical_site = compiled
            .canonical
            .nodes
            .iter()
            .find(|node| node.node_id == "demo-lab")
            .expect("site should survive into canonical");
        assert!(canonical_site.node_kind.eq_ignore_ascii_case("site"));
        assert!(canonical_site.current_parent_node_id.is_none());

        assert_eq!(compiled.shaped_devices.devices.len(), 2);
        for circuit_id in ["circuit-a", "circuit-b"] {
            let device = compiled
                .shaped_devices
                .devices
                .iter()
                .find(|device| device.circuit_id == circuit_id)
                .expect("circuit should be emitted");
            assert_eq!(device.parent_node, "demo-lab");
            assert_eq!(device.parent_node_id.as_deref(), Some("demo-lab"));

            let anchor = compiled
                .circuit_anchors
                .anchors
                .iter()
                .find(|anchor| anchor.circuit_id == circuit_id)
                .expect("circuit should have an anchor");
            assert_eq!(anchor.anchor_node_id, "demo-lab");
        }

        assert!(!root.is_empty());
        assert_eq!(
            compiled.canonical.compatibility_network_json,
            compiled.compatibility_network_json,
            "canonical compat is derived from the same non-empty projection"
        );
    }

    #[test]
    fn ap_site_keeps_ap_children_nested_under_the_real_site() {
        let compiled = compile_v2(&mixed_site_ap_world(), TopologyCompileMode::ApSite);

        let root = compiled
            .compatibility_network_json
            .as_object()
            .expect("compiled ap_site network should be an object");
        assert_eq!(root.len(), 1, "the AP must not become a second root");
        let site = root.get("Demo Lab").expect("site root");
        assert_eq!(site["id"], "demo-lab");
        assert_eq!(site["type"], "Site");
        assert_eq!(site["downloadBandwidthMbps"].as_u64(), Some(1000));
        assert_eq!(site["uploadBandwidthMbps"].as_u64(), Some(900));

        let children = site["children"].as_object().expect("site children");
        assert_eq!(children.len(), 1);
        let ap = children.get("AP One").expect("AP nested under its site");
        assert_eq!(ap["id"], "ap-1");
        assert_eq!(ap["type"], "AP");
        assert_eq!(ap["parent_site"], "Demo Lab");
        assert_eq!(ap["downloadBandwidthMbps"].as_u64(), Some(100));
        assert_eq!(ap["uploadBandwidthMbps"].as_u64(), Some(50));
        assert_eq!(ap["children"].as_object().expect("AP children").len(), 0);

        let site_device = compiled
            .shaped_devices
            .devices
            .iter()
            .find(|device| device.circuit_id == "c-site")
            .expect("site circuit");
        assert_eq!(site_device.parent_node, "Demo Lab");
        assert_eq!(site_device.parent_node_id.as_deref(), Some("demo-lab"));
        let ap_device = compiled
            .shaped_devices
            .devices
            .iter()
            .find(|device| device.circuit_id == "c-ap")
            .expect("AP circuit");
        assert_eq!(ap_device.parent_node, "AP One");
        assert_eq!(ap_device.parent_node_id.as_deref(), Some("ap-1"));

        let canonical_site = compiled
            .canonical
            .nodes
            .iter()
            .find(|node| node.node_id == "demo-lab")
            .expect("site in canonical");
        assert_eq!(
            canonical_site.rate_input.intrinsic_download_mbps,
            Some(1000)
        );
        assert_eq!(canonical_site.rate_input.intrinsic_upload_mbps, Some(900));
    }

    #[test]
    fn ap_site_unrated_site_uses_the_one_mbps_floor() {
        // Existing `site_object` behavior, pinned: an unrated site exports at
        // 1 Mbps. Mitigation for operators is to declare `topology[].rate`
        // (the line below shows the rated form); never derive a ceiling from
        // circuit plans.
        let compiled = compile_v2(&site_only_world(""), TopologyCompileMode::ApSite);
        let site = compiled
            .compatibility_network_json
            .get("demo-lab")
            .expect("site exported");
        assert_eq!(site["downloadBandwidthMbps"].as_u64(), Some(1));
        assert_eq!(site["uploadBandwidthMbps"].as_u64(), Some(1));
    }

    #[test]
    fn ap_only_still_drops_a_site_only_network_characterization() {
        // Characterization only: lqos-74t.220 does NOT change `ap_only`; its
        // AP-only projection still empties a site-only world (separate bead).
        let compiled = compile_v2(&site_only_world(RATED_SITE), TopologyCompileMode::ApOnly);
        assert_eq!(compiled.compatibility_network_json, json!({}));
        assert!(compiled.circuit_anchors.anchors.is_empty());
        assert_eq!(compiled.shaped_devices.devices.len(), 2);
        for device in &compiled.shaped_devices.devices {
            assert!(device.parent_node.is_empty());
            assert!(device.parent_node_id.is_none());
        }
    }
}
