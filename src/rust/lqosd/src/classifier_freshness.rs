//! Observe-mode classifier freshness (Optimus card Unit 2B).
//!
//! Observe is boot-resolved: the broker deliberately emits nothing and the
//! bridge rejects every transaction publish. The bridge therefore classifies
//! from its boot transaction until a supervised restart. That contract is
//! intentional, but the operator must be told when the current topology
//! artifact has moved ahead of the bridge's applied classifier.
//!
//! This cold-path actor gates on the bridge's OWN resolved queue mode (the
//! additive `HealthReport.queue_mode`; env first, rendered from `lqos.conf`),
//! compares
//! the classifier content (mapping ops + steering VLANs) from the current
//! `dataplane_transaction.json` with the bridge's applied-state report, and
//! raises one named urgent (`CLASSIFIER_STALE_RESTART_REQUIRED`) while they
//! differ. A rate-only re-rate with identical classifier content stays quiet.
//! Generation is the fallback only when the classifier payload cannot be
//! decoded. It does not publish, retry, restart, or touch the dataplane.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use lqos_bus::{UrgentSeverity, UrgentSource};
use lqos_dataplane_types::DataplaneTransaction;
use serde::Deserialize;
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::urgent;

const STALE_CODE: &str = "CLASSIFIER_STALE_RESTART_REQUIRED";
const STALE_KEY: &str = "classifier-freshness:classifier-content";
const MIN_CHECK_SECS: u64 = 5;

static STARTED: OnceLock<()> = OnceLock::new();

#[derive(Debug, Default)]
struct FreshnessState {
    stale_active: bool,
    /// Log the generation fallback once per undecodable stretch.
    decode_fallback_logged: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct DesiredTransaction {
    generation: String,
    mapping_ops: usize,
    /// Canonical classifier content; `None` = undecodable, fall back to
    /// generation.
    classifier_signature: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// No artifact mapping content; clear any active stale alert.
    Clear,
    /// The bridge is not in observe (or its resolved mode is unknown); clear.
    NotObserve,
    /// Missing generation/classifier payload; keep the previous state.
    Skip,
    /// Current classifier content differs from the applied classifier.
    Stale,
    /// Current classifier content matches (a rate-only change is fresh).
    Fresh,
}

#[derive(Deserialize)]
struct ArtifactClassifier {
    generation: String,
    #[serde(default)]
    mapping_ops: Vec<Value>,
    #[serde(default)]
    steering_vlans: Vec<u16>,
}

/// Canonical classifier identity: the mapping ops plus the advisory steering
/// VLANs. Op order and duplicates are not semantic (the bridge's LPM build
/// sorts/dedups), so both are normalized before comparing.
fn classifier_signature(mapping_ops: &[Value], steering_vlans: &[u16]) -> Option<String> {
    let mut ops: Vec<String> = mapping_ops
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<_, _>>()
        .ok()?;
    ops.sort_unstable();
    ops.dedup();
    let mut vlans = steering_vlans.to_vec();
    vlans.sort_unstable();
    vlans.dedup();
    serde_json::to_string(&(ops, vlans)).ok()
}

/// Reads only the classifier-bearing fields; a missing/partial artifact is
/// not a stale-classifier signal (the bridge has its own boot degrade).
fn read_desired(path: &Path) -> Option<DesiredTransaction> {
    let bytes = std::fs::read(path).ok()?;
    let artifact: ArtifactClassifier = serde_json::from_slice(&bytes).ok()?;
    Some(DesiredTransaction {
        generation: artifact.generation,
        mapping_ops: artifact.mapping_ops.len(),
        classifier_signature: classifier_signature(&artifact.mapping_ops, &artifact.steering_vlans),
    })
}

/// The applied classifier content from the bridge's state report. `None` when
/// the transaction bytes cannot decode; the caller then falls back to the
/// generation comparison.
fn applied_signature(report: &analytics_ipc::StateReport) -> Option<String> {
    let tx: DataplaneTransaction = ciborium::from_reader(&report.transaction[..]).ok()?;
    let ops = serde_json::to_value(&tx.mapping_ops).ok()?;
    classifier_signature(ops.as_array()?, &tx.steering_vlans)
}

fn is_stale(
    desired: &DesiredTransaction,
    applied_generation: &str,
    applied_signature: Option<&str>,
) -> bool {
    match (desired.classifier_signature.as_deref(), applied_signature) {
        (Some(current), Some(applied)) => current != applied,
        // Decode failure on either side: generation is the only identity.
        _ => desired.generation != applied_generation,
    }
}

fn decide(
    queue_mode: &str,
    desired: &DesiredTransaction,
    applied_generation: &str,
    applied_signature: Option<&str>,
) -> Decision {
    if desired.mapping_ops == 0 {
        return Decision::Clear;
    }
    if queue_mode != "observe" {
        return Decision::NotObserve;
    }
    if desired.generation.is_empty() || applied_generation.is_empty() {
        return Decision::Skip;
    }
    if is_stale(desired, applied_generation, applied_signature) {
        Decision::Stale
    } else {
        Decision::Fresh
    }
}

fn clear_alert() {
    urgent::clear_by_identity(STALE_CODE, STALE_KEY);
}

fn apply_decision(
    desired: &DesiredTransaction,
    applied_generation: &str,
    decision: Decision,
    state: &mut FreshnessState,
) {
    match decision {
        Decision::Clear | Decision::NotObserve => {
            if state.stale_active {
                state.stale_active = false;
                info!("classifier freshness cleared: no observe-mode classifier content");
            }
            clear_alert();
        }
        Decision::Skip => {}
        Decision::Stale => {
            if !state.stale_active {
                state.stale_active = true;
                warn!(
                    "CLASSIFIER_STALE_RESTART_REQUIRED: applied generation={} current artifact={} \
                     mapping_ops={} — observe mode is boot-frozen; restart libreqos-bridge to apply",
                    applied_generation, desired.generation, desired.mapping_ops
                );
            }
            // Refresh every check: the urgent TTL must not expire while the
            // condition persists (submit dedupes inside its window).
            urgent::submit(
                UrgentSource::System,
                UrgentSeverity::Warning,
                STALE_CODE.to_string(),
                format!(
                    "The shaper is running in Observe Mode, where subscriber IP mappings are \
                     loaded only at startup. Your topology has been updated ({} IP mappings), \
                     so restart the libreqos-bridge service to classify traffic using the new \
                     subscriber list.",
                    desired.mapping_ops
                ),
                Some(format!(
                    "applied_generation={} desired_generation={}",
                    applied_generation, desired.generation
                )),
                Some(STALE_KEY.to_string()),
            );
        }
        Decision::Fresh => {
            if state.stale_active {
                state.stale_active = false;
                info!(
                    "classifier freshness recovered: applied generation={} matches the current classifier",
                    applied_generation
                );
            }
            // No-op when no active issue; converts the active one otherwise.
            urgent::mark_recovered_by_identity(
                STALE_CODE,
                STALE_KEY,
                "The shaper is now classifying traffic using the latest subscriber topology."
                    .to_string(),
                None,
            );
        }
    }
}

/// The last successful Supervisor health report is the bridge's own resolved
/// posture source. `None` before the first probe or on an older bridge (empty
/// field) — do not guess and do not clear on a transient absence.
fn bridge_queue_mode() -> Option<String> {
    let status = crate::bridge_supervisor::bridge_health_status();
    let report = status.as_ref().as_ref()?.report.as_ref()?;
    let mode = report.queue_mode.trim();
    (!mode.is_empty()).then(|| mode.to_string())
}

fn check_once(socket: &Path, artifact: &Path, state: &mut FreshnessState) {
    let Some(desired) = read_desired(artifact) else {
        return;
    };
    if desired.mapping_ops == 0 {
        apply_decision(&desired, "", Decision::Clear, state);
        return;
    }
    let Some(queue_mode) = bridge_queue_mode() else {
        return;
    };
    let report = match analytics_ipc::connect_state(socket) {
        Ok(report) => report,
        Err(error) => {
            // The bridge may be down/starting; the Supervisor owns that
            // verdict. A transient read failure never clears a standing alert.
            debug!("classifier freshness: applied-state report unavailable: {error:?}");
            return;
        }
    };
    let applied_signature = applied_signature(&report);
    let signature_decoded = desired.classifier_signature.is_some() && applied_signature.is_some();
    if !signature_decoded {
        if !state.decode_fallback_logged {
            state.decode_fallback_logged = true;
            warn!(
                "classifier freshness: classifier payload could not decode (applied={} current={}); \
                 falling back to generation comparison",
                applied_signature.is_some(),
                desired.classifier_signature.is_some()
            );
        }
    } else {
        state.decode_fallback_logged = false;
    }
    let decision = decide(
        &queue_mode,
        &desired,
        &report.generation,
        applied_signature.as_deref(),
    );
    apply_decision(&desired, &report.generation, decision, state);
}

/// Starts the observe-mode classifier freshness check (idempotent). Inert
/// without a bridge analytics socket. The observe gate is read per tick from
/// the bridge's resolved health report, not from lqosd's config.
pub fn start(config: &lqos_config::Config) {
    let Some(socket) = crate::bridge_analytics::analytics_socket_path_if_active(config) else {
        debug!("classifier freshness inactive: no analytics socket");
        return;
    };
    if STARTED.set(()).is_err() {
        return;
    }
    let artifact = lqos_config::topology_dataplane_transaction_path(config);
    let interval = Duration::from_secs(
        config
            .dataplane_bridge
            .as_ref()
            .map_or(MIN_CHECK_SECS, |settings| {
                settings.health_probe_interval_secs.max(MIN_CHECK_SECS)
            }),
    );
    info!(
        "classifier freshness check active: artifact={} every {:?}",
        artifact.display(),
        interval
    );
    std::thread::Builder::new()
        .name("classifier-freshness".into())
        .spawn(move || actor(socket, artifact, interval))
        .map(|_| ())
        .unwrap_or_else(|error| warn!("Failed to spawn classifier freshness actor: {error:?}"));
}

fn actor(socket: PathBuf, artifact: PathBuf, interval: Duration) {
    let mut state = FreshnessState::default();
    loop {
        check_once(&socket, &artifact, &mut state);
        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn desired(
        generation: &str,
        mapping_ops: usize,
        signature: Option<&str>,
    ) -> DesiredTransaction {
        DesiredTransaction {
            generation: generation.to_string(),
            mapping_ops,
            classifier_signature: signature.map(str::to_string),
        }
    }

    fn mapping(value: u32) -> Value {
        json!({"op": "map", "ip": format!("10.0.0.{value}")})
    }

    #[test]
    fn matching_classifier_is_fresh() {
        assert_eq!(
            decide(
                "observe",
                &desired("gen-a", 10, Some("same")),
                "gen-a",
                Some("same")
            ),
            Decision::Fresh
        );
    }

    #[test]
    fn rate_only_generation_change_is_fresh() {
        // Different generation, identical classifier content.
        assert_eq!(
            decide(
                "observe",
                &desired("gen-b", 10, Some("same")),
                "gen-a",
                Some("same")
            ),
            Decision::Fresh
        );
    }

    #[test]
    fn mapping_change_is_stale() {
        assert_eq!(
            decide(
                "observe",
                &desired("gen-b", 10, Some("new")),
                "gen-a",
                Some("old")
            ),
            Decision::Stale
        );
    }

    #[test]
    fn undecodable_classifier_falls_back_to_generation() {
        assert_eq!(
            decide("observe", &desired("gen-b", 10, Some("new")), "gen-a", None),
            Decision::Stale
        );
        assert_eq!(
            decide(
                "observe",
                &desired("gen-a", 10, Some("same")),
                "gen-a",
                None
            ),
            Decision::Fresh
        );
    }

    #[test]
    fn mappingless_artifact_clears() {
        assert_eq!(
            decide(
                "observe",
                &desired("gen-b", 0, Some("new")),
                "gen-a",
                Some("old")
            ),
            Decision::Clear
        );
    }

    #[test]
    fn shape_mode_is_never_stale_even_with_a_new_generation() {
        assert_eq!(
            decide(
                "shape",
                &desired("gen-b", 10, Some("new")),
                "gen-a",
                Some("old")
            ),
            Decision::NotObserve
        );
    }

    #[test]
    fn boot_empty_applied_report_is_stale() {
        assert_eq!(
            decide(
                "observe",
                &desired("gen-b", 10, Some("new")),
                "boot-empty",
                Some("")
            ),
            Decision::Stale
        );
    }

    #[test]
    fn classifier_signature_ignores_order_and_duplicates() {
        let a = classifier_signature(&[mapping(1), mapping(2), mapping(1)], &[20, 10, 20]);
        let b = classifier_signature(&[mapping(2), mapping(1)], &[10, 20]);
        assert_eq!(a, b);
    }

    #[test]
    fn malformed_artifact_is_not_a_signal() {
        let dir = std::env::temp_dir().join(format!(
            "lqos-classifier-freshness-bad-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let path = dir.join("dataplane_transaction.json");
        std::fs::write(&path, "{not-json").expect("write artifact");
        assert_eq!(read_desired(&path), None);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_the_classifier_fields_from_the_artifact() {
        let dir = std::env::temp_dir().join(format!(
            "lqos-classifier-freshness-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let path = dir.join("dataplane_transaction.json");
        std::fs::write(
            &path,
            r#"{"generation":"gen-b","mapping_ops":[{"op":"map","ip":"10.0.0.1"}],"steering_vlans":[10]}"#,
        )
        .expect("write artifact");
        let desired = read_desired(&path).expect("artifact parses");
        assert_eq!(desired.generation, "gen-b");
        assert_eq!(desired.mapping_ops, 1);
        assert!(desired.classifier_signature.is_some());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// diag3 round-2 pin: the REAL serializers must agree — the same typed
    /// transaction through the state report (CBOR) and the artifact (JSON)
    /// must produce one classifier signature; rate-only and mapping changes
    /// must separate.
    #[test]
    fn real_state_report_and_artifact_serializers_agree() {
        use lqos_dataplane_types::{ApplyMode, DataplaneMappingOp, DataplaneTransaction};

        fn tx(generation: &str, mapping: DataplaneMappingOp) -> DataplaneTransaction {
            DataplaneTransaction {
                generation: generation.to_string(),
                inner_ops: Vec::new(),
                leaf_ops: Vec::new(),
                mapping_ops: vec![mapping],
                lpm_delta: Vec::new(),
                steering_vlans: vec![10],
                schema_version: None,
                apply_mode: ApplyMode::default(),
                circuit_capacity: None,
                blocked_prefixes: Vec::new(),
            }
        }

        let map = |ip: &str| DataplaneMappingOp::Map {
            prefix_len: 32,
            ip: ip.parse().expect("test IP"),
            circuit_id: "c1".to_string(),
            device_id: "d1".to_string(),
        };

        let dir = std::env::temp_dir().join(format!(
            "lqos-classifier-freshness-roundtrip-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let path = dir.join("dataplane_transaction.json");

        let base = tx("gen-a", map("10.0.0.1"));
        let mut cbor = Vec::new();
        ciborium::into_writer(&base, &mut cbor).expect("state report transaction serializes");
        let report = analytics_ipc::StateReport {
            generation: base.generation.clone(),
            report_schema: 1,
            transaction: cbor,
            slot_order: Vec::new(),
            slot_numbers: Vec::new(),
            content_key: String::new(),
            desired_world_content_key: String::new(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            workers: None,
        };
        let applied = applied_signature(&report).expect("applied classifier decodes");

        std::fs::write(&path, serde_json::to_vec(&base).expect("artifact JSON")).expect("write");
        let desired = read_desired(&path).expect("artifact parses");
        assert_eq!(
            desired.classifier_signature.as_deref(),
            Some(applied.as_str()),
            "the CBOR state report and JSON artifact agree on classifier content"
        );

        // Rate-only: generation + a leaf-rate change, same classifier.
        let mut re_rate = base.clone();
        re_rate.generation = "gen-b".to_string();
        std::fs::write(&path, serde_json::to_vec(&re_rate).expect("artifact JSON")).expect("write");
        let desired = read_desired(&path).expect("artifact parses");
        assert_eq!(
            desired.classifier_signature.as_deref(),
            Some(applied.as_str()),
            "a rate-only generation change keeps the classifier signature"
        );

        // Mapping content change: signature differs.
        let changed = tx("gen-c", map("10.0.0.2"));
        std::fs::write(&path, serde_json::to_vec(&changed).expect("artifact JSON")).expect("write");
        let desired = read_desired(&path).expect("artifact parses");
        assert_ne!(
            desired.classifier_signature.as_deref(),
            Some(applied.as_str()),
            "a mapping change changes the classifier signature"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn urgent_lifecycle_submits_refreshes_and_recovers() {
        let _guard = crate::urgent::test_lock();
        crate::urgent::clear_all();
        let mut state = FreshnessState::default();
        let d = desired("gen-b", 10, Some("new"));

        apply_decision(&d, "gen-a", Decision::Stale, &mut state);
        assert!(state.stale_active);
        let active = crate::urgent::list()
            .into_iter()
            .filter(|issue| issue.code == STALE_CODE)
            .count();
        assert_eq!(active, 1, "one active stale urgent");

        // Re-submit while stale: dedupe refreshes, never duplicates.
        apply_decision(&d, "gen-a", Decision::Stale, &mut state);
        assert_eq!(
            crate::urgent::list()
                .into_iter()
                .filter(|issue| issue.code == STALE_CODE)
                .count(),
            1
        );

        apply_decision(&d, "gen-b", Decision::Fresh, &mut state);
        assert!(!state.stale_active);
        assert!(
            crate::urgent::list()
                .into_iter()
                .all(|issue| issue.code != STALE_CODE),
            "active stale urgent converted to recovered"
        );

        // Mapping-less/not-observe clears an active alert outright.
        apply_decision(&d, "gen-c", Decision::Stale, &mut state);
        apply_decision(&d, "gen-c", Decision::Clear, &mut state);
        assert!(!state.stale_active);
        assert!(
            crate::urgent::list()
                .into_iter()
                .all(|issue| issue.code != STALE_CODE)
        );
    }
}
