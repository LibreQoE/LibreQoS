//! Daemon-side adapters over the shared Ethernet-caps view.
//!
//! The view itself — the wire types, the tier rules, the filters, sorting and
//! paging, and the advisory-file loaders — lives in
//! [`lqos_api::api::ethernet_caps`], so the UI's websocket page, `GET
//! /api/v3/ethernet_caps` and the MCP tool read one implementation. This module
//! keeps only what needs daemon state or daemon types:
//!
//! - the parent-node column, composed from the catalog snapshot the daemon
//!   publishes in memory (the API path reads the same artifact from disk);
//! - the cached impact summary, whose report type belongs to
//!   [`crate::bridge_analytics::impact_tracker`].

use std::collections::HashMap;

use lqos_api::api::{EthernetCapTier, EthernetCapsPage, EthernetCapsPageQuery};
use lqos_config::EthernetCapTargetKind;
use lqos_utils::normalize_circuit_id_key;

/// `circuit_id -> parent node`, from the catalog snapshot the daemon publishes.
///
/// The API path cannot reach this snapshot, so it reads the same
/// `ShapedDevices.csv` artifact instead (see the shared module); both apply the
/// same trim-and-first-wins rule.
fn parent_node_by_circuit_id() -> HashMap<String, String> {
    let catalog = lqos_network_devices::shaped_devices_catalog();
    lqos_api::api::parent_nodes_from_devices(catalog.iter_devices())
}

/// The UI's page: the shared view over the advisory file, with the daemon's
/// published parent nodes.
pub(crate) fn ethernet_caps_page(query: EthernetCapsPageQuery) -> EthernetCapsPage {
    lqos_api::api::ethernet_caps_page(query, &parent_node_by_circuit_id())
}

struct CachedEthernetCapsImpact {
    mtime: Option<std::time::SystemTime>,
    summary: crate::bridge_analytics::impact_tracker::ImpactEthernetCapsSummary,
    capped_circuit_ids: std::collections::HashSet<String>,
}

static ETHERNET_CAPS_IMPACT_CACHE: once_cell::sync::Lazy<
    parking_lot::Mutex<Option<CachedEthernetCapsImpact>>,
> = once_cell::sync::Lazy::new(|| parking_lot::Mutex::new(None));

/// Returns an mtime-cached summary of active Ethernet Caps advisories and the
/// normalized set of auto-capped circuit IDs (zero disk reads on unchanged ticks).
pub(crate) fn ethernet_caps_impact_summary() -> (
    crate::bridge_analytics::impact_tracker::ImpactEthernetCapsSummary,
    std::collections::HashSet<String>,
) {
    let Ok(cfg) = lqos_config::load_config() else {
        return (Default::default(), std::collections::HashSet::new());
    };
    let path = lqos_config::circuit_ethernet_metadata_path(cfg.as_ref());
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();

    {
        let cache = ETHERNET_CAPS_IMPACT_CACHE.lock();
        if let Some(entry) = cache.as_ref()
            && entry.mtime == mtime
        {
            return (entry.summary.clone(), entry.capped_circuit_ids.clone());
        }
    }

    let mut summary = crate::bridge_analytics::impact_tracker::ImpactEthernetCapsSummary::default();
    let mut capped_circuit_ids = std::collections::HashSet::new();

    if let Some(file) = lqos_api::api::advisory_file_tolerant() {
        for advisory in file.circuits {
            if !advisory.auto_capped {
                continue;
            }
            summary.total_capped += 1;
            match advisory.target_kind {
                EthernetCapTargetKind::Circuit => {
                    summary.circuits_capped += 1;
                    capped_circuit_ids.insert(normalize_circuit_id_key(&advisory.circuit_id));
                }
                EthernetCapTargetKind::Node => {
                    summary.nodes_capped += 1;
                }
            }
            match EthernetCapTier::for_speed(advisory.negotiated_ethernet_mbps) {
                EthernetCapTier::TenM => summary.ten_m_count += 1,
                EthernetCapTier::HundredM => summary.hundred_m_count += 1,
                EthernetCapTier::GigPlus => {}
            }
            let diff = (advisory.requested_download_mbps - advisory.applied_download_mbps).max(0.0);
            summary.prevented_overdrive_down_mbps += diff as f64;
        }
    }

    *ETHERNET_CAPS_IMPACT_CACHE.lock() = Some(CachedEthernetCapsImpact {
        mtime,
        summary: summary.clone(),
        capped_circuit_ids: capped_circuit_ids.clone(),
    });
    (summary, capped_circuit_ids)
}
