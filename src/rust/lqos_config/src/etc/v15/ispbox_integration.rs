use allocative::Allocative;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Allocative)]
pub struct IspboxIntegration {
    #[serde(default)]
    pub enable_ispbox: bool,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_url: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    60
}

impl Default for IspboxIntegration {
    fn default() -> Self {
        IspboxIntegration {
            enable_ispbox: false,
            api_key: "".to_string(),
            api_url: "".to_string(),
            timeout_secs: default_timeout_secs(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_timeout_is_sixty_seconds() {
        let integration = IspboxIntegration::default();
        assert_eq!(integration.timeout_secs, 60);
        assert!(!integration.enable_ispbox);
    }
}
