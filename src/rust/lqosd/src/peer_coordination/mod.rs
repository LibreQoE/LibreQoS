//! Peer coordination runtime and broker rate overlay.
//!
//! Enabled clusters exchange authenticated active-circuit snapshots over a
//! full mesh of one-way TCP streams, and the bridge broker caps a circuit's
//! directional ceiling by the number of fresh active remote peers for that
//! `(circuit_id, direction)` pair. A disabled configuration allocates no
//! runtime state, binds no socket, starts no task, and samples no analytics.

pub(crate) mod actor;
pub(crate) mod allocation;
pub(crate) mod protocol;

use arc_swap::ArcSwap;
use lqos_utils::units::DownUpOrder;
use once_cell::sync::Lazy;
#[cfg(test)]
use std::sync::MutexGuard;
use std::sync::Arc;

pub(crate) use actor::{
    PeerCoordinationError, PeerCoordinationRuntime, spawn_tasks,
};
pub(crate) use allocation::{PeerActivity, PeerReservations};

/// Process-global snapshot of per-circuit directional bandwidth reserved by
/// active remote peer caps, published from the broker's authoritative
/// effective desired world. `None` means no peer-active effective world has
/// been published (peer coordination disabled, or no desired world available).
static PEER_RESERVED_KBPS: Lazy<ArcSwap<Option<Arc<PeerReservations>>>> =
    Lazy::new(|| ArcSwap::new(Arc::new(None)));

/// Returns the bandwidth reserved by active remote peer caps for `circuit_id`
/// in `(down, up)` kbps, or zeros when the snapshot is unset or the circuit has
/// no reservation. Lock-free snapshot load; no activity lock or scan.
pub(crate) fn peer_reserved_kbps(circuit_id: &str) -> DownUpOrder<u32> {
    let snapshot = PEER_RESERVED_KBPS.load();
    let Some(reservations) = &**snapshot else {
        return DownUpOrder::zeroed();
    };
    reservations.lookup(circuit_id)
}

/// Publishes the effective reservation snapshot for `reservations`, or clears
/// it on `None`.
///
/// Side effect: stores into the process-global lock-free snapshot. A store is
/// skipped when the requested state already matches (including the same
/// `PeerReservations` allocation on effective-cache hits).
pub(crate) fn publish_peer_reserved_kbps(reservations: Option<&Arc<PeerReservations>>) {
    let unchanged = {
        let current = PEER_RESERVED_KBPS.load();
        match (&**current, reservations) {
            (None, None) => true,
            (Some(current), Some(next)) => Arc::ptr_eq(current, next),
            _ => false,
        }
    };
    if unchanged {
        return;
    }
    let next = reservations.map(Arc::clone);
    PEER_RESERVED_KBPS.store(Arc::new(next));
}

/// Returns the current published snapshot handle for pointer-identity checks
/// in tests.
#[cfg(test)]
pub(crate) fn peer_reservations_snapshot_for_test() -> Arc<Option<Arc<PeerReservations>>> {
    PEER_RESERVED_KBPS.load_full()
}

/// Serializes tests that mutate or assert the process-global reservation
/// snapshot, across modules. Test-only; in production the broker is the one
/// writer.
#[cfg(test)]
static PEER_RESERVATIONS_TEST_LOCK: Lazy<std::sync::Mutex<()>> =
    Lazy::new(|| std::sync::Mutex::new(()));

/// Test guard that serializes access to the process-global reservation
/// snapshot, resets it to unset for the test, and restores the previous
/// snapshot on drop.
#[cfg(test)]
pub(crate) struct PeerReservationsTestGuard {
    _lock: MutexGuard<'static, ()>,
    previous: Option<Arc<PeerReservations>>,
}

#[cfg(test)]
impl PeerReservationsTestGuard {
    /// Acquires the cross-module test lock and clears the published snapshot.
    pub(crate) fn new() -> Self {
        let lock = PEER_RESERVATIONS_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = (*PEER_RESERVED_KBPS.load_full()).clone();
        PEER_RESERVED_KBPS.store(Arc::new(None));
        Self {
            _lock: lock,
            previous,
        }
    }
}

#[cfg(test)]
impl Drop for PeerReservationsTestGuard {
    fn drop(&mut self) {
        PEER_RESERVED_KBPS.store(Arc::new(self.previous.take()));
    }
}

/// Builds the optional runtime only when `config.enabled` is true and the
/// product is not in `queue_mode=observe`.
///
/// A disabled configuration or the observe posture allocates no runtime state,
/// peer map, or activity view before validation/construction; callers must
/// also skip spawning any tasks for `None`. The observe check matches the
/// bridge broker's inert predicate.
pub(crate) fn runtime_from_optional_config(
    config: &lqos_config::PeerCoordinationConfig,
    queue_mode_observe: bool,
) -> Result<Option<PeerCoordinationRuntime>, PeerCoordinationError> {
    if !config.enabled || queue_mode_observe {
        return Ok(None);
    }
    PeerCoordinationRuntime::from_config(config).map(Some)
}
