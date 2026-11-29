//! Moves version checking out of the web system and into its
//! own module/thread/actor. This removes any delay when the
//! web system is running without Internet access.
//!
//! lqos-74t.207.1 (C1): "Update Available" is decided by the LibreQoS apt
//! repository the box is subscribed to (its suite picks the beta/stable track),
//! compared with the installed `libreqos*` packages. Insight still receives the
//! version report (so it learns which version each shaper runs), but its
//! `update_available` answer no longer drives the button.

use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

const VERSION_STRING: &str = include_str!("../../../VERSION_STRING");
const FORCE_UPDATE_ENV: &str = "LQOS_FORCE_UPDATE_AVAILABLE";

#[derive(Serialize, Debug)]
struct VersionCheckRequest {
    current_git_hash: String,
    version_string: String,
    node_id: String,
}

/// The LibreQoS repository host; only sources naming it are considered.
const APT_REPO_HOST: &str = "packages.libreqos.com";
/// Where apt keeps its source entries.
const APT_SOURCES_DIR: &str = "/etc/apt/sources.list.d";
/// The packages a LibreQoS install is made of; any one behind ⇒ update available.
const LIBREQOS_PACKAGES: [&str; 3] = ["libreqos", "libreqos-dataplane", "libreqos-preflight"];
/// Normal cadence between checks.
const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
/// Retry cadence after an apt-repo failure (boot before network, proxy, ...).
const RETRY_INTERVAL: Duration = Duration::from_secs(15 * 60);

static NEW_VERSION_AVAILABLE: AtomicBool = AtomicBool::new(false);

fn parse_force_update_override(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    ) {
        return Some(true);
    }

    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    ) {
        return Some(false);
    }

    None
}

fn force_update_available() -> Option<bool> {
    let raw = std::env::var(FORCE_UPDATE_ENV).ok()?;
    let parsed = parse_force_update_override(&raw);
    if parsed.is_none() {
        tracing::warn!(
            "{} has invalid value {:?}; expected one of: 1/0 true/false yes/no on/off",
            FORCE_UPDATE_ENV,
            raw
        );
    }
    parsed
}

/// Initializes the version checking system.
pub fn start_version_check() -> Result<()> {
    thread::Builder::new()
        .name("version_check".to_string())
        .spawn(|| {
            let mut warned_apt = false;
            loop {
                report_version_to_insight();
                let next = match apt_update_available() {
                    Ok(available) => {
                        warned_apt = false;
                        NEW_VERSION_AVAILABLE
                            .store(available, std::sync::atomic::Ordering::Relaxed);
                        CHECK_INTERVAL
                    }
                    Err(e) => {
                        // Never a false positive: an unreachable repo means "no update".
                        NEW_VERSION_AVAILABLE.store(false, std::sync::atomic::Ordering::Relaxed);
                        if !warned_apt {
                            tracing::warn!("apt update check unavailable: {e}");
                            warned_apt = true;
                        } else {
                            tracing::debug!("apt update check unavailable: {e}");
                        }
                        RETRY_INTERVAL
                    }
                };
                thread::sleep(next);
            }
        })
        .expect("Failed to start version check thread");

    Ok(())
}

/// Sends this shaper's version to Insight so it knows what each node runs.
/// The reply's `update_available` is ignored (C1).
fn report_version_to_insight() {
    let Ok(cfg) = lqos_config::load_config() else {
        return;
    };
    let request = VersionCheckRequest {
        current_git_hash: env!("GIT_HASH").to_string(),
        version_string: VERSION_STRING.trim().to_string(),
        node_id: cfg.node_id.to_string(),
    };
    let sent = serde_json::to_value(&request)
        .map_err(anyhow::Error::from)
        .and_then(|body| {
            ureq::post("https://insight.libreqos.com/shaper_api/version_check")
                .send_json(body)
                .map_err(anyhow::Error::from)
        })
        .map(|_reply| ());
    if let Err(e) = sent {
        tracing::debug!("Insight version report failed: {e}");
    }
}

/// Returns whether the web UI should show "Update Available".
pub fn new_version_available() -> bool {
    if update_check_disabled() {
        return false;
    }
    if let Some(forced) = force_update_available() {
        return forced;
    }
    NEW_VERSION_AVAILABLE.load(std::sync::atomic::Ordering::Relaxed)
}

const DISABLE_UPDATE_CHECK_ENV: &str = "LIBREQOS_DISABLE_UPDATE_CHECK";

fn update_check_disabled() -> bool {
    std::env::var(DISABLE_UPDATE_CHECK_ENV)
        .map(|raw| !raw.trim().is_empty())
        .unwrap_or(false)
}

/// One LibreQoS apt source: the repository base URL and its suite.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AptSource {
    base_url: String,
    suite: String,
}

/// The full apt check: installed `libreqos*` packages vs the newest in the
/// subscribed suite. `Ok(false)` when nothing is installed from apt (a source
/// build), so dev boxes never see the button.
fn apt_update_available() -> Result<bool> {
    let installed = installed_versions()?;
    if installed.is_empty() {
        return Ok(false);
    }
    let sources = libreqos_sources(Path::new(APT_SOURCES_DIR));
    let Some(source) = sources.first() else {
        anyhow::bail!("no enabled {APT_REPO_HOST} apt source in {APT_SOURCES_DIR}");
    };
    let arch = dpkg_architecture();
    let url = format!(
        "{}/dists/{}/main/binary-{}/Packages",
        source.base_url.trim_end_matches('/'),
        source.suite,
        arch
    );
    let index = ureq::get(&url)
        .timeout(Duration::from_secs(30))
        .call()?
        .into_string()?;
    let candidates = newest_versions(&index, dpkg_version_gt);
    Ok(any_behind(&installed, &candidates, dpkg_version_gt))
}

/// Reads every `.list` / `.sources` file in `dir` and returns the enabled
/// sources that point at the LibreQoS repository, in file-name order.
fn libreqos_sources(dir: &Path) -> Vec<AptSource> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    let mut out = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match path.extension().and_then(|e| e.to_str()) {
            Some("list") => out.extend(parse_one_line_sources(&text)),
            Some("sources") => out.extend(parse_deb822_sources(&text)),
            _ => {}
        }
    }
    out
}

/// One-line format: `deb [options] URL suite component...`.
fn parse_one_line_sources(text: &str) -> Vec<AptSource> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some(rest) = line.strip_prefix("deb ") else {
            continue;
        };
        let mut rest = rest.trim_start();
        if rest.starts_with('[') {
            let Some(close) = rest.find(']') else {
                continue;
            };
            rest = rest[close + 1..].trim_start();
        }
        let mut fields = rest.split_whitespace();
        let (Some(url), Some(suite)) = (fields.next(), fields.next()) else {
            continue;
        };
        if url.contains(APT_REPO_HOST) {
            out.push(AptSource {
                base_url: url.to_string(),
                suite: suite.to_string(),
            });
        }
    }
    out
}

/// deb822 format: stanzas with `Types:`, `URIs:`, `Suites:`, optional `Enabled:`.
fn parse_deb822_sources(text: &str) -> Vec<AptSource> {
    let mut out = Vec::new();
    for stanza in text.split("\n\n") {
        let mut fields: BTreeMap<String, String> = BTreeMap::new();
        for line in stanza.lines() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            if let Some((key, value)) = line.split_once(':') {
                fields.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let enabled = fields
            .get("enabled")
            .map(|v| !v.eq_ignore_ascii_case("no"))
            .unwrap_or(true);
        let is_deb = fields
            .get("types")
            .map(|v| v.split_whitespace().any(|t| t == "deb"))
            .unwrap_or(false);
        if !enabled || !is_deb {
            continue;
        }
        let (Some(uris), Some(suites)) = (fields.get("uris"), fields.get("suites")) else {
            continue;
        };
        for url in uris.split_whitespace().filter(|u| u.contains(APT_REPO_HOST)) {
            for suite in suites.split_whitespace() {
                out.push(AptSource {
                    base_url: url.to_string(),
                    suite: suite.to_string(),
                });
            }
        }
    }
    out
}

/// The newest `Version` of each LibreQoS package in an apt `Packages` index.
fn newest_versions(
    index: &str,
    gt: impl Fn(&str, &str) -> bool,
) -> BTreeMap<String, String> {
    let mut newest: BTreeMap<String, String> = BTreeMap::new();
    for stanza in index.split("\n\n") {
        let mut package = None;
        let mut version = None;
        for line in stanza.lines() {
            if let Some(v) = line.strip_prefix("Package:") {
                package = Some(v.trim());
            } else if let Some(v) = line.strip_prefix("Version:") {
                version = Some(v.trim());
            }
        }
        let (Some(package), Some(version)) = (package, version) else {
            continue;
        };
        if !LIBREQOS_PACKAGES.contains(&package) {
            continue;
        }
        match newest.get(package) {
            Some(current) if !gt(version, current) => {}
            _ => {
                newest.insert(package.to_string(), version.to_string());
            }
        }
    }
    newest
}

/// True when any installed package is older than the suite's newest.
fn any_behind(
    installed: &BTreeMap<String, String>,
    candidates: &BTreeMap<String, String>,
    gt: impl Fn(&str, &str) -> bool,
) -> bool {
    installed.iter().any(|(package, have)| {
        candidates
            .get(package)
            .is_some_and(|newest| gt(newest, have))
    })
}

/// Installed (`ii`) versions of the LibreQoS packages.
fn installed_versions() -> Result<BTreeMap<String, String>> {
    let output = Command::new("dpkg-query")
        .arg("-W")
        .arg("-f=${Package} ${Version} ${db:Status-Abbrev}\n")
        .args(LIBREQOS_PACKAGES)
        .output()?;
    // dpkg-query exits 1 when some named package is unknown; its stdout still
    // lists the known ones.
    Ok(parse_installed(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_installed(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (package, version, status) = (fields.next()?, fields.next()?, fields.next()?);
            (status == "ii").then(|| (package.to_string(), version.to_string()))
        })
        .collect()
}

fn dpkg_architecture() -> String {
    Command::new("dpkg")
        .arg("--print-architecture")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "amd64".to_string())
}

/// Debian version ordering, delegated to dpkg itself.
fn dpkg_version_gt(a: &str, b: &str) -> bool {
    Command::new("dpkg")
        .args(["--compare-versions", a, "gt", b])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{
        AptSource, any_behind, newest_versions, parse_deb822_sources, parse_force_update_override,
        parse_installed, parse_one_line_sources,
    };
    use std::collections::BTreeMap;

    /// Lexical order is enough for these fixtures (same-width stamps).
    fn lex_gt(a: &str, b: &str) -> bool {
        a > b
    }

    #[test]
    fn one_line_source_yields_the_suite() {
        let text = "# comment\n\
            deb [signed-by=/usr/share/keyrings/libreqos.gpg] https://packages.libreqos.com beta main\n\
            deb http://archive.ubuntu.com/ubuntu noble main\n";
        assert_eq!(
            parse_one_line_sources(text),
            vec![AptSource {
                base_url: "https://packages.libreqos.com".into(),
                suite: "beta".into()
            }]
        );
    }

    #[test]
    fn commented_one_line_source_is_ignored() {
        assert!(parse_one_line_sources("# deb https://packages.libreqos.com beta main\n").is_empty());
    }

    #[test]
    fn deb822_source_yields_the_suite_and_respects_enabled() {
        let text = "Types: deb\nURIs: https://packages.libreqos.com\nSuites: stable\nComponents: main\n\n\
            Types: deb\nURIs: https://packages.libreqos.com\nSuites: beta\nComponents: main\nEnabled: no\n";
        assert_eq!(
            parse_deb822_sources(text),
            vec![AptSource {
                base_url: "https://packages.libreqos.com".into(),
                suite: "stable".into()
            }]
        );
    }

    #[test]
    fn packages_index_keeps_the_newest_libreqos_versions() {
        let index = "Package: libreqos\nVersion: 3.0.7.202611251649\n\n\
            Package: libreqos\nVersion: 3.0.7.202611251702\nArchitecture: amd64\n\n\
            Package: libreqos-api\nVersion: 3.0.7.202610310038\n\n\
            Package: libreqos-dataplane\nVersion: 3.0.7.202611251702\n";
        let newest = newest_versions(index, lex_gt);
        assert_eq!(newest.get("libreqos").unwrap(), "3.0.7.202611251702");
        assert_eq!(newest.get("libreqos-dataplane").unwrap(), "3.0.7.202611251702");
        assert!(!newest.contains_key("libreqos-api"), "only the install's packages count");
    }

    #[test]
    fn a_half_upgraded_box_needs_an_update() {
        let installed: BTreeMap<String, String> = [
            ("libreqos".to_string(), "3.0.7.202611251702".to_string()),
            ("libreqos-dataplane".to_string(), "3.0.7.202611251649".to_string()),
        ]
        .into();
        let candidates: BTreeMap<String, String> = [
            ("libreqos".to_string(), "3.0.7.202611251702".to_string()),
            ("libreqos-dataplane".to_string(), "3.0.7.202611251702".to_string()),
        ]
        .into();
        assert!(any_behind(&installed, &candidates, lex_gt));
    }

    #[test]
    fn an_up_to_date_box_needs_no_update() {
        let same: BTreeMap<String, String> =
            [("libreqos".to_string(), "3.0.7.202611251702".to_string())].into();
        assert!(!any_behind(&same, &same, lex_gt));
        assert!(!any_behind(&same, &BTreeMap::new(), lex_gt), "empty index ⇒ no update");
    }

    #[test]
    fn only_fully_installed_packages_count() {
        let text = "libreqos 3.0.7.1 ii \nlibreqos-preflight 3.0.7.1 rc \n";
        let installed = parse_installed(text);
        assert_eq!(installed.len(), 1);
        assert_eq!(installed.get("libreqos").unwrap(), "3.0.7.1");
    }

    #[test]
    fn parses_truthy_force_update_values() {
        assert_eq!(parse_force_update_override("1"), Some(true));
        assert_eq!(parse_force_update_override("true"), Some(true));
        assert_eq!(parse_force_update_override("YES"), Some(true));
        assert_eq!(parse_force_update_override(" on "), Some(true));
    }

    #[test]
    fn parses_falsey_force_update_values() {
        assert_eq!(parse_force_update_override("0"), Some(false));
        assert_eq!(parse_force_update_override("false"), Some(false));
        assert_eq!(parse_force_update_override("NO"), Some(false));
        assert_eq!(parse_force_update_override(" off "), Some(false));
    }

    #[test]
    fn rejects_invalid_force_update_values() {
        assert_eq!(parse_force_update_override(""), None);
        assert_eq!(parse_force_update_override("maybe"), None);
    }
}
