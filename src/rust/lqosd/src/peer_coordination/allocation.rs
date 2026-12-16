//! Pure local-activity sampling, remote-activity state, and peer rate caps.
//!
//! Local activity is read from the bridge analytics snapshot keyed by exact
//! product `circuit_id` strings. Remote snapshots are received with an injected
//! monotonic `Instant`, track per-circuit/direction last-positive timestamps,
//! hold activity for [`ACTIVITY_HOLD`] after the last positive report, and
//! expire a peer's entire report state [`PEER_SNAPSHOT_EXPIRY`] after its last
//! valid report. Per-peer authenticated session high-water marks (`session_id`,
//! `boot_id`, `last_seq`) are retained independently of that expiring activity
//! state. The cap formula counts fresh active remote peers for a
//! `(circuit_id, direction)` pair and never increases a configured rate.

use super::protocol::{
    MAX_SNAPSHOT_ROWS, PROTOCOL_VERSION, Snapshot, SnapshotRow, is_valid_circuit_id, normalize_ip,
};
use lqos_dataplane_types::{
    DataplaneLeafOp, DataplaneRatePair, DataplaneTransaction, SUSPEND_RATE_KBPS,
};
use lqos_utils::units::DownUpOrder;
use parking_lot::RwLock;
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Maximum age of a bridge analytics snapshot for a local sample, inclusive.
pub(crate) const LOCAL_SAMPLE_MAX_AGE: Duration = Duration::from_secs(3);
/// Maximum row `last_seen_nanos` for a fresh local row, inclusive.
pub(crate) const ROW_LAST_SEEN_MAX_NANOS: u64 = 3_000_000_000;
/// How long a positive observation keeps a direction active (strictly under).
pub(crate) const ACTIVITY_HOLD: Duration = Duration::from_secs(3);
/// How long a peer snapshot remains fresh after its last valid report
/// (strictly under).
pub(crate) const PEER_SNAPSHOT_EXPIRY: Duration = Duration::from_secs(4);
/// Upper bound on peer session high-water entries tracked by the receiver.
const MAX_TRACKED_PEERS: usize = 1024;
/// Upper bound on active circuit/direction entries retained per peer.
const MAX_TRACKED_ENTRIES_PER_PEER: usize = MAX_SNAPSHOT_ROWS * 4;

/// Traffic direction for a circuit's rate pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Direction {
    /// Download direction (`download` pair).
    Down,
    /// Upload direction (`upload` pair).
    Up,
}

/// Why a remote report was rejected without mutating receiver state.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub(crate) enum ReceiveRejection {
    /// The report came from a session older than the peer's latest session.
    #[error("peer report came from a stale session")]
    StaleSession,
    /// The report's sequence did not advance the peer's same-boot high-water mark.
    #[error("peer report sequence did not advance beyond the peer high-water mark")]
    ReplayedSequence,
    /// The report changed boot identity within an already promoted session.
    #[error("peer report changed boot identity inside an authenticated session")]
    BootChangedWithinSession,
    /// The report carried an unsupported wire version.
    #[error("peer report used an unsupported protocol version")]
    UnsupportedVersion,
    /// The bounded peer-session table is full.
    #[error("peer report was rejected because the tracked peer limit is reached")]
    PeerLimitReached,
}

/// Overflow-safe offered rate in kilobits per second: `ceil(bytes * 8 / 1000)`.
pub(crate) fn offered_kbps(bytes_per_second: u64) -> u64 {
    let bits = u128::from(bytes_per_second) * 8;
    let kbps = bits.div_ceil(1000);
    // The mathematical maximum (u64::MAX * 8 / 1000) fits comfortably in u64;
    // clamp defensively for any future widening change.
    u64::try_from(kbps).unwrap_or(u64::MAX)
}

/// Filters, sorts, and truncates snapshot rows to the wire bounds.
///
/// Keeps only rows with a valid circuit id and positive offered traffic in at
/// least one direction. Sorting by circuit id keeps wire output deterministic.
pub(crate) fn prepare_snapshot_rows(mut rows: Vec<SnapshotRow>) -> Vec<SnapshotRow> {
    rows.retain(|row| {
        is_valid_circuit_id(&row.circuit_id) && (row.down_kbps > 0 || row.up_kbps > 0)
    });
    rows.sort_unstable_by(|left, right| left.circuit_id.cmp(&right.circuit_id));
    rows.truncate(MAX_SNAPSHOT_ROWS);
    rows
}

/// PURE: derives active rows from a bridge analytics snapshot at `now`.
///
/// A sample requires a non-stale snapshot, `received_at` no older than
/// [`LOCAL_SAMPLE_MAX_AGE`] (inclusive), and each row's `last_seen_nanos` no
/// greater than [`ROW_LAST_SEEN_MAX_NANOS`]. Offered rates use the ENQUEUED
/// `bytes_per_second` series, never `shaped_bytes_per_second`.
pub(crate) fn local_active_rows(
    snapshot: &crate::bridge_analytics::BridgeStatsSnapshot,
    now: Instant,
) -> Vec<SnapshotRow> {
    if snapshot.stale {
        return Vec::new();
    }
    let Some(received_at) = snapshot.received_at else {
        return Vec::new();
    };
    if now.saturating_duration_since(received_at) > LOCAL_SAMPLE_MAX_AGE {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for (circuit_id, row) in &snapshot.by_circuit_id {
        if row.last_seen_nanos > ROW_LAST_SEEN_MAX_NANOS {
            continue;
        }
        let down_kbps = offered_kbps(row.bytes_per_second.down);
        let up_kbps = offered_kbps(row.bytes_per_second.up);
        if down_kbps == 0 && up_kbps == 0 {
            continue;
        }
        rows.push(SnapshotRow {
            circuit_id: circuit_id.clone(),
            down_kbps,
            up_kbps,
        });
    }
    prepare_snapshot_rows(rows)
}

/// Reads the current bridge analytics snapshot and returns active rows.
///
/// Side effect: reads the process-global analytics snapshot. This is called by
/// the sender task only when peer coordination is enabled.
pub(crate) fn sample_local_rows(now: Instant) -> Vec<SnapshotRow> {
    let snapshot = crate::bridge_analytics::snapshot();
    local_active_rows(&snapshot, now)
}

/// The pure peer cap formula for a base ceiling `R` and `P` fresh active
/// remote peers: `R` when `P == 0` or `R == 0`, otherwise
/// `max(1, floor(R / (P + 1)))`.
///
/// The local node is always counted unconditionally via `P + 1`.
pub(crate) fn capped_ceiling_kbps(base_ceil_kbps: u32, remote_active_peers: usize) -> u32 {
    if remote_active_peers == 0 || base_ceil_kbps == 0 {
        return base_ceil_kbps;
    }
    let divisor = (remote_active_peers as u64).saturating_add(1);
    let capped = (u64::from(base_ceil_kbps) / divisor).max(1);
    u32::try_from(capped).unwrap_or(u32::MAX)
}

fn pair_is_suspend_exempt(pair: &DataplaneRatePair) -> bool {
    (pair.commit_kbps == 0 && pair.ceil_kbps == 0)
        || (pair.commit_kbps == SUSPEND_RATE_KBPS && pair.ceil_kbps == SUSPEND_RATE_KBPS)
}

fn capped_direction_pair(
    pair: &DataplaneRatePair,
    remote_active_peers: impl FnOnce() -> usize,
) -> DataplaneRatePair {
    if pair_is_suspend_exempt(pair) || pair.ceil_kbps == 0 {
        return *pair;
    }
    let remote = remote_active_peers();
    if remote == 0 {
        return *pair;
    }
    let cap = capped_ceiling_kbps(pair.ceil_kbps, remote);
    let new_ceil = pair.ceil_kbps.min(cap);
    let new_commit = pair.commit_kbps.min(new_ceil);
    DataplaneRatePair {
        commit_kbps: new_commit,
        ceil_kbps: new_ceil,
    }
}

/// Sparse per-circuit directional bandwidth reserved by active remote peer
/// caps, in kbps.
///
/// Each entry holds `base compiled leaf ceil - effective capped ceil` for one
/// exact circuit id. Circuits without a peer-cap reduction are absent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PeerReservations {
    by_circuit: HashMap<String, DownUpOrder<u32>>,
}

impl PeerReservations {
    /// Returns the reserved `(down, up)` kbps for `circuit_id`, or zeros when
    /// the circuit had no peer-cap reduction.
    pub(crate) fn lookup(&self, circuit_id: &str) -> DownUpOrder<u32> {
        self.by_circuit
            .get(circuit_id)
            .copied()
            .unwrap_or(DownUpOrder::zeroed())
    }

    #[cfg(test)]
    pub(crate) fn from_entries(entries: &[(&str, u32, u32)]) -> Self {
        let by_circuit = entries
            .iter()
            .map(|&(circuit_id, down, up)| {
                (circuit_id.to_string(), DownUpOrder::new(down, up))
            })
            .collect();
        Self { by_circuit }
    }
}

/// PURE: overlays peer caps on a desired transaction, direction independently,
/// and collects the sparse directional reservations in the same leaf traversal.
///
/// Skips suspended `0/0` and exact `SUSPEND_RATE_KBPS/1024/1024` pairs, skips
/// directions with `P == 0` or `R == 0`, and never increases either rate. Every
/// other field (inner ops, mappings, AQM, placement, generation, schema,
/// steering, blocked prefixes) is copied unchanged. Returns the original
/// borrow when no leaf changes and clones only on the first actual change.
/// A reservation is `base ceil - effective capped ceil` per direction; it is
/// zero and omitted when the pair is unchanged (no remote peers, no effective
/// reduction, base ceil zero, or a suspend-exempt pair).
pub(crate) fn apply_peer_caps<'a>(
    tx: &'a DataplaneTransaction,
    mut active_remote_peers: impl FnMut(&str, Direction) -> usize,
) -> (Cow<'a, DataplaneTransaction>, PeerReservations) {
    let mut changed: Option<DataplaneTransaction> = None;
    let mut reservations = PeerReservations::default();
    for (index, op) in tx.leaf_ops.iter().enumerate() {
        let DataplaneLeafOp::Upsert {
            circuit_id,
            download,
            upload,
            ..
        } = op
        else {
            continue;
        };
        let new_download =
            capped_direction_pair(download, || active_remote_peers(circuit_id, Direction::Down));
        let new_upload =
            capped_direction_pair(upload, || active_remote_peers(circuit_id, Direction::Up));
        let reserved_down = download.ceil_kbps.saturating_sub(new_download.ceil_kbps);
        let reserved_up = upload.ceil_kbps.saturating_sub(new_upload.ceil_kbps);
        if reserved_down > 0 || reserved_up > 0 {
            reservations.by_circuit.insert(
                circuit_id.clone(),
                DownUpOrder::new(reserved_down, reserved_up),
            );
        }
        if new_download != *download || new_upload != *upload {
            let world = changed.get_or_insert_with(|| tx.clone());
            if let DataplaneLeafOp::Upsert {
                download: target_download,
                upload: target_upload,
                ..
            } = &mut world.leaf_ops[index]
            {
                *target_download = new_download;
                *target_upload = new_upload;
            }
        }
    }
    let world = match changed {
        Some(world) => Cow::Owned(world),
        None => Cow::Borrowed(tx),
    };
    (world, reservations)
}

/// One peer's received report state.
struct PeerReportState {
    last_report_at: Instant,
    down: HashMap<String, Instant>,
    up: HashMap<String, Instant>,
}

impl PeerReportState {
    #[cfg(test)]
    fn entries_for(&self, direction: Direction) -> &HashMap<String, Instant> {
        match direction {
            Direction::Down => &self.down,
            Direction::Up => &self.up,
        }
    }

    /// Evicts the oldest observations until the directional entry count fits
    /// `cap`. Returns true when at least one directional entry was removed.
    fn enforce_entry_cap(&mut self, cap: usize) -> bool {
        let total = self.down.len() + self.up.len();
        if total <= cap {
            return false;
        }
        let mut stamped: Vec<(Instant, bool, String)> = Vec::with_capacity(total);
        stamped.extend(
            self.down
                .iter()
                .map(|(circuit_id, at)| (*at, false, circuit_id.clone())),
        );
        stamped.extend(
            self.up
                .iter()
                .map(|(circuit_id, at)| (*at, true, circuit_id.clone())),
        );
        stamped.sort_unstable_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.2.cmp(&right.2))
        });
        let remove_count = total - cap;
        for (_, is_up, circuit_id) in stamped.into_iter().take(remove_count) {
            if is_up {
                self.up.remove(&circuit_id);
            } else {
                self.down.remove(&circuit_id);
            }
        }
        true
    }
}

/// Outcome of pruning expired peer state at a point in time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PruneOutcome {
    /// Any peer or directional entry was removed (used by `maintain`).
    removed: bool,
    /// A directional membership entry was removed (invalidates derived caps).
    membership_changed: bool,
}

/// Materialized counts of fresh active remote peers per circuit and
/// direction, derived from a pruned activity snapshot in one traversal.
#[derive(Debug, Default)]
pub(crate) struct ActiveDirectionCounts {
    down: HashMap<String, usize>,
    up: HashMap<String, usize>,
}

impl ActiveDirectionCounts {
    /// Number of fresh active remote peers for `(circuit_id, direction)`.
    pub(crate) fn count(&self, circuit_id: &str, direction: Direction) -> usize {
        match direction {
            Direction::Down => self.down.get(circuit_id).copied().unwrap_or(0),
            Direction::Up => self.up.get(circuit_id).copied().unwrap_or(0),
        }
    }
}

/// Per-peer authenticated session high-water mark.
///
/// Kept independently of the expiring activity state so peer expiry does not
/// forget which boot/sequence the peer last authenticated with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PeerSession {
    session_id: u64,
    boot_id: u64,
    last_seq: u64,
}

/// Pure receiver state for remote peer reports, evaluated with injected time.
#[derive(Default)]
struct ActivityState {
    sessions: HashMap<IpAddr, PeerSession>,
    peers: HashMap<IpAddr, PeerReportState>,
}

impl ActivityState {
    /// Removes expired reports and stale positive observations at `now`.
    ///
    /// `removed` reports any state change (including an empty peer expiring);
    /// `membership_changed` tracks only additions/removals of directional
    /// circuit entries, which are the only changes that can affect peer caps.
    fn prune(&mut self, now: Instant) -> PruneOutcome {
        let mut outcome = PruneOutcome::default();
        self.peers.retain(|_, peer| {
            let fresh = now.saturating_duration_since(peer.last_report_at) < PEER_SNAPSHOT_EXPIRY;
            if !fresh {
                outcome.removed = true;
                if !peer.down.is_empty() || !peer.up.is_empty() {
                    outcome.membership_changed = true;
                }
            }
            fresh
        });
        for peer in self.peers.values_mut() {
            let down_before = peer.down.len();
            let up_before = peer.up.len();
            peer.down
                .retain(|_, at| now.saturating_duration_since(*at) < ACTIVITY_HOLD);
            peer.up
                .retain(|_, at| now.saturating_duration_since(*at) < ACTIVITY_HOLD);
            if peer.down.len() != down_before || peer.up.len() != up_before {
                outcome.removed = true;
                outcome.membership_changed = true;
            }
        }
        outcome
    }

    /// Validates and promotes the peer's authenticated session/report state,
    /// then atomically replaces its activity snapshot. Returns true when the
    /// cap-relevant directional membership changed.
    ///
    /// All rejection checks run before any state mutation. A newer accept-order
    /// session may reset the sequence only when it authenticates a different
    /// boot id; the same boot must advance the sequence across reconnects. A
    /// boot change inside an existing session is rejected. Timestamp refreshes
    /// and session high-water updates alone do not count as membership
    /// changes.
    fn receive_report(
        &mut self,
        peer: IpAddr,
        session_id: u64,
        snapshot: &Snapshot,
        now: Instant,
        entry_cap: usize,
    ) -> Result<bool, ReceiveRejection> {
        if snapshot.version != PROTOCOL_VERSION {
            return Err(ReceiveRejection::UnsupportedVersion);
        }
        let peer = normalize_ip(peer);
        let next_session = match self.sessions.get(&peer).copied() {
            Some(current) => {
                if session_id < current.session_id {
                    return Err(ReceiveRejection::StaleSession);
                }
                if session_id == current.session_id {
                    if snapshot.boot_id != current.boot_id {
                        return Err(ReceiveRejection::BootChangedWithinSession);
                    }
                    if snapshot.seq <= current.last_seq {
                        return Err(ReceiveRejection::ReplayedSequence);
                    }
                } else if snapshot.boot_id == current.boot_id && snapshot.seq <= current.last_seq {
                    return Err(ReceiveRejection::ReplayedSequence);
                }
                PeerSession {
                    session_id,
                    boot_id: snapshot.boot_id,
                    last_seq: snapshot.seq,
                }
            }
            None => {
                if self.sessions.len() >= MAX_TRACKED_PEERS {
                    return Err(ReceiveRejection::PeerLimitReached);
                }
                PeerSession {
                    session_id,
                    boot_id: snapshot.boot_id,
                    last_seq: snapshot.seq,
                }
            }
        };
        self.sessions.insert(peer, next_session);
        let mut membership_changed = self.prune(now).membership_changed;
        let previous = self.peers.remove(&peer);
        let mut next = match previous {
            Some(previous) => PeerReportState {
                last_report_at: now,
                down: previous.down,
                up: previous.up,
            },
            None => PeerReportState {
                last_report_at: now,
                down: HashMap::new(),
                up: HashMap::new(),
            },
        };
        for row in &snapshot.rows {
            if !is_valid_circuit_id(&row.circuit_id) {
                continue;
            }
            if row.down_kbps > 0 && next.down.insert(row.circuit_id.clone(), now).is_none() {
                membership_changed = true;
            }
            if row.up_kbps > 0 && next.up.insert(row.circuit_id.clone(), now).is_none() {
                membership_changed = true;
            }
        }
        if next.enforce_entry_cap(entry_cap) {
            membership_changed = true;
        }
        self.peers.insert(peer, next);
        Ok(membership_changed)
    }

    /// Materializes directional active peer counts for the already-pruned
    /// state. Every retained peer and directional entry is fresh at the prune
    /// timestamp, so one traversal over all peers yields the same counts as
    /// the per-lookup scan.
    fn active_direction_counts(&self) -> ActiveDirectionCounts {
        let mut counts = ActiveDirectionCounts::default();
        for peer in self.peers.values() {
            for circuit_id in peer.down.keys() {
                *counts.down.entry(circuit_id.clone()).or_insert(0) += 1;
            }
            for circuit_id in peer.up.keys() {
                *counts.up.entry(circuit_id.clone()).or_insert(0) += 1;
            }
        }
        counts
    }

    #[cfg(test)]
    fn active_peer_count(&self, circuit_id: &str, direction: Direction, now: Instant) -> usize {
        self.peers
            .values()
            .filter(|peer| {
                if now.saturating_duration_since(peer.last_report_at) >= PEER_SNAPSHOT_EXPIRY {
                    return false;
                }
                peer.entries_for(direction)
                    .get(circuit_id)
                    .is_some_and(|at| now.saturating_duration_since(*at) < ACTIVITY_HOLD)
            })
            .count()
    }

    #[cfg(test)]
    fn tracked_peer_count(&self) -> usize {
        self.peers.len()
    }
}

/// Shared remote-activity view used by the network receiver and the broker.
///
/// A monotonic `revision` increments whenever received activity state changes
/// or expired state is pruned, so the broker can reuse a derived effective
/// artifact while its base artifact and activity revision are unchanged.
pub struct PeerActivity {
    state: RwLock<ActivityState>,
    revision: AtomicU64,
}

impl PeerActivity {
    /// Creates an empty activity view with no allocated peer state.
    pub(crate) fn new() -> Self {
        Self {
            state: RwLock::new(ActivityState::default()),
            revision: AtomicU64::new(0),
        }
    }

    /// Current activity revision.
    #[cfg(test)]
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Promotes and atomically applies an already authenticated report for
    /// `peer`.
    ///
    /// Callers must verify the frame HMAC, sender identity, and per-stream
    /// sequence before calling. Session promotion happens under the same write
    /// lock as report application, so an older session, a replayed same-boot
    /// sequence, or a mid-session boot change is rejected before any state
    /// mutation or revision bump. The per-peer `{session_id, boot_id, last_seq}`
    /// high-water entry outlives activity expiry. Rows for invalid or empty
    /// circuit ids are ignored; zero-valued directions do not refresh their
    /// last-positive timestamp. The revision increments under the write guard
    /// only when cap-relevant directional membership changed.
    pub(crate) fn apply_report(
        &self,
        peer: IpAddr,
        session_id: u64,
        snapshot: &Snapshot,
        now: Instant,
    ) -> Result<(), ReceiveRejection> {
        self.apply_report_with_cap(
            peer,
            session_id,
            snapshot,
            now,
            MAX_TRACKED_ENTRIES_PER_PEER,
        )
    }

    fn apply_report_with_cap(
        &self,
        peer: IpAddr,
        session_id: u64,
        snapshot: &Snapshot,
        now: Instant,
        entry_cap: usize,
    ) -> Result<(), ReceiveRejection> {
        let mut state = self.state.write();
        let membership_changed =
            state.receive_report(peer, session_id, snapshot, now, entry_cap)?;
        if membership_changed {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Prunes expired peers and observations using the caller's current
    /// `Instant`. Returns true when any state was removed, independently of
    /// whether cap-relevant membership changed. Bumps the revision under the
    /// write guard only when directional membership changed so a broker-side
    /// effective cache is invalidated.
    #[cfg(test)]
    pub(crate) fn maintain(&self, now: Instant) -> bool {
        let mut state = self.state.write();
        let outcome = state.prune(now);
        if outcome.membership_changed {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        outcome.removed
    }

    /// Prunes expired state at `now` and returns the revision consistent with
    /// that pruned state. When `known_revision` is stale or absent, the
    /// directional active counts are materialized in one traversal while the
    /// same write guard is still held; on a revision hit `None` is returned so
    /// the caller reuses its cached effective world. The guard is released
    /// before the caller overlays caps or computes a content key.
    pub(crate) fn pruned_revision_and_counts(
        &self,
        now: Instant,
        known_revision: Option<u64>,
    ) -> (u64, Option<ActiveDirectionCounts>) {
        let mut state = self.state.write();
        let outcome = state.prune(now);
        if outcome.membership_changed {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        let revision = self.revision.load(Ordering::Acquire);
        let counts = if known_revision == Some(revision) {
            None
        } else {
            Some(state.active_direction_counts())
        };
        (revision, counts)
    }

    /// Number of fresh active remote peers for `(circuit_id, direction)` at
    /// `now`. Test-only scan helper; production materializes counts once per
    /// cache miss via [`Self::pruned_revision_and_counts`].
    #[cfg(test)]
    pub(crate) fn active_peer_count(
        &self,
        circuit_id: &str,
        direction: Direction,
        now: Instant,
    ) -> usize {
        self.state
            .read()
            .active_peer_count(circuit_id, direction, now)
    }

    /// Number of peer report entries currently retained (pruned state only).
    #[cfg(test)]
    pub(crate) fn tracked_peer_count(&self) -> usize {
        self.state.read().tracked_peer_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_analytics::translate::CircuitLiveRow;
    use crate::bridge_analytics::BridgeStatsSnapshot;
    use lqos_utils::units::DownUpOrder;
    use lqos_dataplane_types::{DataplaneInnerOp, DataplaneLeafAqm};

    fn row(circuit_id: &str, down_kbps: u64, up_kbps: u64) -> SnapshotRow {
        SnapshotRow {
            circuit_id: circuit_id.to_string(),
            down_kbps,
            up_kbps,
        }
    }

    fn report(seq: u64, boot_id: u64, rows: Vec<SnapshotRow>) -> Snapshot {
        Snapshot {
            version: PROTOCOL_VERSION,
            sender_ip: "192.0.2.1".parse().expect("snapshot sender"),
            boot_id,
            seq,
            timestamp_ms: 0,
            rows,
        }
    }

    fn snapshot(rows: Vec<SnapshotRow>) -> Snapshot {
        report(1, 1, rows)
    }

    fn peer(ip: &str) -> IpAddr {
        ip.parse().expect("peer ip")
    }

    fn pair(commit_kbps: u32, ceil_kbps: u32) -> DataplaneRatePair {
        DataplaneRatePair {
            commit_kbps,
            ceil_kbps,
        }
    }

    fn world_with_leaves(leaves: Vec<DataplaneLeafOp>) -> DataplaneTransaction {
        DataplaneTransaction {
            generation: "gen-peer-test".to_string(),
            inner_ops: vec![DataplaneInnerOp::Upsert {
                node_id: "site-1".to_string(),
                parent_node_id: "root".to_string(),
                download: pair(1_000_000, 10_000_000),
                upload: pair(1_000_000, 10_000_000),
            }],
            leaf_ops: leaves,
            mapping_ops: Vec::new(),
            lpm_delta: Vec::new(),
            steering_vlans: Vec::new(),
            schema_version: Some(2),
            apply_mode: Default::default(),
            circuit_capacity: Some(4096),
            blocked_prefixes: Vec::new(),
        }
    }

    fn leaf(
        circuit_id: &str,
        download: DataplaneRatePair,
        upload: DataplaneRatePair,
    ) -> DataplaneLeafOp {
        DataplaneLeafOp::Upsert {
            circuit_id: circuit_id.to_string(),
            parent_node_id: "site-1".to_string(),
            download,
            upload,
            aqm: DataplaneLeafAqm::Cake {
                diffserv4: true,
                rtt_ms: Some(12),
            },
            admin_up: true,
        }
    }

    fn leaf_pairs(tx: &DataplaneTransaction, circuit_id: &str) -> (DataplaneRatePair, DataplaneRatePair) {
        tx.leaf_ops
            .iter()
            .find_map(|op| match op {
                DataplaneLeafOp::Upsert {
                    circuit_id: id,
                    download,
                    upload,
                    ..
                } if id == circuit_id => Some((*download, *upload)),
                _ => None,
            })
            .expect("leaf present")
    }

    fn live_row(bytes_per_second: DownUpOrder<u64>) -> CircuitLiveRow {
        CircuitLiveRow {
            bytes_per_second,
            last_seen_nanos: 100,
            ..CircuitLiveRow::default()
        }
    }

    #[test]
    fn offered_kbps_rounds_up_and_is_overflow_safe() {
        assert_eq!(offered_kbps(0), 0);
        assert_eq!(offered_kbps(1), 1);
        assert_eq!(offered_kbps(125), 1);
        assert_eq!(offered_kbps(126), 2);
        assert_eq!(offered_kbps(1_000), 8);
        let max = offered_kbps(u64::MAX);
        let expected = ((u128::from(u64::MAX) * 8).div_ceil(1000)) as u64;
        assert_eq!(max, expected);
    }

    #[test]
    fn prepare_snapshot_rows_sorts_before_truncating_to_max_rows() {
        let total = MAX_SNAPSHOT_ROWS + 9;
        let rows: Vec<SnapshotRow> = (0..total)
            .rev()
            .map(|index| row(&format!("c{index:05}"), 1_000, 0))
            .collect();
        let prepared = prepare_snapshot_rows(rows);
        assert_eq!(prepared.len(), MAX_SNAPSHOT_ROWS);
        let expected_ids: Vec<String> = {
            let mut ids: Vec<String> = (0..total).map(|index| format!("c{index:05}")).collect();
            ids.sort_unstable();
            ids.truncate(MAX_SNAPSHOT_ROWS);
            ids
        };
        assert_eq!(
            prepared
                .iter()
                .map(|row| row.circuit_id.as_str())
                .collect::<Vec<_>>(),
            expected_ids.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(prepared[0].circuit_id, "c00000");
        assert_eq!(
            prepared[MAX_SNAPSHOT_ROWS - 1].circuit_id,
            format!("c{:05}", MAX_SNAPSHOT_ROWS - 1)
        );
    }

    #[test]
    fn local_sampling_requires_a_fresh_non_stale_snapshot_and_recent_rows() {
        let now = Instant::now();
        let mut snapshot = BridgeStatsSnapshot {
            received_at: Some(now),
            ..BridgeStatsSnapshot::default()
        };
        snapshot.by_circuit_id.insert(
            "c1".to_string(),
            live_row(DownUpOrder::new(125, 0)),
        );
        snapshot
            .by_circuit_id
            .insert("c2".to_string(), live_row(DownUpOrder::new(0, 0)));
        let rows = local_active_rows(&snapshot, now);
        assert_eq!(rows, vec![row("c1", 1, 0)]);

        // Stale snapshot flag rejects everything.
        let mut stale = snapshot.clone();
        stale.stale = true;
        assert!(local_active_rows(&stale, now).is_empty());

        // received_at None rejects everything.
        let mut missing_received = snapshot.clone();
        missing_received.received_at = None;
        assert!(local_active_rows(&missing_received, now).is_empty());

        // received_at age <= 3s is fresh, just over is rejected.
        assert_eq!(
            local_active_rows(&snapshot, now + LOCAL_SAMPLE_MAX_AGE),
            vec![row("c1", 1, 0)]
        );
        assert!(
            local_active_rows(&snapshot, now + LOCAL_SAMPLE_MAX_AGE + Duration::from_nanos(1))
                .is_empty()
        );

        // Row last_seen_nanos <= 3_000_000_000 is fresh, just over is rejected.
        let mut boundary = BridgeStatsSnapshot {
            received_at: Some(now),
            ..BridgeStatsSnapshot::default()
        };
        let mut fresh_row = live_row(DownUpOrder::new(1_000, 2_000));
        fresh_row.last_seen_nanos = ROW_LAST_SEEN_MAX_NANOS;
        boundary.by_circuit_id.insert("c1".to_string(), fresh_row);
        assert_eq!(local_active_rows(&boundary, now), vec![row("c1", 8, 16)]);
        if let Some(stale_row) = boundary.by_circuit_id.get_mut("c1") {
            stale_row.last_seen_nanos = ROW_LAST_SEEN_MAX_NANOS + 1;
        }
        assert!(local_active_rows(&boundary, now).is_empty());
    }

    #[test]
    fn local_sampling_uses_enqueued_bytes_not_shaped_bytes() {
        let now = Instant::now();
        let mut snapshot = BridgeStatsSnapshot {
            received_at: Some(now),
            ..BridgeStatsSnapshot::default()
        };
        // Enqueued positive, shaped zero: active from enqueued bytes.
        let mut enqueued_only = live_row(DownUpOrder::new(10_000, 0));
        enqueued_only.shaped_bytes_per_second = DownUpOrder::new(0, 0);
        snapshot
            .by_circuit_id
            .insert("enqueued".to_string(), enqueued_only);
        // Enqueued zero, shaped positive: NOT active.
        let mut shaped_only = live_row(DownUpOrder::new(0, 0));
        shaped_only.shaped_bytes_per_second = DownUpOrder::new(10_000, 10_000);
        snapshot
            .by_circuit_id
            .insert("shaped".to_string(), shaped_only);
        snapshot
            .by_circuit_id
            .insert("never-seen".to_string(), {
                let mut row = live_row(DownUpOrder::new(10_000, 0));
                row.last_seen_nanos = u64::MAX;
                row
            });
        assert_eq!(
            local_active_rows(&snapshot, now),
            vec![row("enqueued", 80, 0)]
        );
    }

    #[test]
    fn receiver_reports_sole_peer_and_empty_heartbeat() {
        let activity = PeerActivity::new();
        let now = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &snapshot(Vec::new()), now)
            .expect("empty heartbeat");
        assert_eq!(
            activity.active_peer_count("c1", Direction::Down, now),
            0,
            "an empty heartbeat activates nothing"
        );
        activity
            .apply_report(peer_a, 1, &report(2, 1, vec![row("c1", 5_000, 0)]), now)
            .expect("active report");
        assert_eq!(activity.active_peer_count("c1", Direction::Down, now), 1);
        assert_eq!(activity.active_peer_count("c1", Direction::Up, now), 0);
        assert_eq!(activity.active_peer_count("c2", Direction::Down, now), 0);
    }

    #[test]
    fn two_nodes_share_ten_thousand_kbps_at_five_thousand_each() {
        assert_eq!(capped_ceiling_kbps(10_000, 0), 10_000);
        assert_eq!(capped_ceiling_kbps(10_000, 1), 5_000);
        let world = world_with_leaves(vec![leaf(
            "c1",
            pair(5_000, 10_000),
            pair(5_000, 10_000),
        )]);
        let capped = apply_peer_caps(&world, |circuit_id, _| usize::from(circuit_id == "c1")).0;
        let capped = capped.as_ref();
        assert_eq!(
            leaf_pairs(capped, "c1"),
            (pair(5_000, 5_000), pair(5_000, 5_000)),
            "both directions cap to max(1, 10000 / 2)"
        );
    }

    #[test]
    fn three_nodes_divide_by_three_and_round_down() {
        assert_eq!(capped_ceiling_kbps(10_000, 2), 3_333);
        let world = world_with_leaves(vec![leaf(
            "c1",
            pair(2_000, 10_000),
            pair(2_000, 10_000),
        )]);
        let capped = apply_peer_caps(&world, |_, _| 2).0;
        assert_eq!(
            leaf_pairs(capped.as_ref(), "c1"),
            (pair(2_000, 3_333), pair(2_000, 3_333)),
            "commit below the cap is preserved; commit above it clamps to the new ceiling"
        );
        let world = world_with_leaves(vec![leaf(
            "c1",
            pair(9_000, 10_000),
            pair(9_000, 10_000),
        )]);
        let capped = apply_peer_caps(&world, |_, _| 2).0;
        assert_eq!(
            leaf_pairs(capped.as_ref(), "c1"),
            (pair(3_333, 3_333), pair(3_333, 3_333))
        );
    }

    #[test]
    fn asymmetric_directions_are_evaluated_independently() {
        let world = world_with_leaves(vec![leaf(
            "c1",
            pair(5_000, 10_000),
            pair(5_000, 10_000),
        )]);
        let capped = apply_peer_caps(&world, |circuit_id, direction| {
            usize::from(circuit_id == "c1" && direction == Direction::Down)
        })
        .0;
        assert_eq!(
            leaf_pairs(capped.as_ref(), "c1"),
            (pair(5_000, 5_000), pair(5_000, 10_000)),
            "only the direction with an active remote peer is capped"
        );
        assert!(matches!(
            apply_peer_caps(&world, |_, _| 0).0,
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn reservations_are_empty_when_no_peer_caps_a_leaf() {
        let world = world_with_leaves(vec![
            leaf("c1", pair(5_000, 10_000), pair(5_000, 10_000)),
            leaf("zero", pair(0, 0), pair(0, 0)),
        ]);
        let (capped, reservations) = apply_peer_caps(&world, |_, _| 0);
        assert!(matches!(capped, Cow::Borrowed(_)));
        assert_eq!(reservations, PeerReservations::default());
        assert_eq!(reservations.lookup("c1"), DownUpOrder::zeroed());
    }

    #[test]
    fn reservations_report_base_minus_capped_ceil_per_direction() {
        let world = world_with_leaves(vec![leaf(
            "c1",
            pair(4_000, 10_000),
            pair(2_000, 10_000),
        )]);
        let (_, one_peer) = apply_peer_caps(&world, |_, _| 1);
        assert_eq!(one_peer.lookup("c1"), DownUpOrder::new(5_000, 5_000));
        assert_eq!(one_peer.lookup("missing"), DownUpOrder::zeroed());

        let (_, two_peers) = apply_peer_caps(&world, |_, _| 2);
        assert_eq!(
            two_peers.lookup("c1"),
            DownUpOrder::new(10_000 - 3_333, 10_000 - 3_333),
            "base minus floor(base / (P + 1))"
        );
    }

    #[test]
    fn reservations_are_direction_independent() {
        let world = world_with_leaves(vec![leaf(
            "c1",
            pair(4_000, 10_000),
            pair(2_000, 10_000),
        )]);
        let (_, reservations) = apply_peer_caps(&world, |circuit_id, direction| {
            usize::from(circuit_id == "c1" && direction == Direction::Down)
        });
        assert_eq!(
            reservations.lookup("c1"),
            DownUpOrder::new(5_000, 0),
            "down-only peer activity reserves only the download ceiling"
        );
    }

    #[test]
    fn reservations_follow_rounding_floor_and_exemption_rules() {
        let world = world_with_leaves(vec![
            leaf("tiny", pair(1, 1), pair(0, 2)),
            leaf("zero", pair(0, 0), pair(0, 0)),
            leaf(
                "suspend",
                pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS),
                pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS),
            ),
            leaf("zero-ceil", pair(500, 0), pair(500, 0)),
        ]);
        let (_, reservations) = apply_peer_caps(&world, |_, _| 1);
        assert_eq!(
            reservations.lookup("tiny"),
            DownUpOrder::new(0, 1),
            "min-1 floor leaves R=1 unreduced and R=2 reserves 1"
        );
        assert_eq!(reservations.lookup("zero"), DownUpOrder::zeroed());
        assert_eq!(reservations.lookup("suspend"), DownUpOrder::zeroed());
        assert_eq!(reservations.lookup("zero-ceil"), DownUpOrder::zeroed());

        let rounding = world_with_leaves(vec![
            leaf("three", pair(0, 3), pair(0, 3)),
            leaf("one", pair(0, 1), pair(0, 1)),
        ]);
        let (_, rounded) = apply_peer_caps(&rounding, |_, _| 2);
        assert_eq!(
            rounded.lookup("three"),
            DownUpOrder::new(2, 2),
            "floor(3 / 3) = 1 leaves 2 reserved"
        );
        assert_eq!(
            rounded.lookup("one"),
            DownUpOrder::zeroed(),
            "min-1 floor keeps R=1 at 1"
        );
    }

    #[test]
    fn reservations_clear_when_peer_activity_is_restored_or_expired() {
        let world = world_with_leaves(vec![leaf(
            "c1",
            pair(5_000, 10_000),
            pair(5_000, 10_000),
        )]);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &snapshot(vec![row("c1", 10_000, 10_000)]), t0)
            .expect("active report");
        let (_, reserved) = apply_peer_caps(&world, |circuit_id, direction| {
            activity.active_peer_count(circuit_id, direction, t0)
        });
        assert_eq!(reserved.lookup("c1"), DownUpOrder::new(5_000, 5_000));

        let expired = t0 + ACTIVITY_HOLD;
        let (capped, restored) =
            apply_peer_caps(&world, |circuit_id, direction| {
                activity.active_peer_count(circuit_id, direction, expired)
            });
        assert!(matches!(capped, Cow::Borrowed(_)));
        assert_eq!(restored, PeerReservations::default());
    }

    #[test]
    fn rounding_and_minimum_floor_never_increase_or_zero_a_rate() {
        assert_eq!(capped_ceiling_kbps(2, 1), 1);
        assert_eq!(capped_ceiling_kbps(3, 2), 1);
        assert_eq!(capped_ceiling_kbps(1, 5), 1);
        assert_eq!(capped_ceiling_kbps(0, 5), 0);
        assert_eq!(capped_ceiling_kbps(1, 0), 1);

        let world = world_with_leaves(vec![leaf(
            "tiny",
            pair(1, 1),
            pair(500, 2),
        )]);
        let capped = apply_peer_caps(&world, |_, _| 1).0;
        let (download, upload) = leaf_pairs(capped.as_ref(), "tiny");
        assert_eq!(download, pair(1, 1), "R=1 stays 1 (min floor, no increase)");
        assert_eq!(upload, pair(1, 1), "commit clamps to the capped ceiling; R=2 -> 1");
        assert!(
            matches!(
                apply_peer_caps(&world_with_leaves(vec![leaf("zero", pair(0, 0), pair(0, 0))]), |_, _| 1).0,
                Cow::Borrowed(_)
            ),
            "a suspended 0/0-only world is untouched"
        );
        let open_world = world_with_leaves(vec![leaf("open", pair(0, 5_000), pair(0, 5_000))]);
        let uncapped_commit = apply_peer_caps(&open_world, |_, _| 1).0;
        assert_eq!(
            leaf_pairs(uncapped_commit.as_ref(), "open"),
            (pair(0, 2_500), pair(0, 2_500)),
            "zero commit stays zero while the ceiling caps"
        );
    }

    #[test]
    fn operator_lower_commit_is_preserved_when_ceiling_caps() {
        let world = world_with_leaves(vec![leaf(
            "c1",
            pair(500, 10_000),
            pair(300, 10_000),
        )]);
        let capped = apply_peer_caps(&world, |_, _| 1).0;
        assert_eq!(
            leaf_pairs(capped.as_ref(), "c1"),
            (pair(500, 5_000), pair(300, 5_000))
        );
    }

    #[test]
    fn suspended_zero_and_exact_suspend_pairs_are_exempt() {
        let world = world_with_leaves(vec![
            leaf("zero", pair(0, 0), pair(0, 0)),
            leaf(
                "suspend",
                pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS),
                pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS),
            ),
            leaf("c1", pair(5_000, 10_000), pair(5_000, 10_000)),
        ]);
        let capped = apply_peer_caps(&world, |_, _| 1).0;
        assert_eq!(leaf_pairs(capped.as_ref(), "zero"), (pair(0, 0), pair(0, 0)));
        assert_eq!(
            leaf_pairs(capped.as_ref(), "suspend"),
            (
                pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS),
                pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS)
            )
        );
        assert_eq!(
            leaf_pairs(capped.as_ref(), "c1"),
            (pair(5_000, 5_000), pair(5_000, 5_000))
        );
    }

    #[test]
    fn cap_overlay_preserves_every_other_field() {
        let mut world = world_with_leaves(vec![leaf(
            "c1",
            pair(5_000, 10_000),
            pair(5_000, 10_000),
        )]);
        world.mapping_ops = vec![lqos_dataplane_types::DataplaneMappingOp::Clear];
        let capped = apply_peer_caps(&world, |_, _| 1).0;
        let Cow::Owned(capped) = capped else {
            panic!("expected a changed world");
        };
        assert_eq!(capped.generation, world.generation);
        assert_eq!(capped.inner_ops, world.inner_ops);
        assert_eq!(capped.mapping_ops, world.mapping_ops);
        assert_eq!(capped.schema_version, world.schema_version);
        assert_eq!(capped.circuit_capacity, world.circuit_capacity);
        assert_eq!(capped.blocked_prefixes, world.blocked_prefixes);
        match (&world.leaf_ops[0], &capped.leaf_ops[0]) {
            (
                DataplaneLeafOp::Upsert {
                    circuit_id: left_id,
                    parent_node_id: left_parent,
                    aqm: left_aqm,
                    admin_up: left_admin,
                    ..
                },
                DataplaneLeafOp::Upsert {
                    circuit_id: right_id,
                    parent_node_id: right_parent,
                    aqm: right_aqm,
                    admin_up: right_admin,
                    ..
                },
            ) => {
                assert_eq!(left_id, right_id);
                assert_eq!(left_parent, right_parent);
                assert_eq!(left_aqm, right_aqm);
                assert_eq!(left_admin, right_admin);
            }
            _ => panic!("leaf shape changed"),
        }
    }

    #[test]
    fn activity_is_held_for_three_seconds_and_peer_state_expires_at_four() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &snapshot(vec![row("c1", 1_000, 0)]), t0)
            .expect("first report");
        let just_before_hold = t0 + ACTIVITY_HOLD - Duration::from_nanos(1);
        assert_eq!(activity.active_peer_count("c1", Direction::Down, just_before_hold), 1);
        assert_eq!(activity.active_peer_count("c1", Direction::Down, t0 + ACTIVITY_HOLD), 0);
        assert!(!activity.maintain(t0 + ACTIVITY_HOLD - Duration::from_nanos(1)));
        assert!(activity.maintain(t0 + ACTIVITY_HOLD));
        assert_eq!(activity.tracked_peer_count(), 1, "peer heartbeat state survives hold expiry");

        // Empty heartbeat at t0+2s keeps the peer snapshot alive past t0+4s.
        let t2 = t0 + Duration::from_secs(2);
        activity
            .apply_report(peer_a, 1, &report(2, 1, Vec::new()), t2)
            .expect("heartbeat");
        let just_before_expiry = t2 + PEER_SNAPSHOT_EXPIRY - Duration::from_nanos(1);
        assert!(!activity.maintain(just_before_expiry));
        assert_eq!(activity.tracked_peer_count(), 1);
        assert!(activity.maintain(t2 + PEER_SNAPSHOT_EXPIRY));
        assert_eq!(activity.tracked_peer_count(), 0, "peer snapshot expires at 4s");
    }

    #[test]
    fn join_and_leave_adjust_active_peer_counts() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        let peer_b = peer("192.0.2.2");
        activity
            .apply_report(peer_a, 1, &snapshot(vec![row("c1", 1_000, 0)]), t0)
            .expect("peer a joins");
        let count_one = activity.active_peer_count("c1", Direction::Down, t0);
        assert_eq!(count_one, 1);
        assert_eq!(capped_ceiling_kbps(10_000, count_one), 5_000);

        activity
            .apply_report(peer_b, 2, &snapshot(vec![row("c1", 2_000, 0)]), t0)
            .expect("peer b joins");
        let count_two = activity.active_peer_count("c1", Direction::Down, t0);
        assert_eq!(count_two, 2);
        assert_eq!(capped_ceiling_kbps(10_000, count_two), 3_333);

        // Peer A leaves: its last positive is held for 3s, then drops out.
        let t_left = t0 + Duration::from_secs(1);
        activity
            .apply_report(peer_a, 1, &report(2, 1, Vec::new()), t_left)
            .expect("peer a heartbeat");
        activity
            .apply_report(peer_b, 2, &report(2, 1, vec![row("c1", 2_000, 0)]), t_left)
            .expect("peer b stays active");
        assert_eq!(activity.active_peer_count("c1", Direction::Down, t_left), 2);
        let after_a_hold = t0 + ACTIVITY_HOLD;
        assert_eq!(activity.active_peer_count("c1", Direction::Down, after_a_hold), 1);
        assert_eq!(capped_ceiling_kbps(10_000, 1), 5_000);

        // Peer B expires entirely 4s after its last report at t_left.
        let after_b_expiry = t_left + PEER_SNAPSHOT_EXPIRY;
        assert_eq!(activity.active_peer_count("c1", Direction::Down, after_b_expiry), 0);
        assert_eq!(capped_ceiling_kbps(10_000, 0), 10_000);
    }

    #[test]
    fn reconnects_require_a_higher_sequence_for_the_same_boot() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(10, 7, vec![row("c1", 1_000, 0)]), t0)
            .expect("session 1 report");
        let revision = activity.revision();
        assert_eq!(
            activity.apply_report(peer_a, 2, &report(9, 7, vec![row("c-low", 1_000, 0)]), t0),
            Err(ReceiveRejection::ReplayedSequence),
            "a same-boot reconnect must advance the sequence"
        );
        assert_eq!(
            activity.apply_report(peer_a, 2, &report(10, 7, vec![row("c-eq", 1_000, 0)]), t0),
            Err(ReceiveRejection::ReplayedSequence),
            "an equal sequence is rejected across reconnects"
        );
        assert_eq!(activity.revision(), revision, "rejections must not bump revision");
        assert_eq!(activity.active_peer_count("c-low", Direction::Down, t0), 0);
        assert_eq!(activity.active_peer_count("c-eq", Direction::Down, t0), 0);
        activity
            .apply_report(peer_a, 2, &report(11, 7, vec![row("c-higher", 1_000, 0)]), t0)
            .expect("higher seq reconnect");
        assert_eq!(activity.active_peer_count("c-higher", Direction::Down, t0), 1);
        assert_eq!(
            activity.apply_report(peer_a, 1, &report(99, 7, vec![row("c-stale", 1_000, 0)]), t0),
            Err(ReceiveRejection::StaleSession),
            "an older connection cannot replace newer state"
        );
        assert_eq!(activity.active_peer_count("c-stale", Direction::Down, t0), 0);
        assert_eq!(
            activity.apply_report(peer_a, 2, &report(11, 7, vec![row("c-same", 1_000, 0)]), t0),
            Err(ReceiveRejection::ReplayedSequence),
            "the current session still rejects duplicate sequences"
        );
        assert_eq!(activity.active_peer_count("c-same", Direction::Down, t0), 0);
    }

    #[test]
    fn restart_on_a_newer_session_with_a_new_boot_resets_the_sequence() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(100, 7, vec![row("c1", 1_000, 0)]), t0)
            .expect("session 1 report");
        activity
            .apply_report(peer_a, 2, &report(1, 8, vec![row("c2", 1_000, 0)]), t0)
            .expect("a different boot on a newer session may reset the sequence");
        assert_eq!(activity.active_peer_count("c2", Direction::Down, t0), 1);
        assert_eq!(
            activity.apply_report(peer_a, 2, &report(1, 8, vec![row("c-dup", 1_000, 0)]), t0),
            Err(ReceiveRejection::ReplayedSequence)
        );
        activity
            .apply_report(peer_a, 2, &report(2, 8, vec![row("c3", 1_000, 0)]), t0)
            .expect("forward progress after reset");
        assert_eq!(activity.active_peer_count("c3", Direction::Down, t0), 1);
        assert_eq!(
            activity.apply_report(peer_a, 1, &report(101, 7, vec![row("c-stale", 1_000, 0)]), t0),
            Err(ReceiveRejection::StaleSession)
        );
    }

    #[test]
    fn a_boot_change_inside_an_existing_session_is_rejected_without_mutation() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(1, 7, vec![row("c1", 1_000, 0)]), t0)
            .expect("session report");
        let revision = activity.revision();
        assert_eq!(
            activity.apply_report(peer_a, 1, &report(2, 8, vec![row("c-boot", 1_000, 0)]), t0),
            Err(ReceiveRejection::BootChangedWithinSession)
        );
        assert_eq!(activity.revision(), revision, "rejection must not bump revision");
        assert_eq!(activity.active_peer_count("c-boot", Direction::Down, t0), 0);
        activity
            .apply_report(peer_a, 1, &report(2, 7, vec![row("c-next", 1_000, 0)]), t0)
            .expect("same boot continues");
        assert_eq!(activity.active_peer_count("c-next", Direction::Down, t0), 1);
    }

    #[test]
    fn peer_expiry_keeps_session_boot_and_sequence_high_water() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(100, 7, vec![row("c1", 1_000, 0)]), t0)
            .expect("session report");
        let expired = t0 + PEER_SNAPSHOT_EXPIRY;
        assert!(activity.maintain(expired));
        assert_eq!(activity.tracked_peer_count(), 0, "activity state expired");
        assert_eq!(
            activity.apply_report(peer_a, 2, &report(99, 7, vec![row("c-low", 1_000, 0)]), expired),
            Err(ReceiveRejection::ReplayedSequence),
            "the same-boot high-water survives activity expiry"
        );
        assert_eq!(
            activity.apply_report(peer_a, 2, &report(100, 7, vec![row("c-eq", 1_000, 0)]), expired),
            Err(ReceiveRejection::ReplayedSequence)
        );
        assert_eq!(activity.active_peer_count("c-low", Direction::Down, expired), 0);
        activity
            .apply_report(peer_a, 2, &report(101, 7, vec![row("c-higher", 1_000, 0)]), expired)
            .expect("higher same-boot sequence accepted after expiry");
        assert_eq!(activity.active_peer_count("c-higher", Direction::Down, expired), 1);
        activity
            .apply_report(peer_a, 3, &report(1, 8, vec![row("c-restart", 1_000, 0)]), expired)
            .expect("new boot on a newer session resets");
        assert_eq!(activity.active_peer_count("c-restart", Direction::Down, expired), 1);
    }

    #[test]
    fn peer_session_table_saturates_without_mutating_existing_peers() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let first = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0001u32));
        for index in 0..MAX_TRACKED_PEERS {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0001u32 + index as u32));
            activity
                .apply_report(ip, 1, &report(1, 1, vec![row("c-fleet", 1_000, 0)]), t0)
                .expect("peer slot available");
        }
        assert_eq!(
            activity.active_peer_count("c-fleet", Direction::Down, t0),
            MAX_TRACKED_PEERS
        );
        let intruder = IpAddr::V4(std::net::Ipv4Addr::from(0x0b00_0001u32));
        let revision = activity.revision();
        assert_eq!(
            activity.apply_report(
                intruder,
                1,
                &report(1, 2, vec![row("c-intruder", 1_000, 0)]),
                t0
            ),
            Err(ReceiveRejection::PeerLimitReached)
        );
        assert_eq!(activity.revision(), revision, "rejection must not bump revision");
        assert_eq!(activity.active_peer_count("c-intruder", Direction::Down, t0), 0);
        assert_eq!(
            activity.active_peer_count("c-fleet", Direction::Down, t0),
            MAX_TRACKED_PEERS
        );
        activity
            .apply_report(first, 1, &report(2, 1, vec![row("c-next", 1_000, 0)]), t0)
            .expect("existing peer still advances");
        assert_eq!(activity.active_peer_count("c-next", Direction::Down, t0), 1);
    }

    #[test]
    fn malformed_rows_and_unknown_circuits_are_ignored() {
        let activity = PeerActivity::new();
        let now = Instant::now();
        let peer_a = peer("192.0.2.1");
        let mut report = snapshot(vec![
            row("", 1_000, 1_000),
            row(&"x".repeat(300), 1_000, 1_000),
            row("unknown-circuit", 1_000, 0),
            row("zero-values", 0, 0),
        ]);
        report.seq = 1;
        activity
            .apply_report(peer_a, 1, &report, now)
            .expect("report accepted");
        assert_eq!(activity.active_peer_count("", Direction::Down, now), 0);
        assert_eq!(
            activity.active_peer_count("unknown-circuit", Direction::Down, now),
            1
        );
        assert_eq!(
            activity.active_peer_count("zero-values", Direction::Down, now),
            0
        );

        let world = world_with_leaves(vec![leaf("c1", pair(5_000, 10_000), pair(5_000, 10_000))]);
        let capped = apply_peer_caps(&world, |circuit_id, direction| {
            activity.active_peer_count(circuit_id, direction, now)
        })
        .0;
        assert!(
            matches!(capped, Cow::Borrowed(_)),
            "unknown remote circuits do not match any local leaf"
        );

        report.version = PROTOCOL_VERSION + 1;
        assert_eq!(
            activity.apply_report(peer_a, 1, &report, now),
            Err(ReceiveRejection::UnsupportedVersion)
        );
    }

    #[test]
    fn new_report_atomically_replaces_peer_snapshot_while_holding_recent_positives() {
        let activity = PeerActivity::new();
        let now = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &snapshot(vec![row("c1", 1_000, 0)]), now)
            .expect("first report");
        activity
            .apply_report(
                peer_a,
                1,
                &report(2, 1, vec![row("c2", 0, 1_000)]),
                now + Duration::from_millis(100),
            )
            .expect("replacement report");
        let t1 = now + Duration::from_millis(100);
        assert_eq!(activity.active_peer_count("c1", Direction::Down, t1), 1);
        assert_eq!(activity.active_peer_count("c2", Direction::Up, t1), 1);
        assert_eq!(activity.active_peer_count("c1", Direction::Up, t1), 0);
    }

    #[test]
    fn per_peer_entry_cap_evicts_the_oldest_observations() {
        let t0 = Instant::now();
        let mut state = PeerReportState {
            last_report_at: t0,
            down: HashMap::new(),
            up: HashMap::new(),
        };
        for (index, circuit_id) in ["oldest", "older", "middle", "newest"].into_iter().enumerate() {
            state
                .down
                .insert(circuit_id.to_string(), t0 + Duration::from_millis(index as u64));
        }
        state.up.insert("up-new".to_string(), t0 + Duration::from_millis(10));
        assert!(state.enforce_entry_cap(3), "eviction removes entries");
        assert!(!state.enforce_entry_cap(3), "no eviction below the cap");
        assert_eq!(state.down.len() + state.up.len(), 3);
        assert!(!state.down.contains_key("oldest"));
        assert!(!state.down.contains_key("older"));
        assert!(state.down.contains_key("middle"));
        assert!(state.down.contains_key("newest"));
        assert!(state.up.contains_key("up-new"));
    }

    #[test]
    fn maintain_prunes_expired_state_and_revision_tracks_changes() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        let start_revision = activity.revision();
        activity
            .apply_report(peer_a, 1, &snapshot(vec![row("c1", 1_000, 0)]), t0)
            .expect("report");
        assert!(activity.revision() > start_revision);
        let after_report = activity.revision();
        assert!(!activity.maintain(t0 + Duration::from_millis(10)));
        assert_eq!(activity.revision(), after_report);
        assert!(activity.maintain(t0 + ACTIVITY_HOLD));
        assert!(activity.revision() > after_report);
        assert!(activity.maintain(t0 + PEER_SNAPSHOT_EXPIRY));
        assert_eq!(activity.tracked_peer_count(), 0);
    }

    #[test]
    fn empty_and_identical_heartbeats_do_not_bump_revision() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(1, 1, vec![row("c1", 1_000, 0)]), t0)
            .expect("first report");
        let after_add = activity.revision();
        activity
            .apply_report(peer_a, 1, &report(2, 1, Vec::new()), t0)
            .expect("empty heartbeat");
        assert_eq!(
            activity.revision(),
            after_add,
            "an empty heartbeat has the same directional membership"
        );
        activity
            .apply_report(peer_a, 1, &report(3, 1, vec![row("c1", 1_000, 0)]), t0)
            .expect("identical report");
        assert_eq!(
            activity.revision(),
            after_add,
            "an identical report refreshes timestamps without changing membership"
        );
        assert_eq!(
            activity.apply_report(peer_a, 1, &report(2, 1, Vec::new()), t0),
            Err(ReceiveRejection::ReplayedSequence),
            "the accepted heartbeat still advanced the session high-water mark"
        );
        assert_eq!(activity.revision(), after_add);
    }

    #[test]
    fn positive_rate_refresh_does_not_bump_revision_when_membership_is_unchanged() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(1, 1, vec![row("c1", 1_000, 0)]), t0)
            .expect("first report");
        let after_add = activity.revision();
        activity
            .apply_report(peer_a, 1, &report(2, 1, vec![row("c1", 9_000, 0)]), t0)
            .expect("rate refresh");
        assert_eq!(
            activity.revision(),
            after_add,
            "a rate-only refresh of the same active direction is not a membership change"
        );
        assert_eq!(activity.active_peer_count("c1", Direction::Down, t0), 1);
    }

    #[test]
    fn directional_membership_additions_bump_revision() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        let peer_b = peer("192.0.2.2");
        let start = activity.revision();
        activity
            .apply_report(peer_a, 1, &report(1, 1, vec![row("c1", 1_000, 0)]), t0)
            .expect("downward addition");
        let after_down = activity.revision();
        assert!(after_down > start);
        activity
            .apply_report(peer_a, 1, &report(2, 1, vec![row("c1", 1_000, 1_000)]), t0)
            .expect("upward addition");
        let after_up = activity.revision();
        assert!(after_up > after_down, "adding the upload entry bumps revision");
        activity
            .apply_report(
                peer_a,
                1,
                &report(3, 1, vec![row("c1", 1_000, 1_000), row("c2", 1_000, 0)]),
                t0,
            )
            .expect("new circuit addition");
        let after_new_circuit = activity.revision();
        assert!(
            after_new_circuit > after_up,
            "adding a new directional circuit entry bumps revision"
        );
        activity
            .apply_report(peer_b, 1, &report(1, 1, vec![row("c1", 1_000, 0)]), t0)
            .expect("second peer addition");
        assert!(
            activity.revision() > after_new_circuit,
            "another peer joining the same circuit direction bumps revision"
        );
    }

    #[test]
    fn empty_peer_expiry_reports_removal_without_revision_bump() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(1, 1, Vec::new()), t0)
            .expect("empty heartbeat");
        assert_eq!(
            activity.revision(),
            0,
            "a heartbeat with no rows does not change directional membership"
        );
        assert!(activity.maintain(t0 + PEER_SNAPSHOT_EXPIRY));
        assert_eq!(activity.tracked_peer_count(), 0);
        assert_eq!(
            activity.revision(),
            0,
            "removing an empty peer does not change caps or bump revision"
        );
    }

    #[test]
    fn hold_and_peer_expiry_bump_revision_only_for_membership_changes() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(1, 1, vec![row("c1", 1_000, 0)]), t0)
            .expect("report");
        let after_add = activity.revision();
        assert!(!activity.maintain(t0 + ACTIVITY_HOLD - Duration::from_nanos(1)));
        assert_eq!(activity.revision(), after_add);
        assert!(activity.maintain(t0 + ACTIVITY_HOLD));
        let after_hold = activity.revision();
        assert!(
            after_hold > after_add,
            "hold expiry removes directional membership"
        );
        assert!(activity.maintain(t0 + PEER_SNAPSHOT_EXPIRY));
        assert_eq!(activity.tracked_peer_count(), 0);
        assert_eq!(
            activity.revision(),
            after_hold,
            "removing the now-empty peer changes removal state but not membership"
        );

        let activity = PeerActivity::new();
        activity
            .apply_report(peer_a, 1, &report(1, 1, vec![row("c1", 1_000, 0)]), t0)
            .expect("report");
        let before_peer_expiry = activity.revision();
        assert!(activity.maintain(t0 + PEER_SNAPSHOT_EXPIRY));
        assert_eq!(activity.tracked_peer_count(), 0);
        assert!(
            activity.revision() > before_peer_expiry,
            "peer expiry removing retained directional entries bumps revision"
        );
    }

    #[test]
    fn entry_cap_eviction_bumps_revision() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report_with_cap(
                peer_a,
                1,
                &report(1, 1, vec![row("c1", 1_000, 0), row("c2", 0, 1_000)]),
                t0,
                2,
            )
            .expect("first report fills the cap");
        let after_fill = activity.revision();
        assert_eq!(activity.active_peer_count("c1", Direction::Down, t0), 1);
        activity
            .apply_report_with_cap(
                peer_a,
                1,
                &report(2, 1, vec![row("c3", 1_000, 0)]),
                t0,
                2,
            )
            .expect("third directional entry evicts the oldest");
        assert!(
            activity.revision() > after_fill,
            "entry-cap eviction changes directional membership"
        );
        assert_eq!(
            activity.active_peer_count("c1", Direction::Down, t0),
            0,
            "the oldest entry was evicted"
        );
        assert_eq!(activity.active_peer_count("c3", Direction::Down, t0), 1);
    }

    #[test]
    fn rejected_reports_do_not_bump_revision() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        activity
            .apply_report(peer_a, 1, &report(1, 1, vec![row("c1", 1_000, 0)]), t0)
            .expect("initial report");
        let revision = activity.revision();
        let mut bad_version = report(2, 1, vec![row("c2", 1_000, 0)]);
        bad_version.version = PROTOCOL_VERSION + 1;
        assert_eq!(
            activity.apply_report(peer_a, 1, &bad_version, t0),
            Err(ReceiveRejection::UnsupportedVersion)
        );
        assert_eq!(
            activity.apply_report(peer_a, 1, &report(1, 1, vec![row("c2", 1_000, 0)]), t0),
            Err(ReceiveRejection::ReplayedSequence)
        );
        assert_eq!(
            activity.apply_report(peer_a, 2, &report(1, 1, Vec::new()), t0),
            Err(ReceiveRejection::ReplayedSequence),
            "a same-boot reconnect cannot replay an old sequence"
        );
        assert_eq!(
            activity.apply_report(peer_a, 1, &report(3, 2, Vec::new()), t0),
            Err(ReceiveRejection::BootChangedWithinSession)
        );
        assert_eq!(
            activity.apply_report(peer_a, 0, &report(1, 1, Vec::new()), t0),
            Err(ReceiveRejection::StaleSession)
        );
        assert_eq!(activity.revision(), revision);
        assert_eq!(activity.active_peer_count("c2", Direction::Down, t0), 0);
    }

    #[test]
    fn materialized_counts_match_the_scan_helper() {
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        let peer_a = peer("192.0.2.1");
        let peer_b = peer("192.0.2.2");
        let peer_c = peer("192.0.2.3");
        activity
            .apply_report(
                peer_a,
                1,
                &report(
                    1,
                    1,
                    vec![row("c1", 1_000, 1_000), row("c2", 1_000, 0)],
                ),
                t0,
            )
            .expect("peer a report");
        activity
            .apply_report(
                peer_b,
                1,
                &report(
                    1,
                    1,
                    vec![row("c1", 0, 1_000), row("c2", 1_000, 1_000)],
                ),
                t0 + Duration::from_secs(1),
            )
            .expect("peer b report");
        activity
            .apply_report(
                peer_c,
                1,
                &report(1, 1, vec![row("c1", 1_000, 0)]),
                t0 + Duration::from_secs(2),
            )
            .expect("peer c report");
        let now = t0 + Duration::from_secs(3);
        let (revision, counts) = activity.pruned_revision_and_counts(now, None);
        let counts = counts.expect("a cache miss materializes directional counts");
        assert_eq!(activity.revision(), revision);
        for circuit in ["c1", "c2", "missing"] {
            for direction in [Direction::Down, Direction::Up] {
                assert_eq!(
                    counts.count(circuit, direction),
                    activity.active_peer_count(circuit, direction, now),
                    "materialized count differs for {circuit} {direction:?}"
                );
            }
        }
        let (hit_revision, hit_counts) = activity.pruned_revision_and_counts(now, Some(revision));
        assert_eq!(hit_revision, revision);
        assert!(
            hit_counts.is_none(),
            "a matching revision skips count materialization"
        );
    }
}
