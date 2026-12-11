//! `[maintenance_window]` — the control-plane publish gate (bead `lqos-8h8`).
//!
//! The broker's `step()` HOLDS a PAUSE-class publish while the site-local window
//! is CLOSED, and re-evaluates each tick; at window-open / force / break-glass it
//! emits. The ENGINE is untouched (card `docs/lqos_maintenance_window_card.md`).
//!
//! ## The predicate is the DERIVED TWIN (§14 pin 2)
//! The pause class is derived from the emitted `DataplaneTransaction` (the
//! `DiffOutcome.delta`) via the SAME SHARED shape predicates the producer uses
//! (`bulk_shape_threshold_for` / `churn_is_full_world_for`), NOT a prose list.
//! Anything unmodelled ⇒ PAUSE-FREE (never a false-defer — §14 pin 1).
//!
//! ## The PRUNED pause set (§14 pin 3)
//! `lpm_delta` (G3) and the same-owner reparent (G1-L2) are PAUSE-FREE and are
//! NOT in the set. A pure rate refresh over the full-world op bound is also
//! PAUSE-FREE (the rate-only guard; class-producing checks still win). The
//! current class set: full-world bulk/reload · `Baseline` · capacity regrow ·
//! kind flip (G2) · the shard-set change (`>4G` add / boundary-crossing re-rate).
//!
//! ## Q10 hole (§14 pin 4) — DOCUMENTED
//! A span-changing reparent is pause-class but the broker has NO ownership input
//! to distinguish it from a pause-free same-owner reparent, so it is NOT
//! classified here (deferring it would false-defer a same-owner move = the §12
//! revert). It stays an ENGINE-side pause. Closing the hole needs the broker to
//! carry the placement/ownership bundle the engine's `content.ownership` has.

use lqos_dataplane_types::{
    ApplyMode, DataplaneInnerOp, DataplaneLeafAqm, DataplaneLeafOp, DataplaneTransaction, LeafRow,
    ReparentPlan, churn_is_full_world_for, classify_reparent_plan, compute_owner_sets,
    is_pure_reparent_and_rates, policy3_owner_set_violation,
};
pub use lqos_dataplane_types::SHARD_CEILING_KBPS;
use std::collections::{BTreeMap, HashMap};

/// The conservative full-world install+drain pause upper bound (the R3 path sets
/// both deadlines; `bridge_rs/config.rs` hard caps: 120 s install + 60 s drain).
/// Used for `max_pause_ms` until a shared/measured base+marginal exists.
pub const FULL_WORLD_INSTALL_MAX_MS: u64 = 120_000;
pub const FULL_WORLD_DRAIN_MAX_MS: u64 = 60_000;
pub const FULL_WORLD_PAUSE_UPPER_MS: u64 = FULL_WORLD_INSTALL_MAX_MS + FULL_WORLD_DRAIN_MAX_MS;

/// The DERIVED pause class of an emitted delta. A shape NOT in this set is
/// PAUSE-FREE and is never deferred (§14 pin 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseClass {
    /// A full-world bulk / full reload (the op count exceeds the SHARED
    /// threshold).
    FullWorld,
    /// `apply_mode == Baseline` — the complete-world install.
    Baseline,
    /// A circuit-capacity regrow (the `>4G` add cap).
    CapacityRegrow,
    /// A leaf AQM kind flip (G2). Auto-cake covers the frequent runtime kind
    /// transitions hitless; a deliberate config kind change is rare.
    KindFlip,
    /// A shard-set change: a `>4G` add, or a re-rate crossing the `4G` shard
    /// boundary (either direction).
    ShardSetChange,
    /// A SPAN-CHANGING reparent: a re-parent that changes a node's descendant
    /// OWNER set (the engine's `f3b_reparent_owner_set_belt`). A same-owner
    /// reparent (the owner set is unchanged) is PAUSE-FREE.
    Reparent,
}

impl PauseClass {
    /// A short operator-facing label for the pending banner.
    pub fn label(self) -> &'static str {
        match self {
            PauseClass::FullWorld => "full-world bulk/reload",
            PauseClass::Baseline => "Baseline (full-world install)",
            PauseClass::CapacityRegrow => "capacity regrow",
            PauseClass::KindFlip => "queue-kind flip",
            PauseClass::ShardSetChange => "shard-set change",
            PauseClass::Reparent => "span-changing reparent",
        }
    }

    /// The conservative predicted pause upper bound, or `None` when there is no
    /// measured bound (the class stays gated). Only the full-world paths have a
    /// conservative install+drain cap today; the other classes remain held.
    pub fn predicted_pause_ms(self) -> Option<u64> {
        match self {
            PauseClass::FullWorld | PauseClass::Baseline => Some(FULL_WORLD_PAUSE_UPPER_MS),
            _ => None,
        }
    }
}

/// `lqos-8h8` (a): does `delta` REPARENT a node such that a descendant OWNER set
/// changes — the engine's `f3b_reparent_owner_set_belt` predicate, called on the
/// SAME shared functions (`compute_owner_sets` / `policy3_owner_set_violation`).
/// The owner map comes from the applied-state report (`AppliedState::owners`); an
/// EMPTY map ⇒ inert (a pre-owner bridge).
pub fn reparent_spans_owners(
    applied: &DataplaneTransaction,
    owners: &BTreeMap<String, u16>,
    delta: &DataplaneTransaction,
) -> bool {
    if owners.is_empty() {
        return false;
    }
    let applied_inner_parents: HashMap<String, String> = applied
        .inner_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneInnerOp::Upsert {
                node_id,
                parent_node_id,
                ..
            } => Some((node_id.clone(), parent_node_id.clone())),
            _ => None,
        })
        .collect();
    let applied_leaf_parent: HashMap<&str, &str> = applied
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert {
                circuit_id,
                parent_node_id,
                ..
            } => Some((circuit_id.as_str(), parent_node_id.as_str())),
            _ => None,
        })
        .collect();
    let reparented_leaves: HashMap<&str, &str> = delta
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert {
                circuit_id,
                parent_node_id,
                ..
            } if applied_leaf_parent
                .get(circuit_id.as_str())
                .is_some_and(|p| p != parent_node_id) =>
            {
                Some((circuit_id.as_str(), parent_node_id.as_str()))
            }
            DataplaneLeafOp::Move {
                circuit_id,
                new_parent_node_id,
            } => Some((circuit_id.as_str(), new_parent_node_id.as_str())),
            _ => None,
        })
        .collect();
    let mut successor_inner = applied_inner_parents.clone();
    for op in &delta.inner_ops {
        match op {
            DataplaneInnerOp::Upsert {
                node_id,
                parent_node_id,
                ..
            } => {
                successor_inner.insert(node_id.clone(), parent_node_id.clone());
            }
            DataplaneInnerOp::Move {
                node_id,
                new_parent_node_id,
            } => {
                successor_inner.insert(node_id.clone(), new_parent_node_id.clone());
            }
            _ => {}
        }
    }
    let rows: Vec<LeafRow> = applied
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert {
                circuit_id,
                parent_node_id,
                ..
            } => {
                // Match the engine's fail-closed sentinel: an UNRESOLVED owner is
                // `u16::MAX` (never skipped) so the owner sets are byte-exact
                // against the engine's `compute_owner_sets` input.
                let worker = owners.get(circuit_id).copied().unwrap_or(u16::MAX);
                Some((circuit_id.clone(), parent_node_id.clone(), worker))
            }
            _ => None,
        })
        .collect();
    let owner_sets = compute_owner_sets(&rows, &applied_inner_parents);
    let successor_rows: Vec<LeafRow> = rows
        .iter()
        .map(|(name, parent, owner)| match reparented_leaves.get(name.as_str()) {
            Some(new_parent) => (name.clone(), (*new_parent).to_string(), *owner),
            None => (name.clone(), parent.clone(), *owner),
        })
        .collect();
    let successor_sets = compute_owner_sets(&successor_rows, &successor_inner);
    policy3_owner_set_violation(&owner_sets, &successor_sets).is_some()
}

/// Shared pure-reparent classification for the broker, calling the exact same
/// `classify_reparent_plan` used by the engine's `publish_driver.rs`.
pub fn classify_broker_reparent_plan(
    applied: &DataplaneTransaction,
    owners: &BTreeMap<String, u16>,
    delta: &DataplaneTransaction,
) -> ReparentPlan {
    let applied_inner_parents: HashMap<String, String> = applied
        .inner_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneInnerOp::Upsert {
                node_id,
                parent_node_id,
                ..
            } => Some((node_id.clone(), parent_node_id.clone())),
            _ => None,
        })
        .collect();
    let applied_leaf_parent: HashMap<&str, &str> = applied
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert {
                circuit_id,
                parent_node_id,
                ..
            } => Some((circuit_id.as_str(), parent_node_id.as_str())),
            _ => None,
        })
        .collect();
    let reparented_leaves: HashMap<String, String> = delta
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert {
                circuit_id,
                parent_node_id,
                ..
            } if applied_leaf_parent
                .get(circuit_id.as_str())
                .is_some_and(|p| p != parent_node_id) =>
            {
                Some((circuit_id.clone(), parent_node_id.clone()))
            }
            DataplaneLeafOp::Move {
                circuit_id,
                new_parent_node_id,
            } => Some((circuit_id.clone(), new_parent_node_id.clone())),
            _ => None,
        })
        .collect();
    let mut successor_inner = applied_inner_parents.clone();
    for op in &delta.inner_ops {
        match op {
            DataplaneInnerOp::Upsert {
                node_id,
                parent_node_id,
                ..
            } => {
                successor_inner.insert(node_id.clone(), parent_node_id.clone());
            }
            DataplaneInnerOp::Move {
                node_id,
                new_parent_node_id,
            } => {
                successor_inner.insert(node_id.clone(), new_parent_node_id.clone());
            }
            _ => {}
        }
    }
    let rows: Vec<LeafRow> = applied
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert {
                circuit_id,
                parent_node_id,
                ..
            } => {
                let worker = owners.get(circuit_id).copied().unwrap_or(u16::MAX);
                Some((circuit_id.clone(), parent_node_id.clone(), worker))
            }
            _ => None,
        })
        .collect();
    classify_reparent_plan(&rows, &applied_inner_parents, &reparented_leaves, &successor_inner)
}

fn applied_leaf<'a>(
    applied: Option<&'a DataplaneTransaction>,
    circuit_id: &str,
) -> Option<&'a DataplaneLeafOp> {
    applied?.leaf_ops.iter().find(|op| match op {
        DataplaneLeafOp::Upsert { circuit_id: id, .. }
        | DataplaneLeafOp::Remove { circuit_id: id }
        | DataplaneLeafOp::Move { circuit_id: id, .. } => id == circuit_id,
    })
}

fn applied_inner<'a>(
    applied: Option<&'a DataplaneTransaction>,
    node_id: &str,
) -> Option<&'a DataplaneInnerOp> {
    applied?.inner_ops.iter().find(|op| match op {
        DataplaneInnerOp::Upsert { node_id: id, .. }
        | DataplaneInnerOp::Remove { node_id: id }
        | DataplaneInnerOp::Move { node_id: id, .. } => id == node_id,
    })
}

/// True when `delta` changes only the RATE pairs of existing leaves/inners and
/// every structural field is unchanged. The caller runs the class-producing
/// checks first; this is the full-world op-count bypass, not a new pause class.
fn rate_only_delta(delta: &DataplaneTransaction, applied: &DataplaneTransaction) -> bool {
    // An absent capacity on the applied base is an older-schema LKG, not a
    // change; the regrow check in `pause_class` already needs BOTH sides.
    let capacity_changed = match (delta.circuit_capacity, applied.circuit_capacity) {
        (Some(d), Some(a)) => d != a,
        _ => false,
    };
    if capacity_changed
        || delta.schema_version != applied.schema_version
        || !delta.mapping_ops.is_empty()
        || !delta.lpm_delta.is_empty()
        || !delta.steering_vlans.is_empty()
    {
        return false;
    }
    for op in &delta.leaf_ops {
        let DataplaneLeafOp::Upsert {
            circuit_id,
            parent_node_id,
            aqm,
            admin_up,
            ..
        } = op
        else {
            return false;
        };
        let Some(DataplaneLeafOp::Upsert {
            parent_node_id: base_parent,
            aqm: base_aqm,
            admin_up: base_admin,
            ..
        }) = applied_leaf(Some(applied), circuit_id)
        else {
            return false;
        };
        if parent_node_id != base_parent || aqm != base_aqm || *admin_up != *base_admin {
            return false;
        }
    }
    for op in &delta.inner_ops {
        let DataplaneInnerOp::Upsert {
            node_id,
            parent_node_id,
            ..
        } = op
        else {
            return false;
        };
        let Some(DataplaneInnerOp::Upsert {
            parent_node_id: base_parent,
            ..
        }) = applied_inner(Some(applied), node_id)
        else {
            return false;
        };
        if parent_node_id != base_parent {
            return false;
        }
    }
    true
}

fn leaf_is_sharded(op: &DataplaneLeafOp) -> bool {
    match op {
        DataplaneLeafOp::Upsert {
            download, upload, ..
        } => download.ceil_kbps > SHARD_CEILING_KBPS || upload.ceil_kbps > SHARD_CEILING_KBPS,
        DataplaneLeafOp::Remove { .. } | DataplaneLeafOp::Move { .. } => false,
    }
}

/// A discriminant for the per-leaf AQM kind (the queue-kind identity).
fn leaf_aqm_kind(op: &DataplaneLeafOp) -> Option<u8> {
    match op {
        DataplaneLeafOp::Upsert { aqm, .. } => Some(match aqm {
            DataplaneLeafAqm::None => 0,
            DataplaneLeafAqm::FqCodel => 1,
            DataplaneLeafAqm::Cake { .. } => 2,
        }),
        DataplaneLeafOp::Remove { .. } | DataplaneLeafOp::Move { .. } => None,
    }
}

/// Derives the pause class of `delta` against the `applied` base, using the
/// SHARED shape predicates. `None` ⇒ PAUSE-FREE (emit — never deferred).
pub fn pause_class(
    delta: &DataplaneTransaction,
    applied: Option<&DataplaneTransaction>,
    world: usize,
    override_ops: Option<usize>,
    owners: &BTreeMap<String, u16>,
    applied_provenance_is_report: bool,
    applied_blocked_prefixes: &[(u8, [u8; 16])],
) -> Option<PauseClass> {
    // Baseline (the complete-world install) is unambiguous.
    if matches!(delta.apply_mode, ApplyMode::Baseline) {
        return Some(PauseClass::Baseline);
    }
    // Capacity regrow (a grow of the circuit capacity).
    if let (Some(cap), Some(base)) = (
        delta.circuit_capacity,
        applied.and_then(|a| a.circuit_capacity),
    ) && cap > base
    {
        return Some(PauseClass::CapacityRegrow);
    }
    // Kind flip + shard-set change: per-leaf against the applied base (both
    // download and upload ceilings vs SHARD_CEILING_KBPS).
    for op in &delta.leaf_ops {
        let DataplaneLeafOp::Upsert { circuit_id, .. } = op else {
            continue;
        };
        match applied_leaf(applied, circuit_id) {
            Some(base) => {
                if leaf_aqm_kind(op) != leaf_aqm_kind(base) {
                    return Some(PauseClass::KindFlip);
                }
                // A re-rate crossing the shard boundary (either direction, DL or UL).
                if leaf_is_sharded(base) != leaf_is_sharded(op) {
                    return Some(PauseClass::ShardSetChange);
                }
            }
            // A new `>4G` circuit is a shard-set change (a fresh sharded member).
            None if leaf_is_sharded(op) => {
                return Some(PauseClass::ShardSetChange);
            }
            None => {}
        }
    }
    // Pure reparent + rates: classify via the exact same shared engine classifier.
    // `SameOrShrinkNoMove` and single-`(from, to)` `RehomeMovePlan` execute pause-free
    // (bypassing `churn_is_full_world_for`), while `RequiresR3` or non-Report provenance
    // holds as `PauseClass::Reparent`.
    if let Some(applied) = applied
        && is_pure_reparent_and_rates(
            delta,
            applied,
            applied_blocked_prefixes,
            delta.circuit_capacity,
            applied.circuit_capacity,
        )
    {
        if owners.is_empty() || !applied_provenance_is_report {
            return Some(PauseClass::Reparent);
        }
        return match classify_broker_reparent_plan(applied, owners, delta) {
            ReparentPlan::SameOrShrinkNoMove | ReparentPlan::RehomeMovePlan { .. } => None,
            ReparentPlan::RequiresR3(_) => Some(PauseClass::Reparent),
        };
    }
    // Non-pure reparent (mixed with adds/removes/mappings/block-list): keep the
    // strict owner-set guard.
    if let Some(applied) = applied
        && reparent_spans_owners(applied, owners, delta)
    {
        return Some(PauseClass::Reparent);
    }
    // A pure rate refresh is PAUSE-FREE even over the full-world op bound. The
    // class-producing checks above still win (kind/shard/reparent/capacity), so
    // this guard never bypasses a structural pause.
    if let Some(applied) = applied
        && rate_only_delta(delta, applied)
    {
        return None;
    }
    // Full-world bulk / full reload: the op count exceeds the SHARED threshold.
    let ops = delta.inner_ops.len() + delta.leaf_ops.len() + delta.mapping_ops.len();
    if churn_is_full_world_for(world, ops, override_ops) {
        return Some(PauseClass::FullWorld);
    }
    None
}

/// Resolves a configured IANA `timezone` to a `chrono_tz::Tz`. `Ok(None)` for
/// the empty (server-local) zone; `Err(())` for an unknown zone name.
pub fn resolve_timezone(timezone: &str) -> Result<Option<chrono_tz::Tz>, ()> {
    let trimmed = timezone.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed.parse::<chrono_tz::Tz>().map(Some).map_err(|_| ())
}

/// The site-local wall-clock minute-of-day (`0..1440`), DST-correct. An empty /
/// `None` zone ⇒ the SERVER-LOCAL zone; a configured IANA zone ⇒ that zone via
/// `chrono-tz`. An UNKNOWN zone name falls back to server-local (the caller
/// warns once at start).
pub fn now_local_minutes(tz: Option<chrono_tz::Tz>) -> u32 {
    use chrono::Timelike;
    match tz {
        Some(tz) => {
            let now = chrono::Utc::now().with_timezone(&tz);
            (now.hour()) * 60 + now.minute()
        }
        None => {
            let now = chrono::Local::now();
            (now.hour()) * 60 + now.minute()
        }
    }
}

/// The held (deferred) change — the pending surface + the force clock.
#[derive(Clone, Debug)]
pub struct DeferredMaintenance {
    /// The class of the HELD (coalesced) delta.
    pub class: PauseClass,
    /// The FIRST time a pause-class publish was held (the force clock).
    pub first_deferred_unix: u64,
    /// The op count of the currently-held coalesced delta (the net change).
    pub held_ops: usize,
    /// Set once the `force_apply_hours` bound (or an override) has fired.
    pub forced: bool,
}

/// The operator OVERRIDE surface (the control file the broker polls each tick):
/// a per-change **apply-now** (keyed on the held content key) + a time-boxed
/// GLOBAL **break-glass** (`until_unix`). Written by the WS handler; audited.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct MaintenanceControl {
    /// Apply the CURRENTLY-HELD change NOW (bypasses the window once). Only one
    /// change is ever held (the coalesced desired), so a boolean suffices.
    #[serde(default)]
    pub apply_now: bool,
    /// The break-glass expiry (unix seconds); while `now < until_unix` ALL held
    /// publishes emit. `None` = no break-glass.
    #[serde(default)]
    pub break_glass_until_unix: Option<u64>,
    /// The operator identity who set the override (the audit trail).
    #[serde(default)]
    pub requested_by: Option<String>,
    /// The request time (unix seconds).
    #[serde(default)]
    pub requested_at_unix: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use lqos_dataplane_types::{ApplyMode, DataplaneInnerOp, DataplaneLeafOp, DataplaneRatePair};

    fn tx(apply_mode: ApplyMode) -> DataplaneTransaction {
        DataplaneTransaction {
            generation: String::new(),
            inner_ops: Vec::new(),
            leaf_ops: Vec::new(),
            mapping_ops: Vec::new(),
            lpm_delta: Vec::new(),
            steering_vlans: Vec::new(),
            schema_version: None,
            apply_mode,
            circuit_capacity: None,
            blocked_prefixes: Vec::new(),
        }
    }

    fn aqm(kind: &str) -> DataplaneLeafAqm {
        match kind {
            "cake" => DataplaneLeafAqm::Cake {
                diffserv4: true,
                rtt_ms: None,
            },
            "fq_codel" => DataplaneLeafAqm::FqCodel,
            _ => DataplaneLeafAqm::None,
        }
    }

    fn leaf(cid: &str, ceil_kbps: u32, kind: &str) -> DataplaneLeafOp {
        DataplaneLeafOp::Upsert {
            circuit_id: cid.to_string(),
            parent_node_id: "site".to_string(),
            download: DataplaneRatePair {
                commit_kbps: ceil_kbps / 4,
                ceil_kbps,
            },
            upload: DataplaneRatePair {
                commit_kbps: ceil_kbps / 4,
                ceil_kbps,
            },
            aqm: aqm(kind),
            admin_up: true,
        }
    }

    fn pc(
        delta: &DataplaneTransaction,
        applied: Option<&DataplaneTransaction>,
        world: usize,
        override_ops: Option<usize>,
        owners: &BTreeMap<String, u16>,
    ) -> Option<PauseClass> {
        pause_class(delta, applied, world, override_ops, owners, true, &[])
    }

    #[test]
    fn baseline_is_pause_class() {
        assert_eq!(
            pc(&tx(ApplyMode::Baseline), None, 100, None, &BTreeMap::new()),
            Some(PauseClass::Baseline)
        );
    }

    #[test]
    fn small_leaf_churn_is_pause_free() {
        let mut d = tx(ApplyMode::Incremental);
        d.leaf_ops.push(leaf("c-1", 100_000, "cake"));
        assert_eq!(pc(&d, None, 50_000, None, &BTreeMap::new()), None);
    }

    #[test]
    fn a_gt_4g_add_is_a_shard_set_change() {
        let mut d = tx(ApplyMode::Incremental);
        d.leaf_ops.push(leaf("c-1", 5_000_000, "cake"));
        assert_eq!(
            pc(&d, None, 50_000, None, &BTreeMap::new()),
            Some(PauseClass::ShardSetChange)
        );
    }

    #[test]
    fn an_upload_gt_4g_rerate_is_a_shard_set_change() {
        let mut base = tx(ApplyMode::Incremental);
        base.leaf_ops.push(leaf("c-1", 100_000, "cake"));
        let mut d = tx(ApplyMode::Incremental);
        let mut op = leaf("c-1", 100_000, "cake");
        if let DataplaneLeafOp::Upsert { upload, .. } = &mut op {
            upload.ceil_kbps = 5_000_000;
        }
        d.leaf_ops.push(op);
        assert_eq!(
            pc(&d, Some(&base), 50_000, None, &BTreeMap::new()),
            Some(PauseClass::ShardSetChange)
        );
    }

    #[test]
    fn a_boundary_crossing_re_rate_is_a_shard_set_change() {
        let mut base = tx(ApplyMode::Incremental);
        base.leaf_ops.push(leaf("c-1", 5_000_000, "cake"));
        let mut d = tx(ApplyMode::Incremental);
        d.leaf_ops.push(leaf("c-1", 2_000_000, "cake"));
        assert_eq!(
            pc(&d, Some(&base), 50_000, None, &BTreeMap::new()),
            Some(PauseClass::ShardSetChange)
        );
        // a sub-4G re-rate (both sides below) is pause-free.
        let mut base2 = tx(ApplyMode::Incremental);
        base2.leaf_ops.push(leaf("c-1", 3_000_000, "cake"));
        assert_eq!(pc(&d, Some(&base2), 50_000, None, &BTreeMap::new()), None);
    }

    #[test]
    fn a_kind_flip_is_pause_class() {
        let mut base = tx(ApplyMode::Incremental);
        base.leaf_ops.push(leaf("c-1", 100_000, "cake"));
        let mut d = tx(ApplyMode::Incremental);
        d.leaf_ops.push(leaf("c-1", 100_000, "fq_codel"));
        assert_eq!(
            pc(&d, Some(&base), 50_000, None, &BTreeMap::new()),
            Some(PauseClass::KindFlip)
        );
    }

    #[test]
    fn an_lpm_delta_only_is_pause_free() {
        let mut d = tx(ApplyMode::Incremental);
        d.lpm_delta
            .push(lqos_dataplane_types::DataplaneMappingOp::Map {
                prefix_len: 32,
                ip: "10.0.0.1".parse().unwrap(),
                circuit_id: "c-1".to_string(),
                device_id: "d-1".to_string(),
            });
        assert_eq!(pc(&d, None, 50_000, None, &BTreeMap::new()), None);
    }

    #[test]
    fn a_full_world_is_pause_class() {
        let mut d = tx(ApplyMode::Incremental);
        for i in 0..500 {
            d.leaf_ops.push(leaf(&format!("c-{i}"), 100_000, "cake"));
        }
        assert_eq!(pc(&d, None, 500, None, &BTreeMap::new()), Some(PauseClass::FullWorld));
        // the SAME op count on a huge world (below the ×threshold) is pause-free
        // (the shared predicate's world scaling).
        assert_eq!(pc(&d, None, 50_000_000, None, &BTreeMap::new()), None);
    }

    fn leaf_parent(cid: &str, parent: &str, ceil_kbps: u32, kind: &str) -> DataplaneLeafOp {
        DataplaneLeafOp::Upsert {
            circuit_id: cid.to_string(),
            parent_node_id: parent.to_string(),
            download: DataplaneRatePair {
                commit_kbps: ceil_kbps / 4,
                ceil_kbps,
            },
            upload: DataplaneRatePair {
                commit_kbps: ceil_kbps / 4,
                ceil_kbps,
            },
            aqm: aqm(kind),
            admin_up: true,
        }
    }

    fn inner(node: &str, parent: &str) -> DataplaneInnerOp {
        DataplaneInnerOp::Upsert {
            node_id: node.to_string(),
            parent_node_id: parent.to_string(),
            download: DataplaneRatePair {
                commit_kbps: 1,
                ceil_kbps: 1,
            },
            upload: DataplaneRatePair {
                commit_kbps: 1,
                ceil_kbps: 1,
            },
        }
    }

    #[test]
    fn span_changing_reparent_defers_only_when_unrehomable_or_non_report() {
        let mut applied = tx(ApplyMode::Incremental);
        applied.inner_ops.push(inner("site-a", "root"));
        applied.inner_ops.push(inner("site-b", "root"));
        applied.inner_ops.push(inner("site-c", "root"));
        applied.leaf_ops.push(leaf_parent("c-1", "site-a", 100_000, "cake"));
        applied.leaf_ops.push(leaf_parent("c-2", "site-b", 100_000, "cake"));
        applied.leaf_ops.push(leaf_parent("c-3", "site-a", 100_000, "cake"));
        applied.leaf_ops.push(leaf_parent("c-4", "site-c", 100_000, "cake"));
        let mut d = tx(ApplyMode::Incremental);
        d.leaf_ops.push(leaf_parent("c-1", "site-b", 100_000, "cake"));
        // c-1(w0) -> site-b ({w1}): single-(from=0, to=1) RehomeMovePlan => PAUSE-FREE!
        let cross = BTreeMap::from([
            ("c-1".to_string(), 0u16),
            ("c-2".to_string(), 1u16),
            ("c-3".to_string(), 0u16),
            ("c-4".to_string(), 2u16),
        ]);
        assert_eq!(pc(&d, Some(&applied), 50_000, None, &cross), None);
        // Same delta under AckFold (non-Report) provenance holds until Report arrives.
        assert_eq!(
            pause_class(&d, Some(&applied), 50_000, None, &cross, false, &[]),
            Some(PauseClass::Reparent)
        );
        // Two distinct source workers (w0 + w2) entering site-b ({w1}) cannot use a single
        // MovePlan => RequiresR3 => holds as PauseClass::Reparent!
        let mut d_multi = d.clone();
        d_multi.leaf_ops.push(leaf_parent("c-4", "site-b", 100_000, "cake"));
        assert_eq!(
            pc(&d_multi, Some(&applied), 50_000, None, &cross),
            Some(PauseClass::Reparent)
        );
        // All on w0 => SameOrShrinkNoMove => PAUSE-FREE.
        let same = BTreeMap::from([
            ("c-1".to_string(), 0u16),
            ("c-2".to_string(), 0u16),
            ("c-3".to_string(), 0u16),
            ("c-4".to_string(), 0u16),
        ]);
        assert_eq!(pc(&d, Some(&applied), 50_000, None, &same), None);
        // Empty owners fails closed on a pure reparent until authoritative report arrives.
        assert_eq!(
            pc(&d, Some(&applied), 50_000, None, &BTreeMap::new()),
            Some(PauseClass::Reparent)
        );
    }

    #[test]
    fn jackrabbit_inner_site_move_to_empty_orphans_is_pause_free() {
        // Exact Dec 9 Jackrabbit incident: Medano Heights Apt 2 (2 inners, 5 leaves)
        // moving from Apt 3 to empty Orphans, even over a small world where op count
        // would otherwise trigger full-world bulk threshold.
        let mut applied = tx(ApplyMode::Incremental);
        applied.inner_ops.push(inner("apt3", "root"));
        applied.inner_ops.push(inner("apt2", "apt3"));
        applied.inner_ops.push(inner("apt2_ap", "apt2"));
        applied.inner_ops.push(inner("orphans", "root"));
        for i in 1..=5 {
            applied
                .leaf_ops
                .push(leaf_parent(&format!("c-{i}"), "apt2_ap", 100_000, "cake"));
        }
        applied.leaf_ops.push(leaf_parent("c-keep", "apt3", 100_000, "cake"));
        let mut d = tx(ApplyMode::Incremental);
        d.inner_ops.push(inner("apt2", "orphans"));

        // Case A: all 5 leaves on w0 -> SameOrShrinkNoMove -> PAUSE-FREE.
        let single_owner = BTreeMap::from([
            ("c-1".to_string(), 0u16),
            ("c-2".to_string(), 0u16),
            ("c-3".to_string(), 0u16),
            ("c-4".to_string(), 0u16),
            ("c-5".to_string(), 0u16),
            ("c-keep".to_string(), 1u16),
        ]);
        assert_eq!(pc(&d, Some(&applied), 6, None, &single_owner), None);

        // Case B: 4 leaves on w0 + 1 leaf on w1 -> RehomeMovePlan(1->0) -> PAUSE-FREE.
        let mut two_owners = single_owner.clone();
        two_owners.insert("c-5".to_string(), 1u16);
        assert_eq!(pc(&d, Some(&applied), 6, None, &two_owners), None);
    }

    #[test]
    fn resolve_timezone_empty_known_unknown() {
        assert_eq!(resolve_timezone(""), Ok(None));
        assert_eq!(resolve_timezone("   "), Ok(None));
        assert!(matches!(resolve_timezone("America/Denver"), Ok(Some(_))));
        assert_eq!(resolve_timezone("Not/AZone"), Err(()));
    }

    #[test]
    fn local_minutes_are_in_range() {
        let tz = resolve_timezone("America/Denver").unwrap();
        assert!(now_local_minutes(tz) < 1440);
        assert!(now_local_minutes(None) < 1440);
    }

    #[test]
    fn a_lone_inner_remove_is_pause_free() {
        let mut d = tx(ApplyMode::Incremental);
        d.inner_ops.push(DataplaneInnerOp::Remove {
            node_id: "site-1".to_string(),
        });
        assert_eq!(pc(&d, None, 50_000, None, &BTreeMap::new()), None);
    }

    fn inner_rate(node: &str, parent: &str, ceil_kbps: u32) -> DataplaneInnerOp {
        DataplaneInnerOp::Upsert {
            node_id: node.to_string(),
            parent_node_id: parent.to_string(),
            download: DataplaneRatePair {
                commit_kbps: ceil_kbps / 4,
                ceil_kbps,
            },
            upload: DataplaneRatePair {
                commit_kbps: ceil_kbps / 4,
                ceil_kbps,
            },
        }
    }

    fn rate_only_world(n: usize) -> (DataplaneTransaction, DataplaneTransaction) {
        let mut base = tx(ApplyMode::Incremental);
        let mut delta = tx(ApplyMode::Incremental);
        for i in 0..n {
            base.leaf_ops.push(leaf(&format!("c-{i}"), 100_000, "cake"));
            delta.leaf_ops.push(leaf(&format!("c-{i}"), 100_001, "cake"));
        }
        base.inner_ops.push(inner("site", "root"));
        delta.inner_ops.push(inner_rate("site", "root", 2));
        (base, delta)
    }

    #[test]
    fn a_full_world_rate_only_delta_is_pause_free() {
        let (base, delta) = rate_only_world(500);
        assert_eq!(
            pc(&delta, Some(&base), 500, None, &BTreeMap::new()),
            None
        );
    }

    #[test]
    fn an_inner_only_rate_delta_is_pause_free() {
        // AP/site rate refresh: existing inner nodes, same parent, rates only.
        let mut base = tx(ApplyMode::Incremental);
        let mut delta = tx(ApplyMode::Incremental);
        for i in 0..500 {
            base.inner_ops
                .push(inner_rate(&format!("n-{i}"), "root", 1));
            delta.inner_ops
                .push(inner_rate(&format!("n-{i}"), "root", 2));
        }
        assert_eq!(
            pc(&delta, Some(&base), 500, None, &BTreeMap::new()),
            None
        );
    }

    #[test]
    fn a_rate_only_delta_with_an_old_base_capacity_is_pause_free() {
        let (base, mut delta) = rate_only_world(500);
        delta.circuit_capacity = Some(2048);
        assert_eq!(
            pc(&delta, Some(&base), 500, None, &BTreeMap::new()),
            None
        );
    }

    #[test]
    fn a_full_world_admin_change_still_holds() {
        let (base, mut delta) = rate_only_world(500);
        if let Some(DataplaneLeafOp::Upsert { admin_up, .. }) = delta.leaf_ops.first_mut() {
            *admin_up = false;
        }
        assert_eq!(
            pc(&delta, Some(&base), 500, None, &BTreeMap::new()),
            Some(PauseClass::FullWorld)
        );
    }

    #[test]
    fn a_small_cake_parameter_change_is_pause_free() {
        let mut base = tx(ApplyMode::Incremental);
        base.leaf_ops.push(leaf("c-1", 100_000, "cake"));
        let mut delta = tx(ApplyMode::Incremental);
        let mut op = leaf("c-1", 100_000, "cake");
        if let DataplaneLeafOp::Upsert { aqm, .. } = &mut op {
            *aqm = DataplaneLeafAqm::Cake {
                diffserv4: false,
                rtt_ms: None,
            };
        }
        delta.leaf_ops.push(op);
        assert_eq!(
            pc(&delta, Some(&base), 50_000, None, &BTreeMap::new()),
            None
        );
    }

    #[test]
    fn a_schema_change_is_not_rate_only() {
        let (base, mut delta) = rate_only_world(500);
        delta.schema_version = Some(7);
        assert_eq!(
            pc(&delta, Some(&base), 500, None, &BTreeMap::new()),
            Some(PauseClass::FullWorld)
        );
    }

    #[test]
    fn the_full_world_predicted_pause_is_the_install_plus_drain_cap() {
        assert_eq!(PauseClass::FullWorld.predicted_pause_ms(), Some(180_000));
        assert_eq!(PauseClass::Baseline.predicted_pause_ms(), Some(180_000));
        assert_eq!(PauseClass::KindFlip.predicted_pause_ms(), None);
    }
}
