//! In-memory AP-polling status.
//!
//! The poller publishes one [`SweepOutcome`] per managed device after each
//! sweep; this module folds them into the per-device status that the read-only
//! `GET /local-api/ap-polling` surface reports.
//!
//! SNMP failures are page-only: a device that was polled and did not answer is
//! `Failing` on the Poller page and raises no urgent item. Devices that were
//! never pollable (no management IP, unsupported model, SNMPv3, or a capacity
//! the operator/CRM already supplies) are `NotPolled` with a reason.
//!
//! The status is diagnostic only: nothing here reads or writes shaping state,
//! so a failing AP can never slow or alter packet processing. The observation
//! file (`ap_observations.json`) remains the persisted store; this module only
//! mirrors its latest sweep for the local API.

use crate::urgent;
use lqos_utils::unix_time::unix_now;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::net::IpAddr;
use tracing::debug;

/// Legacy urgent/alert code removed by the page-only change. It is kept only so
/// the first sweep can clear an item left by an older build.
pub(crate) const AP_POLL_FAILED_CODE: &str = "AP_POLL_FAILED";

/// Why a device was not polled. These strings are the API's stable reason
/// tokens; the Poller page maps each one to operator prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotPolledReason {
    /// The operator/CRM already supplies the capacity (`ignored_crm_rate`).
    IntegrationCapacity,
    /// The compiled `DeviceRef` has no management address.
    NoManagementIp,
    /// No supported adapter/model could answer, or the pinned adapter is not
    /// loaded.
    UnsupportedModel,
    /// `[ap_polling].snmp_version = 3`, which the vendored engine cannot speak.
    Snmpv3Unsupported,
    /// The operator set this device's polling mode to Off.
    PollingOff,
}

impl NotPolledReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IntegrationCapacity => "integration_capacity",
            Self::NoManagementIp => "no_management_ip",
            Self::UnsupportedModel => "unsupported_model",
            Self::Snmpv3Unsupported => "snmpv3_unsupported",
            Self::PollingOff => "polling_off",
        }
    }
}

/// Lifecycle of the polling task, as far as the API surface can prove it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServiceState {
    /// `[ap_polling].enabled` is false; the task never started.
    Disabled,
    /// The task is running (it may not have completed a sweep yet).
    Running,
    /// The task started and has stopped (shutdown or disabled by a reload).
    Stopped,
}

impl ServiceState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Running => "running",
            Self::Stopped => "stopped",
        }
    }
}

/// One device's poll state. `Observing` means no poll has completed yet and is
/// never used as a substitute for a real result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceState {
    /// Tracked, but no poll has completed yet.
    Observing,
    /// The latest poll produced an observation.
    Ok,
    /// The latest attempted poll produced no observation.
    Failing,
    /// The device was deliberately not polled, for the carried reason.
    NotPolled(NotPolledReason),
}

impl DeviceState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Observing => "observing",
            Self::Ok => "ok",
            Self::Failing => "failing",
            Self::NotPolled(_) => "not_polled",
        }
    }
}

/// The latest known status of one device.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DeviceStatus {
    /// Integration-minted node id.
    pub(crate) node_id: String,
    /// Model from the compiled `DeviceRef`, when known.
    pub(crate) model: Option<String>,
    /// Management address from the compiled `DeviceRef`, when known.
    pub(crate) mgmt_ip: Option<IpAddr>,
    /// Capacity from the latest observation (kept from the last good poll
    /// while the device is failing, so the row can still show what was known).
    pub(crate) capacity_mbps: Option<f64>,
    /// Download (TX) capacity from the latest observation, when asymmetric.
    pub(crate) download_capacity_mbps: Option<f64>,
    /// Upload (RX) capacity from the latest observation, when asymmetric.
    pub(crate) upload_capacity_mbps: Option<f64>,
    /// `phy`, `per_sm_rate`, `crm`, or `unknown` from the last good poll.
    pub(crate) capacity_source: Option<String>,
    /// Station rows in the last good poll.
    pub(crate) station_count: Option<u64>,
    /// Circuits the compiled topology pins under this node, from the last
    /// supplement report. Display-only.
    pub(crate) crm_pinned_count: Option<u64>,
    /// `station_count - crm_pinned_count` for the latest good poll: positive
    /// means the AP sees more stations than the CRM pins under it.
    pub(crate) drift_delta: Option<i64>,
    /// Unix time of the latest attempted poll (success or failure). `None`
    /// when the device was not polled at all.
    pub(crate) last_poll: Option<u64>,
    /// Unix time of the latest successful observation.
    pub(crate) last_ok: Option<u64>,
    /// Consecutive attempted polls without an observation.
    pub(crate) consecutive_failures: u32,
    /// The adapter that produced the last good observation, when known.
    pub(crate) adapter_id: Option<String>,
    /// Why the device was not polled, when it was not.
    pub(crate) not_polled_reason: Option<NotPolledReason>,
}

impl DeviceStatus {
    pub(crate) fn state(&self) -> DeviceState {
        if let Some(reason) = self.not_polled_reason {
            DeviceState::NotPolled(reason)
        } else if self.consecutive_failures > 0 {
            DeviceState::Failing
        } else if self.last_ok.is_some() {
            DeviceState::Ok
        } else {
            DeviceState::Observing
        }
    }
}

/// A read-only copy of the store, taken under the lock for one response.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Snapshot {
    /// Task lifecycle.
    pub(crate) service: ServiceState,
    /// Effective poll interval in seconds.
    pub(crate) interval_s: u64,
    /// Retained for config compatibility. It no longer drives an alert.
    pub(crate) failures_before_alert: u32,
    /// Unix time of the latest completed sweep, `None` before the first one.
    pub(crate) last_sweep_at: Option<u64>,
    /// Devices in the latest sweep, ordered by node id.
    pub(crate) devices: Vec<DeviceStatus>,
}

/// Classifies one device's last attempt. Only [`SweepResult::Failed`] means a
/// poll was attempted and produced no response; [`SweepResult::NotPolled`] is a
/// deliberate skip that the page explains with its reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SweepResult {
    /// An observation was produced.
    Observed,
    /// A poll was attempted and produced no observation.
    Failed,
    /// The device was deliberately not polled.
    NotPolled(NotPolledReason),
}

/// One device's result from a single sweep.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SweepOutcome {
    pub(crate) node_id: String,
    pub(crate) model: Option<String>,
    pub(crate) mgmt_ip: Option<IpAddr>,
    pub(crate) adapter_id: Option<String>,
    pub(crate) result: SweepResult,
    /// Observation fields; `None` when the poll produced no observation.
    pub(crate) capacity_mbps: Option<f64>,
    pub(crate) download_capacity_mbps: Option<f64>,
    pub(crate) upload_capacity_mbps: Option<f64>,
    pub(crate) capacity_source: Option<String>,
    pub(crate) station_count: Option<u64>,
    /// Pins read from the last supplement report for this node, when present.
    pub(crate) crm_pinned_count: Option<u64>,
}

#[derive(Debug)]
struct Store {
    service: ServiceState,
    interval_s: u64,
    failures_before_alert: u32,
    last_sweep_at: Option<u64>,
    devices: BTreeMap<String, DeviceStatus>,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

#[cfg(test)]
static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Serialises tests that mutate the process-global store.
#[cfg(test)]
pub(crate) fn test_lock() -> parking_lot::MutexGuard<'static, ()> {
    TEST_LOCK.lock()
}

/// Installs the store at daemon startup, before the task is spawned.
///
/// A disabled section is a first-class state: the endpoint must say
/// `ap_polling_disabled`, never an empty-but-healthy list.
pub(crate) fn init(config: &lqos_config::Config) {
    let mut guard = STORE.lock();
    *guard = Some(Store {
        service: if config.ap_polling.enabled {
            // Enabled but not spawned yet; `mark_running` moves it on.
            ServiceState::Stopped
        } else {
            ServiceState::Disabled
        },
        interval_s: config.ap_polling.interval_s,
        failures_before_alert: config.ap_polling.failures_before_alert.max(1),
        last_sweep_at: None,
        devices: BTreeMap::new(),
    });
}

/// Marks the polling task as running (no-op without a store).
pub(crate) fn mark_running() {
    if let Some(store) = STORE.lock().as_mut()
        && store.service != ServiceState::Disabled
    {
        store.service = ServiceState::Running;
    }
}

/// Marks the task stopped after it has left its loop.
pub(crate) fn mark_stopped() {
    if let Some(store) = STORE.lock().as_mut()
        && store.service == ServiceState::Running
    {
        store.service = ServiceState::Stopped;
    }
}

/// Marks the task disabled (`[ap_polling].enabled = false`).
pub(crate) fn mark_disabled() {
    if let Some(store) = STORE.lock().as_mut() {
        store.service = ServiceState::Disabled;
    }
}

/// Copies the current status for one API response.
pub(crate) fn snapshot() -> Option<Snapshot> {
    STORE.lock().as_ref().map(|store| Snapshot {
        service: store.service,
        interval_s: store.interval_s,
        failures_before_alert: store.failures_before_alert,
        last_sweep_at: store.last_sweep_at,
        devices: store.devices.values().cloned().collect(),
    })
}

/// Folds one sweep's outcomes into the store.
///
/// Devices absent from `outcomes` are dropped (they left the compiled
/// topology). The last known capacity/station count is retained while a
/// device fails so the API row does not lose the payload that made the device
/// useful; `last_ok` and `state` carry the staleness.
///
/// No urgent item is raised. An `AP_POLL_FAILED` item left by an older build is
/// cleared for every device seen in this sweep and for every device that left
/// the topology, so the first sweep after the upgrade empties the old list.
pub(crate) fn apply_sweep(outcomes: &[SweepOutcome], interval_s: u64, failures_before_alert: u32) {
    let now = unix_now().unwrap_or(0);
    let threshold = failures_before_alert.max(1);
    let mut guard = STORE.lock();
    let Some(store) = guard.as_mut() else {
        return;
    };
    store.interval_s = interval_s;
    store.failures_before_alert = threshold;
    store.last_sweep_at = Some(now);
    if store.service != ServiceState::Disabled {
        store.service = ServiceState::Running;
    }

    let mut next = BTreeMap::new();
    for outcome in outcomes {
        let previous = store.devices.remove(&outcome.node_id);
        let mut status = DeviceStatus {
            node_id: outcome.node_id.clone(),
            model: outcome.model.clone(),
            mgmt_ip: outcome.mgmt_ip,
            capacity_mbps: previous
                .as_ref()
                .and_then(|previous| previous.capacity_mbps),
            download_capacity_mbps: previous
                .as_ref()
                .and_then(|previous| previous.download_capacity_mbps),
            upload_capacity_mbps: previous
                .as_ref()
                .and_then(|previous| previous.upload_capacity_mbps),
            capacity_source: previous
                .as_ref()
                .and_then(|previous| previous.capacity_source.clone()),
            station_count: previous
                .as_ref()
                .and_then(|previous| previous.station_count),
            crm_pinned_count: previous
                .as_ref()
                .and_then(|previous| previous.crm_pinned_count),
            drift_delta: previous.as_ref().and_then(|previous| previous.drift_delta),
            last_poll: Some(now),
            last_ok: previous.as_ref().and_then(|previous| previous.last_ok),
            consecutive_failures: previous
                .as_ref()
                .map_or(0, |previous| previous.consecutive_failures),
            adapter_id: previous
                .as_ref()
                .and_then(|previous| previous.adapter_id.clone()),
            not_polled_reason: None,
        };

        if outcome.crm_pinned_count.is_some() {
            status.crm_pinned_count = outcome.crm_pinned_count;
        }

        // Cleanup only: the alert path is retired, but an item left in the
        // in-memory store by an older build must not outlive this sweep.
        clear_stale_alert(&status.node_id);

        match outcome.result {
            SweepResult::Observed => {
                status.last_ok = Some(now);
                status.consecutive_failures = 0;
                status.capacity_mbps = outcome.capacity_mbps;
                status.download_capacity_mbps = outcome.download_capacity_mbps;
                status.upload_capacity_mbps = outcome.upload_capacity_mbps;
                status.capacity_source = outcome.capacity_source.clone();
                status.station_count = outcome.station_count;
                status.drift_delta = status
                    .station_count
                    .zip(status.crm_pinned_count)
                    .map(|(observed, pinned)| observed as i64 - pinned as i64);
                if outcome.adapter_id.is_some() {
                    status.adapter_id = outcome.adapter_id.clone();
                }
            }
            SweepResult::Failed => {
                // Page-only: count the miss for the row; raise nothing.
                status.consecutive_failures = status.consecutive_failures.saturating_add(1);
            }
            SweepResult::NotPolled(reason) => {
                status.not_polled_reason = Some(reason);
                status.consecutive_failures = 0;
                status.last_poll = None;
            }
        }

        next.insert(status.node_id.clone(), status);
    }
    // A device that leaves the compiled topology ends its episode with it; an
    // orphaned urgent item would otherwise outlive the device by its TTL.
    for node_id in std::mem::take(&mut store.devices).into_keys() {
        clear_stale_alert(&node_id);
    }
    store.devices = next;
}

/// Clears a legacy `AP_POLL_FAILED` urgent item for one node. Never raises.
fn clear_stale_alert(node_id: &str) {
    let cleared = urgent::clear_by_identity(AP_POLL_FAILED_CODE, node_id);
    if cleared > 0 {
        debug!(
            target: "ap_polling",
            "cleared {cleared} stale AP_POLL_FAILED item(s) for node {node_id}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::urgent::test_lock as urgent_test_lock;
    use lqos_bus::{UrgentSeverity, UrgentSource};
    use lqos_config::{ApPollingConfig, Config};

    fn config(enabled: bool) -> Config {
        Config {
            ap_polling: ApPollingConfig {
                enabled,
                interval_s: 30,
                failures_before_alert: 3,
                ..Default::default()
            },
            ..Config::default()
        }
    }

    fn reset() {
        *STORE.lock() = None;
        urgent::clear_all();
    }

    fn device(node_id: &str, result: SweepResult) -> SweepOutcome {
        let observed = matches!(result, SweepResult::Observed);
        SweepOutcome {
            node_id: node_id.to_string(),
            model: Some("ePMP 4500L".to_string()),
            mgmt_ip: Some("100.124.6.121".parse().expect("test IP")),
            adapter_id: observed.then(|| "cambium_epmp".to_string()),
            result,
            capacity_mbps: observed.then_some(192.5),
            download_capacity_mbps: observed.then_some(192.5),
            upload_capacity_mbps: observed.then_some(192.5),
            capacity_source: observed.then(|| "per_sm_rate".to_string()),
            station_count: observed.then_some(3),
            crm_pinned_count: observed.then_some(2),
        }
    }

    fn alerts() -> Vec<lqos_bus::UrgentIssue> {
        urgent::list()
            .into_iter()
            .filter(|issue| issue.code == AP_POLL_FAILED_CODE)
            .collect()
    }

    fn legacy_alert(node_id: &str) {
        urgent::submit(
            UrgentSource::System,
            UrgentSeverity::Warning,
            AP_POLL_FAILED_CODE.to_string(),
            format!("AP_POLL_FAILED: node {node_id}"),
            Some(format!("node_id={node_id}")),
            Some(node_id.to_string()),
        );
    }

    #[test]
    fn not_polled_devices_carry_a_reason_and_raise_no_alert() {
        let _urgent = urgent_test_lock();
        let _store = test_lock();
        reset();
        init(&config(true));
        legacy_alert("node-ap-1");

        apply_sweep(
            &[device(
                "node-ap-1",
                SweepResult::NotPolled(NotPolledReason::IntegrationCapacity),
            )],
            30,
            3,
        );

        let snapshot = snapshot().expect("store exists");
        let row = &snapshot.devices[0];
        assert_eq!(
            row.state(),
            DeviceState::NotPolled(NotPolledReason::IntegrationCapacity)
        );
        assert_eq!(row.state().as_str(), "not_polled");
        assert_eq!(
            row.not_polled_reason.map(NotPolledReason::as_str),
            Some("integration_capacity")
        );
        assert_eq!(row.last_poll, None, "no poll was attempted");
        assert_eq!(row.consecutive_failures, 0);
        assert!(
            alerts().is_empty(),
            "the legacy item was cleared and nothing new was raised"
        );

        reset();
    }

    #[test]
    fn failures_stay_page_only_and_reset_on_success() {
        let _urgent = urgent_test_lock();
        let _store = test_lock();
        reset();
        init(&config(true));

        for _ in 0..10 {
            apply_sweep(&[device("node-ap-1", SweepResult::Failed)], 30, 3);
        }
        let row = &snapshot().expect("store exists").devices[0];
        assert_eq!(row.state(), DeviceState::Failing);
        assert_eq!(row.consecutive_failures, 10);
        assert!(alerts().is_empty(), "a failing poll raises no urgent item");

        apply_sweep(&[device("node-ap-1", SweepResult::Observed)], 30, 3);
        let row = &snapshot().expect("store exists").devices[0];
        assert_eq!(row.state(), DeviceState::Ok);
        assert_eq!(row.consecutive_failures, 0);
        assert_eq!(row.last_ok, Some(row.last_poll.expect("a poll ran")));
        assert_eq!(row.capacity_mbps, Some(192.5));
        assert_eq!(row.station_count, Some(3));
        assert_eq!(row.crm_pinned_count, Some(2));
        assert_eq!(row.drift_delta, Some(1), "3 observed - 2 pinned");

        reset();
    }

    #[test]
    fn a_failing_device_keeps_its_last_good_payload_and_last_ok() {
        let _urgent = urgent_test_lock();
        let _store = test_lock();
        reset();
        init(&config(true));

        apply_sweep(&[device("node-ap-1", SweepResult::Observed)], 30, 3);
        let observed_at = snapshot().expect("store exists").devices[0]
            .last_ok
            .expect("a good poll records last_ok");

        apply_sweep(&[device("node-ap-1", SweepResult::Failed)], 30, 3);
        let row = &snapshot().expect("store exists").devices[0];
        assert_eq!(row.state(), DeviceState::Failing);
        assert_eq!(row.last_ok, Some(observed_at));
        assert_eq!(row.capacity_mbps, Some(192.5));
        assert_eq!(row.adapter_id.as_deref(), Some("cambium_epmp"));
        assert_eq!(row.station_count, Some(3));
        assert_eq!(row.crm_pinned_count, Some(2));
        assert_eq!(
            row.drift_delta,
            Some(1),
            "the stale payload keeps its last live drift"
        );

        reset();
    }

    #[test]
    fn the_failure_threshold_is_retained_but_no_longer_raises() {
        let _urgent = urgent_test_lock();
        let _store = test_lock();
        reset();
        init(&config(true));

        apply_sweep(&[device("node-ap-1", SweepResult::Failed)], 30, 0);
        assert!(alerts().is_empty());
        assert_eq!(snapshot().expect("store exists").failures_before_alert, 1);

        reset();
    }

    #[test]
    fn removed_devices_leave_the_store_and_clear_a_legacy_alert() {
        let _urgent = urgent_test_lock();
        let _store = test_lock();
        reset();
        init(&config(false));
        assert_eq!(
            snapshot().expect("store exists").service,
            ServiceState::Disabled
        );

        init(&config(true));
        mark_running();
        apply_sweep(
            &[
                device("node-ap-1", SweepResult::Observed),
                device("node-ap-2", SweepResult::Observed),
            ],
            30,
            3,
        );
        assert_eq!(snapshot().expect("store exists").devices.len(), 2);

        legacy_alert("node-ap-2");
        assert_eq!(alerts().len(), 1);

        // node-ap-2 leaves the topology: its episode closes with it.
        apply_sweep(&[device("node-ap-1", SweepResult::Observed)], 30, 3);
        assert!(alerts().is_empty());
        let latest = snapshot().expect("store exists");
        assert_eq!(latest.devices.len(), 1);
        assert_eq!(latest.devices[0].node_id, "node-ap-1");
        assert_eq!(latest.service, ServiceState::Running);

        mark_stopped();
        assert_eq!(
            snapshot().expect("store exists").service,
            ServiceState::Stopped
        );
        mark_disabled();
        assert_eq!(
            snapshot().expect("store exists").service,
            ServiceState::Disabled
        );

        reset();
        assert!(snapshot().is_none());
    }

    #[test]
    fn every_not_polled_reason_has_a_stable_token() {
        for (reason, token) in [
            (
                NotPolledReason::IntegrationCapacity,
                "integration_capacity",
            ),
            (NotPolledReason::NoManagementIp, "no_management_ip"),
            (NotPolledReason::UnsupportedModel, "unsupported_model"),
            (NotPolledReason::Snmpv3Unsupported, "snmpv3_unsupported"),
            (NotPolledReason::PollingOff, "polling_off"),
        ] {
            assert_eq!(reason.as_str(), token);
            assert_eq!(DeviceState::NotPolled(reason).as_str(), "not_polled");
        }
    }

    #[test]
    fn the_snapshot_is_ordered_by_node_id() {
        let _urgent = urgent_test_lock();
        let _store = test_lock();
        reset();
        init(&config(true));

        apply_sweep(
            &[
                device("node-z", SweepResult::Observed),
                device("node-a", SweepResult::Failed),
                device("node-m", SweepResult::Observed),
            ],
            30,
            3,
        );
        let ids: Vec<String> = snapshot()
            .expect("store exists")
            .devices
            .into_iter()
            .map(|row| row.node_id)
            .collect();
        assert_eq!(ids, vec!["node-a", "node-m", "node-z"]);

        reset();
    }
}
