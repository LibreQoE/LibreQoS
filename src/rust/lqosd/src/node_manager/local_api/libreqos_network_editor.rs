//! lqos-74t.207.5 (C4): the web editor's read/save API for `libreqos_network.json`.
//!
//! The file stays the single source of truth: a save is validated with the
//! SAME reader the watcher uses, written atomically next to the watched path
//! (never through a symlink), and then ingested once synchronously so the page
//! sees the real outcome. A save is refused unless the topology source is
//! `libreqos_network` (the other editors are locked then; exactly one editor is
//! live), and refused with 409 when the file changed on disk since the page
//! loaded it (an ISP script may write the file too).

use crate::node_manager::auth::LoginResult;
use axum::http::StatusCode;
use axum::{Extension, Json};
use lqos_config::{TopologySource, topology_source_is};
use lqos_topology_compile::{
    LIBREQOS_NETWORK_MAX_BYTES, LibreQosNetworkError, libreqos_network_input_path,
    parse_libreqos_network,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

/// What the editor page loads.
#[derive(Serialize)]
pub struct LibreqosNetworkEditorView {
    /// The file's text, or `None` when it does not exist yet.
    pub content: Option<String>,
    /// SHA-256 of the file bytes (the optimistic-concurrency token).
    pub revision: Option<String>,
    /// True when this login may save (admin + the source is `libreqos_network`).
    pub editable: bool,
    /// Why saving is unavailable, when it is.
    pub lock_reason: Option<String>,
    /// The watcher's current status (accepted / rejected + reason).
    pub status: crate::libreqos_network_ingest::LibreqosNetworkIngestStatus,
}

/// A save request: the full file text and the revision the page loaded.
#[derive(Deserialize)]
pub struct LibreqosNetworkSaveRequest {
    pub content: String,
    #[serde(default)]
    pub base_revision: Option<String>,
}

/// A save result.
#[derive(Serialize, Default)]
pub struct LibreqosNetworkSaveResponse {
    pub ok: bool,
    pub message: String,
    /// The JSON path of the offending row (e.g. `circuits[3].match`).
    pub error_path: Option<String>,
    /// The new revision after a successful write.
    pub revision: Option<String>,
    /// The ingest outcome (`accepted`, `rejected`, `unchanged`, ...).
    pub outcome: Option<String>,
}

/// Why a save was refused before (or while) writing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SaveError {
    /// The content failed the reader; `path` names the row.
    Invalid { path: Option<String>, reason: String },
    /// The file changed on disk since `base_revision`.
    Conflict,
    /// The watched path is a symlink or not a regular file.
    NotRegularFile,
    /// Filesystem failure.
    Io(String),
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Reads the current file and its revision (`None` when absent).
pub(crate) fn read_at(path: &Path) -> Result<Option<(String, String)>, SaveError> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SaveError::Io(error.to_string())),
        Ok(meta) if !meta.is_file() => return Err(SaveError::NotRegularFile),
        Ok(_) => {}
    }
    let bytes = std::fs::read(path).map_err(|e| SaveError::Io(e.to_string()))?;
    let revision = sha256_hex(&bytes);
    Ok(Some((String::from_utf8_lossy(&bytes).into_owned(), revision)))
}

/// Validates `content`, checks `base_revision` against the file, and writes it
/// atomically (temp file + rename in the same directory). Returns the new
/// revision. Pure apart from the filesystem at `path`.
pub(crate) fn save_at(
    path: &Path,
    content: &str,
    base_revision: Option<&str>,
) -> Result<String, SaveError> {
    if content.len() > LIBREQOS_NETWORK_MAX_BYTES {
        return Err(SaveError::Invalid {
            path: None,
            reason: format!("the file exceeds the {LIBREQOS_NETWORK_MAX_BYTES}-byte bound"),
        });
    }
    if let Err(error) = parse_libreqos_network(content) {
        return Err(match error {
            LibreQosNetworkError::Validation { path, reason } => SaveError::Invalid {
                path: Some(path),
                reason,
            },
            other => SaveError::Invalid {
                path: None,
                reason: other.to_string(),
            },
        });
    }
    let current = read_at(path)?.map(|(_, revision)| revision);
    if current.as_deref() != base_revision {
        return Err(SaveError::Conflict);
    }
    let temp = path.with_extension("json.editor-tmp");
    std::fs::write(&temp, content.as_bytes()).map_err(|e| SaveError::Io(e.to_string()))?;
    std::fs::rename(&temp, path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        SaveError::Io(e.to_string())
    })?;
    Ok(sha256_hex(content.as_bytes()))
}

fn lock_reason(login: LoginResult, config: &lqos_config::Config) -> Option<String> {
    if login != LoginResult::Admin {
        return Some("Only administrators can edit the topology.".to_string());
    }
    if !topology_source_is(config, TopologySource::LibreqosNetwork) {
        return Some(
            "Select \"LibreQoS network\" as the topology source to edit libreqos_network.json here."
                .to_string(),
        );
    }
    None
}

/// `GET /local-api/libreqos-network`
pub async fn get_editor(
    Extension(login): Extension<LoginResult>,
) -> Result<Json<LibreqosNetworkEditorView>, StatusCode> {
    if login == LoginResult::Denied {
        return Err(StatusCode::FORBIDDEN);
    }
    let config = lqos_config::load_config().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let path = libreqos_network_input_path(config.as_ref());
    let (content, revision) = match read_at(&path) {
        Ok(Some((content, revision))) => (Some(content), Some(revision)),
        Ok(None) => (None, None),
        Err(_) => (None, None),
    };
    let lock_reason = lock_reason(login, config.as_ref());
    Ok(Json(LibreqosNetworkEditorView {
        content,
        revision,
        editable: lock_reason.is_none(),
        lock_reason,
        status: crate::libreqos_network_ingest::get_status_for_config(config.as_ref()),
    }))
}

/// `POST /local-api/libreqos-network`
pub async fn save_editor(
    Extension(login): Extension<LoginResult>,
    Json(request): Json<LibreqosNetworkSaveRequest>,
) -> (StatusCode, Json<LibreqosNetworkSaveResponse>) {
    let reply = |code: StatusCode, message: String| {
        (
            code,
            Json(LibreqosNetworkSaveResponse {
                message,
                ..Default::default()
            }),
        )
    };
    let Ok(config) = lqos_config::load_config() else {
        return reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unable to load the LibreQoS config.".to_string(),
        );
    };
    if let Some(reason) = lock_reason(login, config.as_ref()) {
        let code = if login == LoginResult::Admin {
            StatusCode::CONFLICT
        } else {
            StatusCode::FORBIDDEN
        };
        return reply(code, reason);
    }
    let path = libreqos_network_input_path(config.as_ref());
    let saved = tokio::task::spawn_blocking(move || {
        save_at(&path, &request.content, request.base_revision.as_deref())
    })
    .await;
    let revision = match saved {
        Ok(Ok(revision)) => revision,
        Ok(Err(SaveError::Invalid { path, reason })) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(LibreqosNetworkSaveResponse {
                    message: reason,
                    error_path: path,
                    ..Default::default()
                }),
            );
        }
        Ok(Err(SaveError::Conflict)) => {
            return reply(
                StatusCode::CONFLICT,
                "libreqos_network.json changed on disk since this page loaded it. Reload to see the current file."
                    .to_string(),
            );
        }
        Ok(Err(SaveError::NotRegularFile)) => {
            return reply(
                StatusCode::CONFLICT,
                "libreqos_network.json is a symlink or not a regular file; refusing to write through it."
                    .to_string(),
            );
        }
        Ok(Err(SaveError::Io(error))) => {
            return reply(StatusCode::INTERNAL_SERVER_ERROR, error);
        }
        Err(_) => {
            return reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The save task failed.".to_string(),
            );
        }
    };
    // Ingest now (the watcher would too) so the page shows the real outcome.
    let outcome = tokio::task::spawn_blocking(move || {
        crate::libreqos_network_ingest::ingest_once(config.as_ref())
    })
    .await;
    let (ok, outcome, message) = match outcome {
        Ok(Ok(outcome)) => {
            let label = format!("{outcome:?}").to_ascii_lowercase();
            let ok = !matches!(
                outcome,
                crate::libreqos_network_ingest::LibreqosNetworkIngestOutcome::Rejected
            );
            let message = if ok {
                "Saved and applied.".to_string()
            } else {
                "Saved, but the shaper rejected it; the last good topology stays in force."
                    .to_string()
            };
            (ok, Some(label), message)
        }
        Ok(Err(error)) => (false, Some("error".to_string()), error.to_string()),
        Err(_) => (false, None, "Saved; the ingest task failed.".to_string()),
    };
    (
        StatusCode::OK,
        Json(LibreqosNetworkSaveResponse {
            ok,
            message,
            error_path: None,
            revision: Some(revision),
            outcome,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::{SaveError, read_at, save_at};

    const VALID: &str = r#"{
        "schema_version": 2,
        "match": { "mode": "vxlan+ip" },
        "topology": [ { "id": "mdu-a", "type": "site", "name": "MDU A" } ],
        "circuits": [
            { "id": "unit-1000", "parent": "mdu-a",
              "plan": { "commit_down_mbps": 10.0, "commit_up_mbps": 5.0, "ceil_down_mbps": 100.0, "ceil_up_mbps": 50.0 },
              "match": { "vni": 14400, "prefixes": ["10.1.1.0/24"] } }
        ]
    }"#;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lqn-editor-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("libreqos_network.json")
    }

    #[test]
    fn a_first_save_creates_the_file_and_a_stale_revision_conflicts() {
        let path = temp_path("create");
        let revision = save_at(&path, VALID, None).expect("first save");
        let (content, on_disk) = read_at(&path).unwrap().unwrap();
        assert_eq!(content, VALID);
        assert_eq!(on_disk, revision);
        // A second writer that still holds "no file" loses.
        assert_eq!(save_at(&path, VALID, None), Err(SaveError::Conflict));
        // The holder of the current revision wins.
        assert!(save_at(&path, VALID, Some(&revision)).is_ok());
    }

    #[test]
    fn an_invalid_file_is_refused_with_its_row_path_and_nothing_is_written() {
        let path = temp_path("invalid");
        let bad = VALID.replace("\"vni\": 14400", "\"vni\": 0");
        match save_at(&path, &bad, None) {
            Err(SaveError::Invalid { path: Some(row), .. }) => {
                assert_eq!(row, "circuits[0].match");
            }
            other => panic!("expected a row-named rejection, got {other:?}"),
        }
        assert!(read_at(&path).unwrap().is_none(), "nothing written");
        assert!(matches!(
            save_at(&path, "{ not json", None),
            Err(SaveError::Invalid { path: None, .. })
        ));
    }

    #[test]
    fn a_symlinked_path_is_never_written_through() {
        let path = temp_path("symlink");
        let target = path.with_file_name("elsewhere.json");
        std::fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(read_at(&path), Err(SaveError::NotRegularFile));
        assert_eq!(save_at(&path, VALID, None), Err(SaveError::NotRegularFile));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
    }
}
