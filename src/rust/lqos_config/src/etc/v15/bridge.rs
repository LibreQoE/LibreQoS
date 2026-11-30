//! Defines a two-interface or transparent multi-wire bridge configuration.
//! A config file must contain EITHER this, or a `single_interface`
//! section, but not both.

use std::collections::BTreeSet;

use allocative::Allocative;
use serde::{Deserialize, Serialize};

/// The maximum number of transparent WAN<->LAN wires one bridge may configure.
pub const MAX_BRIDGE_WIRES: usize = 8;

/// One transparent wire pair inside `[bridge] wires = [...]`: each frame
/// arriving on `to_internet` exits on `to_network` (and vice versa), so an
/// ISP's LAG and its LACP pass through end to end.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, Allocative)]
pub struct BridgeWireConfig {
    /// Internet-facing interface name or PCI BDF.
    pub to_internet: String,
    /// Subscriber/network-facing interface name or PCI BDF.
    pub to_network: String,
}

/// Represents a two-interface or multi-wire bridge configuration.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Allocative)]
pub struct BridgeConfig {
    /// The name of the first interface, facing the Internet
    #[serde(default)]
    pub to_internet: String,

    /// The name of the second interface, facing the LAN
    #[serde(default)]
    pub to_network: String,

    /// Optional transparent multi-wire pairs (`1..=8`). When non-empty, each
    /// pair forms one transparent WAN<->LAN wire. The legacy single
    /// `to_internet`/`to_network` stays valid and means one wire.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wires: Vec<BridgeWireConfig>,

    /// Optional MTU for LibreQoS-managed Linux bridge interfaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u32>,
}

impl BridgeConfig {
    /// Returns the effective wire list: `self.wires` when configured, else the
    /// single legacy `(to_internet, to_network)` pair.
    pub fn effective_wires(&self) -> Vec<BridgeWireConfig> {
        if !self.wires.is_empty() {
            return self.wires.clone();
        }
        vec![BridgeWireConfig {
            to_internet: self.to_internet.clone(),
            to_network: self.to_network.clone(),
        }]
    }

    /// True when more than one transparent wire is configured.
    pub fn is_multi_wire(&self) -> bool {
        self.wires.len() > 1
    }

    /// Every non-empty configured dataplane interface across all effective
    /// wires, in `(to_internet, to_network)` order per wire.
    pub fn all_interfaces(&self) -> Vec<String> {
        let mut out = Vec::new();
        for wire in self.effective_wires() {
            let wan = wire.to_internet.trim();
            if !wan.is_empty() {
                out.push(wan.to_string());
            }
            let lan = wire.to_network.trim();
            if !lan.is_empty() {
                out.push(lan.to_string());
            }
        }
        out
    }

    /// Validates `[bridge]` interface configuration: when `wires` is non-empty,
    /// requires `1..=8` distinct non-empty pairs; when `wires` is empty,
    /// requires non-empty legacy `to_internet` and `to_network` (preserving
    /// fail-loud validation despite `#[serde(default)]`).
    pub fn validate_wires(&self) -> Result<(), String> {
        if self.wires.is_empty() {
            let wan = self.to_internet.trim();
            let lan = self.to_network.trim();
            if wan.is_empty() || wan.contains('\0') {
                return Err(
                    "bridge.to_internet must be a non-empty interface name or PCI BDF \
                     (or configure [[bridge.wires]])"
                        .to_string(),
                );
            }
            if lan.is_empty() || lan.contains('\0') {
                return Err(
                    "bridge.to_network must be a non-empty interface name or PCI BDF \
                     (or configure [[bridge.wires]])"
                        .to_string(),
                );
            }
            return Ok(());
        }
        if self.wires.len() > MAX_BRIDGE_WIRES {
            return Err(format!(
                "bridge.wires supports at most {MAX_BRIDGE_WIRES} wires (got {})",
                self.wires.len()
            ));
        }
        let mut seen = BTreeSet::new();
        for (idx, wire) in self.wires.iter().enumerate() {
            let wan = wire.to_internet.trim();
            let lan = wire.to_network.trim();
            if wan.is_empty() || wan.contains('\0') {
                return Err(format!("bridge.wires[{idx}].to_internet must be a non-empty interface name or PCI BDF"));
            }
            if lan.is_empty() || lan.contains('\0') {
                return Err(format!("bridge.wires[{idx}].to_network must be a non-empty interface name or PCI BDF"));
            }
            if !seen.insert(wan.to_ascii_lowercase()) {
                return Err(format!("bridge.wires[{idx}].to_internet '{wan}' is used more than once"));
            }
            if !seen.insert(lan.to_ascii_lowercase()) {
                return Err(format!("bridge.wires[{idx}].to_network '{lan}' is used more than once"));
            }
        }
        Ok(())
    }
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            to_internet: "eth0".to_string(),
            to_network: "eth1".to_string(),
            wires: Vec::new(),
            mtu: None,
        }
    }
}

/// Represents a single-interface bridge
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Allocative)]
pub struct SingleInterfaceConfig {
    /// The name of the interface
    pub interface: String,

    /// The VLAN ID facing the Internet
    pub internet_vlan: u32,

    /// The VLAN ID facing the LAN
    pub network_vlan: u32,

    /// Optional MTU for the LibreQoS-managed trunk interface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u32>,
}

impl Default for SingleInterfaceConfig {
    fn default() -> Self {
        Self {
            interface: "eth0".to_string(),
            internet_vlan: 2,
            network_vlan: 3,
            mtu: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BridgeConfig, BridgeWireConfig, MAX_BRIDGE_WIRES};

    #[test]
    fn bridge_wires_validate_count_and_uniqueness() {
        let valid = BridgeConfig {
            wires: vec![
                BridgeWireConfig {
                    to_internet: "ens1f0".into(),
                    to_network: "ens1f1".into(),
                },
                BridgeWireConfig {
                    to_internet: "ens2f0".into(),
                    to_network: "ens2f1".into(),
                },
            ],
            ..BridgeConfig::default()
        };
        assert!(valid.validate_wires().is_ok());
        assert!(valid.is_multi_wire());
        assert_eq!(valid.all_interfaces(), vec!["ens1f0", "ens1f1", "ens2f0", "ens2f1"]);

        let dup = BridgeConfig {
            wires: vec![
                BridgeWireConfig {
                    to_internet: "ens1f0".into(),
                    to_network: "ens1f1".into(),
                },
                BridgeWireConfig {
                    to_internet: "ens1f1".into(),
                    to_network: "ens2f1".into(),
                },
            ],
            ..BridgeConfig::default()
        };
        assert!(dup.validate_wires().is_err());

        let too_many = BridgeConfig {
            wires: (0..=MAX_BRIDGE_WIRES)
                .map(|i| BridgeWireConfig {
                    to_internet: format!("wan{i}"),
                    to_network: format!("lan{i}"),
                })
                .collect(),
            ..BridgeConfig::default()
        };
        assert!(too_many.validate_wires().is_err());

        let missing_legacy = BridgeConfig {
            to_internet: String::new(),
            to_network: "eth1".into(),
            wires: Vec::new(),
            mtu: None,
        };
        assert!(missing_legacy.validate_wires().is_err());
    }
}
