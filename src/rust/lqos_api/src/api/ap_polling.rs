//! `GET /ap_polling`: the daemon's AP/CPE polling status.
//!
//! The node manager's Poller page reads this status from
//! `GET /local-api/ap-polling` (cookie session). This module is the key-only
//! `/api/v3` home for the same document: `lqosd` shapes its snapshot once
//! (`node_manager::local_api::ap_polling::snapshot_section`) and hands the
//! typed result to the mount through [`ApiState::ap_polling`]. The mount starts
//! no poller and reads no configuration, so the operator page and the API
//! cannot disagree about a device's state.

use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use std::sync::Arc;
use utoipa::ToSchema;

use crate::api::ApiState;

/// The AP-polling status document, assembled by the daemon from its latest
/// sweep.
///
/// `state` is `ok` when the latest sweep completed without a reason, `partial`
/// when it completed but carries one (`devices_failing`, `ap_polling_stopped`),
/// and `unavailable` when there is no sweep to report. An unavailable document
/// has `devices` and `aggregate` `null`: the payload never fabricates an
/// all-zero sweep.
#[derive(Serialize, Clone, Debug, ToSchema)]
pub struct ApPollingResponse {
    /// `ok`, `partial` or `unavailable`.
    pub state: String,
    /// Every reason the document is not fully healthy, in display order. Empty
    /// when `state` is `ok`.
    pub unavailable_reasons: Vec<String>,
    /// Lifecycle of the polling task: `disabled`, `running` or `stopped`;
    /// `null` when the daemon has not initialized the poller's store.
    pub service_state: Option<String>,
    /// Effective poll interval in seconds; `null` when unknown.
    pub interval_s: Option<u64>,
    /// Retained for configuration compatibility. It no longer drives an alert,
    /// so a client must not read it as a current alert threshold.
    pub failures_before_alert: Option<u32>,
    /// Unix seconds of the latest completed sweep; `null` before the first one.
    pub last_sweep_at: Option<u64>,
    /// One row per managed device in the latest sweep, ordered by node ID;
    /// `null` when there is no sweep to report (never an empty list).
    pub devices: Option<Vec<ApPollingDevice>>,
    /// Counts over the latest sweep; `null` when there is no sweep to report
    /// (never an all-zero aggregate).
    pub aggregate: Option<ApPollingAggregate>,
}

/// One managed AP/CPE device's status in the latest sweep.
///
/// A `null` field is unknown or unavailable for that device. `state` is derived
/// from the row: `not_polled` (with `not_polled_reason`), `failing` (at least
/// one consecutive failure), `ok` (at least one successful poll) or `observing`
/// (tracked, no poll has completed).
#[derive(Serialize, Clone, Debug, ToSchema)]
pub struct ApPollingDevice {
    /// Integration-minted node ID.
    pub node_id: String,
    /// Model from the compiled topology, when known.
    pub model: Option<String>,
    /// Management address, when the compiled topology carries one.
    pub mgmt_ip: Option<String>,
    /// Capacity from the latest observation, in Mbps. Kept from the last good
    /// poll while the device fails, so `last_ok` and `state` carry the
    /// staleness.
    pub capacity_mbps: Option<f64>,
    /// Where the capacity came from: `phy`, `per_sm_rate`, `crm` or `unknown`.
    pub capacity_source: Option<String>,
    /// Station rows in the last good poll.
    pub station_count: Option<u64>,
    /// Circuits the compiled topology pins under this node (display only).
    pub crm_pinned_count: Option<u64>,
    /// `station_count - crm_pinned_count` for the last good poll: positive
    /// means the AP sees more stations than the CRM pins under it.
    pub drift_delta: Option<i64>,
    /// Unix seconds of the latest attempted poll; `null` when none ran.
    pub last_poll: Option<u64>,
    /// Unix seconds of the latest successful observation.
    pub last_ok: Option<u64>,
    /// Consecutive attempted polls without an observation.
    pub consecutive_failures: u32,
    /// The adapter that produced the last good observation, when known.
    pub adapter_id: Option<String>,
    /// Why the device was not polled: `integration_capacity`,
    /// `no_management_ip`, `unsupported_model`, `snmpv3_unsupported` or
    /// `polling_off`; `null` when it was polled.
    pub not_polled_reason: Option<String>,
    /// `ok`, `failing`, `observing` or `not_polled`.
    pub state: String,
}

/// Counts over the latest sweep.
///
/// `ok`, `failing`, `observing` and `not_polled` always sum to
/// `devices_total`. `stations_total` sums only devices whose latest poll
/// succeeded: a failing device's retained station count is stale and must not
/// look current.
#[derive(Serialize, Clone, Debug, ToSchema)]
pub struct ApPollingAggregate {
    /// Devices in the latest sweep.
    pub devices_total: u64,
    /// Devices whose latest poll produced an observation.
    pub ok: u64,
    /// Devices whose latest attempted poll produced none.
    pub failing: u64,
    /// Devices tracked but never polled yet.
    pub observing: u64,
    /// Devices deliberately skipped, for the reason on their row.
    pub not_polled: u64,
    /// Station rows counted from devices whose latest poll succeeded.
    pub stations_total: u64,
}

/// Return the AP/CPE poller's latest status.
///
/// A read of the daemon's in-memory snapshot: this handler starts no poll and
/// touches no device. A disabled, stopped or not-yet-swept poller answers `200`
/// with an explicit `unavailable` document, never a `404` and never a
/// zero-filled sweep.
#[utoipa::path(
    get,
    path = "/ap_polling",
    summary = "AP polling status",
    description = "Return the AP/CPE poller's latest status: the poller lifecycle, the effective interval, the latest sweep time, one row per managed device, and aggregate counts. This is the same document the node manager's Poller page reads; the daemon shapes it once, so both surfaces agree. A disabled, stopped or not-yet-swept poller answers 200 with an explicit `unavailable` document and null `devices`/`aggregate`; absent data is never a zero or an empty list.",
    responses(
        (status = 200, description = "Return 200 OK and the AP-polling status, possibly an explicit unavailable document.", body = ApPollingResponse),
        (status = 401, description = "Return 401 Unauthorized if the x-bearer API key is missing or invalid.", body = String),
    ),
    tag = "Monitoring",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
    ),
)]
pub async fn ap_polling(
    State(state): State<Arc<ApiState>>,
) -> (StatusCode, Json<ApPollingResponse>) {
    (StatusCode::OK, Json(state.ap_polling()))
}
