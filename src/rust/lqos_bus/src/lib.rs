// SPDX-FileCopyrightText: 2025 LibreQoE support@libreqos.io
// SPDX-License-Identifier: AGPL-3.0-or-later WITH LicenseRef-LibreQoS-Exception

//! The `lqos_bus` crate provides the data-transfer back-end for communication
//! between the various parts of LibreQoS. `lqosd` listens on `localhost`
//! for requests. Any tool may use the daemon services locally for interaction
//! with the LibreQoS system.
//!
//! A normal session consists of connecting and sending a single `BusSession`
//! object (serialized with CBOR), that must contain one or more
//! `BusRequest` objects. Payloads are framed with a header and chunked
//! into length-prefixed blocks for transport. Replies are then batched
//! inside a `BusReply` object, containing one or more `BusResponse`
//! detail objects. The session then terminates.
//!
//! Protocol versioning/negotiation is intentionally skipped.

#![deny(clippy::unwrap_used)]
#![warn(missing_docs)]

/// Maximum number of valid mapped circuits allowed without an entitled license.
pub use lqos_utils::DEFAULT_MAPPED_CIRCUIT_LIMIT;

/// Fixed chunk size for `BusRequest::DeviceTelemetryBlob` CBOR payloads.
pub const DEVICE_TELEMETRY_BLOB_CHUNK_BYTES: usize = 128 * 1024;
/// Maximum number of ordered chunks accepted for one device-telemetry snapshot.
pub const DEVICE_TELEMETRY_BLOB_MAX_PARTS: usize = 64;
/// Maximum assembled CBOR byte size accepted for one device-telemetry snapshot.
pub const DEVICE_TELEMETRY_BLOB_MAX_BYTES: usize = 6 * 1024 * 1024;

mod bus;
mod ip_stats;
pub use ip_stats::{
    Circuit, FlowbeeProtocol, FlowbeeSummaryData, IpMapping, IpStats, PacketHeader, XdpPpingResult,
    tos_parser,
};
mod tc_handle;
pub use bus::response::{
    AsnHeatmapData, AsnListEntry, BakeryStatsSnapshot, BridgePublishStatus, CircuitCapacityRow,
    CircuitCount, CircuitHeatmapData, CircuitRollup, CountryListEntry, DeviceCounts,
    ExecutiveSummaryHeader, FlowMapPoint, FlowTimelineBucket, FlowTimelineEntry,
    InsightLicenseSummary,
    LtsCapabilitiesSummary, NodeCapacity, ProtocolListEntry, QooData,
    QueueStatsTotal, RetransmitSummary, SchedulerDetails, SearchResultEntry, SiteHeatmapData,
    StormguardDebugDirection, StormguardDebugEntry, StormguardRuntimeSettings,
    StormguardRuntimeStatus, UrgentIssue, WarningLevel,
};
pub use bus::{
    BUS_SOCKET_PATH, BlackboardSystem, BusClientError, BusReply,
    BusRequest, BusResponse, BusSession, CakeDiffTinTransit, CakeDiffTransit, CakeTransit,
    LibreqosBusClient, QueueDiffservMode, QueueSampleDirection, QueueSampleSnapshot, QueueSampleTin,
    QueueStoreTransit, AcmCircuitSample, AcmClass, AcmDirection, AcmDirectionSample,
    AcmVirtualLaneSample, AcmVirtualLaneState,
    IntegrationErrorClass, SchedulerIntegrationStatus,
    SchedulerProgressReport, SchedulerRun, TopFlowType, UnixSocketServer, UrgentSeverity, UrgentSource,
    bus_request, bus_request_with_timeout,
};
pub use tc_handle::TcHandle;

/// Re-export CBOR
pub mod cbor {
    pub use serde_cbor::*;
}
