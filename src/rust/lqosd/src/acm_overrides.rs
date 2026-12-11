//! Per-circuit ACM v2 enablement overrides (`lqos_overrides.json`), mirrored
//! lock-free in memory and pushed live to `bridge_rs` over `analytics_ipc`.
//!
//! Safety posture (fail-closed): if `lqos_overrides.json` exists on startup but
//! is unreadable or corrupted, we NEVER silently drop `Some(false)` operator
//! exclusions. Instead we log an unmistakable error and enter fail-closed mode
//! (`is_load_failed() == true`), treating all circuits as excluded (`Some(false)`)
//! until the file is repaired or a valid override write succeeds.

use arc_swap::ArcSwap;
use lqos_overrides::OverrideFile;
use once_cell::sync::Lazy;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tracing::error;

static ACM_OVERRIDES_LOAD_FAILED: AtomicBool = AtomicBool::new(false);

fn interpret_initial_load(result: anyhow::Result<OverrideFile>) -> (BTreeMap<String, bool>, bool) {
    match result {
        Ok(of) => (of.acm_circuit_overrides().clone(), false),
        Err(err) => {
            error!(
                "Failed to load per-circuit Virtual Lanes (ACM v2) overrides from lqos_overrides.json ({err:#}); failing closed (excluding circuits from Virtual Lanes) until lqos_overrides.json is repaired or a valid override is saved."
            );
            (BTreeMap::new(), true)
        }
    }
}

static ACM_OVERRIDES: Lazy<ArcSwap<BTreeMap<String, bool>>> = Lazy::new(|| {
    let (initial, failed) = interpret_initial_load(OverrideFile::load_read_only());
    ACM_OVERRIDES_LOAD_FAILED.store(failed, Ordering::Release);
    ArcSwap::from_pointee(initial)
});

static ACM_OVERRIDES_REV: AtomicU64 = AtomicU64::new(1);

fn store_from_override_file(of: &OverrideFile) {
    ACM_OVERRIDES.store(Arc::new(of.acm_circuit_overrides().clone()));
    ACM_OVERRIDES_LOAD_FAILED.store(false, Ordering::Release);
    ACM_OVERRIDES_REV.fetch_add(1, Ordering::AcqRel);
}

/// Returns `true` if `lqos_overrides.json` failed to load on startup and we are
/// operating fail-closed (excluding circuits rather than dropping persisted
/// `Some(false)` exclusions).
#[inline]
pub fn is_load_failed() -> bool {
    let _ = Lazy::force(&ACM_OVERRIDES);
    ACM_OVERRIDES_LOAD_FAILED.load(Ordering::Acquire)
}

/// Returns the per-circuit ACM v2 override (`Some(true)` = force on, `Some(false)` = exclude,
/// `None` = inherit global bridge default).
///
/// When startup load failed (`is_load_failed() == true`), returns `Some(false)`
/// fail-closed so no excluded circuit can silently fail open.
#[inline]
pub fn override_for_circuit(circuit_id: &str) -> Option<bool> {
    let map = ACM_OVERRIDES.load();
    if ACM_OVERRIDES_LOAD_FAILED.load(Ordering::Acquire) {
        return Some(false);
    }
    map.get(circuit_id.trim()).copied()
}

/// Snapshot of all per-circuit ACM overrides (`circuit_id -> enabled`).
pub fn all_overrides() -> Arc<BTreeMap<String, bool>> {
    ACM_OVERRIDES.load_full()
}

/// Sets or clears (`None`) a per-circuit ACM v2 override in `lqos_overrides.json`
/// and bumps the revision so `bridge_analytics` pushes the updated table live.
pub fn set_circuit_acm_override(circuit_id: &str, enabled: Option<bool>) -> anyhow::Result<bool> {
    let mut of = OverrideFile::load()?;
    let changed = of.set_circuit_acm_override_return_changed(circuit_id, enabled);
    if changed {
        of.save()?;
    }
    store_from_override_file(&of);
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_load_ok_preserves_overrides_and_clears_failed_flag() {
        let mut of = OverrideFile::default();
        of.set_circuit_acm_override_return_changed("c-on", Some(true));
        of.set_circuit_acm_override_return_changed("c-off", Some(false));
        let (map, failed) = interpret_initial_load(Ok(of));
        assert!(!failed);
        assert_eq!(map.get("c-on"), Some(&true));
        assert_eq!(map.get("c-off"), Some(&false));
    }

    #[test]
    fn initial_load_error_enters_fail_closed_mode() {
        let (map, failed) =
            interpret_initial_load(Err(anyhow::anyhow!("corrupted lqos_overrides.json")));
        assert!(failed, "unreadable override file must trigger fail-closed mode");
        assert!(map.is_empty(), "must not fabricate opt-in entries on load error");
    }
}
