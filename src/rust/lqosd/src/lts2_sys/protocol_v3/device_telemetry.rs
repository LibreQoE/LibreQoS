//! Device telemetry family for protocol v3 (`device_telemetry` on
//! [`super::Session`]).
//!
//! This type is serde-only wire data. A populated session carries one complete
//! snapshot of the shaped UISP devices known to the shaper; an absent field
//! leaves the server's stored state untouched and an empty snapshot clears the
//! stored location set.
//!
//! Units follow the existing Insight `topology.device_ext`,
//! `timeseries.device_ext_general`, and `timeseries.device_ext_wireless`
//! columns:
//! - `uptime_seconds` is seconds;
//! - `cpu_percent`, `memory_percent` are percentages;
//! - `temperature_celsius` is degrees Celsius;
//! - `distance_meters` is meters;
//! - `channel_width` is MHz;
//! - `wireless_latency` is milliseconds;
//! - `noise_floor`, `rx_signal`, and `tx_signal` are dBm;
//! - `link_score` and `outage_score` are the unitless UISP values;
//! - `uplink_capacity` and `downlink_capacity` are the raw values reported by
//!   UISP;
//! - `latitude` and `longitude` are decimal degrees (WGS84).
//!
//! Device telemetry carries no timestamp of its own. The server stamps both
//! timeseries tables for one received snapshot with the same ingestion receipt
//! time (`now_utc`).

use serde::{Deserialize, Serialize};

/// One shaped device's state in a complete telemetry snapshot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceTelemetry {
    /// UISP `identification.id`, lowercased and trimmed (server match key).
    pub device_id: String,
    /// UISP `identification.role`.
    pub role: Option<String>,
    /// UISP `identification.model`.
    pub model: Option<String>,
    /// UISP `identification.modelName`.
    pub model_name: Option<String>,
    /// UISP `identification.vendor` (missing is `None`, present null is
    /// normalized by the producer).
    pub vendor: Option<String>,
    /// Device mode (for example `ptp` or `ptmp`).
    pub mode: Option<String>,
    /// UISP `identification.firmwareVersion`.
    pub firmware_version: Option<String>,
    /// Whether UISP reports `overview.status == "active"`.
    pub is_connected: bool,
    /// UISP `overview.uptime`, in seconds.
    pub uptime_seconds: Option<i64>,
    /// UISP `overview.outageScore`.
    pub outage_score: Option<f64>,
    /// UISP `overview.cpu`, as a percentage.
    pub cpu_percent: Option<f32>,
    /// UISP `overview.ram`, as a percentage.
    pub memory_percent: Option<f32>,
    /// UISP `overview.temperature`, in degrees Celsius.
    pub temperature_celsius: Option<f32>,
    /// UISP `overview.distance`, in meters.
    pub distance_meters: Option<i32>,
    /// UISP `overview.channelWidth`, in MHz.
    pub channel_width: Option<f32>,
    /// UISP `overview.uplinkCapacity`, raw value.
    pub uplink_capacity: Option<i64>,
    /// UISP `overview.downlinkCapacity`, raw value.
    pub downlink_capacity: Option<i64>,
    /// Wireless noise floor, in dBm.
    pub noise_floor: Option<f64>,
    /// Wireless latency, in milliseconds.
    pub wireless_latency: Option<i64>,
    /// RX signal in dBm, already reversed to the server's stored convention.
    pub rx_signal: Option<i64>,
    /// TX signal in dBm, already reversed to the server's stored convention.
    pub tx_signal: Option<i64>,
    /// RX modulation string.
    pub rx_modulation: Option<String>,
    /// UISP link score.
    pub link_score: Option<f32>,
    /// UISP link score hint.
    pub link_hint: Option<String>,
    /// Raw endpoint display name; a complete location triple sets this with
    /// both coordinates.
    pub display_name: Option<String>,
    /// Latitude in decimal degrees (WGS84).
    pub latitude: Option<f64>,
    /// Longitude in decimal degrees (WGS84).
    pub longitude: Option<f64>,
}
