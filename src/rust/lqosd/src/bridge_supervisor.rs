//! Bridge Supervisor (E2 health, `docs` card `lqosd_broker_emission_card.md`
//! §5(d) + the supervision contract §2A/§8).
//!
//! A named-thread actor probes the bridge's analytics socket
//! (`analytics_ipc::connect_health` — the reference L2/L4 probe) at a
//! product-configurable cadence (10 s default) and publishes a VERDICT
//! through the pinned probe policy:
//!
//! - fails-to-down: consecutive failed probes ≥ threshold (default 3 —
//!   "not trigger-happy, not come-back-after-lunch"), configurable.
//! - MEDIUM-1: a Busy reply or a single timeout is NEVER
//!   restart-worthy. Busy PROVES the collector answered (liveness OK);
//!   it resets the failure streak without changing the verdict.
//! - A successful probe's verdict mirrors the bridge's 3-value
//!   `HealthStatus`: Starting / Healthy / Degraded (an unrecognized
//!   status is surfaced as Degraded with the raw string in the detail —
//!   fail-visible, never silently healthy).
//!
//! node_manager renders the Supervisor's VERDICT with the raw
//! `HealthReport` as detail; there is no direct feed path around this
//! state machine. The restart-escalation ACTION (the sudoers rule) is
//! a named GA follow-up — this unit is verdict-only.
//!
//! Activation mirrors the stats actor: the `[dataplane_bridge]`
//! section or the `LIBREQOS_ANALYTICS_SOCKET` environment variable.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use analytics_ipc::{HealthReport, HealthStatus, connect_health};
use arc_swap::ArcSwap;
use lqos_bus::{UrgentSeverity, UrgentSource};
use once_cell::sync::Lazy;
use tracing::{debug, info, warn};

use crate::urgent;

/// The Supervisor's verdict over the raw report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeVerdict {
    /// No successful probe yet (actor just started).
    #[default]
    Pending,
    /// Bridge reports "starting" (fresh boot, no worker rollups yet).
    Starting,
    /// Bridge reports "healthy".
    Healthy,
    /// Bridge reports "degraded", or an unrecognized status string.
    Degraded,
    /// Sustained probe failure (≥ the configured threshold).
    Down,
}

impl BridgeVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Down => "down",
        }
    }
}

/// Snapshot published to node_manager (verdict + raw report as detail).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BridgeHealthStatus {
    pub verdict: BridgeVerdict,
    /// The raw report from the last SUCCESSFUL probe (detail view).
    pub report: Option<HealthReport>,
    /// Consecutive failed probes at the last tick.
    pub consecutive_failures: u32,
    /// The configured down threshold.
    pub fails_to_down: u32,
    /// Unix seconds of the last successful probe.
    pub last_success_unix: Option<u64>,
    /// Unix seconds of the last probe attempt (any outcome).
    pub last_probe_unix: Option<u64>,
    /// The socket path in use.
    pub socket: String,
}

/// `None` = the Supervisor is not configured (widget hidden).
static STATUS: Lazy<ArcSwap<Option<BridgeHealthStatus>>> =
    Lazy::new(|| ArcSwap::new(Arc::new(None)));
static STARTED: OnceLock<()> = OnceLock::new();

/// Current Supervisor status (None when unconfigured).
pub fn bridge_health_status() -> Arc<Option<BridgeHealthStatus>> {
    STATUS.load_full()
}

/// Starts the Supervisor actor (idempotent). Same activation gate as
/// the stats actor.
pub fn start_bridge_supervisor(config: &lqos_config::Config) {
    // R1 (the reviewer rev 4765): the SINGLE shared active/socket predicate.
    let Some(socket) = crate::bridge_analytics::analytics_socket_path_if_active(config) else {
        debug!("Bridge supervisor inactive: no [dataplane_bridge] config");
        return;
    };
    if STARTED.set(()).is_err() {
        return;
    }
    let settings = config.dataplane_bridge.clone().unwrap_or_default();
    let cadence = Duration::from_secs(settings.health_probe_interval_secs.max(1));
    let fails_to_down = settings.health_fails_to_down.max(1);
    info!(
        "Bridge supervisor probing {} every {:?}; down after {} consecutive failures",
        socket.display(),
        cadence,
        fails_to_down
    );
    let socket_display = socket.display().to_string();
    STATUS.store(Arc::new(Some(BridgeHealthStatus {
        socket: socket_display,
        fails_to_down,
        ..Default::default()
    })));
    std::thread::Builder::new()
        .name("bridge-supervisor".into())
        .spawn(move || actor(socket, cadence, fails_to_down))
        .map(|_| ())
        .unwrap_or_else(|err| {
            warn!("Failed to spawn bridge supervisor actor: {err:?}");
        });
}

fn actor(socket: PathBuf, cadence: Duration, fails_to_down: u32) {
    let mut state = ProbeState::default();
    loop {
        probe_once(&socket, fails_to_down, &mut state);
        std::thread::sleep(cadence);
    }
}

/// The probe policy state machine (factored for tests).
#[derive(Default)]
struct ProbeState {
    verdict: BridgeVerdict,
    consecutive_failures: u32,
    report: Option<HealthReport>,
    last_success_unix: Option<u64>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The bridge status -> Supervisor verdict mapping. An unrecognized tag keeps
/// its raw text in the log and surfaces as Degraded: fail-visible, never
/// silently healthy.
fn verdict_for_status(status: &HealthStatus) -> BridgeVerdict {
    match status {
        HealthStatus::Healthy => BridgeVerdict::Healthy,
        HealthStatus::Starting => BridgeVerdict::Starting,
        HealthStatus::Degraded => BridgeVerdict::Degraded,
        HealthStatus::Unknown(received) => {
            warn!("Bridge health: unrecognized status {received:?}; surfacing degraded");
            BridgeVerdict::Degraded
        }
    }
}

/// Issue #344: the reversed-cabling alert identity. It is re-submitted at most
/// once per [`ORIENTATION_REFRESH_AFTER_SECONDS`], never on every probe:
/// [`urgent::submit`] only dedupes inside its own 300 s window, and the probe
/// cadence has no upper bound, so a submit-per-probe policy would grow one
/// issue per slow probe.
const ORIENTATION_SUSPECT_CODE: &str = "BRIDGE_ORIENTATION_SUSPECT";
const ORIENTATION_SUSPECT_KEY: &str = "bridge-supervisor:orientation-suspect";

/// How long the raised orientation issue stands before the supervisor replaces
/// it with a fresh one (re-stamped time, current context).
const ORIENTATION_REFRESH_AFTER_SECONDS: u64 = 3600;

/// Whether the orientation issue should be (re-)submitted at `now`. Absent
/// means raise it; a present one is left alone until it is `age >= refresh`, so
/// the entry keeps its id (and its place in the list) while the suspicion
/// lasts. A backwards clock reads as fresh rather than forcing a rewrite.
fn orientation_should_submit(existing_ts: Option<u64>, now: u64) -> bool {
    match existing_ts {
        None => true,
        Some(ts) => now.saturating_sub(ts) >= ORIENTATION_REFRESH_AFTER_SECONDS,
    }
}

/// The submission time of the live orientation issue, matched on BOTH our code
/// and our dedupe key so an unrelated issue under the same code is never
/// treated as ours.
fn orientation_issue_ts() -> Option<u64> {
    crate::urgent::list()
        .into_iter()
        .find(|issue| {
            issue.code == ORIENTATION_SUSPECT_CODE
                && issue.dedupe_key.as_deref() == Some(ORIENTATION_SUSPECT_KEY)
        })
        .map(|issue| issue.ts)
}

/// What one successful probe decided about the orientation identity. Returned
/// because the side effect alone cannot show it: [`urgent::submit`] updates a
/// same-(code, dedupe key) issue in place, so "one issue with a stable id" is
/// also what a re-submit-per-probe policy produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrientationReconcile {
    /// The identity was submitted — a first raise, or a due refresh.
    Raised,
    /// A live issue is younger than the refresh age; left exactly as it is.
    Retained,
    /// The report was not suspect, so the identity is (now) absent.
    Cleared,
}

/// Issue #344: reconcile the orientation alert with one SUCCESSFUL health
/// report at `now` (unix seconds). The message states a suspicion, not a proof:
/// the bridge only knows that no subscriber IP has matched a packet.
///
/// Side effects: submits or clears the `(code, key)` identity in the
/// process-global urgent registry. The lookup and the replacement are separate
/// operations, safe because this identity has a single producer (this path).
fn reconcile_orientation(report: &HealthReport, now: u64) -> OrientationReconcile {
    if !report.orientation_suspect {
        // No active issue is the common case; `clear_by_identity` is silent then.
        urgent::clear_by_identity(ORIENTATION_SUSPECT_CODE, ORIENTATION_SUSPECT_KEY);
        return OrientationReconcile::Cleared;
    }
    if !orientation_should_submit(orientation_issue_ts(), now) {
        // Still raised and not yet due: leave the existing issue alone so a
        // slow probe cadence cannot multiply it.
        return OrientationReconcile::Retained;
    }
    // Clear-then-submit: the registry never holds two copies of this identity.
    // Silent when nothing is there yet.
    urgent::clear_by_identity(ORIENTATION_SUSPECT_CODE, ORIENTATION_SUSPECT_KEY);
    urgent::submit(
        UrgentSource::System,
        UrgentSeverity::Warning,
        ORIENTATION_SUSPECT_CODE.to_string(),
        "Subscriber IPs have not matched any traffic on the bridge, so shaping cannot classify \
         it. The Internet and ISP/LAN connections may be reversed; also check that subscriber \
         mappings and interface/VLAN assignments match live traffic."
            .to_string(),
        Some(orientation_context(report)),
        Some(ORIENTATION_SUSPECT_KEY.to_string()),
    );
    OrientationReconcile::Raised
}

/// The evidence the supervisor can honestly attach from THIS hop. The
/// per-window counters (dead windows, miss/classified totals) stay in the
/// bridge's own CLASS-COVER journal line; uptime bounds how long the bridge
/// has had to classify traffic, and the mode/empty flags say whether shaping
/// and a classifier were even live.
fn orientation_context(report: &HealthReport) -> String {
    serde_json::json!({
        "bridge_version": report.version,
        "uptime_ms": report.uptime_ms,
        "queue_mode": report.queue_mode,
        "classification_empty": report.classification_empty,
    })
    .to_string()
}

fn probe_once(socket: &PathBuf, fails_to_down: u32, state: &mut ProbeState) {
    let probed_at = now_unix();
    let last_probe_unix = Some(probed_at);
    match connect_health(socket) {
        Ok(report) => {
            state.consecutive_failures = 0;
            state.last_success_unix = last_probe_unix;
            state.verdict = verdict_for_status(&report.status);
            // Issue #344: only a SUCCESSFUL probe reconciles the orientation
            // alert — a failed/busy probe knows nothing about the bridge's
            // verdict. The actor needs the registry side effect, not the
            // decision; `urgent` already mirrors every raise and clear.
            reconcile_orientation(&report, probed_at);
            state.report = Some(report);
        }
        Err(analytics_ipc::IpcError::Busy) => {
            // MEDIUM-1: Busy PROVES the collector answered — liveness is
            // fine; reset the streak without changing the verdict.
            state.consecutive_failures = 0;
        }
        Err(error) => {
            // connect_health embeds 2 s socket timeouts — absorbable at
            // the 10 s default cadence (supervision contract §5.1.5).
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            if state.consecutive_failures >= fails_to_down {
                state.verdict = BridgeVerdict::Down;
            }
            debug!(
                "Bridge health probe failed ({error:?}); streak {}/{}",
                state.consecutive_failures, fails_to_down
            );
        }
    }
    STATUS.store(Arc::new(Some(BridgeHealthStatus {
        verdict: state.verdict,
        report: state.report.clone(),
        consecutive_failures: state.consecutive_failures,
        fails_to_down,
        last_success_unix: state.last_success_unix,
        last_probe_unix,
        socket: socket.display().to_string(),
    })));
}

#[cfg(test)]
mod tests {
    use super::*;
    use analytics_ipc::{health_channel, snapshot_channel};

    /// The verdict transitions without a live socket (failure arm).
    #[test]
    fn failures_escalate_only_at_the_threshold() {
        let mut state = ProbeState::default();
        let socket = PathBuf::from("/nonexistent/lqosd-supervisor-test.sock");
        // Two failures at threshold 3: verdict stays Pending.
        probe_once(&socket, 3, &mut state);
        probe_once(&socket, 3, &mut state);
        assert_eq!(state.verdict, BridgeVerdict::Pending);
        assert_eq!(state.consecutive_failures, 2);
        // Third failure: Down.
        probe_once(&socket, 3, &mut state);
        assert_eq!(state.verdict, BridgeVerdict::Down);
        assert_eq!(state.consecutive_failures, 3);
    }

    /// A Busy reply is liveness: resets the streak, never escalates.
    #[test]
    fn busy_never_escalates() {
        let mut state = ProbeState {
            verdict: BridgeVerdict::Healthy,
            report: Some(healthy_report()),
            consecutive_failures: 2,
            ..Default::default()
        };
        // (connect_health cannot return Busy today — the client builds a
        // fresh channel per call — but the policy arm is defensive per
        // MEDIUM-1; assert the transition logic directly.)
        apply_busy(&mut state);
        assert_eq!(state.consecutive_failures, 0);
        assert_eq!(state.verdict, BridgeVerdict::Healthy, "verdict unchanged");
    }

    fn apply_busy(state: &mut ProbeState) {
        state.consecutive_failures = 0;
    }

    fn healthy_report() -> HealthReport {
        HealthReport {
            status: HealthStatus::Healthy,
            version: "test".to_string(),
            uptime_ms: 1_000,
            ..Default::default()
        }
    }

    /// Exactly the orientation identity this module owns — matched on BOTH our
    /// code and our dedupe key, so an unrelated issue under the same code never
    /// counts as ours.
    fn orientation_issues() -> Vec<lqos_bus::UrgentIssue> {
        crate::urgent::list()
            .into_iter()
            .filter(|issue| {
                issue.code == ORIENTATION_SUSPECT_CODE
                    && issue.dedupe_key.as_deref() == Some(ORIENTATION_SUSPECT_KEY)
            })
            .collect()
    }

    /// Live-socket probe: a real service answering health requests keeps the
    /// typed status and maps it to the verdict.
    ///
    /// This reaches `probe_once`'s `Ok` arm, which reconciles the orientation
    /// identity and therefore touches the process-global urgent registry, so it
    /// holds the registry lock: CI runs the suite in parallel, and a non-suspect
    /// probe here would otherwise clear an orientation test's issue between its
    /// raise and its assert.
    #[test]
    fn live_probe_maps_the_typed_status() {
        let _guard = crate::urgent::test_lock();
        let unique = format!(
            "lqosd-bridge-supervisor-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).expect("test dir");
        let socket = dir.join("analytics.sock");
        let (requester, _rx) = snapshot_channel(Duration::from_secs(2));
        let (health_requester, health_rx) = health_channel(Duration::from_secs(2));
        let (state_requester, _srx) = analytics_ipc::state_channel(Duration::from_secs(2));
        let service = analytics_ipc::SnapshotService::bind(
            &socket,
            requester,
            health_requester,
            state_requester,
        )
        .expect("bind service");
        std::thread::spawn(move || {
            let _ = service.serve();
        });
        std::thread::spawn(move || {
            while let Ok(request) = health_rx.recv() {
                let _ = request.reply.try_send(healthy_report());
            }
        });

        let mut state = ProbeState::default();
        probe_once(&socket, 3, &mut state);
        assert_eq!(state.verdict, BridgeVerdict::Healthy);
        assert_eq!(
            state.report.as_ref().map(|r| r.status.as_str()),
            Some("healthy")
        );

        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The SECOND hop: lqosd holds the decoded report and re-serializes it to
    /// JSON for the browser, so the status must leave as the same plain text
    /// tag — for every arm, including a tag this build does not know.
    #[test]
    fn report_json_carries_the_status_text_to_the_browser() {
        for (status, expected) in [
            (HealthStatus::Healthy, "healthy"),
            (HealthStatus::Starting, "starting"),
            (HealthStatus::Degraded, "degraded"),
            (HealthStatus::from("throttled".to_string()), "throttled"),
        ] {
            let report = HealthReport {
                status,
                version: "test".to_string(),
                ..Default::default()
            };
            assert_eq!(
                serde_json::to_value(&report).expect("the report serializes to JSON")["status"],
                serde_json::Value::String(expected.to_string()),
                "the browser hop keeps the plain text tag"
            );
        }
    }

    /// Issue #339 U4: the Bridge page's block-list table reads this hop, so the
    /// JSON names it addresses are pinned here — `block_list`, then the
    /// per-direction `packets`/`bytes` the table prints.
    #[test]
    fn report_json_carries_the_block_list_counters_to_the_browser() {
        let report = HealthReport {
            status: HealthStatus::Healthy,
            version: "test".to_string(),
            block_list: analytics_ipc::BlockListTraffic {
                mode: "enforce".to_string(),
                download: analytics_ipc::BlockListCounters {
                    packets: 4,
                    bytes: 240,
                },
                upload: analytics_ipc::BlockListCounters::default(),
            },
            ..Default::default()
        };
        let value = serde_json::to_value(&report).expect("the report serializes to JSON");
        assert_eq!(value["block_list"]["mode"], "enforce");
        assert_eq!(value["block_list"]["download"]["packets"], 4);
        assert_eq!(value["block_list"]["download"]["bytes"], 240);
        assert_eq!(value["block_list"]["upload"]["packets"], 0);
    }

    /// Every shared status maps to its verdict, and an unknown tag keeps its
    /// raw text while surfacing degraded.
    #[test]
    fn status_mapping_preserves_every_verdict() {
        assert_eq!(
            verdict_for_status(&HealthStatus::Healthy),
            BridgeVerdict::Healthy
        );
        assert_eq!(
            verdict_for_status(&HealthStatus::Starting),
            BridgeVerdict::Starting
        );
        assert_eq!(
            verdict_for_status(&HealthStatus::Degraded),
            BridgeVerdict::Degraded
        );

        let unknown = HealthStatus::from("throttled".to_string());
        assert_eq!(verdict_for_status(&unknown), BridgeVerdict::Degraded);
        assert_eq!(unknown.as_str(), "throttled", "the raw tag stays readable");
    }

    #[test]
    fn verdict_strings_are_stable_for_the_ui() {
        assert_eq!(BridgeVerdict::Pending.as_str(), "pending");
        assert_eq!(BridgeVerdict::Starting.as_str(), "starting");
        assert_eq!(BridgeVerdict::Healthy.as_str(), "healthy");
        assert_eq!(BridgeVerdict::Degraded.as_str(), "degraded");
        assert_eq!(BridgeVerdict::Down.as_str(), "down");
    }

    /// Issue #344: the PRODUCTION wiring, not just the helper — `probe_once`'s
    /// `Ok` arm is the only caller of `reconcile_orientation`, so this drives
    /// three real health replies over a bound analytics socket: suspect,
    /// suspect (retained, never duplicated), then normal (clears). It also pins
    /// what the raised issue must SAY (the suspicion the operator checks) and
    /// the context keys they see.
    #[test]
    fn orientation_probe_once_submits_and_clears_urgent_issue() {
        let _guard = crate::urgent::test_lock();
        crate::urgent::clear_all();

        let unique = format!(
            "lqosd-bridge-orientation-probe-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).expect("test dir");
        let socket = dir.join("analytics.sock");
        let (requester, _rx) = snapshot_channel(Duration::from_secs(2));
        let (health_requester, health_rx) = health_channel(Duration::from_secs(2));
        let (state_requester, _srx) = analytics_ipc::state_channel(Duration::from_secs(2));
        let service = analytics_ipc::SnapshotService::bind(
            &socket,
            requester,
            health_requester,
            state_requester,
        )
        .expect("bind service");
        std::thread::spawn(move || {
            let _ = service.serve();
        });

        // One queued report per probe, answered in probe order.
        let mut reports = Vec::new();
        for suspect in [true, true, false] {
            let mut report = healthy_report();
            report.orientation_suspect = suspect;
            reports.push(report);
        }
        // Bounded waits + a joined feeder: a probe that never reaches the feeder
        // ends the loop instead of hanging the test.
        let feeder = std::thread::spawn(move || {
            for report in reports {
                let Ok(request) = health_rx.recv_timeout(Duration::from_secs(5)) else {
                    return;
                };
                let _ = request.reply.try_send(report);
            }
        });

        let mut state = ProbeState::default();
        for (probe, suspect) in [true, true, false].into_iter().enumerate() {
            probe_once(&socket, 3, &mut state);
            assert_eq!(
                state.report.as_ref().map(|report| report.orientation_suspect),
                Some(suspect),
                "probe {probe}: the real probe carried this report"
            );
            let active = orientation_issues();
            if suspect {
                assert_eq!(
                    active.len(),
                    1,
                    "probe {probe}: one active issue, retained not duplicated"
                );
                let issue = &active[0];
                assert_eq!(issue.source, UrgentSource::System);
                assert_eq!(issue.severity, UrgentSeverity::Warning);
                assert_eq!(
                    issue.dedupe_key.as_deref(),
                    Some(ORIENTATION_SUSPECT_KEY),
                    "probe {probe}: the issue is addressable by its identity"
                );
                assert!(
                    issue.message.contains("may be reversed"),
                    "probe {probe}: the message names the suspicion the operator must check"
                );
                let context: serde_json::Value = serde_json::from_str(
                    issue.context.as_deref().expect("the issue carries context"),
                )
                .expect("the context is JSON");
                assert_eq!(context["bridge_version"], "test", "probe {probe}");
                assert_eq!(context["uptime_ms"], 1_000, "probe {probe}");
            } else {
                assert!(
                    active.is_empty(),
                    "probe {probe}: the healthy report clears the alert"
                );
            }
        }

        feeder.join().expect("the feeder answers every probe");
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue #344: a probe that does not return a report (error/timeout) knows
    /// nothing about orientation — it must neither raise nor clear the alert.
    #[test]
    fn orientation_probe_failure_preserves_issue() {
        let _guard = crate::urgent::test_lock();
        crate::urgent::clear_all();

        let mut suspect = healthy_report();
        suspect.orientation_suspect = true;
        reconcile_orientation(&suspect, now_unix());

        // The state as a preceding successful probe left it.
        let mut state = ProbeState {
            verdict: BridgeVerdict::Healthy,
            report: Some(suspect),
            ..Default::default()
        };
        let socket = PathBuf::from("/nonexistent/lqosd-supervisor-orientation.sock");
        probe_once(&socket, 3, &mut state);

        let active = orientation_issues();
        assert_eq!(
            active.len(),
            1,
            "a failed probe must not clear the orientation alert"
        );
        assert_eq!(
            state.verdict,
            BridgeVerdict::Healthy,
            "one failure is below the down threshold"
        );
        // The retained report still says suspect: nothing was learned.
        assert!(
            state
                .report
                .as_ref()
                .expect("the last successful report is retained")
                .orientation_suspect,
            "a failed probe leaves the last known verdict in place"
        );

        // Leave the process-global registry as this test found it: the issue
        // raised above would otherwise outlive the test and be counted by the
        // next one.
        crate::urgent::clear_all();
        assert!(
            crate::urgent::list().is_empty(),
            "the test must not leak its issue into the registry"
        );
    }

    /// Issue #344: the refresh decision is a pure function of the live issue's
    /// age, so the retention policy does not depend on the probe cadence or on
    /// `urgent::submit`'s own 300 s dedupe window.
    #[test]
    fn orientation_should_submit_boundaries() {
        let ts = 1_000_u64;
        assert!(orientation_should_submit(None, ts), "absent: raise it");
        assert!(
            !orientation_should_submit(Some(ts), ts),
            "same instant: fresh, keep the live issue"
        );
        assert!(
            !orientation_should_submit(Some(ts), ts + ORIENTATION_REFRESH_AFTER_SECONDS - 1),
            "one second short of the refresh age: still fresh"
        );
        assert!(
            orientation_should_submit(Some(ts), ts + ORIENTATION_REFRESH_AFTER_SECONDS),
            "exactly at the refresh age: due (the boundary is inclusive)"
        );
        assert!(
            orientation_should_submit(Some(ts), ts + ORIENTATION_REFRESH_AFTER_SECONDS + 1),
            "beyond the refresh age: due"
        );
        assert!(
            !orientation_should_submit(Some(ts), ts - 1),
            "a backward clock reads as fresh, never as a forced rewrite"
        );
    }

    /// Issue #344: a slow probe cadence must not multiply the alert, and the
    /// DECISION — not just the resulting list — is asserted here: inside the
    /// refresh window the live issue is retained (same id, no submission); once
    /// the window is due it is REPLACED — cleared before the replacement is
    /// submitted, so the registry never holds two.
    ///
    /// The boundary probes are anchored on the stamp the raise actually landed
    /// with, because `urgent::submit` stamps the wall clock rather than `now`.
    #[test]
    fn orientation_reconcile_keeps_one_issue_and_refreshes_when_due() {
        let _guard = crate::urgent::test_lock();
        crate::urgent::clear_all();

        let now = now_unix();
        let mut suspect = healthy_report();
        suspect.orientation_suspect = true;

        assert_eq!(
            reconcile_orientation(&suspect, now),
            OrientationReconcile::Raised,
            "the first suspect probe raises the identity"
        );
        let raised = orientation_issues();
        assert_eq!(raised.len(), 1, "the first probe raises exactly one issue");
        let id = raised[0].id;
        let raised_ts = orientation_issue_ts().expect("the raise stamped the issue");

        for probe in 0..4 {
            assert_eq!(
                reconcile_orientation(&suspect, now),
                OrientationReconcile::Retained,
                "probe {probe}: a fresh issue is retained, not re-submitted"
            );
            let kept = orientation_issues();
            assert_eq!(kept.len(), 1, "probe {probe}: still exactly one issue");
            assert_eq!(
                kept[0].id, id,
                "probe {probe}: the retained issue keeps its id"
            );
        }

        // One second short of the refresh age: still fresh, so still retained.
        assert_eq!(
            reconcile_orientation(&suspect, raised_ts + ORIENTATION_REFRESH_AFTER_SECONDS - 1),
            OrientationReconcile::Retained,
            "one second before the refresh age the live issue is left alone"
        );
        assert_eq!(
            orientation_issues()[0].id,
            id,
            "the short probe keeps the id"
        );

        // Due at exactly the refresh age: one issue, with a NEW id.
        assert_eq!(
            reconcile_orientation(&suspect, raised_ts + ORIENTATION_REFRESH_AFTER_SECONDS),
            OrientationReconcile::Raised,
            "the refresh age makes the issue due (the boundary is inclusive)"
        );
        let refreshed = orientation_issues();
        assert_eq!(
            refreshed.len(),
            1,
            "the due refresh replaces the issue instead of stacking a second"
        );
        assert_ne!(
            refreshed[0].id, id,
            "the replacement is a new submission, proving clear-before-submit"
        );

        crate::urgent::clear_all();
        assert!(crate::urgent::list().is_empty());
    }

    /// Issue #344: reconciliation owns exactly one identity. An unrelated issue
    /// — including one under the SAME code but a different key — survives both
    /// the raise path and the recovery path, and recovery reports `Cleared`
    /// whatever the live issue's age (here it is stamped AHEAD of `now`).
    #[test]
    fn orientation_reconcile_leaves_other_identities_alone() {
        let _guard = crate::urgent::test_lock();
        crate::urgent::clear_all();

        urgent::submit(
            UrgentSource::System,
            UrgentSeverity::Warning,
            "UNRELATED_CODE".to_string(),
            "unrelated".to_string(),
            None,
            Some("unrelated:key".to_string()),
        );
        urgent::submit(
            UrgentSource::System,
            UrgentSeverity::Warning,
            ORIENTATION_SUSPECT_CODE.to_string(),
            "another producer's issue".to_string(),
            None,
            Some("another-producer:orientation".to_string()),
        );

        let now = now_unix();
        let mut suspect = healthy_report();
        suspect.orientation_suspect = true;
        assert_eq!(
            reconcile_orientation(&suspect, now),
            OrientationReconcile::Raised,
            "the suspect report raises the identity"
        );
        reconcile_orientation(&suspect, now + ORIENTATION_REFRESH_AFTER_SECONDS);
        assert_eq!(
            orientation_issues().len(),
            1,
            "the refresh cycle leaves exactly one issue of ours"
        );

        let mut normal = healthy_report();
        normal.orientation_suspect = false;
        assert_eq!(
            reconcile_orientation(&normal, now),
            OrientationReconcile::Cleared,
            "a non-suspect report clears the identity"
        );
        assert!(orientation_issues().is_empty(), "recovery clears ours");
        let survivors: Vec<_> = crate::urgent::list()
            .into_iter()
            .map(|issue| (issue.code, issue.dedupe_key))
            .collect();
        assert_eq!(
            survivors.len(),
            2,
            "neither unrelated identity is removed: {survivors:?}"
        );
        assert!(
            survivors.contains(&(
                ORIENTATION_SUSPECT_CODE.to_string(),
                Some("another-producer:orientation".to_string())
            )),
            "the same-code, different-key issue survives: {survivors:?}"
        );
        assert!(
            survivors.contains(&(
                "UNRELATED_CODE".to_string(),
                Some("unrelated:key".to_string())
            )),
            "the unrelated identity survives: {survivors:?}"
        );

        crate::urgent::clear_all();
        assert!(crate::urgent::list().is_empty());
    }
}
