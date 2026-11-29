//! The bridge's systemd environment files, read the way systemd reads them
//! (card setup_bound_ports_and_boot_gate R4/R8). The bridge unit loads
//! `EnvironmentFile=/etc/libreqos/bridge.env` then
//! `EnvironmentFile=-/etc/libreqos/bridge.env.d/*.conf`; a later file wins, and
//! an empty later definition clears. Every Rust reader of those files (setup's
//! BDF pair, lqosd's tunnel-classification check) goes through here so they all
//! agree with what the running bridge actually sees.

use std::path::{Path, PathBuf};

/// The packaged bridge env file.
pub const BRIDGE_ENV_PATH: &str = "/etc/libreqos/bridge.env";
/// The drop-in dir (the unit's later `EnvironmentFile=` glob).
pub const BRIDGE_ENV_DROPIN_DIR: &str = "/etc/libreqos/bridge.env.d";

/// Parse one env-file line for the subset LibreQoS writes: `#`/`;` comments,
/// whitespace around the key and the `=`, and one matching pair of surrounding
/// single or double quotes. An empty value is kept (systemd sets it empty).
pub fn parse_env_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    let value = value.trim();
    let bytes = value.as_bytes();
    let quoted = bytes.len() >= 2
        && (bytes[0] == b'"' || bytes[0] == b'\'')
        && bytes[bytes.len() - 1] == bytes[0];
    Some((key, if quoted { &value[1..value.len() - 1] } else { value }))
}

/// The LAST definition of `key` in one file, INCLUDING an empty value.
/// `None` = not defined (or the file is unreadable).
pub fn env_file_raw(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .filter_map(parse_env_line)
        .filter(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
        .last()
}

/// The drop-ins systemd loads for `<dir>/*.conf`: `*.conf` names that are not
/// dot-files (the glob skips them), in lexical order.
pub fn env_dropins_in(dir: &Path) -> Vec<PathBuf> {
    let mut dropins: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension().is_some_and(|ext| ext == "conf")
                        && path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| !n.starts_with('.'))
                })
                .collect()
        })
        .unwrap_or_default();
    dropins.sort();
    dropins
}

/// The effective, non-empty value of `key` across `main` plus `dropin_dir`.
pub fn effective_env_value_at(main: &Path, dropin_dir: &Path, key: &str) -> Option<String> {
    let mut value = env_file_raw(main, key);
    for file in env_dropins_in(dropin_dir) {
        if let Some(found) = env_file_raw(&file, key) {
            value = Some(found);
        }
    }
    value.filter(|v| !v.is_empty())
}

/// The effective value of `key` in the installed bridge environment.
pub fn bridge_env_value(key: &str) -> Option<String> {
    effective_env_value_at(Path::new(BRIDGE_ENV_PATH), Path::new(BRIDGE_ENV_DROPIN_DIR), key)
}

/// The bridge's truthy env forms (`1`, `true`, `yes`, `on`; case-insensitive).
pub fn env_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[cfg(test)]
mod tests {
    use super::{effective_env_value_at, env_file_raw, env_truthy};

    fn scratch(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("lqos-bridge-env-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn lines_parse_like_systemd() {
        let root = scratch("parse");
        let f = root.join("a.env");
        std::fs::write(
            &f,
            "# comment\n; comment\nA = 1\nB=\"0000:65:00.0\"\nC='x'\nD=first\nD=\n",
        )
        .unwrap();
        assert_eq!(env_file_raw(&f, "A").as_deref(), Some("1"));
        assert_eq!(env_file_raw(&f, "B").as_deref(), Some("0000:65:00.0"));
        assert_eq!(env_file_raw(&f, "C").as_deref(), Some("x"));
        assert_eq!(env_file_raw(&f, "D").as_deref(), Some(""));
        assert_eq!(env_file_raw(&f, "missing"), None);
    }

    #[test]
    fn dropins_override_in_order_skip_dotfiles_and_can_clear() {
        let root = scratch("dropins");
        let main = root.join("bridge.env");
        let dir = root.join("bridge.env.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&main, "WAN=0000:b3:00.1\nX=keep\n").unwrap();
        std::fs::write(dir.join("50-ports.conf"), "WAN=0000:65:00.0\n").unwrap();
        std::fs::write(dir.join(".zz-hidden.conf"), "WAN=0000:ff:00.0\n").unwrap();
        std::fs::write(dir.join("60-clear.conf"), "X=\n").unwrap();
        assert_eq!(
            effective_env_value_at(&main, &dir, "WAN").as_deref(),
            Some("0000:65:00.0")
        );
        assert_eq!(effective_env_value_at(&main, &dir, "X"), None);
    }

    #[test]
    fn truthy_forms() {
        for v in ["1", "true", "YES", " on "] {
            assert!(env_truthy(v), "{v}");
        }
        for v in ["0", "false", "", "2"] {
            assert!(!env_truthy(v), "{v}");
        }
    }
}
