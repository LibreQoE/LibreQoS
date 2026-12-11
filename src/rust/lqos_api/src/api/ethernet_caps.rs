//! `GET /ethernet_caps`: the Ethernet-capped review data, shared by the UI,
//! the v3 API and the MCP tool.
//!
//! The data is one JSON advisory file the topology import writes (see
//! [`lqos_config::circuit_ethernet_metadata_path`]). This module owns the view
//! over it — the wire types, the tier classification, the filter/sort/paging
//! rules, and the two loaders (lenient for the UI, strict for the API). The
//! daemon composes it with the catalog it publishes; the API reads the same
//! `ShapedDevices.csv` artifact for the parent-node column, because the
//! published in-memory catalog is daemon state this crate cannot reach. That
//! read is cached under the file's (path, length, mtime), and it is skipped
//! entirely when the advisory file is absent. The identity is deliberately
//! cheap rather than airtight: a rewrite that keeps both the length and the
//! mtime is served from the previous column, and there is no TTL.
//!
//! An absent advisory file is a legitimate "no caps recorded" state. A file
//! that exists but cannot be read or parsed is a real failure: the lenient
//! loader keeps the UI's historical empty-page behaviour, and
//! [`ethernet_caps_page_result`] reports it so the API answers 500 instead of
//! pretending nothing is capped.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use axum::Json;
use axum::extract::Query;
use axum::http::StatusCode;
use lqos_config::{
    CircuitEthernetMetadata, CircuitEthernetMetadataFile, ConfigShapedDevices,
    EthernetCapTargetKind, load_config,
};
use lqos_utils::normalize_circuit_id_key;
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;

const DEFAULT_ETHERNET_CAPS_PAGE_SIZE: usize = 100;
const MAX_ETHERNET_CAPS_PAGE_SIZE: usize = 250;

fn deserialize_optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum MaybeString {
        String(String),
        Null,
    }

    Ok(match Option::<MaybeString>::deserialize(deserializer)? {
        Some(MaybeString::String(value)) => Some(value),
        Some(MaybeString::Null) | None => None,
    })
}

/// Normalized Ethernet-cap tier used by UI badges and filters.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub enum EthernetCapTier {
    TenM,
    HundredM,
    GigPlus,
}

impl EthernetCapTier {
    /// Returns the short operator-facing label for this Ethernet tier.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::TenM => "10M",
            Self::HundredM => "100M",
            Self::GigPlus => "1G",
        }
    }

    /// Classifies a negotiated Ethernet speed in Mbps into its tier.
    pub const fn for_speed(negotiated_ethernet_mbps: u64) -> Self {
        match negotiated_ethernet_mbps {
            0..=10 => Self::TenM,
            11..=100 => Self::HundredM,
            _ => Self::GigPlus,
        }
    }
}

/// Compact Ethernet-cap badge payload for circuit tables and detail views.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, ToSchema)]
pub struct EthernetCapBadge {
    /// Normalized tier used for styling and filtering.
    pub tier: EthernetCapTier,
    /// Short display label such as `10M`, `100M`, or `1G`.
    pub tier_label: String,
    /// Negotiated Ethernet speed in Mbps reported by the limiting interface.
    pub negotiated_ethernet_mbps: u64,
    /// Requested download max before the cap was applied.
    pub requested_download_mbps: f32,
    /// Requested upload max before the cap was applied.
    pub requested_upload_mbps: f32,
    /// Applied download max after the cap.
    pub applied_download_mbps: f32,
    /// Applied upload max after the cap.
    pub applied_upload_mbps: f32,
}

/// Server-side paging/filter query for the Ethernet caps review page.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, ToSchema)]
pub struct EthernetCapsPageQuery {
    /// Zero-based page index.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250.
    pub page_size: Option<usize>,
    /// Case-insensitive text matched against the row's searchable fields.
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    pub search: Option<String>,
    /// Tier filter; every tier is included when omitted.
    pub tier: Option<EthernetCapTier>,
}

/// One Ethernet-limited circuit or topology-node row for the review page.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, ToSchema)]
pub struct EthernetCapsPageRow {
    /// Stable circuit identifier retained for clients that only understand circuit rows.
    pub circuit_id: String,
    /// Human-facing circuit name retained for clients that only understand circuit rows.
    pub circuit_name: String,
    /// Whether this row represents a circuit or topology node (`Circuit` or `Node`).
    #[schema(value_type = String)]
    pub target_kind: EthernetCapTargetKind,
    /// Stable target identifier used for deep-linking.
    pub target_id: String,
    /// Human-facing target name.
    pub target_name: String,
    /// Parent node from shaped devices when available.
    pub parent_node: String,
    /// Compact warning badge metadata.
    pub badge: EthernetCapBadge,
    /// Device name that supplied the limiting Ethernet speed when known.
    pub limiting_device_name: Option<String>,
    /// Interface name that supplied the limiting Ethernet speed when known.
    pub limiting_interface_name: Option<String>,
}

/// A server-paged slice of Ethernet-capped circuits.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, ToSchema)]
pub struct EthernetCapsPage {
    /// The normalized query that produced this page.
    pub query: EthernetCapsPageQuery,
    /// Total rows matching the query before paging.
    pub total_rows: usize,
    /// Page rows after filtering and paging.
    pub rows: Vec<EthernetCapsPageRow>,
}

/// The request parameters of `GET /ethernet_caps`.
#[derive(Debug, Deserialize)]
pub struct EthernetCapsQuery {
    /// Zero-based page index. Defaults to 0.
    pub page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    pub page_size: Option<usize>,
    /// Case-insensitive text matched against the target, parent node, tier
    /// label, limiting device and interface.
    pub search: Option<String>,
    /// Tier filter: `TenM`, `HundredM` or `GigPlus`.
    pub tier: Option<String>,
}

fn normalized_page_size(query: &EthernetCapsPageQuery) -> usize {
    query
        .page_size
        .unwrap_or(DEFAULT_ETHERNET_CAPS_PAGE_SIZE)
        .clamp(1, MAX_ETHERNET_CAPS_PAGE_SIZE)
}

fn advisory_to_badge(advisory: &CircuitEthernetMetadata) -> Option<EthernetCapBadge> {
    if !advisory.auto_capped {
        return None;
    }

    let tier = EthernetCapTier::for_speed(advisory.negotiated_ethernet_mbps);
    Some(EthernetCapBadge {
        tier: tier.clone(),
        tier_label: tier.label().to_string(),
        negotiated_ethernet_mbps: advisory.negotiated_ethernet_mbps,
        requested_download_mbps: advisory.requested_download_mbps,
        requested_upload_mbps: advisory.requested_upload_mbps,
        applied_download_mbps: advisory.applied_download_mbps,
        applied_upload_mbps: advisory.applied_upload_mbps,
    })
}

/// Reads the advisory file, distinguishing "nothing recorded" from a failure.
///
/// `Ok(None)` is an absent file — the import has simply never capped anything.
/// `Err` is a file that exists but cannot be read or parsed, or a config the
/// process cannot load; the API reports that instead of answering an empty page.
pub fn advisory_file() -> Result<Option<CircuitEthernetMetadataFile>, String> {
    let config =
        load_config().map_err(|err| format!("unable to load the LibreQoS config: {err}"))?;
    let path = lqos_config::circuit_ethernet_metadata_path(config.as_ref());
    match std::fs::read(&path) {
        Ok(payload) => serde_json::from_slice(&payload)
            .map(Some)
            .map_err(|err| format!("unable to parse {}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("unable to read {}: {err}", path.display())),
    }
}

/// The UI's loader: every failure reads as "no caps recorded", as it always has.
pub fn advisory_file_tolerant() -> Option<CircuitEthernetMetadataFile> {
    advisory_file().ok().flatten()
}

/// The `circuit_id -> parent node` column the page carries, from any device
/// rows a caller already holds.
///
/// One rule for both sources: the daemon passes its published catalog, and the
/// API passes the `ShapedDevices.csv` rows it loads.
pub fn parent_nodes_from_devices<'a>(
    devices: impl IntoIterator<Item = &'a lqos_config::ShapedDevice>,
) -> HashMap<String, String> {
    let mut parent_nodes = HashMap::new();
    for device in devices {
        let circuit_id = device.circuit_id.trim();
        if circuit_id.is_empty() {
            continue;
        }
        parent_nodes
            .entry(circuit_id.to_string())
            .or_insert_with(|| device.parent_node.trim().to_string());
    }
    parent_nodes
}

/// The parent-node column, with the `ShapedDevices.csv` identity it came from.
struct CachedParentNodes {
    path: PathBuf,
    len: u64,
    mtime: Option<SystemTime>,
    parent_nodes: HashMap<String, String>,
}

/// The last parent-node column, re-read only when `ShapedDevices.csv` changes.
///
/// The identity is (path, length, mtime) — the same shape the daemon's
/// Ethernet-caps impact cache keys the advisory file on. A hit costs one
/// metadata read and a clone of the map, and skips the CSV parse; it does not
/// avoid the clone. The identity cannot see a same-length rewrite that keeps
/// the mtime, and there is no TTL, so such a rewrite is served from the
/// previous column until a later real change.
static PARENT_NODE_CACHE: LazyLock<Mutex<Option<CachedParentNodes>>> =
    LazyLock::new(|| Mutex::new(None));

/// The cached column for the file at `path`, calling `load` only when that file
/// is not the one the column was built from.
///
/// Only a completed load enters the cache: `load` returns `None` when the CSV
/// could not be read, and that failure is answered with an empty column without
/// being cached, so a CSV that is fixed behind the same identity is picked up
/// on the next request instead of waiting for an mtime change.
fn cached_parent_nodes(
    path: &Path,
    len: u64,
    mtime: Option<SystemTime>,
    load: impl FnOnce() -> Option<HashMap<String, String>>,
) -> HashMap<String, String> {
    {
        let cache = PARENT_NODE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.as_ref()
            && entry.path == path
            && entry.len == len
            && entry.mtime == mtime
        {
            return entry.parent_nodes.clone();
        }
    }
    // The load reads a file, so it runs outside the lock: a concurrent request
    // parses the old column rather than waiting on this one, and the last
    // finished load wins.
    let Some(parent_nodes) = load() else {
        // A failed load is not a column: caching it would serve an empty parent
        // until the identity changed, so the next request retries.
        return HashMap::new();
    };
    *PARENT_NODE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(CachedParentNodes {
        path: path.to_path_buf(),
        len,
        mtime,
        parent_nodes: parent_nodes.clone(),
    });
    parent_nodes
}

/// The parent-node column for the API path.
///
/// The daemon's UI path composes this view with the catalog snapshot it
/// publishes in memory. That snapshot is daemon state `lqos_api` cannot reach
/// without a new state handle, so the API reads the same `ShapedDevices.csv`
/// artifact the catalog is built from, through [`cached_parent_nodes`]. A
/// missing or unreadable CSV yields an empty column, never a failed page: the
/// caps rows do not depend on it. Only a successful read is cached, so a CSV
/// that becomes readable again is picked up on the next request.
fn parent_nodes_from_config() -> HashMap<String, String> {
    let Ok(config) = load_config() else {
        return HashMap::new();
    };
    let path = ConfigShapedDevices::path_for_config(config.as_ref());
    let Ok(metadata) = std::fs::metadata(&path) else {
        return HashMap::new();
    };
    cached_parent_nodes(&path, metadata.len(), metadata.modified().ok(), || {
        let catalog = ConfigShapedDevices::load_for_config(config.as_ref()).ok()?;
        Some(parent_nodes_from_devices(catalog.devices.iter()))
    })
}

fn sort_rank(tier: &EthernetCapTier) -> u8 {
    match tier {
        EthernetCapTier::TenM => 0,
        EthernetCapTier::HundredM => 1,
        EthernetCapTier::GigPlus => 2,
    }
}

fn advisory_to_page_row(
    advisory: &CircuitEthernetMetadata,
    parent_nodes: &HashMap<String, String>,
) -> Option<EthernetCapsPageRow> {
    let badge = advisory_to_badge(advisory)?;
    let target_id = advisory.target_id_or_circuit_id().to_string();
    let target_name = advisory.target_name_or_circuit_name().to_string();
    let parent_node = if advisory.target_kind == EthernetCapTargetKind::Circuit {
        parent_nodes
            .get(&advisory.circuit_id)
            .cloned()
            .unwrap_or_default()
    } else {
        String::new()
    };

    Some(EthernetCapsPageRow {
        circuit_id: advisory.circuit_id.clone(),
        circuit_name: advisory.circuit_name.clone(),
        target_kind: advisory.target_kind.clone(),
        target_id,
        target_name,
        parent_node,
        badge,
        limiting_device_name: advisory.limiting_device_name.clone(),
        limiting_interface_name: advisory.limiting_interface_name.clone(),
    })
}

/// Returns a compact badge map keyed by circuit ID for Ethernet auto-capped circuits.
pub fn ethernet_cap_badge_map() -> HashMap<String, EthernetCapBadge> {
    let mut badges = HashMap::new();
    let Some(file) = advisory_file_tolerant() else {
        return badges;
    };
    for advisory in file.circuits {
        if advisory.target_kind != EthernetCapTargetKind::Circuit {
            continue;
        }
        let Some(badge) = advisory_to_badge(&advisory) else {
            continue;
        };
        badges.insert(normalize_circuit_id_key(&advisory.circuit_id), badge);
    }
    badges
}

/// Finds one Ethernet advisory for the requested circuit and matching shaped-device IDs.
pub fn ethernet_advisory_for_circuit(
    circuit_id: &str,
    device_ids: &std::collections::HashSet<&str>,
) -> Option<CircuitEthernetMetadata> {
    let file = advisory_file_tolerant()?;
    file.circuits.into_iter().find(|entry| {
        entry.target_kind == EthernetCapTargetKind::Circuit
            && entry.auto_capped
            && entry.circuit_id.eq_ignore_ascii_case(circuit_id)
            && entry
                .device_ids
                .iter()
                .any(|device_id| device_ids.contains(device_id.as_str()))
    })
}

/// Builds one filtered, sorted, paged slice of the review data.
///
/// The query echo and paging normalization live here, so the lenient and strict
/// entry points cannot disagree about what a page means.
fn page_from(
    file: Option<CircuitEthernetMetadataFile>,
    query: EthernetCapsPageQuery,
    parent_nodes: &HashMap<String, String>,
) -> EthernetCapsPage {
    let page = query.page.unwrap_or(0);
    let page_size = normalized_page_size(&query);
    let search = query
        .search
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_lowercase();

    let mut rows = Vec::new();
    if let Some(file) = file {
        for advisory in file.circuits {
            let Some(row) = advisory_to_page_row(&advisory, parent_nodes) else {
                continue;
            };
            if let Some(filter_tier) = query.tier.as_ref()
                && &row.badge.tier != filter_tier
            {
                continue;
            }
            if !search.is_empty() {
                let limiting_device = row.limiting_device_name.as_deref().unwrap_or("");
                let limiting_interface = row.limiting_interface_name.as_deref().unwrap_or("");
                if !row.target_id.to_lowercase().contains(&search)
                    && !row.target_name.to_lowercase().contains(&search)
                    && !row.parent_node.to_lowercase().contains(&search)
                    && !row.badge.tier_label.to_lowercase().contains(&search)
                    && !limiting_device.to_lowercase().contains(&search)
                    && !limiting_interface.to_lowercase().contains(&search)
                {
                    continue;
                }
            }
            rows.push(row);
        }
    }

    rows.sort_by(|left, right| {
        sort_rank(&left.badge.tier)
            .cmp(&sort_rank(&right.badge.tier))
            .then_with(|| left.target_name.cmp(&right.target_name))
            .then_with(|| left.target_id.cmp(&right.target_id))
    });

    let total_rows = rows.len();
    let start = page.saturating_mul(page_size);
    let rows = if start >= total_rows {
        Vec::new()
    } else {
        let end = (start + page_size).min(total_rows);
        rows[start..end].to_vec()
    };

    EthernetCapsPage {
        query: EthernetCapsPageQuery {
            page: Some(page),
            page_size: Some(page_size),
            search: if search.is_empty() {
                None
            } else {
                query.search
            },
            tier: query.tier,
        },
        total_rows,
        rows,
    }
}

/// Returns one filtered, sorted page of Ethernet-limited circuits for operator review.
///
/// The UI's entry point: the daemon supplies the parent-node map it publishes,
/// and an unreadable artifact answers an empty page, as it always has.
pub fn ethernet_caps_page(
    query: EthernetCapsPageQuery,
    parent_nodes: &HashMap<String, String>,
) -> EthernetCapsPage {
    page_from(advisory_file_tolerant(), query, parent_nodes)
}

/// The API's entry point: the same page, with a read or parse failure reported
/// and the parent column read only when there is an advisory to name.
///
/// The advisory file is loaded first, so an absent file answers the empty page
/// without touching `ShapedDevices.csv` at all.
pub fn ethernet_caps_page_result(query: EthernetCapsPageQuery) -> Result<EthernetCapsPage, String> {
    Ok(page_with_parent_nodes(
        advisory_file()?,
        query,
        parent_nodes_from_config,
    ))
}

/// One page, reading the parent column only when the advisory file listed
/// something.
fn page_with_parent_nodes(
    advisory: Option<CircuitEthernetMetadataFile>,
    query: EthernetCapsPageQuery,
    load_parent_nodes: impl FnOnce() -> HashMap<String, String>,
) -> EthernetCapsPage {
    let parent_nodes = match &advisory {
        Some(_) => load_parent_nodes(),
        None => HashMap::new(),
    };
    page_from(advisory, query, &parent_nodes)
}

/// The `tier` query value as [`EthernetCapTier`] names it, or a readable refusal.
fn parse_tier(raw: Option<&str>) -> Result<Option<EthernetCapTier>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    match raw {
        "TenM" => Ok(Some(EthernetCapTier::TenM)),
        "HundredM" => Ok(Some(EthernetCapTier::HundredM)),
        "GigPlus" => Ok(Some(EthernetCapTier::GigPlus)),
        other => Err(format!(
            "tier must be one of TenM, HundredM or GigPlus; got {other:?}"
        )),
    }
}

#[utoipa::path(
    get,
    path = "/ethernet_caps",
    summary = "List Ethernet-capped circuits and topology nodes",
    description = "Return the topology import's Ethernet-cap advisories as a server-paged list: the circuits and topology nodes whose negotiated Ethernet speed reduced their configured rate, with the limiting device and interface, the requested and applied rates, and the normalized tier (10M, 100M, 1G). Rows are filtered by `tier` and by `search` (case-insensitive substring over the target id and name, the parent node, the tier label, and the limiting device and interface), then sorted by tier and name, then paged. An absent advisory file means no caps were recorded and answers an empty page with `total_rows: 0`; a file that exists but cannot be read or parsed answers 500 rather than a silent empty page.",
    responses(
        (status = 200, description = "The filtered page and the total row count before paging.", body = EthernetCapsPage),
        (status = 400, description = "Return 400 Bad Request when `tier` is not one of TenM, HundredM or GigPlus, or a parameter is not a number.", body = String),
        (status = 401, description = "Return 401 Unauthorized if the local API key is missing or invalid.", body = String),
        (status = 500, description = "Return 500 Internal Server Error when the advisory file or the LibreQoS config cannot be read.", body = String),
    ),
    tag = "Topology & Files",
    params(
        ("x-bearer" = String, Header, description = "A named or legacy local API key.", example = "lqos_api_<uuid>_<secret>"),
        ("page" = Option<usize>, Query, description = "Zero-based page index. Defaults to 0.", example = 0),
        ("page_size" = Option<usize>, Query, description = "Rows per page, clamped to 1..=250. Defaults to 100.", example = 100),
        ("search" = Option<String>, Query, description = "Case-insensitive text matched against target id/name, parent node, tier label, limiting device and interface.", example = "tower"),
        ("tier" = Option<String>, Query, description = "Tier filter: TenM, HundredM or GigPlus. Omitted means every tier.", example = "TenM"),
    ),
)]
pub async fn ethernet_caps(
    Query(params): Query<EthernetCapsQuery>,
) -> Result<Json<EthernetCapsPage>, (StatusCode, String)> {
    let tier = parse_tier(params.tier.as_deref())
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let query = EthernetCapsPageQuery {
        page: params.page,
        page_size: params.page_size,
        search: params.search,
        tier,
    };

    // The advisory file load reaches the config and the filesystem, and (when
    // there is something to name) the parent-node column parses
    // ShapedDevices.csv, so it runs on the blocking pool rather than stalling a
    // runtime worker.
    let loaded = tokio::task::spawn_blocking(move || ethernet_caps_page_result(query))
        .await
        .map_err(|join_error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Ethernet caps unavailable: the loader failed: {join_error}"),
            )
        })?;

    loaded
        .map(Json)
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, format!("Ethernet caps unavailable: {err}")))
}

#[cfg(test)]
mod tests {
    use super::{
        EthernetCapTargetKind, EthernetCapTier, EthernetCapsPageQuery, advisory_to_page_row,
        cached_parent_nodes, page_with_parent_nodes, parse_tier, sort_rank,
    };
    use lqos_config::CircuitEthernetMetadata;
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    /// The parent column is parsed once per file identity, so a repeat request
    /// (the API and the MCP tool are repeatable) does not re-read the CSV.
    #[test]
    fn the_parent_column_is_read_once_per_shaped_devices_identity() {
        let path = std::path::Path::new("/tmp/lqos-parent-cache-fixture.csv");
        let first_identity = Some(SystemTime::UNIX_EPOCH);
        let loads = Cell::new(0usize);
        let load = || {
            loads.set(loads.get() + 1);
            let parent = if loads.get() == 1 {
                "North Ridge"
            } else {
                "South Ridge"
            };
            Some(HashMap::from([(
                "circ-alpha".to_string(),
                parent.to_string(),
            )]))
        };

        let first = cached_parent_nodes(path, 10, first_identity, load);
        assert_eq!(loads.get(), 1);
        assert_eq!(first["circ-alpha"], "North Ridge");

        let second = cached_parent_nodes(path, 10, first_identity, load);
        assert_eq!(loads.get(), 1, "the same file identity is not parsed again");
        assert_eq!(second["circ-alpha"], "North Ridge");

        // The import rewrote the file: a new mtime is a new identity.
        let rewritten = cached_parent_nodes(
            path,
            10,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            load,
        );
        assert_eq!(loads.get(), 2, "a rewritten file is parsed again");
        assert_eq!(rewritten["circ-alpha"], "South Ridge");

        // A different length is a different file too, even at the same mtime.
        let _ = cached_parent_nodes(
            path,
            11,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            load,
        );
        assert_eq!(loads.get(), 3, "a different length is a different file");

        // And so is the other CSV the config can name (`ShapedDevices.csv` vs
        // `ShapedDevices.insight.csv`) at the same length and mtime.
        let other_path = std::path::Path::new("/tmp/lqos-parent-cache-fixture.insight.csv");
        let other = cached_parent_nodes(
            other_path,
            11,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            load,
        );
        assert_eq!(loads.get(), 4, "a different path is a different file");
        assert_eq!(other["circ-alpha"], "South Ridge");
    }

    /// A failed load is not cached: a file that becomes readable again under
    /// the same identity is parsed on the next request, not served blank.
    #[test]
    fn a_failed_parent_load_is_not_cached() {
        let path = std::path::Path::new("/tmp/lqos-parent-cache-fixture-failed.csv");
        let identity = Some(SystemTime::UNIX_EPOCH);
        let loads = Cell::new(0usize);

        let failed = cached_parent_nodes(path, 10, identity, || {
            loads.set(loads.get() + 1);
            None
        });
        assert!(failed.is_empty(), "a failed load is an empty column");
        assert_eq!(loads.get(), 1);

        // Same identity, and now the read works: the failure must not be what
        // the cache remembers.
        let fixed = cached_parent_nodes(path, 10, identity, || {
            loads.set(loads.get() + 1);
            Some(HashMap::from([(
                "circ-alpha".to_string(),
                "North Ridge".to_string(),
            )]))
        });
        assert_eq!(loads.get(), 2, "the retry parses the file again");
        assert_eq!(fixed["circ-alpha"], "North Ridge");

        // Only that successful load is cached.
        let third = cached_parent_nodes(path, 10, identity, || {
            loads.set(loads.get() + 1);
            Some(HashMap::from([(
                "circ-alpha".to_string(),
                "South Ridge".to_string(),
            )]))
        });
        assert_eq!(loads.get(), 2, "the successful load is served from cache");
        assert_eq!(third["circ-alpha"], "North Ridge");
    }

    /// An absent advisory file means "nothing recorded": the page is empty and
    /// the CSV is never read, so a node without advisories pays no parse and
    /// logs nothing per request.
    #[test]
    fn an_absent_advisory_file_never_reads_the_shaped_devices() {
        let loaded = Cell::new(false);
        let page = page_with_parent_nodes(
            None,
            EthernetCapsPageQuery {
                page: None,
                page_size: None,
                search: None,
                tier: None,
            },
            || {
                loaded.set(true);
                HashMap::new()
            },
        );

        assert!(
            !loaded.get(),
            "an absent advisory file must not load the parent column"
        );
        assert_eq!(page.total_rows, 0);
        assert!(page.rows.is_empty());
    }

    #[test]
    fn ethernet_cap_tier_classifies_expected_speeds() {
        assert_eq!(EthernetCapTier::for_speed(10), EthernetCapTier::TenM);
        assert_eq!(EthernetCapTier::for_speed(100), EthernetCapTier::HundredM);
        assert_eq!(EthernetCapTier::for_speed(1000), EthernetCapTier::GigPlus);
    }

    #[test]
    fn ethernet_cap_sort_rank_prioritizes_low_speed_tiers() {
        assert!(sort_rank(&EthernetCapTier::TenM) < sort_rank(&EthernetCapTier::HundredM));
        assert!(sort_rank(&EthernetCapTier::HundredM) < sort_rank(&EthernetCapTier::GigPlus));
    }

    #[test]
    fn the_query_string_tier_parser_accepts_the_three_names_only() {
        assert_eq!(parse_tier(None), Ok(None));
        assert_eq!(parse_tier(Some("TenM")), Ok(Some(EthernetCapTier::TenM)));
        assert_eq!(
            parse_tier(Some("HundredM")),
            Ok(Some(EthernetCapTier::HundredM))
        );
        assert_eq!(
            parse_tier(Some("GigPlus")),
            Ok(Some(EthernetCapTier::GigPlus))
        );
        let error = parse_tier(Some("10m")).expect_err("a label spelling is not a tier name");
        assert!(
            error.contains("TenM, HundredM or GigPlus"),
            "the refusal names the accepted values: {error}"
        );
    }

    #[test]
    fn topology_node_advisory_becomes_a_node_page_row() {
        let advisory = CircuitEthernetMetadata {
            target_kind: EthernetCapTargetKind::Node,
            target_id: "uisp:device:ap-1".to_string(),
            target_name: "AP One".to_string(),
            circuit_id: "uisp:device:ap-1".to_string(),
            circuit_name: "AP One".to_string(),
            negotiated_ethernet_mbps: 100,
            requested_download_mbps: 500.0,
            requested_upload_mbps: 200.0,
            applied_download_mbps: 94.0,
            applied_upload_mbps: 94.0,
            auto_capped: true,
            ..Default::default()
        };

        let row = advisory_to_page_row(&advisory, &HashMap::new())
            .expect("auto-capped topology node should appear on the page");

        assert_eq!(row.target_kind, EthernetCapTargetKind::Node);
        assert_eq!(row.target_id, "uisp:device:ap-1");
        assert_eq!(row.target_name, "AP One");
        assert!(row.parent_node.is_empty());
    }
}
