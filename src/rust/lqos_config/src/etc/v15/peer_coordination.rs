//! `[peer_coordination]` configuration.
//!
//! The section is optional. A configuration without it is the disabled
//! default: no shared key, no peers, and port 9736. Semantic validation only
//! runs when `enabled` is true, so a disabled section can hold staged settings.
//!
//! This module only parses and validates the surface. It never starts a peer
//! actor and never mutates any other setting.

use allocative::Allocative;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::IpAddr;

/// Default port for peer coordination.
pub const DEFAULT_PEER_COORDINATION_PORT: u16 = 9736;
/// Minimum shared-key length in UTF-8 bytes when peer coordination is enabled.
pub const MIN_PEER_COORDINATION_SHARED_KEY_BYTES: usize = 32;
/// Placeholder printed in place of the shared key by [`std::fmt::Debug`].
const REDACTED_SHARED_KEY: &str = "REDACTED";

/// Peer coordination configuration (`[peer_coordination]`).
///
/// Unknown keys are tolerated: serde ignores them and the section still
/// parses. Every field has a default, so a partial section is valid.
#[derive(Clone, Serialize, Deserialize, PartialEq, Allocative)]
#[serde(default)]
pub struct PeerCoordinationConfig {
    /// Whether peer coordination is enabled. Defaults to `false`.
    pub enabled: bool,
    /// Shared cluster key. Defaults to empty. Must contain at least
    /// [`MIN_PEER_COORDINATION_SHARED_KEY_BYTES`] UTF-8 bytes and be non-empty
    /// after trimming when enabled; the stored key is never trimmed.
    pub shared_key: String,
    /// Peer addresses to coordinate with. Defaults to empty. Must be non-empty,
    /// duplicate-free, and contain no unspecified address (`0.0.0.0` or `::`)
    /// when enabled. IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) are
    /// canonicalized to IPv4 before those checks.
    pub peers: Vec<IpAddr>,
    /// Peer coordination port. Defaults to [`DEFAULT_PEER_COORDINATION_PORT`]
    /// and must be nonzero when enabled.
    pub port: u16,
}

impl Default for PeerCoordinationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            shared_key: String::new(),
            peers: Vec::new(),
            port: DEFAULT_PEER_COORDINATION_PORT,
        }
    }
}

/// Debug placeholder that prints `REDACTED` without quotes.
struct RedactedSharedKey;

impl std::fmt::Debug for RedactedSharedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(REDACTED_SHARED_KEY)
    }
}

impl std::fmt::Debug for PeerCoordinationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerCoordinationConfig")
            .field("enabled", &self.enabled)
            .field("shared_key", &RedactedSharedKey)
            .field("peers", &self.peers)
            .field("port", &self.port)
            .finish()
    }
}

impl PeerCoordinationConfig {
    /// Returns true when every field equals the section default.
    pub(crate) fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// Validates the peer coordination section.
    ///
    /// When `enabled` is false the section is treated as staged settings and
    /// all semantic checks are skipped. When enabled, refuses an empty or
    /// shorter-than-32-byte `shared_key` (the stored key is never trimmed),
    /// empty `peers`, duplicate peers, the unspecified address (`0.0.0.0` or
    /// `::`), and `port = 0`. Peers are canonicalized with
    /// [`IpAddr::to_canonical`] first, so an IPv4-mapped IPv6 address is
    /// checked and deduplicated as its IPv4 identity.
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if self.shared_key.trim().is_empty() {
            return Err("peer_coordination.shared_key must not be empty when enabled".to_string());
        }
        if self.shared_key.len() < MIN_PEER_COORDINATION_SHARED_KEY_BYTES {
            return Err(format!(
                "peer_coordination.shared_key must be at least {MIN_PEER_COORDINATION_SHARED_KEY_BYTES} bytes when enabled"
            ));
        }
        if self.peers.is_empty() {
            return Err("peer_coordination.peers must not be empty when enabled".to_string());
        }
        if self.port == 0 {
            return Err("peer_coordination.port must be nonzero when enabled".to_string());
        }
        let mut seen = HashSet::with_capacity(self.peers.len());
        for peer in &self.peers {
            let canonical = peer.to_canonical();
            if canonical.is_unspecified() {
                return Err(format!(
                    "peer_coordination.peers must not contain the unspecified address {peer}"
                ));
            }
            if !seen.insert(canonical) {
                return Err(format!(
                    "peer_coordination.peers contains duplicate address {peer}"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    const VALID_KEY: &str = "0123456789abcdef0123456789abcdef";

    fn enabled_config() -> PeerCoordinationConfig {
        PeerCoordinationConfig {
            enabled: true,
            shared_key: VALID_KEY.to_string(),
            peers: vec![
                "192.0.2.10".parse().expect("IPv4 peer"),
                "2001:db8::10".parse().expect("IPv6 peer"),
            ],
            port: DEFAULT_PEER_COORDINATION_PORT,
        }
    }

    #[test]
    fn defaults_parse_and_validate() {
        let cfg: PeerCoordinationConfig = toml::from_str("").expect("empty section parses");
        assert!(!cfg.enabled);
        assert!(cfg.shared_key.is_empty());
        assert!(cfg.peers.is_empty());
        assert_eq!(cfg.port, DEFAULT_PEER_COORDINATION_PORT);
        assert!(cfg.is_default());
        assert!(cfg.validate().is_ok());

        let partial: PeerCoordinationConfig =
            toml::from_str("port = 9740\n").expect("partial section parses");
        assert_eq!(partial.port, 9740);
        assert_eq!(partial.shared_key, "");
        assert!(partial.peers.is_empty());
    }

    #[test]
    fn omitted_section_is_default_and_not_serialized() {
        let config =
            Config::load_from_string(include_str!("example.toml")).expect("example config parses");
        assert_eq!(config.peer_coordination, PeerCoordinationConfig::default());
        let saved = toml::to_string_pretty(&config).expect("config serializes");
        assert!(
            !saved.contains("peer_coordination"),
            "the default section must stay out of lqos.conf: {saved}"
        );
    }

    #[test]
    fn enabled_section_round_trips() {
        let raw = format!(
            "{}\n[peer_coordination]\nenabled = true\nshared_key = \"{VALID_KEY}\"\npeers = [\"192.0.2.10\", \"2001:db8::10\"]\nport = 9740\n",
            include_str!("example.toml")
        );
        let config = Config::load_from_string(&raw).expect("enabled section loads");
        assert_eq!(
            config.peer_coordination,
            PeerCoordinationConfig {
                port: 9740,
                ..enabled_config()
            }
        );
        let saved = toml::to_string_pretty(&config).expect("config serializes");
        assert!(
            saved.contains(VALID_KEY),
            "the stored key is written to disk"
        );
        let reloaded = Config::load_from_string(&saved).expect("saved config reloads");
        assert_eq!(reloaded.peer_coordination, config.peer_coordination);
    }

    #[test]
    fn invalid_enabled_sections_are_rejected() {
        let short_key = PeerCoordinationConfig {
            shared_key: "x".repeat(MIN_PEER_COORDINATION_SHARED_KEY_BYTES - 1),
            ..enabled_config()
        };
        let error = short_key.validate().expect_err("short key rejected");
        assert!(error.contains("shared_key"), "{error}");

        let whitespace_key = PeerCoordinationConfig {
            shared_key: " ".repeat(MIN_PEER_COORDINATION_SHARED_KEY_BYTES),
            ..enabled_config()
        };
        let error = whitespace_key.validate().expect_err("blank key rejected");
        assert!(error.contains("shared_key"), "{error}");

        let empty_peers = PeerCoordinationConfig {
            peers: Vec::new(),
            ..enabled_config()
        };
        let error = empty_peers.validate().expect_err("empty peers rejected");
        assert!(error.contains("peers"), "{error}");

        let duplicate_peers = PeerCoordinationConfig {
            peers: vec![
                "192.0.2.10".parse().expect("peer"),
                "192.0.2.10".parse().expect("duplicate peer"),
            ],
            ..enabled_config()
        };
        let error = duplicate_peers.validate().expect_err("duplicates rejected");
        assert!(error.contains("duplicate"), "{error}");

        for unspecified in ["0.0.0.0", "::"] {
            let cfg = PeerCoordinationConfig {
                peers: vec![unspecified.parse().expect("unspecified address")],
                ..enabled_config()
            };
            let error = cfg.validate().expect_err("unspecified address rejected");
            assert!(error.contains("unspecified"), "{unspecified}: {error}");
        }

        let zero_port = PeerCoordinationConfig {
            port: 0,
            ..enabled_config()
        };
        let error = zero_port.validate().expect_err("port 0 rejected");
        assert!(error.contains("port"), "{error}");
    }

    #[test]
    fn ipv4_mapped_peers_are_canonicalized_for_validation() {
        for mapped_zero in ["::ffff:0.0.0.0", "::ffff:0:0"] {
            let cfg = PeerCoordinationConfig {
                peers: vec![mapped_zero.parse().expect("mapped unspecified address")],
                ..enabled_config()
            };
            let error = cfg.validate().expect_err("mapped unspecified address rejected");
            assert!(error.contains("unspecified"), "{mapped_zero}: {error}");
        }

        for peers in [
            ["192.0.2.10", "::ffff:192.0.2.10"],
            ["::ffff:192.0.2.10", "192.0.2.10"],
            ["192.0.2.10", "::ffff:c000:020a"],
        ] {
            let cfg = PeerCoordinationConfig {
                peers: peers
                    .iter()
                    .map(|peer| peer.parse().expect("peer address"))
                    .collect(),
                ..enabled_config()
            };
            let error = cfg.validate().expect_err("native/mapped duplicate rejected");
            assert!(error.contains("duplicate"), "{peers:?}: {error}");
        }

        let distinct = PeerCoordinationConfig {
            peers: vec![
                "192.0.2.10".parse().expect("native peer"),
                "::ffff:192.0.2.11".parse().expect("mapped distinct peer"),
                "2001:db8::10".parse().expect("IPv6 peer"),
            ],
            ..enabled_config()
        };
        assert!(distinct.validate().is_ok());
    }

    #[test]
    fn shared_key_minimum_is_measured_in_utf8_bytes() {
        let at_boundary = PeerCoordinationConfig {
            shared_key: "é".repeat(16),
            ..enabled_config()
        };
        assert_eq!(
            at_boundary.shared_key.len(),
            MIN_PEER_COORDINATION_SHARED_KEY_BYTES
        );
        assert!(at_boundary.validate().is_ok());

        let too_short = PeerCoordinationConfig {
            shared_key: "é".repeat(15),
            ..enabled_config()
        };
        assert!(too_short.shared_key.len() < MIN_PEER_COORDINATION_SHARED_KEY_BYTES);
        assert!(too_short.validate().is_err());
    }

    #[test]
    fn disabled_section_preserves_staged_settings() {
        let staged = PeerCoordinationConfig {
            enabled: false,
            shared_key: "short".to_string(),
            peers: vec![
                "0.0.0.0".parse().expect("unspecified address"),
                "192.0.2.10".parse().expect("peer"),
                "192.0.2.10".parse().expect("duplicate peer"),
            ],
            port: 0,
        };
        assert!(staged.validate().is_ok());
        assert!(!staged.is_default());
        let saved = toml::to_string_pretty(&staged).expect("staged section serializes");
        let reloaded: PeerCoordinationConfig =
            toml::from_str(&saved).expect("staged section parses");
        assert_eq!(reloaded, staged);
    }

    #[test]
    fn config_load_rejects_invalid_enabled_section_and_bad_ip_syntax() {
        let raw = format!(
            "{}\n[peer_coordination]\nenabled = true\nshared_key = \"short\"\npeers = [\"192.0.2.10\"]\n",
            include_str!("example.toml")
        );
        let error = Config::load_from_string(&raw).expect_err("short key rejected on load");
        assert!(error.contains("peer_coordination.shared_key"), "{error}");

        let raw = format!(
            "{}\n[peer_coordination]\nenabled = false\npeers = [\"not-an-ip\"]\n",
            include_str!("example.toml")
        );
        let error = Config::load_from_string(&raw).expect_err("malformed IP fails parse");
        assert!(error.contains("Error parsing config"), "{error}");
    }

    #[test]
    fn debug_redacts_shared_key() {
        let cfg = enabled_config();
        for rendered in [format!("{cfg:?}"), format!("{cfg:#?}")] {
            assert!(rendered.contains("shared_key: REDACTED"), "{rendered}");
            assert!(!rendered.contains(VALID_KEY), "{rendered}");
        }
        let config = Config {
            peer_coordination: cfg,
            ..Config::default()
        };
        let rendered = format!("{config:?}");
        assert!(rendered.contains("REDACTED"));
        assert!(!rendered.contains(VALID_KEY));
    }
}
