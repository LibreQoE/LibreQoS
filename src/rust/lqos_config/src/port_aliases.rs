//! lqos-74t.207.2 (C2): operator names for the dataplane ports.
//!
//! Keyed by PCI address (BDF), because a DPDK-bound port has no kernel name
//! and the BDF survives re-binds. Stored in `lqos.conf` as
//! `[port_aliases]` `"0000:03:00.0" = "Uplink to core-sw1"`.

use std::collections::BTreeMap;

/// Longest accepted alias, in characters.
pub const PORT_ALIAS_MAX_CHARS: usize = 32;

/// True for a full PCI address `dddd:bb:dd.f` (hex domain/bus/device, 0-7 function).
pub fn is_pci_bdf(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 12 || bytes[4] != b':' || bytes[7] != b':' || bytes[10] != b'.' {
        return false;
    }
    let hex = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_hexdigit);
    hex(0..4) && hex(5..7) && hex(8..10) && (b'0'..=b'7').contains(&bytes[11])
}

/// The alias recorded for `bdf`, matching the BDF case-insensitively.
pub fn port_alias<'a>(aliases: &'a BTreeMap<String, String>, bdf: &str) -> Option<&'a str> {
    aliases
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(bdf))
        .map(|(_, alias)| alias.as_str())
        .filter(|alias| !alias.trim().is_empty())
}

/// Validates the whole alias map: BDF keys, non-empty printable names of at
/// most [`PORT_ALIAS_MAX_CHARS`], unique (case-insensitive) across ports.
pub fn validate_port_aliases(aliases: &BTreeMap<String, String>) -> Result<(), String> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    let mut keys: BTreeMap<String, &str> = BTreeMap::new();
    for (bdf, alias) in aliases {
        if !is_pci_bdf(bdf) {
            return Err(format!(
                "port alias key {bdf:?} is not a PCI address like 0000:03:00.0"
            ));
        }
        if let Some(other) = keys.insert(bdf.to_ascii_lowercase(), bdf) {
            return Err(format!("port {bdf} has two aliases (also as {other})"));
        }
        let name = alias.trim();
        if name.is_empty() {
            return Err(format!("the alias for {bdf} is empty"));
        }
        if name.chars().count() > PORT_ALIAS_MAX_CHARS {
            return Err(format!(
                "the alias for {bdf} is longer than {PORT_ALIAS_MAX_CHARS} characters"
            ));
        }
        if name.chars().any(char::is_control) {
            return Err(format!("the alias for {bdf} contains a control character"));
        }
        if let Some(other) = seen.insert(name.to_lowercase(), bdf) {
            return Err(format!(
                "the alias {name:?} is used by both {other} and {bdf}"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_pci_bdf, port_alias, validate_port_aliases};
    use std::collections::BTreeMap;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn bdf_shape_is_checked() {
        assert!(is_pci_bdf("0000:03:00.0"));
        assert!(is_pci_bdf("0000:AF:1f.7"));
        assert!(!is_pci_bdf("03:00.0"));
        assert!(!is_pci_bdf("0000:03:00.8"));
        assert!(!is_pci_bdf("ens19"));
    }

    #[test]
    fn good_aliases_pass_and_resolve_case_insensitively() {
        let aliases = map(&[("0000:03:00.0", "Uplink"), ("0000:03:00.1", "MDU core")]);
        assert!(validate_port_aliases(&aliases).is_ok());
        assert_eq!(port_alias(&aliases, "0000:03:00.0"), Some("Uplink"));
        assert_eq!(port_alias(&map(&[("0000:af:00.0", "x")]), "0000:AF:00.0"), Some("x"));
        assert_eq!(port_alias(&aliases, "0000:04:00.0"), None);
    }

    #[test]
    fn bad_aliases_are_refused() {
        assert!(validate_port_aliases(&map(&[("ens19", "x")])).is_err());
        assert!(validate_port_aliases(&map(&[("0000:03:00.0", "  ")])).is_err());
        assert!(validate_port_aliases(&map(&[("0000:03:00.0", &"x".repeat(33))])).is_err());
        assert!(validate_port_aliases(&map(&[("0000:03:00.0", "a\tb")])).is_err());
        assert!(
            validate_port_aliases(&map(&[("0000:03:00.0", "Uplink"), ("0000:03:00.1", "uplink")]))
                .is_err(),
            "two ports may not share a name"
        );
        assert!(
            validate_port_aliases(&map(&[("0000:af:00.0", "a"), ("0000:AF:00.0", "b")])).is_err(),
            "one port may not have two names"
        );
    }
}
