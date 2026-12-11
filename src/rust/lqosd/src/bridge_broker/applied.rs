//! A3 (`docs/broker_applied_single_source_card.md` §2): the ONE owner of the
//! broker's belief about the bridge's applied world.
//!
//! The bridge's applied-state REPORT is the source of truth; the per-tx
//! ack-fold is an INTERIM projection between reports. This owner is the SINGLE
//! WRITER of the applied belief — `key`/`tx` are never assigned outside it, so
//! `last_applied`/`last_applied_tx` are PROJECTIONS of this type (a "mutation
//! test" against a second writer is therefore structural, not vague).
//!
//! Divergence: when a REPORT disagrees with an INTERIM ack-fold, the report
//! WINS and the divergence is surfaced ([`AppliedState::adopt`]
//! returns `true`; the cadence in `bridge_broker::mod` raises
//! `BRIDGE_APPLIED_DIVERGENCE`).

use lqos_dataplane_types::DataplaneTransaction;
use std::collections::{BTreeMap, BTreeSet};

/// A2: the PROVENANCE of the applied belief. Surfaced in the convergence report
/// so an operator can tell an ADOPTED base (truth) from a FOLDED one (interim)
/// from a RESET (no belief). The string values are the audit-marker events the
/// instrumentation already emits — the report and the log agree by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseProvenance {
    /// Adopted from the bridge's applied-state report (the TRUTH).
    Report,
    /// Folded from an APPLIED ack (INTERIM, between reports).
    AckFold,
    /// Explicitly reset (re-attach / boot change) — no belief until a report.
    Reset,
}

impl BaseProvenance {
    /// The audit-marker event name (AUDIT GAP 3 vocabulary).
    pub fn as_event(self) -> &'static str {
        match self {
            BaseProvenance::Report => "BASE_ADOPT",
            BaseProvenance::AckFold => "BASE_ACK_FOLD",
            BaseProvenance::Reset => "BASE_RESET_NONE",
        }
    }

    /// The operator-facing label (A2: the report field).
    pub fn as_str(self) -> &'static str {
        self.as_event()
    }
}

/// A2: the CAPABILITY the broker advertises in the convergence report — what the
/// dataplane can apply live.
///
/// ★ R1 (the reviewer `7e17f1efc`): these are the broker's LOCALLY-RESOLVED knobs — a
/// PLACEHOLDER for U2, which must carry the **observed** bridge capability from
/// the report. `baseline_apply_armed` is the M-A `Baseline` ARM
/// (`LIBREQOS_DPDK_BASELINE_APPLY`); it is **NOT** the bridge's `placement_mode`
/// (`ctx.placement_bundle.is_some()`, the classify gate) — those DIFFER
/// (jackrabbit: `baseline_apply=false` yet the bundle `Some`). U2 MUST advertise
/// the OBSERVED `placement_mode` from the report; gating on a local arm
/// re-introduces the R2-caution conflation.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct BridgeCapability {
    /// The ONE shared circuit bound `K` (the sequence cap / Baseline size gate).
    pub baseline_max_circuits: usize,
    /// The capability/schema version (bump on a contractual change; U2 owns the
    /// contract). N2: named, not a bare literal.
    pub version: u32,
}

/// A2/N2: the capability-contract version (U2 may bump this on a contractual
/// change — e.g. when the observed `placement_mode` is advertised).
pub const CAPABILITY_VERSION: u32 = 1;

impl BridgeCapability {
    /// Resolve the capability from the SAME shared readers the producer and the
    /// bridge use, so the advertised capability cannot drift from the behaviour.
    pub fn resolve() -> Self {
        Self {
            baseline_max_circuits: lqos_dataplane_types::baseline_max_circuits(),
            version: CAPABILITY_VERSION,
        }
    }
}

/// WP3 (`docs/wp2_wp3_fence_convergence_and_adopt_card.md` §2): the bridge's
/// REPORTED applied generation — the ONLY input an adopt may take. TYPED so the
/// broker can never "assume" an adopt (a bare generation string or an ack-fold
/// is not enough): an adopt is an explicit act on a typed report. This is the
/// interface the bridge applied-state report must carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppliedGeneration {
    /// The bridge's reported generation id (visibility / log alignment).
    pub generation: String,
    /// The content key of the reported applied transaction — the reconciler's
    /// baseline identity. Reported by the bridge (or derived by the broker from
    /// the reported transaction bytes); NEVER a locally-folded value.
    pub content_key: String,
    /// `lqos-101`: the DESIRED world's content key reported VERBATIM by the
    /// bridge (the frame key carried with the applied world). `None` = a
    /// pre-fix/boot report; the late-adopt guard then falls back to
    /// `content_key` (old behavior).
    pub desired_world_content_key: Option<String>,
    /// The bridge's authoritative slot order (drains/views), if reported.
    pub slot_order: Option<Vec<String>>,
    /// `lqos-8h8` (a): the per-slot placement owner (`Vec<u16>`, parallel to
    /// `slot_order`), if reported.
    pub owners: Option<Vec<u16>>,
    /// `lqos-74t.191` MUST 2 (v4 review): the ACTUAL slot-table index of each
    /// `slot_order` entry (`Vec<u64>`, parallel). `None` = a pre-MUST-2
    /// bridge, in which case the owner table is rejected whole rather than
    /// indexed by dense position (which misassigns after a slot hole).
    /// `lqos-74t.219`: this is the SLOT index, never the ownership-row numeric.
    pub slot_numbers: Option<Vec<u64>>,
}

/// The ONE owner of the broker's applied belief (A3). The ONLY writer of the
/// applied `key`/`tx`; every consumer reads through the projections below.
#[derive(Debug, Default)]
pub struct AppliedState {
    /// The content key of the last-applied world (the semantic baseline).
    key: Option<String>,
    /// `lqos-101`: the DESIRED world key of the applied generation (the frame
    /// key stored on the in-flight Pending and/or reported by the bridge).
    /// Distinct from `key` (the folded applied key); `None` = pre-fix/boot.
    desired_key: Option<String>,
    /// The last-applied transaction (the structural baseline for the diff).
    tx: Option<DataplaneTransaction>,
    /// Where the belief came from (A2 provenance).
    provenance: Option<BaseProvenance>,
    /// A report OVERRODE a diverging interim ack-fold since the last agreement
    /// (A3 criterion 1/3: the divergence is surfaced; the report wins).
    ///
    /// N4 (the reviewer `7e17f1efc`): a `fold_ack` does NOT clear this — the flag
    /// tracks the LATEST reconciliation (cleared by the next adopting report),
    /// so a UI reader must not treat it as sticky-fatal.
    diverged: bool,
    /// `lqos-8h8` (a): the per-circuit PLACEMENT OWNER (worker id) reported by
    /// the bridge, keyed by circuit name (the report's `slot_order` order). Empty
    /// = a pre-owner bridge (the reparent twin is inert). The broker reads this
    /// so it can call the SHARED owner-set predicates without forking placement.
    owners: BTreeMap<String, u16>,
    /// `lqos-74t.191` P0.1: the SAME reported owner vector, indexed by the
    /// bridge's ACTUAL SLOT-TABLE INDEX (`index == bridge_circuit_id`). Index 0
    /// (reserved best-effort) and every post-remove hole are `u16::MAX`; the
    /// vector is sized to the highest reported slot. MUST 2 (v4 review):
    /// built from the report's explicit `slot_numbers` (slot indices, never
    /// ownership-row numerics — `lqos-74t.219`), never from dense position.
    /// Empty when no consistent table was reported — never a
    /// partially/wrongly indexed vector.
    slot_owners: Vec<u16>,
    /// `lqos-74t.219`: the circuit NAME per ACTUAL slot-table index, from the
    /// same consistency-gated report (`slot_order` + `slot_numbers`). Sized to
    /// the highest slot with `None` at index 0 and every hole. This is the
    /// analytics join's fallback for tunnel-only circuits (empty IPv4/IPv6 in
    /// the shaped-devices catalog), whose `HostId.circuit_id` is this slot.
    /// Empty when no consistent table was reported; callers must then fail
    /// closed (drop the row) rather than guess by numeric or dense position.
    slot_circuits: Vec<Option<String>>,
    /// W3: the report's live name order and explicit slot-table indices
    /// (parallel to `owners`) for the placement-identity compare. Empty when no
    /// report.
    slot_order: Vec<String>,
    slot_numbers: Vec<u64>,
    /// W3: the last map adopted under the same (desired key, generation). A
    /// changed ordered layout under the SAME key+generation is a divergence
    /// (stale), not a new world; a new key/generation resets it.
    converged_slot_order: Vec<String>,
    converged_slot_numbers: Vec<u64>,
    converged_slot_owners: Vec<u16>,
    has_converged_map: bool,
    slot_map_diverged: bool,
    /// `lqos-74t.118.2`: whether the last adopted report actually CARRIED a
    /// placement-owner table (`slot_order` + `owners`, both present). This
    /// distinguishes a supported zero-circuit world (`owners` empty but
    /// reported) from a pre-owner bridge (`owners` empty because nothing was
    /// reported) — the API must not call the former unavailable.
    owners_reported: bool,
    /// Issue #339 U3: the operator block list the bridge is believed to have
    /// INSTALLED, in the transaction's normalized wire form. `None` = UNKNOWN
    /// (no belief: a fresh broker, or a bridge boot/restart reset), which is
    /// the state that makes the publisher RE-ASSERT the configured list.
    ///
    /// Sourced by the ACK fold (the frame that carried the list APPLIED) and
    /// cleared by [`Self::reset`]. The applied-state REPORT cannot supply it:
    /// the bridge's persisted fold deliberately excludes the block list (it is
    /// operator config, not world content), so a report says nothing about the
    /// table — which is exactly why a restart must re-send rather than assume.
    block_list: Option<Vec<(u8, [u8; 16])>>,
}

/// `lqos-74t.118.2`: decide whether an adopted report actually carried a
/// PLACEMENT-OWNER TABLE worth exposing.
///
/// A pre-owner BOOT report and a true zero-circuit publish both serialize
/// empty `slot_order`/`owners` vectors as CBOR `0x80`, so presence alone is not
/// enough. Accept the empty table ONLY when the applied transaction has no
/// leaves (a supported zero-circuit world); with leaves present, an empty table
/// is the pre-owner/unavailable case and must not render every circuit unowned.
fn owners_reported_from_report(reported: &AppliedGeneration, tx: &DataplaneTransaction) -> bool {
    let both_empty = reported
        .slot_order
        .as_ref()
        .is_some_and(|order| order.is_empty())
        && reported
            .owners
            .as_ref()
            .is_some_and(|owners| owners.is_empty());
    let owners_table = reported
        .slot_order
        .as_ref()
        .is_some_and(|order| !order.is_empty())
        && reported
            .owners
            .as_ref()
            .is_some_and(|owners| !owners.is_empty())
        // MUST 2 (v4 review): without explicit slot numbers the table cannot
        // be indexed safely, so it is not a usable owner table.
        && reported
            .slot_numbers
            .as_ref()
            .is_some_and(|slots| !slots.is_empty());
    let tx_has_leaves = tx
        .leaf_ops
        .iter()
        .any(|op| matches!(op, lqos_dataplane_types::DataplaneLeafOp::Upsert { .. }));
    owners_table || (both_empty && !tx_has_leaves)
}

/// `lqos-74t.191` P0.1 / `lqos-74t.219`: build the name-keyed owner map, the
/// SLOT-indexed owner vector, and the SLOT-indexed circuit-name table from ONE
/// consistent report.
///
/// Consistency is a hard gate: `slot_order`, `owners`, and `slot_numbers` must
/// be parallel, every name must be unique/non-empty and must exist as an
/// applied leaf, the owner must be a real worker id, and every slot must be a
/// nonzero, unique, increasing slot-table index. On ANY mismatch all outputs
/// are empty (the detector/join then groups NOTHING) instead of pairing names
/// to the wrong slots — the v2 attempt's service-id/slot bug.
///
/// `slot_order` excludes the reserved best-effort slot 0 and is DENSE over
/// the live circuits, but a completed remove leaves holes in the slot domain.
/// The report therefore carries explicit `slot_numbers` (the actual slot-table
/// indices, NOT ownership-row numerics) parallel to `slot_order`; the returned
/// vectors are sized to the highest reported slot (index 0 and every hole are
/// `u16::MAX` / `None`) so `vec[slot]` is directly indexable by
/// `CircuitLiveRow.bridge_circuit_id`.
///
/// MUST 2 (v4 review): a report without `slot_numbers` (pre-MUST-2 bridge) is
/// rejected whole — dense-position indexing is exactly the off-by-one that
/// misassigned every slot after a hole. Grouping nothing is the safe result.
///
/// Cross-version skew: a pre-fix bridge put ownership NUMERICS in this field.
/// After interior churn those are non-monotonic and the gate below rejects the
/// whole table; after tail-only churn they leave holes and the join undercounts.
/// That is safe (never a wrong label) because W0 numerics are monotonic and
/// never reused. Upgrade bridge and lqosd together; no schema bump is needed.
fn owner_tables_from_report(
    reported: &AppliedGeneration,
    tx: &DataplaneTransaction,
) -> (BTreeMap<String, u16>, Vec<u16>, Vec<Option<String>>) {
    let (Some(order), Some(owners), Some(slot_numbers)) = (
        reported.slot_order.as_ref(),
        reported.owners.as_ref(),
        reported.slot_numbers.as_ref(),
    ) else {
        return (BTreeMap::new(), Vec::new(), Vec::new());
    };
    if order.is_empty() && owners.is_empty() && slot_numbers.is_empty() {
        return (BTreeMap::new(), Vec::new(), Vec::new());
    }
    let leaves: BTreeSet<&str> = tx
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            lqos_dataplane_types::DataplaneLeafOp::Upsert { circuit_id, .. } => {
                Some(circuit_id.as_str())
            }
            _ => None,
        })
        .collect();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut previous_slot: Option<u64> = None;
    let mut consistent = !order.is_empty()
        && order.len() == owners.len()
        && order.len() == slot_numbers.len();
    let mut max_slot = 0u64;
    if consistent {
        for ((name, owner), slot) in order.iter().zip(owners.iter()).zip(slot_numbers.iter()) {
            // Slots are the bridge's slot-table indices: nonzero, unique, and
            // strictly increasing because `slot_order` is slot-sorted. The
            // numeric is a different identity (`lqos-74t.219`).
            let slot_ok = *slot != 0
                && *slot != u64::MAX
                && previous_slot.is_none_or(|previous| *slot > previous);
            if name.is_empty()
                || !seen.insert(name.as_str())
                || !leaves.contains(name.as_str())
                || *owner == u16::MAX
                || !slot_ok
            {
                consistent = false;
                break;
            }
            previous_slot = Some(*slot);
            max_slot = max_slot.max(*slot);
        }
    }
    // Never allocate an unbounded vector from a malformed report. Live slots
    // are bounded by the bridge's slot-table capacity; a value far beyond
    // the live count is a corrupt table, not a real slot domain.
    let bounded = max_slot <= (order.len() as u64).saturating_mul(4).saturating_add(1024);
    if !consistent || !bounded {
        tracing::warn!(
            slots = order.len(),
            owners = owners.len(),
            slot_numbers = slot_numbers.len(),
            max_slot,
            "APPLIED-OWNER-TABLE rejected: slot_order/owners/slot_numbers are not a \
             consistent parallel table for the applied leaves; owner grouping and the \
             slot->circuit join are disabled (never a wrong group). A mixed \
             bridge/lqosd version can also cause this; upgrade both together."
        );
        return (BTreeMap::new(), Vec::new(), Vec::new());
    }
    let map = order
        .iter()
        .cloned()
        .zip(owners.iter().copied())
        .collect::<BTreeMap<String, u16>>();
    let mut slot_owners = vec![u16::MAX; usize::try_from(max_slot).unwrap_or(0) + 1];
    let mut slot_circuits = vec![None; usize::try_from(max_slot).unwrap_or(0) + 1];
    for ((name, slot), owner) in order.iter().zip(slot_numbers.iter()).zip(owners.iter()) {
        if let Ok(index) = usize::try_from(*slot) {
            slot_owners[index] = *owner;
            slot_circuits[index] = Some(name.clone());
        }
    }
    (map, slot_owners, slot_circuits)
}

impl AppliedState {
    /// `lqos-8h8` (a): the reported per-circuit placement owner map.
    pub fn owners(&self) -> &BTreeMap<String, u16> {
        &self.owners
    }

    /// `lqos-74t.191` P0.1: the reported owner vector indexed by the bridge's
    /// slot-table index (`bridge_circuit_id`). Empty when the last report
    /// carried no consistent slot/owner table; callers must then group nothing
    /// rather than guess a worker.
    pub fn slot_owners(&self) -> &[u16] {
        &self.slot_owners
    }

    /// `lqos-74t.219`: the reported circuit-name table indexed by the bridge's
    /// slot-table index. Empty when the last report carried no consistent
    /// slot/name table; the analytics join must then fail closed (drop the
    /// row) rather than guess a circuit.
    pub fn slot_circuits(&self) -> &[Option<String>] {
        &self.slot_circuits
    }

    /// `lqos-74t.219`: one circuit's product id by ACTUAL slot-table index
    /// (`HostId.circuit_id` in the bridge analytics wire). `None` for the
    /// reserved best-effort slot 0, a hole, or no consistent table. Test-only:
    /// production reads the whole table once per poll via
    /// `bridge_broker::applied_slot_circuits_snapshot`.
    #[cfg(test)]
    pub fn circuit_of_slot(&self, slot: u64) -> Option<&str> {
        if slot == 0 {
            return None;
        }
        let index = usize::try_from(slot).ok()?;
        self.slot_circuits.get(index)?.as_deref()
    }

    /// W3: the report's live name order (parallel to `slot_numbers`/owners).
    pub fn slot_order(&self) -> &[String] {
        &self.slot_order
    }

    /// W3: the report's explicit slot-table indices (parallel to `slot_order`).
    pub fn slot_numbers(&self) -> &[u64] {
        &self.slot_numbers
    }

    /// W3: a changed ordered slot map under the SAME (desired key, generation)
    /// — a permanent false-stale is prevented by resetting on a new world.
    pub fn slot_map_diverged(&self) -> bool {
        self.slot_map_diverged
    }

    /// Test-only: inject a hole into a slot-table index (to exercise the live-slot
    /// guard; a valid report cannot carry one).
    #[cfg(test)]
    pub(crate) fn set_slot_owner_for_test(&mut self, slot: usize, owner: u16) {
        if let Some(entry) = self.slot_owners.get_mut(slot) {
            *entry = owner;
        }
    }

    /// `lqos-74t.118.2`: did the last report carry an owner table? `false` =
    /// pre-owner bridge (owner sets/crossings unavailable), `true` with an
    /// empty `owners()` = a supported zero-circuit world.
    pub fn owners_reported(&self) -> bool {
        self.owners_reported
    }

    /// Explicitly DROP the belief (a re-attach / boot change). The next report
    /// re-adopts; until then the broker HOLDS (A1) — it never fabricates.
    pub fn reset(&mut self) {
        self.key = None;
        self.desired_key = None;
        self.tx = None;
        self.provenance = Some(BaseProvenance::Reset);
        self.diverged = false;
        self.owners.clear();
        self.slot_owners.clear();
        self.slot_circuits.clear();
        self.slot_order.clear();
        self.slot_numbers.clear();
        self.converged_slot_order.clear();
        self.converged_slot_numbers.clear();
        self.converged_slot_owners.clear();
        self.has_converged_map = false;
        self.slot_map_diverged = false;
        self.owners_reported = false;
        // Issue #339 U3: a boot/attach reset forgets what the bridge has, so
        // the publisher re-asserts the configured list (the A3 restart case).
        self.block_list = None;
    }

    /// WP3 (`docs/wp2_wp3_fence_convergence_and_adopt_card.md` §2): ADOPT the
    /// bridge's REPORTED applied generation (the TRUTH). This is the ONLY path
    /// that sets a `Report` provenance — the ack-fold is a separate, INTERIM
    /// (optimistic) marker. `reported.content_key` is the bridge's reported
    /// identity (never a locally-folded value). Returns `true` when it OVERRODE
    /// a diverging interim ack-fold (the report WINS).
    ///
    /// `desired` is the desired world the placement identity is judged against
    /// (the broker's cached artifact). It decides whether this report's slot map
    /// may become the converged snapshot; see [`Self::settle_converged_map`].
    pub fn adopt(
        &mut self,
        reported: AppliedGeneration,
        tx: DataplaneTransaction,
        desired: Option<&DataplaneTransaction>,
    ) -> bool {
        let diverged = self.provenance == Some(BaseProvenance::AckFold)
            && self.key.as_deref() != Some(reported.content_key.as_str());
        self.install_report(reported, tx, desired);
        self.diverged = diverged;
        diverged
    }

    /// `lqos-74t.101`: ADOPT a report that proves a LATE application of the
    /// in-flight desired world after `ACK_SILENCE`. This is not a divergence:
    /// the broker deliberately did not settle/terminal the attempt, and the
    /// report is the bridge's fence-committed truth. Keep provenance `Report`
    /// and clear the interim-divergence flag.
    pub fn adopt_late(
        &mut self,
        reported: AppliedGeneration,
        tx: DataplaneTransaction,
        desired: Option<&DataplaneTransaction>,
    ) {
        self.install_report(reported, tx, desired);
        self.diverged = false;
    }

    /// The shared body of [`Self::adopt`] / [`Self::adopt_late`]: install the
    /// report as the belief, then settle the converged slot-map snapshot.
    fn install_report(
        &mut self,
        reported: AppliedGeneration,
        tx: DataplaneTransaction,
        desired: Option<&DataplaneTransaction>,
    ) {
        // Compute before `reported.content_key` is moved into `self.key`.
        let owners_reported = owners_reported_from_report(&reported, &tx);
        // P0.1: ONE consistent slot/name table, or none at all.
        let (owners, slot_owners, slot_circuits) = owner_tables_from_report(&reported, &tx);
        let slot_order = reported.slot_order.clone().unwrap_or_default();
        let slot_numbers = reported.slot_numbers.clone().unwrap_or_default();
        let new_desired_key = reported
            .desired_world_content_key
            .clone()
            .unwrap_or_else(|| reported.content_key.clone());
        let same_desired = self.desired_key.as_deref() == Some(new_desired_key.as_str());
        let same_generation = self
            .tx
            .as_ref()
            .is_some_and(|prev| prev.generation == tx.generation);
        self.desired_key = Some(new_desired_key);
        self.key = Some(reported.content_key);
        self.owners_reported = owners_reported;
        self.tx = Some(tx);
        self.owners = owners;
        self.slot_owners = slot_owners;
        self.slot_circuits = slot_circuits;
        self.slot_order = slot_order;
        self.slot_numbers = slot_numbers;
        self.provenance = Some(BaseProvenance::Report);
        let new_world = !same_desired || !same_generation;
        let identity_ok =
            desired.is_some_and(|desired| super::placement_identity_core(self, desired).is_ok());
        self.settle_converged_map(new_world, identity_ok);
    }

    /// W3 converged-map snapshot (PLACEMENT_STALE latch fix,
    /// `docs/placement_stale_latch_fix_card.md`):
    ///
    /// 1. A report that FAILS the placement identity (a mid-attach report whose
    ///    names/owners do not yet match the desired world) is never snapshotted.
    ///    It was never converged, so a later same-generation map must not be
    ///    judged against it. The failing identity term names the problem itself.
    /// 2. A changed map under the same (desired key, generation) is flagged as a
    ///    divergence for THIS report and becomes the new snapshot, so the flag
    ///    clears on the next identical report without a generation change.
    /// 3. A new desired key or generation starts a fresh snapshot. The issue's
    ///    24 h TTL remains only a backstop, never the mechanism.
    fn settle_converged_map(&mut self, new_world: bool, identity_ok: bool) {
        if new_world {
            self.converged_slot_order.clear();
            self.converged_slot_numbers.clear();
            self.converged_slot_owners.clear();
            self.has_converged_map = false;
        }
        if !identity_ok {
            self.slot_map_diverged = false;
            return;
        }
        let map_changed = self.converged_slot_order != self.slot_order
            || self.converged_slot_numbers != self.slot_numbers
            || self.converged_slot_owners != self.slot_owners;
        self.slot_map_diverged = self.has_converged_map && map_changed;
        if !self.has_converged_map || map_changed {
            self.converged_slot_order = self.slot_order.clone();
            self.converged_slot_numbers = self.slot_numbers.clone();
            self.converged_slot_owners = self.slot_owners.clone();
            self.has_converged_map = true;
        }
    }

    /// FOLD an APPLIED ack — the INTERIM projection between reports. It keeps
    /// the delta cursor advancing; the NEXT report reconciles (and, if it
    /// disagrees, overrides + surfaces).
    /// `lqos-101`: FOLD an APPLIED ack and STORE the DESIRED world key of the
    /// in-flight publish (the key captured on the Pending at encode time).
    /// `key` remains the folded applied-world key (cache/integrity/divergence
    /// unchanged); `desired_key` is the separate identity the early late-adopt
    /// guard compares. `None` (a pre-fix/sequence publish) keeps the folded
    /// fallback.
    /// Issue #339 U3: `block_list` is the normalized wire list the ACKed frame
    /// carried. An APPLIED ack means the frame (and therefore its block list)
    /// was installed — the install seam adopts a broker frame's list verbatim —
    /// so this is the bridge's believed applied list until a boot/attach reset.
    pub fn fold_ack_with_desired(
        &mut self,
        tx: DataplaneTransaction,
        desired_key: Option<String>,
        block_list: Vec<(u8, [u8; 16])>,
    ) {
        let key = super::translate::content_key(&tx);
        // Folded fallback ONLY when the Pending carried no frame key.
        self.desired_key = Some(desired_key.unwrap_or_else(|| key.clone()));
        self.key = Some(key);
        self.tx = Some(tx);
        self.block_list = Some(block_list);
        self.provenance = Some(BaseProvenance::AckFold);
    }

    /// Issue #339 U3: the block list the bridge is believed to have installed
    /// (`None` = unknown ⇒ the publisher re-asserts the configured list).
    pub fn block_list(&self) -> Option<&[(u8, [u8; 16])]> {
        self.block_list.as_deref()
    }

    /// Four-fix item 1 (`docs/pre_beta_four_fixes_card.md` §1, driver ruling
    /// 2026-11-27): converge the applied identities to the DESIRED world after
    /// a report adoption — but ONLY on normalized op-set equality.
    ///
    /// `delta == None` is never the gate: `semantic_diff` returns `None` both
    /// for a genuine NoOp and for a missing base (A1), and an op-level residual
    /// (an explicit Remove/Move, a duplicate op, or a held op) also yields an
    /// empty diff with a differing key. Compare the normalized op sets
    /// instead: the suspend floor is the one named normalization, so
    /// `content_key(apply_suspend_floor(desired)) == content_key(applied)` is
    /// the positive NoOp.
    ///
    /// On equality BOTH identities are updated: [`Self::key`] (the publish
    /// gate's `already_applied`) and [`Self::desired_key`]
    /// (`refresh_placement_stale`'s comparison). Updating only one leaves the
    /// other re-armed by the bridge's next (old) report — the jackrabbit
    /// symptom. On inequality the first differing op is returned (class/id +
    /// the op's debug form) so the caller can log the experiment.
    ///
    /// `Ok(true)` means an identity actually CHANGED (the steady-state report
    /// already carries the right values, so success logging stays quiet);
    /// `Ok(false)` is a no-op convergence or no base.
    pub(crate) fn converge_to_desired(
        &mut self,
        desired: &DataplaneTransaction,
        desired_world_key: &str,
    ) -> Result<bool, String> {
        // A1: a missing base is a HOLD, never an adopt.
        let Some(applied) = self.tx.as_ref() else {
            return Ok(false);
        };
        let floored = super::translate::apply_suspend_floor(desired);
        let desired_content = super::translate::content_key(&floored);
        let applied_content = super::translate::content_key(applied);
        if desired_content != applied_content {
            return Err(first_op_difference(applied, &floored));
        }
        // Report a CHANGE, not merely equality: the steady-state report
        // already carries the right identities, so the caller's success line
        // must not double the per-minute BASE_ADOPT noise.
        let changed = self.key.as_deref() != Some(applied_content.as_str())
            || self.desired_key.as_deref() != Some(desired_world_key);
        self.key = Some(applied_content);
        self.desired_key = Some(desired_world_key.to_string());
        Ok(changed)
    }

    /// The applied world's content key (the `last_applied` projection).
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// `lqos-101`: the DESIRED world key of the applied generation, if known.
    /// The late guard compares this against the report's verbatim desired key.
    pub fn desired_key(&self) -> Option<&str> {
        self.desired_key.as_deref()
    }

    /// The applied transaction (the `last_applied_tx` projection).
    pub fn tx(&self) -> Option<&DataplaneTransaction> {
        self.tx.as_ref()
    }

    /// Whether a base is known (A1: `false` ⇒ HOLD + surface + re-ask).
    pub fn has_base(&self) -> bool {
        self.tx.is_some()
    }

    /// The provenance of the current belief (A2).
    pub fn provenance(&self) -> Option<BaseProvenance> {
        self.provenance
    }

    /// The last adoption OVERRODE a diverging fold (A3).
    pub fn diverged(&self) -> bool {
        self.diverged
    }
}

/// Four-fix item 1 experiment: the FIRST op-level difference between the
/// applied report and the normalized desired world. `content_key` hashes only
/// the sorted ops, so a key mismatch with an empty diff can only be an op-level
/// residual — this names it (class + id + the op's debug form).
fn first_op_difference(
    applied: &DataplaneTransaction,
    desired: &DataplaneTransaction,
) -> String {
    let left = sorted_op_digests(applied);
    let right = sorted_op_digests(desired);
    let (mut i, mut j) = (0usize, 0usize);
    while i < left.len() && j < right.len() {
        match left[i].0.cmp(&right[j].0) {
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => {
                return format!("applied-only {} {}: {}", left[i].1, left[i].2, left[i].0);
            }
            std::cmp::Ordering::Greater => {
                return format!("desired-only {} {}: {}", right[j].1, right[j].2, right[j].0);
            }
        }
    }
    if let Some(extra) = left.get(i) {
        return format!("applied-only {} {}: {}", extra.1, extra.2, extra.0);
    }
    if let Some(extra) = right.get(j) {
        return format!("desired-only {} {}: {}", extra.1, extra.2, extra.0);
    }
    "op sets equal".to_string()
}

/// `(fingerprint, class, id)` per op, sorted by fingerprint. Duplicates stay
/// (a multiset compare, mirroring `content_key`).
fn sorted_op_digests(tx: &DataplaneTransaction) -> Vec<(String, &'static str, String)> {
    use lqos_dataplane_types::{DataplaneInnerOp, DataplaneLeafOp};
    let mut ops = Vec::with_capacity(
        tx.inner_ops.len() + tx.leaf_ops.len() + tx.mapping_ops.len(),
    );
    for op in &tx.inner_ops {
        let id = match op {
            DataplaneInnerOp::Upsert { node_id, .. }
            | DataplaneInnerOp::Remove { node_id }
            | DataplaneInnerOp::Move { node_id, .. } => node_id.clone(),
        };
        ops.push((format!("{op:?}"), "inner", id));
    }
    for op in &tx.leaf_ops {
        let id = match op {
            DataplaneLeafOp::Upsert { circuit_id, .. }
            | DataplaneLeafOp::Remove { circuit_id }
            | DataplaneLeafOp::Move { circuit_id, .. } => circuit_id.clone(),
        };
        ops.push((format!("{op:?}"), "leaf", id));
    }
    for op in &tx.mapping_ops {
        // Mapping ops have no single stable id field; the fingerprint is the
        // identity. A mapping residual is rare and the debug form is enough.
        ops.push((format!("{op:?}"), "mapping", "-".to_string()));
    }
    ops.sort();
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny applied tx (one leaf per id) — the content key is derived, not assumed.
    fn tx(generation: &str, circuits: &[&str]) -> DataplaneTransaction {
        use lqos_dataplane_types::{DataplaneLeafAqm, DataplaneRatePair};
        DataplaneTransaction {
            generation: generation.to_string(),
            inner_ops: vec![],
            leaf_ops: circuits
                .iter()
                .map(|id| lqos_dataplane_types::DataplaneLeafOp::Upsert {
                    circuit_id: (*id).to_string(),
                    parent_node_id: "s1".to_string(),
                    download: DataplaneRatePair {
                        commit_kbps: 10_000,
                        ceil_kbps: 20_000,
                    },
                    upload: DataplaneRatePair {
                        commit_kbps: 5_000,
                        ceil_kbps: 10_000,
                    },
                    aqm: DataplaneLeafAqm::None,
                    admin_up: true,
                })
                .collect(),
            mapping_ops: vec![],
            lpm_delta: vec![],
            steering_vlans: Vec::new(),
            schema_version: Some(2),
            apply_mode: Default::default(),
            circuit_capacity: None,
            blocked_prefixes: Vec::new(),
        }
    }

    /// A3 criterion 1: ONE owner is the only writer — reset/adopt/fold are the
    /// sole mutators, and the projections reflect exactly the last write.
    #[test]
    fn single_writer_projections_track_the_owner() {
        let mut applied = AppliedState::default();
        assert!(!applied.has_base(), "a fresh owner has no belief");
        assert_eq!(applied.provenance(), None);

        applied.reset();
        assert_eq!(applied.provenance(), Some(BaseProvenance::Reset));
        assert!(!applied.has_base());
        assert!(applied.key().is_none());

        let world = tx("g1", &["c1"]);
        applied.fold_ack_with_desired(world.clone(), None, Vec::new());
        assert_eq!(applied.provenance(), Some(BaseProvenance::AckFold));
        assert_eq!(applied.key(), Some(seam_key(&world).as_str()));
        assert_eq!(applied.tx().map(|t| t.generation.as_str()), Some("g1"));
        assert!(!applied.diverged(), "a fold is not itself a divergence");
    }

    /// A3 criterion 3: a report that DISAGREES with a folded ack WINS and is
    /// surfaced (returns `true`); a report that AGREES is not a divergence.
    #[test]
    fn report_overrides_a_diverging_fold_and_is_surfaced() {
        let mut applied = AppliedState::default();
        applied.fold_ack_with_desired(tx("g-fold", &["c1"]), None, Vec::new());
        // The report disagrees (a different world).
        let report = tx("g-report", &["c1", "c2"]);
        assert!(
            adopt_of(&mut applied, report.clone()),
            "the report must WIN over a diverging fold and be surfaced"
        );
        assert_eq!(applied.provenance(), Some(BaseProvenance::Report));
        assert_eq!(applied.key(), Some(seam_key(&report).as_str()));
        assert!(applied.diverged(), "the divergence is recorded");
    }

    /// `lqos-101`: fold an APPLIED ack with the DESIRED key carried by the
    /// publish. The report carries that same key (verbatim) while its
    /// transaction is the folded world with a DIFFERENT own key; the next
    /// report therefore AGREES by identity (no false divergence).
    #[test]
    fn fold_ack_with_the_desired_key_agrees_with_the_verbatim_report() {
        let mut applied = AppliedState::default();
        let folded = tx("g1", &["c1"]);
        let desired = tx("g1", &["c1", "c2"]);
        let desired_key = crate::bridge_broker::translate::content_key(&desired);
        assert_ne!(
            desired_key,
            crate::bridge_broker::translate::content_key(&folded)
        );

        let folded_key = crate::bridge_broker::translate::content_key(&folded);
        applied.fold_ack_with_desired(folded.clone(), Some(desired_key.clone()), Vec::new());
        assert_eq!(applied.provenance(), Some(BaseProvenance::AckFold));
        assert_eq!(
            applied.key(),
            Some(folded_key.as_str()),
            "the applied/cache key stays folded"
        );
        assert_eq!(applied.desired_key(), Some(desired_key.as_str()));

        let reported = AppliedGeneration {
            generation: "g1".to_string(),
            content_key: folded_key,
            desired_world_content_key: Some(desired_key.clone()),
            slot_order: None,
            owners: None,
            slot_numbers: None,
        };
        assert!(
            !applied.adopt(reported, folded, None),
            "the report's folded key agrees; the desired key is the separate identity"
        );
        assert_eq!(applied.desired_key(), Some(desired_key.as_str()));
        assert!(!applied.diverged());
    }

    /// `lqos-101` boot -> first publish: the boot report adopts the folded key
    /// with no desired field; the first publish's ack-fold stores its frame
    /// desired key; the post-publish report carries the SAME folded key + the
    /// desired field. No false divergence, and the desired identity advances.
    #[test]
    fn boot_to_first_publish_has_no_false_divergence() {
        let mut applied = AppliedState::default();
        let boot = tx("boot", &["c1"]);
        assert!(!adopt_of(&mut applied, boot.clone()));
        assert_eq!(applied.key(), Some(seam_key(&boot).as_str()));
        assert!(!applied.diverged());

        let folded = tx("first", &["c1"]);
        let desired = tx("first", &["c1", "c2"]);
        let desired_key = seam_key(&desired);
        applied.fold_ack_with_desired(folded.clone(), Some(desired_key.clone()), Vec::new());
        assert!(!applied.diverged(), "the boot base is not a divergence");

        let reported = AppliedGeneration {
            generation: "first".to_string(),
            content_key: seam_key(&folded),
            desired_world_content_key: Some(desired_key.clone()),
            slot_order: None,
            owners: None,
            slot_numbers: None,
        };
        assert!(
            !applied.adopt(reported, folded, None),
            "the folded keys agree; the desired field is separate"
        );
        assert!(!applied.diverged());
        assert_eq!(applied.desired_key(), Some(desired_key.as_str()));
    }

    /// Four-fix item 1: a report whose normalized op set EQUALS the desired
    /// world converges BOTH identities — the publish gate's `key` and
    /// `refresh_placement_stale`'s `desired_key` — so the bridge's next
    /// (old) report cannot re-arm the mismatch.
    #[test]
    fn converge_after_adopt_updates_both_identities_on_op_set_equality() {
        let world = tx("g-report", &["c1", "c2"]);
        let mut applied = AppliedState::default();
        // The bridge reports the world as applied but carries its OLD desired
        // frame key (the jackrabbit post-install shape).
        applied.adopt(
            AppliedGeneration {
                generation: world.generation.clone(),
                content_key: seam_key(&world),
                desired_world_content_key: Some("tx-old-desired".to_string()),
                slot_order: None,
                owners: None,
                slot_numbers: None,
            },
            world.clone(),
            None,
        );
        assert_eq!(applied.desired_key(), Some("tx-old-desired"));

        let desired_world_key = seam_key(&world);
        assert!(
            applied
                .converge_to_desired(&world, &desired_world_key)
                .expect("op sets are equal")
        );
        assert_eq!(applied.key(), Some(seam_key(&world).as_str()));
        assert_eq!(applied.desired_key(), Some(desired_world_key.as_str()));
    }

    /// Four-fix item 1 negative arm: an explicit Remove (an op-level residual
    /// the identity-keyed diff drops) and a duplicate op must NOT adopt.
    #[test]
    fn converge_refuses_op_level_residuals() {
        use lqos_dataplane_types::DataplaneLeafOp;
        let applied_world = tx("g", &["c1"]);
        let mut applied = AppliedState::default();
        adopt_of(&mut applied, applied_world.clone());

        // Explicit Remove of a circuit the applied world never had.
        let mut with_remove = applied_world.clone();
        with_remove.leaf_ops.push(DataplaneLeafOp::Remove {
            circuit_id: "c2".to_string(),
        });
        let err = applied
            .converge_to_desired(&with_remove, "tx-desired")
            .expect_err("a Remove residual must not adopt");
        assert!(err.contains("desired-only leaf c2"), "{err}");

        // Duplicate op: the same leaf twice. `content_key` hashes both pieces,
        // so the op multiset differs from the single applied op.
        let mut duplicate = applied_world.clone();
        duplicate.leaf_ops.push(applied_world.leaf_ops[0].clone());
        assert!(
            applied
                .converge_to_desired(&duplicate, "tx-desired")
                .is_err(),
            "a duplicate op must not adopt"
        );
        assert_eq!(applied.key(), Some(seam_key(&applied_world).as_str()));
        assert_ne!(applied.desired_key(), Some("tx-desired"));
    }

    /// Four-fix item 1 negative arm: no base means HOLD (A1), never adopt.
    #[test]
    fn converge_refuses_without_a_base() {
        let mut applied = AppliedState::default();
        assert!(
            !applied
                .converge_to_desired(&tx("g", &["c1"]), "tx-desired")
                .expect("no base is a hold, not an error")
        );
        assert!(applied.key().is_none());
        assert!(applied.desired_key().is_none());
    }

    /// A report that AGREES with the folded ack is not a divergence (the healthy
    /// interim case).
    #[test]
    fn agreeing_report_is_not_a_divergence() {
        let mut applied = AppliedState::default();
        let world = tx("g1", &["c1"]);
        applied.fold_ack_with_desired(world.clone(), None, Vec::new());
        assert!(
            !adopt_of(&mut applied, world),
            "an agreeing report is a no-op reconcile"
        );
        assert!(!applied.diverged());
    }

    /// A report adopted over a RESET (no fold) is not a divergence — there was
    /// nothing to disagree with.
    #[test]
    fn report_after_reset_is_not_a_divergence() {
        let mut applied = AppliedState::default();
        applied.reset();
        assert!(!adopt_of(&mut applied, tx("g1", &["c1"])));
        assert!(!applied.diverged());
    }

    /// The provenance labels are the audit-marker vocabulary (A2 contract).
    #[test]
    fn provenance_labels_match_the_audit_events() {
        assert_eq!(BaseProvenance::Report.as_str(), "BASE_ADOPT");
        assert_eq!(BaseProvenance::AckFold.as_str(), "BASE_ACK_FOLD");
        assert_eq!(BaseProvenance::Reset.as_str(), "BASE_RESET_NONE");
    }

    /// `lqos-74t.118.2`: an empty owner table is supported only for a true
    /// zero-leaf world. A pre-owner BOOT report with a restored world also
    /// serializes empty slot_order/owners (CBOR 0x80); it must stay UNAVAILABLE,
    /// not render every restored circuit unowned.
    #[test]
    fn empty_owner_table_is_supported_only_for_a_zero_leaf_world() {
        let boot_world = tx("boot", &["c1"]);
        let boot_key = seam_key(&boot_world);
        let mut boot = AppliedState::default();
        boot.adopt(
            AppliedGeneration {
                generation: "boot".to_string(),
                content_key: boot_key,
                desired_world_content_key: None,
                slot_order: Some(vec![]),
                owners: Some(vec![]),
                slot_numbers: Some(vec![]),
            },
            boot_world,
            None,
        );
        assert!(
            !boot.owners_reported(),
            "pre-owner boot with restored leaves must not claim an owner table"
        );
        assert!(boot.owners().is_empty());

        let zero_world = tx("zero", &[]);
        let zero_key = seam_key(&zero_world);
        let mut zero = AppliedState::default();
        zero.adopt(
            AppliedGeneration {
                generation: "zero".to_string(),
                content_key: zero_key,
                desired_world_content_key: None,
                slot_order: Some(vec![]),
                owners: Some(vec![]),
                slot_numbers: Some(vec![]),
            },
            zero_world,
            None,
        );
        assert!(
            zero.owners_reported(),
            "a true zero-circuit publish is a supported empty owner table"
        );

        let owned_world = tx("owned", &["c1"]);
        let owned_key = seam_key(&owned_world);
        let mut owned = AppliedState::default();
        owned.adopt(
            AppliedGeneration {
                generation: "owned".to_string(),
                content_key: owned_key,
                desired_world_content_key: None,
                slot_order: Some(vec!["c1".to_string()]),
                owners: Some(vec![0]),
                slot_numbers: Some(vec![1]),
            },
            owned_world,
            None,
        );
        assert!(owned.owners_reported());
    }

    /// `lqos-74t.191` P0.1: the adoption gate pairs names to SLOTS. A table
    /// that is not a consistent parallel slot_order/owners vector is rejected
    /// WHOLE — the detector then groups nothing rather than a wrong worker.
    #[test]
    fn inconsistent_slot_name_table_is_rejected_whole() {
        let cases = [
            // (slot_order, owners) — length mismatch.
            (vec!["c1".to_string()], vec![0u16, 1]),
            // A name that is not an applied leaf.
            (vec!["c1".to_string(), "ghost".to_string()], vec![0, 1]),
            // Duplicate name (two positions would claim different owners).
            (vec!["c1".to_string(), "c1".to_string()], vec![0, 1]),
            // The bridge's unresolved-owner sentinel.
            (vec!["c1".to_string(), "c2".to_string()], vec![0, u16::MAX]),
        ];
        for (slot_order, owners) in cases {
            let world = tx("g", &["c1", "c2"]);
            let key = seam_key(&world);
            let mut applied = AppliedState::default();
            applied.adopt(
                AppliedGeneration {
                    generation: "g".to_string(),
                    content_key: key,
                    desired_world_content_key: None,
                    slot_order: Some(slot_order.clone()),
                    owners: Some(owners.clone()),
                    // Match the owner vector's length; the gate rejects the
                    // length/duplicate/sentinel cases before slot identity.
                    slot_numbers: Some((1..=owners.len() as u64).collect()),
                },
                world,
            None,
            );
            assert!(
                applied.owners().is_empty(),
                "no name-keyed owner map for {slot_order:?}/{owners:?}"
            );
            assert!(
                applied.slot_owners().is_empty(),
                "no slot-indexed owner vector for {slot_order:?}/{owners:?}"
            );
            assert!(
                applied.slot_circuits().is_empty(),
                "no slot-indexed circuit table for {slot_order:?}/{owners:?}"
            );
        }

        // MUST 2 (v4 review): a pre-MUST-2 report with a dense name/owner
        // table but NO explicit slot numbers is rejected whole — the old
        // `position + 1` assumption is exactly the hole misassignment.
        let world = tx("g", &["c1", "c2"]);
        let key = seam_key(&world);
        let mut applied = AppliedState::default();
        applied.adopt(
            AppliedGeneration {
                generation: "g".to_string(),
                content_key: key,
                desired_world_content_key: None,
                slot_order: Some(vec!["c1".to_string(), "c2".to_string()]),
                owners: Some(vec![5, 7]),
                slot_numbers: None,
            },
            world,
            None,
        );
        assert!(
            applied.slot_owners().is_empty(),
            "a missing slot_numbers table is never indexed by dense position"
        );
        assert!(
            applied.slot_circuits().is_empty(),
            "a missing slot_numbers table never yields a slot->circuit guess"
        );

        // The consistent case builds ALL THREE: index 0 is the reserved
        // best-effort sentinel and slots come from the reported slot indices.
        let world = tx("g", &["c1", "c2"]);
        let key = seam_key(&world);
        let mut applied = AppliedState::default();
        applied.adopt(
            AppliedGeneration {
                generation: "g".to_string(),
                content_key: key,
                desired_world_content_key: None,
                slot_order: Some(vec!["c1".to_string(), "c2".to_string()]),
                owners: Some(vec![5, 7]),
                slot_numbers: Some(vec![1, 2]),
            },
            world,
            None,
        );
        assert_eq!(applied.owners().get("c1"), Some(&5));
        assert_eq!(applied.slot_owners(), &[u16::MAX, 5, 7]);
        assert_eq!(
            applied.slot_circuits(),
            &[None, Some("c1".to_string()), Some("c2".to_string())]
        );
    }

    /// MUST 2 (v4 review): a slot hole after a remove must not shift the
    /// tail. Without explicit slot numbers, `[0] + owners` put c18's owner at
    /// index 17 and returned `None` for the last circuit.
    #[test]
    fn slot_holes_keep_owner_identity_and_the_tail() {
        let world = tx("holes", &["c1", "c3", "c4"]);
        let key = seam_key(&world);
        let mut applied = AppliedState::default();
        applied.adopt(
            AppliedGeneration {
                generation: "holes".to_string(),
                content_key: key,
                desired_world_content_key: None,
                slot_order: Some(vec![
                    "c1".to_string(),
                    "c3".to_string(),
                    "c4".to_string(),
                ]),
                owners: Some(vec![4, 6, 7]),
                // c2's slot (2) was removed: slots 1, 3, 4 are live.
                slot_numbers: Some(vec![1, 3, 4]),
            },
            world,
            None,
        );
        assert_eq!(applied.owners().get("c3"), Some(&6));
        assert_eq!(applied.slot_owners().len(), 5, "sized to the highest slot");
        assert_eq!(applied.slot_owners()[1], 4);
        assert_eq!(applied.slot_owners()[2], u16::MAX, "the hole is not c3");
        assert_eq!(applied.slot_owners()[3], 6, "c3 stays on slot 3");
        assert_eq!(applied.slot_owners()[4], 7, "the tail is addressable");
        assert_eq!(applied.circuit_of_slot(0), None, "reserved best-effort");
        assert_eq!(applied.circuit_of_slot(1), Some("c1"));
        assert_eq!(applied.circuit_of_slot(2), None, "the hole has no circuit");
        assert_eq!(applied.circuit_of_slot(3), Some("c3"));
        assert_eq!(applied.circuit_of_slot(4), Some("c4"));
        assert_eq!(applied.circuit_of_slot(5), None, "past the highest slot");
    }

    /// `lqos-74t.219`: a churned slot table must fail CLOSED. Slots are the
    /// actual slot-table indices, never ownership-row numerics: a dead/reused
    /// numeric and a hole that collides with another circuit's live numeric
    /// resolve to `None` (the analytics row is dropped), never to a neighbour.
    #[test]
    fn churned_slot_table_fails_closed_and_never_mislabels_by_numeric() {
        // A consistent report whose slots are [1, 3]: slot 2 is a hole and
        // happens to collide with another circuit's live numeric id.
        let world = tx("churn", &["c1", "c3"]);
        let key = seam_key(&world);
        let mut applied = AppliedState::default();
        applied.adopt(
            AppliedGeneration {
                generation: "churn".to_string(),
                content_key: key,
                desired_world_content_key: None,
                slot_order: Some(vec!["c1".to_string(), "c3".to_string()]),
                owners: Some(vec![4, 6]),
                slot_numbers: Some(vec![1, 3]),
            },
            world,
            None,
        );
        assert_eq!(applied.circuit_of_slot(1), Some("c1"));
        assert_eq!(
            applied.circuit_of_slot(2),
            None,
            "a hole colliding with another circuit's live numeric must not resolve"
        );
        assert_eq!(applied.circuit_of_slot(3), Some("c3"));
        assert_eq!(
            applied.circuit_of_slot(5),
            None,
            "a dead/reused numeric outside the slot table must not resolve"
        );

        // A duplicate/zero/non-increasing slot vector is rejected WHOLE: no
        // numeric or dense-position fallback is ever attempted.
        for bad_slots in [
            vec![1u64, 1],
            vec![0u64, 2],
            vec![3u64, 2],
            vec![1u64, u64::MAX],
        ] {
            let world = tx("churn-bad", &["c1", "c3"]);
            let key = seam_key(&world);
            let mut rejected = AppliedState::default();
            rejected.adopt(
                AppliedGeneration {
                    generation: "churn-bad".to_string(),
                    content_key: key,
                    desired_world_content_key: None,
                    slot_order: Some(vec!["c1".to_string(), "c3".to_string()]),
                    owners: Some(vec![4, 6]),
                    slot_numbers: Some(bad_slots.clone()),
                },
                world,
                None,
            );
            assert!(
                rejected.slot_circuits().is_empty(),
                "an inconsistent slot table ({bad_slots:?}) must not build a join table"
            );
            assert!(rejected.slot_owners().is_empty());
            assert_eq!(rejected.circuit_of_slot(1), None);
        }

        // A length mismatch between the names and slots is rejected whole too.
        let world = tx("churn-short", &["c1", "c3"]);
        let key = seam_key(&world);
        let mut short = AppliedState::default();
        short.adopt(
            AppliedGeneration {
                generation: "churn-short".to_string(),
                content_key: key,
                desired_world_content_key: None,
                slot_order: Some(vec!["c1".to_string(), "c3".to_string()]),
                owners: Some(vec![4, 6]),
                slot_numbers: Some(vec![1]),
            },
            world,
            None,
        );
        assert!(short.slot_circuits().is_empty());
        assert!(short.slot_owners().is_empty());
    }

    /// `lqos-74t.219`: a re-attach reset drops the slot->circuit table with the
    /// rest of the applied belief (the analytics join then fails closed until
    /// the next consistent report).
    #[test]
    fn reset_clears_the_slot_circuit_table() {
        let world = tx("reset-slots", &["c1"]);
        let key = seam_key(&world);
        let mut applied = AppliedState::default();
        applied.adopt(
            AppliedGeneration {
                generation: "reset-slots".to_string(),
                content_key: key,
                desired_world_content_key: None,
                slot_order: Some(vec!["c1".to_string()]),
                owners: Some(vec![3]),
                slot_numbers: Some(vec![7]),
            },
            world,
            None,
        );
        assert_eq!(applied.circuit_of_slot(7), Some("c1"));
        applied.reset();
        assert!(applied.slot_circuits().is_empty());
        assert_eq!(applied.circuit_of_slot(7), None);
    }

    /// `lqos-74t.219` plumbing: the analytics reader consumes the broker's
    /// published snapshot, not the `AppliedState` directly. Publish a
    /// consistent report, resolve a live slot and a hole, then clear on the
    /// re-attach path. This is the test that would have caught a forgotten
    /// static/publish/clear and the bead's exact empty-table symptom.
    #[test]
    fn publish_and_clear_the_slot_circuit_table_for_the_join() {
        static PLUMBING_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = PLUMBING_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let world = tx("slot-plumbing", &["unit-1000", "unit-1001"]);
        let key = seam_key(&world);
        let mut applied = AppliedState::default();
        applied.adopt(
            AppliedGeneration {
                generation: "slot-plumbing".to_string(),
                content_key: key,
                desired_world_content_key: None,
                slot_order: Some(vec!["unit-1000".to_string(), "unit-1001".to_string()]),
                owners: Some(vec![0, 1]),
                slot_numbers: Some(vec![1, 2]),
            },
            world,
            None,
        );

        super::super::publish_cpu_workers_snapshot(&applied, None);
        let published = super::super::applied_slot_circuits_snapshot();
        assert_eq!(
            published.get(1).and_then(|slot| slot.as_deref()),
            Some("unit-1000")
        );
        assert_eq!(
            published.get(2).and_then(|slot| slot.as_deref()),
            Some("unit-1001")
        );
        assert_eq!(published.get(3), None, "the table stops at the highest slot");

        super::super::clear_cpu_workers_snapshot();
        assert!(
            super::super::applied_slot_circuits_snapshot().is_empty(),
            "a re-attach clears the join's table"
        );
    }

    /// MUST 2 (v4 review): the field's 2,028-circuit world with one removed
    /// slot must resolve EVERY live circuit by its actual slot, leave the
    /// hole unowned, and keep the last slot addressable through the broker.
    #[test]
    fn two_thousand_twenty_eight_circuits_index_by_actual_slot() {
        // 2,028 live circuits; slot 17 was removed, so their actual slots run
        // 1..=16 then 18..=2029. `slot_order` stays dense (2,028 names).
        let live = 2_028usize;
        let names: Vec<String> = (1..=live).map(|i| format!("c{i}")).collect();
        let mut slot_numbers = Vec::with_capacity(live);
        let mut owners = Vec::with_capacity(live);
        for (index, slot) in (1..=live as u64 + 1).filter(|s| *s != 17).enumerate() {
            slot_numbers.push(slot);
            owners.push(u16::try_from(index % 34).expect("worker id fits"));
        }
        assert_eq!(slot_numbers.len(), live);
        assert_eq!(slot_numbers.last(), Some(&2029u64));
        let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let world = tx("field-2028", &name_refs);
        let key = seam_key(&world);
        let mut applied = AppliedState::default();
        applied.adopt(
            AppliedGeneration {
                generation: "field-2028".to_string(),
                content_key: key,
                desired_world_content_key: None,
                slot_order: Some(names.clone()),
                owners: Some(owners.clone()),
                slot_numbers: Some(slot_numbers.clone()),
            },
            world,
            None,
        );
        assert_eq!(applied.slot_owners().len(), 2030);
        for (slot, owner) in slot_numbers.iter().zip(owners.iter()) {
            let index = usize::try_from(*slot).expect("slot fits");
            assert_eq!(applied.slot_owners()[index], *owner);
        }
        assert_eq!(applied.slot_owners()[17], u16::MAX, "the remove hole");
        assert_eq!(
            applied.slot_owners()[2029],
            owners[owners.len() - 1],
            "the last live slot is not shifted off the tail"
        );
    }

    fn seam_key(tx: &DataplaneTransaction) -> String {
        crate::bridge_broker::translate::content_key(tx)
    }

    /// WP3: adopt a world via the TYPED `AppliedGeneration` (the bridge's
    /// reported applied) — the tests never set the belief directly.
    fn adopt_of(applied: &mut AppliedState, world: DataplaneTransaction) -> bool {
        let reported = AppliedGeneration {
            generation: world.generation.clone(),
            content_key: seam_key(&world),
            desired_world_content_key: None,
            slot_order: None,
            owners: None,
            slot_numbers: None,
        };
        applied.adopt(reported, world, None)
    }

    /// WP3 (`docs/wp2_wp3_fence_convergence_and_adopt_card.md` §2): the adopt is
    /// EXPLICIT + TYPED and the base can NOT diverge from the bridge's reported
    /// applied — (a) an ack-fold is INTERIM (optimistic), never authoritative;
    /// (b) a report CONFIRMS it (agreement => not diverged); (c) a report that
    /// disagrees WINS + is surfaced; (d) a reset (bridge restart) drops the base
    /// so the boot report re-adopts.
    #[test]
    fn the_typed_adopt_is_explicit_and_cannot_diverge() {
        // (a) a fold alone is INTERIM (optimistic) — never the `Report` truth.
        let mut applied = AppliedState::default();
        applied.fold_ack_with_desired(tx("g1", &["c1"]), None, Vec::new());
        assert_eq!(applied.provenance(), Some(BaseProvenance::AckFold));
        // (b) the SAME world comes back in a report => confirmed, no divergence.
        assert!(!adopt_of(&mut applied, tx("g1", &["c1"])));
        assert_eq!(applied.provenance(), Some(BaseProvenance::Report));
        assert!(!applied.diverged());
        // (c) a report that DISAGREES wins + is surfaced.
        applied.fold_ack_with_desired(tx("g2", &["c1"]), None, Vec::new());
        assert!(adopt_of(&mut applied, tx("g2", &["c1", "c2"])));
        assert!(applied.diverged());
        // (d) a restart RESETS the base; the next report re-adopts (no stale base).
        applied.reset();
        assert!(!applied.has_base());
        assert_eq!(applied.provenance(), Some(BaseProvenance::Reset));
        assert!(!adopt_of(&mut applied, tx("g3", &["c1"])));
        assert_eq!(applied.provenance(), Some(BaseProvenance::Report));
    }
}
