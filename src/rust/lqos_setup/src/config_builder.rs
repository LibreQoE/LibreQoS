use std::path::{Path, PathBuf};

use parking_lot::Mutex;

use once_cell::sync::Lazy;

pub static CURRENT_CONFIG: Lazy<Mutex<ConfigBuilder>> =
    Lazy::new(|| Mutex::new(ConfigBuilder::new()));

/// The v3 dataplane modes (card #224 follow-up #3). `Linux` is the two-port
/// DPDK bridge; the name is kept for the existing call sites. The v2 "XDP
/// bridge" mode is gone: nothing ever selected it in v3, and it wrote the same
/// `[bridge]` config as `Linux`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeMode {
    Linux,
    Single,
}

#[derive(Clone, Debug)]
pub struct ConfigBuilder {
    pub bridge_mode: BridgeMode,
    pub to_internet: String,
    pub to_network: String,
    pub internet_vlan: u32,
    pub network_vlan: u32,
    pub mbps_to_internet: u64,
    pub mbps_to_network: u64,
    pub allow_subnets: Vec<String>,
    pub node_name: String,
    pub config_load_error: Option<String>,
    pub config_warning: Option<String>,
}

impl ConfigBuilder {
    pub fn new() -> Self {
        let config_path = current_config_path();
        let explicit_config = std::env::var_os("LQOS_CONFIG");
        let explicit_path = explicit_config.as_deref().map(Path::new);
        let config_warning = config_path_warning(explicit_path);
        match lqos_config::load_config() {
            Ok(cfg) => {
                let mut to_internet = String::new();
                let mut to_network = String::new();
                let mut internet_vlan = 0;
                let mut network_vlan = 0;
                let mode = if let Some(bridge) = &cfg.bridge {
                    to_internet = bridge.to_internet.clone();
                    to_network = bridge.to_network.clone();
                    BridgeMode::Linux
                } else if let Some(si) = &cfg.single_interface {
                    to_internet = si.interface.clone();
                    internet_vlan = si.internet_vlan;
                    network_vlan = si.network_vlan;
                    BridgeMode::Single
                } else {
                    BridgeMode::Linux
                };
                ConfigBuilder {
                    bridge_mode: mode,
                    to_internet,
                    to_network,
                    internet_vlan,
                    network_vlan,
                    mbps_to_internet: cfg.queues.downlink_bandwidth_mbps.round() as u64,
                    mbps_to_network: cfg.queues.uplink_bandwidth_mbps.round() as u64,
                    allow_subnets: cfg.ip_ranges.allow_subnets.clone(),
                    node_name: cfg.node_name.clone(),
                    config_load_error: None,
                    config_warning,
                }
            }
            Err(error) => {
                let config_load_error = existing_config_load_error_for_path(
                    &config_path,
                    explicit_path.is_some(),
                    &error,
                );
                // Default configuration if no config is loaded
                ConfigBuilder {
                    bridge_mode: BridgeMode::Linux,
                    to_internet: String::new(),
                    to_network: String::new(),
                    internet_vlan: 0,
                    network_vlan: 0,
                    mbps_to_internet: 9_400,
                    mbps_to_network: 9_400,
                    allow_subnets: vec![
                        "172.16.0.0/12".to_string(),
                        "10.0.0.0/8".to_string(),
                        "100.64.0.0/10".to_string(),
                        "192.168.0.0/16".to_string(),
                    ],
                    node_name: "LibreQoS".to_string(),
                    config_load_error,
                    config_warning,
                }
            }
        }
    }
}

/// The resolved configuration path (read AND write). Delegates to the single
/// `lqos_config` resolver so the setup flow and the daemon cannot diverge.
pub fn current_config_path() -> PathBuf {
    PathBuf::from(lqos_config::config_path())
}

/// A visible startup warning when the environment pins a non-canonical config.
/// `LQOS_CONFIG` is a supported override (the daemon pins it too), so warn
/// rather than silently ignore it.
fn config_path_warning(explicit_path: Option<&Path>) -> Option<String> {
    let explicit_path = explicit_path?;
    let default_path = Path::new(lqos_config::DEFAULT_CONFIG_PATH);
    if explicit_path == default_path {
        return None;
    }
    Some(format!(
        "LQOS_CONFIG is set to {} (not the canonical {}). Setup will use that file; run plain `sudo lqos_setup` or unset LQOS_CONFIG if this is not intentional.",
        explicit_path.display(),
        default_path.display()
    ))
}

fn existing_config_load_error_for_path(
    config_path: &Path,
    explicit: bool,
    error: &dyn std::fmt::Display,
) -> Option<String> {
    if config_path.exists() {
        return Some(format!(
            "Existing LibreQoS configuration at {} could not be loaded: {error}. Fix or replace it before setup can continue.",
            config_path.display()
        ));
    }
    if explicit {
        return Some(format!(
            "LQOS_CONFIG points to {}, but that file does not exist. Fix or unset LQOS_CONFIG before setup can continue.",
            config_path.display()
        ));
    }
    None
}

pub fn existing_config_load_error() -> Option<String> {
    // Recompute against the current environment rather than trusting the
    // process-start builder snapshot: tests and a re-exec after changing
    // LQOS_CONFIG must see the file the TUI will actually write.
    let config_path = current_config_path();
    let explicit = std::env::var_os("LQOS_CONFIG").is_some();
    match lqos_config::load_config() {
        Ok(_) => None,
        Err(error) => existing_config_load_error_for_path(&config_path, explicit, &error),
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigBuilder, config_path_warning};
    use crate::test_support::ConfigEnvGuard;
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(name: &str, suffix: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "libreqos-setup-{name}-{}-{unique}.{suffix}",
            std::process::id()
        ))
    }

    #[test]
    fn invalid_existing_config_sets_blocking_load_error() {
        let path = unique_temp_path("invalid-config", "toml");
        fs::write(&path, "not valid toml = [\n").expect("write invalid config");
        let _env_guard = ConfigEnvGuard::set_lqos_config(&path);

        let builder = ConfigBuilder::new();

        let message = builder.config_load_error.expect("load error");
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("could not be loaded:"), "{message}");
        assert!(
            message.to_lowercase().contains("toml") || message.contains("expected"),
            "{message}"
        );

        fs::remove_file(path).expect("remove temp config");
    }

    #[test]
    fn missing_explicit_config_is_a_startup_error() {
        let path = unique_temp_path("missing-config", "toml");
        let _env_guard = ConfigEnvGuard::set_lqos_config(&path);

        let builder = ConfigBuilder::new();

        let message = builder.config_load_error.expect("missing file error");
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("does not exist"), "{message}");
    }

    #[test]
    fn valid_alternate_config_warns_but_does_not_block() {
        let path = unique_temp_path("alternate-config", "toml");
        fs::write(
            &path,
            include_str!("../../lqos_config/src/etc/v15/example.toml"),
        )
        .expect("write alternate config");
        let _env_guard = ConfigEnvGuard::set_lqos_config(&path);

        let builder = ConfigBuilder::new();

        assert!(builder.config_load_error.is_none());
        let warning = builder.config_warning.expect("alternate path warning");
        assert!(warning.contains(&path.display().to_string()), "{warning}");
        assert!(warning.contains(lqos_config::DEFAULT_CONFIG_PATH), "{warning}");
    }

    #[test]
    fn canonical_config_path_has_no_warning() {
        assert!(
            config_path_warning(Some(Path::new(lqos_config::DEFAULT_CONFIG_PATH))).is_none()
        );
        assert!(config_path_warning(None).is_none());
    }
}
