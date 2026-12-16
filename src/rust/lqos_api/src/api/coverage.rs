//! The daemon-owned readers that the coverage endpoints read through.
//!
//! [`crate::api::ApiState`] carries these as plain function pointers: this crate
//! is a library inside the daemon, so it cannot call the daemon's trackers
//! directly, and it must never start a sampler, watcher or cache of its own. The
//! daemon hands over one reader per document, each returning the wire type this
//! crate defines, so the mapping from daemon state to the published document
//! happens exactly once and in one place.
//!
//! Every field is optional. `None` means "this mount has no source for that
//! reader"; it is reported as the document's own `unavailable` state with a
//! reason, never as a measured zero. A `Some` reader whose source has not
//! measured anything yet answers the same way, from the daemon's own
//! availability flags.
//!
//! Readers are synchronous and do real work (cache rebuilds, tracker reads), so
//! a handler calls them through `tokio::task::spawn_blocking`. None of them may
//! hold a tracker lock across an await, because none of them awaits.

use axum::http::StatusCode;

use crate::api::circuit_activity::{ActivityRequest, CircuitActivity};
use crate::api::executive::{
    ExecutiveHeatmapPage, ExecutiveHeatmapRequest, ExecutiveLeaderboardPage,
    ExecutiveLeaderboardRequest, ExecutiveSummary,
};
use crate::api::impact::{ImpactReport, ImpactRequest};
use crate::api::network_coverage::{
    AttachedPage, CircuitAncestors, LiveBatch, TopologyPage, TopologyRequest, TreeCircuitsRequest,
};
use crate::api::virtual_lanes::{VirtualLanesReport, VirtualLanesRequest};

/// The reason any coverage document answers when this mount has no reader wired
/// for it.
pub const REASON_READER_UNAVAILABLE: &str = "reader_unavailable";

/// The reason a fleet document answers when the bridge is not running: the ACM
/// and Impact trackers are fed by the bridge's poll, so on a kernel node they
/// have never measured anything.
pub const REASON_BRIDGE_INACTIVE: &str = "bridge_inactive";

/// Rows per page when `page_size` is absent.
pub const DEFAULT_PAGE_SIZE: usize = 100;

/// The largest page a request may ask for.
pub const MAX_PAGE_SIZE: usize = 250;

/// The page size a request asked for, clamped to the documented range.
///
/// The one place the 1..=250 rule lives: every paged document in this unit calls
/// this, so the published bound cannot drift between endpoints.
pub fn normalized_page_size(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .clamp(1, MAX_PAGE_SIZE)
}

/// The search text a request asked for, trimmed and lowercased.
///
/// An empty or whitespace-only value is no filter. Lowercasing here (rather than
/// only inside the daemon's matcher) is what makes the echoed query the value
/// that was actually applied.
pub fn normalized_search(search: Option<&str>) -> Option<String> {
    let trimmed = search.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_lowercase())
    }
}

/// Runs one daemon reader on the blocking pool and maps a join failure to the
/// mount's sanitized 500.
///
/// The one place that mapping lives: a reader that panics is reported as a
/// failure naming `what`, never as an empty document.
pub async fn read_on_blocking_pool<T: Send + 'static>(
    read: impl FnOnce() -> T + Send + 'static,
    what: &str,
) -> Result<T, (StatusCode, String)> {
    tokio::task::spawn_blocking(read).await.map_err(|join| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{what} unavailable: the daemon reader failed: {join}"),
        )
    })
}

/// The daemon's read-only readers for the coverage documents.
#[derive(Clone, Copy, Default)]
pub struct CoverageReaders {
    /// The effective logical parent node id for a circuit, or `None` when the
    /// daemon has not resolved one (no topology inputs yet, a circuit with no
    /// resolved parent, or an unknown circuit).
    ///
    /// This is the *effective* parent the dataplane attributes traffic to, not
    /// the configured `parent_node_id` column of `ShapedDevices.csv`.
    pub parent_node_id: Option<fn(&str) -> Option<String>>,
    /// The daemon's executive dashboard summary.
    pub executive_summary: Option<fn() -> ExecutiveSummary>,
    /// One page of the daemon's executive heatmap rows.
    pub executive_heatmap: Option<fn(ExecutiveHeatmapRequest) -> ExecutiveHeatmapPage>,
    /// One page of one of the daemon's executive leaderboard views.
    pub executive_leaderboard: Option<fn(ExecutiveLeaderboardRequest) -> ExecutiveLeaderboardPage>,
    /// One page of the daemon's topology read model.
    ///
    /// `Err(reason)` is a required topology file that exists but cannot be read:
    /// the mount answers a sanitized 500 rather than a clean-looking empty
    /// topology.
    pub network_topology: Option<fn(TopologyRequest) -> Result<TopologyPage, String>>,
    /// One circuit's effective ancestor chain, or `None` when the daemon does not
    /// know the circuit at all (the mount answers 404).
    pub circuit_ancestors: Option<fn(&str) -> Option<CircuitAncestors>>,
    /// One page of the selected tree node's attached circuits, or `None` when no
    /// node in the loaded tree carries that id (the mount answers 404).
    pub tree_circuits: Option<fn(TreeCircuitsRequest) -> Option<AttachedPage>>,
    /// The live metrics of one bounded, deduplicated batch of circuit ids.
    pub circuits_live: Option<fn(Vec<String>) -> LiveBatch>,
    /// One circuit's activity document, or `None` when the daemon does not know
    /// the circuit at all (the mount answers 404).
    pub circuit_activity: Option<fn(&str, ActivityRequest) -> Option<CircuitActivity>>,
    /// One section of the ACM v2 virtual-lane fleet, with its impact counters and
    /// optional timeline.
    pub virtual_lanes: Option<fn(VirtualLanesRequest) -> VirtualLanesReport>,
    /// The fleet Shaping Impact report.
    pub impact: Option<fn(ImpactRequest) -> ImpactReport>,
}
