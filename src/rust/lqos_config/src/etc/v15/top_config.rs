//! Top-level configuration file for LibreQoS.

use super::tuning::Tunables;
use crate::etc::v15::stormguard;
use allocative::Allocative;
use ip_network::{IpNetwork, IpNetworkError};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use sha2::digest::Update;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;
use tracing::warn;
use uuid::Uuid;

fn default_true() -> bool {
    true
}

const MIN_INTERFACE_MTU: u32 = 576;
const MAX_INTERFACE_MTU: u32 = 9216;

fn default_rtt_green_ms() -> u32 {
    0
}

fn default_rtt_yellow_ms() -> u32 {
    100
}

fn default_rtt_red_ms() -> u32 {
    200
}

fn default_false() -> bool {
    false
}

fn validate_interface_mtu(field_name: &str, mtu: Option<u32>) -> Result<(), String> {
    if let Some(mtu) = mtu
        && !(MIN_INTERFACE_MTU..=MAX_INTERFACE_MTU).contains(&mtu)
    {
        return Err(format!(
            "{field_name} must be between {MIN_INTERFACE_MTU} and {MAX_INTERFACE_MTU}"
        ));
    }
    Ok(())
}

/// RTT color scale thresholds (milliseconds) used by the web UI.
///
/// These represent the color "anchor points" for RTT:
/// - `green_ms`: values at/below this are green
/// - `yellow_ms`: this point is yellow
/// - `red_ms`: values at/above this are red
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Allocative)]
pub struct RttThresholds {
    /// RTT at/below this value (milliseconds) is colored green.
    #[serde(default = "default_rtt_green_ms")]
    pub green_ms: u32,
    /// RTT at this value (milliseconds) is colored yellow.
    #[serde(default = "default_rtt_yellow_ms")]
    pub yellow_ms: u32,
    /// RTT at/above this value (milliseconds) is colored red.
    #[serde(default = "default_rtt_red_ms")]
    pub red_ms: u32,
}

impl Default for RttThresholds {
    fn default() -> Self {
        Self {
            green_ms: default_rtt_green_ms(),
            yellow_ms: default_rtt_yellow_ms(),
            red_ms: default_rtt_red_ms(),
        }
    }
}

/// Optional HTTPS/Caddy settings for the LibreQoS operator UI.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Allocative)]
pub struct SslConfig {
    /// Whether LibreQoS should run the WebUI behind a local Caddy proxy.
    #[serde(default = "default_false")]
    pub enabled: bool,
    /// Optional public hostname used for trusted public certificates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_hostname: Option<String>,
    /// Whether LibreQoS owns and manages the generated Caddy configuration.
    #[serde(default = "default_false")]
    pub managed_by_libreqos: bool,
    /// Previous direct WebUI listen address restored when SSL is disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_webserver_listen: Option<String>,
}

/// Normalizes and validates an optional external hostname for HTTPS/Caddy use.
pub fn normalize_external_hostname(hostname: &str) -> Result<Option<String>, String> {
    let normalized = hostname.trim().trim_end_matches('.').to_string();
    if normalized.is_empty() {
        return Ok(None);
    }
    if normalized.contains("://")
        || normalized.contains('/')
        || normalized.contains(':')
        || normalized.chars().any(char::is_whitespace)
    {
        return Err(
            "ssl.external_hostname must be a hostname only, without a scheme, path, or port."
                .to_string(),
        );
    }
    if normalized.parse::<std::net::IpAddr>().is_ok() {
        return Err(
            "ssl.external_hostname must be a DNS hostname. Leave it blank to use the management IP with a local certificate."
                .to_string(),
        );
    }
    Ok(Some(normalized))
}

/// One validated `blocked_prefixes` entry: the network address plus the prefix
/// length in that address's family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockedPrefix {
    /// The network address (`IpAddr::V4` or `IpAddr::V6`).
    pub address: IpAddr,
    /// The prefix length in the entry's own family (`1..=32` IPv4, `1..=128`
    /// IPv6 — a `/0` is refused).
    pub prefix_len: u8,
}

/// Parses ONE `blocked_prefixes` entry, strictly.
///
/// Strict means the entry is exactly `address/prefix-length`:
/// - a missing mask, a bad address and a non-numeric mask are refused (a block
///   list must never guess coverage from a typo);
/// - host bits set (`192.168.0.5/24`) are refused with the enclosing network
///   named, because this list decides what gets DROPPED — unlike the lenient
///   `ip_ranges` lists, an ambiguous entry must not silently widen to a /24;
/// - a `/0` in either family is refused: blocking the whole internet is never
///   an intended operator action, and an empty-or-total table is the failure
///   mode the MVP plan calls out (issue #339 design decision 6).
pub fn parse_blocked_prefix(entry: &str) -> Result<BlockedPrefix, String> {
    let (address, prefix_len) = entry.trim().split_once('/').ok_or_else(|| {
        format!(
            "blocked_prefixes entry {entry:?} is not a CIDR: expected \"address/prefix-length\""
        )
    })?;
    let address: IpAddr = address.trim().parse().map_err(|_| {
        format!(
            "blocked_prefixes entry {entry:?} does not start with a valid IPv4 or IPv6 address"
        )
    })?;
    let prefix_len: u8 = prefix_len.trim().parse().map_err(|_| {
        format!("blocked_prefixes entry {entry:?} does not end with a numeric prefix length")
    })?;
    match IpNetwork::new(address, prefix_len) {
        Ok(network) => {
            if prefix_len == 0 {
                return Err(format!(
                    "blocked_prefixes entry {entry:?} is a /0, which would block every address in its family; list the prefixes to block explicitly"
                ));
            }
            Ok(BlockedPrefix {
                address: network.network_address(),
                prefix_len,
            })
        }
        Err(IpNetworkError::HostBitsSet) => {
            let network = IpNetwork::new_truncate(address, prefix_len)
                .map(|network| network.to_string())
                .unwrap_or_else(|_| "the enclosing network".to_string());
            Err(format!(
                "blocked_prefixes entry {entry:?} has host bits set; write the network address ({network}) instead"
            ))
        }
        Err(IpNetworkError::NetmaskError(_)) => Err(format!(
            "blocked_prefixes entry {entry:?} has a prefix length longer than {} allows",
            if address.is_ipv4() {
                "IPv4 (32)"
            } else {
                "IPv6 (128)"
            }
        )),
    }
}

/// The OAuth authorization server `/api/v3/mcp` uses to let an MCP client read
/// this node on behalf of an existing web-UI account.
///
/// Absent (the default) disables the OAuth surface: those paths answer 404 and
/// the local API key is the only credential the MCP mount accepts. Present, the
/// daemon serves an RFC 8414 authorization server whose issuer and token
/// resource are both derived from [`McpOauthConfig::public_url`], never from a
/// request's `Host` header.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Allocative)]
pub struct McpOauthConfig {
    /// The public origin MCP clients reach this node on: scheme, host and any
    /// port, with no path and no trailing slash (for example
    /// `https://qos.example.com`). The issuer, the resource identifier
    /// (`{public_url}/api/v3/mcp`) and the browser-origin check on the consent
    /// form all come from this one value.
    pub public_url: String,

    /// The redirect URIs an MCP client may name, matched as exact strings.
    ///
    /// Client identifiers are any non-empty string, so this list is the whole of
    /// what a client has to be configured with. An authorization request whose
    /// `redirect_uri` is not one of these is refused without a redirect.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirect_uris: Vec<String>,
}

/// Top-level configuration file for LibreQoS.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Allocative)]
pub struct Config {
    /// Version number for the configuration file.
    /// This will be set to "1.5". Versioning will make
    /// it easier to handle schema updates moving forward.
    pub version: String,

    /// Directory in which LibreQoS is installed
    pub lqos_directory: String,

    /// Directory in which LibreQoS stores machine-managed runtime state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_directory: Option<String>,

    /// Node ID - uniquely identifies this shaper.
    pub node_id: String,

    /// Node name - human-readable name for this shaper.
    pub node_name: String,

    /// Optional QoO profile id (loaded from `qoo_profiles.json`) used for QoO/QoQ scoring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qoo_profile_id: Option<String>,

    /// Optional RTT thresholds used for RTT color scaling in the UI.
    ///
    /// Defaults to the executive-dashboard ramp: 0ms=green, 100ms=yellow, 200ms=red.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_thresholds: Option<RttThresholds>,

    /// Packet capture time
    pub packet_capture_time: usize,

    /// Tuning instructions
    pub tuning: Tunables,

    /// Bridge configuration
    pub bridge: Option<super::bridge::BridgeConfig>,

    /// DPDK bridge dataplane settings (E2 stats + health). Optional so
    /// kernel-dataplane configurations are untouched; the section's
    /// presence activates the analytics polling actors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataplane_bridge: Option<super::dataplane_bridge::DataplaneBridgeConfig>,

    /// Single-interface configuration
    pub single_interface: Option<super::bridge::SingleInterfaceConfig>,

    /// Queue Definition data (originally from ispConfig.py)
    pub queues: super::queues::QueueConfig,

    /// Host CPU power posture (`[power] profile`; turbo is always off). The
    /// section is optional and defaults to `balanced`.
    #[serde(default)]
    pub power: super::power::PowerConfig,

    /// Long-term stats configuration
    pub long_term_stats: super::long_term_stats::LongTermStats,

    /// Local API authentication configuration.
    #[serde(default)]
    pub local_api: super::local_api::LocalApiConfig,

    /// MCP OAuth authorization-server settings. Absent means the OAuth surface
    /// is disabled: only the local API key authorises `/api/v3/mcp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_oauth: Option<McpOauthConfig>,

    /// IP Range definitions
    pub ip_ranges: super::ip_ranges::IpRanges,

    /// Inbound block list (MVP, GitHub issue #339): CIDR prefixes
    /// (`"203.0.113.0/24"`) whose inbound traffic the dataplane drops.
    ///
    /// Additive and optional: a config without the key loads with an EMPTY list
    /// (no schema bump, no migration), and an empty list never serializes. This
    /// value is the operator's source of truth; the list reaches a running
    /// bridge only on the wire (`DataplaneTransaction::blocked_prefixes`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_prefixes: Vec<String>,

    /// The `[dataplane]` operator facts (card
    /// `docs/lqos_conf_single_source_card.md` §3; `deny_unknown_fields` scoped to
    /// that struct only). `None` = absent (a legacy box); the global v15 stays
    /// tolerant.
    #[serde(default)]
    pub dataplane: Option<super::dataplane::DataplaneConfig>,

    /// Dynamic circuits configuration.
    ///
    /// Optional so older configs without this section still deserialize cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_circuits: Option<super::dynamic_circuits::DynamicCircuitsConfig>,

    /// RADIUS accounting configuration.
    ///
    /// Optional so older configs without this section still deserialize cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius_accounting: Option<super::radius_accounting::RadiusAccountingConfig>,

    /// Network flows configuration
    pub flows: Option<super::flows::FlowConfig>,

    /// Integration Common Variables
    #[serde(default)]
    pub integration_common: super::integration_common::IntegrationConfig,

    /// Shared topology compiler settings.
    #[serde(default)]
    pub topology: super::topology::TopologyConfig,

    /// Runtime-only topology-source state (conflict/origin). Never serialized
    /// to `lqos.conf`; `Config::load` populates it.
    #[serde(skip, default)]
    pub topology_source_runtime: super::topology::TopologySourceRuntime,

    /// `[maintenance_window]` (`lqos-8h8`) — the control-plane publish gate.
    #[serde(default)]
    pub maintenance_window: super::maintenance_window::MaintenanceWindowConfig,

    /// AP polling configuration (`[ap_polling]`). Optional; a config without
    /// the section is the disabled default and is not serialized.
    #[serde(
        default,
        skip_serializing_if = "super::ap_polling::ApPollingConfig::is_default"
    )]
    pub ap_polling: super::ap_polling::ApPollingConfig,

    /// Peer coordination configuration (`[peer_coordination]`). Optional; a
    /// config without the section is the disabled default and is not
    /// serialized.
    #[serde(
        default,
        skip_serializing_if = "super::peer_coordination::PeerCoordinationConfig::is_default"
    )]
    pub peer_coordination: super::peer_coordination::PeerCoordinationConfig,

    /// Dedicated Mikrotik IPv6 enrichment secrets/config path.
    #[serde(default)]
    pub mikrotik_ipv6: super::mikrotik_ipv6::MikrotikIpv6Config,

    /// Splynx Integration configuration. Optional so older configs without this
    /// section still deserialize cleanly.
    #[serde(default)]
    pub splynx_integration: super::splynx_integration::SplynxIntegration,

    /// Netzur Integration configuration. Optional so older configs without this
    /// section still deserialize cleanly.
    pub netzur_integration: Option<super::netzur_integration::NetzurIntegration>,

    /// ISPBox Integration configuration. Optional so older configs without this
    /// section still deserialize cleanly.
    pub ispbox_integration: Option<super::ispbox_integration::IspboxIntegration>,

    /// VISP Integration configuration. Optional so older configs without this
    /// section still deserialize cleanly.
    pub visp_integration: Option<super::visp_integration::VispIntegration>,

    /// UISP Integration
    #[serde(default)]
    pub uisp_integration: super::uisp_integration::UispIntegration,

    /// Powercode Integration
    #[serde(default)]
    pub powercode_integration: super::powercode_integration::PowercodeIntegration,

    /// Sonar Integration
    #[serde(default)]
    pub sonar_integration: super::sonar_integration::SonarIntegration,

    /// InfluxDB Configuration
    pub influxdb: Option<super::influxdb::InfluxDbConfig>,

    /// WispGate Integration
    pub wispgate_integration: Option<super::wispgate::WispGateIntegration>,

    /// Option to disable the webserver for headless/CLI operation
    pub disable_webserver: Option<bool>,

    /// Listen options for the webserver
    pub webserver_listen: Option<String>,

    /// Optional HTTPS/Caddy configuration for the WebUI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssl: Option<SslConfig>,

    /// Controls whether an operator-provided cobrand image should be shown in the WebUI.
    #[serde(default)]
    pub display_cobrand: bool,

    /// Node-wide default UI language for the web UI, as a locale tag (`"es"`,
    /// `"es-MX"`). Absent means "no operator default": each browser falls back
    /// to its `Accept-Language`, then to English. The language a browser has
    /// chosen (the `lqos_lang` cookie) always wins over this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_language: Option<String>,

    /// Support for Tornado/Auto-rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stormguard: Option<stormguard::StormguardConfig>,

    /// Disable ICMP Ping Monitoring for Devices in the hosts view
    pub disable_icmp_ping: Option<bool>,

    /// Exclude efficiency cores (E-cores) from CPU assignment / shaping where possible.
    ///
    /// On hybrid CPUs, this tries several detection methods, caches the resolved
    /// P-core/E-core split under the LibreQoS runtime directory, and restricts
    /// shaping/XDP CPU assignment to performance cores when the split is trustworthy.
    #[serde(default = "default_true")]
    pub exclude_efficiency_cores: bool,

    /// Enable per-circuit TemporalHeatmap collection.
    #[serde(default = "default_true")]
    pub enable_circuit_heatmaps: bool,

    /// Enable per-site TemporalHeatmap collection.
    #[serde(default = "default_true")]
    pub enable_site_heatmaps: bool,

    /// Enable per-ASN TemporalHeatmap collection.
    #[serde(default = "default_true")]
    pub enable_asn_heatmaps: bool,

    /// T1 named legacy escape (t1_tree_repoint_derivation T1b): when true,
    /// the dashboard tree store is populated from the legacy `network.json`
    /// instead of the v3 compiler artifact
    /// (`state/shaping/dataplane_transaction.json`). Default (unset/false):
    /// the artifact is the only tree source — no implicit legacy fallback.
    #[serde(default)]
    pub legacy_network_json_tree: bool,

    /// lqos-74t.207.2: operator names for the dataplane ports, keyed by PCI
    /// address (`"0000:03:00.0" = "Uplink"`). See `port_aliases.rs`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub port_aliases: std::collections::BTreeMap<String, String>,
}

impl Config {
    /// Calculate a node ID based on the machine ID. If Machine ID is unavailable,
    /// generate a random UUID.
    pub fn calculate_node_id() -> String {
        if let Ok(machine_id) = std::fs::read_to_string("/etc/machine-id") {
            let hash = sha2::Sha256::new().chain(machine_id).finalize();
            crate::hex_encoding::encode_hex_lower(hash)
        } else {
            Uuid::new_v4().to_string()
        }
    }

    /// The active source for producer routing. A degraded source conflict
    /// returns `None` so no producer runs; the status view still exposes the
    /// retained `topology.source` on rows 13/14.
    pub fn active_topology_source(&self) -> Option<super::topology::TopologySource> {
        if self.topology_source_runtime.conflict.is_some() {
            None
        } else {
            self.topology.source
        }
    }

    /// Resolves the AP polling SNMP community, falling back to the existing
    /// global `[sonar_integration].snmp_community` when `community` is empty.
    pub fn ap_polling_community(&self) -> &str {
        self.ap_polling
            .effective_community(&self.sonar_integration.snmp_community)
    }

    /// Display name for the selected source (retained on a row-13/14 conflict).
    pub fn topology_source_label(&self) -> Option<&'static str> {
        self.topology
            .source
            .map(super::topology::TopologySource::display_name)
    }

    /// Derive the legacy `enable_*` flags from `[topology].source`.
    ///
    /// An existing selected integration's flag is true; the two file sources
    /// have all seven false. Option sections that are absent stay absent (the
    /// flag is false); sections/credentials are never created or cleared.
    pub fn normalize_topology_source_flags(&mut self) {
        use super::topology::TopologySource;

        let selected = self.topology.source;
        self.uisp_integration.enable_uisp = selected == Some(TopologySource::Uisp);
        self.splynx_integration.enable_splynx = selected == Some(TopologySource::Splynx);
        self.powercode_integration.enable_powercode = selected == Some(TopologySource::Powercode);
        self.sonar_integration.enable_sonar = selected == Some(TopologySource::Sonar);

        // Option sections: normalise only an existing section. A missing
        // section means its flag is false; never create a section here (the
        // card requires sections/credentials to be untouched).
        if let Some(integration) = self.netzur_integration.as_mut() {
            integration.enable_netzur = selected == Some(TopologySource::Netzur);
        }

        if let Some(integration) = self.ispbox_integration.as_mut() {
            integration.enable_ispbox = selected == Some(TopologySource::Ispbox);
        }

        if let Some(integration) = self.visp_integration.as_mut() {
            integration.enable_visp = selected == Some(TopologySource::Visp);
        }

        if let Some(integration) = self.wispgate_integration.as_mut() {
            integration.enable_wispgate = selected == Some(TopologySource::Wispgate);
        }
    }

    /// Test is a configuration is valid.
    pub fn validate(&self) -> Result<(), String> {
        if self.bridge.is_some() && self.single_interface.is_some() {
            return Err(
                "Configuration file may not contain both a bridge and a single-interface section."
                    .to_string(),
            );
        }
        if let Some(bridge) = &self.bridge {
            validate_interface_mtu("bridge.mtu", bridge.mtu)?;
            bridge.validate_wires()?;
        }
        if let Some(single_interface) = &self.single_interface {
            validate_interface_mtu("single_interface.mtu", single_interface.mtu)?;
        }
        if self.version.trim() != "1.5" {
            return Err(format!(
                "Configuration file is at version [{}], but this version of lqos only supports version 1.5.0",
                self.version
            ));
        }
        if self.node_id.is_empty() {
            return Err("Node ID must be set".to_string());
        }
        if self
            .state_directory
            .as_deref()
            .is_some_and(|path| path.trim().is_empty())
        {
            return Err("state_directory must not be empty when configured".to_string());
        }
        if self.mikrotik_ipv6.config_path.trim().is_empty() {
            return Err("mikrotik_ipv6.config_path must not be empty".to_string());
        }
        if let Some(rtt) = &self.rtt_thresholds {
            if rtt.red_ms == 0 {
                return Err("rtt_thresholds.red_ms must be > 0".to_string());
            }
            if rtt.green_ms > rtt.yellow_ms || rtt.yellow_ms > rtt.red_ms {
                return Err(
                    "rtt_thresholds must satisfy green_ms <= yellow_ms <= red_ms".to_string(),
                );
            }
        }
        if let Some(ssl) = &self.ssl
            && let Some(hostname) = ssl.external_hostname.as_deref()
            && normalize_external_hostname(hostname)?.is_none()
        {
            return Err("ssl.external_hostname must not be empty when configured".to_string());
        }
        if let Some(multiplier) = self.integration_common.ethernet_port_limit_multiplier
            && (!multiplier.is_finite() || multiplier <= 0.0 || multiplier > 1.0)
        {
            return Err(
                "integration_common.ethernet_port_limit_multiplier must satisfy 0 < value <= 1"
                    .to_string(),
            );
        }
        super::topology::validate_topology_selection(
            self.topology.source,
            &self.topology.compile_mode,
        )?;
        let airmax_flexible_frame_download_ratio =
            self.uisp_integration.airmax_flexible_frame_download_ratio;
        if !airmax_flexible_frame_download_ratio.is_finite()
            || airmax_flexible_frame_download_ratio <= 0.0
            || airmax_flexible_frame_download_ratio >= 1.0
        {
            return Err(
                "uisp_integration.airmax_flexible_frame_download_ratio must satisfy 0 < value < 1"
                    .to_string(),
            );
        }
        // Validate that default_sqm is not empty to prevent incomplete TC commands
        if self.queues.default_sqm.trim().is_empty() {
            return Err("default_sqm cannot be empty. The v3 DPDK pipeline supports 'cake diffserv4'.".to_string());
        }
        // NOTE: the bandwidth fields are NOT range-validated here. A
        // non-positive / non-finite value means "no explicit root" — the engine's
        // own semantics — and is IGNORED by `bandwidth_mbps()` (falling through
        // [dataplane] -> [queues] -> the default). A control-plane-only reject
        // would itself be the divergence (the engine is the shaping authority).
        if let Some(stormguard) = &self.stormguard {
            stormguard.validate()?;
        }
        if let Some(dynamic_circuits) = &self.dynamic_circuits {
            dynamic_circuits.validate()?;
        }
        if let Some(radius_accounting) = &self.radius_accounting {
            radius_accounting.validate()?;
        }
        self.maintenance_window.validate()?;
        self.ap_polling.validate()?;
        self.peer_coordination.validate()?;
        self.check_blocked_prefixes()?;
        if let Some(flows) = &self.flows {
            flows.validate()?;
        }
        Ok(())
    }

    /// Loads and validates a config from a TOML string (the loader's parse step).
    pub fn load_from_string(s: &str) -> Result<Self, String> {
        let normalized = normalize_splynx_compat_keys(s)?;
        let mut config: Config =
            toml::from_str(&normalized).map_err(|e| format!("Error parsing config: {}", e))?;
        config.normalize_and_validate_blocked_prefixes()?;
        config.normalize_ui_language();
        config.validate()?;
        Ok(config)
    }

    /// The configured block list in validated form, in operator order.
    ///
    /// A malformed entry is SKIPPED (and warned about) here; [`Config::validate`]
    /// is the gate that refuses such a config, so this cannot happen for a
    /// `Config` that came through [`Config::load_from_string`] — the one path a
    /// running `lqosd` uses. Keeping the read lenient makes the producer total.
    pub fn blocked_prefixes_parsed(&self) -> Vec<BlockedPrefix> {
        self.blocked_prefixes
            .iter()
            .filter_map(|entry| match parse_blocked_prefix(entry) {
                Ok(prefix) => Some(prefix),
                Err(error) => {
                    warn!("{error}; the entry is left out of the dataplane list");
                    None
                }
            })
            .collect()
    }

    /// The block list's ONE gate, shared by the LOAD path and the SAVE path:
    /// normalize (drop exact duplicates on parsed identity, keeping the first
    /// spelling and the operator's order), then refuse the first remaining
    /// malformed entry with the parser's own message.
    ///
    /// `load_from_string` runs it before `Config::validate` (whose read-only
    /// loop delegates to [`Config::check_blocked_prefixes`]), and `lqosd`'s
    /// config route runs it before persisting — one rule, not a copy.
    pub fn normalize_and_validate_blocked_prefixes(&mut self) -> Result<(), String> {
        self.normalize_blocked_prefixes();
        self.check_blocked_prefixes()
    }

    /// The read-only block-list check: the first malformed entry is refused with
    /// the strict parser's own message (which names the entry and the fix).
    fn check_blocked_prefixes(&self) -> Result<(), String> {
        for entry in &self.blocked_prefixes {
            parse_blocked_prefix(entry)?;
        }
        Ok(())
    }

    /// Drops EXACTLY duplicate `blocked_prefixes` entries, keeping the FIRST
    /// occurrence's spelling and the operator's order (issue #339 U1).
    ///
    /// Identity is the PARSED prefix (family, network address, prefix length),
    /// and the parse is strict, so an entry with host bits set never merges into
    /// a neighbour: it stays for [`Config::validate`] to refuse by name.
    /// Normalizing must not silently shorten a list the operator is about to be
    /// told to fix.
    ///
    /// Public because the SAVE path owes the same normalization: loading a
    /// config normalizes then validates, and `lqosd`'s config route must write
    /// what a load would accept (issue #339 U5) — one rule, not a copy.
    pub fn normalize_blocked_prefixes(&mut self) {
        let mut seen: std::collections::HashSet<(bool, IpAddr, u8)> =
            std::collections::HashSet::new();
        self.blocked_prefixes
            .retain(|entry| match parse_blocked_prefix(entry) {
                Ok(prefix) => seen.insert((
                    prefix.address.is_ipv4(),
                    prefix.address,
                    prefix.prefix_len,
                )),
                Err(_) => true,
            });
    }

    /// Lowercases `ui_language` and drops it when it is not a locale tag.
    ///
    /// Side effects: warns when it drops a value.
    fn normalize_ui_language(&mut self) {
        let Some(raw) = self.ui_language.as_deref() else {
            return;
        };
        let normalized = raw.trim().to_ascii_lowercase();
        if is_locale_tag(&normalized) {
            self.ui_language = Some(normalized);
            return;
        }
        warn!("ui_language {raw:?} is not a locale tag; ignoring it");
        self.ui_language = None;
    }
}

/// True for a BCP-47-shaped tag: a 2–3 letter primary subtag followed by
/// optional `-`/`_`-separated alphanumeric subtags of 2–8 characters.
fn is_locale_tag(tag: &str) -> bool {
    let mut subtags = tag.split(['-', '_']);
    let Some(primary) = subtags.next() else {
        return false;
    };
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    subtags.all(|subtag| {
        (2..=8).contains(&subtag.len()) && subtag.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Normalizes historical misspellings of Splynx keys in the TOML configuration.
///
/// This operates purely in-memory so existing installations don't have their `/etc/lqos.conf`
/// rewritten just by upgrading. The canonical schema uses:
/// - `[splynx_integration]`
/// - `enable_splynx = true/false`
///
/// Compatibility shims accepted:
/// - `[spylnx_integration]`
/// - `enable_spylnx = true/false`
fn normalize_splynx_compat_keys(raw: &str) -> Result<String, String> {
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("Error parsing config: {}", e))?;

    // Section rename: [spylnx_integration] -> [splynx_integration]
    if doc.get("splynx_integration").is_none() {
        if let Some(item) = doc.remove("spylnx_integration") {
            doc.insert("splynx_integration", item);
        }
    } else if doc.get("spylnx_integration").is_some() {
        // If both exist, prefer the canonical section.
        doc.remove("spylnx_integration");
    }

    // Key rename inside the section: enable_spylnx -> enable_splynx
    if let Some(table) = doc
        .get_mut("splynx_integration")
        .and_then(|item| item.as_table_mut())
    {
        if table.get("enable_splynx").is_none() {
            if let Some(item) = table.remove("enable_spylnx") {
                table.insert("enable_splynx", item);
            }
        } else if table.get("enable_spylnx").is_some() {
            // If both exist, prefer the canonical key.
            table.remove("enable_spylnx");
        }
    }

    Ok(doc.to_string())
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: "1.5".to_string(),
            lqos_directory: "/opt/libreqos/src".to_string(),
            state_directory: Some("/opt/libreqos/state".to_string()),
            node_id: Self::calculate_node_id(),
            node_name: "LibreQoS".to_string(),
            qoo_profile_id: None,
            rtt_thresholds: None,
            tuning: Tunables::default(),
            bridge: Some(super::bridge::BridgeConfig::default()),
            dataplane_bridge: None,
            single_interface: None,
            queues: super::queues::QueueConfig::default(),
            power: super::power::PowerConfig::default(),
            long_term_stats: super::long_term_stats::LongTermStats::default(),
            local_api: super::local_api::LocalApiConfig::default(),
            mcp_oauth: None,
            ip_ranges: super::ip_ranges::IpRanges::default(),
            blocked_prefixes: Vec::new(),
            dataplane: None,
            dynamic_circuits: None,
            radius_accounting: None,
            integration_common: super::integration_common::IntegrationConfig::default(),
            topology: super::topology::TopologyConfig::default(),
            topology_source_runtime: super::topology::TopologySourceRuntime::default(),
            maintenance_window: super::maintenance_window::MaintenanceWindowConfig::default(),
            ap_polling: super::ap_polling::ApPollingConfig::default(),
            peer_coordination: super::peer_coordination::PeerCoordinationConfig::default(),
            mikrotik_ipv6: super::mikrotik_ipv6::MikrotikIpv6Config::default(),
            splynx_integration: super::splynx_integration::SplynxIntegration::default(),
            netzur_integration: Some(super::netzur_integration::NetzurIntegration::default()),
            ispbox_integration: None,
            visp_integration: Some(super::visp_integration::VispIntegration::default()),
            uisp_integration: super::uisp_integration::UispIntegration::default(),
            powercode_integration: super::powercode_integration::PowercodeIntegration::default(),
            sonar_integration: super::sonar_integration::SonarIntegration::default(),
            wispgate_integration: None,
            influxdb: None,
            packet_capture_time: 10,
            flows: None,
            disable_webserver: None,
            webserver_listen: None,
            ssl: None,
            display_cobrand: false,
            ui_language: None,
            stormguard: None,
            disable_icmp_ping: Some(false),
            exclude_efficiency_cores: true,
            enable_circuit_heatmaps: true,
            enable_site_heatmaps: true,
            enable_asn_heatmaps: true,
            legacy_network_json_tree: false,
            port_aliases: std::collections::BTreeMap::new(),
        }
    }
}

impl Config {
    /// Returns the resolved state-directory path for machine-managed runtime files.
    pub fn resolved_state_directory(&self) -> PathBuf {
        self.state_directory
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| Self::default_state_directory_for(&self.lqos_directory))
    }

    fn default_state_directory_for(lqos_directory: &str) -> PathBuf {
        let base = Path::new(lqos_directory);
        if base
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "src")
            && let Some(parent) = base.parent()
        {
            return parent.join("state");
        }
        base.join("state")
    }

    /// Returns the configured Mikrotik IPv6 secrets/config path.
    pub fn resolved_mikrotik_ipv6_config_path(&self) -> PathBuf {
        PathBuf::from(self.mikrotik_ipv6.config_path.trim())
    }

    /// Returns the preferred topology-state path for `filename`.
    pub fn topology_state_file_path(&self, filename: &str) -> PathBuf {
        self.resolved_state_directory()
            .join("topology")
            .join(filename)
    }

    /// Returns the preferred shaping-state path for `filename`.
    pub fn shaping_state_file_path(&self, filename: &str) -> PathBuf {
        self.resolved_state_directory()
            .join("shaping")
            .join(filename)
    }

    /// Returns the preferred stats-state path for `filename`.
    pub fn stats_state_file_path(&self, filename: &str) -> PathBuf {
        self.resolved_state_directory().join("stats").join(filename)
    }

    /// Returns the preferred cache-state path for `filename`.
    pub fn cache_state_file_path(&self, filename: &str) -> PathBuf {
        self.resolved_state_directory().join("cache").join(filename)
    }

    /// Returns the preferred debug-state path for `filename`.
    pub fn debug_state_file_path(&self, filename: &str) -> PathBuf {
        self.resolved_state_directory().join("debug").join(filename)
    }

    /// Returns the quarantine directory for stale runtime artifacts.
    pub fn quarantine_state_directory_path(&self) -> PathBuf {
        self.resolved_state_directory().join("quarantine")
    }

    /// Returns the quarantine directory for legacy runtime artifacts encountered during upgrade.
    pub fn legacy_quarantine_directory_path(&self) -> PathBuf {
        self.quarantine_state_directory_path().join("legacy")
    }

    /// Returns the legacy root path for a machine-managed runtime file.
    pub fn legacy_runtime_file_path(&self, filename: &str) -> PathBuf {
        Path::new(&self.lqos_directory).join(filename)
    }

    /// Returns the canonical read path for a topology runtime file.
    pub fn topology_state_read_path(&self, filename: &str) -> PathBuf {
        self.topology_state_file_path(filename)
    }

    /// Returns the canonical read path for a shaping runtime file.
    pub fn shaping_state_read_path(&self, filename: &str) -> PathBuf {
        self.shaping_state_file_path(filename)
    }

    /// Returns the canonical read path for a stats runtime file.
    pub fn stats_state_read_path(&self, filename: &str) -> PathBuf {
        self.stats_state_file_path(filename)
    }

    /// Returns the canonical read path for a cache runtime file.
    pub fn cache_state_read_path(&self, filename: &str) -> PathBuf {
        self.cache_state_file_path(filename)
    }

    /// Returns the explicitly configured shared topology compile mode, when set.
    pub fn shared_topology_compile_mode(&self) -> Option<&'static str> {
        super::topology::normalize_topology_compile_mode(&self.topology.compile_mode)
    }

    /// Returns the topology compile mode that UISP should use during the transition period.
    pub fn resolved_topology_compile_mode_for_uisp(&self) -> &'static str {
        self.shared_topology_compile_mode()
            .filter(|mode| {
                super::topology::integration_supports_topology_compile_mode("uisp", mode)
            })
            .or_else(|| {
                super::topology::normalize_supported_topology_compile_mode(
                    "uisp",
                    &self.uisp_integration.strategy,
                )
            })
            .unwrap_or("full")
    }

    /// Returns the topology compile mode that Splynx should use during the transition period.
    pub fn resolved_topology_compile_mode_for_splynx(&self) -> &'static str {
        self.shared_topology_compile_mode()
            .filter(|mode| {
                super::topology::integration_supports_topology_compile_mode("splynx", mode)
            })
            .or_else(|| {
                super::topology::normalize_supported_topology_compile_mode(
                    "splynx",
                    &self.splynx_integration.strategy,
                )
            })
            .unwrap_or("ap_site")
    }

    /// Returns the topology compile mode that Sonar should use.
    pub fn resolved_topology_compile_mode_for_sonar(&self) -> &'static str {
        self.shared_topology_compile_mode()
            .filter(|mode| {
                super::topology::integration_supports_topology_compile_mode("sonar", mode)
            })
            .unwrap_or("full")
    }

    /// Calculate the interface facing the Internet
    pub fn internet_interface(&self) -> String {
        if let Some(bridge) = &self.bridge {
            bridge
                .wires
                .first()
                .map(|w| w.to_internet.clone())
                .unwrap_or_else(|| bridge.to_internet.clone())
        } else if let Some(single_interface) = &self.single_interface {
            single_interface.interface.clone()
        } else {
            panic!("No internet interface configured")
        }
    }

    /// Calculate the interface facing the ISP
    pub fn isp_interface(&self) -> String {
        if let Some(bridge) = &self.bridge {
            bridge
                .wires
                .first()
                .map(|w| w.to_network.clone())
                .unwrap_or_else(|| bridge.to_network.clone())
        } else if let Some(single_interface) = &self.single_interface {
            single_interface.interface.clone()
        } else {
            panic!("No ISP interface configured")
        }
    }

    /// The box's root shaper bandwidth `(download, upload)` in Mbps — the
    /// SINGLE SOURCE for the CONTROL PLANE (card
    /// `docs/lqos_conf_single_source_card.md` §3).
    ///
    /// Prefers the v3 `[dataplane]` (`download_mbps`/`upload_mbps`); falls back
    /// to the legacy `[queues]` `downlink_bandwidth_mbps`/`uplink_bandwidth_mbps`
    /// during the transition (a legacy box, or one the §7 fold has not yet
    /// migrated). New code reads THIS, never the `[queues]` fields directly, so
    /// the operator's single source is the one the control plane honours.
    ///
    /// Mirrors `bridge_rs::config::download_mbps()`/`upload_mbps()`'s resolution
    /// (typed `bridge.conf` → lqos.conf → env → 1000): the control plane and the
    /// engine must resolve the SAME fact. They fold TOGETHER — a control plane
    /// that preferred `[dataplane]` while the engine still read `[queues]` would
    /// diverge (the dashboard/spike guard vs the shaper).
    pub fn bandwidth_mbps(&self) -> (f64, f64) {
        // A non-positive / non-finite value means "no explicit root" — the
        // engine's own semantics (`parse_mbps` + `as_bps() > 0`). IGNORE it and
        // fall through [dataplane] -> [queues] -> the compiled default, per
        // direction. This keeps the control plane and the engine on ONE
        // resolution (a CP-only reject would BE the divergence), and the returned
        // value is always valid so the integer consumers' casts are safe.
        const DEFAULT_MBPS: f64 = 1_000.0;
        let valid = |value: f64| value.is_finite() && value > 0.0;
        let dataplane = self.dataplane.as_ref();
        let download = dataplane
            .map(|dataplane| dataplane.download_mbps)
            .filter(|value| valid(*value))
            .or_else(|| Some(self.queues.downlink_bandwidth_mbps).filter(|value| valid(*value)))
            .unwrap_or(DEFAULT_MBPS);
        let upload = dataplane
            .map(|dataplane| dataplane.upload_mbps)
            .filter(|value| valid(*value))
            .or_else(|| Some(self.queues.uplink_bandwidth_mbps).filter(|value| valid(*value)))
            .unwrap_or(DEFAULT_MBPS);
        (download, upload)
    }
}

#[cfg(test)]
mod test {
    use super::super::bridge::{BridgeConfig, SingleInterfaceConfig};
    use super::super::dataplane::DataplaneConfig;
    use super::{BlockedPrefix, Config, RttThresholds, SslConfig, normalize_external_hostname, parse_blocked_prefix};
    use crate::etc::v15::{TopologySource, TopologySourceConflict};

    fn remove_sections(raw: &str, sections: &[&str]) -> String {
        let mut output = Vec::new();
        let mut skip_section = false;

        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                let section_name = &trimmed[1..trimmed.len() - 1];
                skip_section = sections.iter().any(|section| {
                    section_name == *section
                        || section_name.strip_prefix(&format!("{section}.")).is_some()
                });
            }

            if !skip_section {
                output.push(line);
            }
        }

        output.join("\n")
    }

    fn remove_keys(raw: &str, keys: &[&str]) -> String {
        raw.lines()
            .filter(|line| {
                let trimmed = line.trim_start();
                !keys
                    .iter()
                    .any(|key| trimmed.starts_with(&format!("{key} =")))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn load_example() {
        let config = Config::load_from_string(include_str!("example.toml"))
            .expect("Cannot read example toml file");
        assert_eq!(config.version, "1.5");
        assert_eq!(
            config.topology.source,
            Some(TopologySource::ShapedDevices)
        );
        assert_eq!(
            config.ui_language, None,
            "the example ships no operator default"
        );
    }

    /// Issue #339 U1: the block list is additive — a config without the key
    /// loads with an EMPTY list and an empty list is never written back, so an
    /// existing `lqos.conf` is unchanged by a round-trip.
    #[test]
    fn blocked_prefixes_default_empty_and_round_trip() {
        let config = Config::load_from_string(include_str!("example.toml"))
            .expect("a config without blocked_prefixes parses");
        assert!(
            config.blocked_prefixes.is_empty(),
            "absent key = no block list"
        );
        let saved = toml::to_string_pretty(&config).expect("the save path serializes");
        assert!(
            !saved.contains("blocked_prefixes"),
            "an empty block list is not serialized: {saved}"
        );

        let mut config = config;
        config.blocked_prefixes = vec![
            "203.0.113.0/24".to_string(),
            "2001:db8::/32".to_string(),
        ];
        let saved = toml::to_string_pretty(&config).expect("the save path serializes");
        let reloaded = Config::load_from_string(&saved).expect("the saved config reloads");
        assert_eq!(
            reloaded.blocked_prefixes, config.blocked_prefixes,
            "the list survives the save path in operator order"
        );
    }

    /// Issue #339 U1: both families parse, whitespace padding is tolerated, and
    /// the parsed form carries the network address (what the wire encodes).
    #[test]
    fn blocked_prefix_entries_parse_in_both_families() {
        let cases = [
            (
                "203.0.113.0/24",
                BlockedPrefix {
                    address: "203.0.113.0".parse().expect("v4 address"),
                    prefix_len: 24,
                },
            ),
            (
                "2001:db8::/32",
                BlockedPrefix {
                    address: "2001:db8::".parse().expect("v6 address"),
                    prefix_len: 32,
                },
            ),
            (
                " 10.0.0.0 / 8 ",
                BlockedPrefix {
                    address: "10.0.0.0".parse().expect("v4 address"),
                    prefix_len: 8,
                },
            ),
        ];
        for (entry, expected) in cases {
            assert_eq!(
                parse_blocked_prefix(entry).expect(entry),
                expected,
                "{entry} parses to its network form"
            );
        }
    }

    /// Issue #339 U1: every refusal names the field and the actual mistake, so
    /// an operator can fix the line without guessing.
    #[test]
    fn blocked_prefix_entries_are_refused_with_the_reason() {
        let cases = [
            ("0.0.0.0/0", "/0"),
            ("::/0", "/0"),
            ("10.0.0.0", "not a CIDR"),
            ("not-an-address/24", "valid IPv4 or IPv6 address"),
            ("10.0.0.0/33", "longer than IPv4 (32)"),
            ("2001:db8::/129", "longer than IPv6 (128)"),
            ("192.168.0.5/24", "host bits set"),
        ];
        for (entry, needle) in cases {
            let error = parse_blocked_prefix(entry).expect_err(entry);
            assert!(
                error.contains("blocked_prefixes") && error.contains(needle),
                "{entry} must be refused naming {needle:?}: {error}"
            );
        }
        // Review REV-T2: the host-bits refusal must also NAME the enclosing
        // network (acceptance 1) — the loop above cannot pin it, because the
        // `unwrap_or_else` fallback still contains "host bits set".
        let error = parse_blocked_prefix("192.168.0.5/24").expect_err("host bits refused");
        assert!(
            error.contains("192.168.0.0/24"),
            "the refusal must name the enclosing network, got: {error}"
        );
    }

    /// Issue #339 U1: the load path refuses a malformed or whole-family entry,
    /// so an unusable list can never reach the dataplane (the plan's
    /// fail-stable rule: never publish an accidentally empty block table).
    #[test]
    fn load_refuses_a_malformed_or_whole_family_block_entry() {
        for entry in ["0.0.0.0/0", "::/0", "192.168.0.5/24", "nonsense"] {
            let raw = format!(
                "blocked_prefixes = [{entry:?}]\n{}",
                include_str!("example.toml")
            );
            let error = Config::load_from_string(&raw)
                .expect_err(&format!("{entry} must be refused"));
            assert!(error.contains("blocked_prefixes"), "{entry}: {error}");
        }
    }

    /// Issue #339 U1: equal prefixes are deduplicated at load, the FIRST
    /// occurrence's SPELLING wins and stays in its ORIGINAL position, and the
    /// operator's order is otherwise untouched.
    ///
    /// Review REV-T3: the pair below is the interesting one — the two IPv6
    /// entries are DIFFERENT SPELLINGS of the same network (`0DB8` vs `db8`),
    /// not byte-identical, so a regression that dedupes by raw string (or that
    /// sorts/reorders) is distinguishable. Identity is the PARSED prefix.
    #[test]
    fn load_dedupes_equal_block_entries_and_keeps_the_first_spelling_in_place() {
        let raw = format!(
            "blocked_prefixes = [\"203.0.113.0/24\", \"2001:0DB8::/32\", \
             \"2001:db8::/32\", \"203.0.113.0/24\"]\n{}",
            include_str!("example.toml")
        );
        let config = Config::load_from_string(&raw).expect("a valid list loads");
        assert_eq!(
            config.blocked_prefixes,
            vec!["203.0.113.0/24".to_string(), "2001:0DB8::/32".to_string()],
            "the duplicates drop; the FIRST spelling (0DB8) survives in place"
        );
        assert_eq!(
            config.blocked_prefixes_parsed(),
            vec![
                BlockedPrefix {
                    address: "203.0.113.0".parse().expect("v4 address"),
                    prefix_len: 24,
                },
                BlockedPrefix {
                    address: "2001:db8::".parse().expect("v6 address"),
                    prefix_len: 32,
                },
            ],
            "the producer reads the surviving prefixes in operator order"
        );
    }

    /// Issue #339 U1 (review REV-T4): `blocked_prefixes_parsed` is the one
    /// producer read of the list, and it is deliberately TOTAL — a malformed
    /// entry in a directly-built `Config` (the fields are public) is SKIPPED,
    /// never a panic and never a reorder of the entries around it. The load
    /// path cannot produce such a config; this pins the belt-and-braces arm.
    #[test]
    fn blocked_prefixes_parsed_skips_a_malformed_entry_and_keeps_order() {
        let mut config = Config::load_from_string(&format!(
            "blocked_prefixes = [\"203.0.113.0/24\", \"2001:db8::/32\"]\n{}",
            include_str!("example.toml")
        ))
        .expect("a valid list loads");
        config
            .blocked_prefixes
            .insert(1, "not-a-cidr".to_string());
        assert_eq!(
            config.blocked_prefixes_parsed(),
            vec![
                BlockedPrefix {
                    address: "203.0.113.0".parse().expect("v4 address"),
                    prefix_len: 24,
                },
                BlockedPrefix {
                    address: "2001:db8::".parse().expect("v6 address"),
                    prefix_len: 32,
                },
            ],
            "the malformed entry is skipped and the remaining order is preserved"
        );
    }

    #[test]
    fn ui_language_is_normalized_at_load_and_malformed_values_are_dropped() {
        let with_tag = Config::load_from_string(&format!(
            "ui_language = \" ES-mx \"\n{}",
            include_str!("example.toml")
        ))
        .expect("a locale tag parses");
        assert_eq!(with_tag.ui_language.as_deref(), Some("es-mx"));

        for malformed in ["swedish", "", "e", "spanish-mexican"] {
            let config = Config::load_from_string(&format!(
                "ui_language = {malformed:?}\n{}",
                include_str!("example.toml")
            ))
            .expect("a malformed ui_language must not fail the load");
            assert_eq!(config.ui_language.as_deref(), None, "{malformed:?}");
        }
    }

    #[test]
    fn example_declares_every_topology_source() {
        let raw = include_str!("example.toml");
        for source in TopologySource::INTEGRATION_SOURCES {
            let section = source
                .integration_section()
                .expect("integration source has a section");
            assert!(
                raw.contains(&format!("[{section}]")),
                "example.toml is missing [{section}] for {source:?}"
            );
        }

        for source in TopologySource::ALL {
            let mode = source.supported_compile_modes()[0];
            let candidate = raw
                .replacen(
                    "source = \"shaped_devices\"",
                    &format!("source = \"{}\"", source.as_str()),
                    1,
                )
                .replacen(
                    "compile_mode = \"ap_site\"",
                    &format!("compile_mode = \"{mode}\""),
                    1,
                );
            let parsed = Config::load_from_string(&candidate).unwrap_or_else(|error| {
                panic!("example.toml does not parse for {source:?}: {error}")
            });
            assert_eq!(parsed.topology.source, Some(source));
        }

        let legacy = include_str!("../../../../../lqos.example");
        for source in TopologySource::INTEGRATION_SOURCES {
            let section = source
                .integration_section()
                .expect("integration source has a section");
            assert!(
                legacy.contains(&format!("[{section}]")),
                "lqos.example is missing [{section}] for {source:?}"
            );
        }
    }

    #[test]
    fn normalize_flags_derives_the_selected_source_and_keeps_credentials() {
        let mut config = Config::load_from_string(include_str!("example.toml"))
            .expect("Cannot read example toml file");
        config.uisp_integration.token = "keep-uisp".to_string();
        config.visp_integration.as_mut().unwrap().client_secret = "keep-visp".to_string();
        config.uisp_integration.enable_uisp = true;
        config.splynx_integration.enable_splynx = true;
        config.sonar_integration.enable_sonar = true;

        config.topology.source = Some(TopologySource::Visp);
        config.normalize_topology_source_flags();
        assert!(!config.uisp_integration.enable_uisp);
        assert!(!config.splynx_integration.enable_splynx);
        assert!(!config.sonar_integration.enable_sonar);
        assert!(config.visp_integration.as_ref().unwrap().enable_visp);
        assert_eq!(config.uisp_integration.token, "keep-uisp");
        assert_eq!(
            config.visp_integration.as_ref().unwrap().client_secret,
            "keep-visp"
        );

        config.topology.source = Some(TopologySource::ShapedDevices);
        config.normalize_topology_source_flags();
        assert!(!config.uisp_integration.enable_uisp);
        assert!(!config.splynx_integration.enable_splynx);
        assert!(!config.powercode_integration.enable_powercode);
        assert!(!config.sonar_integration.enable_sonar);
        assert!(!config.netzur_integration.as_ref().unwrap().enable_netzur);
        assert!(!config.ispbox_integration.as_ref().unwrap().enable_ispbox);
        assert!(!config.visp_integration.as_ref().unwrap().enable_visp);
    }

    #[test]
    fn normalize_does_not_create_missing_option_sections() {
        let mut config = Config::load_from_string(include_str!("example.toml"))
            .expect("Cannot read example toml file");
        config.netzur_integration = None;
        config.ispbox_integration = None;
        config.visp_integration = None;
        config.wispgate_integration = None;

        for source in [
            TopologySource::Netzur,
            TopologySource::Ispbox,
            TopologySource::Visp,
            TopologySource::Wispgate,
        ] {
            config.topology.source = Some(source);
            config.normalize_topology_source_flags();
            assert!(config.netzur_integration.is_none(), "{source:?}");
            assert!(config.ispbox_integration.is_none(), "{source:?}");
            assert!(config.visp_integration.is_none(), "{source:?}");
            assert!(config.wispgate_integration.is_none(), "{source:?}");
        }
    }

    #[test]
    fn active_source_is_none_on_conflict_but_label_is_retained() {
        let mut config = Config::load_from_string(include_str!("example.toml"))
            .expect("Cannot read example toml file");
        config.topology.source = Some(TopologySource::Visp);
        config.topology_source_runtime.conflict = Some(TopologySourceConflict {
            source: Some(TopologySource::Visp),
            enabled: vec!["enable_uisp".to_string()],
            message: "topology source conflict".to_string(),
        });
        assert_eq!(config.active_topology_source(), None);
        assert_eq!(config.topology_source_label(), Some("VISP"));
    }

    #[test]
    fn validate_rejects_an_unsupported_source_mode_pair() {
        let mut config = Config::load_from_string(include_str!("example.toml"))
            .expect("Cannot read example toml file");
        config.topology.source = Some(TopologySource::Visp);
        config.topology.compile_mode = "flat".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn bandwidth_mbps_prefers_dataplane_then_falls_back_to_queues() {
        // Legacy box (no [dataplane]): the [queues] values are the source.
        let mut config = Config::load_from_string(include_str!("example.toml"))
            .expect("Cannot read example toml file");
        config.dataplane = None;
        config.queues.downlink_bandwidth_mbps = 8000.0;
        config.queues.uplink_bandwidth_mbps = 5000.0;
        assert_eq!(config.bandwidth_mbps(), (8000.0, 5000.0));

        // v3 box ([dataplane] present): the v3 single source WINS.
        config.dataplane = Some(DataplaneConfig {
            download_mbps: 900.0,
            upload_mbps: 450.0,
        });
        assert_eq!(config.bandwidth_mbps(), (900.0, 450.0));

        // A decimal root rate survives the accessor (the engine accepts it too).
        config.dataplane = Some(DataplaneConfig {
            download_mbps: 12.5,
            upload_mbps: 0.5,
        });
        assert_eq!(config.bandwidth_mbps(), (12.5, 0.5));
    }

    #[test]
    fn a_nonpositive_or_nonfinite_bandwidth_falls_through_the_ladder() {
        let mut config = Config::load_from_string(include_str!("example.toml"))
            .expect("Cannot read example toml file");
        // A valid decimal [dataplane] wins.
        config.dataplane = Some(DataplaneConfig {
            download_mbps: 12.5,
            upload_mbps: 0.5,
        });
        assert_eq!(config.bandwidth_mbps(), (12.5, 0.5));

        // A non-positive / non-finite [dataplane] is IGNORED ⇒ the [queues]
        // value applies (the engine's "no explicit root" semantics).
        config.queues.downlink_bandwidth_mbps = 8000.0;
        config.queues.uplink_bandwidth_mbps = 5000.0;
        for bad in [-5.0, 0.0, f64::NAN, f64::INFINITY] {
            config.dataplane = Some(DataplaneConfig {
                download_mbps: bad,
                upload_mbps: bad,
            });
            assert_eq!(
                config.bandwidth_mbps(),
                (8000.0, 5000.0),
                "[dataplane] {bad} must fall through to [queues]"
            );
        }

        // A bad [queues] value falls through to the compiled default (1000).
        config.dataplane = None;
        config.queues.downlink_bandwidth_mbps = 0.0;
        config.queues.uplink_bandwidth_mbps = f64::NAN;
        assert_eq!(config.bandwidth_mbps(), (1000.0, 1000.0));
        // validate() does NOT reject the bandwidth fields (adopting the engine).
        assert!(config.validate().is_ok());
    }

    #[test]
    fn v2_netflow_config_names_load_unchanged() {
        // The config-surface oracle for the netflow export unit: the v2
        // `[flows]` knob names keep working, so a v2 `/etc/lqos.conf` loads
        // without edits. The removed `flow_timeout_seconds` /
        // `do_not_track_subnets` keys are tolerated (no `deny_unknown_fields`)
        // but no longer populate any field.
        let mut toml = include_str!("example.toml").to_string();
        toml.push_str(
            "\n[flows]\n\
             flow_timeout_seconds = 45\n\
             netflow_enabled = true\n\
             netflow_port = 2055\n\
             netflow_ip = \"192.0.2.10\"\n\
             netflow_version = 9\n\
             do_not_track_subnets = [\"10.0.0.0/8\"]\n",
        );
        let config = Config::load_from_string(&toml).expect("v2 netflow config must load");
        let flows = config.flows.expect("[flows] must deserialize");
        assert!(flows.netflow_enabled);
        assert_eq!(flows.netflow_port, Some(2055));
        assert_eq!(flows.netflow_ip.as_deref(), Some("192.0.2.10"));
        assert_eq!(flows.netflow_version, Some(9));
    }

    #[test]
    fn netflow_version_is_validated_at_load() {
        // `lqos-b4w`: a `netflow_version` outside {5, 9} is a LOUD load error
        // (never the historical silent upgrade to v9); 5 and 9 load.
        let base = include_str!("example.toml");
        let with_version = |v: &str| {
            let mut toml = base.to_string();
            toml.push_str(&format!(
                "\n[flows]\nnetflow_enabled = true\nnetflow_port = 2055\n\
                 netflow_ip = \"192.0.2.10\"\nnetflow_version = {v}\n"
            ));
            Config::load_from_string(&toml)
        };
        for v in ["5", "9"] {
            let config = with_version(v).unwrap_or_else(|e| panic!("version {v} must load: {e}"));
            assert_eq!(
                config.flows.expect("[flows]").netflow_version,
                v.parse::<u8>().ok()
            );
        }
        assert!(
            with_version("7").is_err(),
            "netflow_version = 7 must fail config validation"
        );
    }

    #[test]
    fn removed_dead_keys_are_tolerated_on_load() {
        // The §9.1 dead-key removal must not break an old `/etc/lqos.conf`
        // that still carries them: v15 has no `deny_unknown_fields`, so the
        // keys deserialize to nothing and the config still loads.
        let mut toml = include_str!("example.toml").to_string();
        toml = toml.replace("[bridge]\n", "[bridge]\nuse_xdp_bridge = true\n");
        toml = toml.replace(
            "[queues]\n",
            "[queues]\nlazy_queues = \"Full\"\nlazy_expire_seconds = 30\nlazy_threshold_bytes = 1048576\n",
        );
        toml = toml.replace(
            "[uisp_integration]\n",
            "[uisp_integration]\nenable_squashing = true\nsquash_sites = [\"Site A\"]\n",
        );
        toml.push_str(
            "\n[flows]\n\
             netflow_enabled = false\n\
             flow_timeout_seconds = 45\n\
             do_not_track_subnets = [\"10.0.0.0/8\"]\n",
        );
        Config::load_from_string(&toml)
            .expect("an old config carrying the removed dead keys must still load");
    }

    #[test]
    fn local_api_config_defaults_when_section_is_absent() {
        let legacy = remove_sections(include_str!("example.toml"), &["local_api"]);
        let config =
            Config::load_from_string(&legacy).expect("Cannot read config without local_api");

        assert_eq!(config.local_api, Default::default());
    }

    /// The MCP OAuth surface is opt-in: a config without `[mcp_oauth]` loads with
    /// the surface absent (the mount then 404s every OAuth path), and the
    /// section round-trips when present.
    #[test]
    fn mcp_oauth_is_absent_by_default_and_round_trips_when_configured() {
        let absent = remove_sections(include_str!("example.toml"), &["mcp_oauth"]);
        let config =
            Config::load_from_string(&absent).expect("Cannot read config without mcp_oauth");
        assert_eq!(config.mcp_oauth, None);

        let configured = format!(
            "{absent}\n[mcp_oauth]\npublic_url = \"https://qos.example.com\"\n\
             redirect_uris = [\"http://127.0.0.1:7777/callback\"]\n"
        );
        let config =
            Config::load_from_string(&configured).expect("Cannot read config with mcp_oauth");
        let oauth = config.mcp_oauth.clone().expect("the section is present");
        assert_eq!(oauth.public_url, "https://qos.example.com");
        assert_eq!(
            oauth.redirect_uris,
            vec!["http://127.0.0.1:7777/callback".to_string()]
        );

        // An absent section is not written back, so a re-serialized config that
        // never had one does not grow a half-empty block.
        let mut without = config.clone();
        without.mcp_oauth = None;
        let encoded = toml_edit::ser::to_string(&without).expect("config should serialize");
        assert!(!encoded.contains("mcp_oauth"));
    }

    #[test]
    fn load_example_legacy_spylnx() {
        let legacy = include_str!("example.toml")
            .replace("[splynx_integration]", "[spylnx_integration]")
            .replace("enable_splynx", "enable_spylnx");
        let config =
            Config::load_from_string(&legacy).expect("Cannot read legacy spylnx example toml");
        assert_eq!(config.version, "1.5");
    }

    #[test]
    fn load_example_without_splynx_section() {
        let no_splynx = include_str!("example.toml")
            .lines()
            .scan(false, |in_section, line| {
                if line.trim() == "[splynx_integration]" {
                    *in_section = true;
                    return Some(None);
                }
                if *in_section && line.starts_with('[') && line.ends_with(']') {
                    *in_section = false;
                }
                if *in_section {
                    Some(None)
                } else {
                    Some(Some(line))
                }
            })
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");

        let config = Config::load_from_string(&no_splynx)
            .expect("Config without splynx section should still deserialize");
        assert!(!config.splynx_integration.enable_splynx);
    }

    #[test]
    fn load_example_without_integration_sections() {
        let stripped = remove_sections(
            include_str!("example.toml"),
            &[
                "integration_common",
                "splynx_integration",
                "spylnx_integration",
                "netzur_integration",
                "ispbox_integration",
                "visp_integration",
                "uisp_integration",
                "powercode_integration",
                "sonar_integration",
                "wispgate_integration",
            ],
        );

        let config = Config::load_from_string(&stripped)
            .expect("Config without integrations should still deserialize");
        assert!(!config.splynx_integration.enable_splynx);
        assert!(!config.uisp_integration.enable_uisp);
        assert!(!config.powercode_integration.enable_powercode);
        assert!(!config.sonar_integration.enable_sonar);
    }

    #[test]
    fn sonar_mode_resolution_rejects_ap_site_and_ap_only() {
        let cfg = Config {
            topology: crate::etc::v15::TopologyConfig {
                compile_mode: "ap_site".to_string(),
                ..Default::default()
            },
            ..Config::default()
        };
        assert_eq!(cfg.resolved_topology_compile_mode_for_sonar(), "full");

        let cfg = Config {
            topology: crate::etc::v15::TopologyConfig {
                compile_mode: "ap_only".to_string(),
                ..Default::default()
            },
            ..Config::default()
        };
        assert_eq!(cfg.resolved_topology_compile_mode_for_sonar(), "full");

        let cfg = Config {
            topology: crate::etc::v15::TopologyConfig {
                compile_mode: "flat".to_string(),
                ..Default::default()
            },
            ..Config::default()
        };
        assert_eq!(cfg.resolved_topology_compile_mode_for_sonar(), "flat");
    }

    #[test]
    fn serialize_uses_splynx_keys() {
        let config =
            Config::load_from_string(include_str!("example.toml")).expect("Cannot read example");
        let serialized = toml::to_string_pretty(&config).expect("Cannot serialize config");
        assert!(serialized.contains("splynx_integration"));
        assert!(!serialized.contains("spylnx_integration"));
        assert!(serialized.contains("enable_splynx"));
        assert!(!serialized.contains("enable_spylnx"));
    }

    #[test]
    fn tuning_cpu_governor_defaults_to_true_when_missing() {
        let raw = include_str!("example.toml")
            .lines()
            .filter(|line| !line.trim().starts_with("set_cpu_governor_performance"))
            .collect::<Vec<_>>()
            .join("\n");
        let config = Config::load_from_string(&raw)
            .expect("Config without tuning governor flag should load");
        assert!(config.tuning.set_cpu_governor_performance);
    }

    #[test]
    fn tuning_cpu_governor_explicit_false_deserializes() {
        let raw = include_str!("example.toml").replace(
            "set_cpu_governor_performance = true",
            "set_cpu_governor_performance = false",
        );
        let config =
            Config::load_from_string(&raw).expect("Config with tuning governor flag should load");
        assert!(!config.tuning.set_cpu_governor_performance);
    }

    #[test]
    fn rtt_thresholds_default_matches_executive_ramp() {
        let d = RttThresholds::default();
        assert_eq!(d.green_ms, 0);
        assert_eq!(d.yellow_ms, 100);
        assert_eq!(d.red_ms, 200);
    }

    #[test]
    fn rtt_thresholds_validation_requires_ordered() {
        let cfg = Config {
            rtt_thresholds: Some(RttThresholds {
                green_ms: 0,
                yellow_ms: 200,
                red_ms: 100,
            }),
            ..Config::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rtt_thresholds_validation_rejects_zero_red() {
        let cfg = Config {
            rtt_thresholds: Some(RttThresholds {
                green_ms: 0,
                yellow_ms: 0,
                red_ms: 0,
            }),
            ..Config::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn bridge_mtu_defaults_to_none_when_omitted() {
        let config =
            Config::load_from_string(include_str!("example.toml")).expect("example should load");
        assert_eq!(config.bridge.as_ref().and_then(|bridge| bridge.mtu), None);
    }

    #[test]
    fn interface_mtu_values_deserialize() {
        let bridge_raw = include_str!("example.toml")
            .replace("to_network = \"eth1\"", "to_network = \"eth1\"\nmtu = 9000");
        let bridge_config = Config::load_from_string(&bridge_raw).expect("bridge MTU should load");
        assert_eq!(
            bridge_config.bridge.as_ref().and_then(|bridge| bridge.mtu),
            Some(9000)
        );

        let single_raw = remove_sections(include_str!("example.toml"), &["bridge"])
            + r#"
[single_interface]
interface = "eth0"
internet_vlan = 2
network_vlan = 3
mtu = 1500
"#;
        let single_config =
            Config::load_from_string(&single_raw).expect("single-interface MTU should load");
        assert_eq!(
            single_config
                .single_interface
                .as_ref()
                .and_then(|single| single.mtu),
            Some(1500)
        );
    }

    #[test]
    fn interface_mtu_validation_rejects_out_of_range_values() {
        let mut bridge_config = Config {
            bridge: Some(BridgeConfig {
                mtu: Some(575),
                ..BridgeConfig::default()
            }),
            ..Config::default()
        };
        let bridge_error = bridge_config
            .validate()
            .expect_err("bridge.mtu below range should fail");
        assert!(bridge_error.contains("bridge.mtu"));

        bridge_config.bridge.as_mut().expect("bridge").mtu = Some(9217);
        let bridge_error = bridge_config
            .validate()
            .expect_err("bridge.mtu above range should fail");
        assert!(bridge_error.contains("bridge.mtu"));

        let mut single_config = Config {
            bridge: None,
            single_interface: Some(SingleInterfaceConfig {
                mtu: Some(575),
                ..SingleInterfaceConfig::default()
            }),
            ..Config::default()
        };
        let single_error = single_config
            .validate()
            .expect_err("single_interface.mtu below range should fail");
        assert!(single_error.contains("single_interface.mtu"));

        single_config
            .single_interface
            .as_mut()
            .expect("single interface")
            .mtu = Some(9217);
        let single_error = single_config
            .validate()
            .expect_err("single_interface.mtu above range should fail");
        assert!(single_error.contains("single_interface.mtu"));
    }

    #[test]
    fn load_example_without_stormguard_section_deserializes() {
        let stripped = remove_sections(include_str!("example.toml"), &["stormguard"]);
        let config = Config::load_from_string(&stripped)
            .expect("Config without stormguard should still deserialize");
        assert!(config.stormguard.is_none());
    }

    #[test]
    fn display_cobrand_defaults_false_when_omitted() {
        let stripped = remove_keys(include_str!("example.toml"), &["display_cobrand"]);
        let config = Config::load_from_string(&stripped)
            .expect("Config without display_cobrand should still deserialize");
        assert!(!config.display_cobrand);
    }

    #[test]
    fn ssl_hostname_validation_rejects_scheme_path_whitespace_ip_and_port() {
        for invalid in [
            "https://libreqos.example.com",
            "libreqos.example.com/path",
            "libreqos example.com",
            "192.0.2.1",
            "libreqos.example.com:8443",
        ] {
            let error =
                normalize_external_hostname(invalid).expect_err("invalid hostname should fail");
            assert!(error.contains("hostname only") || error.contains("DNS hostname"));
        }
    }

    #[test]
    fn ssl_hostname_round_trips_in_config() {
        let mut config = Config::default();
        config.ssl = Some(SslConfig {
            enabled: true,
            external_hostname: Some("libreqos.example.com".to_string()),
            managed_by_libreqos: true,
            previous_webserver_listen: Some("192.0.2.10:9123".to_string()),
        });
        config.validate().expect("ssl config should validate");

        let serialized = toml::to_string_pretty(&config).expect("config should serialize");
        assert!(serialized.contains("[ssl]"));
        assert!(serialized.contains("external_hostname = \"libreqos.example.com\""));
        assert!(serialized.contains("previous_webserver_listen = \"192.0.2.10:9123\""));

        let round_trip = Config::load_from_string(&serialized).expect("config should deserialize");
        assert_eq!(
            round_trip
                .ssl
                .as_ref()
                .and_then(|ssl| ssl.external_hostname.as_deref()),
            Some("libreqos.example.com")
        );
        assert_eq!(
            round_trip
                .ssl
                .as_ref()
                .and_then(|ssl| ssl.previous_webserver_listen.as_deref()),
            Some("192.0.2.10:9123")
        );
    }

    #[test]
    fn stormguard_defaults_are_safe_and_off_by_default() {
        let cfg = crate::etc::v15::stormguard::StormguardConfig::default();
        assert!(!cfg.enabled);
        assert!(!cfg.all_sites);
        assert!(cfg.targets.is_empty());
        assert!(cfg.exclude_sites.is_empty());
        assert!(cfg.dry_run);
        assert_eq!(
            cfg.strategy,
            crate::etc::v15::stormguard::StormguardStrategy::DelayProbe
        );
        assert_eq!(cfg.minimum_download_percentage, 0.5);
        assert_eq!(cfg.minimum_upload_percentage, 0.5);
        assert_eq!(cfg.increase_fast_multiplier, 1.30);
        assert_eq!(cfg.increase_multiplier, 1.15);
        assert_eq!(cfg.decrease_multiplier, 0.95);
        assert_eq!(cfg.decrease_fast_multiplier, 0.88);
        assert_eq!(cfg.increase_fast_cooldown_seconds, 2.0);
        assert_eq!(cfg.increase_cooldown_seconds, 1.0);
        assert_eq!(cfg.decrease_cooldown_seconds, 3.75);
        assert_eq!(cfg.decrease_fast_cooldown_seconds, 7.5);
        assert!(!cfg.circuit_fallback_enabled);
        assert_eq!(cfg.circuit_fallback_sqm, "cake");
        assert_eq!(cfg.delay_threshold_ms, 40.0);
        assert_eq!(cfg.delay_threshold_ratio, 1.10);
        assert_eq!(cfg.baseline_alpha_up, 0.01);
        assert_eq!(cfg.baseline_alpha_down, 0.10);
        assert_eq!(cfg.probe_interval_seconds, 10.0);
        assert_eq!(cfg.min_throughput_mbps_for_rtt, 0.05);
        assert_eq!(cfg.active_ping_target, "1.1.1.1");
        assert_eq!(cfg.active_ping_interval_seconds, 10.0);
        assert_eq!(cfg.active_ping_weight, 0.70);
        assert_eq!(cfg.active_ping_timeout_seconds, 1.0);
    }

    #[test]
    fn stormguard_validation_rejects_invalid_ranges() {
        let mut cfg = Config {
            stormguard: Some(crate::etc::v15::stormguard::StormguardConfig {
                enabled: true,
                targets: vec!["Site A".to_string()],
                ..Default::default()
            }),
            ..Config::default()
        };

        let stormguard = cfg
            .stormguard
            .as_mut()
            .expect("stormguard config should be present");
        stormguard.minimum_download_percentage = 0.0;
        assert!(cfg.validate().is_err());

        let stormguard = cfg
            .stormguard
            .as_mut()
            .expect("stormguard config should be present");
        stormguard.minimum_download_percentage = 0.5;
        stormguard.decrease_multiplier = 1.1;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn legacy_stormguard_config_loads_with_new_defaults() {
        let mut raw = include_str!("example.toml").to_string();
        raw.push_str(
            r#"

[stormguard]
enabled = true
targets = ["Site A"]
dry_run = true
minimum_download_percentage = 0.5
minimum_upload_percentage = 0.5
"#,
        );
        let cfg =
            Config::load_from_string(&raw).expect("legacy stormguard config should deserialize");

        let stormguard = cfg.stormguard.expect("stormguard section missing");
        assert!(!stormguard.all_sites);
        assert!(stormguard.exclude_sites.is_empty());
        assert_eq!(stormguard.increase_fast_multiplier, 1.30);
        assert_eq!(stormguard.decrease_fast_cooldown_seconds, 7.5);
        assert!(!stormguard.circuit_fallback_enabled);
        assert_eq!(stormguard.circuit_fallback_sqm, "cake");
    }
}
