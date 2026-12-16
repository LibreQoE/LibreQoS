//! Local authenticated WebUI support-bundle endpoints (v1a: Download + Copy summary).
//!
//! Wraps `/usr/libexec/libreqos/libreqos-support-bundle` in stage-only mode, applies
//! mandatory fail-closed Rust redaction across configs and logs, attaches the live
//! System Health snapshot + `manifest.json`, and packs a Zulip-friendly `.tar.gz`.

use crate::node_manager::auth::LoginResult;
use crate::node_manager::local_api::scheduler::{scheduler_details_data, scheduler_status_data};
use axum::extract::Path;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path as StdPath, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
use tracing::warn;
use uuid::Uuid;

const BUNDLE_SCRIPT_PATH: &str = "/usr/libexec/libreqos/libreqos-support-bundle";
const DEFAULT_LQOS_CONF_PATH: &str = "/etc/lqos.conf";
const PRIMARY_BUNDLE_DIR: &str = "/run/libreqos/support-bundles";
const FALLBACK_BUNDLE_DIR: &str = "/tmp/libreqos-support-bundles";
const MAX_STORED_BUNDLES: usize = 5;
const MAX_BUNDLE_AGE: Duration = Duration::from_secs(3600);
const MAX_INTEGRATION_LOG_BYTES: usize = 1024 * 1024;
const REDACTED: &str = "[REDACTED]";

const SECRET_KEY_MARKERS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "shared_key",
    "license_key",
    "auth",
    "cookie",
    "private_key",
    "webhook",
    "smtp_pass",
    "bearer",
    "credential",
    "dsn",
];

#[derive(Debug, Deserialize, Default)]
pub(crate) struct CreateSupportBundleRequest {
    #[serde(default)]
    pub include_hotcore: bool,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct SupportSummaryResponse {
    pub summary_text: String,
    pub severity: String,
    pub summary_reason: Option<String>,
    pub generated_at: String,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct BundleFileEntry {
    pub name: String,
    pub size_bytes: u64,
    pub redactions: usize,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct SupportBundleManifest {
    pub schema_version: u32,
    pub created_at: String,
    pub include_hotcore: bool,
    pub total_redactions: usize,
    pub files: Vec<BundleFileEntry>,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct CreateSupportBundleResponse {
    pub bundle_id: String,
    pub filename: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub created_at: String,
    pub include_hotcore: bool,
    pub total_redactions: usize,
    pub files: Vec<BundleFileEntry>,
}

fn ensure_admin(login: LoginResult) -> Result<(), (StatusCode, String)> {
    if login == LoginResult::Admin {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "Administrator access is required.".to_string(),
        ))
    }
}

fn is_valid_bundle_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn bundle_storage_dir() -> Result<PathBuf, String> {
    let primary = PathBuf::from(PRIMARY_BUNDLE_DIR);
    if fs::create_dir_all(&primary).is_ok() {
        return Ok(primary);
    }
    let fallback = PathBuf::from(FALLBACK_BUNDLE_DIR);
    fs::create_dir_all(&fallback)
        .map_err(|err| format!("Unable to prepare support bundle directory: {err}"))?;
    Ok(fallback)
}

fn prune_old_bundles(dir: &StdPath) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut tarballs: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".tar.gz") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if now.duration_since(modified).unwrap_or_default() > MAX_BUNDLE_AGE {
            let _ = fs::remove_file(&path);
        } else {
            tarballs.push((modified, path));
        }
    }
    tarballs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old_path) in tarballs.into_iter().skip(MAX_STORED_BUNDLES) {
        let _ = fs::remove_file(old_path);
    }
}

fn is_secret_key(key: &str) -> bool {
    let normalized = key
        .trim()
        .trim_start_matches("export ")
        .trim()
        .to_ascii_lowercase();
    SECRET_KEY_MARKERS
        .iter()
        .any(|marker| normalized.contains(marker))
}

/// Scrubs `scheme://user:pass@host` credentials anywhere in a line.
fn scrub_url_credentials(line: &str) -> (String, usize) {
    let mut out = String::with_capacity(line.len());
    let mut count = 0usize;
    let mut rest = line;

    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        out.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];

        // Authority ends at first '/', whitespace, quote, or end of string.
        let authority_end = rest
            .find(|c: char| c == '/' || c.is_whitespace() || c == '"' || c == '\'' || c == ')')
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(&authority[at_pos + 1..]);
            count += 1;
        } else {
            out.push_str(authority);
        }
        rest = &rest[authority_end..];
    }
    out.push_str(rest);
    (out, count)
}

const LOG_SECRET_MARKERS: &[&str] = &[
    "api_key",
    "apikey",
    "token",
    "password",
    "secret",
    "license_key",
    "shared_key",
];

/// Returns the byte offset of the escape-aware closing quote in `body`, where
/// `body` starts immediately after the opening quote. A quote is escaped only
/// when preceded by an odd-length run of backslashes.
fn find_closing_quote(body: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (offset, ch) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return Some(offset);
        }
    }
    None
}

/// Scrubs inline secret assignments such as `token=value`, `password = "value"`,
/// and JSON-style `"shared_key": "value"` from one log line.
fn scrub_secret_assignments(line: &mut String, count: &mut usize) {
    let mut search_from = 0usize;
    loop {
        let lower = line[search_from..].to_ascii_lowercase();
        let next_match = LOG_SECRET_MARKERS
            .iter()
            .filter_map(|marker| {
                lower
                    .find(marker)
                    .map(|offset| (search_from + offset, *marker))
            })
            .min_by_key(|(position, _)| *position);
        let Some((key_pos, key)) = next_match else {
            return;
        };
        let after_key = key_pos + key.len();

        let next_separator = line[after_key..]
            .char_indices()
            .find(|(_, ch)| !ch.is_whitespace() && *ch != '"' && *ch != '\'');
        let Some((separator_offset, separator)) = next_separator else {
            return;
        };
        if !matches!(separator, '=' | ':') {
            search_from = after_key;
            continue;
        }
        let after_separator = after_key + separator_offset + separator.len_utf8();
        let value_part = line[after_separator..].trim_start();
        if value_part.is_empty() {
            return;
        }
        let value_start = line.len() - value_part.len();

        let (redact_start, redact_end) = match value_part.as_bytes().first() {
            Some(&quote @ (b'"' | b'\'')) => {
                let inner_start = value_start + 1;
                match find_closing_quote(&value_part[1..], quote as char) {
                    Some(close_offset) => (inner_start, inner_start + close_offset),
                    None => (inner_start, line.len()),
                }
            }
            Some(_) => {
                let end = value_part
                    .find(|c: char| {
                        c.is_whitespace()
                            || c == '&'
                            || c == '"'
                            || c == '\''
                            || c == ','
                            || c == ';'
                            || c == ')'
                    })
                    .unwrap_or(value_part.len());
                (value_start, value_start + end)
            }
            None => return,
        };
        if redact_end <= redact_start || &line[redact_start..redact_end] == REDACTED {
            search_from = after_key;
            continue;
        }
        line.replace_range(redact_start..redact_end, REDACTED);
        *count += 1;
        search_from = redact_start + REDACTED.len();
    }
}

/// Scrubs bearer tokens, `x-auth-token` headers, key=value secret pairs, and JWTs in logs.
pub(crate) fn redact_log_text(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut total = 0usize;

    for (idx, raw_line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let (mut line, url_redactions) = scrub_url_credentials(raw_line);
        total += url_redactions;

        // Scrub "Authorization: Bearer <token>" or "Bearer <token>"
        let lower = line.to_ascii_lowercase();
        if let Some(pos) = lower.find("bearer ") {
            let token_start = pos + "bearer ".len();
            let token_end = line[token_start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == ';')
                .map(|rel| token_start + rel)
                .unwrap_or(line.len());
            if token_end > token_start && &line[token_start..token_end] != REDACTED {
                line.replace_range(token_start..token_end, REDACTED);
                total += 1;
            }
        }

        // Scrub "x-auth-token: <value>"
        let lower = line.to_ascii_lowercase();
        if let Some(pos) = lower.find("x-auth-token:") {
            let mut val_start = pos + "x-auth-token:".len();
            while line.as_bytes().get(val_start) == Some(&b' ') {
                val_start += 1;
            }
            let val_end = line[val_start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == ';')
                .map(|rel| val_start + rel)
                .unwrap_or(line.len());
            if val_end > val_start && &line[val_start..val_end] != REDACTED {
                line.replace_range(val_start..val_end, REDACTED);
                total += 1;
            }
        }

        // Scrub inline JWTs (eyJ... . eyJ... . sig)
        while let Some(jwt_start) = line.find("eyJ") {
            let tail = &line[jwt_start..];
            let jwt_end_rel = tail
                .find(|c: char| {
                    !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
                })
                .unwrap_or(tail.len());
            let candidate = &tail[..jwt_end_rel];
            if candidate.matches('.').count() == 2 && candidate.len() >= 24 {
                line.replace_range(jwt_start..jwt_start + jwt_end_rel, REDACTED);
                total += 1;
            } else {
                break;
            }
        }

        // Scrub query/log pairs like token=..., api_key="...", and "shared_key": "..."
        scrub_secret_assignments(&mut line, &mut total);

        out.push_str(&line);
    }

    (out, total)
}

/// Fail-closed line-based redactor for TOML (`lqos.conf`), `.env` (`bridge.env`), and INI configs.
/// Preserves structure and safe diagnostic fields even when TOML has syntax errors.
pub(crate) fn redact_config_text(input: &str) -> (String, usize) {
    let mut out = String::with_capacity(input.len());
    let mut total = 0usize;

    for (idx, raw_line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = raw_line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
            let (scrubbed, n) = scrub_url_credentials(raw_line);
            total += n;
            out.push_str(&scrubbed);
            continue;
        }

        if let Some(eq_pos) = raw_line.find('=') {
            let key_part = &raw_line[..eq_pos];
            if is_secret_key(key_part) {
                let rhs = raw_line[eq_pos + 1..].trim();
                let quoted = rhs.starts_with('"') || rhs.starts_with('\'');
                out.push_str(key_part);
                if key_part.ends_with(' ') {
                    out.push_str("= ");
                } else {
                    out.push('=');
                }
                if quoted {
                    out.push('"');
                    out.push_str(REDACTED);
                    out.push('"');
                } else {
                    out.push_str(REDACTED);
                }
                total += 1;
                continue;
            }
        }

        let (scrubbed, n) = scrub_url_credentials(raw_line);
        total += n;
        out.push_str(&scrubbed);
    }

    (out, total)
}

fn is_config_file(path: &StdPath) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    name.ends_with(".conf")
        || name.ends_with(".env")
        || name.ends_with(".toml")
        || name.ends_with(".redacted")
}

fn is_text_log_file(path: &StdPath) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    name.ends_with(".log") || name.ends_with(".txt") || name.ends_with(".jsonl")
}

fn collect_files_recursively(root: &StdPath, current: &StdPath, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(current) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursively(root, &path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn build_summary_text() -> SupportSummaryResponse {
    let status = scheduler_status_data();
    let details = scheduler_details_data();
    let generated_at = Utc::now().to_rfc3339();
    let severity = format!("{:?}", status.summary_severity).to_ascii_lowercase();
    let summary_reason = status
        .summary_reason
        .map(|r| format!("{r:?}").to_ascii_lowercase());

    let mut lines = Vec::new();
    lines.push("LibreQoS Support Summary".to_string());
    lines.push(format!("Generated: {generated_at}"));
    lines.push(format!("Version: {}", env!("CARGO_PKG_VERSION")));
    lines.push(format!("System Health: {severity}"));
    if let Some(ref reason) = summary_reason {
        lines.push(format!("Health Reason: {reason}"));
    }
    lines.push(format!("Scheduler Available: {}", status.available));
    lines.push(format!("Shaped Leaves: {}", status.leaf_count));
    if let Some(ref source) = status.topology_source {
        lines.push(format!("Topology Source: {source:?}"));
    }
    if let Some(ref tier) = status.boot_world_tier {
        lines.push(format!("Boot World Tier: {tier:?}"));
    }
    if let Some(ref name) = status.integration_name {
        lines.push(format!("Integration: {name}"));
    }
    if let Some(ok) = status.last_import_ok {
        lines.push(format!(
            "Last Import OK: {ok} (consecutive failures: {})",
            status.consecutive_failures
        ));
    }
    lines.push(format!(
        "Integration Error Class: {:?}",
        status.integration_error_class
    ));
    if let Some(ref detail) = status.integration_error_detail {
        let (clean, _) = redact_log_text(detail);
        lines.push(format!("Integration Error Detail: {clean}"));
    }
    if let Some(ref err) = details.error {
        let (clean, _) = redact_log_text(err);
        lines.push(format!("Scheduler Error: {clean}"));
    }
    if let Some(ref terminal) = status.convergence_terminal {
        lines.push(format!("Convergence Terminal: {terminal}"));
    }

    SupportSummaryResponse {
        summary_text: lines.join("\n"),
        severity,
        summary_reason,
        generated_at,
    }
}

fn copy_recent_integration_logs_fallback(stage_dir: &StdPath) {
    let Ok(entries) = fs::read_dir("/tmp") else {
        return;
    };
    let mut logs: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if name.starts_with("lqos_scheduler_") && name.ends_with(".log") && path.is_file() {
                let modified = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                Some((modified, path))
            } else {
                None
            }
        })
        .collect();
    logs.sort_by(|a, b| b.0.cmp(&a.0));
    let dest_dir = stage_dir.join("integration-logs");
    for (_, path) in logs.into_iter().take(5) {
        let Some(name) = path.file_name() else {
            continue;
        };
        if let Ok(bytes) = fs::read(&path) {
            let _ = fs::create_dir_all(&dest_dir);
            let slice = if bytes.len() > MAX_INTEGRATION_LOG_BYTES {
                &bytes[bytes.len() - MAX_INTEGRATION_LOG_BYTES..]
            } else {
                &bytes[..]
            };
            let _ = fs::write(dest_dir.join(name), slice);
        }
    }
}

fn build_bundle_blocking(include_hotcore: bool) -> Result<CreateSupportBundleResponse, String> {
    let storage_dir = bundle_storage_dir()?;
    prune_old_bundles(&storage_dir);

    let bundle_id = Uuid::new_v4().simple().to_string();
    let stamp = Utc::now().format("%Y%m%d-%H%M%SZ").to_string();
    let created_at = Utc::now().to_rfc3339();
    let bundle_root_name = format!("libreqos-support-{stamp}");
    let stage_parent = storage_dir.join(format!("stage-{bundle_id}"));
    let stage_dir = stage_parent.join(&bundle_root_name);
    fs::create_dir_all(&stage_dir)
        .map_err(|err| format!("Failed to create staging directory: {err}"))?;

    let result = (|| -> Result<CreateSupportBundleResponse, String> {
        // 1. Run libreqos-support-bundle in stage-only mode if installed.
        if StdPath::new(BUNDLE_SCRIPT_PATH).exists() {
            let hotcore_secs = if include_hotcore { "60" } else { "0" };
            let output = Command::new(BUNDLE_SCRIPT_PATH)
                .env("LIBREQOS_BUNDLE_STAGE_DIR", &stage_dir)
                .env("LIBREQOS_BUNDLE_HOTCORE_SECONDS", hotcore_secs)
                .env("LIBREQOS_BUNDLE_BRIDGE_LOG_MAX_BYTES", "5242880")
                .output();
            match output {
                Ok(out) if !out.status.success() => {
                    warn!(
                        "libreqos-support-bundle exited with status {}: {}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
                Err(err) => {
                    warn!("Unable to execute {BUNDLE_SCRIPT_PATH}: {err}");
                }
                Ok(_) => {}
            }
        } else {
            copy_recent_integration_logs_fallback(&stage_dir);
        }

        // 2. Always include redacted lqos.conf (never raw).
        let conf_path = std::env::var("LQOS_CONFIG")
            .unwrap_or_else(|_| DEFAULT_LQOS_CONF_PATH.to_string());
        if let Ok(raw_conf) = fs::read_to_string(&conf_path) {
            let (redacted_conf, _) = redact_config_text(&raw_conf);
            let _ = fs::write(stage_dir.join("lqos.conf.redacted"), redacted_conf);
        }

        // 2b. Include topology & compiled shaping state files critical for troubleshooting.
        let loaded_cfg = lqos_config::load_config().ok();
        let lqos_dir = loaded_cfg
            .as_ref()
            .map(|cfg| PathBuf::from(&cfg.lqos_directory))
            .unwrap_or_else(|| PathBuf::from("/opt/libreqos/src"));
        for filename in ["ShapedDevices.csv", "network.json", "network.effective.json"] {
            let src = lqos_dir.join(filename);
            if src.is_file() {
                let _ = fs::copy(&src, stage_dir.join(filename));
            }
        }
        let libreqos_net_path = loaded_cfg
            .as_deref()
            .map(lqos_topology_compile::libreqos_network_input_path)
            .filter(|p| p.is_file())
            .or_else(|| {
                let fallback = PathBuf::from("/etc/libreqos/libreqos_network.json");
                fallback.is_file().then_some(fallback)
            });
        if let Some(src) = libreqos_net_path {
            let _ = fs::copy(&src, stage_dir.join("libreqos_network.json"));
        }
        let shaping_state_dir = StdPath::new("/opt/libreqos/state/shaping");
        if shaping_state_dir.is_dir() {
            let dest_state = stage_dir.join("shaping-state");
            for filename in [
                "dataplane_transaction.json",
                "topology_compiled_shaping.json",
                "shaping_inputs.json",
                "ap_observations.json",
                "ap_supplement_report.json",
                "network.effective.json",
            ] {
                let src = shaping_state_dir.join(filename);
                if src.is_file() {
                    let _ = fs::create_dir_all(&dest_state);
                    let _ = fs::copy(&src, dest_state.join(filename));
                }
            }
        }

        // 3. Write live System Health snapshot + plain-text summary.
        let summary = build_summary_text();
        let _ = fs::write(stage_dir.join("summary.txt"), &summary.summary_text);
        let health_json = serde_json::json!({
            "generated_at": created_at,
            "scheduler_status": scheduler_status_data(),
            "scheduler_details": scheduler_details_data(),
        });
        if let Ok(pretty) = serde_json::to_string_pretty(&health_json) {
            let (clean, _) = redact_log_text(&pretty);
            let _ = fs::write(stage_dir.join("system-health.json"), clean);
        }

        // 4. Mandatory fail-closed redaction pass across every staged config/log file.
        let mut staged_files = Vec::new();
        collect_files_recursively(&stage_dir, &stage_dir, &mut staged_files);
        staged_files.sort();

        let mut manifest_files = Vec::new();
        let mut total_redactions = 0usize;
        for file_path in staged_files {
            let rel_name = file_path
                .strip_prefix(&stage_dir)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            let mut file_redactions = 0usize;
            if is_config_file(&file_path) {
                if let Ok(raw) = fs::read_to_string(&file_path) {
                    let (redacted, n) = redact_config_text(&raw);
                    file_redactions = n;
                    let _ = fs::write(&file_path, redacted);
                }
            } else if is_text_log_file(&file_path)
                && let Ok(raw) = fs::read_to_string(&file_path)
            {
                let (redacted, n) = redact_log_text(&raw);
                file_redactions = n;
                let _ = fs::write(&file_path, redacted);
            }

            total_redactions += file_redactions;
            let size_bytes = fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
            manifest_files.push(BundleFileEntry {
                name: rel_name,
                size_bytes,
                redactions: file_redactions,
            });
        }

        // 5. Write manifest.json.
        let manifest = SupportBundleManifest {
            schema_version: 1,
            created_at: created_at.clone(),
            include_hotcore,
            total_redactions,
            files: manifest_files.clone(),
        };
        if let Ok(manifest_json) = serde_json::to_string_pretty(&manifest) {
            let _ = fs::write(stage_dir.join("manifest.json"), manifest_json);
        }

        // 6. Pack into <storage_dir>/<bundle_id>.tar.gz.
        let tar_path = storage_dir.join(format!("{bundle_id}.tar.gz"));
        let tar_out = Command::new("tar")
            .arg("-czf")
            .arg(&tar_path)
            .arg("-C")
            .arg(&stage_parent)
            .arg(&bundle_root_name)
            .output()
            .map_err(|err| format!("Failed to run tar: {err}"))?;
        if !tar_out.status.success() {
            return Err(format!(
                "tar failed: {}",
                String::from_utf8_lossy(&tar_out.stderr)
            ));
        }

        let bytes = fs::read(&tar_path)
            .map_err(|err| format!("Failed to read generated bundle: {err}"))?;
        let size_bytes = bytes.len() as u64;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let sha256 = format!("{:x}", hasher.finalize());
        let filename = format!("libreqos-support-{stamp}.tar.gz");

        Ok(CreateSupportBundleResponse {
            bundle_id: bundle_id.clone(),
            filename,
            download_url: format!("/local-api/support/bundle/{bundle_id}/download"),
            size_bytes,
            sha256,
            created_at,
            include_hotcore,
            total_redactions,
            files: manifest_files,
        })
    })();

    let _ = fs::remove_dir_all(&stage_parent);
    result
}

/// Returns an instant plain-text incident summary for Copy summary.
pub(crate) async fn get_summary(
    Extension(login): Extension<LoginResult>,
) -> Result<Json<SupportSummaryResponse>, (StatusCode, String)> {
    ensure_admin(login)?;
    Ok(Json(build_summary_text()))
}

/// Gathers, redacts, and packs a downloadable support bundle.
pub(crate) async fn create_bundle(
    Extension(login): Extension<LoginResult>,
    Json(request): Json<CreateSupportBundleRequest>,
) -> Result<Json<CreateSupportBundleResponse>, (StatusCode, String)> {
    ensure_admin(login)?;
    let include_hotcore = request.include_hotcore;
    let response = tokio::task::spawn_blocking(move || build_bundle_blocking(include_hotcore))
        .await
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err))?;
    Ok(Json(response))
}

/// Streams a previously generated support bundle tarball.
pub(crate) async fn download_bundle(
    Extension(login): Extension<LoginResult>,
    Path(bundle_id): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    ensure_admin(login)?;
    if !is_valid_bundle_id(&bundle_id) {
        return Err((StatusCode::BAD_REQUEST, "Invalid bundle id.".to_string()));
    }
    let storage_dir = bundle_storage_dir()
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err))?;
    let tar_path = storage_dir.join(format!("{bundle_id}.tar.gz"));
    if !tar_path.is_file() {
        return Err((
            StatusCode::NOT_FOUND,
            "Support bundle not found or expired.".to_string(),
        ));
    }
    let bytes = tokio::fs::read(&tar_path)
        .await
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/gzip"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    let disposition = format!(
        "attachment; filename=\"libreqos-support-{}.tar.gz\"",
        &bundle_id[..bundle_id.len().min(12)]
    );
    if let Ok(val) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }

    Ok((headers, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_toml_and_env_secrets_while_preserving_diagnostics() {
        let sample = r#"
# Operator config
[ip_ranges]
ignore_subnets = ["192.168.12.1/24"]

[uisp_integration]
enable_uisp = true
token = "super-secret-uisp-token-123"
url = "https://admin:hunter2@uisp.example.net/nms"

[long_term_stats]
license_key = "LQOS-SECRET-999"
password = 'my-password'
"#;
        let (redacted, count) = redact_config_text(sample);
        assert!(count >= 4, "expected at least 4 redactions, got {count}");
        assert!(redacted.contains("ignore_subnets = [\"192.168.12.1/24\"]"));
        assert!(redacted.contains("enable_uisp = true"));
        assert!(redacted.contains("token = \"[REDACTED]\""));
        assert!(redacted.contains("license_key = \"[REDACTED]\""));
        assert!(redacted.contains("password = \"[REDACTED]\""));
        assert!(redacted.contains("https://[REDACTED]@uisp.example.net/nms"));
        assert!(!redacted.contains("super-secret-uisp-token-123"));
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("LQOS-SECRET-999"));
        assert!(!redacted.contains("my-password"));
    }

    #[test]
    fn redacts_malformed_toml_and_bridge_env_fail_closed() {
        let broken = "[[[broken toml\nexport API_TOKEN=abc12345\nLIBREQOS_ANALYTICS_SOCKET=/run/lqos.sock\n";
        let (redacted, count) = redact_config_text(broken);
        assert_eq!(count, 1);
        assert!(redacted.contains("export API_TOKEN=[REDACTED]"));
        assert!(redacted.contains("LIBREQOS_ANALYTICS_SOCKET=/run/lqos.sock"));
        assert!(!redacted.contains("abc12345"));
    }

    #[test]
    fn redacts_peer_coordination_shared_key_in_configs_and_logs() {
        let config = "[peer_coordination]\nenabled = true\n\
                      shared_key = \"super-secret-shared-key\"\n\
                      peers = [\"192.0.2.10\"]\n";
        let (redacted, count) = redact_config_text(config);
        assert_eq!(count, 1, "{redacted}");
        assert!(redacted.contains("shared_key = \"[REDACTED]\""));
        assert!(redacted.contains("peers = [\"192.0.2.10\"]"));
        assert!(!redacted.contains("super-secret-shared-key"));

        let log = "DEBUG peer_coordination shared_key=plain_secret_1\n\
                   DEBUG peer_coordination shared_key = \"quoted secret 2\"\n\
                   DEBUG {\"shared_key\": \"json secret 3\"}\n";
        let (redacted, count) = redact_log_text(log);
        assert_eq!(count, 3, "{redacted}");
        assert!(!redacted.contains("plain_secret_1"));
        assert!(!redacted.contains("quoted secret 2"));
        assert!(!redacted.contains("json secret 3"));
        assert!(redacted.contains("shared_key=[REDACTED]"));
    }

    #[test]
    fn redacts_quoted_shared_key_with_escaped_quotes_and_backslash_runs() {
        let log = r#"DEBUG shared_key="prefix\"leaked_tail_secret" after=escaped_ok
DEBUG shared_key="even_tail\\" after=even_ok
DEBUG shared_key="odd_tail\\\"escaped_tail" after=odd_ok
"#;
        let (redacted, count) = redact_log_text(log);
        assert_eq!(count, 3, "{redacted}");
        for secret in [
            "leaked_tail_secret",
            "even_tail",
            "odd_tail",
            "escaped_tail",
        ] {
            assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
        }
        assert!(redacted.contains(r#"shared_key="[REDACTED]" after=escaped_ok"#));
        assert!(redacted.contains(r#"shared_key="[REDACTED]" after=even_ok"#));
        assert!(redacted.contains(r#"shared_key="[REDACTED]" after=odd_ok"#));
    }

    #[test]
    fn redacts_unterminated_quoted_secret_values_through_end_of_line() {
        let log = r#"DEBUG shared_key="start\"leaked_tail_without_close
DEBUG token="plain_unterminated_tail"#;
        let (redacted, count) = redact_log_text(log);
        assert_eq!(count, 2, "{redacted}");
        assert_eq!(
            redacted,
            format!("DEBUG shared_key=\"{REDACTED}\nDEBUG token=\"{REDACTED}")
        );
        assert!(!redacted.contains("leaked_tail_without_close"));
        assert!(!redacted.contains("plain_unterminated_tail"));
    }

    #[test]
    fn redacts_repeated_mixed_secret_assignments() {
        let log = concat!(
            "DEBUG token=first_token token = second_token password : \"p w\" ",
            "api_key='k' shared_key=raw_key shared_key = \"quoted\" ",
            "secret=sec_value license_key=lic_value apikey=key_value\n",
        );
        let (redacted, count) = redact_log_text(log);
        assert_eq!(count, 9, "{redacted}");
        for secret in [
            "first_token",
            "second_token",
            "p w",
            "raw_key",
            "quoted",
            "sec_value",
            "lic_value",
            "key_value",
        ] {
            assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
        }
        assert!(redacted.contains("token=[REDACTED] token = [REDACTED]"));
        assert!(redacted.contains("password : \"[REDACTED]\""));
        assert!(redacted.contains("api_key='[REDACTED]'"));
        assert!(redacted.contains("shared_key=[REDACTED]"));
        assert!(redacted.contains("shared_key = \"[REDACTED]\""));
        assert!(redacted.contains("secret=[REDACTED]"));
        assert!(redacted.contains("license_key=[REDACTED]"));
        assert!(redacted.contains("apikey=[REDACTED]"));
    }

    #[test]
    fn redacts_json_secret_assignments_with_quoted_keys() {
        let log = r#"DEBUG {"shared_key": "json_shared_1", "token":"json_token_2", "api_key": "json_api_3", "license_key":"json_license_4"}"#;
        let (redacted, count) = redact_log_text(log);
        assert_eq!(count, 4, "{redacted}");
        assert_eq!(
            redacted,
            r#"DEBUG {"shared_key": "[REDACTED]", "token":"[REDACTED]", "api_key": "[REDACTED]", "license_key":"[REDACTED]"}"#
        );
    }

    #[test]
    fn redacts_logs_bearer_jwt_and_preserves_panic_line() {
        let log = "INFO UISP Integration 2.0-rust\n\
                   DEBUG Authorization: Bearer secret_bearer_xyz\n\
                   DEBUG x-auth-token: tok_987654\n\
                   DEBUG jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature123456\n\
                   DEBUG GET https://user:pw@host.local/api?api_key=mykey123&ok=1\n\
                   thread 'main' panicked at ip_ranges.rs:48:80: HostBitsSet\n";
        let (redacted, count) = redact_log_text(log);
        assert!(count >= 5, "expected >= 5 log redactions, got {count}");
        assert!(redacted.contains("panicked at ip_ranges.rs:48:80: HostBitsSet"));
        assert!(!redacted.contains("secret_bearer_xyz"));
        assert!(!redacted.contains("tok_987654"));
        assert!(!redacted.contains("signature123456"));
        assert!(!redacted.contains("user:pw"));
        assert!(!redacted.contains("mykey123"));
    }

    #[test]
    fn validates_bundle_ids_against_path_traversal() {
        assert!(is_valid_bundle_id("0123456789abcdef0123456789abcdef"));
        assert!(!is_valid_bundle_id(""));
        assert!(!is_valid_bundle_id("../etc/passwd"));
        assert!(!is_valid_bundle_id("foo/bar"));
        assert!(!is_valid_bundle_id("bundle.tar.gz"));
    }

    #[tokio::test]
    async fn non_admin_is_rejected_with_forbidden() {
        let resp = get_summary(Extension(LoginResult::ReadOnly))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let dl = download_bundle(
            Extension(LoginResult::ReadOnly),
            Path("abc123".to_string()),
        )
        .await
        .into_response();
        assert_eq!(dl.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn invalid_or_missing_bundle_id_returns_400_or_404() {
        let bad = download_bundle(
            Extension(LoginResult::Admin),
            Path("../bad".to_string()),
        )
        .await
        .into_response();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        let missing = download_bundle(
            Extension(LoginResult::Admin),
            Path("00000000000000000000000000000000".to_string()),
        )
        .await
        .into_response();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}
