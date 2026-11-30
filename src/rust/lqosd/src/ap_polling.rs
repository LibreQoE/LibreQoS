//! AP polling seam: a disabled-by-default background task that reads the
//! compiled topology's typed `DeviceRef`s, polls through a pluggable
//! [`Poller`], and publishes a generation-stamped `ap_observations.json`.
//!
//! Step 3 wires the vendored dudarchy engine; test builds use a
//! no-observation stub to exercise the disabled/fail-open paths.
//! The task is never on the import path and is only spawned when
//! `[ap_polling].enabled` is true.

use crate::ap_poller_engine::DudarchyPoller;
use crate::ap_polling_state::{self, NotPolledReason, SweepOutcome, SweepResult};
use futures_util::stream::{self, StreamExt};
use lqos_config::{
    ApPollingMode, Config, DeviceRef, TOPOLOGY_ATTACHMENT_AUTO_ID, TopologyAttachmentRateSource,
    TopologyCanonicalStateFile, topology_dataplane_transaction_path,
};
use lqos_topology_compile::ap_supplement::AP_SUPPLEMENT_REPORT_FILENAME;
use lqos_utils::unix_time::unix_now;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Name of the generation-stamped observation file, written beside
/// `dataplane_transaction.json` in the state directory.
pub const AP_OBSERVATIONS_FILENAME: &str = "ap_observations.json";

/// Current observation-file schema version.
pub const AP_OBSERVATIONS_SCHEMA_VERSION: u32 = 1;

/// Upper bound on in-flight per-device polls in one sweep.
const MAX_CONCURRENT_POLLS: usize = 32;

/// The future returned by [`Poller::poll_device`].
pub type PollFuture<'a> = Pin<Box<dyn Future<Output = PollOutcome> + Send + 'a>>;

/// One device's polling result, classified so the status surface can tell a
/// deliberate skip from a real failure.
#[derive(Clone, Debug, PartialEq)]
pub enum PollOutcome {
    /// The poll produced an observation.
    Observed(DeviceObservation),
    /// The device was not pollable; the poller did not attempt it.
    NotPollable(NotPolledReason),
    /// A poll was attempted and produced no observation (timeout or no answer).
    Failed,
}

/// Per-device inputs the poller needs besides the `DeviceRef` and timeout.
///
/// `config` is the sweep's reloaded config (credentials/version/factors);
/// `crm_rate_mbps` is the node's rate from the compiled canonical topology,
/// when one exists. It is `Option` because a node may have no CRM rate.
#[derive(Clone, Copy)]
pub struct PollContext<'a> {
    /// The sweep's configuration.
    pub config: &'a Config,
    /// The compiled topology's rate for this node, when one exists.
    pub crm_rate_mbps: Option<f64>,
}

/// One successful device observation.
///
/// `fields` is a JSON object supplied by the engine and flattened into the
/// per-device record. The writer adds `sequence`, `observed_at`, and
/// `mgmt_ip` around it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DeviceObservation {
    /// Unix timestamp of the observation.
    pub observed_at: u64,
    /// Engine-specific observation fields (must serialize as an object).
    #[serde(flatten)]
    pub fields: serde_json::Value,
}

/// The polling seam. Step 3 implements this with the vendored dudarchy engine.
pub trait Poller: Send + Sync {
    /// Poll one device with the configured per-device timeout.
    ///
    /// [`PollOutcome::NotPollable`] means the device was deliberately skipped
    /// (no management IP, unsupported model/adapter, or unsupported SNMP
    /// version); [`PollOutcome::Failed`] means a poll was attempted and
    /// produced no observation. Neither is fatal. The caller also enforces
    /// `timeout`, so an implementation that ignores the parameter still cannot
    /// hang a sweep.
    fn poll_device<'a>(
        &'a self,
        device: &'a DeviceRef,
        timeout: Duration,
        context: PollContext<'a>,
    ) -> PollFuture<'a>;
}

/// The test stub: every device yields no observation.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NullPoller;

#[cfg(test)]
impl Poller for NullPoller {
    fn poll_device<'a>(
        &'a self,
        _device: &'a DeviceRef,
        _timeout: Duration,
        _context: PollContext<'a>,
    ) -> PollFuture<'a> {
        Box::pin(async { PollOutcome::Failed })
    }
}

/// One persisted device record.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ApDeviceRecord {
    /// Per-node monotonic sequence. Starts at 0; persistence is a later step.
    pub sequence: u64,
    /// Unix timestamp of the observation.
    pub observed_at: u64,
    /// Management address from the DeviceRef, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mgmt_ip: Option<IpAddr>,
    /// Engine-specific observation fields.
    #[serde(flatten)]
    pub fields: serde_json::Value,
}

/// The complete `ap_observations.json` document.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ApObservationsFile {
    /// Schema version for compatibility checks.
    pub schema_version: u32,
    /// Compiled-topology generation this sweep was taken against.
    pub topology_generation: String,
    /// Unix timestamp when the file was written.
    pub written_at: u64,
    /// Observations keyed by the integration-minted node id.
    pub devices: BTreeMap<String, ApDeviceRecord>,
}

/// Errors from one sweep's output.
#[derive(Debug, Error)]
pub enum ApPollingError {
    /// Reading or writing the observation file failed.
    #[error("Unable to access ap_observations.json: {0}")]
    Io(#[from] std::io::Error),
    /// Serializing the observation file failed.
    #[error("Unable to serialize ap_observations.json: {0}")]
    Json(#[from] serde_json::Error),
}

/// Result of one polling sweep.
#[derive(Clone, Debug, PartialEq)]
pub enum PassOutcome {
    /// The file was written.
    Written {
        /// Path written.
        path: PathBuf,
        /// Number of observed devices in the file.
        device_count: usize,
        /// Devices that produced no observation this sweep (a failed poll or a
        /// deliberate skip); counted, never fatal.
        skipped_count: usize,
        /// Per-device status for the read-only API. The task publishes this
        /// after the write; it is not persisted.
        outcomes: Vec<SweepOutcome>,
    },
    /// No compiled-topology generation was available; nothing was written.
    SkippedNoGeneration,
    /// The canonical topology could not be read; nothing was written.
    SkippedNoTopology,
}

/// In-memory per-node sequence state.
///
/// TODO(step 3): persist this with the last-known-good store so a process
/// restart continues at `last_sequence + 1`. Until then a restart resets to 0.
#[derive(Debug, Default)]
struct SequenceStore {
    next: HashMap<String, u64>,
}

impl SequenceStore {
    fn next_sequence(&mut self, node_id: &str) -> u64 {
        let next = self.next.entry(node_id.to_string()).or_insert(0);
        let sequence = *next;
        *next = next.saturating_add(1);
        sequence
    }
}

/// Handle to the running AP polling task.
///
/// The owner keeps this handle for its lifetime; dropping it wakes and
/// cancels the loop. Tests exercise explicit abort/shutdown.
pub struct ApPollingTask {
    stop: watch::Sender<bool>,
    join: Option<JoinHandle<()>>,
}

// Test-only lifecycle surface; the shipped path relies on Drop.
#[cfg(test)]
impl ApPollingTask {
    /// Cancel the task without waiting.
    pub fn abort(&self) {
        if let Some(join) = &self.join {
            join.abort();
        }
    }

    /// Cancel the task and await its termination.
    pub async fn abort_and_wait(mut self) {
        self.abort();
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }

    /// Ask the task to stop and await its clean termination.
    pub async fn shutdown(mut self) -> Result<(), tokio::task::JoinError> {
        let _ = self.stop.send(true);
        match self.join.take() {
            Some(join) => join.await,
            None => Ok(()),
        }
    }
}

impl Drop for ApPollingTask {
    fn drop(&mut self) {
        // A dropped handle never leaves an orphan: wake the loop and cancel.
        let _ = self.stop.send(true);
        if let Some(join) = &self.join {
            join.abort();
        }
    }
}

/// Starts the AP poller only when `[ap_polling].enabled` is true.
///
/// Disabled is the default and returns `None` without spawning anything.
/// The running task re-reads the config each sweep, so a reload that disables
/// the section or changes the interval/timeout takes effect without a restart.
pub fn start_configured_ap_polling(config: Arc<Config>) -> Option<ApPollingTask> {
    if !config.ap_polling.enabled {
        ap_polling_state::mark_disabled();
        return None;
    }
    info!(
        "AP polling task starting (interval {}s, timeout {}ms)",
        config.ap_polling.interval_s, config.ap_polling.snmp_timeout_ms
    );
    Some(start_ap_polling_with_source(
        ConfigSource::Reload,
        Arc::new(DudarchyPoller::new()),
    ))
}

/// Starts the AP poller with an explicit [`Poller`] implementation.
#[cfg(test)]
pub fn start_ap_polling(config: Arc<Config>, poller: Arc<dyn Poller>) -> ApPollingTask {
    start_ap_polling_with_source(ConfigSource::Fixed(config), poller)
}

fn start_ap_polling_with_source(source: ConfigSource, poller: Arc<dyn Poller>) -> ApPollingTask {
    let (stop, stop_rx) = watch::channel(false);
    let join = tokio::spawn(run_loop(source, poller, stop_rx));
    ApPollingTask {
        stop,
        join: Some(join),
    }
}

enum ConfigSource {
    #[cfg(test)]
    Fixed(Arc<Config>),
    Reload,
}

impl ConfigSource {
    fn load(&self) -> Option<Arc<Config>> {
        match self {
            #[cfg(test)]
            Self::Fixed(config) => Some(config.clone()),
            Self::Reload => match lqos_config::load_config() {
                Ok(config) => Some(config),
                Err(err) => {
                    warn!("AP polling stopped: unable to reload config: {err}");
                    None
                }
            },
        }
    }
}

async fn run_loop(source: ConfigSource, poller: Arc<dyn Poller>, mut stop: watch::Receiver<bool>) {
    let mut sequences = SequenceStore::default();
    ap_polling_state::mark_running();
    loop {
        if *stop.borrow() {
            break;
        }
        let Some(config) = source.load() else {
            break;
        };
        if !config.ap_polling.enabled {
            info!("AP polling task stopped: [ap_polling].enabled is false");
            ap_polling_state::mark_disabled();
            break;
        }
        match run_poll_pass(config.as_ref(), poller.clone(), &mut sequences).await {
            Ok(PassOutcome::Written {
                path,
                device_count,
                skipped_count,
                outcomes,
            }) => {
                ap_polling_state::apply_sweep(
                    &outcomes,
                    config.ap_polling.interval_s,
                    config.ap_polling.failures_before_alert,
                );
                debug!(
                    "AP polling wrote {} observation(s) to {}; {} device(s) skipped",
                    device_count,
                    path.display(),
                    skipped_count
                );
            }
            Ok(PassOutcome::SkippedNoGeneration) => {
                debug!("AP polling skipped: compiled-topology generation unavailable")
            }
            Ok(PassOutcome::SkippedNoTopology) => {
                debug!("AP polling skipped: canonical topology unavailable")
            }
            Err(err) => warn!("AP polling sweep failed: {err}"),
        }

        let base = Duration::from_secs(config.ap_polling.interval_s.max(1));
        let delay = jittered_interval(base);
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }
    ap_polling_state::mark_stopped();
    info!("AP polling task stopped");
}

async fn run_poll_pass(
    config: &Config,
    poller: Arc<dyn Poller>,
    sequences: &mut SequenceStore,
) -> Result<PassOutcome, ApPollingError> {
    let Some(generation) = load_topology_generation(config) else {
        return Ok(PassOutcome::SkippedNoGeneration);
    };
    let canonical = match TopologyCanonicalStateFile::load(config) {
        Ok(canonical) => canonical,
        Err(err) => {
            warn!("AP polling skipped: unable to read canonical topology: {err}");
            return Ok(PassOutcome::SkippedNoTopology);
        }
    };

    let timeout = Duration::from_millis(config.ap_polling.snmp_timeout_ms);
    // `snmp_timeout_ms` is the per-PDU timeout (so unreachable IPs still fail
    // fast on sysObjectID); give the full multi-table device walk a 10s floor
    // so slower radios (e.g. Cambium ePMP station walks) aren't aborted mid-walk.
    let device_timeout = timeout.max(Duration::from_secs(10));
    let crm_rates = canonical_crm_rates(&canonical);
    let integration_default = canonical_integration_defaults(&canonical);
    let mut crm_supplied = supplement_crm_supplied(config);
    crm_supplied.extend(canonical_crm_supplied(&canonical));
    let mut poll_targets = canonical.device_refs();
    let existing_ids: HashSet<String> = poll_targets.iter().map(|d| d.node_id.clone()).collect();
    let (attachment_refs, dynamic_attachments) =
        attachment_poll_targets(&canonical, &existing_ids);
    poll_targets.extend(attachment_refs);
    crm_supplied.extend(dynamic_attachments);
    let results: Vec<(DeviceRef, PollOutcome)> = stream::iter(poll_targets)
        .map(|device| {
            let poller = poller.clone();
            let crm_rate_mbps = crm_rates.get(&device.node_id).copied();
            let reason = pre_poll_reason(&device, config, &crm_supplied, &integration_default);
            async move {
                let Some(reason) = reason else {
                    let context = PollContext {
                        config,
                        crm_rate_mbps,
                    };
                    let outcome = tokio::time::timeout(
                        device_timeout,
                        poller.poll_device(&device, timeout, context),
                    )
                    .await
                    .unwrap_or(PollOutcome::Failed);
                    return (device, outcome);
                };
                (device, PollOutcome::NotPollable(reason))
            }
        })
        .buffer_unordered(MAX_CONCURRENT_POLLS)
        .collect()
        .await;

    // Per-device outcomes feed the read-only API. Nothing here touches shaping:
    // a failed poll is a diagnostic fact, not a scheduling input.
    let pins = supplement_pins(config);
    let mut devices = BTreeMap::new();
    let mut outcomes = Vec::with_capacity(results.len());
    let mut skipped_count = 0;
    for (device, outcome) in results {
        let node_id = device.node_id.trim();
        let crm_pinned_count = pins.get(node_id).copied();
        match &outcome {
            PollOutcome::Observed(observation) => {
                if node_id.is_empty() {
                    continue;
                }
                outcomes.push(sweep_outcome(
                    &device,
                    SweepResult::Observed,
                    Some(observation),
                    crm_pinned_count,
                ));
                let sequence = sequences.next_sequence(node_id);
                devices.insert(
                    node_id.to_string(),
                    ApDeviceRecord {
                        sequence,
                        observed_at: observation.observed_at,
                        mgmt_ip: device.mgmt_ip,
                        fields: observation.fields.clone(),
                    },
                );
            }
            PollOutcome::Failed => {
                skipped_count += 1;
                if !node_id.is_empty() {
                    outcomes.push(sweep_outcome(
                        &device,
                        SweepResult::Failed,
                        None,
                        crm_pinned_count,
                    ));
                }
            }
            PollOutcome::NotPollable(reason) => {
                skipped_count += 1;
                if !node_id.is_empty() {
                    outcomes.push(sweep_outcome(
                        &device,
                        SweepResult::NotPolled(*reason),
                        None,
                        crm_pinned_count,
                    ));
                }
            }
        }
    }

    let file = ApObservationsFile {
        schema_version: AP_OBSERVATIONS_SCHEMA_VERSION,
        topology_generation: generation,
        written_at: unix_now().unwrap_or(0),
        devices,
    };
    let device_count = file.devices.len();
    let path = write_ap_observations(config, &file)?;
    Ok(PassOutcome::Written {
        path,
        device_count,
        skipped_count,
        outcomes,
    })
}

/// The per-device row the API store consumes. Absent observation fields are
/// `None`, never zeroed.
fn sweep_outcome(
    device: &DeviceRef,
    result: SweepResult,
    observation: Option<&DeviceObservation>,
    crm_pinned_count: Option<u64>,
) -> SweepOutcome {
    let field = |name: &str| observation.and_then(|observation| observation.fields.get(name));
    SweepOutcome {
        node_id: device.node_id.trim().to_string(),
        model: device.model.clone(),
        mgmt_ip: device.mgmt_ip,
        adapter_id: field("adapter_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        result,
        capacity_mbps: field("capacity_mbps").and_then(serde_json::Value::as_f64),
        download_capacity_mbps: field("download_capacity_mbps").and_then(serde_json::Value::as_f64),
        upload_capacity_mbps: field("upload_capacity_mbps").and_then(serde_json::Value::as_f64),
        capacity_source: field("capacity_source")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        station_count: field("station_count").and_then(serde_json::Value::as_u64),
        crm_pinned_count,
    }
}

/// Eligibility computed before any SNMP work.
///
/// Precedence: a capacity the operator/CRM already supplies wins (why poll a
/// value we will not use), then the hard pollability limits. An
/// integration-*default* rate is deliberately NOT a skip: the polled capacity
/// must fill it (lqos-74t.209), so `integration_default` subtracts that node
/// from the supplied set.
fn pre_poll_reason(
    device: &DeviceRef,
    config: &Config,
    crm_supplied: &HashSet<String>,
    integration_default: &HashSet<String>,
) -> Option<NotPolledReason> {
    let node_id = device.node_id.trim();
    let mode = config
        .ap_polling
        .device_polling_mode
        .get(node_id)
        .copied()
        .unwrap_or_default();
    if mode == ApPollingMode::Off {
        Some(NotPolledReason::PollingOff)
    } else if device.mgmt_ip.is_none() {
        Some(NotPolledReason::NoManagementIp)
    } else if config.ap_polling.snmp_version == 3 {
        Some(NotPolledReason::Snmpv3Unsupported)
    } else if mode == ApPollingMode::Auto
        && crm_supplied.contains(node_id)
        && !integration_default.contains(node_id)
    {
        Some(NotPolledReason::IntegrationCapacity)
    } else {
        None
    }
}

/// The compiled topology's per-node pin counts from the last supplement
/// report. A missing or malformed report leaves every count unknown (`None`),
/// never zero: the page must say "unknown", not "nothing is pinned".
fn supplement_pins(config: &Config) -> HashMap<String, u64> {
    let path = config.shaping_state_file_path(AP_SUPPLEMENT_REPORT_FILENAME);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(report) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return HashMap::new();
    };
    report
        .get("station_inventory")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let node_id = entry.get("node_id")?.as_str()?.trim();
                    if node_id.is_empty() {
                        return None;
                    }
                    let pinned = entry.get("crm_pinned_count")?.as_u64()?;
                    Some((node_id.to_string(), pinned))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Node ids whose measured capacity the supplement report ignored because an
/// operator/CRM rate already supplied it (`decision: ignored_crm_rate`).
/// Only that decision skips polling: an integration-default rate is a `used`
/// decision (`used_replaced_integration_default`) and must still be filled.
fn supplement_crm_supplied(config: &Config) -> HashSet<String> {
    let path = config.shaping_state_file_path(AP_SUPPLEMENT_REPORT_FILENAME);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashSet::new();
    };
    let Ok(report) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return HashSet::new();
    };
    report
        .get("capacity_ignored")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    if entry.get("decision")?.as_str()? != "ignored_crm_rate" {
                        return None;
                    }
                    let node_id = entry.get("node_id")?.as_str()?.trim();
                    (!node_id.is_empty()).then(|| node_id.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Node ids whose canonical topology already supplies a non-default CRM or
/// operator capacity (e.g. UISP dynamic AP rates). In `Auto` mode these nodes
/// are skipped before any SNMP work, without waiting for a prior SNMP poll and
/// supplement pass to record `ignored_crm_rate`.
fn canonical_crm_supplied(canonical: &TopologyCanonicalStateFile) -> HashSet<String> {
    canonical
        .nodes
        .iter()
        .filter(|node| !node.rate_input.integration_default)
        .filter(|node| {
            let positive = |rate: Option<u64>| rate.is_some_and(|value| value > 0);
            positive(node.rate_input.intrinsic_download_mbps)
                || positive(node.rate_input.intrinsic_upload_mbps)
                || positive(node.rate_input.legacy_imported_download_mbps)
                || positive(node.rate_input.legacy_imported_upload_mbps)
        })
        .map(|node| node.node_id.trim().to_string())
        .filter(|node_id| !node_id.is_empty())
        .collect()
}

/// Node ids whose canonical rate is an integration-filled default
/// (lqos-74t.209). Such a node is polled even when a supplement report still
/// names an old `ignored_crm_rate` decision for it.
fn canonical_integration_defaults(canonical: &TopologyCanonicalStateFile) -> HashSet<String> {
    canonical
        .nodes
        .iter()
        .filter(|node| node.rate_input.integration_default)
        .map(|node| node.node_id.clone())
        .collect()
}

/// The compiled topology's per-node rate, when one exists. The poller passes
/// it to the 3c capacity path as the CRM rate; the supplement still owns the
/// precedence (operator pin > CRM rate > polled capacity).
/// Builds poll targets for site backhaul attachments that carry a management/probe
/// IP (`local_probe_ip`) and are not already in `canonical.device_refs()`.
/// Returns `(attachment_refs, dynamic_attachment_ids)` where dynamic-integration
/// attachments (e.g. UISP WavePro) are marked CRM-supplied so `Auto` mode skips
/// SNMP polling them while static backhauls (e.g. Racom 11GHz, Aviat 80GHz) are polled.
fn attachment_poll_targets(
    canonical: &TopologyCanonicalStateFile,
    existing_ids: &HashSet<String>,
) -> (Vec<DeviceRef>, HashSet<String>) {
    let mut refs = Vec::new();
    let mut dynamic_ids = HashSet::new();
    let mut seen = HashSet::new();
    for node in &canonical.nodes {
        for parent in &node.allowed_parents {
            for option in &parent.attachment_options {
                let id = option.attachment_id.trim();
                if id.is_empty()
                    || id == TOPOLOGY_ATTACHMENT_AUTO_ID
                    || existing_ids.contains(id)
                    || !seen.insert(id.to_string())
                {
                    continue;
                }
                let mgmt_ip = option
                    .local_probe_ip
                    .as_deref()
                    .map(|raw| raw.split('/').next().unwrap_or(raw).trim())
                    .and_then(|ip| ip.parse::<IpAddr>().ok());
                let Some(mgmt_ip) = mgmt_ip else {
                    continue;
                };
                if option.rate_source == TopologyAttachmentRateSource::DynamicIntegration {
                    dynamic_ids.insert(id.to_string());
                }
                refs.push(DeviceRef {
                    node_id: id.to_string(),
                    mgmt_ip: Some(mgmt_ip),
                    vendor_hint: None,
                    model: None,
                    family_hint: None,
                });
            }
        }
    }
    (refs, dynamic_ids)
}

fn canonical_crm_rates(canonical: &TopologyCanonicalStateFile) -> HashMap<String, f64> {
    canonical
        .nodes
        .iter()
        .filter_map(|node| {
            let rate = node
                .rate_input
                .intrinsic_download_mbps
                .or(node.rate_input.legacy_imported_download_mbps)
                .filter(|rate| *rate > 0)?;
            Some((node.node_id.clone(), rate as f64))
        })
        .collect()
}

/// Returns the observation file path (`<state>/shaping/ap_observations.json`,
/// beside `dataplane_transaction.json`).
pub fn ap_observations_path(config: &Config) -> PathBuf {
    config.shaping_state_file_path(AP_OBSERVATIONS_FILENAME)
}

fn load_topology_generation(config: &Config) -> Option<String> {
    let path = topology_dataplane_transaction_path(config);
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let generation = value.get("generation")?.as_str()?.trim();
    if generation.is_empty() {
        None
    } else {
        Some(generation.to_string())
    }
}

fn write_ap_observations(
    config: &Config,
    file: &ApObservationsFile,
) -> Result<PathBuf, ApPollingError> {
    let path = ap_observations_path(config);
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::other("ap_observations.json has no parent state directory")
    })?;
    std::fs::create_dir_all(parent)?;
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(file)?;
    std::fs::write(&tmp, bytes)?;
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(path)
}

fn jittered_interval(base: Duration) -> Duration {
    // +/-10% jitter. `rand::random` is used as a value, so no !Send RNG is
    // held across an await.
    let factor = 0.9 + rand::random::<f64>() * 0.2;
    base.mul_f64(factor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lqos_config::TOPOLOGY_CANONICAL_STATE_FILENAME;
    use serde_json::json;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "lqosd-ap-polling-{label}-{}-{stamp}",
            std::process::id()
        ))
    }

    fn test_config(root: &Path) -> Config {
        Config {
            lqos_directory: root.display().to_string(),
            state_directory: Some(root.display().to_string()),
            ap_polling: lqos_config::ApPollingConfig {
                enabled: true,
                interval_s: 3600,
                snmp_timeout_ms: 50,
                ..Default::default()
            },
            ..Config::default()
        }
    }

    fn write_compiled_topology(config: &Config, generation: &str) {
        write_topology(config, generation, json!([]), json!({
            "node_id": "node-ap-1",
            "mgmt_ip": "192.0.2.10"
        }));
    }

    fn write_topology(
        config: &Config,
        generation: &str,
        nodes: serde_json::Value,
        device_ref: serde_json::Value,
    ) {
        let topology_dir = config.resolved_state_directory().join("topology");
        std::fs::create_dir_all(&topology_dir).expect("topology directory creates");
        let node_id = device_ref
            .get("node_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("node-ap-1");
        let canonical = json!({
            "schema_version": 2,
            "source": "test",
            "nodes": nodes,
            "compatibility_network_json": {
                "AP": {
                    "id": node_id,
                    "device_ref": device_ref,
                    "children": {}
                }
            }
        });
        std::fs::write(
            config.topology_state_file_path(TOPOLOGY_CANONICAL_STATE_FILENAME),
            serde_json::to_vec(&canonical).expect("canonical state serializes"),
        )
        .expect("canonical state writes");

        let transaction_path = topology_dataplane_transaction_path(config);
        std::fs::create_dir_all(
            transaction_path
                .parent()
                .expect("transaction path has a parent"),
        )
        .expect("shaping directory creates");
        let transaction = json!({
            "generation": generation,
            "inner_ops": [],
            "leaf_ops": [],
            "mapping_ops": []
        });
        std::fs::write(
            transaction_path,
            serde_json::to_vec(&transaction).expect("transaction serializes"),
        )
        .expect("transaction writes");
    }

    fn write_supplement(config: &Config, ignored: serde_json::Value) {
        let path = config.shaping_state_file_path(AP_SUPPLEMENT_REPORT_FILENAME);
        std::fs::create_dir_all(path.parent().expect("report parent")).expect("state dir");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "capacity_ignored": ignored,
                "station_inventory": []
            }))
            .expect("report serializes"),
        )
        .expect("report writes");
    }

    /// A poller that must never be reached: the eligibility tests assert the
    /// outcome is `NotPolled`, so a call would surface as `Failed` and fail them.
    struct UnusedPoller;

    impl Poller for UnusedPoller {
        fn poll_device<'a>(
            &'a self,
            _device: &'a DeviceRef,
            _timeout: Duration,
            _context: PollContext<'a>,
        ) -> PollFuture<'a> {
            Box::pin(async { PollOutcome::Failed })
        }
    }

    struct FixedPoller;

    impl Poller for FixedPoller {
        fn poll_device<'a>(
            &'a self,
            _device: &'a DeviceRef,
            _timeout: Duration,
            _context: PollContext<'a>,
        ) -> PollFuture<'a> {
            Box::pin(async {
                PollOutcome::Observed(DeviceObservation {
                    observed_at: 42,
                    fields: json!({ "ap": "ok" }),
                })
            })
        }
    }

    fn read_observations(path: &Path) -> ApObservationsFile {
        let raw = std::fs::read_to_string(path).expect("observation file reads");
        serde_json::from_str(&raw).expect("observation file parses")
    }

    #[tokio::test]
    async fn disabled_config_starts_no_task_and_writes_no_file() {
        let root = temp_root("disabled");
        let mut config = test_config(&root);
        config.ap_polling.enabled = false;

        assert!(start_configured_ap_polling(Arc::new(config.clone())).is_none());
        assert!(!ap_observations_path(&config).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn enabled_null_poller_writes_schema_and_generation() {
        let root = temp_root("null");
        let config = test_config(&root);
        write_compiled_topology(&config, "gen-1");

        let mut sequences = SequenceStore::default();
        let outcome = run_poll_pass(&config, Arc::new(NullPoller), &mut sequences)
            .await
            .expect("null sweep writes");
        let PassOutcome::Written {
            path,
            device_count,
            skipped_count,
            ..
        } = outcome
        else {
            panic!("expected a written observation file, got {outcome:?}");
        };
        assert_eq!(device_count, 0);
        assert_eq!(skipped_count, 1);

        let file = read_observations(&path);
        assert_eq!(file.schema_version, AP_OBSERVATIONS_SCHEMA_VERSION);
        assert_eq!(file.topology_generation, "gen-1");
        assert!(file.written_at > 0);
        assert!(file.devices.is_empty());
        assert!(!path.with_extension("json.tmp").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn observed_device_carries_node_id_mgmt_ip_and_monotonic_sequence() {
        let root = temp_root("sequence");
        let config = test_config(&root);
        write_compiled_topology(&config, "gen-2");

        let mut sequences = SequenceStore::default();
        run_poll_pass(&config, Arc::new(FixedPoller), &mut sequences)
            .await
            .expect("first sweep writes");
        let first = read_observations(&ap_observations_path(&config));
        let record = first.devices.get("node-ap-1").expect("node is observed");
        assert_eq!(record.sequence, 0);
        assert_eq!(record.observed_at, 42);
        assert_eq!(
            record.mgmt_ip,
            Some("192.0.2.10".parse::<IpAddr>().expect("test IP parses"))
        );
        assert_eq!(
            record.fields.get("ap").and_then(serde_json::Value::as_str),
            Some("ok")
        );

        run_poll_pass(&config, Arc::new(FixedPoller), &mut sequences)
            .await
            .expect("second sweep writes");
        let second = read_observations(&ap_observations_path(&config));
        assert_eq!(
            second
                .devices
                .get("node-ap-1")
                .expect("node is observed")
                .sequence,
            1
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn capacity_supplied_devices_are_not_polled() {
        let root = temp_root("crm-supplied");
        let config = test_config(&root);
        write_compiled_topology(&config, "gen-crm");
        write_supplement(
            &config,
            json!([{
                "node_id": "node-ap-1",
                "phy_mbps": 1000.0,
                "proposed_mbps": 1000.0,
                "capacity_source": "per_sm_rate",
                "decision": "ignored_crm_rate"
            }]),
        );

        let mut sequences = SequenceStore::default();
        let outcome = run_poll_pass(&config, Arc::new(UnusedPoller), &mut sequences)
            .await
            .expect("supplied capacity writes");
        let PassOutcome::Written {
            device_count,
            skipped_count,
            outcomes,
            ..
        } = outcome
        else {
            panic!("expected a written observation file, got {outcome:?}");
        };
        assert_eq!(device_count, 0);
        assert_eq!(skipped_count, 1);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            outcomes[0].result,
            SweepResult::NotPolled(NotPolledReason::IntegrationCapacity)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn an_integration_default_rate_is_still_polled() {
        let root = temp_root("integration-default");
        let config = test_config(&root);
        write_topology(
            &config,
            "gen-default",
            json!([{
                "node_id": "node-ap-1",
                "node_name": "AP",
                "rate_input": {
                    "intrinsic_download_mbps": 1000,
                    "integration_default": true
                }
            }]),
            json!({"node_id": "node-ap-1", "mgmt_ip": "192.0.2.10"}),
        );
        // A stale report still names the old operator decision; the canonical
        // integration-default provenance wins so lqos-74t.209 is not regressed.
        write_supplement(
            &config,
            json!([{"node_id": "node-ap-1", "decision": "ignored_crm_rate"}]),
        );

        let mut sequences = SequenceStore::default();
        let outcome = run_poll_pass(&config, Arc::new(FixedPoller), &mut sequences)
            .await
            .expect("defaulted AP writes");
        let PassOutcome::Written {
            device_count,
            outcomes,
            ..
        } = outcome
        else {
            panic!("expected a written observation file, got {outcome:?}");
        };
        assert_eq!(device_count, 1);
        assert_eq!(outcomes[0].result, SweepResult::Observed);
        assert!(
            read_observations(&ap_observations_path(&config))
                .devices
                .contains_key("node-ap-1")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn canonical_non_default_crm_rate_skips_polling_without_supplement_report() {
        let root = temp_root("canonical-crm-skip");
        let config = test_config(&root);
        write_topology(
            &config,
            "gen-crm",
            json!([{
                "node_id": "node-uisp-ap",
                "node_name": "JR_AP_MRE_C",
                "rate_input": {
                    "intrinsic_download_mbps": 218,
                    "intrinsic_upload_mbps": 66,
                    "integration_default": false
                }
            }]),
            json!({"node_id": "node-uisp-ap", "mgmt_ip": "192.0.2.20"}),
        );

        let mut sequences = SequenceStore::default();
        let outcome = run_poll_pass(&config, Arc::new(FixedPoller), &mut sequences)
            .await
            .expect("CRM-rated AP skips cleanly");
        let PassOutcome::Written {
            device_count,
            outcomes,
            ..
        } = outcome
        else {
            panic!("expected a written outcome, got {outcome:?}");
        };
        assert_eq!(device_count, 0);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            outcomes[0].result,
            SweepResult::NotPolled(NotPolledReason::IntegrationCapacity)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn no_management_ip_is_not_polled_with_its_reason() {
        let root = temp_root("no-ip");
        let config = test_config(&root);
        write_topology(
            &config,
            "gen-no-ip",
            json!([]),
            json!({"node_id": "node-ap-1"}),
        );

        let mut sequences = SequenceStore::default();
        let outcome = run_poll_pass(&config, Arc::new(UnusedPoller), &mut sequences)
            .await
            .expect("no-IP device writes");
        let PassOutcome::Written { outcomes, .. } = outcome else {
            panic!("expected a written observation file, got {outcome:?}");
        };
        assert_eq!(
            outcomes[0].result,
            SweepResult::NotPolled(NotPolledReason::NoManagementIp)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn snmpv3_is_not_polled_with_its_reason() {
        let root = temp_root("snmpv3");
        let mut config = test_config(&root);
        config.ap_polling.snmp_version = 3;
        write_compiled_topology(&config, "gen-v3");

        let mut sequences = SequenceStore::default();
        let outcome = run_poll_pass(&config, Arc::new(UnusedPoller), &mut sequences)
            .await
            .expect("v3 device writes");
        let PassOutcome::Written { outcomes, .. } = outcome else {
            panic!("expected a written observation file, got {outcome:?}");
        };
        assert_eq!(
            outcomes[0].result,
            SweepResult::NotPolled(NotPolledReason::Snmpv3Unsupported)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_poll_with_no_response_is_failed_not_not_polled() {
        let root = temp_root("timeout");
        let config = test_config(&root);
        write_compiled_topology(&config, "gen-timeout");

        let mut sequences = SequenceStore::default();
        let outcome = run_poll_pass(&config, Arc::new(NullPoller), &mut sequences)
            .await
            .expect("timeout sweep writes");
        let PassOutcome::Written {
            skipped_count,
            outcomes,
            ..
        } = outcome
        else {
            panic!("expected a written observation file, got {outcome:?}");
        };
        assert_eq!(skipped_count, 1);
        assert_eq!(outcomes[0].result, SweepResult::Failed);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pre_poll_reason_prefers_supplied_capacity_and_honours_integration_default() {
        let config = Config {
            ap_polling: lqos_config::ApPollingConfig {
                snmp_version: 2,
                ..Default::default()
            },
            ..Config::default()
        };
        let with_ip = DeviceRef {
            node_id: "node-ap-1".to_string(),
            mgmt_ip: Some("192.0.2.10".parse().expect("test IP")),
            ..Default::default()
        };
        let without_ip = DeviceRef {
            node_id: "node-ap-1".to_string(),
            ..Default::default()
        };
        let supplied: HashSet<String> = ["node-ap-1".to_string()].into_iter().collect();
        let defaulted: HashSet<String> = ["node-ap-1".to_string()].into_iter().collect();

        assert_eq!(
            pre_poll_reason(&with_ip, &config, &supplied, &HashSet::new()),
            Some(NotPolledReason::IntegrationCapacity)
        );
        assert_eq!(
            pre_poll_reason(&with_ip, &config, &supplied, &defaulted),
            None,
            "an integration default is polled"
        );
        assert_eq!(
            pre_poll_reason(&without_ip, &config, &HashSet::new(), &HashSet::new()),
            Some(NotPolledReason::NoManagementIp)
        );

        let mut v3 = config.clone();
        v3.ap_polling.snmp_version = 3;
        assert_eq!(
            pre_poll_reason(&with_ip, &v3, &HashSet::new(), &HashSet::new()),
            Some(NotPolledReason::Snmpv3Unsupported)
        );
    }


    #[test]
    fn polling_modes_control_eligibility() {
        let mut config = Config {
            ap_polling: lqos_config::ApPollingConfig {
                snmp_version: 2,
                ..Default::default()
            },
            ..Config::default()
        };
        let device = DeviceRef {
            node_id: "node-ap-1".to_string(),
            mgmt_ip: Some("192.0.2.10".parse().expect("test IP")),
            ..Default::default()
        };
        let supplied: HashSet<String> = ["node-ap-1".to_string()].into_iter().collect();

        assert_eq!(
            pre_poll_reason(&device, &config, &supplied, &HashSet::new()),
            Some(NotPolledReason::IntegrationCapacity),
            "auto keeps the legacy CRM skip"
        );

        config
            .ap_polling
            .device_polling_mode
            .insert("node-ap-1".to_string(), ApPollingMode::Off);
        assert_eq!(
            pre_poll_reason(&device, &config, &supplied, &HashSet::new()),
            Some(NotPolledReason::PollingOff)
        );

        for mode in [ApPollingMode::Monitor, ApPollingMode::UsePoller] {
            config
                .ap_polling
                .device_polling_mode
                .insert("node-ap-1".to_string(), mode);
            assert_eq!(
                pre_poll_reason(&device, &config, &supplied, &HashSet::new()),
                None,
                "{mode:?} polls a CRM-supplied device"
            );
        }
    }

    #[test]
    fn sweep_outcome_reads_observation_fields_and_nulls_missing_ones() {
        let device = DeviceRef {
            node_id: "node-ap-1".to_string(),
            mgmt_ip: Some("192.0.2.10".parse().expect("test IP")),
            model: Some("ePMP 4500L".to_string()),
            ..Default::default()
        };
        let observation = DeviceObservation {
            observed_at: 7,
            fields: json!({
                "station_count": 3,
                "capacity_mbps": 192.5,
                "capacity_source": "per_sm_rate",
                "adapter_id": "cambium_epmp",
            }),
        };
        let observed = sweep_outcome(
            &device,
            SweepResult::Observed,
            Some(&observation),
            Some(2),
        );
        assert_eq!(observed.result, SweepResult::Observed);
        assert_eq!(observed.node_id, "node-ap-1");
        assert_eq!(observed.model.as_deref(), Some("ePMP 4500L"));
        assert_eq!(observed.adapter_id.as_deref(), Some("cambium_epmp"));
        assert_eq!(observed.capacity_mbps, Some(192.5));
        assert_eq!(observed.capacity_source.as_deref(), Some("per_sm_rate"));
        assert_eq!(observed.station_count, Some(3));
        assert_eq!(observed.crm_pinned_count, Some(2));

        let failed = sweep_outcome(&device, SweepResult::Failed, None, None);
        assert_eq!(failed.result, SweepResult::Failed);
        assert_eq!(failed.capacity_mbps, None);
        assert_eq!(failed.capacity_source, None);
        assert_eq!(failed.station_count, None);
        assert_eq!(failed.adapter_id, None);
        assert_eq!(failed.crm_pinned_count, None);

        let skipped = sweep_outcome(
            &device,
            SweepResult::NotPolled(NotPolledReason::NoManagementIp),
            None,
            None,
        );
        assert_eq!(
            skipped.result,
            SweepResult::NotPolled(NotPolledReason::NoManagementIp)
        );
    }

    #[test]
    fn supplement_pins_reads_the_report_and_leaves_unknowns_absent() {
        let root = temp_root("pins");
        let config = test_config(&root);
        let path = config.shaping_state_file_path(AP_SUPPLEMENT_REPORT_FILENAME);
        std::fs::create_dir_all(path.parent().expect("report parent")).expect("state dir");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "station_inventory": [
                    {"node_id": "node-ap-1", "station_count": 3, "crm_pinned_count": 2, "delta": 1},
                    {"node_id": "node-ap-2", "station_count": 0, "crm_pinned_count": 0, "delta": 0},
                    {"node_id": "  ", "crm_pinned_count": 9},
                    {"node_id": "node-ap-3"}
                ]
            }))
            .expect("report serializes"),
        )
        .expect("report writes");

        let pins = supplement_pins(&config);
        assert_eq!(pins.get("node-ap-1"), Some(&2));
        assert_eq!(pins.get("node-ap-2"), Some(&0));
        assert_eq!(
            pins.len(),
            2,
            "blank node ids and absent counts are skipped"
        );

        let absent = test_config(&temp_root("pins-absent"));
        assert!(
            supplement_pins(&absent).is_empty(),
            "a missing report is unknown, never zero"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn running_task_writes_then_shuts_down_cleanly() {
        let root = temp_root("shutdown");
        let config = test_config(&root);
        write_compiled_topology(&config, "gen-3");

        let task = start_ap_polling(Arc::new(config.clone()), Arc::new(NullPoller));
        let path = ap_observations_path(&config);
        let mut written = false;
        for _ in 0..200 {
            if path.exists() {
                written = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(written, "the first sweep writes the observation file");

        task.shutdown().await.expect("task joins cleanly");
        assert!(read_observations(&path).devices.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn abort_and_wait_terminates_without_panicking() {
        let root = temp_root("abort");
        let config = test_config(&root);
        write_compiled_topology(&config, "gen-4");

        let task = start_ap_polling(Arc::new(config), Arc::new(NullPoller));
        tokio::time::timeout(Duration::from_secs(1), task.abort_and_wait())
            .await
            .expect("abort and wait completes");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn malformed_or_absent_generation_skips_the_write() {
        let root = temp_root("generation");
        let config = test_config(&root);
        let mut sequences = SequenceStore::default();

        let absent = run_poll_pass(&config, Arc::new(NullPoller), &mut sequences)
            .await
            .expect("absent generation is fail-open");
        assert_eq!(absent, PassOutcome::SkippedNoGeneration);
        assert!(!ap_observations_path(&config).exists());

        let transaction_path = topology_dataplane_transaction_path(&config);
        std::fs::create_dir_all(
            transaction_path
                .parent()
                .expect("transaction path has a parent"),
        )
        .expect("shaping directory creates");
        std::fs::write(&transaction_path, b"not json").expect("malformed transaction writes");

        let malformed = run_poll_pass(&config, Arc::new(NullPoller), &mut sequences)
            .await
            .expect("malformed generation is fail-open");
        assert_eq!(malformed, PassOutcome::SkippedNoGeneration);
        assert!(!ap_observations_path(&config).exists());

        std::fs::write(
            &transaction_path,
            serde_json::to_vec(&json!({
                "generation": "",
                "inner_ops": [],
                "leaf_ops": [],
                "mapping_ops": []
            }))
            .expect("empty-generation transaction serializes"),
        )
        .expect("empty-generation transaction writes");

        let empty = run_poll_pass(&config, Arc::new(NullPoller), &mut sequences)
            .await
            .expect("empty generation is fail-open");
        assert_eq!(empty, PassOutcome::SkippedNoGeneration);
        assert!(!ap_observations_path(&config).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jitter_stays_within_ten_percent() {
        let base = Duration::from_secs(300);
        for _ in 0..100 {
            let jittered = jittered_interval(base);
            assert!(jittered >= Duration::from_secs(270));
            assert!(jittered <= Duration::from_secs(330));
        }
    }
}
