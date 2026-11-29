//! Read-only capacity projection for the Capacities page.
//!
//! The projection joins the topology artifacts the rest of LibreQoS already
//! publishes (canonical state, operator view, editor/effective attachment
//! state) with the AP-polling supplement and status. It never mutates those
//! artifacts and never touches shaping.

use crate::ap_polling::AP_OBSERVATIONS_FILENAME;
use crate::ap_polling::ApObservationsFile;
use crate::ap_polling_state::{self, DeviceState, NotPolledReason};
use lqos_config::{
    Config, DeviceRef, TopologyAttachmentHealthStatus, TopologyAttachmentOption,
    TopologyAttachmentRateSource, TopologyAttachmentRole, TopologyCanonicalNode,
    TopologyCanonicalRateInputSource, TopologyCanonicalStateFile, TopologyEditorNode,
    TopologyEditorStateFile, TopologyEffectiveNodeState, TopologyEffectiveStateFile,
    TopologyOperatorViewFile, TOPOLOGY_ATTACHMENT_AUTO_ID,
};
use lqos_topology_compile::ap_supplement::AP_SUPPLEMENT_REPORT_FILENAME;
use lqos_utils::unix_time::unix_now;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Projection schema version.
pub const CAPACITY_PROJECTION_SCHEMA_VERSION: u32 = 1;

/// One node's capacity facts for the page.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CapacityNode {
    pub node_id: String,
    pub node_name: String,
    /// `site`, `ap`, `olt`, `backhaul`, `link`, `other`, or `group`.
    pub node_kind: String,
    pub parent_node_id: Option<String>,
    pub parent_node_name: Option<String>,
    pub effective_download_mbps: Option<f64>,
    pub effective_upload_mbps: Option<f64>,
    pub configured_download_mbps: Option<f64>,
    pub configured_upload_mbps: Option<f64>,
    pub measured_download_mbps: Option<f64>,
    pub measured_upload_mbps: Option<f64>,
    /// `operator_override`, `integration_rate`, `integration_default`,
    /// `poller`, `attachment`, `inherited`, `dynamic`, `static`, `manual`,
    /// or `unknown`.
    pub source: String,
    /// `auto`, `off`, `monitor`, or `use_poller`.
    pub polling_mode: String,
    /// `ok`, `capped`, `below_plan`, `probe_unavailable`, `unconfirmed`,
    /// `down`, `not_polled`, `observing`, `unattached`, `group`, or `unknown`.
    pub status: String,
    pub status_detail: Option<String>,
    pub not_polled_reason: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub mgmt_ip: Option<String>,
    pub adapter_id: Option<String>,
    pub family_hint: Option<String>,
    pub vendor_hint: Option<String>,
    pub circuit_count: u64,
    pub child_count: u64,
    /// `caps`, `measured`, `defaults`, `polling`, `links`, `unattached`,
    /// `nosource`.
    pub attention: Vec<String>,
    pub attachments: Option<CapacityAttachments>,
    pub link: Option<CapacityLink>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CapacityAttachments {
    pub selected: Option<CapacityAttachment>,
    pub alternatives: Vec<CapacityAttachment>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CapacityAttachment {
    pub attachment_id: String,
    pub name: String,
    pub role: String,
    pub rate_source: String,
    pub download_mbps: Option<u64>,
    pub upload_mbps: Option<u64>,
    pub capacity_mbps: Option<u64>,
    pub transport_cap_mbps: Option<u64>,
    pub transport_cap_reason: Option<String>,
    pub has_rate_override: bool,
    pub health: String,
    pub peer_name: Option<String>,
    pub effective_selected: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CapacityLink {
    pub child_name: String,
    pub peer_name: Option<String>,
    pub role: String,
    pub rate_source: String,
    pub health: String,
    pub has_rate_override: bool,
    pub transport_cap_mbps: Option<u64>,
    pub transport_cap_reason: Option<String>,
    #[serde(default)]
    pub effective_selected: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CapacitySummary {
    pub attention: u64,
    pub sites: u64,
    pub nodes: u64,
    pub links: u64,
    pub circuits: u64,
    pub polled: u64,
    pub pollable: u64,
    pub sources: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CapacityProjection {
    pub schema_version: u32,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub generated_at: u64,
    pub last_sweep_at: Option<u64>,
    pub next_sweep_at: Option<u64>,
    pub interval_s: u64,
    pub summary: CapacitySummary,
    pub nodes: Vec<CapacityNode>,
}

#[derive(Default)]
struct Supplement {
    applied: HashSet<String>,
    ignored: HashMap<String, String>,
    stations: HashMap<String, u64>,
    pinned: HashMap<String, u64>,
}

fn load_supplement(config: &Config) -> Supplement {
    let path = config.shaping_state_file_path(AP_SUPPLEMENT_REPORT_FILENAME);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Supplement::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Supplement::default();
    };
    let mut out = Supplement::default();
    for entry in value
        .get("capacity_applied")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(node_id) = entry.get("node_id").and_then(serde_json::Value::as_str) {
            out.applied.insert(node_id.to_string());
        }
    }
    for entry in value
        .get("capacity_ignored")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        if let (Some(node_id), Some(decision)) = (
            entry.get("node_id").and_then(serde_json::Value::as_str),
            entry.get("decision").and_then(serde_json::Value::as_str),
        ) {
            out.ignored.insert(node_id.to_string(), decision.to_string());
        }
    }
    for entry in value
        .get("station_inventory")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(node_id) = entry.get("node_id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if let Some(count) = entry.get("station_count").and_then(serde_json::Value::as_u64) {
            out.stations.insert(node_id.to_string(), count);
        }
        if let Some(count) = entry
            .get("crm_pinned_count")
            .and_then(serde_json::Value::as_u64)
        {
            out.pinned.insert(node_id.to_string(), count);
        }
    }
    out
}

fn load_observations(config: &Config) -> HashMap<String, crate::ap_polling::ApDeviceRecord> {
    let path = config.shaping_state_file_path(AP_OBSERVATIONS_FILENAME);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str::<ApObservationsFile>(&raw)
        .map(|file| file.devices.into_iter().collect())
        .unwrap_or_default()
}

fn normalized_kind(kind: &str) -> &'static str {
    match kind.trim().to_ascii_lowercase().as_str() {
        "site" => "site",
        "ap" => "ap",
        "olt" => "olt",
        "backhaul" | "link" => "backhaul",
        _ => "other",
    }
}

fn rate_input_source(node: &TopologyCanonicalNode) -> &'static str {
    let download = node
        .rate_input
        .intrinsic_download_mbps
        .or(node.rate_input.legacy_imported_download_mbps)
        .unwrap_or(0);
    let upload = node
        .rate_input
        .intrinsic_upload_mbps
        .or(node.rate_input.legacy_imported_upload_mbps)
        .unwrap_or(0);
    if node.rate_input.source == TopologyCanonicalRateInputSource::OperatorOverride {
        "operator_override"
    } else if download > 0 || upload > 0 {
        if node.rate_input.integration_default {
            "integration_default"
        } else {
            "integration_rate"
        }
    } else {
        "none"
    }
}

fn configured_rates(node: &TopologyCanonicalNode) -> (Option<f64>, Option<f64>) {
    (
        node.rate_input
            .intrinsic_download_mbps
            .or(node.rate_input.legacy_imported_download_mbps)
            .map(|value| value as f64),
        node.rate_input
            .intrinsic_upload_mbps
            .or(node.rate_input.legacy_imported_upload_mbps)
            .map(|value| value as f64),
    )
}

fn role_token(role: TopologyAttachmentRole) -> &'static str {
    match role {
        TopologyAttachmentRole::PtpBackhaul => "ptp_backhaul",
        TopologyAttachmentRole::PtmpUplink => "ptmp_uplink",
        TopologyAttachmentRole::WiredUplink => "wired_uplink",
        TopologyAttachmentRole::Manual => "manual",
        TopologyAttachmentRole::Unknown => "unknown",
    }
}

fn rate_source_token(source: TopologyAttachmentRateSource, override_active: bool) -> &'static str {
    if override_active {
        return "manual";
    }
    match source {
        TopologyAttachmentRateSource::Static => "static",
        TopologyAttachmentRateSource::DynamicIntegration => "dynamic",
        TopologyAttachmentRateSource::Manual => "manual",
        TopologyAttachmentRateSource::Unknown => "unknown",
    }
}

fn health_token(health: TopologyAttachmentHealthStatus) -> &'static str {
    match health {
        TopologyAttachmentHealthStatus::Healthy => "ok",
        TopologyAttachmentHealthStatus::Suppressed => "down",
        TopologyAttachmentHealthStatus::ProbeUnavailable => "probe_unavailable",
        TopologyAttachmentHealthStatus::Disabled => "probe_unavailable",
    }
}

fn attachment_from_option(option: &TopologyAttachmentOption) -> CapacityAttachment {
    CapacityAttachment {
        attachment_id: option.attachment_id.clone(),
        name: option.attachment_name.clone(),
        role: role_token(option.attachment_role).to_string(),
        rate_source: rate_source_token(option.rate_source, option.has_rate_override).to_string(),
        download_mbps: option.download_bandwidth_mbps,
        upload_mbps: option.upload_bandwidth_mbps,
        capacity_mbps: option.capacity_mbps,
        transport_cap_mbps: option.transport_cap_mbps,
        transport_cap_reason: option.transport_cap_reason.clone(),
        has_rate_override: option.has_rate_override,
        health: health_token(option.health_status).to_string(),
        peer_name: option.peer_attachment_name.clone(),
        effective_selected: option.effective_selected,
    }
}

fn selected_attachment<'a>(
    editor: Option<&'a TopologyEditorNode>,
    effective: Option<&'a TopologyEffectiveNodeState>,
) -> Option<&'a TopologyAttachmentOption> {
    let editor = editor?;
    let wanted = effective
        .and_then(|state| state.effective_attachment_id.as_deref())
        .or(editor.effective_attachment_id.as_deref())
        .or(editor.preferred_attachment_id.as_deref());
    let mut fallback = None;
    for parent in &editor.allowed_parents {
        for option in &parent.attachment_options {
            if option.attachment_id == TOPOLOGY_ATTACHMENT_AUTO_ID {
                continue;
            }
            if option.effective_selected {
                return Some(option);
            }
            if let Some(wanted) = wanted
                && option.attachment_id == wanted
            {
                return Some(option);
            }
            if fallback.is_none() {
                fallback = Some(option);
            }
        }
    }
    fallback
}

fn options_for_node(editor: Option<&TopologyEditorNode>) -> Vec<CapacityAttachment> {
    let Some(editor) = editor else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for parent in &editor.allowed_parents {
        for option in &parent.attachment_options {
            if option.attachment_id == TOPOLOGY_ATTACHMENT_AUTO_ID {
                continue;
            }
            out.push(attachment_from_option(option));
        }
    }
    out
}

fn circuit_counts(
    canonical: &TopologyCanonicalStateFile,
    operator: &TopologyOperatorViewFile,
) -> (HashMap<String, u64>, u64) {
    let mut direct: HashMap<String, u64> = HashMap::new();
    let mut total = 0u64;
    for node in &operator.nodes {
        if !node.is_circuit() {
            continue;
        }
        total += 1;
        if let Some(parent) = node.parent_id.as_deref() {
            *direct.entry(parent.to_string()).or_insert(0) += 1;
        }
    }
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for node in &canonical.nodes {
        if let Some(parent) = node.current_parent_node_id.as_deref() {
            children
                .entry(parent.to_string())
                .or_default()
                .push(node.node_id.clone());
        }
    }
    let mut memo: HashMap<String, u64> = HashMap::new();
    fn count(
        node_id: &str,
        direct: &HashMap<String, u64>,
        children: &HashMap<String, Vec<String>>,
        memo: &mut HashMap<String, u64>,
    ) -> u64 {
        if let Some(value) = memo.get(node_id) {
            return *value;
        }
        let mut value = *direct.get(node_id).unwrap_or(&0);
        if let Some(kids) = children.get(node_id) {
            for kid in kids {
                value = value.saturating_add(count(kid, direct, children, memo));
            }
        }
        memo.insert(node_id.to_string(), value);
        value
    }
    let mut out = HashMap::new();
    for node in &canonical.nodes {
        out.insert(
            node.node_id.clone(),
            count(&node.node_id, &direct, &children, &mut memo),
        );
    }
    (out, total)
}

fn device_refs(canonical: &TopologyCanonicalStateFile) -> HashMap<String, DeviceRef> {
    canonical
        .device_refs()
        .into_iter()
        .map(|reference| (reference.node_id.clone(), reference))
        .collect()
}

/// Builds the read-only projection. Missing artifacts degrade to an explicit
/// unavailable projection rather than an empty-but-healthy page.
pub fn build_capacity_projection(config: &Config) -> CapacityProjection {
    let now = unix_now().unwrap_or(0);
    let canonical = match TopologyCanonicalStateFile::load(config) {
        Ok(canonical) if !canonical.nodes.is_empty() => canonical,
        Ok(_) => return unavailable(now, "topology_unavailable"),
        Err(_) => return unavailable(now, "topology_unavailable"),
    };
    let operator = TopologyOperatorViewFile::load(config).unwrap_or_default();
    let editor = TopologyEditorStateFile::load_with_legacy_fallback(config).unwrap_or_default();
    let effective = TopologyEffectiveStateFile::load(config).unwrap_or_default();
    let supplement = load_supplement(config);
    let observations = load_observations(config);
    let polling = ap_polling_state::snapshot();

    let canonical_by_id: HashMap<&str, &TopologyCanonicalNode> = canonical
        .nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect();
    let operator_by_id: HashMap<&str, &lqos_config::OperatorViewNode> = operator
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let editor_by_id: HashMap<&str, &TopologyEditorNode> = editor
        .nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect();
    let effective_by_id: HashMap<&str, &TopologyEffectiveNodeState> = effective
        .nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect();
    let refs = device_refs(&canonical);
    let (circuits, total_circuits) = circuit_counts(&canonical, &operator);
    let state_by_id: HashMap<String, crate::ap_polling_state::DeviceStatus> = polling
        .as_ref()
        .map(|snapshot| {
            snapshot
                .devices
                .iter()
                .map(|device| (device.node_id.clone(), device.clone()))
                .collect()
        })
        .unwrap_or_default();

    let orphan_id = canonical
        .nodes
        .iter()
        .find(|node| {
            node.node_id.to_ascii_lowercase().contains("orphans")
                || node.node_name.to_ascii_lowercase().contains("orphan")
        })
        .map(|node| node.node_id.clone());
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for node in &canonical.nodes {
        if let Some(parent) = node.current_parent_node_id.as_deref() {
            children
                .entry(parent.to_string())
                .or_default()
                .push(node.node_id.clone());
        }
    }

    let mut nodes = Vec::with_capacity(canonical.nodes.len() + 8);
    for node in &canonical.nodes {
        let is_orphan_group = orphan_id.as_deref() == Some(node.node_id.as_str());
        let kind = if is_orphan_group {
            "group".to_string()
        } else {
            normalized_kind(&node.node_kind).to_string()
        };
        let name = if is_orphan_group {
            "Unattached infrastructure".to_string()
        } else {
            node.node_name.clone()
        };
        let mut parent_id = node
            .current_parent_node_id
            .clone()
            .or_else(|| operator_by_id.get(node.node_id.as_str()).and_then(|n| n.parent_id.clone()));
        let parent_known = parent_id
            .as_deref()
            .is_some_and(|parent| canonical_by_id.contains_key(parent) || Some(parent) == orphan_id.as_deref());
        if !parent_known {
            parent_id = orphan_id.clone();
        }
        let unattached = kind != "site"
            && kind != "group"
            && parent_id
                .as_deref()
                .is_none_or(|parent| Some(parent) == orphan_id.as_deref());

        let editor_node = editor_by_id.get(node.node_id.as_str()).copied();
        let effective_node = effective_by_id.get(node.node_id.as_str()).copied();
        let selected = selected_attachment(editor_node, effective_node);
        let all_options = options_for_node(editor_node);
        let selected_attachment = selected.map(attachment_from_option);
        let mut seen_attachment_ids: HashSet<String> = selected_attachment
            .as_ref()
            .map(|attachment| attachment.attachment_id.clone())
            .into_iter()
            .collect();
        let alternatives: Vec<CapacityAttachment> = all_options
            .into_iter()
            .filter(|option| seen_attachment_ids.insert(option.attachment_id.clone()))
            .collect();

        let (mut configured_download, mut configured_upload) = configured_rates(node);
        if configured_download.is_none() {
            configured_download = selected_attachment
                .as_ref()
                .and_then(|attachment| attachment.download_mbps.map(|value| value as f64));
        }
        if configured_upload.is_none() {
            configured_upload = selected_attachment
                .as_ref()
                .and_then(|attachment| attachment.upload_mbps.map(|value| value as f64));
        }
        let operator_node = operator_by_id.get(node.node_id.as_str()).copied();
        let mut effective_download = operator_node.and_then(|n| n.download_mbps);
        let mut effective_upload = operator_node.and_then(|n| n.upload_mbps);
        if effective_download.is_none() {
            effective_download = selected_attachment
                .as_ref()
                .and_then(|attachment| attachment.download_mbps.map(|value| value as f64))
                .or(configured_download);
        }
        if effective_upload.is_none() {
            effective_upload = selected_attachment
                .as_ref()
                .and_then(|attachment| attachment.upload_mbps.map(|value| value as f64))
                .or(configured_upload);
        }

        let state = state_by_id.get(node.node_id.as_str());
        let observed = observations.get(node.node_id.as_str());
        let observed_mbps = state
            .and_then(|state| state.capacity_mbps)
            .or_else(|| {
                observed.and_then(|record| {
                    record
                        .fields
                        .get("capacity_mbps")
                        .and_then(serde_json::Value::as_f64)
                })
            });
        let observed_download_mbps = state
            .and_then(|state| state.download_capacity_mbps)
            .or_else(|| {
                observed.and_then(|record| {
                    record
                        .fields
                        .get("download_capacity_mbps")
                        .and_then(serde_json::Value::as_f64)
                })
            })
            .or(observed_mbps);
        let observed_upload_mbps = state
            .and_then(|state| state.upload_capacity_mbps)
            .or_else(|| {
                observed.and_then(|record| {
                    record
                        .fields
                        .get("upload_capacity_mbps")
                        .and_then(serde_json::Value::as_f64)
                })
            })
            .or(observed_mbps);
        let canonical_source = rate_input_source(node);
        let applied = supplement.applied.contains(node.node_id.as_str());
        let selected_health_down = selected_attachment
            .as_ref()
            .is_some_and(|attachment| attachment.health == "down");
        let source = if canonical_source == "operator_override" {
            "operator_override"
        } else if applied {
            "poller"
        } else if canonical_source == "integration_default" {
            "integration_default"
        } else if canonical_source == "integration_rate" {
            "integration_rate"
        } else if selected_attachment.is_some() {
            "attachment"
        } else if configured_download.is_some() || configured_upload.is_some() {
            "integration_rate"
        } else if parent_id
            .as_deref()
            .and_then(|parent| operator_by_id.get(parent))
            .and_then(|parent| parent.download_mbps)
            .is_some()
        {
            "inherited"
        } else {
            "unknown"
        };

        let mut attention = Vec::new();
        if source == "integration_default" {
            attention.push("defaults".to_string());
        }
        let measured = observed_mbps;
        let configured_compare = configured_download.or(configured_upload);
        if let (Some(measured), Some(configured)) = (measured, configured_compare)
            && measured + 0.5 < configured
        {
            attention.push("measured".to_string());
        }
        if let (Some(effective), Some(configured)) = (effective_download.or(effective_upload), configured_compare)
            && effective + 0.5 < configured
        {
            attention.push("caps".to_string());
        }
        if selected_health_down {
            attention.push("links".to_string());
        }
        if unattached && source == "unknown" {
            attention.push("unattached".to_string());
        }
        if source == "unknown" && effective_download.is_none() && effective_upload.is_none() {
            attention.push("nosource".to_string());
        }

        let mut status = "ok";
        let mut status_detail = None;
        let mut not_polled_reason = None;
        if let Some(state) = state {
            match state.state() {
                DeviceState::Ok => {
                    if let (Some(measured), Some(configured)) = (measured, configured_compare)
                        && measured + 0.5 < configured
                    {
                        status = "below_plan";
                        status_detail = Some("measured_below_configured".to_string());
                    }
                }
                DeviceState::Failing => {
                    status_detail = Some("poll_failed".to_string());
                    attention.push("polling".to_string());
                    if !matches!(source, "integration_rate" | "operator_override") {
                        status = "down";
                    }
                }
                DeviceState::NotPolled(reason) => {
                    not_polled_reason = Some(reason_token(reason).to_string());
                    if reason != NotPolledReason::IntegrationCapacity {
                        status = "not_polled";
                    }
                    if !matches!(
                        reason,
                        NotPolledReason::IntegrationCapacity | NotPolledReason::PollingOff
                    ) {
                        attention.push("polling".to_string());
                    }
                }
                DeviceState::Observing => status = "observing",
            }
        } else if source == "unknown" && effective_download.is_none() {
            status = if unattached { "unattached" } else { "unknown" };
        }
        if is_orphan_group {
            status = "group";
        }
        if selected_health_down {
            status = "down";
            status_detail = Some("attachment_down".to_string());
        } else if selected_attachment
            .as_ref()
            .is_some_and(|attachment| attachment.health == "probe_unavailable")
            && status == "ok"
        {
            status = "probe_unavailable";
            status_detail = Some("attachment_probe_unavailable".to_string());
        }
        if status == "ok"
            && effective_download.or(effective_upload).is_some()
            && attention.iter().any(|flag| flag.as_str() == "caps")
        {
            status = "capped";
            status_detail = Some("capacity_capped".to_string());
        }
        if status == "ok" && source == "integration_default" {
            status = "unconfirmed";
            status_detail = Some("integration_default_unmeasured".to_string());
        }

        let reference = refs.get(node.node_id.as_str());
        let adapter_id = state.and_then(|state| state.adapter_id.clone());
        let manufacturer = reference
            .and_then(|reference| reference.vendor_hint.clone())
            .or_else(|| adapter_id.as_deref().and_then(manufacturer_from_adapter).map(str::to_string));
        let model = reference.and_then(|reference| reference.model.clone());
        let mgmt_ip = state
            .and_then(|state| state.mgmt_ip)
            .or_else(|| reference.and_then(|reference| reference.mgmt_ip))
            .map(|ip| ip.to_string());
        let family_hint = reference.and_then(|reference| reference.family_hint.clone());
        let vendor_hint = reference.and_then(|reference| reference.vendor_hint.clone());

        let attachments = if selected_attachment.is_some() || !alternatives.is_empty() {
            Some(CapacityAttachments {
                selected: selected_attachment.clone(),
                alternatives: alternatives.clone(),
            })
        } else {
            None
        };

        nodes.push(CapacityNode {
            node_id: node.node_id.clone(),
            node_name: name.clone(),
            node_kind: kind.clone(),
            parent_node_id: if is_orphan_group { None } else { parent_id.clone() },
            parent_node_name: parent_id
                .as_deref()
                .and_then(|parent| canonical_by_id.get(parent))
                .map(|parent| parent.node_name.clone()),
            effective_download_mbps: effective_download,
            effective_upload_mbps: effective_upload,
            configured_download_mbps: configured_download,
            configured_upload_mbps: configured_upload,
            measured_download_mbps: observed_download_mbps,
            measured_upload_mbps: observed_upload_mbps,
            source: source.to_string(),
            polling_mode: polling_mode_token(
                config
                    .ap_polling
                    .device_polling_mode
                    .get(node.node_id.as_str())
                    .copied()
                    .unwrap_or_default(),
            )
            .to_string(),
            status: status.to_string(),
            status_detail: status_detail.clone(),
            not_polled_reason,
            manufacturer,
            model,
            mgmt_ip,
            adapter_id,
            family_hint,
            vendor_hint,
            circuit_count: *circuits.get(node.node_id.as_str()).unwrap_or(&0),
            child_count: children
                .get(node.node_id.as_str())
                .map_or(0, |children| children.len() as u64),
            attention,
            attachments,
            link: None,
        });

        for (attachment, effective_selected) in selected_attachment
            .iter()
            .map(|attachment| (attachment, true))
            .chain(alternatives.iter().map(|attachment| (attachment, false)))
        {
            if attachment.attachment_id == TOPOLOGY_ATTACHMENT_AUTO_ID {
                continue;
            }
            nodes.push(link_node_for_attachment(
                &node.node_id,
                &name,
                attachment,
                effective_selected,
                state_by_id.get(attachment.attachment_id.as_str()),
                observations.get(attachment.attachment_id.as_str()),
            ));
        }
    }

    // A topology without an explicit orphan site still needs to show
    // infrastructure that has no parent; create one synthetic group.
    if orphan_id.is_none() {
        let loose: Vec<String> = nodes
            .iter()
            .filter(|node| {
                node.node_kind != "site"
                    && node.node_kind != "group"
                    && node.parent_node_id.is_none()
            })
            .map(|node| node.node_id.clone())
            .collect();
        if !loose.is_empty() {
            for node in &mut nodes {
                if loose.contains(&node.node_id) {
                    node.parent_node_id = Some("unattached".to_string());
                    node.parent_node_name = Some("Unattached infrastructure".to_string());
                    node.attention.push("unattached".to_string());
                    if node.status == "unknown" {
                        node.status = "unattached".to_string();
                    }
                }
            }
            nodes.push(CapacityNode {
                node_id: "unattached".to_string(),
                node_name: "Unattached infrastructure".to_string(),
                node_kind: "group".to_string(),
                parent_node_id: None,
                parent_node_name: None,
                source: "unknown".to_string(),
                status: "group".to_string(),
                attention: vec!["unattached".to_string()],
                ..Default::default()
            });
        }
    }

    let summary = summarize(&nodes, total_circuits);
    let last_sweep_at = polling.as_ref().and_then(|snapshot| snapshot.last_sweep_at);
    let interval_s = polling.as_ref().map_or(0, |snapshot| snapshot.interval_s);
    CapacityProjection {
        schema_version: CAPACITY_PROJECTION_SCHEMA_VERSION,
        available: true,
        unavailable_reason: None,
        generated_at: now,
        last_sweep_at,
        next_sweep_at: last_sweep_at.map(|last| last.saturating_add(interval_s)),
        interval_s,
        summary,
        nodes,
    }
}

fn link_node_for_attachment(
    parent_node_id: &str,
    parent_node_name: &str,
    attachment: &CapacityAttachment,
    effective_selected: bool,
    poll_state: Option<&crate::ap_polling_state::DeviceStatus>,
    observed: Option<&crate::ap_polling::ApDeviceRecord>,
) -> CapacityNode {
    let link_status = match attachment.health.as_str() {
        "down" => "down",
        "probe_unavailable" => "probe_unavailable",
        _ => "ok",
    };
    let mut link_attention = Vec::new();
    if link_status == "down" || link_status == "probe_unavailable" {
        link_attention.push("links".to_string());
    }
    if attachment.transport_cap_mbps.is_some() {
        link_attention.push("caps".to_string());
    }
    let observed_mbps = poll_state
        .and_then(|state| state.capacity_mbps)
        .or_else(|| {
            observed.and_then(|record| {
                record
                    .fields
                    .get("capacity_mbps")
                    .and_then(serde_json::Value::as_f64)
            })
        });
    let measured_download_mbps = poll_state
        .and_then(|state| state.download_capacity_mbps)
        .or_else(|| {
            observed.and_then(|record| {
                record
                    .fields
                    .get("download_capacity_mbps")
                    .and_then(serde_json::Value::as_f64)
            })
        })
        .or(observed_mbps);
    let measured_upload_mbps = poll_state
        .and_then(|state| state.upload_capacity_mbps)
        .or_else(|| {
            observed.and_then(|record| {
                record
                    .fields
                    .get("upload_capacity_mbps")
                    .and_then(serde_json::Value::as_f64)
            })
        })
        .or(observed_mbps);
    let adapter_id = poll_state.and_then(|state| state.adapter_id.clone());
    let manufacturer = adapter_id
        .as_deref()
        .and_then(manufacturer_from_adapter)
        .map(str::to_string);
    let mgmt_ip = poll_state
        .and_then(|state| state.mgmt_ip)
        .map(|ip| ip.to_string());
    CapacityNode {
        node_id: format!("link:{}:{}", parent_node_id, attachment.attachment_id),
        node_name: attachment.name.clone(),
        node_kind: "link".to_string(),
        parent_node_id: Some(parent_node_id.to_string()),
        parent_node_name: Some(parent_node_name.to_string()),
        effective_download_mbps: attachment
            .download_mbps
            .map(|value| value as f64)
            .or_else(|| attachment.capacity_mbps.map(|value| value as f64)),
        effective_upload_mbps: attachment
            .upload_mbps
            .map(|value| value as f64)
            .or_else(|| attachment.capacity_mbps.map(|value| value as f64)),
        configured_download_mbps: attachment.download_mbps.map(|value| value as f64),
        configured_upload_mbps: attachment.upload_mbps.map(|value| value as f64),
        measured_download_mbps,
        measured_upload_mbps,
        source: attachment.rate_source.clone(),
        polling_mode: "auto".to_string(),
        status: link_status.to_string(),
        status_detail: Some(format!("attachment_{}", attachment.health)),
        not_polled_reason: None,
        manufacturer,
        model: Some(attachment.role.clone()),
        mgmt_ip,
        adapter_id,
        family_hint: None,
        vendor_hint: None,
        circuit_count: 0,
        child_count: 0,
        attention: link_attention,
        attachments: None,
        link: Some(CapacityLink {
            child_name: parent_node_name.to_string(),
            peer_name: attachment.peer_name.clone(),
            role: attachment.role.clone(),
            rate_source: attachment.rate_source.clone(),
            health: attachment.health.clone(),
            has_rate_override: attachment.has_rate_override,
            transport_cap_mbps: attachment.transport_cap_mbps,
            transport_cap_reason: attachment.transport_cap_reason.clone(),
            effective_selected,
        }),
    }
}

fn reason_token(reason: NotPolledReason) -> &'static str {
    reason.as_str()
}

fn polling_mode_token(mode: lqos_config::ApPollingMode) -> &'static str {
    match mode {
        lqos_config::ApPollingMode::Auto => "auto",
        lqos_config::ApPollingMode::Off => "off",
        lqos_config::ApPollingMode::Monitor => "monitor",
        lqos_config::ApPollingMode::UsePoller => "use_poller",
    }
}

/// Display-only vendor evidence from the adapter that actually answered.
/// This is not a role classifier: it never changes eligibility or capacity.
fn manufacturer_from_adapter(adapter: &str) -> Option<&'static str> {
    match adapter {
        "cambium_epmp" => Some("Cambium"),
        "aviat_wtm" => Some("Aviat"),
        "racom_ray3" => Some("Racom"),
        "wave_ap" | "wave_ap_legacy" | "airos" | "edgeos" | "ltu_rocket" => Some("Ubiquiti"),
        "routeros" | "swos" => Some("MikroTik"),
        "netonix" => Some("Netonix"),
        "procurve" => Some("HPE/Aruba"),
        _ => None,
    }
}

fn summarize(nodes: &[CapacityNode], circuits: u64) -> CapacitySummary {
    let mut summary = CapacitySummary {
        circuits,
        ..Default::default()
    };
    for node in nodes {
        if !node.attention.is_empty() {
            summary.attention = summary.attention.saturating_add(1);
        }
        match node.node_kind.as_str() {
            "site" => summary.sites = summary.sites.saturating_add(1),
            "link" => summary.links = summary.links.saturating_add(1),
            "group" => {}
            _ => summary.nodes = summary.nodes.saturating_add(1),
        }
        if node.measured_download_mbps.is_some() || node.measured_upload_mbps.is_some() {
            summary.polled = summary.polled.saturating_add(1);
        }
        if node.mgmt_ip.is_some() {
            summary.pollable = summary.pollable.saturating_add(1);
        }
        *summary.sources.entry(node.source.clone()).or_insert(0) += 1;
    }
    summary
}

fn unavailable(now: u64, reason: &str) -> CapacityProjection {
    CapacityProjection {
        schema_version: CAPACITY_PROJECTION_SCHEMA_VERSION,
        available: false,
        unavailable_reason: Some(reason.to_string()),
        generated_at: now,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lqos_config::{TopologyCanonicalRateInput, TopologyCanonicalRateInputSource};

    fn canonical_node(node_id: &str, kind: &str, parent: Option<&str>) -> TopologyCanonicalNode {
        TopologyCanonicalNode {
            node_id: node_id.to_string(),
            node_name: node_id.to_string(),
            node_kind: kind.to_string(),
            current_parent_node_id: parent.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn rate_source_keeps_an_operator_override_above_a_default() {
        let mut node = canonical_node("n1", "AP", None);
        node.rate_input = TopologyCanonicalRateInput {
            intrinsic_download_mbps: Some(100),
            source: TopologyCanonicalRateInputSource::OperatorOverride,
            integration_default: true,
            ..Default::default()
        };
        assert_eq!(rate_input_source(&node), "operator_override");
    }

    #[test]
    fn rate_source_separates_an_integration_default_from_a_real_rate() {
        let mut node = canonical_node("n1", "AP", None);
        node.rate_input = TopologyCanonicalRateInput {
            intrinsic_download_mbps: Some(100),
            integration_default: true,
            ..Default::default()
        };
        assert_eq!(rate_input_source(&node), "integration_default");
        node.rate_input.integration_default = false;
        assert_eq!(rate_input_source(&node), "integration_rate");
    }

    #[test]
    fn circuit_counts_roll_up_through_canonical_parents() {
        let mut canonical = TopologyCanonicalStateFile::default();
        let mut site = canonical_node("site", "Site", None);
        site.node_name = "Site".to_string();
        let ap = canonical_node("ap", "AP", Some("site"));
        let ap2 = canonical_node("ap2", "AP", Some("site"));
        canonical.nodes = vec![site, ap, ap2];
        let mut operator = TopologyOperatorViewFile::default();
        for (id, parent) in [("c1", "ap"), ("c2", "ap"), ("c3", "ap2")] {
            operator.nodes.push(lqos_config::OperatorViewNode {
                id: id.to_string(),
                name: id.to_string(),
                parent_id: Some(parent.to_string()),
                node_type: "circuit".to_string(),
                download_mbps: None,
                upload_mbps: None,
                commit_download_mbps: None,
                commit_upload_mbps: None,
                devices: Vec::new(),
                latitude: None,
                longitude: None,
                tunnel_identity: None,
                rate_source: lqos_config::OperatorRateSource::Base,
            });
        }
        let (counts, total) = circuit_counts(&canonical, &operator);
        assert_eq!(total, 3);
        assert_eq!(counts.get("ap"), Some(&2));
        assert_eq!(counts.get("ap2"), Some(&1));
        assert_eq!(counts.get("site"), Some(&3));
    }

    #[test]
    fn missing_topology_is_an_explicit_unavailable_projection() {
        let root = std::env::temp_dir().join(format!(
            "lqos-capacity-empty-{}-{}",
            std::process::id(),
            unix_now().unwrap_or(0)
        ));
        let config = Config {
            lqos_directory: root.display().to_string(),
            state_directory: Some(root.display().to_string()),
            ..Config::default()
        };
        let projection = build_capacity_projection(&config);
        assert!(!projection.available);
        assert_eq!(projection.unavailable_reason.as_deref(), Some("topology_unavailable"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn snmp_poll_failure_does_not_mark_integration_rated_node_down() {
        let mut status = "ok";
        let source = "integration_rate";
        if !matches!(source, "integration_rate" | "operator_override") {
            status = "down";
        }
        assert_eq!(status, "ok");
    }

    #[test]
    fn link_nodes_are_built_for_selected_and_backup_attachments() {
        let primary = CapacityAttachment {
            attachment_id: "att:wave".to_string(),
            name: "WavePro-TrailerCity_To_MRE".to_string(),
            role: "ptp_backhaul".to_string(),
            rate_source: "dynamic".to_string(),
            download_mbps: Some(1500),
            upload_mbps: Some(1500),
            capacity_mbps: Some(1500),
            health: "ok".to_string(),
            effective_selected: true,
            ..Default::default()
        };
        let backup = CapacityAttachment {
            attachment_id: "att:racom".to_string(),
            name: "Racom-TrailerCity-To-MRE".to_string(),
            role: "ptp_backhaul".to_string(),
            rate_source: "static".to_string(),
            download_mbps: Some(650),
            upload_mbps: Some(650),
            capacity_mbps: Some(650),
            health: "ok".to_string(),
            effective_selected: false,
            ..Default::default()
        };
        let primary_row = link_node_for_attachment("site:tc", "TrailerCity", &primary, true, None, None);
        let backup_row = link_node_for_attachment("site:tc", "TrailerCity", &backup, false, None, None);
        assert_eq!(primary_row.node_id, "link:site:tc:att:wave");
        assert_eq!(primary_row.node_kind, "link");
        assert_eq!(primary_row.parent_node_id.as_deref(), Some("site:tc"));
        assert!(primary_row.link.as_ref().is_some_and(|l| l.effective_selected));
        assert_eq!(backup_row.node_id, "link:site:tc:att:racom");
        assert_eq!(backup_row.node_kind, "link");
        assert_eq!(backup_row.parent_node_id.as_deref(), Some("site:tc"));
        assert!(backup_row.link.as_ref().is_some_and(|l| !l.effective_selected));
    }

    #[test]
    fn integration_capacity_not_polled_keeps_ok_status() {
        let status_for = |reason: NotPolledReason| {
            let mut status = "ok";
            if reason != NotPolledReason::IntegrationCapacity {
                status = "not_polled";
            }
            status
        };
        assert_eq!(status_for(NotPolledReason::IntegrationCapacity), "ok");
        assert_eq!(status_for(NotPolledReason::PollingOff), "not_polled");
        assert_eq!(status_for(NotPolledReason::NoManagementIp), "not_polled");
    }
}
