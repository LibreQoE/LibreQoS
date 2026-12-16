use crate::node_manager::auth::LoginResult;
use crate::node_manager::runtime_onboarding::RuntimeOnboardingState;
use crate::shaping_runtime::ShapingRuntimeStatus;
use axum::Extension;
use axum::body::Bytes;
use axum::http::StatusCode;
use axum::http::header;
use default_net::get_interfaces;
use lqos_config::{
    Config, ConfigShapedDevices, ShapedDevice, TopologyOperatorViewFile, TopologySource,
    TopologySourceConflict, TopologySourceOrigin, UserRole, WebUser, WebUsers,
};
use lqos_utils::hash_to_i64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Cursor, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const COBRAND_FILE_NAME: &str = "cobrand.png";
const COBRAND_DISPLAY_HEIGHT_PX: u64 = 48;
const COBRAND_MAX_DISPLAY_WIDTH_PX: u64 = 176;
const COBRAND_MAX_DECODE_BYTES: usize = 64 * 1024 * 1024;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CobrandUploadValidationError {
    UnsupportedMediaType,
    InvalidPng,
    TooLarge,
    TooWideForSidebar,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct UispSecretState {
    #[serde(default)]
    pub token: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SplynxSecretState {
    #[serde(default)]
    pub api_key: bool,
    #[serde(default)]
    pub api_secret: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct VispSecretState {
    #[serde(default)]
    pub client_secret: bool,
    #[serde(default)]
    pub password: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SonarSecretState {
    #[serde(default)]
    pub sonar_api_key: bool,
    #[serde(default)]
    pub snmp_community: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct WispGateSecretState {
    #[serde(default)]
    pub wispgate_api_token: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ApPollingSecretState {
    #[serde(default)]
    pub community: bool,
    #[serde(default)]
    pub v3_auth_pass: bool,
    #[serde(default)]
    pub v3_priv_pass: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct InfluxDbSecretState {
    #[serde(default)]
    pub token: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct NetzurSecretState {
    #[serde(default)]
    pub api_key: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct IspboxSecretState {
    #[serde(default)]
    pub api_key: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PowercodeSecretState {
    #[serde(default)]
    pub powercode_api_key: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PeerCoordinationSecretState {
    #[serde(default)]
    pub shared_key: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LocalApiSecretState {
    #[serde(default)]
    pub bearer_token: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ConfigSecretState {
    #[serde(default)]
    pub uisp_integration: UispSecretState,
    #[serde(default)]
    pub splynx_integration: SplynxSecretState,
    #[serde(default)]
    pub visp_integration: VispSecretState,
    #[serde(default)]
    pub sonar_integration: SonarSecretState,
    #[serde(default)]
    pub netzur_integration: NetzurSecretState,
    #[serde(default)]
    pub ispbox_integration: IspboxSecretState,
    #[serde(default)]
    pub powercode_integration: PowercodeSecretState,
    #[serde(default)]
    pub peer_coordination: PeerCoordinationSecretState,
    #[serde(default)]
    pub local_api: LocalApiSecretState,
    #[serde(default)]
    pub wispgate_integration: WispGateSecretState,
    #[serde(default)]
    pub ap_polling: ApPollingSecretState,
    #[serde(default)]
    pub influxdb: InfluxDbSecretState,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct UispSecretClearRequest {
    #[serde(default)]
    pub token: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SplynxSecretClearRequest {
    #[serde(default)]
    pub api_key: bool,
    #[serde(default)]
    pub api_secret: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct VispSecretClearRequest {
    #[serde(default)]
    pub client_secret: bool,
    #[serde(default)]
    pub password: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SonarSecretClearRequest {
    #[serde(default)]
    pub sonar_api_key: bool,
    #[serde(default)]
    pub snmp_community: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct WispGateSecretClearRequest {
    #[serde(default)]
    pub wispgate_api_token: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ApPollingSecretClearRequest {
    #[serde(default)]
    pub community: bool,
    #[serde(default)]
    pub v3_auth_pass: bool,
    #[serde(default)]
    pub v3_priv_pass: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct InfluxDbSecretClearRequest {
    #[serde(default)]
    pub token: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct NetzurSecretClearRequest {
    #[serde(default)]
    pub api_key: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct IspboxSecretClearRequest {
    #[serde(default)]
    pub api_key: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PowercodeSecretClearRequest {
    #[serde(default)]
    pub powercode_api_key: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PeerCoordinationSecretClearRequest {
    #[serde(default)]
    pub shared_key: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ConfigSecretClearRequest {
    #[serde(default)]
    pub uisp_integration: UispSecretClearRequest,
    #[serde(default)]
    pub splynx_integration: SplynxSecretClearRequest,
    #[serde(default)]
    pub visp_integration: VispSecretClearRequest,
    #[serde(default)]
    pub sonar_integration: SonarSecretClearRequest,
    #[serde(default)]
    pub netzur_integration: NetzurSecretClearRequest,
    #[serde(default)]
    pub ispbox_integration: IspboxSecretClearRequest,
    #[serde(default)]
    pub powercode_integration: PowercodeSecretClearRequest,
    #[serde(default)]
    pub peer_coordination: PeerCoordinationSecretClearRequest,
    #[serde(default)]
    pub wispgate_integration: WispGateSecretClearRequest,
    #[serde(default)]
    pub ap_polling: ApPollingSecretClearRequest,
    #[serde(default)]
    pub influxdb: InfluxDbSecretClearRequest,
}

/// One dataplane port as the bridge sees it: the effective BDF from the bridge's
/// env files (systemd order, `lqos_config::bridge_env`) and the PCI function's
/// current driver. Read-only facts for the interface page (card #224 #1/#2).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct DataplanePortView {
    /// `WAN` or `LAN`.
    pub role: String,
    /// The PCI address (BDF).
    pub bdf: String,
    /// The current kernel/DPDK driver, if any.
    pub driver: Option<String>,
    /// Whether the port is held by a DPDK driver.
    pub bound_to_dpdk: bool,
    /// lqos-74t.207.2: the operator's name for this port (`[port_aliases]`).
    #[serde(default)]
    pub alias: Option<String>,
    /// NIC vendor from `pci.ids` (or the hex vendor id when unknown).
    #[serde(default)]
    pub vendor: Option<String>,
    /// NIC model from `pci.ids` (or the hex device id when unknown).
    #[serde(default)]
    pub model: Option<String>,
    /// Link carrier up, from the bridge's last health report (`None` when the
    /// bridge has not reported this port).
    #[serde(default)]
    pub link_up: Option<bool>,
    /// DPDK's link text, e.g. "Link up at 10000 Mbps FDX Autoneg".
    #[serde(default)]
    pub link_text: Option<String>,
    /// The port's own MAC address.
    #[serde(default)]
    pub mac: Option<String>,
    /// lqos-74t.205 (W6): 0-based transparent wire index in multi-wire mode.
    #[serde(default)]
    pub wire_index: Option<u16>,
    /// lqos-74t.205 (W6): partner DPDK port id on the opposite side of this wire.
    #[serde(default)]
    pub partner_port_id: Option<u16>,
    /// lqos-74t.205 (L3): packets dropped because the wire's partner was down.
    #[serde(default)]
    pub wire_down_drops: u64,
}

/// The bridge's last reported link state for `bdf` (matched on the ethdev
/// name, which is the PCI address for a PCI port).
fn bridge_port_health(bdf: &str) -> Option<analytics_ipc::PortHealth> {
    let status = crate::bridge_supervisor::bridge_health_status();
    let report = status.as_ref().as_ref()?.report.as_ref()?;
    report
        .ports
        .iter()
        .find(|port| port.name.eq_ignore_ascii_case(bdf))
        .cloned()
}

/// The `pci.ids` locations shipped by `hwdata` / `pciutils` on Debian/Ubuntu.
const PCI_IDS_PATHS: [&str; 2] = ["/usr/share/misc/pci.ids", "/usr/share/hwdata/pci.ids"];

/// Reads a sysfs PCI id file (`0x8086`) as four lowercase hex digits.
fn sysfs_pci_id(bdf: &str, file: &str) -> Option<String> {
    let raw = std::fs::read_to_string(format!("/sys/bus/pci/devices/{bdf}/{file}")).ok()?;
    let id = raw.trim().trim_start_matches("0x").to_ascii_lowercase();
    (id.len() == 4 && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

/// Vendor and device names for `vendor:device` from a `pci.ids` text. Vendor
/// lines start in column 0 (`8086  Intel Corporation`); device lines under
/// it start with one tab (`\t1572  Ethernet Controller X710 for 10GbE SFP+`).
fn pci_ids_lookup(text: &str, vendor: &str, device: &str) -> (Option<String>, Option<String>) {
    let mut vendor_name = None;
    let mut in_vendor = false;
    for line in text.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            if in_vendor {
                break;
            }
            // `C xx  class` starts the class section; vendors end there.
            if line.starts_with("C ") {
                break;
            }
            if let Some(name) = line.strip_prefix(vendor).and_then(|rest| rest.strip_prefix("  ")) {
                vendor_name = Some(name.trim().to_string());
                in_vendor = true;
            }
            continue;
        }
        if in_vendor
            && !line.starts_with("\t\t")
            && let Some(name) = line[1..]
                .strip_prefix(device)
                .and_then(|rest| rest.strip_prefix("  "))
        {
            return (vendor_name, Some(name.trim().to_string()));
        }
    }
    (vendor_name, None)
}

/// The NIC vendor and model for `bdf`, falling back to the hex ids.
fn nic_identity(bdf: &str) -> (Option<String>, Option<String>) {
    let (Some(vendor), Some(device)) = (sysfs_pci_id(bdf, "vendor"), sysfs_pci_id(bdf, "device"))
    else {
        return (None, None);
    };
    let text = PCI_IDS_PATHS
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    let (vendor_name, model_name) = pci_ids_lookup(&text, &vendor, &device);
    (
        Some(vendor_name.unwrap_or_else(|| format!("PCI vendor {vendor}"))),
        Some(model_name.unwrap_or_else(|| format!("device {device}"))),
    )
}

/// The effective dataplane ports, WAN then LAN (or all `2*N` transparent wire
/// ports when `LQOS_DPDK_WIRE_BDFS` is set). A single-interface box records
/// the same BDF in both keys; it is listed once.
fn dataplane_ports(config: &Config) -> Vec<DataplanePortView> {
    let mut role_bdfs: Vec<(String, String, Option<u16>)> = Vec::new();
    if let Some(raw_wires) = lqos_config::bridge_env::bridge_env_value("LQOS_DPDK_WIRE_BDFS") {
        for (idx, entry) in raw_wires.split(',').enumerate() {
            if let Some((wan, lan)) = entry.trim().split_once('/') {
                let wan = wan.trim();
                let lan = lan.trim();
                if !wan.is_empty() && !lan.is_empty() {
                    let wire_idx = Some(idx as u16);
                    role_bdfs.push((format!("Wire {idx} WAN"), wan.to_string(), wire_idx));
                    role_bdfs.push((format!("Wire {idx} LAN"), lan.to_string(), wire_idx));
                }
            }
        }
    }
    if role_bdfs.is_empty() {
        for (role, key) in [("WAN", "LQOS_DPDK_WAN_BDF"), ("LAN", "LQOS_DPDK_LAN_BDF")] {
            if let Some(bdf) = lqos_config::bridge_env::bridge_env_value(key) {
                role_bdfs.push((role.to_string(), bdf, None));
            }
        }
    }
    let mut ports: Vec<DataplanePortView> = Vec::new();
    for (role, bdf, fallback_wire_index) in role_bdfs {
        if ports.iter().any(|p| p.bdf.eq_ignore_ascii_case(&bdf)) {
            continue;
        }
        let driver = std::fs::read_link(format!("/sys/bus/pci/devices/{bdf}/driver"))
            .ok()
            .and_then(|target| target.file_name().map(|n| n.to_string_lossy().into_owned()));
        let bound_to_dpdk = driver
            .as_deref()
            .is_some_and(|d| matches!(d, "vfio-pci" | "uio_pci_generic" | "igb_uio"));
        let alias = lqos_config::port_alias(&config.port_aliases, &bdf).map(str::to_string);
        let (vendor, model) = nic_identity(&bdf);
        let health = bridge_port_health(&bdf);
        ports.push(DataplanePortView {
            role,
            bdf,
            driver,
            bound_to_dpdk,
            alias,
            vendor,
            model,
            link_up: health.as_ref().map(|port| port.link_up),
            link_text: health.as_ref().map(|port| port.link_text.clone()),
            mac: health.as_ref().and_then(|port| port.mac.clone()),
            wire_index: health
                .as_ref()
                .and_then(|port| port.wire_index)
                .or(fallback_wire_index),
            partner_port_id: health.as_ref().and_then(|port| port.partner_port_id),
            wire_down_drops: health.as_ref().map_or(0, |port| port.wire_down_drops),
        });
    }
    ports
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ConfigView {
    pub config: Config,
    #[serde(default)]
    pub secret_state: ConfigSecretState,
    #[serde(default)]
    pub shaping_status: ShapingRuntimeStatus,
    /// 150 watcher status; 151 PR3 consumes this producer (one type).
    #[serde(default)]
    pub libreqos_network_status: crate::libreqos_network_ingest::LibreqosNetworkIngestStatus,
    /// The bridge's effective WAN/LAN ports for the read-only interface page.
    #[serde(default)]
    pub dataplane_ports: Vec<DataplanePortView>,
    #[serde(default)]
    pub runtime_onboarding: RuntimeOnboardingState,
    /// 151 source status. A source conflict is degraded state, not a load error.
    #[serde(default)]
    pub topology_source: Option<TopologySource>,
    #[serde(default)]
    pub topology_source_label: Option<String>,
    #[serde(default)]
    pub topology_source_origin: TopologySourceOrigin,
    #[serde(default)]
    pub topology_source_conflict: Option<TopologySourceConflict>,
    /// The server's authoritative read-only lock for the generic Network /
    /// Devices editors. The JS uses the presence of this string; the text is
    /// the operator-facing reason (legacy, integration, drop, conflict, or no
    /// source selected).
    #[serde(default)]
    pub topology_editor_lock: Option<String>,
    /// Integration sources: the scheduler's last import time. The manual
    /// `shaped_devices` producer has no scheduler status, so this stays null;
    /// for `libreqos_network`, the 150-owned `libreqos_network_status` block is
    /// the projection (accepted/reject times and reason).
    #[serde(default)]
    pub topology_source_last_update: Option<u64>,
    #[serde(default)]
    pub topology_source_last_result: Option<String>,
    #[serde(default)]
    pub topology_source_reject_reason: Option<String>,
}

pub fn admin_check_data(login: LoginResult) -> bool {
    matches!(login, LoginResult::Admin)
}

fn has_secret(value: &str) -> bool {
    !value.trim().is_empty()
}

fn redact_string_secret(value: &mut String) -> bool {
    let configured = has_secret(value);
    value.clear();
    configured
}

fn redact_optional_string_secret(value: &mut Option<String>) -> bool {
    let configured = value.as_deref().is_some_and(has_secret);
    *value = None;
    configured
}

fn redact_config_secrets(config: &mut Config) -> ConfigSecretState {
    let mut secret_state = ConfigSecretState::default();

    secret_state.uisp_integration.token = redact_string_secret(&mut config.uisp_integration.token);
    secret_state.splynx_integration.api_key =
        redact_string_secret(&mut config.splynx_integration.api_key);
    secret_state.splynx_integration.api_secret =
        redact_string_secret(&mut config.splynx_integration.api_secret);
    secret_state.sonar_integration.sonar_api_key =
        redact_string_secret(&mut config.sonar_integration.sonar_api_key);
    secret_state.sonar_integration.snmp_community =
        redact_string_secret(&mut config.sonar_integration.snmp_community);
    secret_state.ap_polling.community = redact_string_secret(&mut config.ap_polling.community);
    secret_state.ap_polling.v3_auth_pass =
        redact_string_secret(&mut config.ap_polling.v3_auth_pass);
    secret_state.ap_polling.v3_priv_pass =
        redact_string_secret(&mut config.ap_polling.v3_priv_pass);
    secret_state.powercode_integration.powercode_api_key =
        redact_string_secret(&mut config.powercode_integration.powercode_api_key);
    secret_state.peer_coordination.shared_key =
        redact_string_secret(&mut config.peer_coordination.shared_key);
    secret_state.local_api.bearer_token =
        redact_optional_string_secret(&mut config.local_api.bearer_token);
    for key in &mut config.local_api.keys {
        key.token_sha256.clear();
    }

    if let Some(netzur) = config.netzur_integration.as_mut() {
        secret_state.netzur_integration.api_key = redact_string_secret(&mut netzur.api_key);
    }

    if let Some(ispbox) = config.ispbox_integration.as_mut() {
        secret_state.ispbox_integration.api_key = redact_string_secret(&mut ispbox.api_key);
    }

    if let Some(visp) = config.visp_integration.as_mut() {
        secret_state.visp_integration.client_secret = redact_string_secret(&mut visp.client_secret);
        secret_state.visp_integration.password = redact_string_secret(&mut visp.password);
    }

    if let Some(wispgate) = config.wispgate_integration.as_mut() {
        secret_state.wispgate_integration.wispgate_api_token =
            redact_string_secret(&mut wispgate.wispgate_api_token);
    }

    if let Some(influxdb) = config.influxdb.as_mut() {
        secret_state.influxdb.token = redact_string_secret(&mut influxdb.token);
    }

    secret_state
}

/// Merges the secrets of an optional config section: a section the browser
/// left out keeps the stored one, and a blank secret keeps the stored value
/// unless the operator asked to clear it.
fn merge_optional_section_secrets<T: Clone>(
    existing: Option<&T>,
    incoming: &mut Option<T>,
    merge: impl Fn(&mut T, Option<&T>),
) {
    match (existing, incoming.as_mut()) {
        (Some(existing_section), Some(incoming_section)) => {
            merge(incoming_section, Some(existing_section));
        }
        (Some(existing_section), None) => {
            let mut restored = existing_section.clone();
            merge(&mut restored, Some(existing_section));
            *incoming = Some(restored);
        }
        (None, Some(incoming_section)) => merge(incoming_section, None),
        (None, None) => {}
    }
}

fn merge_string_secret(incoming: &mut String, existing: &str, clear: bool) {
    if clear {
        incoming.clear();
    } else if incoming.trim().is_empty() {
        *incoming = existing.to_string();
    }
}

fn apply_secret_updates(
    existing: &Config,
    incoming: &mut Config,
    clear_secrets: &ConfigSecretClearRequest,
) {
    merge_string_secret(
        &mut incoming.uisp_integration.token,
        &existing.uisp_integration.token,
        clear_secrets.uisp_integration.token,
    );
    merge_string_secret(
        &mut incoming.splynx_integration.api_key,
        &existing.splynx_integration.api_key,
        clear_secrets.splynx_integration.api_key,
    );
    merge_string_secret(
        &mut incoming.splynx_integration.api_secret,
        &existing.splynx_integration.api_secret,
        clear_secrets.splynx_integration.api_secret,
    );
    merge_string_secret(
        &mut incoming.sonar_integration.sonar_api_key,
        &existing.sonar_integration.sonar_api_key,
        clear_secrets.sonar_integration.sonar_api_key,
    );
    merge_string_secret(
        &mut incoming.powercode_integration.powercode_api_key,
        &existing.powercode_integration.powercode_api_key,
        clear_secrets.powercode_integration.powercode_api_key,
    );
    merge_string_secret(
        &mut incoming.peer_coordination.shared_key,
        &existing.peer_coordination.shared_key,
        clear_secrets.peer_coordination.shared_key,
    );
    merge_string_secret(
        &mut incoming.sonar_integration.snmp_community,
        &existing.sonar_integration.snmp_community,
        clear_secrets.sonar_integration.snmp_community,
    );
    merge_string_secret(
        &mut incoming.ap_polling.community,
        &existing.ap_polling.community,
        clear_secrets.ap_polling.community,
    );
    merge_string_secret(
        &mut incoming.ap_polling.v3_auth_pass,
        &existing.ap_polling.v3_auth_pass,
        clear_secrets.ap_polling.v3_auth_pass,
    );
    merge_string_secret(
        &mut incoming.ap_polling.v3_priv_pass,
        &existing.ap_polling.v3_priv_pass,
        clear_secrets.ap_polling.v3_priv_pass,
    );
    let wispgate_clear = clear_secrets.wispgate_integration.wispgate_api_token;
    merge_optional_section_secrets(
        existing.wispgate_integration.as_ref(),
        &mut incoming.wispgate_integration,
        |incoming_section, existing_section| {
            merge_string_secret(
                &mut incoming_section.wispgate_api_token,
                existing_section.map_or("", |section| section.wispgate_api_token.as_str()),
                wispgate_clear,
            );
        },
    );
    let ispbox_clear = clear_secrets.ispbox_integration.api_key;
    merge_optional_section_secrets(
        existing.ispbox_integration.as_ref(),
        &mut incoming.ispbox_integration,
        |incoming_section, existing_section| {
            merge_string_secret(
                &mut incoming_section.api_key,
                existing_section.map_or("", |section| section.api_key.as_str()),
                ispbox_clear,
            );
        },
    );
    let influxdb_clear = clear_secrets.influxdb.token;
    merge_optional_section_secrets(
        existing.influxdb.as_ref(),
        &mut incoming.influxdb,
        |incoming_section, existing_section| {
            merge_string_secret(
                &mut incoming_section.token,
                existing_section.map_or("", |section| section.token.as_str()),
                influxdb_clear,
            );
        },
    );
    // Local API credentials are authoritative server state and may only be
    // changed by dedicated key-management requests.
    incoming.local_api = existing.local_api.clone();

    match (
        existing.netzur_integration.as_ref(),
        incoming.netzur_integration.as_mut(),
    ) {
        (Some(existing_netzur), Some(incoming_netzur)) => {
            merge_string_secret(
                &mut incoming_netzur.api_key,
                &existing_netzur.api_key,
                clear_secrets.netzur_integration.api_key,
            );
        }
        (Some(existing_netzur), None) => {
            incoming.netzur_integration = Some(existing_netzur.clone());
            if let Some(incoming_netzur) = incoming.netzur_integration.as_mut() {
                merge_string_secret(
                    &mut incoming_netzur.api_key,
                    &existing_netzur.api_key,
                    clear_secrets.netzur_integration.api_key,
                );
            }
        }
        (None, Some(incoming_netzur)) => {
            if clear_secrets.netzur_integration.api_key {
                incoming_netzur.api_key.clear();
            }
        }
        (None, None) => {}
    }

    match (
        existing.visp_integration.as_ref(),
        incoming.visp_integration.as_mut(),
    ) {
        (Some(existing_visp), Some(incoming_visp)) => {
            merge_string_secret(
                &mut incoming_visp.client_secret,
                &existing_visp.client_secret,
                clear_secrets.visp_integration.client_secret,
            );
            merge_string_secret(
                &mut incoming_visp.password,
                &existing_visp.password,
                clear_secrets.visp_integration.password,
            );
        }
        (Some(existing_visp), None) => {
            incoming.visp_integration = Some(existing_visp.clone());
            if let Some(incoming_visp) = incoming.visp_integration.as_mut() {
                merge_string_secret(
                    &mut incoming_visp.client_secret,
                    &existing_visp.client_secret,
                    clear_secrets.visp_integration.client_secret,
                );
                merge_string_secret(
                    &mut incoming_visp.password,
                    &existing_visp.password,
                    clear_secrets.visp_integration.password,
                );
            }
        }
        (None, Some(incoming_visp)) => {
            if clear_secrets.visp_integration.client_secret {
                incoming_visp.client_secret.clear();
            }
            if clear_secrets.visp_integration.password {
                incoming_visp.password.clear();
            }
        }
        (None, None) => {}
    }
}

fn topology_source_view(
    config: &Config,
) -> (
    Option<TopologySource>,
    Option<String>,
    TopologySourceOrigin,
    Option<TopologySourceConflict>,
) {
    (
        config.topology.source,
        config.topology_source_label().map(str::to_string),
        config.topology_source_runtime.origin,
        config.topology_source_runtime.conflict.clone(),
    )
}

pub fn get_config_data(login: LoginResult) -> Result<ConfigView, StatusCode> {
    if login != LoginResult::Admin {
        return Err(StatusCode::FORBIDDEN);
    }
    lqos_config::load_config()
        .map(|config| {
            let mut config = (*config).clone();
            let secret_state = redact_config_secrets(&mut config);
            let (
                topology_source,
                topology_source_label,
                topology_source_origin,
                topology_source_conflict,
            ) = topology_source_view(&config);
            let topology_editor_lock = topology_lock_message_for_config(&config);
            let scheduler_status =
                crate::node_manager::local_api::scheduler::scheduler_status_data();
            let (
                topology_source_last_update,
                topology_source_last_result,
                topology_source_reject_reason,
            ) = if topology_source.is_some_and(|source| source.is_integration()) {
                (
                    scheduler_status.last_import_at,
                    scheduler_status
                        .last_import_ok
                        .map(|ok| if ok { "ok".to_string() } else { "error".to_string() }),
                    scheduler_status.integration_error_detail.clone(),
                )
            } else {
                // The scheduler does not poll file sources; the 150 ingest
                // status (when present) carries the libreqos_network detail.
                (None, None, None)
            };
            ConfigView {
                shaping_status: crate::shaping_runtime::get_status(),
                libreqos_network_status: crate::libreqos_network_ingest::get_status(),
                dataplane_ports: dataplane_ports(&config),
                runtime_onboarding:
                    crate::node_manager::runtime_onboarding::runtime_onboarding_state(),
                config,
                secret_state,
                topology_source,
                topology_source_label,
                topology_source_origin,
                topology_source_conflict,
                topology_editor_lock,
                topology_source_last_update,
                topology_source_last_result,
                topology_source_reject_reason,
            }
        })
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn cobrand_path(config: &Config) -> PathBuf {
    Path::new(&config.lqos_directory)
        .join("bin")
        .join("static2")
        .join(COBRAND_FILE_NAME)
}

fn validate_cobrand_upload(
    content_type: Option<&str>,
    body: &[u8],
) -> Result<(), CobrandUploadValidationError> {
    if content_type != Some("image/png") {
        return Err(CobrandUploadValidationError::UnsupportedMediaType);
    }
    inspect_png(body)?;
    Ok(())
}

fn inspect_png(body: &[u8]) -> Result<(u32, u32), CobrandUploadValidationError> {
    if body.len() < PNG_SIGNATURE.len() || &body[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
        return Err(CobrandUploadValidationError::InvalidPng);
    }

    let decoder = png::Decoder::new(Cursor::new(body));
    let Ok(mut reader) = decoder.read_info() else {
        return Err(CobrandUploadValidationError::InvalidPng);
    };
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    let output_buffer_size = reader.output_buffer_size();
    if output_buffer_size > COBRAND_MAX_DECODE_BYTES {
        return Err(CobrandUploadValidationError::TooLarge);
    }
    if rendered_cobrand_width_exceeds_sidebar(width, height) {
        return Err(CobrandUploadValidationError::TooWideForSidebar);
    }
    let mut output = vec![0; output_buffer_size];
    reader
        .next_frame(&mut output)
        .map_err(|_| CobrandUploadValidationError::InvalidPng)?;
    Ok((width, height))
}

fn rendered_cobrand_width_exceeds_sidebar(width: u32, height: u32) -> bool {
    u64::from(width) * COBRAND_DISPLAY_HEIGHT_PX > u64::from(height) * COBRAND_MAX_DISPLAY_WIDTH_PX
}

fn persist_cobrand_png(body: &[u8]) -> Result<(), StatusCode> {
    let config = lqos_config::load_config().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let target_path = cobrand_path(config.as_ref());
    let Some(parent_dir) = target_path.parent() else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    std::fs::create_dir_all(parent_dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let temp_root = parent_dir.parent().unwrap_or(parent_dir).join(".tmp");
    std::fs::create_dir_all(&temp_root).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut temp_path = None;
    for attempt in 0..32 {
        let unique_suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let candidate = temp_root.join(format!(
            "cobrand-upload-{}-{unique_suffix}-{attempt}.png",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if file.write_all(body).is_err() {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
                temp_path = Some(candidate);
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }
    let Some(temp_path) = temp_path else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    std::fs::rename(&temp_path, &target_path).map_err(|_| {
        let _ = std::fs::remove_file(&temp_path);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(())
}

pub async fn upload_cobrand(
    Extension(login): Extension<LoginResult>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Result<StatusCode, (StatusCode, &'static str)> {
    if login != LoginResult::Admin {
        return Err((StatusCode::FORBIDDEN, "Administrator access is required."));
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    validate_cobrand_upload(content_type, &body).map_err(|error| match error {
        CobrandUploadValidationError::UnsupportedMediaType => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Cobrand uploads must use Content-Type image/png.",
        ),
        CobrandUploadValidationError::InvalidPng => {
            (StatusCode::BAD_REQUEST, "Uploaded file is not a valid PNG.")
        }
        CobrandUploadValidationError::TooLarge => (
            StatusCode::BAD_REQUEST,
            "Cobrand image is too large to validate safely.",
        ),
        CobrandUploadValidationError::TooWideForSidebar => (
            StatusCode::BAD_REQUEST,
            "Cobrand image is too wide for the sidebar at 48px tall. Keep the rendered width at or below 176px.",
        ),
    })?;
    persist_cobrand_png(&body).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unable to save cobrand.png.",
        )
    })?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn list_nics_data(login: LoginResult) -> Result<Vec<(String, String, String)>, StatusCode> {
    if login != LoginResult::Admin {
        return Err(StatusCode::FORBIDDEN);
    }

    // Some systems can report the same interface more than once. The UI keys
    // off interface name, so dedupe by name here before returning results.
    let mut deduped: BTreeMap<String, (String, String)> = BTreeMap::new();
    for eth in get_interfaces() {
        let mac = eth
            .mac_addr
            .map(|m| m.to_string())
            .unwrap_or_else(String::new);
        let if_type = format!("{:?}", eth.if_type);

        deduped
            .entry(eth.name)
            .and_modify(|(existing_type, existing_mac)| {
                if existing_mac.is_empty() && !mac.is_empty() {
                    *existing_mac = mac.clone();
                }
                if existing_type == "Unknown" && if_type != "Unknown" {
                    *existing_type = if_type.clone();
                }
            })
            .or_insert((if_type, mac));
    }

    let result = deduped
        .into_iter()
        .map(|(name, (if_type, mac))| (name, if_type, mac))
        .collect();
    Ok(result)
}

/// The effective editor/display tree is a name-keyed map of sites/APs. The
/// operator view is a flat id-keyed list that also carries circuit nodes;
/// convert the sites/APs into the dict shape. The legacy `network.json` is an
/// ingest-only format and is deliberately not rendered here: one effective
/// tree keeps the layout, the Parent Node display, and the runtime aligned.
fn operator_view_to_editor_tree(view: &TopologyOperatorViewFile) -> Value {
    #[derive(Default)]
    struct EditorNode {
        download_mbps: f64,
        upload_mbps: f64,
        children: BTreeMap<String, EditorNode>,
    }

    struct SourceNode {
        parent_id: Option<String>,
        name: String,
        download_mbps: f64,
        upload_mbps: f64,
    }

    let mut nodes: BTreeMap<String, SourceNode> = BTreeMap::new();
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    for node in &view.nodes {
        if node.node_type.eq_ignore_ascii_case("circuit") {
            continue;
        }
        let base_name = node.name.trim();
        if node.id.trim().is_empty() || base_name.is_empty() {
            continue;
        }
        // The operator view normally carries globally unique display names;
        // keep the legacy name-keyed map safe for a hand-edited/ambiguous file
        // by deterministically suffixing the second claim with the node id.
        let mut name = base_name.to_string();
        if !used_names.insert(name.clone()) {
            name = format!("{base_name} ({})", node.id);
            used_names.insert(name.clone());
        }
        nodes.insert(
            node.id.clone(),
            SourceNode {
                parent_id: node
                    .parent_id
                    .clone()
                    .filter(|parent| !parent.trim().is_empty()),
                name,
                download_mbps: node.download_mbps.unwrap_or(0.0),
                upload_mbps: node.upload_mbps.unwrap_or(0.0),
            },
        );
    }

    let mut children_by_parent: BTreeMap<Option<String>, Vec<String>> = BTreeMap::new();
    for (id, node) in &nodes {
        let parent = node
            .parent_id
            .clone()
            .filter(|parent| nodes.contains_key(parent));
        children_by_parent.entry(parent).or_default().push(id.clone());
    }

    fn build(
        id: &str,
        nodes: &BTreeMap<String, SourceNode>,
        children_by_parent: &BTreeMap<Option<String>, Vec<String>>,
        seen: &mut BTreeSet<String>,
    ) -> Option<(String, EditorNode)> {
        if !seen.insert(id.to_string()) {
            return None;
        }
        let node = nodes.get(id)?;
        let mut editor = EditorNode {
            download_mbps: node.download_mbps,
            upload_mbps: node.upload_mbps,
            children: BTreeMap::new(),
        };
        if let Some(children) = children_by_parent.get(&Some(id.to_string())) {
            for child_id in children {
                if let Some((child_name, child)) =
                    build(child_id, nodes, children_by_parent, seen)
                {
                    editor.children.insert(child_name, child);
                }
            }
        }
        Some((node.name.clone(), editor))
    }

    fn to_value(node: &EditorNode) -> Value {
        let mut map = Map::new();
        map.insert(
            "downloadBandwidthMbps".to_string(),
            json!(node.download_mbps),
        );
        map.insert("uploadBandwidthMbps".to_string(), json!(node.upload_mbps));
        let mut children = Map::new();
        for (name, child) in &node.children {
            children.insert(name.clone(), to_value(child));
        }
        map.insert("children".to_string(), Value::Object(children));
        Value::Object(map)
    }

    let mut roots: BTreeMap<String, EditorNode> = BTreeMap::new();
    let mut seen = BTreeSet::new();
    if let Some(root_ids) = children_by_parent.get(&None) {
        for id in root_ids {
            if let Some((name, node)) = build(id, &nodes, &children_by_parent, &mut seen) {
                roots.insert(name, node);
            }
        }
    }
    let mut tree = Map::new();
    for (name, node) in roots {
        tree.insert(name, to_value(&node));
    }
    Value::Object(tree)
}

pub fn network_json_data() -> Value {
    let Ok(config) = lqos_config::load_config() else {
        return Value::Object(Map::new());
    };
    if let Ok(view) = TopologyOperatorViewFile::load(config.as_ref()) {
        return operator_view_to_editor_tree(&view);
    }
    Value::Object(Map::new())
}

pub fn all_shaped_devices_data() -> Vec<ShapedDevice> {
    lqos_network_devices::shaped_devices_catalog().clone_all_devices()
}

/// Returns the enabled integration names that act as the source of truth for
/// `network.json` and `ShapedDevices.csv`.
#[cfg(test)]
pub fn active_topology_source_integrations(config: &Config) -> Vec<&'static str> {
    config
        .active_topology_source()
        .filter(|source| source.is_integration())
        .map(|source| vec![source.display_name()])
        .unwrap_or_default()
}

fn topology_lock_message_for_config(config: &Config) -> Option<String> {
    if let Some(conflict) = config.topology_source_runtime.conflict.as_ref() {
        return Some(conflict.message.clone());
    }
    match config.topology.source {
        Some(lqos_config::TopologySource::ShapedDevices) => Some(
            "Legacy topology source: network.json + ShapedDevices.csv are ingest-only \
             (read-only) in the WebUI. Edit them with your sync script, or run \
             `sudo lqos_setup migrate-classic-topology` to move to libreqos_network.json \
             (LibreQoS Network)."
                .to_string(),
        ),
        Some(lqos_config::TopologySource::LibreqosNetwork) => Some(
            "Topology is produced by the libreqos_network.json drop. Edit it on the \
             LibreQoS Network page."
                .to_string(),
        ),
        Some(source) if source.is_integration() => Some(format!(
            "Topology is produced by {}. Change Topology Source to edit manually.",
            source.display_name()
        )),
        Some(_) | None => Some("No topology source is selected.".to_string()),
    }
}

fn topology_editor_lock_message() -> Result<Option<String>, String> {
    let config =
        lqos_config::load_config().map_err(|e| format!("Unable to load LibreQoS config: {e}"))?;
    Ok(topology_lock_message_for_config(config.as_ref()))
}

fn ensure_topology_editor_unlocked() -> Result<(), String> {
    if let Some(message) = topology_editor_lock_message()? {
        return Err(message);
    }
    Ok(())
}

fn validate_network_json(value: &Value) -> Result<(), String> {
    let Some(map) = value.as_object() else {
        return Err("network.json must be a JSON object".to_string());
    };

    let mut seen = HashSet::new();
    let mut duplicates = BTreeSet::new();

    fn walk(
        map: &serde_json::Map<String, Value>,
        seen: &mut HashSet<String>,
        duplicates: &mut BTreeSet<String>,
    ) {
        for (name, node) in map {
            if !seen.insert(name.clone()) {
                duplicates.insert(name.clone());
            }
            let Some(node_map) = node.as_object() else {
                continue;
            };
            let Some(children) = node_map.get("children").and_then(Value::as_object) else {
                continue;
            };
            walk(children, seen, duplicates);
        }
    }

    walk(map, &mut seen, &mut duplicates);

    if duplicates.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "network.json contains duplicate node names: {}. Node names must be globally unique.",
            duplicates.into_iter().collect::<Vec<_>>().join(", ")
        ))
    }
}

fn persist_network_json(network_json: &Value) -> Result<(), String> {
    validate_network_json(network_json)?;
    let config =
        lqos_config::load_config().map_err(|e| format!("Unable to load LibreQoS config: {e}"))?;
    let serialized_string = serde_json::to_string_pretty(network_json)
        .map_err(|e| format!("Unable to serialize network.json payload: {e}"))?;
    let net_json_path = std::path::Path::new(&config.lqos_directory).join("network.json");
    let net_json_backup_path =
        std::path::Path::new(&config.lqos_directory).join("network.json.backup");
    if net_json_path.exists() {
        std::fs::copy(&net_json_path, net_json_backup_path)
            .map_err(|e| format!("Unable to create network.json backup: {e}"))?;
    }
    std::fs::write(net_json_path, serialized_string)
        .map_err(|e| format!("Unable to write network.json: {e}"))?;
    Ok(())
}

fn normalize_sqm_override(raw: &Option<String>) -> Option<String> {
    let token = raw.as_deref().unwrap_or("").trim().to_lowercase();
    if token.is_empty() { None } else { Some(token) }
}

fn normalize_shaped_device(device: &mut ShapedDevice) {
    device.circuit_id = device.circuit_id.trim().to_string();
    device.circuit_name = device.circuit_name.trim().to_string();
    device.device_id = device.device_id.trim().to_string();
    device.device_name = device.device_name.trim().to_string();
    device.parent_node = device.parent_node.trim().to_string();
    device.mac = device.mac.trim().to_string();
    device.comment = device.comment.trim().to_string();
    device.sqm_override = normalize_sqm_override(&device.sqm_override);
}

fn populate_shaped_device_hashes(devices: &mut [ShapedDevice]) {
    for device in devices {
        device.circuit_hash = hash_to_i64(&device.circuit_id);
        device.device_hash = hash_to_i64(&device.device_id);
        device.parent_hash = hash_to_i64(&device.parent_node);
    }
}

fn collect_network_nodes(value: &Value, out: &mut HashSet<String>) {
    let Some(map) = value.as_object() else {
        return;
    };
    for (name, node) in map {
        out.insert(name.to_string());
        if let Some(children) = node.get("children") {
            collect_network_nodes(children, out);
        }
    }
}

fn validate_sqm_override(raw: &Option<String>) -> Result<(), String> {
    let Some(token) = normalize_sqm_override(raw) else {
        return Ok(());
    };
    let valid = |value: &str| matches!(value, "" | "cake" | "none");
    if token.contains('/') {
        let mut parts = token.splitn(2, '/');
        let down = parts.next().unwrap_or("").trim();
        let up = parts.next().unwrap_or("").trim();
        if valid(down) && valid(up) {
            return Ok(());
        }
    } else if valid(&token) {
        return Ok(());
    }
    Err(format!(
        "Invalid SQM override '{token}'. Allowed values: cake, none, or directional down/up tokens."
    ))
}

fn validate_shaped_devices(devices: &[ShapedDevice]) -> Result<(), String> {
    let network_json = network_json_data();
    let mut nodes = HashSet::new();
    collect_network_nodes(&network_json, &mut nodes);

    let mut device_ids = HashSet::new();
    let mut ipv4s = HashSet::new();
    let mut ipv6s = HashSet::new();

    for (index, device) in devices.iter().enumerate() {
        let label = if device.device_id.is_empty() {
            format!("row {}", index + 1)
        } else {
            format!("device '{}'", device.device_id)
        };

        if device.circuit_id.is_empty() {
            return Err(format!("{label}: Circuit ID is required"));
        }
        if device.circuit_name.is_empty() {
            return Err(format!("{label}: Circuit Name is required"));
        }
        if device.device_id.is_empty() {
            return Err(format!("{label}: Device ID is required"));
        }
        if device.device_name.is_empty() {
            return Err(format!("{label}: Device Name is required"));
        }
        if !device_ids.insert(device.device_id.clone()) {
            return Err(format!("Duplicate device ID '{}'", device.device_id));
        }
        if nodes.is_empty() {
            if !device.parent_node.is_empty() {
                return Err(format!(
                    "{label}: Parent node '{}' is invalid for a flat network",
                    device.parent_node
                ));
            }
        } else if !device.parent_node.is_empty() && !nodes.contains(&device.parent_node) {
            return Err(format!(
                "{label}: Parent node '{}' does not exist",
                device.parent_node
            ));
        }
        if device.ipv4.is_empty() && device.ipv6.is_empty() {
            return Err(format!(
                "{label}: At least one IPv4 or IPv6 address is required"
            ));
        }
        for (addr, prefix) in &device.ipv4 {
            let key = format!("{addr}/{prefix}");
            if !ipv4s.insert(key.clone()) {
                return Err(format!("Duplicate IPv4 entry '{key}'"));
            }
        }
        for (addr, prefix) in &device.ipv6 {
            let key = format!("{addr}/{prefix}");
            if !ipv6s.insert(key.clone()) {
                return Err(format!("Duplicate IPv6 entry '{key}'"));
            }
        }
        if !device.download_min_mbps.is_finite() || device.download_min_mbps < 0.1 {
            return Err(format!("{label}: Download min must be >= 0.1 Mbps"));
        }
        if !device.upload_min_mbps.is_finite() || device.upload_min_mbps < 0.1 {
            return Err(format!("{label}: Upload min must be >= 0.1 Mbps"));
        }
        if !device.download_max_mbps.is_finite() || device.download_max_mbps < 0.2 {
            return Err(format!("{label}: Download max must be >= 0.2 Mbps"));
        }
        if !device.upload_max_mbps.is_finite() || device.upload_max_mbps < 0.2 {
            return Err(format!("{label}: Upload max must be >= 0.2 Mbps"));
        }
        validate_sqm_override(&device.sqm_override)?;
    }

    Ok(())
}

fn persist_shaped_devices(mut devices: Vec<ShapedDevice>) -> Result<(), String> {
    for device in &mut devices {
        normalize_shaped_device(device);
    }
    validate_shaped_devices(&devices)?;
    populate_shaped_device_hashes(&mut devices);

    let config = lqos_config::load_config().expect("Unable to load LibreQoS config");
    let sd_path = std::path::Path::new(&config.lqos_directory).join("ShapedDevices.csv");
    let sd_backup_path =
        std::path::Path::new(&config.lqos_directory).join("ShapedDevices.csv.backup");
    if sd_path.exists() {
        std::fs::copy(&sd_path, sd_backup_path)
            .map_err(|e| format!("Unable to create ShapedDevices.csv backup: {e}"))?;
    }
    let mut copied = ConfigShapedDevices::default();
    copied.replace_with_new_data(devices);
    copied
        .write_csv("ShapedDevices.csv")
        .map_err(|e| format!("Unable to write ShapedDevices.csv: {e}"))?;
    lqos_network_devices::apply_shaped_devices_snapshot(
        "node_manager:persist_shaped_devices",
        copied,
        lqos_network_devices::ShapedDevicesSnapshotProvenance::ExternalSnapshot,
    )
    .map_err(|e| format!("Unable to publish ShapedDevices.csv snapshot: {e}"))?;

    Ok(())
}

pub async fn update_lqosd_config_data(
    login: LoginResult,
    mut config: Config,
    clear_secrets: ConfigSecretClearRequest,
) -> Result<(), String> {
    if login != LoginResult::Admin {
        return Err("Unauthorized".to_string());
    }
    lqos_config::validate_port_aliases(&config.port_aliases)?;
    config.normalize_and_validate_blocked_prefixes()?;
    let _guard = super::local_api_keys::lock_config_update().await;
    let existing =
        lqos_config::load_config().map_err(|_| "Unable to load the current config".to_string())?;
    apply_secret_updates(existing.as_ref(), &mut config, &clear_secrets);
    // Validate the merged config so blank-preserve and explicit-clear semantics
    // are applied before the enabled-section checks run.
    config.validate()?;
    super::local_api_keys::persist_config(config).await
}

/// Atomically toggles `[tuning].virtual_lanes_enabled` in `lqos.conf` for
/// admin callers without touching any other configuration field or secret.
/// The bridge analytics actor picks up the new config on its 1 Hz poll and
/// pushes it live via `SetAcmOverrides` with zero traffic interruption.
pub async fn set_virtual_lanes_default(login: LoginResult, enabled: bool) -> Result<bool, String> {
    if login != LoginResult::Admin {
        return Err("Unauthorized".to_string());
    }
    let _guard = super::local_api_keys::lock_config_update().await;
    let mut config = (*lqos_config::load_config()
        .map_err(|_| "Unable to load the current config".to_string())?)
    .clone();
    config.tuning.virtual_lanes_enabled = enabled;
    super::local_api_keys::persist_config(config).await?;
    Ok(enabled)
}

/// Persists both `network.json` and `ShapedDevices.csv` for administrative
/// edits.
///
/// Returns an error string when the caller is unauthorized, when integration-
/// managed topology editing is locked, or when validation/persistence fails.
pub fn update_network_and_devices_data(
    login: LoginResult,
    network_json: Value,
    shaped_devices: Vec<ShapedDevice>,
) -> Result<(), String> {
    if login != LoginResult::Admin {
        return Err("Unauthorized".to_string());
    }
    ensure_topology_editor_unlocked()?;
    persist_network_json(&network_json)?;
    persist_shaped_devices(shaped_devices)?;
    lqos_network_devices::request_reload_network_json("node_manager:update_network_and_devices")
        .map_err(|e| format!("Unable to reload network.json: {e}"))?;

    Ok(())
}

/// Persists `network.json` for administrative edits without modifying shaped
/// devices.
///
/// Returns an error string when the caller is unauthorized, when integration-
/// managed topology editing is locked, or when persistence fails.
pub fn update_network_json_only_data(
    login: LoginResult,
    network_json: Value,
) -> Result<(), String> {
    if login != LoginResult::Admin {
        return Err("Unauthorized".to_string());
    }
    ensure_topology_editor_unlocked()?;

    persist_network_json(&network_json)?;
    lqos_network_devices::request_reload_network_json("node_manager:update_network_json_only")
        .map_err(|e| format!("Unable to reload network.json: {e}"))?;

    Ok(())
}

/// Returns one shaped device row by device identifier for administrative
/// callers.
pub fn get_shaped_device_data(
    login: LoginResult,
    device_id: String,
) -> Result<Option<ShapedDevice>, StatusCode> {
    if login != LoginResult::Admin {
        return Err(StatusCode::FORBIDDEN);
    }
    let wanted = device_id.trim();
    Ok(lqos_network_devices::shaped_devices_catalog()
        .iter_devices()
        .find(|device| device.device_id == wanted)
        .cloned())
}

/// Creates one shaped device row for administrative callers.
///
/// Returns an error string when the caller is unauthorized, when integration-
/// managed topology editing is locked, or when validation/persistence fails.
pub fn create_shaped_device_data(
    login: LoginResult,
    device: ShapedDevice,
) -> Result<ShapedDevice, String> {
    if login != LoginResult::Admin {
        return Err("Unauthorized".to_string());
    }
    ensure_topology_editor_unlocked()?;
    let mut devices = lqos_network_devices::shaped_devices_catalog().clone_all_devices();
    devices.push(device.clone());
    persist_shaped_devices(devices)?;
    let created = get_shaped_device_data(login, device.device_id.clone())
        .map_err(|_| "Unable to reload shaped device".to_string())?
        .ok_or_else(|| "Unable to reload shaped device".to_string())?;
    Ok(created)
}

/// Updates one shaped device row for administrative callers.
///
/// Returns an error string when the caller is unauthorized, when integration-
/// managed topology editing is locked, when the row is not found, or when
/// validation/persistence fails.
pub fn update_shaped_device_data(
    login: LoginResult,
    original_device_id: String,
    device: ShapedDevice,
) -> Result<ShapedDevice, String> {
    if login != LoginResult::Admin {
        return Err("Unauthorized".to_string());
    }
    ensure_topology_editor_unlocked()?;
    let mut devices = lqos_network_devices::shaped_devices_catalog().clone_all_devices();
    let wanted = original_device_id.trim();
    let Some(index) = devices.iter().position(|row| row.device_id == wanted) else {
        return Err("Not found".to_string());
    };
    devices[index] = device.clone();
    persist_shaped_devices(devices)?;
    let updated = get_shaped_device_data(login, device.device_id.clone())
        .map_err(|_| "Unable to reload shaped device".to_string())?
        .ok_or_else(|| "Unable to reload shaped device".to_string())?;
    Ok(updated)
}

/// Deletes one shaped device row for administrative callers.
///
/// Returns an error string when the caller is unauthorized, when integration-
/// managed topology editing is locked, when the row is not found, or when
/// persistence fails.
pub fn delete_shaped_device_data(login: LoginResult, device_id: String) -> Result<(), String> {
    if login != LoginResult::Admin {
        return Err("Unauthorized".to_string());
    }
    ensure_topology_editor_unlocked()?;
    let wanted = device_id.trim();
    let mut devices = lqos_network_devices::shaped_devices_catalog().clone_all_devices();
    let before = devices.len();
    devices.retain(|device| device.device_id != wanted);
    if devices.len() == before {
        return Err("Not found".to_string());
    }
    persist_shaped_devices(devices)?;
    Ok(())
}

pub fn get_users_data(login: LoginResult) -> Result<Vec<WebUser>, StatusCode> {
    if login != LoginResult::Admin {
        return Err(StatusCode::FORBIDDEN);
    }
    let users = WebUsers::load_or_create().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(users.get_users())
}

pub fn add_user_data(login: LoginResult, data: UserRequest) -> Result<String, StatusCode> {
    if login != LoginResult::Admin {
        return Err(StatusCode::FORBIDDEN);
    }
    if data.username.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let password = match data.password.as_deref() {
        Some(p) if !p.is_empty() => p,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let mut users = WebUsers::load_or_create().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    users
        .add_or_update_user(data.username.trim(), password, data.role.into())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(format!("User '{}' added", data.username))
}

pub fn update_user_data(login: LoginResult, data: UserRequest) -> Result<String, StatusCode> {
    if login != LoginResult::Admin {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut users = WebUsers::load_or_create().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let all_users = users.get_users();

    // Prevent turning the last administrator into a non-admin account.
    if let Some(existing_user) = all_users.iter().find(|u| u.username == data.username)
        && existing_user.role == UserRole::Admin
    {
        let admin_count = all_users
            .iter()
            .filter(|u| u.role == UserRole::Admin)
            .count();
        let requested_role: UserRole = data.role.clone().into();
        if admin_count <= 1 && requested_role != UserRole::Admin {
            return Err(StatusCode::BAD_REQUEST);
        }
    }

    let password = data.password.as_deref().filter(|p| !p.is_empty());
    users
        .update_user_with_optional_password(&data.username, password, data.role.into())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok("User updated".to_string())
}

pub fn delete_user_data(login: LoginResult, username: String) -> Result<String, StatusCode> {
    if login != LoginResult::Admin {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut users = WebUsers::load_or_create().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let all_users = users.get_users();

    // Prevent deleting the final administrator account.
    if let Some(existing_user) = all_users.iter().find(|u| u.username == username)
        && existing_user.role == UserRole::Admin
    {
        let admin_count = all_users
            .iter()
            .filter(|u| u.role == UserRole::Admin)
            .count();
        if admin_count <= 1 {
            return Err(StatusCode::BAD_REQUEST);
        }
    }

    users
        .remove_user(&username)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok("User deleted".to_string())
}

#[derive(Serialize, Deserialize)]
pub struct UserRequest {
    pub username: String,
    pub password: Option<String>,
    pub role: String,
}

#[cfg(test)]
mod pci_ids_tests {
    use super::pci_ids_lookup;

    const SAMPLE: &str = "# comment\n\
1af4  Red Hat, Inc.\n\
\t1000  Virtio network device\n\
\t\t1af4 0001  Virtio network device\n\
8086  Intel Corporation\n\
\t1572  Ethernet Controller X710 for 10GbE SFP+\n\
\t1592  Ethernet Controller E810-C for QSFP\n\
C 02  Network controller\n\
\t00  Ethernet controller\n";

    #[test]
    fn known_vendor_and_device_resolve() {
        assert_eq!(
            pci_ids_lookup(SAMPLE, "8086", "1572"),
            (
                Some("Intel Corporation".to_string()),
                Some("Ethernet Controller X710 for 10GbE SFP+".to_string())
            )
        );
        assert_eq!(
            pci_ids_lookup(SAMPLE, "1af4", "1000").1.as_deref(),
            Some("Virtio network device")
        );
    }

    #[test]
    fn unknown_device_keeps_the_vendor_and_the_class_section_is_not_a_vendor() {
        assert_eq!(
            pci_ids_lookup(SAMPLE, "8086", "ffff"),
            (Some("Intel Corporation".to_string()), None)
        );
        assert_eq!(pci_ids_lookup(SAMPLE, "02", "00"), (None, None));
        assert_eq!(pci_ids_lookup("", "8086", "1572"), (None, None));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CobrandUploadValidationError, ConfigSecretClearRequest, ConfigSecretState,
        apply_secret_updates, cobrand_path, network_json_data, persist_cobrand_png,
        redact_config_secrets, update_lqosd_config_data, upload_cobrand, validate_cobrand_upload,
        validate_network_json,
    };
    use crate::node_manager::auth::LoginResult;
    use crate::test_support::runtime_config_test_lock;
    use axum::Extension;
    use axum::body::Bytes;
    use axum::http::HeaderMap;
    use lqos_config::{
        Config, LocalApiKeyConfig, TopologySource, TopologySourceConflict, TopologySourceOrigin,
    };
    use serde_json::json;
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use uuid::Uuid;
    const VALID_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    fn encode_test_png(width: u32, height: u32) -> Vec<u8> {
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("write png header");
            let pixel_count = usize::try_from(width)
                .expect("width fits usize")
                .saturating_mul(usize::try_from(height).expect("height fits usize"));
            let data = vec![0u8; pixel_count.saturating_mul(4)];
            writer.write_image_data(&data).expect("write png bytes");
        }
        png_bytes
    }

    fn runtime_test_dir() -> PathBuf {
        let unique_suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should move forward")
            .as_nanos();
        std::env::temp_dir().join(format!("lqosd-config-test-{unique_suffix}"))
    }

    fn write_runtime_test_config(runtime_dir: &std::path::Path) -> PathBuf {
        fs::create_dir_all(runtime_dir).expect("create runtime dir");
        let config_path = runtime_dir.join("lqos.conf");
        let runtime_dir_string = runtime_dir.display().to_string();
        let state_dir_string = runtime_dir.join("state").display().to_string();
        let raw = include_str!("../../../../lqos_config/src/etc/v15/example.toml")
            .replace("/opt/libreqos/src", &runtime_dir_string)
            .replace("/opt/libreqos/state", &state_dir_string)
            .replace("node_id = \"0000-0000-0000\"", "node_id = \"node\"");
        fs::write(&config_path, raw).expect("write config");
        config_path
    }

    /// A temp runtime directory with the shipped example config and
    /// `LQOS_CONFIG`/`LQOS_DIRECTORY` pinned to it, serialized by the runtime
    /// config lock. Every test that reads or writes the process-global config
    /// uses this one harness (the cobrand upload tests and, since issue #339 U5,
    /// the block-list save round trip).
    struct RuntimeConfigTestContext {
        _guard: std::sync::MutexGuard<'static, ()>,
        old_lqos_config: Option<OsString>,
        old_lqos_directory: Option<OsString>,
        runtime_dir: PathBuf,
    }

    impl RuntimeConfigTestContext {
        fn new() -> Self {
            let guard = runtime_config_test_lock()
                .lock()
                .expect("the runtime config test lock should not be poisoned");
            let runtime_dir = runtime_test_dir();
            let config_path = write_runtime_test_config(&runtime_dir);
            let old_lqos_config = std::env::var_os("LQOS_CONFIG");
            let old_lqos_directory = std::env::var_os("LQOS_DIRECTORY");
            unsafe {
                std::env::set_var("LQOS_CONFIG", &config_path);
                std::env::set_var("LQOS_DIRECTORY", &runtime_dir);
            }
            lqos_config::clear_cached_config();
            Self {
                _guard: guard,
                old_lqos_config,
                old_lqos_directory,
                runtime_dir,
            }
        }
    }

    impl Drop for RuntimeConfigTestContext {
        fn drop(&mut self) {
            match &self.old_lqos_config {
                Some(value) => unsafe { std::env::set_var("LQOS_CONFIG", value) },
                None => unsafe { std::env::remove_var("LQOS_CONFIG") },
            }
            match &self.old_lqos_directory {
                Some(value) => unsafe { std::env::set_var("LQOS_DIRECTORY", value) },
                None => unsafe { std::env::remove_var("LQOS_DIRECTORY") },
            }
            lqos_config::clear_cached_config();
            let _ = fs::remove_dir_all(&self.runtime_dir);
        }
    }

    #[test]
    fn accepts_unique_node_names() {
        let network = json!({
            "Site A": {
                "downloadBandwidthMbps": 1000,
                "uploadBandwidthMbps": 1000,
                "children": {
                    "Site B": {
                        "downloadBandwidthMbps": 500,
                        "uploadBandwidthMbps": 500
                    }
                }
            },
            "Site C": {
                "downloadBandwidthMbps": 750,
                "uploadBandwidthMbps": 750
            }
        });

        assert!(validate_network_json(&network).is_ok());
    }

    #[test]
    fn rejects_duplicate_node_names_anywhere_in_tree() {
        let network = json!({
            "Site A": {
                "downloadBandwidthMbps": 1000,
                "uploadBandwidthMbps": 1000,
                "children": {
                    "Duplicate": {
                        "downloadBandwidthMbps": 500,
                        "uploadBandwidthMbps": 500
                    }
                }
            },
            "Site B": {
                "downloadBandwidthMbps": 750,
                "uploadBandwidthMbps": 750,
                "children": {
                    "Duplicate": {
                        "downloadBandwidthMbps": 300,
                        "uploadBandwidthMbps": 300
                    }
                }
            }
        });

        let err = validate_network_json(&network).expect_err("duplicate names must fail");
        assert!(err.contains("Duplicate"));
    }

    #[test]
    fn redacts_secret_fields_and_marks_presence() {
        let mut config = Config::default();
        config.local_api.bearer_token = Some("local-api-token".to_string());
        config.local_api.keys.push(LocalApiKeyConfig {
            id: Uuid::from_u128(1).hyphenated().to_string(),
            name: "Monitoring".to_string(),
            token_sha256: "a".repeat(64),
            created_at_unix: 1,
        });
        config.uisp_integration.token = "uisp-token".to_string();
        config.splynx_integration.api_key = "splynx-key".to_string();
        config.splynx_integration.api_secret = "splynx-secret".to_string();
        config.sonar_integration.sonar_api_key = "sonar-key".to_string();
        config.powercode_integration.powercode_api_key = "powercode-key".to_string();
        if let Some(visp) = config.visp_integration.as_mut() {
            visp.client_secret = "visp-secret".to_string();
            visp.password = "visp-password".to_string();
        }
        config.netzur_integration = Some(Default::default());
        config
            .netzur_integration
            .as_mut()
            .expect("netzur_integration should exist")
            .api_key = "netzur-key".to_string();

        let secret_state = redact_config_secrets(&mut config);

        assert!(secret_state.uisp_integration.token);
        assert!(secret_state.splynx_integration.api_key);
        assert!(secret_state.splynx_integration.api_secret);
        assert!(secret_state.visp_integration.client_secret);
        assert!(secret_state.visp_integration.password);
        assert!(secret_state.sonar_integration.sonar_api_key);
        assert!(secret_state.netzur_integration.api_key);
        assert!(secret_state.powercode_integration.powercode_api_key);
        assert!(secret_state.local_api.bearer_token);
        assert!(config.uisp_integration.token.is_empty());
        assert!(config.splynx_integration.api_key.is_empty());
        assert!(config.splynx_integration.api_secret.is_empty());
        assert!(config.sonar_integration.sonar_api_key.is_empty());
        assert!(config.powercode_integration.powercode_api_key.is_empty());
        assert!(config.local_api.bearer_token.is_none());
        assert_eq!(config.local_api.keys[0].name, "Monitoring");
        assert!(config.local_api.keys[0].token_sha256.is_empty());
        assert!(
            config
                .visp_integration
                .as_ref()
                .expect("visp_integration should exist")
                .client_secret
                .is_empty()
        );
        assert!(
            config
                .visp_integration
                .as_ref()
                .expect("visp_integration should exist")
                .password
                .is_empty()
        );
        assert!(
            config
                .netzur_integration
                .as_ref()
                .expect("netzur_integration should exist")
                .api_key
                .is_empty()
        );
    }

    #[test]
    fn applies_secret_updates_with_preserve_replace_and_clear() {
        let mut existing = Config::default();
        existing.local_api.bearer_token = Some("old-local-api-token".to_string());
        existing.uisp_integration.token = "old-uisp".to_string();
        existing.splynx_integration.api_key = "old-key".to_string();
        existing.splynx_integration.api_secret = "old-secret".to_string();
        existing.sonar_integration.sonar_api_key = "old-sonar".to_string();
        existing.powercode_integration.powercode_api_key = "old-powercode".to_string();
        if let Some(visp) = existing.visp_integration.as_mut() {
            visp.client_secret = "old-visp-secret".to_string();
            visp.password = "old-visp-password".to_string();
        }
        existing.netzur_integration = Some(Default::default());
        existing
            .netzur_integration
            .as_mut()
            .expect("netzur_integration should exist")
            .api_key = "old-netzur".to_string();

        let mut incoming = existing.clone();
        incoming.local_api.bearer_token = None;
        incoming.uisp_integration.token.clear();
        incoming.splynx_integration.api_key = "new-key".to_string();
        incoming.splynx_integration.api_secret.clear();
        incoming.sonar_integration.sonar_api_key.clear();
        incoming.powercode_integration.powercode_api_key.clear();
        if let Some(visp) = incoming.visp_integration.as_mut() {
            visp.client_secret.clear();
            visp.password = "new-visp-password".to_string();
        }
        incoming
            .netzur_integration
            .as_mut()
            .expect("netzur_integration should exist")
            .api_key
            .clear();

        let mut clear_secrets = ConfigSecretClearRequest::default();
        clear_secrets.splynx_integration.api_secret = true;
        clear_secrets.sonar_integration.sonar_api_key = true;
        clear_secrets.netzur_integration.api_key = true;

        apply_secret_updates(&existing, &mut incoming, &clear_secrets);

        assert_eq!(incoming.uisp_integration.token, "old-uisp");
        assert_eq!(incoming.splynx_integration.api_key, "new-key");
        assert!(incoming.splynx_integration.api_secret.is_empty());
        assert!(incoming.sonar_integration.sonar_api_key.is_empty());
        assert_eq!(
            incoming
                .visp_integration
                .as_ref()
                .expect("visp_integration should exist")
                .client_secret,
            "old-visp-secret"
        );
        assert_eq!(
            incoming
                .visp_integration
                .as_ref()
                .expect("visp_integration should exist")
                .password,
            "new-visp-password"
        );
        assert!(
            incoming
                .netzur_integration
                .as_ref()
                .expect("netzur_integration should exist")
                .api_key
                .is_empty()
        );
        assert_eq!(
            incoming.powercode_integration.powercode_api_key,
            "old-powercode"
        );
        assert_eq!(incoming.local_api, existing.local_api);
    }

    /// The SNMP communities, SNMPv3 passphrases, WispGate token and InfluxDB
    /// token never reach the browser, and a save round-trip of the redacted
    /// view keeps every one of them.
    #[test]
    fn snmp_wispgate_and_influx_secrets_are_redacted_and_survive_a_save() {
        let mut existing = Config::default();
        existing.sonar_integration.snmp_community = "sonar-community".to_string();
        existing.ap_polling.community = "ap-community".to_string();
        existing.ap_polling.v3_auth_pass = "auth-pass".to_string();
        existing.ap_polling.v3_priv_pass = "priv-pass".to_string();
        existing.wispgate_integration = Some(Default::default());
        if let Some(wispgate) = existing.wispgate_integration.as_mut() {
            wispgate.wispgate_api_token = "wispgate-token".to_string();
            wispgate.wispgate_api_url = "https://wispgate.example".to_string();
        }
        existing.ispbox_integration = Some(Default::default());
        if let Some(ispbox) = existing.ispbox_integration.as_mut() {
            ispbox.api_key = "ispbox-key".to_string();
            ispbox.api_url = "https://example.ispbox.net/api/v1/libreqos".to_string();
        }
        existing.influxdb = Some(Default::default());
        if let Some(influx) = existing.influxdb.as_mut() {
            influx.token = "influx-token".to_string();
        }

        let mut view = existing.clone();
        let state = redact_config_secrets(&mut view);
        assert!(state.sonar_integration.snmp_community);
        assert!(state.ap_polling.community);
        assert!(state.ap_polling.v3_auth_pass);
        assert!(state.ap_polling.v3_priv_pass);
        assert!(state.wispgate_integration.wispgate_api_token);
        assert!(state.ispbox_integration.api_key);
        assert!(state.influxdb.token);
        let rendered = serde_json::to_string(&view).expect("config serializes");
        for secret in [
            "sonar-community",
            "ap-community",
            "auth-pass",
            "priv-pass",
            "wispgate-token",
            "ispbox-key",
            "influx-token",
        ] {
            assert!(!rendered.contains(secret), "{secret} reached the view");
        }

        // Saving the redacted view untouched keeps every stored secret.
        let mut saved = view.clone();
        apply_secret_updates(&existing, &mut saved, &ConfigSecretClearRequest::default());
        assert_eq!(saved.sonar_integration.snmp_community, "sonar-community");
        assert_eq!(saved.ap_polling.community, "ap-community");
        assert_eq!(saved.ap_polling.v3_auth_pass, "auth-pass");
        assert_eq!(saved.ap_polling.v3_priv_pass, "priv-pass");
        assert_eq!(
            saved.wispgate_integration.as_ref().map(|w| w.wispgate_api_token.as_str()),
            Some("wispgate-token")
        );
        assert_eq!(
            saved.ispbox_integration.as_ref().map(|i| i.api_key.as_str()),
            Some("ispbox-key")
        );
        assert_eq!(
            saved.influxdb.as_ref().map(|i| i.token.as_str()),
            Some("influx-token")
        );

        // A section the browser dropped keeps the stored one.
        let mut dropped = view.clone();
        dropped.wispgate_integration = None;
        dropped.ispbox_integration = None;
        dropped.influxdb = None;
        apply_secret_updates(&existing, &mut dropped, &ConfigSecretClearRequest::default());
        assert_eq!(dropped.wispgate_integration, existing.wispgate_integration);
        assert_eq!(dropped.ispbox_integration, existing.ispbox_integration);
        assert_eq!(dropped.influxdb, existing.influxdb);

        // Replace and clear still work.
        let mut changed = view.clone();
        changed.ap_polling.community = "new-community".to_string();
        let mut clear = ConfigSecretClearRequest::default();
        clear.ap_polling.v3_priv_pass = true;
        clear.wispgate_integration.wispgate_api_token = true;
        clear.ispbox_integration.api_key = true;
        apply_secret_updates(&existing, &mut changed, &clear);
        assert_eq!(changed.ap_polling.community, "new-community");
        assert!(changed.ap_polling.v3_priv_pass.is_empty());
        assert_eq!(changed.ap_polling.v3_auth_pass, "auth-pass");
        assert_eq!(
            changed.wispgate_integration.as_ref().map(|w| w.wispgate_api_token.as_str()),
            Some("")
        );
        assert_eq!(
            changed.ispbox_integration.as_ref().map(|i| i.api_key.as_str()),
            Some("")
        );
    }

    #[test]
    fn peer_coordination_shared_key_is_redacted_preserved_replaced_and_cleared() {
        let key = "p".repeat(32);
        let mut existing = Config::default();
        existing.peer_coordination.enabled = true;
        existing.peer_coordination.shared_key = key.clone();
        existing.peer_coordination.peers = vec!["192.0.2.10".parse().expect("peer")];

        let mut view = existing.clone();
        let state = redact_config_secrets(&mut view);
        assert!(state.peer_coordination.shared_key);
        assert!(view.peer_coordination.shared_key.is_empty());
        assert!(view.peer_coordination.enabled);
        assert_eq!(
            view.peer_coordination.peers,
            existing.peer_coordination.peers
        );
        let rendered = serde_json::to_string(&view).expect("view serializes");
        assert!(!rendered.contains(&key), "shared key reached the view");
        // The redacted view is still valid because the stored key is merged
        // back before validation.
        let mut preserved = view.clone();
        apply_secret_updates(
            &existing,
            &mut preserved,
            &ConfigSecretClearRequest::default(),
        );
        assert_eq!(preserved.peer_coordination.shared_key, key);
        assert!(preserved.validate().is_ok());

        let replacement = "r".repeat(32);
        let mut replaced = view.clone();
        replaced.peer_coordination.shared_key = replacement.clone();
        apply_secret_updates(
            &existing,
            &mut replaced,
            &ConfigSecretClearRequest::default(),
        );
        assert_eq!(replaced.peer_coordination.shared_key, replacement);

        let mut clear = ConfigSecretClearRequest::default();
        clear.peer_coordination.shared_key = true;
        let mut cleared = view.clone();
        apply_secret_updates(&existing, &mut cleared, &clear);
        assert!(cleared.peer_coordination.shared_key.is_empty());
        assert!(
            cleared.validate().is_err(),
            "clearing the key while enabled must fail validation"
        );
    }

    #[test]
    fn secret_clear_request_deserializes_peer_coordination_shared_key() {
        let request: ConfigSecretClearRequest =
            serde_json::from_str(r#"{"peer_coordination":{"shared_key":true}}"#)
                .expect("secret clear request deserializes");
        assert!(request.peer_coordination.shared_key);
        assert!(!request.splynx_integration.api_key);
        assert!(!request.uisp_integration.token);

        let empty: ConfigSecretClearRequest =
            serde_json::from_str("{}").expect("empty secret clear request defaults");
        assert!(!empty.peer_coordination.shared_key);
    }

    #[test]
    fn secret_state_serializes_peer_coordination_shared_key_path() {
        let mut state = ConfigSecretState::default();
        state.peer_coordination.shared_key = true;
        state.uisp_integration.token = true;
        state.local_api.bearer_token = true;

        let payload = serde_json::to_value(&state).expect("secret state serializes");
        assert_eq!(payload["peer_coordination"]["shared_key"], json!(true));
        assert_eq!(payload["uisp_integration"]["token"], json!(true));
        assert_eq!(payload["local_api"]["bearer_token"], json!(true));
        for section in [
            "splynx_integration",
            "visp_integration",
            "sonar_integration",
            "netzur_integration",
            "powercode_integration",
            "wispgate_integration",
            "ap_polling",
            "influxdb",
        ] {
            assert!(
                payload
                    .get(section)
                    .is_some_and(serde_json::Value::is_object),
                "missing secret state section {section}: {payload}"
            );
        }

        let legacy: ConfigSecretState =
            serde_json::from_str(r#"{"local_api":{"bearer_token":true}}"#)
                .expect("legacy secret state deserializes");
        assert!(legacy.local_api.bearer_token);
        assert!(!legacy.peer_coordination.shared_key);
    }

    #[tokio::test]
    async fn update_config_data_refuses_clearing_peer_coordination_key_while_enabled() {
        let context = RuntimeConfigTestContext::new();
        let config_path = context.runtime_dir.join("lqos.conf");
        let key = "p".repeat(32);
        let raw = fs::read_to_string(&config_path).expect("read fixture config");
        fs::write(
            &config_path,
            format!(
                "{raw}\n[peer_coordination]\nenabled = true\nshared_key = \"{key}\"\npeers = [\"192.0.2.10\"]\n"
            ),
        )
        .expect("write peer_coordination fixture");
        lqos_config::clear_cached_config();

        let mut incoming = (*lqos_config::load_config().expect("fixture config loads")).clone();
        assert!(incoming.peer_coordination.enabled);
        incoming.peer_coordination.shared_key.clear();
        let mut clear = ConfigSecretClearRequest::default();
        clear.peer_coordination.shared_key = true;

        let error = update_lqosd_config_data(LoginResult::Admin, incoming, clear)
            .await
            .expect_err("clearing the key while enabled must fail the save");
        assert!(
            error.contains("peer_coordination.shared_key"),
            "the refusal names the field: {error:?}"
        );
        let reloaded = Config::load_from_string(
            &fs::read_to_string(&config_path).expect("read config after refusal"),
        )
        .expect("the stored config is untouched");
        assert_eq!(reloaded.peer_coordination.shared_key, key);
    }

    #[test]
    fn normal_config_updates_preserve_local_api_credentials() {
        let mut existing = Config::default();
        existing.local_api.bearer_token = Some("stored-token".to_string());
        existing.local_api.keys.push(LocalApiKeyConfig {
            id: Uuid::from_u128(1).hyphenated().to_string(),
            name: "Automation".to_string(),
            token_sha256: "b".repeat(64),
            created_at_unix: 10,
        });

        let mut preserved = existing.clone();
        preserved.local_api.bearer_token = None;
        apply_secret_updates(
            &existing,
            &mut preserved,
            &ConfigSecretClearRequest::default(),
        );
        assert_eq!(
            preserved.local_api.bearer_token.as_deref(),
            Some("stored-token")
        );
        assert_eq!(preserved.local_api.keys, existing.local_api.keys);

        let mut replaced = existing.clone();
        replaced.local_api.bearer_token = Some("replacement-token".to_string());
        apply_secret_updates(
            &existing,
            &mut replaced,
            &ConfigSecretClearRequest::default(),
        );
        assert_eq!(
            replaced.local_api.bearer_token.as_deref(),
            Some("stored-token")
        );

        let mut cleared = existing.clone();
        cleared.local_api.bearer_token = None;
        apply_secret_updates(
            &existing,
            &mut cleared,
            &ConfigSecretClearRequest::default(),
        );
        assert_eq!(cleared.local_api, existing.local_api);
    }

    /// Issue #339 U5: the save gate refuses every bad entry the strict parser
    /// refuses, with the parser's own named reason — one assertion per rule.
    #[test]
    fn blocked_prefix_save_refuses_each_invalid_entry_rule() {
        let cases = [
            ("192.168.0.1", "is not a CIDR"),
            ("not-an-ip/24", "does not start with a valid IPv4 or IPv6 address"),
            ("203.0.113.0/twenty", "does not end with a numeric prefix length"),
            ("0.0.0.0/0", "is a /0"),
            ("::/0", "is a /0"),
            ("192.168.0.5/24", "has host bits set"),
            ("203.0.113.0/33", "has a prefix length longer than IPv4 (32) allows"),
        ];
        for (entry, reason) in cases {
            let mut config = Config {
                blocked_prefixes: vec![entry.to_string()],
                ..Config::default()
            };
            let error = config.normalize_and_validate_blocked_prefixes()
                .expect_err("a bad entry must refuse the save");
            assert!(
                error.contains(entry) && error.contains(reason),
                "{entry}: expected {reason:?} in {error:?}"
            );
        }
    }

    /// The gate normalizes exactly as a load does: duplicates collapse on the
    /// PARSED identity, the first spelling and the operator's order survive.
    #[test]
    fn blocked_prefix_save_dedupes_on_parsed_identity_keeping_the_first_spelling() {
        let mut config = Config {
            blocked_prefixes: vec![
                "2001:0DB8::/32".to_string(),
                "203.0.113.0/24".to_string(),
                "2001:db8::/32".to_string(),
                "0.0.0.0/1".to_string(),
                "0000:0000::/1".to_string(),
                "203.0.113.0/24".to_string(),
            ],
            ..Config::default()
        };

        config.normalize_and_validate_blocked_prefixes().expect("the list is valid");

        assert_eq!(
            config.blocked_prefixes,
            vec!["2001:0DB8::/32", "203.0.113.0/24", "0.0.0.0/1", "0000:0000::/1"]
        );
    }

    /// Issue #339 U5 acceptance 3 and 4: the save persists the list, the NEXT
    /// read serves it from the process cache (so the broker's per-emit read
    /// sees the edit without a restart), and a fresh load of the written file
    /// returns the same list in the same order.
    #[test]
    fn a_saved_block_list_reloads_in_operator_order_and_reaches_the_running_cache() {
        let context = RuntimeConfigTestContext::new();
        let mut config = (*lqos_config::load_config().expect("the fixture config loads")).clone();
        config.blocked_prefixes = vec![
            "2001:0DB8::/32".to_string(),
            "203.0.113.0/24".to_string(),
            "2001:db8::/32".to_string(),
        ];
        config.normalize_and_validate_blocked_prefixes().expect("the fixture list is valid");

        // The bus arm behind the save (`BusRequest::UpdateLqosdConfig`) is this
        // call; the WS hop in front of it is the existing, unchanged path.
        lqos_config::update_config(&config).expect("the save is written");

        // Deliberately NOT cleared first: the point is that the save itself left
        // a current value in `lqos_config`'s cache for the broker to read.
        let cached = lqos_config::load_config().expect("the cache serves the save");
        assert_eq!(
            cached.blocked_prefixes,
            vec!["2001:0DB8::/32", "203.0.113.0/24"]
        );

        let written =
            fs::read_to_string(context.runtime_dir.join("lqos.conf")).expect("the save is on disk");
        let reloaded = Config::load_from_string(&written).expect("the next lqosd start loads it");
        assert_eq!(reloaded.blocked_prefixes, cached.blocked_prefixes);
    }

    /// Issue #339 U5 acceptance 2: the SAVE ROUTE itself refuses a bad entry,
    /// before anything is persisted. This is the wiring test: with the gate
    /// removed the call would fall through to the bus and come back with a
    /// transport error instead of the parser's message.
    #[tokio::test]
    async fn update_config_data_refuses_a_bad_blocked_prefix_before_persisting() {
        let context = RuntimeConfigTestContext::new();
        let mut config = (*lqos_config::load_config().expect("the fixture config loads")).clone();
        config.blocked_prefixes = vec!["192.168.0.5/24".to_string()];

        let error = update_lqosd_config_data(
            LoginResult::Admin,
            config,
            ConfigSecretClearRequest::default(),
        )
        .await
        .expect_err("a bad entry must refuse the save");

        assert!(
            error.contains("192.168.0.5/24") && error.contains("host bits set"),
            "the refusal names the entry: {error:?}"
        );

        let written =
            fs::read_to_string(context.runtime_dir.join("lqos.conf")).expect("read the config");
        let reloaded = Config::load_from_string(&written).expect("the old config is untouched");
        assert!(
            reloaded.blocked_prefixes.is_empty(),
            "a refused save must not write the list"
        );
    }

    /// The editor reads `window.config.blocked_prefixes`, so the payload name and
    /// the "absent means empty" rule are pinned: a rename or a dropped
    /// `skip_serializing_if` would silently empty (or bloat) the page's list.
    #[test]
    fn the_config_payload_spells_the_block_list_the_page_reads() {
        let populated = Config {
            blocked_prefixes: vec!["203.0.113.0/24".to_string()],
            ..Config::default()
        };
        let payload = serde_json::to_value(&populated).expect("the config serializes");
        assert_eq!(
            payload["blocked_prefixes"],
            json!(["203.0.113.0/24"]),
            "the page reads this exact name"
        );

        let empty = serde_json::to_value(Config::default()).expect("the default config serializes");
        assert!(
            empty.get("blocked_prefixes").is_none(),
            "an empty list stays out of the payload; the page treats absence as empty"
        );
    }

    #[test]
    fn validate_cobrand_upload_requires_exact_png_content_type() {
        let body = VALID_PNG.to_vec();
        assert_eq!(
            validate_cobrand_upload(Some("image/jpeg"), &body),
            Err(CobrandUploadValidationError::UnsupportedMediaType)
        );
        assert_eq!(
            validate_cobrand_upload(Some("image/png"), b"not-a-png"),
            Err(CobrandUploadValidationError::InvalidPng)
        );
        let truncated_png = &VALID_PNG[..VALID_PNG.len() - 8];
        assert_eq!(
            validate_cobrand_upload(Some("image/png"), truncated_png),
            Err(CobrandUploadValidationError::InvalidPng)
        );
        assert_eq!(validate_cobrand_upload(Some("image/png"), &body), Ok(()));
    }

    #[test]
    fn validate_cobrand_upload_rejects_pngs_too_wide_for_sidebar() {
        let too_wide = encode_test_png(177, 48);
        assert_eq!(
            validate_cobrand_upload(Some("image/png"), &too_wide),
            Err(CobrandUploadValidationError::TooWideForSidebar)
        );
    }

    #[test]
    fn validate_cobrand_upload_rejects_pngs_with_huge_dimensions() {
        let too_large = encode_test_png(4097, 4096);
        assert_eq!(
            validate_cobrand_upload(Some("image/png"), &too_large),
            Err(CobrandUploadValidationError::TooLarge)
        );
    }

    #[test]
    fn validate_cobrand_upload_accepts_boundary_dimensions() {
        let max_width = encode_test_png(176, 48);
        let max_height = encode_test_png(1, 4096);
        assert_eq!(
            validate_cobrand_upload(Some("image/png"), &max_width),
            Ok(())
        );
        assert_eq!(
            validate_cobrand_upload(Some("image/png"), &max_height),
            Ok(())
        );
    }

    #[tokio::test]
    async fn upload_cobrand_requires_admin() {
        let result = upload_cobrand(
            Extension(LoginResult::ReadOnly),
            HeaderMap::new(),
            Bytes::from_static(VALID_PNG),
        )
        .await;

        assert_eq!(
            result,
            Err((
                axum::http::StatusCode::FORBIDDEN,
                "Administrator access is required.",
            ))
        );
    }

    #[tokio::test]
    async fn upload_cobrand_accepts_admin_png_and_persists_file() {
        let _context = RuntimeConfigTestContext::new();

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("image/png"),
        );
        let result = upload_cobrand(
            Extension(LoginResult::Admin),
            headers,
            Bytes::from_static(VALID_PNG),
        )
        .await;

        assert_eq!(result, Ok(axum::http::StatusCode::NO_CONTENT));
        let config = lqos_config::load_config().expect("load config");
        let path = cobrand_path(config.as_ref());
        assert_eq!(fs::read(path).expect("read cobrand"), VALID_PNG);
    }

    #[test]
    fn persist_cobrand_png_writes_runtime_static_file() {
        let _context = RuntimeConfigTestContext::new();

        let png_body = VALID_PNG.to_vec();
        persist_cobrand_png(&png_body).expect("write cobrand");

        let config = lqos_config::load_config().expect("load config");
        let path = cobrand_path(config.as_ref());
        assert_eq!(fs::read(path).expect("read cobrand"), png_body);
    }

    #[test]
    fn network_json_data_returns_the_effective_operator_view() {
        let ctx = RuntimeConfigTestContext::new();
        // A legacy manual file must not drive the editor/display tree.
        fs::write(
            ctx.runtime_dir.join("network.json"),
            json!({
                "ManualOnly": {
                    "downloadBandwidthMbps": 1000,
                    "uploadBandwidthMbps": 1000,
                    "children": {}
                }
            })
            .to_string(),
        )
        .expect("write manual network.json");
        let topology_dir = ctx.runtime_dir.join("state/topology");
        fs::create_dir_all(&topology_dir).expect("create topology dir");
        fs::write(
            topology_dir.join("topology_operator_view.json"),
            json!({
                "schema_version": 1,
                "source_generation": "g",
                "nodes": [
                    {"id": "site-1", "name": "Effective_Pool_1", "type": "site", "download_mbps": 1000.0, "upload_mbps": 1000.0},
                    {"id": "site-2", "name": "Effective_Pool_2", "parent_id": "site-1", "type": "ap", "download_mbps": 500.0, "upload_mbps": 500.0}
                ],
                "ambiguous_base_names": []
            })
            .to_string(),
        )
        .expect("write operator view");

        let tree = network_json_data();

        assert!(tree.get("Effective_Pool_1").is_some(), "{tree}");
        assert!(tree.get("ManualOnly").is_none(), "{tree}");
        let mut nodes = HashSet::new();
        super::collect_network_nodes(&tree, &mut nodes);
        assert!(nodes.contains("Effective_Pool_1"));
        assert!(nodes.contains("Effective_Pool_2"));
        assert!(!nodes.contains("schema_version"));
    }

}

#[cfg(test)]
mod e3_authz_tests {
    // E3 gate: the admin-action write endpoints REJECT read-only
    // sessions before any state is touched (the UI hides the
    // affordances; the backend remains the authority).
    use super::*;
    use crate::node_manager::auth::LoginResult;
    use serde_json::json;

    fn sample_device() -> ShapedDevice {
        ShapedDevice {
            circuit_id: "c1".to_string(),
            circuit_name: "Bench Client 1".to_string(),
            device_id: "dev1".to_string(),
            device_name: "Bench Client 1".to_string(),
            parent_node: String::new(),
            parent_node_id: None,
            anchor_node_id: None,
            mac: String::new(),
            ipv4: vec![],
            ipv6: vec![],
            download_min_mbps: 10.0,
            upload_min_mbps: 5.0,
            download_max_mbps: 100.0,
            upload_max_mbps: 50.0,
            comment: String::new(),
            sqm_override: None,
            circuit_hash: 0,
            device_hash: 0,
            parent_hash: 0,
        }
    }

    #[test]
    fn create_shaped_device_rejects_read_only() {
        assert_eq!(
            create_shaped_device_data(LoginResult::ReadOnly, sample_device()),
            Err("Unauthorized".to_string())
        );
    }

    #[test]
    fn update_shaped_device_rejects_read_only() {
        assert_eq!(
            update_shaped_device_data(LoginResult::ReadOnly, "dev1".to_string(), sample_device()),
            Err("Unauthorized".to_string())
        );
    }

    #[test]
    fn delete_shaped_device_rejects_read_only() {
        assert_eq!(
            delete_shaped_device_data(LoginResult::ReadOnly, "dev1".to_string()),
            Err("Unauthorized".to_string())
        );
    }
    #[test]
    fn active_source_integrations_and_lock_matrix_are_source_driven() {
        let mut config = Config::default();
        config.topology.source = Some(TopologySource::Splynx);
        assert_eq!(
            super::active_topology_source_integrations(&config),
            vec!["Splynx"]
        );
        assert!(super::topology_lock_message_for_config(&config)
            .unwrap()
            .contains("Splynx"));

        config.topology.source = Some(TopologySource::ShapedDevices);
        assert!(super::active_topology_source_integrations(&config).is_empty());
        let legacy_message = super::topology_lock_message_for_config(&config)
            .expect("legacy source must be read-only");
        assert!(legacy_message.contains("ingest-only"), "{legacy_message}");
        assert!(
            legacy_message.contains("libreqos_network.json"),
            "{legacy_message}"
        );

        config.topology.source = Some(TopologySource::LibreqosNetwork);
        assert!(super::active_topology_source_integrations(&config).is_empty());
        assert!(super::topology_lock_message_for_config(&config)
            .unwrap()
            .contains("libreqos_network.json"));

        config.topology.source = None;
        assert!(super::topology_lock_message_for_config(&config)
            .unwrap()
            .contains("No topology source"));
    }

    #[test]
    fn shaped_devices_conflict_is_locked_and_named() {
        let mut config = Config::default();
        config.topology.source = Some(TopologySource::ShapedDevices);
        config.topology_source_runtime.conflict = Some(TopologySourceConflict {
            source: Some(TopologySource::ShapedDevices),
            enabled: vec!["enable_uisp".to_string()],
            message: "topology source conflict: enable_uisp".to_string(),
        });
        let message = super::topology_lock_message_for_config(&config).expect("locked");
        assert!(message.contains("enable_uisp"), "{message}");
    }

    #[test]
    fn config_view_status_reports_retained_source_and_conflict() {
        let mut config = Config::default();
        config.topology.source = Some(TopologySource::Visp);
        config.topology_source_runtime.conflict = Some(TopologySourceConflict {
            source: Some(TopologySource::Visp),
            enabled: vec!["enable_uisp".to_string()],
            message: "topology source conflict".to_string(),
        });
        config.topology_source_runtime.origin = TopologySourceOrigin::Config;

        let (source, label, origin, conflict) = super::topology_source_view(&config);
        assert_eq!(source, Some(TopologySource::Visp));
        assert_eq!(label.as_deref(), Some("VISP"));
        assert_eq!(origin, TopologySourceOrigin::Config);
        assert_eq!(
            conflict.expect("conflict").source,
            Some(TopologySource::Visp)
        );
    }

    #[test]
    fn config_view_status_is_null_for_a_missing_source() {
        let mut config = Config::default();
        config.topology.source = None;
        config.topology_source_runtime.conflict = None;
        config.topology_source_runtime.origin = TopologySourceOrigin::Missing;

        let (source, label, origin, conflict) = super::topology_source_view(&config);
        assert_eq!(source, None);
        assert_eq!(label, None);
        assert_eq!(origin, TopologySourceOrigin::Missing);
        assert!(conflict.is_none());
    }

    #[test]
    fn operator_view_to_editor_tree_nests_sites_and_skips_circuits() {
        let view: lqos_config::TopologyOperatorViewFile = serde_json::from_value(json!({
            "schema_version": 1,
            "source_generation": "g",
            "nodes": [
                {"id": "site-1", "name": "VPS_Pool_1", "type": "site", "download_mbps": 1000.0, "upload_mbps": 1000.0},
                {"id": "site-2", "name": "VPS_Pool_2", "parent_id": "site-1", "type": "ap", "download_mbps": 500.0, "upload_mbps": 500.0},
                {"id": "c1", "name": "Circuit 1", "parent_id": "site-2", "type": "circuit", "download_mbps": 100.0, "upload_mbps": 100.0}
            ],
            "ambiguous_base_names": []
        }))
        .expect("operator view should parse");

        let tree = operator_view_to_editor_tree(&view);

        assert!(tree.get("VPS_Pool_1").is_some(), "{tree}");
        assert!(tree.get("Circuit 1").is_none(), "{tree}");
        let child = &tree["VPS_Pool_1"]["children"]["VPS_Pool_2"];
        assert_eq!(child["downloadBandwidthMbps"], 500.0);
    }

    #[test]
    fn operator_view_to_editor_tree_disambiguates_duplicate_names() {
        let view: lqos_config::TopologyOperatorViewFile = serde_json::from_value(json!({
            "schema_version": 1,
            "source_generation": "g",
            "nodes": [
                {"id": "site-1", "name": "Same", "type": "site"},
                {"id": "site-2", "name": "Same", "type": "site"}
            ],
            "ambiguous_base_names": ["Same"]
        }))
        .expect("operator view should parse");

        let tree = operator_view_to_editor_tree(&view);
        let keys: Vec<String> = tree
            .as_object()
            .expect("tree object")
            .keys()
            .cloned()
            .collect();

        assert!(keys.contains(&"Same".to_string()), "{keys:?}");
        assert!(keys.iter().any(|key| key == "Same (site-2)"), "{keys:?}");
    }
}
