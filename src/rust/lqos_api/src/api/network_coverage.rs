//! The topology read model and the three tree/circuit coverage documents:
//! `GET /network/topology`, `GET /circuit/{circuit_id}/ancestors`,
//! `GET /tree/circuits` and `GET /circuits/live`.
//!
//! Every document is produced by a daemon producer that already backs the node
//! manager's own pages, reached through [`crate::api::CoverageReaders`]; this
//! module owns the wire contract (allowlists, paging, ordering, units) and never
//! re-implements a join, a ranking or a measurement.
//!
//! Sources, per document:
//! * `/network/topology` — the daemon's topology-manager state: the canonical
//!   snapshot, the operator overrides file, and the attachment-health file,
//!   merged exactly as the Topology Manager page merges them.
//! * `/circuit/{circuit_id}/ancestors` — the daemon's circuit lookup (its known
//!   circuit test), the runtime *effective* parent map, and the loaded
//!   `network.json` tree.
//! * `/tree/circuits` — the daemon's attached-circuits aggregation for one
//!   selected tree node, plus its per-circuit live snapshot.
//! * `/circuits/live` — the daemon's bounded live-metrics read for a caller's
//!   visible cards.
//!
//! Not measured here: nothing is sampled, polled or cached by this module; the
//! tree and live documents report only what the daemon's live maps hold, and
//! every absent value is `null`, never a zero. The ancestor document publishes
//! two hashes as *join hints*: [`SiteHop::hash`] follows the API's identity rule
//! (stable id when present, else the display name) and
//! [`SiteHop::lts_site_hash`] is the display-name hash the statistics submission
//! uses. Both are Rust-version-dependent `i64` values; the stable node id is the
//! authoritative identity and a display name may be duplicated.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::coverage::{
    REASON_READER_UNAVAILABLE, normalized_page_size, normalized_search, read_on_blocking_pool,
};
use crate::api::{ApiState, EthernetCapBadge};
use crate::transit_types::{
    DownUpF32Transit, DownUpOptionalU64Transit, DownUpTransit, QooLatestTransit,
};

/// The largest live-metrics batch a request may ask for, before dedup.
const MAX_LIVE_IDS: usize = 250;
/// The largest nested device-name or IP list one row publishes. Longer lists are
/// truncated and the row says so.
pub const MAX_NESTED_LIST: usize = 250;

/// The tree is loaded but the daemon has not published a network map yet.
pub const REASON_TREE_NOT_READY: &str = "tree_not_ready";
/// The daemon has not resolved an effective parent for this circuit.
pub const REASON_EFFECTIVE_PARENT_UNRESOLVED: &str = "effective_parent_unresolved";
/// The parent had no stable id and its display name matches several tree nodes.
pub const REASON_PARENT_NAME_AMBIGUOUS: &str = "parent_name_ambiguous";
/// The resolved parent id is not present in the loaded tree.
pub const REASON_PARENT_NOT_IN_TREE: &str = "parent_not_in_tree";
/// The resolved parent is a circuit leaf, not a site, so it has no ancestor chain.
pub const REASON_PARENT_IS_CIRCUIT_NODE: &str = "parent_is_circuit_node";
/// The ancestor walk met a missing, self-referencing or out-of-range parent link.
pub const REASON_PARENT_CHAIN_BROKEN: &str = "parent_chain_broken";
/// The ancestor walk revisited a node, so the tree's parent links form a cycle.
pub const REASON_PARENT_CHAIN_CYCLE: &str = "parent_chain_cycle";
/// The attachment-health artifact could not be read; the rest of the topology
/// document is still valid.
pub const REASON_ATTACHMENT_HEALTH_UNAVAILABLE: &str = "attachment_health_unavailable";

/// One tree node's resolved parent, attachment and override state.
///
/// The operator's edit affordances (`can_move`, the allowed-parent list) are
/// deliberately not published: this mount is read-only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TopologyNode {
    /// Stable node identifier from `network.json` metadata. Authoritative.
    pub node_id: String,
    /// Display name. May be duplicated across nodes.
    pub node_name: String,
    /// Immediate parent id of the current integration snapshot.
    pub current_parent_node_id: Option<String>,
    /// Immediate parent name of the current integration snapshot.
    pub current_parent_node_name: Option<String>,
    /// Concrete attachment id of the current integration snapshot.
    pub current_attachment_id: Option<String>,
    /// Concrete attachment label of the current integration snapshot.
    pub current_attachment_name: Option<String>,
    /// Logical parent id the runtime effective topology attributes traffic to.
    pub effective_parent_node_id: Option<String>,
    /// Logical parent name for [`Self::effective_parent_node_id`].
    pub effective_parent_node_name: Option<String>,
    /// Attachment id preferred after combining operator intent and runtime data.
    pub preferred_attachment_id: Option<String>,
    /// Attachment label for [`Self::preferred_attachment_id`].
    pub preferred_attachment_name: Option<String>,
    /// Attachment id currently selected for runtime shaping.
    pub effective_attachment_id: Option<String>,
    /// Attachment label for [`Self::effective_attachment_id`].
    pub effective_attachment_name: Option<String>,
    /// Whether a saved operator override exists for this node.
    pub has_override: bool,
    /// Saved override parent id.
    pub override_parent_node_id: Option<String>,
    /// Saved override parent name.
    pub override_parent_node_name: Option<String>,
    /// Saved attachment mode: `auto` or `preferred_order`.
    pub override_mode: Option<String>,
    /// Saved attachment preference ids, in preference order.
    pub override_attachment_preference_ids: Vec<String>,
    /// Saved attachment preference names, in preference order.
    pub override_attachment_preference_names: Vec<String>,
    /// Whether the saved override is reflected in the runtime effective topology.
    pub override_live: bool,
    /// Non-fatal warnings about this node's saved overrides.
    pub warnings: Vec<String>,
}

/// The normalized `/network/topology` query echoed in the response body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TopologyPageQuery {
    /// Zero-based page index that was served.
    pub page: usize,
    /// Rows per page that was applied, clamped to 1..=250.
    pub page_size: usize,
}

/// One paged page of the topology read model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TopologyPage {
    /// `ok` or `partial`, following the mount's status convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable order.
    pub unavailable_reasons: Vec<String>,
    /// The integration source string of the runtime snapshot.
    pub source: Option<String>,
    /// Schema version of the runtime snapshot (a version, not an index).
    pub schema_version: Option<u32>,
    /// Snapshot-wide warnings, such as saved overrides for nodes that vanished.
    pub warnings: Vec<String>,
    /// Always `false` on this mount: every route here is read-only.
    pub writable: bool,
    /// The normalized query these rows were produced from.
    pub query: TopologyPageQuery,
    /// Number of nodes before paging. `null` = the source is unavailable.
    pub total_rows: Option<usize>,
    /// Nodes ordered by stable node id, or `null` when the source is unavailable.
    pub nodes: Option<Vec<TopologyNode>>,
}

/// The topologies' query: the standard page pair and nothing else.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
pub struct TopologyQuery {
    /// Zero-based page index. Defaults to 0.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    pub page_size: Option<usize>,
}

/// A validated topology read handed to the daemon's reader.
#[derive(Clone, Debug, PartialEq)]
pub struct TopologyRequest {
    /// Zero-based page index.
    pub page: usize,
    /// Rows per page, already clamped to 1..=250.
    pub page_size: usize,
}

/// One step of a circuit's effective parent chain, from the circuit's parent up
/// to the synthetic root (inclusive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SiteHop {
    /// Stable node id, when the node carries one. Authoritative identity.
    pub node_id: Option<String>,
    /// Display name. May be duplicated; use `node_id` when present.
    pub name: String,
    /// Snapshot-local index of this node in the loaded tree (an index, not an
    /// id).
    pub tree_index: usize,
    /// Signed `i64` join hint over the trimmed node id (or the trimmed name when
    /// the node has no id). Rust-version dependent; collisions are possible.
    pub hash: i64,
    /// Signed `i64` join hint over the display name, the same identity the
    /// statistics submission hashes. `null` for the synthetic root, which has no
    /// LTS join. Rust-version dependent.
    pub lts_site_hash: Option<i64>,
    /// Whether this hop is the dataplane's synthetic root rather than a node
    /// from `network.json`.
    pub synthetic: bool,
}

/// The circuit's resolved ancestor chain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CircuitAncestors {
    /// `ok` or `unavailable`, following the mount's status convention.
    pub state: String,
    /// Honest reasons for the absent chain, deduped, in a stable order.
    pub unavailable_reasons: Vec<String>,
    /// The circuit id the chain was resolved for.
    pub circuit_id: String,
    /// The effective logical parent node id, when the daemon resolved one.
    pub parent_node_id: Option<String>,
    /// The circuit's programmed rate, in Mbps (decimal). `null` = not measured.
    pub effective_rate_mbps: Option<DownUpF32Transit>,
    /// The chain from the parent up to the synthetic root, or `null` when it
    /// could not be resolved.
    pub sites: Option<Vec<SiteHop>>,
}

/// Sort options for the selected node's attached circuits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TreeCircuitSort {
    /// By display name, then circuit id.
    CircuitName,
    /// By age since the circuit was last seen.
    LastSeen,
    /// By delivered download rate.
    ThroughputDown,
    /// By delivered upload rate.
    ThroughputUp,
}

impl TreeCircuitSort {
    /// Parses the `sort` query value, or says which values are accepted.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "circuit_name" => Ok(Self::CircuitName),
            "last_seen" => Ok(Self::LastSeen),
            "throughput_down" => Ok(Self::ThroughputDown),
            "throughput_up" => Ok(Self::ThroughputUp),
            other => Err(format!(
                "sort must be one of circuit_name, last_seen, throughput_down or throughput_up; \
                 got {other:?}"
            )),
        }
    }
}

/// One circuit attached to the selected tree node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AttachedRow {
    /// Circuit id from `ShapedDevices.csv`.
    pub circuit_id: String,
    /// Circuit name from `ShapedDevices.csv`.
    pub circuit_name: String,
    /// Effective parent node name for display.
    pub parent_node: String,
    /// Configured plan, in Mbps (decimal).
    pub plan_mbps: DownUpF32Transit,
    /// Device names attached to this circuit, sorted. At most 250 entries.
    pub device_names: Vec<String>,
    /// Whether `device_names` was truncated to the 250-entry cap.
    pub device_names_truncated: bool,
    /// IP addresses and subnets attached to this circuit, sorted. At most 250
    /// entries.
    pub ip_addrs: Vec<String>,
    /// Whether `ip_addrs` was truncated to the 250-entry cap.
    pub ip_addrs_truncated: bool,
    /// The Ethernet speed-cap advisory for this circuit, when one was recorded.
    pub ethernet_cap_badge: Option<EthernetCapBadge>,
    /// Live metrics, or `null` when the daemon's live snapshot has no row for
    /// this circuit — never a zeroed measurement.
    pub live: Option<LiveRow>,
}

/// The live metrics the tree and batch documents publish for one circuit.
///
/// Every value is what the daemon's live map holds: throughput is *delivered*
/// bytes per second (never multiplied by eight), RTT is nanoseconds, packet and
/// retransmit counts come from one sampling interval, and the age is a duration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LiveRow {
    /// Delivered throughput per direction, in bytes per second.
    pub bytes_per_second: DownUpTransit,
    /// Current RTT p50 per direction, in nanoseconds. `null` per direction = no
    /// RTT sample for this circuit.
    pub rtt_current_p50_nanos: DownUpOptionalU64Transit,
    /// Latest QoO score per direction, in 0–100 points. `null` per direction =
    /// insufficient data for that direction.
    pub qoo: QooLatestTransit,
    /// TCP packets in the current sample, per direction (packet count).
    pub tcp_packets: DownUpTransit,
    /// TCP retransmissions in the current sample, per direction (retry count).
    pub tcp_retransmits: DownUpTransit,
    /// Age of this row's last activity, in nanoseconds (a duration, not a
    /// timestamp). `null` = the circuit has not been seen; `0` is a valid age.
    pub last_seen_age_nanos: Option<u64>,
    /// The dataplane that produced this row: `kernel` or `bridge`. `null` = the
    /// producer serving this document does not distinguish dataplanes.
    pub source: Option<String>,
    /// Whether this row is last-good data held while the source was away.
    /// `null` = the producer does not report staleness.
    pub stale: Option<bool>,
}

impl LiveRow {
    /// A live row in this mount's shape, from the values a daemon producer
    /// reports. `source`/`stale` are `None` for a producer that serves one
    /// dataplane and reports no staleness flag.
    pub fn new(
        bytes_per_second: DownUpTransit,
        rtt_current_p50_nanos: DownUpOptionalU64Transit,
        qoo: QooLatestTransit,
        tcp_packets: DownUpTransit,
        tcp_retransmits: DownUpTransit,
        last_seen_age_nanos: Option<u64>,
    ) -> Self {
        Self {
            bytes_per_second,
            rtt_current_p50_nanos,
            qoo,
            tcp_packets,
            tcp_retransmits,
            last_seen_age_nanos,
            source: None,
            stale: None,
        }
    }
}

/// The normalized `/tree/circuits` query echoed in the response body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TreeCircuitsPageQuery {
    /// The selected tree node id.
    pub node_id: String,
    /// Zero-based page index that was served.
    pub page: usize,
    /// Rows per page that was applied, clamped to 1..=250.
    pub page_size: usize,
    /// The search text that was applied, trimmed and lowercased; `null` = no
    /// filter.
    pub search: Option<String>,
    /// The order that was applied.
    pub sort: TreeCircuitSort,
    /// Whether the order runs from largest/last to smallest/first.
    pub descending: bool,
}

/// One paged page of the selected tree node's attached circuits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AttachedPage {
    /// `ok` or `unavailable`, following the mount's status convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable order.
    pub unavailable_reasons: Vec<String>,
    /// The normalized query these rows were produced from.
    pub query: TreeCircuitsPageQuery,
    /// Number of matching circuits before paging. `null` = the source is
    /// unavailable.
    pub total_rows: Option<usize>,
    /// The requested page, or `null` when the source is unavailable. A page past
    /// the end is an empty list, not an error.
    pub rows: Option<Vec<AttachedRow>>,
}

/// The raw `/tree/circuits` query. Enum-shaped values arrive as text so this
/// module can name the accepted values in its 400.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
pub struct TreeCircuitsQuery {
    /// The selected tree node's stable id. Required.
    pub node_id: Option<String>,
    /// Zero-based page index. Defaults to 0.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    pub page_size: Option<usize>,
    /// Case-insensitive text matched against the circuit name and id, the parent
    /// node, and the circuit's device names and IP addresses.
    pub search: Option<String>,
    /// Order: `circuit_name` (default), `last_seen`, `throughput_down` or
    /// `throughput_up`.
    pub sort: Option<String>,
    /// Whether the order runs from largest/last to smallest/first. Defaults to
    /// `true`.
    pub descending: Option<bool>,
}

/// A validated tree read handed to the daemon's reader.
#[derive(Clone, Debug, PartialEq)]
pub struct TreeCircuitsRequest {
    /// The selected tree node's stable id.
    pub node_id: String,
    /// Zero-based page index.
    pub page: usize,
    /// Rows per page, already clamped to 1..=250.
    pub page_size: usize,
    /// Search text, already trimmed; `None` = no filter.
    pub search: Option<String>,
    /// The requested order.
    pub sort: TreeCircuitSort,
    /// Whether the order runs from largest/last to smallest/first.
    pub descending: bool,
}

/// One bounded batch of live circuit metrics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LiveBatch {
    /// `ok` or `unavailable`, following the mount's status convention.
    pub state: String,
    /// Honest reasons for every unavailable section, deduped, in a stable order.
    pub unavailable_reasons: Vec<String>,
    /// Requested circuit ids the daemon's live map had no row for, in request
    /// order. `null` = the source is unavailable, so nothing was looked up.
    pub missing_ids: Option<Vec<String>>,
    /// One row per resolved id, in request order. `null` = the source is
    /// unavailable; `[]` = every requested id was missing.
    pub rows: Option<Vec<LiveCircuitRow>>,
}

/// One resolved live row of a batch request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LiveCircuitRow {
    /// The circuit id this row was requested for.
    pub circuit_id: String,
    /// The circuit's live metrics, in the same shape the tree document uses.
    pub live: LiveRow,
}

/// The raw `/circuits/live` query.
#[derive(Clone, Debug, Default, Deserialize, ToSchema)]
pub struct CircuitsLiveQuery {
    /// A URL-encoded JSON array of circuit ids, for example
    /// `["circuit-1","circuit-2"]`. Between 1 and 250 non-blank ids.
    pub ids: Option<String>,
}

impl TopologyPage {
    /// A topology document this mount cannot produce, naming why.
    pub fn unavailable(request: &TopologyRequest, reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            source: None,
            schema_version: None,
            warnings: Vec::new(),
            writable: false,
            query: TopologyPageQuery {
                page: request.page,
                page_size: request.page_size,
            },
            total_rows: None,
            nodes: None,
        }
    }
}

impl CircuitAncestors {
    /// An ancestor document with no chain, naming why.
    pub fn unavailable(circuit_id: &str, reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            circuit_id: circuit_id.to_string(),
            parent_node_id: None,
            effective_rate_mbps: None,
            sites: None,
        }
    }
}

impl AttachedPage {
    /// A tree page this mount cannot produce, naming why. The normalized query
    /// is still echoed so a client can tell what it asked for.
    pub fn unavailable(request: &TreeCircuitsRequest, reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            query: TreeCircuitsPageQuery::from(request),
            total_rows: None,
            rows: None,
        }
    }
}

impl LiveBatch {
    /// A batch this mount cannot produce, naming why.
    pub fn unavailable(reason: &str) -> Self {
        Self {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![reason.to_string()],
            missing_ids: None,
            rows: None,
        }
    }
}

impl From<&TreeCircuitsRequest> for TreeCircuitsPageQuery {
    fn from(request: &TreeCircuitsRequest) -> Self {
        Self {
            node_id: request.node_id.clone(),
            page: request.page,
            page_size: request.page_size,
            search: request.search.clone(),
            sort: request.sort,
            descending: request.descending,
        }
    }
}

/// Validates the tree query into the read handed to the daemon.
fn tree_request(query: TreeCircuitsQuery) -> Result<TreeCircuitsRequest, String> {
    let node_id = query.node_id.as_deref().map(str::trim).unwrap_or("");
    if node_id.is_empty() {
        return Err("node_id is required: the selected tree node's stable id".to_string());
    }
    let sort = match query.sort.as_deref() {
        Some(raw) => TreeCircuitSort::parse(raw)?,
        None => TreeCircuitSort::CircuitName,
    };
    Ok(TreeCircuitsRequest {
        node_id: node_id.to_string(),
        page: query.page.unwrap_or(0),
        page_size: normalized_page_size(query.page_size),
        search: normalized_search(query.search.as_deref()),
        sort,
        descending: query.descending.unwrap_or(true),
    })
}

/// Decodes and validates the `ids` parameter: a URL-encoded JSON array of
/// circuit ids, one to [`MAX_LIVE_IDS`] of them, none blank, deduplicated in
/// request order.
fn parse_live_ids(raw: Option<&str>) -> Result<Vec<String>, String> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Err(
            "ids is required: a URL-encoded JSON array of circuit ids, for example \
             [\"circuit-1\",\"circuit-2\"]"
                .to_string(),
        );
    };
    let decoded: Vec<String> = serde_json::from_str(raw)
        .map_err(|err| format!("ids must be a JSON array of circuit id strings: {err}"))?;
    if decoded.is_empty() {
        return Err("ids must contain at least one circuit id".to_string());
    }
    if decoded.len() > MAX_LIVE_IDS {
        return Err(format!(
            "ids accepts at most {MAX_LIVE_IDS} circuit ids before deduplication; got {}",
            decoded.len()
        ));
    }
    if decoded.iter().any(|id| id.trim().is_empty()) {
        return Err("ids must not contain blank circuit ids".to_string());
    }
    let mut seen = HashSet::new();
    Ok(decoded
        .into_iter()
        .map(|id| id.trim().to_string())
        .filter(|id| seen.insert(id.clone()))
        .collect())
}

#[utoipa::path(
    get,
    path = "/network/topology",
    summary = "Resolved topology with parents, attachments and overrides",
    description = "Return the daemon's topology-manager read model as a server-paged list of tree nodes ordered by stable node id: each node's current and effective parent, its current, preferred and effective attachment ids and names, and the saved operator override (parent, mode, preference order, and whether the override is live in the runtime topology). The document also carries the runtime snapshot's `source`, its `schema_version`, the snapshot-wide `warnings`, and any failed attachment-health read as a `partial` state with a reason. `writable` is always false: this mount is read-only and publishes no edit affordances. `page` is zero-based, `page_size` defaults to 100 and clamps to 1..=250, and `total_rows` counts the nodes before paging.",
    responses(
        (status = 200, description = "The paged topology read model, with `state` set to ok or partial.", body = TopologyPage),
        (status = 400, description = "Return 400 Bad Request when a paging parameter is not a number.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when a required topology file exists but cannot be read.", body = String),
    ),
    tag = "Topology & Files",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("page" = Option<usize>, Query, description = "Zero-based page index. Defaults to 0.", example = 0),
        ("page_size" = Option<usize>, Query, description = "Rows per page, clamped to 1..=250. Defaults to 100.", example = 100),
    ),
)]
pub async fn network_topology(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<TopologyQuery>,
) -> Result<Json<TopologyPage>, (StatusCode, String)> {
    let request = TopologyRequest {
        page: params.page.unwrap_or(0),
        page_size: normalized_page_size(params.page_size),
    };
    let Some(read) = state.coverage().network_topology else {
        return Ok(Json(TopologyPage::unavailable(
            &request,
            REASON_READER_UNAVAILABLE,
        )));
    };
    let page = read_on_blocking_pool(move || read(request), "Topology").await?;
    page.map(Json).map_err(|reason| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Topology unavailable: {reason}"),
        )
    })
}

#[utoipa::path(
    get,
    path = "/circuit/{circuit_id}/ancestors",
    summary = "A circuit's effective parent chain up to the root",
    description = "Return the ancestor chain of one circuit: the circuit's effective logical parent, then each ancestor's `immediate_parent`, up to and including the dataplane's synthetic root. Every hop carries the stable node id (when the tree has one), the display name, the snapshot-local tree index, a signed id-or-name `hash` join hint and the display-name `lts_site_hash` hint the statistics submission uses (null for the synthetic root, which has no statistics join). Both hashes are Rust-version dependent; the stable node id is the authoritative identity, because a display name may be duplicated. The document also carries the parent node id and the circuit's programmed rate in Mbps (decimal). An unknown circuit answers 404. A resolved circuit whose parent cannot be resolved (missing, ambiguous, a circuit leaf, a broken or out-of-range link, or a cycle) answers 200 with `state: unavailable`, a reason and a null `sites` list — never a partial chain and never a fabricated root.",
    responses(
        (status = 200, description = "The circuit's ancestor chain, or an explicit unavailable document.", body = CircuitAncestors),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 404, description = "Return 404 Not Found if the circuit id is not a known circuit.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon reader fails.", body = String),
    ),
    tag = "Network Map",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("circuit_id" = String, Path, description = "The circuit id to resolve.", example = "circuit123"),
    ),
)]
pub async fn circuit_ancestors(
    Path(circuit_id): Path<String>,
    State(state): State<Arc<ApiState>>,
) -> Result<Json<CircuitAncestors>, (StatusCode, String)> {
    let Some(read) = state.coverage().circuit_ancestors else {
        return Ok(Json(CircuitAncestors::unavailable(
            &circuit_id,
            REASON_READER_UNAVAILABLE,
        )));
    };
    let lookup_id = circuit_id.clone();
    let answer = read_on_blocking_pool(move || read(&lookup_id), "Circuit ancestors").await?;
    match answer {
        Some(document) => Ok(Json(document)),
        None => Err((
            StatusCode::NOT_FOUND,
            format!("No circuit data found for '{circuit_id}'"),
        )),
    }
}

#[utoipa::path(
    get,
    path = "/tree/circuits",
    summary = "Circuits attached to one tree node, with live metrics",
    description = "Return the circuits attached to one selected tree node as a server-paged list: the circuit id and name, the effective parent name, the configured plan in Mbps (decimal), the attached device names and IP addresses (each capped at 250 entries with an explicit truncation flag), the Ethernet speed-cap advisory when one was recorded, and the circuit's live metrics or null when the daemon's live snapshot has no row for it. Live throughput is delivered bytes per second, RTT is nanoseconds with null per direction when there is no sample, QoO is 0-100 score points, packet and retransmit counts are one interval's samples, and the age is a duration in nanoseconds (null = never seen, 0 is a valid age). Rows are filtered by `search`, ordered by `sort` (`circuit_name`, `last_seen`, `throughput_down`, `throughput_up`) and `descending`, then paged; a known node with no attached circuits answers an empty list with `total_rows: 0`, and an unknown node id answers 404.",
    responses(
        (status = 200, description = "The filtered page, the total matching row count before paging, and each row's live metrics.", body = AttachedPage),
        (status = 400, description = "Return 400 Bad Request when `node_id` is missing or blank, `sort` is unknown, or a paging parameter is not a number or boolean.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 404, description = "Return 404 Not Found if `node_id` is not a node in the loaded tree.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon reader fails.", body = String),
    ),
    tag = "Network Map",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("node_id" = String, Query, description = "The selected tree node's stable id. Required.", example = "site-1"),
        ("page" = Option<usize>, Query, description = "Zero-based page index. Defaults to 0.", example = 0),
        ("page_size" = Option<usize>, Query, description = "Rows per page, clamped to 1..=250. Defaults to 100.", example = 100),
        ("search" = Option<String>, Query, description = "Case-insensitive text matched against the circuit name and id, parent node, device names and IP addresses.", example = "tower"),
        ("sort" = Option<String>, Query, description = "Order: circuit_name (default), last_seen, throughput_down or throughput_up.", example = "circuit_name"),
        ("descending" = Option<bool>, Query, description = "Whether the order runs from largest/last to smallest/first. Defaults to true.", example = true),
    ),
)]
pub async fn tree_circuits(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<TreeCircuitsQuery>,
) -> Result<Json<AttachedPage>, (StatusCode, String)> {
    let request = tree_request(params).map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let Some(read) = state.coverage().tree_circuits else {
        return Ok(Json(AttachedPage::unavailable(
            &request,
            REASON_READER_UNAVAILABLE,
        )));
    };
    let node_id = request.node_id.clone();
    let page = read_on_blocking_pool(move || read(request), "Tree circuits").await?;
    match page {
        Some(document) => Ok(Json(document)),
        None => Err((
            StatusCode::NOT_FOUND,
            format!("Unknown tree node id '{node_id}'"),
        )),
    }
}

#[utoipa::path(
    get,
    path = "/circuits/live",
    summary = "Current live metrics for a bounded batch of circuits",
    description = "Return live metrics for one to 250 circuit ids in one request. `ids` is a URL-encoded JSON array of circuit id strings; blank ids are rejected, duplicates are collapsed keeping the first occurrence, and the response preserves the request's order. Each row reports delivered bytes per second, RTT p50 in nanoseconds (null per direction without a sample), QoO in 0-100 score points, TCP packet and retransmit sample counts, and the age of the last activity as a nanosecond duration (null = never seen, 0 is a valid age). Rows also carry the dataplane that produced them (`kernel` or `bridge`) and its staleness flag. Requested ids the live map has no row for are listed in `missing_ids` rather than reported as zeros.",
    responses(
        (status = 200, description = "The resolved rows in request order and the ids that had no row.", body = LiveBatch),
        (status = 400, description = "Return 400 Bad Request when `ids` is absent, is not a JSON array of strings, contains a blank id, or carries more than 250 ids.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the daemon reader fails.", body = String),
    ),
    tag = "Monitoring",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("ids" = String, Query, description = "URL-encoded JSON array of circuit ids, 1..=250 entries, for example [\"circuit-1\",\"circuit-2\"].", example = "[\"circuit-1\"]"),
    ),
)]
pub async fn circuits_live(
    State(state): State<Arc<ApiState>>,
    Query(params): Query<CircuitsLiveQuery>,
) -> Result<Json<LiveBatch>, (StatusCode, String)> {
    let ids = parse_live_ids(params.ids.as_deref())
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let Some(read) = state.coverage().circuits_live else {
        return Ok(Json(LiveBatch::unavailable(REASON_READER_UNAVAILABLE)));
    };
    let batch = read_on_blocking_pool(move || read(ids), "Circuit live metrics").await?;
    Ok(Json(batch))
}

#[cfg(test)]
mod tests {
    use super::{MAX_LIVE_IDS, TreeCircuitSort, TreeCircuitsQuery, parse_live_ids, tree_request};

    #[test]
    fn the_tree_query_requires_a_node_and_clamps_the_page() {
        let refusal = tree_request(TreeCircuitsQuery::default()).expect_err("node_id is required");
        assert!(refusal.starts_with("node_id is required"), "{refusal}");

        let request = tree_request(TreeCircuitsQuery {
            node_id: Some("  site-1  ".to_string()),
            page: Some(2),
            page_size: Some(999),
            search: Some("  tower ".to_string()),
            sort: Some("throughput_down".to_string()),
            descending: None,
        })
        .expect("the query is valid");
        assert_eq!(request.node_id, "site-1");
        assert_eq!(request.page, 2);
        assert_eq!(request.page_size, 250);
        assert_eq!(request.search.as_deref(), Some("tower"));
        assert_eq!(request.sort, TreeCircuitSort::ThroughputDown);
        assert!(request.descending, "the default order is largest first");

        let refusal = tree_request(TreeCircuitsQuery {
            node_id: Some("site-1".to_string()),
            sort: Some("median".to_string()),
            ..TreeCircuitsQuery::default()
        })
        .expect_err("median is not a sort");
        assert!(
            refusal.contains("circuit_name, last_seen, throughput_down or throughput_up"),
            "{refusal}"
        );
    }

    #[test]
    fn the_live_batch_requires_a_json_array_of_ids() {
        let refusal = parse_live_ids(None).expect_err("ids is required");
        assert!(refusal.starts_with("ids is required"), "{refusal}");

        let refusal = parse_live_ids(Some("circuit-1")).expect_err("a bare id is not an array");
        assert!(
            refusal.contains("JSON array of circuit id strings"),
            "{refusal}"
        );

        let refusal = parse_live_ids(Some("[]")).expect_err("an empty batch is not a read");
        assert!(refusal.contains("at least one circuit id"), "{refusal}");

        let refusal = parse_live_ids(Some("[\"c1\",\"  \"]")).expect_err("blank ids are rejected");
        assert!(refusal.contains("blank circuit ids"), "{refusal}");

        let ids = parse_live_ids(Some("[\"c1\",\" c2 \",\"c1\"]")).expect("a valid batch");
        assert_eq!(ids, vec!["c1".to_string(), "c2".to_string()]);
    }

    #[test]
    fn the_live_batch_rejects_more_ids_than_the_cap_before_dedup() {
        let too_many = format!(
            "[{}]",
            (0..=MAX_LIVE_IDS)
                .map(|index| format!("\"c{index}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        let refusal = parse_live_ids(Some(&too_many)).expect_err("251 ids is over the cap");
        assert!(refusal.contains("at most 250"), "{refusal}");

        let at_cap = format!(
            "[{}]",
            (0..MAX_LIVE_IDS)
                .map(|index| format!("\"c{index}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(
            parse_live_ids(Some(&at_cap))
                .expect("250 ids is the cap")
                .len(),
            MAX_LIVE_IDS
        );

        // Deduplication happens AFTER the cap check, so 251 duplicates are still
        // a rejected request rather than a silently short batch.
        let duplicates = format!(
            "[{}]",
            (0..=MAX_LIVE_IDS)
                .map(|_| "\"c1\"".to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(parse_live_ids(Some(&duplicates)).is_err());
    }
}
