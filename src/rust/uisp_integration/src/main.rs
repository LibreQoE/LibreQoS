//! Rust version of the UISP Integration from LibreQoS. This will probably
//! be ported back to Python, with Rust support structures - but I'll iterate
//! faster in Rust.

mod blackboard;
mod device_telemetry;
#[warn(missing_docs)]
mod errors;
mod ethernet_advisory;
pub mod ip_ranges;
mod strategies;
pub mod uisp_types;

use crate::errors::UispIntegrationError;
use crate::ip_ranges::IpRanges;
pub use blackboard::*;
use lqos_config::Config;
use lqos_utils::rustls::ensure_rustls_crypto_provider;
use tokio::time::Instant;
use tracing::{debug, error, info};

/// Start the tracing/logging system
fn init_tracing() {
    tracing_subscriber::fmt()
        .with_file(true)
        .with_line_number(true)
        .compact()
        .init();
}

fn check_enabled_status(config: &Config) -> Result<(), UispIntegrationError> {
    if !config.uisp_integration.enable_uisp {
        error!("UISP Integration is disabled in /etc/lqos.conf");
        error!("Integration will not run.");
        Err(UispIntegrationError::IntegrationDisabled)
    } else {
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), UispIntegrationError> {
    let now = Instant::now();
    init_tracing();
    ensure_rustls_crypto_provider().map_err(|e| {
        error!("Unable to initialize Rustls crypto provider");
        error!("{e}");
        UispIntegrationError::UispConnectError
    })?;
    info!("UISP Integration 2.0-rust");

    // Load the configuration
    debug!("Loading Configuration");
    let config = lqos_config::load_config().map_err(|e| {
        error!("Unable to load configuration");
        error!("{e:?}");
        UispIntegrationError::CannotLoadConfig
    })?;

    // Check that we're allowed to run
    check_enabled_status(&config)?;

    // Build our allowed/excluded IP ranges
    let ip_ranges = IpRanges::new(&config)?;

    // Select a strategy and go from there
    strategies::build_with_strategy(config, ip_ranges).await?;

    // Print timings
    let elapsed = now.elapsed();
    info!(
        "UISP Integration Run Completed in {:.3} seconds",
        elapsed.as_secs_f32()
    );

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use lqos_config::Config;

    #[test]
    fn test_uisp_disabled() {
        let mut cfg = Config::default();
        cfg.uisp_integration.enable_uisp = false;
        let result = check_enabled_status(&cfg);
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err(),
            UispIntegrationError::IntegrationDisabled
        );
    }

    #[test]
    fn test_uisp_enabled() {
        let mut cfg = Config::default();
        cfg.uisp_integration.enable_uisp = true;
        let result = check_enabled_status(&cfg);
        assert!(result.is_ok());
    }

    /// Rung 1.5 §1.4 deletion audit: the UISP adapter crate has no
    /// ShapedDevices.csv / network.json writer outside tests. (Adapter-B's
    /// `lqos_python` CSV echo and the DIY editor writer live in other crates
    /// and are intentionally out of scope.)
    #[test]
    fn no_legacy_csv_or_network_json_writer_in_this_crate() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        collect_legacy_writers(&root, &mut offenders);
        assert!(offenders.is_empty(), "legacy writers remain: {offenders:?}");
    }

    fn collect_legacy_writers(dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("strategies dir should read") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                collect_legacy_writers(&path, out);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).expect("source should read");
            if src.contains(concat!("join(", "\"ShapedDevices.csv\")"))
                || src.contains(concat!("join(", "\"network.json\")"))
            {
                out.push(path.display().to_string());
            }
        }
    }
}
