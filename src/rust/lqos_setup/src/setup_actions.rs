//! Shared setup commit/apply helpers used by both Cursive and the setup WebUI.

use crate::config_builder::{BridgeMode, CURRENT_CONFIG, existing_config_load_error};
use anyhow::{Context, Result, bail};

/// Successful setup commit result.
pub(crate) struct CommitSuccess {
    pub(crate) config: lqos_config::Config,
    pub(crate) event_log: Vec<String>,
}

pub(crate) fn build_candidate_config(existing: Option<lqos_config::Config>) -> lqos_config::Config {
    let mut config = existing.unwrap_or_default();
    let existing_bridge_mtu = config.bridge.as_ref().and_then(|bridge| bridge.mtu);
    let existing_bridge_wires = config
        .bridge
        .as_ref()
        .map(|bridge| bridge.wires.clone())
        .unwrap_or_default();
    let existing_single_interface_mtu = config
        .single_interface
        .as_ref()
        .and_then(|single| single.mtu);
    let new_config = CURRENT_CONFIG.lock();
    config.node_name = new_config.node_name.clone();
    config.queues.downlink_bandwidth_mbps = new_config.mbps_to_internet as f64;
    config.queues.uplink_bandwidth_mbps = new_config.mbps_to_network as f64;
    config.queues.generated_pn_download_mbps = new_config.mbps_to_internet;
    config.queues.generated_pn_upload_mbps = new_config.mbps_to_network;
    match new_config.bridge_mode {
        BridgeMode::Linux => {
            config.single_interface = None;
            config.bridge = Some(lqos_config::BridgeConfig {
                to_internet: new_config.to_internet.clone(),
                to_network: new_config.to_network.clone(),
                wires: existing_bridge_wires,
                mtu: existing_bridge_mtu,
            });
        }
        BridgeMode::Single => {
            config.single_interface = Some(lqos_config::SingleInterfaceConfig {
                interface: new_config.to_internet.clone(),
                internet_vlan: new_config.internet_vlan,
                network_vlan: new_config.network_vlan,
                mtu: existing_single_interface_mtu,
            });
            config.bridge = None;
        }
    }
    config.ip_ranges.allow_subnets = new_config.allow_subnets.clone();
    config
}

pub(crate) fn prepare_commit() -> Result<CommitSuccess> {
    if !lqos_setup::bootstrap::first_admin_exists() {
        bail!("Setup requires at least one admin user before configuration can be committed.");
    }

    let mut event_log = Vec::new();
    let existing_config = load_existing_or_default(&mut event_log)?;
    let config = build_candidate_config(Some(existing_config));
    // Card #3/R6: refuse a same-port bridge BEFORE anything is written. The late
    // check (bootstrap `validate_bridge_bdf_pair`) fires only after the config
    // write, leaving a half-applied setup.
    if let Some(bridge) = config.bridge.as_ref()
        && !bridge.to_internet.is_empty()
        && bridge.to_internet == bridge.to_network
    {
        bail!(
            "'To Internet' and 'To Network' are both '{}'. A two-port bridge needs two \
             different interfaces; pick another one in Interfaces.",
            bridge.to_internet
        );
    }
    // Driver ruling 2026-11-24: no v3 mode needs a Linux bridge, so setup does
    // not touch netplan at all (no managed `br0`, no `netplan apply`, no
    // confirm/revert). The DPDK bind takes the ports from the kernel; any
    // leftover bridge is left alone and simply loses its members.
    lqos_config::update_config(&config)?;
    event_log.push(format!("Configuration written to {}.", lqos_config::config_path()));
    Ok(CommitSuccess { config, event_log })
}

pub(crate) fn persist_setup_success(
    config: &lqos_config::Config,
    event_log: &mut Vec<String>,
) -> Result<()> {
    let state_root = config.resolved_state_directory();
    for category in [
        "topology",
        "shaping",
        "stats",
        "cache",
        "debug",
        "quarantine",
    ] {
        std::fs::create_dir_all(state_root.join(category)).with_context(|| {
            format!(
                "Unable to create setup runtime state directory {}",
                state_root.join(category).display()
            )
        })?;
    }

    // The bridge fail-closes without its typed runtime config; the setup
    // success path is its producer (written once, never overwritten).
    if let Some(path) = lqos_setup::bootstrap::ensure_bridge_conf_with(config)? {
        event_log.push(format!(
            "Wrote/migrated the bridge runtime config {} (the circuit capacity is DERIVED \
             by the emitter; no operator circuit_capacity key; the [single_interface] \
             topology is included when configured).",
            path.display()
        ));
    }
    if let Some(path) = lqos_setup::bootstrap::ensure_bridge_env_bdf_pair(config)? {
        event_log.push(format!(
            "Wrote the explicit WAN/LAN BDF pair into {} (from /etc/libreqos/lqos.conf's pair).",
            path.display()
        ));
    }
    // 74t168: migrate the legacy license grant to the canonical path, then
    // emit LIBREQOS_DPDK_LICENSE_FILE (the bridge's grant_path() rung 1) —
    // one setup pass does both; the bridge fail-closes to a 1000-circuit cap
    // when it cannot read the grant lqosd wrote.
    let license_grant = lqos_setup::bootstrap::ensure_license_grant_seam(config)?;
    event_log.push(format!(
        "License grant seam: LIBREQOS_DPDK_LICENSE_FILE={} (the bridge reads the grant lqosd writes).",
        license_grant.display()
    ));

    // B.4 (docs/zero_manual_ports_installer_card.md): derive + write the managed
    // ports plan NOW that the BDF + bandwidth keys exist. Never fatal (the plan
    // is a derived convenience; a failure must not block setup success).
    match lqos_setup::port_class::write_plan_from_setup(config) {
        Ok((_out, msg)) => event_log.push(msg),
        Err(e) => event_log.push(format!("Ports plan skipped: {e}")),
    }

    lqos_setup::bootstrap::record_setup_success(config)?;
    event_log.push("Setup state updated: Setup Complete".to_string());
    Ok(())
}

fn load_existing_or_default(event_log: &mut Vec<String>) -> Result<lqos_config::Config> {
    if let Ok(config) = lqos_config::load_config() {
        event_log.push("Loaded existing configuration".to_string());
        return Ok((*config).clone());
    }

    if let Some(message) = existing_config_load_error() {
        bail!("{message}");
    }

    event_log.push("Creating new configuration".to_string());
    Ok(lqos_config::Config::default())
}

#[cfg(test)]
mod tests {
    use super::{build_candidate_config, load_existing_or_default};
    use crate::config_builder::{BridgeMode, CURRENT_CONFIG};
    use crate::test_support::ConfigEnvGuard;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn existing_unreadable_config_blocks_default_fallback() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "libreqos-setup-actions-invalid-config-{}-{unique}.toml",
            std::process::id()
        ));
        fs::write(&path, "not valid toml = [\n").expect("write invalid config");
        let _env_guard = ConfigEnvGuard::set_lqos_config(&path);

        let error = load_existing_or_default(&mut Vec::new()).expect_err("should block");

        assert!(error.to_string().contains("could not be loaded"));

        fs::remove_file(path).expect("remove temp config");
    }

    #[test]
    fn build_candidate_config_preserves_existing_mtu_for_same_mode() {
        let previous_builder = {
            let mut builder = CURRENT_CONFIG.lock();
            let previous = builder.clone();
            builder.bridge_mode = BridgeMode::Linux;
            builder.to_internet = "wan0".to_string();
            builder.to_network = "lan0".to_string();
            previous
        };

        let existing = lqos_config::Config {
            bridge: Some(lqos_config::BridgeConfig {
                mtu: Some(9000),
                ..lqos_config::BridgeConfig::default()
            }),
            ..lqos_config::Config::default()
        };
        let candidate = build_candidate_config(Some(existing));
        assert_eq!(
            candidate.bridge.as_ref().and_then(|bridge| bridge.mtu),
            Some(9000)
        );

        *CURRENT_CONFIG.lock() = previous_builder;
    }
}
