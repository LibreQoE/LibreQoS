use super::{
    EtcLqos, EtcLqosError,
    python_migration::{PythonMigration, PythonMigrationError},
    v15::{BridgeConfig, Config, SingleInterfaceConfig},
};
use crate::etc::v15::influxdb::InfluxDbConfig;
/// Provides support for migration from older versions of the configuration file.
use std::path::Path;
use thiserror::Error;
use toml_edit::DocumentMut;
use tracing::{debug, error, info};

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("Invalid Config File Version")]
    InvalidVersion,
    #[error("Failed to read configuration file: {0}")]
    ReadError(#[from] std::io::Error),
    #[error("Failed to parse configuration file: {0}")]
    ParseError(#[from] toml_edit::TomlError),
    #[error("Unknown Version: {0}")]
    UnknownVersion(String),
    #[error("Unable to load old version: {0}")]
    LoadError(#[from] EtcLqosError),
    #[error("Unable to load python version: {0}")]
    PythonLoadError(#[from] PythonMigrationError),
    #[error("Unable to serialize TOML")]
    SerializeError,
    #[error("Should never happen")]
    ImpossibleError,
}

pub fn migrate_if_needed(config_location: &str) -> Result<(), MigrationError> {
    debug!("Checking config file version");
    let raw = std::fs::read_to_string(config_location).map_err(MigrationError::ReadError)?;

    let doc = raw
        .parse::<DocumentMut>()
        .map_err(MigrationError::ParseError)?;
    if let Some((_key, version)) = doc.get_key_value("version") {
        debug!(
            "Configuration file is at version {}",
            version.as_str().ok_or(MigrationError::InvalidVersion)?
        );
        if version
            .as_str()
            .ok_or(MigrationError::InvalidVersion)?
            .trim()
            == "1.5"
        {
            debug!("Configuration file is already at version 1.5, no migration needed");
            return Ok(());
        } else {
            error!(
                "Configuration file is at version {}, but this version of lqos only supports version 1.5",
                version.as_str().ok_or(MigrationError::InvalidVersion)?
            );
            return Err(MigrationError::UnknownVersion(
                version
                    .as_str()
                    .ok_or(MigrationError::InvalidVersion)?
                    .to_string(),
            ));
        }
    } else {
        // If the file otherwise looks like a v1.5 config but is missing the `version` key,
        // add it in-place. This avoids triggering 1.4->1.5 migration (which requires
        // legacy `ispConfig.py`) for modern installs with a versionless config.
        info!(
            "No version found in configuration file; attempting to treat it as version 1.5 without an explicit version key"
        );
        let mut with_version = doc.clone();
        with_version.insert("version", toml_edit::value("1.5"));
        if Config::load_from_string(&with_version.to_string()).is_ok() {
            let backup_path = format!("{config_location}.backup_noversion");
            std::fs::copy(config_location, &backup_path).map_err(MigrationError::ReadError)?;
            std::fs::write(config_location, with_version.to_string())
                .map_err(MigrationError::ReadError)?;
            info!(
                "Added missing `version = \"1.5\"` to {config_location}; backup written to {backup_path}"
            );
            return Ok(());
        }

        info!("No version found in configuration file, assuming 1.4x and migration is needed");
        let new_config = migrate_14_to_15()?;
        // Back up the old configuration
        let backup_path = format!("{config_location}.backup14");
        std::fs::rename(config_location, &backup_path).map_err(MigrationError::ReadError)?;

        // Rename the old Python configuration
        let from = Path::new(new_config.lqos_directory.as_str()).join("ispConfig.py");
        let to = Path::new(new_config.lqos_directory.as_str()).join("ispConfig.py.backup14");

        std::fs::rename(from, to).map_err(MigrationError::ReadError)?;

        // Save the configuration
        let raw =
            toml::to_string_pretty(&new_config).map_err(|_| MigrationError::SerializeError)?;
        std::fs::write(config_location, raw).map_err(MigrationError::ReadError)?;
    }

    Ok(())
}

fn migrate_14_to_15() -> Result<Config, MigrationError> {
    // Load the 1.4 config file
    let old_config = EtcLqos::load().map_err(MigrationError::LoadError)?;
    let python_config = PythonMigration::load().map_err(MigrationError::PythonLoadError)?;
    let new_config = do_migration_14_to_15(&old_config, &python_config)?;
    Ok(new_config)
}

fn do_migration_14_to_15(
    old_config: &EtcLqos,
    python_config: &PythonMigration,
) -> Result<Config, MigrationError> {
    // This is separated out to make unit testing easier
    let mut new_config = Config::default();

    migrate_top_level(old_config, &mut new_config)?;
    migrate_tunables(old_config, &mut new_config)?;
    migrate_bridge(old_config, python_config, &mut new_config)?;
    migrate_lts(old_config, &mut new_config)?;
    migrate_ip_ranges(python_config, &mut new_config)?;
    migrate_integration_common(python_config, &mut new_config)?;
    // §`lqos-74t.31` W2 (MIGRATE): the v2 UISP reporting period is a SECONDS
    // cadence; v3 owns the poll as `integration_common.queue_refresh_interval_mins`
    // (MINUTES). Overlay here (AFTER the python mapping) with a seconds->minutes
    // conversion — see `migrate_uisp_reporting_interval`.
    migrate_uisp_reporting_interval(old_config, &mut new_config);
    migrate_splynx(python_config, &mut new_config)?;
    migrate_uisp(python_config, &mut new_config)?;
    migrate_powercode(python_config, &mut new_config)?;
    migrate_sonar(python_config, &mut new_config)?;
    migrate_queues(python_config, &mut new_config)?;
    migrate_influx(python_config, &mut new_config)?;

    new_config
        .validate()
        .map_err(|_| MigrationError::ImpossibleError)?; // Left as an upwrap because this should *never* happen
    Ok(new_config)
}

fn migrate_top_level(old_config: &EtcLqos, new_config: &mut Config) -> Result<(), MigrationError> {
    new_config.version = "1.5".to_string();
    new_config.lqos_directory = old_config.lqos_directory.clone();
    new_config.packet_capture_time = old_config.packet_capture_time.unwrap_or(10);
    if let Some(node_id) = &old_config.node_id {
        new_config.node_id = node_id.clone();
    } else {
        new_config.node_id = Config::calculate_node_id();
    }
    if let Some(node_name) = &old_config.node_name {
        new_config.node_name = node_name.clone();
    } else {
        new_config.node_name = "Set my name in /etc/lqos.conf".to_string();
    }
    Ok(())
}

fn migrate_tunables(old_config: &EtcLqos, new_config: &mut Config) -> Result<(), MigrationError> {
    if let Some(tunables) = &old_config.tuning {
        new_config.tuning.set_cpu_governor_performance = tunables.set_cpu_governor_performance;
        new_config.tuning.stop_irq_balance = tunables.stop_irq_balance;
        new_config.tuning.netdev_budget_packets = tunables.netdev_budget_packets;
        new_config.tuning.netdev_budget_usecs = tunables.netdev_budget_usecs;
        new_config.tuning.rx_usecs = tunables.rx_usecs;
        new_config.tuning.tx_usecs = tunables.tx_usecs;
        new_config.tuning.disable_txvlan = tunables.disable_txvlan;
        new_config.tuning.disable_rxvlan = tunables.disable_rxvlan;
        new_config.tuning.disable_offload = tunables.disable_offload.clone();
    } else {
        new_config.tuning = Default::default();
    }
    Ok(())
}

fn migrate_bridge(
    _old_config: &EtcLqos,
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    if python_config.on_astick {
        new_config.bridge = None;
        new_config.single_interface = Some(SingleInterfaceConfig {
            interface: python_config.interface_a.clone(),
            internet_vlan: python_config.stick_vlan_a as u32,
            network_vlan: python_config.stick_vlan_b as u32,
            mtu: None,
        });
    } else {
        new_config.single_interface = None;
        new_config.bridge = Some(BridgeConfig {
            to_internet: python_config.interface_b.clone(),
            to_network: python_config.interface_a.clone(),
            wires: Vec::new(),
            mtu: None,
        });
    }
    Ok(())
}

fn migrate_queues(
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    new_config.queues.default_sqm = python_config.sqm.clone();
    new_config
        .queues
        .set_queue_mode(if python_config.monitor_only_mode {
            super::QueueMode::Observe
        } else {
            super::QueueMode::Shape
        });
    new_config.queues.uplink_bandwidth_mbps =
        python_config.upstream_bandwidth_capacity_upload_mbps as f64;
    new_config.queues.downlink_bandwidth_mbps =
        python_config.upstream_bandwidth_capacity_download_mbps as f64;
    new_config.queues.generated_pn_upload_mbps = python_config.generated_pnupload_mbps as u64;
    new_config.queues.generated_pn_download_mbps = python_config.generated_pndownload_mbps as u64;
    new_config.queues.dry_run = !python_config.enable_actual_shell_commands;
    new_config.queues.sudo = python_config.run_shell_commands_as_sudo;
    if python_config.queues_available_override == 0 {
        new_config.queues.override_available_queues = None;
    } else {
        new_config.queues.override_available_queues =
            Some(python_config.queues_available_override as u32);
    }
    new_config.queues.use_binpacking = python_config.use_bin_packing_to_balance_cpu;
    Ok(())
}

fn migrate_lts(old_config: &EtcLqos, new_config: &mut Config) -> Result<(), MigrationError> {
    if let Some(lts) = &old_config.long_term_stats {
        new_config.long_term_stats.gather_stats = lts.gather_stats;
        new_config.long_term_stats.collation_period_seconds = lts.collation_period_seconds;
        new_config.long_term_stats.license_key = lts.license_key.clone();
    } else {
        new_config.long_term_stats = super::v15::LongTermStats::default();
    }
    Ok(())
}

fn migrate_ip_ranges(
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    new_config.ip_ranges.ignore_subnets = python_config.ignore_subnets.clone();
    new_config.ip_ranges.allow_subnets = python_config.allowed_subnets.clone();
    Ok(())
}

fn migrate_integration_common(
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    new_config.integration_common.circuit_name_as_address = python_config.circuit_name_use_address;
    new_config.integration_common.queue_refresh_interval_mins =
        python_config.queue_refresh_interval_mins as u32;
    new_config.integration_common.use_mikrotik_ipv6 = python_config.find_ipv6using_mikrotik_api;
    Ok(())
}

/// §`lqos-74t.31` W2 (MIGRATE): map the v2 UISP reporting period onto v3's
/// integration poll.
///
/// - The v2 `uisp_reporting_interval_seconds` is **SECONDS**; v3's
///   `integration_common.queue_refresh_interval_mins` is **MINUTES** ⇒ convert
///   (`seconds / 60`, rounded to nearest, clamped to `>= 1`). A direct assign
///   would be a **60×** error (300 s -> 300 min).
/// - **Overlay only when** the python-derived `queue_refresh_interval_mins` is
///   still the default (an explicit python value wins).
/// - **`None`** meant "UISP disabled" in v2, but v3's enable is
///   `python_config.automatic_import_uisp` (not this key) ⇒ `None` does NOT
///   overlay.
fn migrate_uisp_reporting_interval(old_config: &EtcLqos, new_config: &mut Config) {
    let Some(seconds) = old_config
        .long_term_stats
        .as_ref()
        .and_then(|lts| lts.uisp_reporting_interval_seconds)
    else {
        return;
    };
    let default_mins = super::v15::IntegrationConfig::default().queue_refresh_interval_mins;
    if new_config.integration_common.queue_refresh_interval_mins != default_mins {
        return; // an explicit python poll wins — never override it
    }
    let minutes = ((seconds as f64) / 60.0).round().max(1.0) as u32;
    new_config.integration_common.queue_refresh_interval_mins = minutes;
}

fn migrate_splynx(
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    new_config.splynx_integration.enable_splynx = python_config.automatic_import_splynx;
    new_config.splynx_integration.api_key = python_config.splynx_api_key.clone();
    new_config.splynx_integration.api_secret = python_config.splynx_api_secret.clone();
    new_config.splynx_integration.url = python_config.splynx_api_url.clone();
    new_config.topology.compile_mode = "ap_site".to_string();
    Ok(())
}

fn migrate_powercode(
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    new_config.powercode_integration.enable_powercode = python_config.automatic_import_powercode;
    new_config.powercode_integration.powercode_api_url = python_config.powercode_api_url.clone();
    new_config.powercode_integration.powercode_api_key = python_config.powercode_api_key.clone();
    Ok(())
}

fn migrate_sonar(
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    new_config.sonar_integration.enable_sonar = python_config.automatic_import_sonar;
    new_config.sonar_integration.sonar_api_url = python_config.sonar_api_url.clone();
    new_config.sonar_integration.sonar_api_key = python_config.sonar_api_key.clone();
    new_config.sonar_integration.snmp_community = python_config.snmp_community.clone();
    Ok(())
}

fn migrate_uisp(
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    new_config.uisp_integration.enable_uisp = python_config.automatic_import_uisp;
    new_config.uisp_integration.token = python_config.uisp_auth_token.clone();
    new_config.uisp_integration.url = python_config.uispbase_url.clone();
    new_config.uisp_integration.site = python_config.uisp_site.clone();
    new_config.uisp_integration.strategy = python_config.uisp_strategy.clone();
    new_config.topology.compile_mode =
        crate::etc::v15::normalize_topology_compile_mode(&python_config.uisp_strategy)
            .unwrap_or("full")
            .to_string();
    new_config.uisp_integration.suspended_strategy = python_config.uisp_suspended_strategy.clone();
    new_config.uisp_integration.airmax_capacity = python_config.air_max_capacity as f32;
    new_config.uisp_integration.ltu_capacity = python_config.ltu_capacity as f32;
    new_config.uisp_integration.exclude_sites = python_config.exclude_sites.clone();
    new_config.uisp_integration.ipv6_with_mikrotik = python_config.find_ipv6using_mikrotik_api;
    new_config.uisp_integration.bandwidth_overhead_factor =
        python_config.bandwidth_overhead_factor as f32;
    new_config.uisp_integration.commit_bandwidth_multiplier =
        python_config.committed_bandwidth_multiplier as f32;
    // TODO: ExceptionCPEs is going to require some real work
    Ok(())
}

fn migrate_influx(
    python_config: &PythonMigration,
    new_config: &mut Config,
) -> Result<(), MigrationError> {
    if python_config.influx_enabled {
        let cfg = InfluxDbConfig {
            enable_influxdb: python_config.influx_enabled,
            url: python_config.influx_dburl.clone(),
            bucket: python_config.influx_dbbucket.clone(),
            org: python_config.influx_dborg.clone(),
            token: python_config.influx_dbtoken.clone(),
        };
        new_config.influxdb = Some(cfg);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::etc::test_data::OLD_CONFIG;

    #[test]
    fn legacy_migration_defaults_cpu_governor_to_true_when_missing() {
        let old_raw = OLD_CONFIG
            .lines()
            .filter(|line| !line.trim().starts_with("set_cpu_governor_performance"))
            .collect::<Vec<_>>()
            .join("\n");
        let old_config = EtcLqos::load_from_string(&old_raw).expect("Legacy config should parse");
        let python_config = PythonMigration {
            sqm: "cake diffserv4".to_string(),
            upstream_bandwidth_capacity_download_mbps: 1000,
            upstream_bandwidth_capacity_upload_mbps: 1000,
            generated_pndownload_mbps: 1000,
            generated_pnupload_mbps: 1000,
            interface_a: "veth_tointernal".to_string(),
            interface_b: "veth_toexternal".to_string(),
            enable_actual_shell_commands: true,
            ..Default::default()
        };

        let migrated =
            do_migration_14_to_15(&old_config, &python_config).expect("Migration should succeed");
        assert!(migrated.tuning.set_cpu_governor_performance);
    }

    /// §`lqos-74t.31` W2: the v2 UISP reporting period is SECONDS; the v3 poll is
    /// MINUTES. Guard the 60x conversion + the overlay precedence + the None case.
    #[test]
    fn uisp_reporting_interval_migrates_seconds_to_minutes() {
        fn old_with(secs: Option<u64>) -> EtcLqos {
            let lts = match secs {
                Some(s) => format!(
                    "gather_stats = true\ncollation_period_seconds = 60\n\
                     uisp_reporting_interval_seconds = {s}\n"
                ),
                None => "gather_stats = true\ncollation_period_seconds = 60\n".to_string(),
            };
            let raw = format!(
                "lqos_directory = '/tmp'\nqueue_check_period_ms = 1000\n\
                 [long_term_stats]\n{lts}"
            );
            EtcLqos::load_from_string(&raw).expect("v2 config parses")
        }

        // 300 s -> 5 min (NOT 300); 90 s -> 2 min (rounded); 10 s -> 1 min (clamped).
        for (secs, expected) in [(300u64, 5u32), (90, 2), (10, 1)] {
            let mut new = Config::default();
            migrate_uisp_reporting_interval(&old_with(Some(secs)), &mut new);
            assert_eq!(
                new.integration_common.queue_refresh_interval_mins, expected,
                "uisp_reporting_interval_seconds={secs} must become {expected} minutes"
            );
        }
        // An explicit python-derived poll wins (no overlay).
        let mut explicit = Config::default();
        explicit.integration_common.queue_refresh_interval_mins = 7;
        migrate_uisp_reporting_interval(&old_with(Some(300)), &mut explicit);
        assert_eq!(explicit.integration_common.queue_refresh_interval_mins, 7);
        // None (v2 "UISP disabled") does NOT overlay — v3's enable owns that.
        let mut none_case = Config::default();
        migrate_uisp_reporting_interval(&old_with(None), &mut none_case);
        assert_eq!(
            none_case.integration_common.queue_refresh_interval_mins,
            crate::etc::v15::IntegrationConfig::default().queue_refresh_interval_mins
        );
    }
}
