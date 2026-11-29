use crate::sanity_checks::SanityCheck;
use lqos_config::load_config;
use std::path::Path;

pub fn config_exists(results: &mut Vec<SanityCheck>) {
    let config_path = lqos_config::config_path();
    let path = Path::new(&config_path);
    let mut result = SanityCheck {
        name: "Config File Exists".to_string(),
        ..Default::default()
    };
    if path.exists() {
        result.success = true;
    } else {
        result.success = false;
        result.comments = format!("{config_path} could not be opened");
    }

    results.push(result);
}

pub fn can_load_config(results: &mut Vec<SanityCheck>) {
    let mut result = SanityCheck {
        name: "Config File Can Be Loaded".to_string(),
        ..Default::default()
    };
    let cfg = load_config();
    if cfg.is_ok() {
        result.success = true;
    } else {
        result.success = false;
        result.comments = "Configuration file could not be loaded".to_string();
    }
    results.push(result);
}
