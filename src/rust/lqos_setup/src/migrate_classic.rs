//! Optional, explicit migration from the legacy classic pair
//! (`network.json` + `ShapedDevices.csv`) to the first-class
//! `libreqos_network.json` (schema 2, `match.mode = "ip"`).
//!
//! This is deliberately NOT an upgrade side effect: it only runs when the
//! operator asks for it, it validates the generated file with the SAME reader
//! the watcher uses, and it backs up the legacy files + the source switch so a
//! rollback is a copy + one config key.

use anyhow::{Context, Result, bail};
use ip_network::IpNetwork;
use lqos_config::{Config, ConfigShapedDevices, ShapedDevice, TopologySource};
use lqos_topology_compile::{
    LIBREQOS_NETWORK_FILENAME, LIBREQOS_NETWORK_SCHEMA_VERSION, LibreQosNetworkFile,
    NetworkCircuit, NetworkDevice, NetworkMatchBinding, NetworkMatchConfig, NetworkMatchMode,
    NetworkNode, NetworkNodeKind, NetworkRatePlan, TopologyCompileMode, compile_topology,
    parse_libreqos_network,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// One generated migration, ready to print (dry-run) or apply.
pub struct MigrationPlan {
    pub raw: String,
    pub target_path: PathBuf,
    pub network_path: PathBuf,
    pub devices_path: PathBuf,
    pub node_count: usize,
    pub circuit_count: usize,
    pub device_count: usize,
}

struct ParsedTopology {
    nodes: Vec<NetworkNode>,
    name_to_id: BTreeMap<String, String>,
}

#[derive(Default)]
struct TopologyBuilder {
    nodes: Vec<NetworkNode>,
    name_to_id: BTreeMap<String, String>,
    used_ids: BTreeSet<String>,
}

impl TopologyBuilder {
    fn walk(
        &mut self,
        map: &Map<String, Value>,
        parent: Option<&str>,
        path: &mut Vec<String>,
    ) -> Result<()> {
        for (raw_name, value) in map {
            let name = raw_name.trim();
            if name.is_empty() {
                bail!("network.json contains an empty node name");
            }
            if self.name_to_id.contains_key(name) {
                bail!("network.json contains duplicate node name '{name}'");
            }
            let Some(node) = value.as_object() else {
                bail!("network.json node '{name}' must be a JSON object");
            };
            path.push(name.to_string());
            let classic_id = node
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty());
            let id = classic_id
                .map(str::to_string)
                .unwrap_or_else(|| legacy_node_id(path));
            if !self.used_ids.insert(id.clone()) {
                bail!("network.json contains duplicate node id '{id}'");
            }
            self.nodes.push(NetworkNode {
                id: id.clone(),
                node_type: legacy_node_kind(node, name)?,
                parent: parent.map(str::to_string),
                name: name.to_string(),
                latitude: legacy_coordinate(node, "latitude", -90.0, 90.0, name)?,
                longitude: legacy_coordinate(node, "longitude", -180.0, 180.0, name)?,
                rate: legacy_rate(node, name)?,
            });
            self.name_to_id.insert(name.to_string(), id.clone());
            if let Some(children) = node.get("children") {
                let Some(children) = children.as_object() else {
                    bail!("network.json node '{name}'.children must be a JSON object");
                };
                self.walk(children, Some(&id), path)?;
            }
            path.pop();
        }
        Ok(())
    }
}

fn legacy_node_id(path: &[String]) -> String {
    let encoded = path
        .iter()
        .map(|part| part.replace('%', "%25").replace('/', "%2F"))
        .collect::<Vec<_>>()
        .join("/");
    format!("legacy:site:{encoded}")
}

fn legacy_node_kind(
    node: &Map<String, Value>,
    name: &str,
) -> Result<NetworkNodeKind> {
    match node
        .get("type")
        .and_then(Value::as_str)
        .map(|kind| kind.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("site") => Ok(NetworkNodeKind::Site),
        Some("ap") => Ok(NetworkNodeKind::Ap),
        Some("node") => Ok(NetworkNodeKind::Node),
        Some(other) => bail!(
            "network.json node '{name}' has unsupported type '{other}' (expected site, ap, or node)"
        ),
    }
}

fn legacy_coordinate(
    node: &Map<String, Value>,
    key: &str,
    min: f64,
    max: f64,
    name: &str,
) -> Result<Option<f32>> {
    let Some(value) = node.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let parsed = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse::<f64>().ok()));
    let Some(parsed) = parsed else {
        bail!("network.json node '{name}' {key} must be numeric");
    };
    if !parsed.is_finite() || parsed < min || parsed > max {
        bail!("network.json node '{name}' {key} {parsed} is outside {min}..={max}");
    }
    Ok(Some(parsed as f32))
}

fn optional_rate(
    node: &Map<String, Value>,
    key: &str,
    name: &str,
) -> Result<Option<f64>> {
    let Some(value) = node.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let parsed = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse::<f64>().ok()));
    let Some(parsed) = parsed else {
        bail!("network.json node '{name}' {key} must be numeric");
    };
    if !parsed.is_finite() || parsed < 0.0 || parsed > 1_000_000.0 {
        bail!("network.json node '{name}' {key} {parsed} is outside 0..=1000000 Mbps");
    }
    Ok(Some(parsed))
}

fn legacy_rate(node: &Map<String, Value>, name: &str) -> Result<Option<NetworkRatePlan>> {
    let download = optional_rate(node, "downloadBandwidthMbps", name)?;
    let upload = optional_rate(node, "uploadBandwidthMbps", name)?;
    match (download, upload) {
        (None, None) => Ok(None),
        // The classic parser defaults a missing/zero side to 0.0 and its 0
        // means "no max"; the new schema's Some(0) is a rated zero, so the
        // only faithful representations are both sides > 0 or no node rate.
        (Some(download), Some(upload)) if download == 0.0 && upload == 0.0 => Ok(None),
        (Some(download), Some(upload)) if download > 0.0 && upload > 0.0 => {
            Ok(Some(NetworkRatePlan {
                commit_down_mbps: download,
                commit_up_mbps: upload,
                ceil_down_mbps: download,
                ceil_up_mbps: upload,
            }))
        }
        _ => bail!(
            "network.json node '{name}' has a one-sided or zero rate; \
             libreqos_network.json needs both sides > 0 or neither"
        ),
    }
}

fn parse_legacy_topology(root: &Value) -> Result<ParsedTopology> {
    let Some(map) = root.as_object() else {
        bail!("network.json must be a JSON object");
    };
    let mut builder = TopologyBuilder::default();
    builder.walk(map, None, &mut Vec::new())?;
    if builder.nodes.is_empty() {
        bail!("network.json has no nodes");
    }
    Ok(ParsedTopology {
        nodes: builder.nodes,
        name_to_id: builder.name_to_id,
    })
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn build_circuits(
    devices: &[ShapedDevice],
    name_to_id: &BTreeMap<String, String>,
) -> Result<Vec<NetworkCircuit>> {
    let mut by_circuit: BTreeMap<String, Vec<&ShapedDevice>> = BTreeMap::new();
    for device in devices {
        let circuit_id = device.circuit_id.trim();
        if circuit_id.is_empty() {
            bail!("ShapedDevices.csv has a row with an empty Circuit ID");
        }
        by_circuit
            .entry(circuit_id.to_string())
            .or_default()
            .push(device);
    }
    if by_circuit.is_empty() {
        bail!("ShapedDevices.csv has no circuits");
    }

    let mut circuits = Vec::with_capacity(by_circuit.len());
    let mut device_ids = BTreeSet::new();
    let mut networks: Vec<(IpNetwork, String)> = Vec::new();
    for (circuit_id, rows) in by_circuit {
        let first = rows[0];
        let parent_name = first.parent_node.trim();
        if parent_name.is_empty() {
            bail!(
                "circuit '{circuit_id}' has an empty Parent Node; set a real network.json \
                 node before migrating"
            );
        }
        let Some(parent) = name_to_id.get(parent_name) else {
            bail!(
                "circuit '{circuit_id}' parent '{parent_name}' is not a network.json node; \
                 fix the CSV before migrating"
            );
        };
        let plan = NetworkRatePlan {
            commit_down_mbps: first.download_min_mbps as f64,
            commit_up_mbps: first.upload_min_mbps as f64,
            ceil_down_mbps: first.download_max_mbps as f64,
            ceil_up_mbps: first.upload_max_mbps as f64,
        };
        validate_circuit_plan(&circuit_id, &plan)?;
        let mut out_devices = Vec::with_capacity(rows.len());
        let mut prefixes = Vec::new();
        for row in &rows {
            if row.parent_node.trim() != parent_name {
                bail!("circuit '{circuit_id}' rows disagree on Parent Node");
            }
            if row.download_min_mbps != first.download_min_mbps
                || row.upload_min_mbps != first.upload_min_mbps
                || row.download_max_mbps != first.download_max_mbps
                || row.upload_max_mbps != first.upload_max_mbps
            {
                bail!("circuit '{circuit_id}' rows disagree on rates");
            }
            let device_id = row.device_id.trim();
            if device_id.is_empty() {
                bail!("circuit '{circuit_id}' has a device with an empty Device ID");
            }
            if !device_ids.insert(device_id.to_string()) {
                bail!("ShapedDevices.csv has duplicate Device ID '{device_id}'");
            }
            if !row
                .sqm_override
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty()
            {
                bail!(
                    "circuit '{circuit_id}' device '{device_id}' has an SQM override that \
                     libreqos_network.json schema 2 cannot represent; clear it or keep the \
                     classic source"
                );
            }
            for (address, prefix) in &row.ipv4 {
                let prefix = u8::try_from(*prefix)
                    .map_err(|_| anyhow::anyhow!("circuit '{circuit_id}' device '{device_id}' has an invalid IPv4 prefix"))?;
                let network = IpNetwork::new_truncate(IpAddr::V4(*address), prefix)
                    .map_err(|error| anyhow::anyhow!("circuit '{circuit_id}' device '{device_id}' has an invalid IPv4 network: {error}"))?;
                networks.push((network, circuit_id.clone()));
            }
            for (address, prefix) in &row.ipv6 {
                let prefix = u8::try_from(*prefix)
                    .map_err(|_| anyhow::anyhow!("circuit '{circuit_id}' device '{device_id}' has an invalid IPv6 prefix"))?;
                let network = IpNetwork::new_truncate(IpAddr::V6(*address), prefix)
                    .map_err(|error| anyhow::anyhow!("circuit '{circuit_id}' device '{device_id}' has an invalid IPv6 network: {error}"))?;
                networks.push((network, circuit_id.clone()));
            }
            let ipv4: Vec<String> = row
                .ipv4
                .iter()
                .map(|(address, prefix)| format!("{address}/{prefix}"))
                .collect();
            let ipv6: Vec<String> = row
                .ipv6
                .iter()
                .map(|(address, prefix)| format!("{address}/{prefix}"))
                .collect();
            if ipv4.is_empty() && ipv6.is_empty() {
                bail!("circuit '{circuit_id}' device '{device_id}' has no IPs");
            }
            prefixes.extend(ipv4.iter().cloned());
            prefixes.extend(ipv6.iter().cloned());
            out_devices.push(NetworkDevice {
                id: device_id.to_string(),
                name: non_empty(&row.device_name),
                mac: non_empty(&row.mac),
                ipv4,
                ipv6,
                comment: non_empty(&row.comment),
            });
        }
        prefixes.sort();
        prefixes.dedup();
        circuits.push(NetworkCircuit {
            id: circuit_id,
            parent: parent.clone(),
            display_name: non_empty(&first.circuit_name),
            plan,
            devices: out_devices,
            r#match: NetworkMatchBinding {
                prefixes,
                ..NetworkMatchBinding::default()
            },
        });
    }
    reject_cross_circuit_overlaps(&networks)?;
    Ok(circuits)
}

fn validate_circuit_plan(circuit_id: &str, plan: &NetworkRatePlan) -> Result<()> {
    for (field, value) in [
        ("commit_down_mbps", plan.commit_down_mbps),
        ("commit_up_mbps", plan.commit_up_mbps),
        ("ceil_down_mbps", plan.ceil_down_mbps),
        ("ceil_up_mbps", plan.ceil_up_mbps),
    ] {
        if !value.is_finite() || value < 0.0 || value > 1_000_000.0 {
            bail!(
                "circuit '{circuit_id}' plan {field} {value} is outside 0..=1000000 Mbps"
            );
        }
    }
    if plan.commit_down_mbps > plan.ceil_down_mbps
        || plan.commit_up_mbps > plan.ceil_up_mbps
    {
        bail!("circuit '{circuit_id}' has a commit above its ceil");
    }
    Ok(())
}

fn reject_cross_circuit_overlaps(networks: &[(IpNetwork, String)]) -> Result<()> {
    for (index, (left, left_circuit)) in networks.iter().enumerate() {
        for (right, right_circuit) in networks.iter().skip(index + 1) {
            if left_circuit == right_circuit {
                continue;
            }
            if left.contains(right.network_address())
                || right.contains(left.network_address())
            {
                bail!(
                    "circuits '{left_circuit}' and '{right_circuit}' have overlapping IPs; \
                     fix the legacy CSV before migrating"
                );
            }
        }
    }
    Ok(())
}

fn build_libreqos_network(network: &Value, devices: &[ShapedDevice]) -> Result<String> {
    let topology = parse_legacy_topology(network)?;
    let circuits = build_circuits(devices, &topology.name_to_id)?;
    let file = LibreQosNetworkFile {
        schema_version: LIBREQOS_NETWORK_SCHEMA_VERSION,
        r#match: NetworkMatchConfig {
            mode: NetworkMatchMode::Ip,
            steering_vlans: Vec::new(),
        },
        topology: topology.nodes,
        circuits,
    };
    let raw = serde_json::to_string_pretty(&file)
        .context("serialize the generated libreqos_network.json")?;
    parse_libreqos_network(&raw).map_err(|error| {
        anyhow::anyhow!("generated libreqos_network.json is invalid: {error}")
    })?;
    Ok(raw)
}

fn build_migration(config: &Config) -> Result<MigrationPlan> {
    let network_path = Path::new(&config.lqos_directory).join("network.json");
    let devices_path = ConfigShapedDevices::path_for_config(config);
    let raw_network = fs::read_to_string(&network_path)
        .with_context(|| format!("read {}", network_path.display()))?;
    let network: Value = serde_json::from_str(&raw_network)
        .with_context(|| format!("parse {}", network_path.display()))?;
    let shaped = ConfigShapedDevices::load_for_config(config).map_err(|error| {
        anyhow::anyhow!("load {}: {error}", devices_path.display())
    })?;
    let raw = build_libreqos_network(&network, &shaped.devices)?;
    let parsed = parse_libreqos_network(&raw)
        .map_err(|error| anyhow::anyhow!("generated libreqos_network.json is invalid: {error}"))?;
    validate_compile(config, parsed.clone())?;
    let device_count = parsed
        .circuits
        .iter()
        .map(|circuit| circuit.devices.len())
        .sum();
    Ok(MigrationPlan {
        raw,
        target_path: Path::new(&config.lqos_directory).join(LIBREQOS_NETWORK_FILENAME),
        network_path,
        devices_path,
        node_count: parsed.topology.len(),
        circuit_count: parsed.circuits.len(),
        device_count,
    })
}

fn compile_mode(config: &Config) -> Result<TopologyCompileMode> {
    match config.topology.compile_mode.trim() {
        "full" => Ok(TopologyCompileMode::Full),
        "full2" => Ok(TopologyCompileMode::Full2),
        "ap_site" => Ok(TopologyCompileMode::ApSite),
        "ap_only" => Ok(TopologyCompileMode::ApOnly),
        "flat" => Ok(TopologyCompileMode::Flat),
        other => bail!(
            "unsupported [topology] compile_mode '{other}'; expected flat, ap_only, ap_site, \
             or full"
        ),
    }
}

/// The migration's acceptance gate is the watcher's compile, not just the
/// schema parser: a parse-valid file the compiler rejects must never become the
/// live source.
fn validate_compile(config: &Config, file: LibreQosNetworkFile) -> Result<()> {
    let imported = file
        .into_imported_bundle("migration")
        .map_err(|error| anyhow::anyhow!("watcher reader rejected the generated file: {error}"))?;
    compile_topology(imported, compile_mode(config)?)
        .map_err(|error| anyhow::anyhow!("watcher compile rejected the generated file: {error}"))?;
    Ok(())
}

fn confirm() -> Result<bool> {
    print!("Continue? [y/N] ");
    io::stdout().flush().context("flush prompt")?;
    let mut line = String::new();
    io::stdin().read_line(&mut line).context("read confirmation")?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn unique_backup_path(source: &Path, stamp: u128) -> Result<PathBuf> {
    let name = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "backup".to_string());
    for attempt in 0..1000u32 {
        let candidate = source.with_file_name(format!(
            "{name}.pre-libreqos-network-migration.{stamp}.{}.{attempt}",
            std::process::id()
        ));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    bail!("could not find a free backup name for {}", source.display())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("path {} has no parent", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create directory {}", parent.display()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "target".to_string());
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock")?
        .as_nanos();
    let temp = parent.join(format!(".{name}.migration-tmp.{}.{stamp}", std::process::id()));
    let mut file =
        fs::File::create(&temp).with_context(|| format!("create {}", temp.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write {}", temp.display()))?;
    file.sync_all()
        .with_context(|| format!("sync {}", temp.display()))?;
    drop(file);
    fs::rename(&temp, path).with_context(|| format!("rename into {}", path.display()))?;
    // Durability: fsync the directory so the rename survives a crash.
    fs::File::open(parent)
        .with_context(|| format!("open directory {}", parent.display()))?
        .sync_all()
        .with_context(|| format!("sync directory {}", parent.display()))?;
    Ok(())
}

/// Run the optional migration. `dry_run` prints the generated document and
/// changes nothing; `switch_source` writes `[topology] source` only after the
/// target validates and the backups exist.
pub fn run(dry_run: bool, yes: bool, force: bool, switch_source: bool) -> Result<()> {
    let config = lqos_config::load_config().context("load lqos.conf")?;
    if !lqos_config::topology_source_is(config.as_ref(), TopologySource::ShapedDevices) {
        bail!(
            "the active topology source is not the classic pair; this migration is only for \
             network.json + ShapedDevices.csv (a source conflict or another source is active)"
        );
    }
    let plan = build_migration(config.as_ref())?;
    println!("Classic topology migration plan:");
    println!("  source network: {}", plan.network_path.display());
    println!("  source devices: {}", plan.devices_path.display());
    println!("  target:         {}", plan.target_path.display());
    println!(
        "  generated:      {} topology node(s), {} circuit(s), {} device(s)",
        plan.node_count, plan.circuit_count, plan.device_count
    );
    if dry_run {
        println!();
        println!("{}", plan.raw);
        println!();
        println!("Dry-run: nothing written.");
        return Ok(());
    }
    if plan.target_path.exists() && !force {
        bail!(
            "{} already exists; pass --force to replace it (the existing file will be \
             backed up)",
            plan.target_path.display()
        );
    }
    println!(
        "This will write {}, back up the legacy files, and switch [topology] source to \
         libreqos_network unless --no-switch is set.",
        plan.target_path.display()
    );
    if !yes && !confirm()? {
        println!("Migration cancelled; nothing changed.");
        return Ok(());
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock")?
        .as_nanos();
    let network_backup = unique_backup_path(&plan.network_path, stamp)?;
    let devices_backup = unique_backup_path(&plan.devices_path, stamp)?;
    fs::copy(&plan.network_path, &network_backup).with_context(|| {
        format!(
            "back up {} to {}",
            plan.network_path.display(),
            network_backup.display()
        )
    })?;
    fs::copy(&plan.devices_path, &devices_backup).with_context(|| {
        format!(
            "back up {} to {}",
            plan.devices_path.display(),
            devices_backup.display()
        )
    })?;
    let existing_target_backup = if plan.target_path.exists() {
        Some(unique_backup_path(&plan.target_path, stamp)?)
    } else {
        None
    };
    if let Some(backup) = &existing_target_backup {
        fs::copy(&plan.target_path, backup).with_context(|| {
            format!(
                "back up the existing {} to {}",
                plan.target_path.display(),
                backup.display()
            )
        })?;
    }

    write_atomic(&plan.target_path, plan.raw.as_bytes())?;
    let read_back = fs::read_to_string(&plan.target_path)
        .with_context(|| format!("read back {}", plan.target_path.display()))?;
    let read_back_file = parse_libreqos_network(&read_back)
        .map_err(|error| anyhow::anyhow!("written libreqos_network.json is invalid: {error}"))?;
    validate_compile(config.as_ref(), read_back_file)?;
    println!("Wrote {}", plan.target_path.display());
    println!("Backed up {} -> {}", plan.network_path.display(), network_backup.display());
    println!("Backed up {} -> {}", plan.devices_path.display(), devices_backup.display());
    if let Some(backup) = &existing_target_backup {
        println!("Backed up the prior libreqos_network.json -> {}", backup.display());
    }

    if switch_source {
        let config_path = PathBuf::from(lqos_config::config_path());
        let config_backup = unique_backup_path(&config_path, stamp)?;
        fs::copy(&config_path, &config_backup).with_context(|| {
            format!(
                "back up {} to {}",
                config_path.display(),
                config_backup.display()
            )
        })?;
        let mut updated = (*config).clone();
        updated.topology.source = Some(TopologySource::LibreqosNetwork);
        lqos_config::update_config(&updated).context("switch the topology source")?;
        println!("Backed up {} -> {}", config_path.display(), config_backup.display());
        println!("Topology source switched to LibreQoS Network.");
        println!("Next: sudo systemctl restart libreqos-lqosd libreqos-scheduler");
    } else {
        println!(
            "Topology source left unchanged. Switch it when ready, or re-run without \
             --no-switch."
        );
    }
    println!(
        "Rollback: the legacy files were not modified; restore the config backup (or set \
         [topology] source = \"shaped_devices\" in /etc/libreqos/lqos.conf), then restart \
         lqosd/scheduler. If the source switch failed after the write, the new \
         libreqos_network.json exists but is inactive until the source is changed."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{build_libreqos_network, run};
    use crate::test_support::ConfigEnvGuard;
    use lqos_config::ShapedDevice;
    use lqos_topology_compile::{NetworkMatchMode, parse_libreqos_network};
    use serde_json::json;
    use std::fs;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn device(
        circuit_id: &str,
        device_id: &str,
        parent: &str,
        ipv4: Ipv4Addr,
        ipv6: Ipv6Addr,
    ) -> ShapedDevice {
        ShapedDevice {
            circuit_id: circuit_id.to_string(),
            circuit_name: format!("Circuit {circuit_id}"),
            device_id: device_id.to_string(),
            device_name: format!("Device {device_id}"),
            parent_node: parent.to_string(),
            mac: String::new(),
            ipv4: vec![(ipv4, 32)],
            ipv6: vec![(ipv6, 128)],
            download_min_mbps: 10.0,
            upload_min_mbps: 5.0,
            download_max_mbps: 100.0,
            upload_max_mbps: 50.0,
            comment: String::new(),
            ..ShapedDevice::default()
        }
    }

    fn network() -> serde_json::Value {
        json!({
            "VPS_Pool_1": {
                "downloadBandwidthMbps": 1000,
                "uploadBandwidthMbps": 1000,
                "children": {
                    "VPS_Pool_2": {
                        "downloadBandwidthMbps": 500,
                        "uploadBandwidthMbps": 500,
                        "children": {}
                    }
                }
            }
        })
    }

    #[test]
    fn builds_a_valid_ip_mode_document() {
        let devices = vec![
            device(
                "c1",
                "d1",
                "VPS_Pool_2",
                Ipv4Addr::new(192, 0, 2, 10),
                "2001:db8::10".parse().unwrap(),
            ),
            device(
                "c1",
                "d2",
                "VPS_Pool_2",
                Ipv4Addr::new(192, 0, 2, 11),
                "2001:db8::11".parse().unwrap(),
            ),
        ];

        let raw = build_libreqos_network(&network(), &devices).expect("migration");
        let file = parse_libreqos_network(&raw).expect("valid generated file");

        assert_eq!(file.schema_version, 2);
        assert_eq!(file.r#match.mode, NetworkMatchMode::Ip);
        assert_eq!(file.topology.len(), 2);
        assert_eq!(file.circuits.len(), 1);
        assert_eq!(file.circuits[0].id, "c1");
        assert_eq!(file.circuits[0].parent, "legacy:site:VPS_Pool_1/VPS_Pool_2");
        assert_eq!(file.circuits[0].devices.len(), 2);
        assert_eq!(file.circuits[0].plan.commit_down_mbps, 10.0);
        assert_eq!(file.circuits[0].plan.ceil_down_mbps, 100.0);
        assert_eq!(file.circuits[0].r#match.prefixes.len(), 4);
    }

    #[test]
    fn rejects_a_parent_name_that_is_not_a_node() {
        let devices = vec![device(
            "c1",
            "d1",
            "Generated_PN_2",
            Ipv4Addr::new(192, 0, 2, 10),
            "2001:db8::10".parse().unwrap(),
        )];

        let error = build_libreqos_network(&network(), &devices).expect_err("must reject");
        assert!(error.to_string().contains("not a network.json node"), "{error}");
    }

    #[test]
    fn rejects_duplicate_legacy_node_names() {
        let network = json!({
            "A": {
                "downloadBandwidthMbps": 100,
                "uploadBandwidthMbps": 100,
                "children": {
                    "Same": {"downloadBandwidthMbps": 50, "uploadBandwidthMbps": 50, "children": {}}
                }
            },
            "B": {
                "downloadBandwidthMbps": 100,
                "uploadBandwidthMbps": 100,
                "children": {
                    "Same": {"downloadBandwidthMbps": 50, "uploadBandwidthMbps": 50, "children": {}}
                }
            }
        });
        let devices = vec![device(
            "c1",
            "d1",
            "Same",
            Ipv4Addr::new(192, 0, 2, 10),
            "2001:db8::10".parse().unwrap(),
        )];

        let error = build_libreqos_network(&network, &devices).expect_err("duplicate name");
        assert!(error.to_string().contains("duplicate node name"), "{error}");
    }

    #[test]
    fn rejects_a_device_without_ips() {
        let mut devices = vec![device(
            "c1",
            "d1",
            "VPS_Pool_2",
            Ipv4Addr::new(192, 0, 2, 10),
            "2001:db8::10".parse().unwrap(),
        )];
        devices[0].ipv4.clear();
        devices[0].ipv6.clear();

        let error = build_libreqos_network(&network(), &devices).expect_err("no IPs");
        assert!(error.to_string().contains("has no IPs"), "{error}");
    }

    #[test]
    fn rejects_an_sqm_override_the_schema_cannot_carry() {
        let mut devices = vec![device(
            "c1",
            "d1",
            "VPS_Pool_2",
            Ipv4Addr::new(192, 0, 2, 10),
            "2001:db8::10".parse().unwrap(),
        )];
        devices[0].sqm_override = Some("cake".to_string());

        let error = build_libreqos_network(&network(), &devices).expect_err("sqm");
        assert!(error.to_string().contains("SQM override"), "{error}");
    }

    #[test]
    fn preserves_classic_id_type_and_coordinates() {
        let network = json!({
            "Pool": {
                "id": "site-42",
                "type": "ap",
                "latitude": 51.5,
                "longitude": -0.1,
                "downloadBandwidthMbps": 1000,
                "uploadBandwidthMbps": 500,
                "children": {}
            }
        });
        let devices = vec![device(
            "c1",
            "d1",
            "Pool",
            Ipv4Addr::new(192, 0, 2, 10),
            "2001:db8::10".parse().unwrap(),
        )];

        let raw = build_libreqos_network(&network, &devices).expect("migration");
        let file = parse_libreqos_network(&raw).expect("valid file");

        assert_eq!(file.topology[0].id, "site-42");
        assert_eq!(
            file.topology[0].node_type,
            lqos_topology_compile::NetworkNodeKind::Ap
        );
        assert_eq!(file.topology[0].latitude, Some(51.5));
        assert_eq!(file.topology[0].longitude, Some(-0.1));
        assert_eq!(file.topology[0].rate.expect("rate").ceil_down_mbps, 1000.0);
    }

    #[test]
    fn zero_rate_is_omitted_and_one_sided_is_refused() {
        let zero = json!({
            "Pool": {
                "downloadBandwidthMbps": 0,
                "uploadBandwidthMbps": 0,
                "children": {}
            }
        });
        let devices = vec![device(
            "c1",
            "d1",
            "Pool",
            Ipv4Addr::new(192, 0, 2, 10),
            "2001:db8::10".parse().unwrap(),
        )];
        let raw = build_libreqos_network(&zero, &devices).expect("zero rate");
        let file = parse_libreqos_network(&raw).expect("valid zero-rate file");
        assert!(file.topology[0].rate.is_none());

        let one_sided = json!({
            "Pool": {
                "downloadBandwidthMbps": 1000,
                "children": {}
            }
        });
        let error = build_libreqos_network(&one_sided, &devices).expect_err("one-sided");
        assert!(error.to_string().contains("one-sided or zero"), "{error}");
    }

    #[test]
    fn rejects_a_present_but_invalid_node_rate() {
        let network = json!({
            "Pool": {
                "downloadBandwidthMbps": "lots",
                "uploadBandwidthMbps": 500,
                "children": {}
            }
        });
        let devices = vec![device(
            "c1",
            "d1",
            "Pool",
            Ipv4Addr::new(192, 0, 2, 10),
            "2001:db8::10".parse().unwrap(),
        )];

        let error = build_libreqos_network(&network, &devices).expect_err("bad rate");
        assert!(error.to_string().contains("must be numeric"), "{error}");
    }

    #[test]
    fn rejects_duplicate_device_ids() {
        let devices = vec![
            device(
                "c1",
                "same-device",
                "VPS_Pool_2",
                Ipv4Addr::new(192, 0, 2, 10),
                "2001:db8::10".parse().unwrap(),
            ),
            device(
                "c1",
                "same-device",
                "VPS_Pool_2",
                Ipv4Addr::new(192, 0, 2, 11),
                "2001:db8::11".parse().unwrap(),
            ),
        ];

        let error = build_libreqos_network(&network(), &devices).expect_err("duplicate device");
        assert!(error.to_string().contains("duplicate Device ID"), "{error}");
    }

    #[test]
    fn rejects_cross_circuit_overlapping_ips() {
        let devices = vec![
            device(
                "c1",
                "d1",
                "VPS_Pool_2",
                Ipv4Addr::new(192, 0, 2, 10),
                "2001:db8::10".parse().unwrap(),
            ),
            device(
                "c2",
                "d2",
                "VPS_Pool_2",
                Ipv4Addr::new(192, 0, 2, 10),
                "2001:db8::10".parse().unwrap(),
            ),
        ];

        let error = build_libreqos_network(&network(), &devices).expect_err("overlap");
        assert!(error.to_string().contains("overlapping IPs"), "{error}");
    }

    #[test]
    fn rejects_commit_above_ceil() {
        let mut devices = vec![device(
            "c1",
            "d1",
            "VPS_Pool_2",
            Ipv4Addr::new(192, 0, 2, 10),
            "2001:db8::10".parse().unwrap(),
        )];
        devices[0].download_min_mbps = 100.0;
        devices[0].download_max_mbps = 10.0;

        let error = build_libreqos_network(&network(), &devices).expect_err("commit > ceil");
        assert!(error.to_string().contains("commit above its ceil"), "{error}");
    }

    fn temp_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "libreqos-migrate-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_config(dir: &Path) -> PathBuf {
        let state = dir.join("state");
        let raw = include_str!("../../lqos_config/src/etc/v15/example.toml")
            .replace("/opt/libreqos/src", &dir.display().to_string())
            .replace("/opt/libreqos/state", &state.display().to_string());
        let path = dir.join("lqos.conf");
        fs::write(&path, raw).expect("write config");
        path
    }

    fn write_legacy_pair(dir: &Path) {
        fs::write(
            dir.join("network.json"),
            json!({
                "Pool": {
                    "downloadBandwidthMbps": 1000,
                    "uploadBandwidthMbps": 1000,
                    "children": {}
                }
            })
            .to_string(),
        )
        .expect("write network.json");
        fs::write(
            dir.join("ShapedDevices.csv"),
            "Circuit ID,Circuit Name,Device ID,Device Name,Parent Node,Parent Node ID,Anchor Node ID,MAC,IPv4,IPv6,Download Min Mbps,Upload Min Mbps,Download Max Mbps,Upload Max Mbps,Comment,sqm\n\
             c1,Circuit 1,d1,Device 1,Pool,,,00:11:22:33:44:55,192.0.2.10/32,2001:db8::10/128,10,5,100,50,,\n",
        )
        .expect("write ShapedDevices.csv");
    }

    fn backup_named(dir: &Path, prefix: &str) -> bool {
        fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(prefix)
            })
    }

    #[test]
    fn run_dry_run_writes_nothing() {
        let dir = temp_dir("dry");
        let config = write_config(&dir);
        let _guard = ConfigEnvGuard::set_lqos_config(&config);
        write_legacy_pair(&dir);

        run(true, true, false, true).expect("dry run");

        assert!(!dir.join("libreqos_network.json").exists());
    }

    #[test]
    fn run_no_switch_writes_target_and_backs_up_legacy() {
        let dir = temp_dir("no-switch");
        let config = write_config(&dir);
        let _guard = ConfigEnvGuard::set_lqos_config(&config);
        write_legacy_pair(&dir);

        run(false, true, false, false).expect("migration");

        assert!(dir.join("libreqos_network.json").exists());
        assert!(backup_named(&dir, "network.json.pre-libreqos-network-migration."));
        assert!(backup_named(&dir, "ShapedDevices.csv.pre-libreqos-network-migration."));
        let text = fs::read_to_string(&config).expect("read config");
        assert!(text.contains("source = \"shaped_devices\""), "{text}");
    }

    #[test]
    fn run_force_backs_up_existing_target() {
        let dir = temp_dir("force");
        let config = write_config(&dir);
        let _guard = ConfigEnvGuard::set_lqos_config(&config);
        write_legacy_pair(&dir);
        fs::write(dir.join("libreqos_network.json"), "{}").expect("existing target");

        run(false, true, true, false).expect("forced migration");

        assert!(backup_named(
            &dir,
            "libreqos_network.json.pre-libreqos-network-migration."
        ));
    }

    #[test]
    fn run_names_a_missing_devices_file() {
        let dir = temp_dir("missing-csv");
        let config = write_config(&dir);
        let _guard = ConfigEnvGuard::set_lqos_config(&config);
        write_legacy_pair(&dir);
        fs::remove_file(dir.join("ShapedDevices.csv")).expect("remove CSV");

        let error = run(true, true, false, true).expect_err("missing CSV");
        assert!(error.to_string().contains("ShapedDevices.csv"), "{error}");
    }

    #[test]
    fn run_refuses_a_non_classic_source() {
        let dir = temp_dir("wrong-source");
        let config = write_config(&dir);
        let _guard = ConfigEnvGuard::set_lqos_config(&config);
        write_legacy_pair(&dir);
        let text = fs::read_to_string(&config).expect("read config");
        fs::write(
            &config,
            text.replace(
                "source = \"shaped_devices\"",
                "source = \"libreqos_network\"",
            ),
        )
        .expect("rewrite config");

        let error = run(true, true, false, true).expect_err("wrong source");
        assert!(error.to_string().contains("not the classic pair"), "{error}");
    }
}
