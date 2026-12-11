//! Per-direction rate cap from a verified capacity grant (`v3` phase 1c).
//!
//! The bridge applies this to a circuit's committed/ceiling rates when it
//! compiles runtime state. The signed transaction is never rewritten: its rates
//! feed the rate-sensitive content key and the `.15.1` seam, so only the local
//! runtime view is capped.

/// One direction's commit/ceil pair after the licence cap, in kbps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CappedRate {
    /// Guaranteed minimum rate (HTB `rate`), kbps.
    pub commit_kbps: u64,
    /// Maximum rate including borrowing (HTB `ceil`), kbps.
    pub ceil_kbps: u64,
}

/// The wire's suspended-circuit trickle (`lqos_dataplane_types::SUSPEND_RATE_KBPS`),
/// restated locally so this crate stays dependency-free. `bridge_rs` pins the
/// equality from its side (`the_rate_cap_trickle_matches_the_wire_constant`), so
/// a wire-constant change cannot pass silently.
pub const SUSPEND_RATE_KBPS: u64 = 1_024;

/// Caps one direction's `commit_kbps`/`ceil_kbps` to `max_mbps`.
///
/// `None` is UNLIMITED and so is a decoded `0`: the issuer never mints `0`
/// (the wire uses NULL for uncapped), and a zero capacity has no representation
/// here — `ceil_kbps == 0` is the wire's "full line rate" sentinel. A `Some(0)`
/// is therefore a DEFENSIVE no-cap, and the verifier logs it once when a grant
/// carries it; it is never a zero-rate licence. `ceil_kbps == 0` is bounded to
/// the cap instead of being left at zero; the commit is then bounded by the
/// effective ceiling. A suspended circuit's 1 Mbps trickle is below any cap
/// above 1 Mbps, so `min` preserves it; a cap at or below 1 Mbps bounds it (the
/// cap wins — the suspended trickle is not exempt).
pub fn cap_rate_pair(commit_kbps: u64, ceil_kbps: u64, max_mbps: Option<u32>) -> CappedRate {
    let Some(max_mbps) = max_mbps.filter(|max_mbps| *max_mbps != 0) else {
        return CappedRate {
            commit_kbps,
            ceil_kbps,
        };
    };
    // A u32 Mbps value times 1000 always fits in u64.
    let cap_kbps = u64::from(max_mbps) * 1_000;
    let ceil_kbps = if ceil_kbps == 0 {
        cap_kbps
    } else {
        ceil_kbps.min(cap_kbps)
    };
    CappedRate {
        commit_kbps: commit_kbps.min(ceil_kbps),
        ceil_kbps,
    }
}

#[cfg(test)]
mod tests {
    use super::{CappedRate, SUSPEND_RATE_KBPS, cap_rate_pair};

    fn pair(commit_kbps: u64, ceil_kbps: u64) -> CappedRate {
        CappedRate {
            commit_kbps,
            ceil_kbps,
        }
    }

    #[test]
    fn an_absent_or_zero_capacity_is_uncapped() {
        assert_eq!(cap_rate_pair(10_000, 100_000, None), pair(10_000, 100_000));
        assert_eq!(
            cap_rate_pair(10_000, 100_000, Some(0)),
            pair(10_000, 100_000),
            "zero Mbps is the wire's unlimited, never a zero rate"
        );
    }

    #[test]
    fn a_capacity_below_the_ceiling_bounds_the_ceiling() {
        assert_eq!(
            cap_rate_pair(10_000, 100_000, Some(50)),
            pair(10_000, 50_000)
        );
    }

    #[test]
    fn a_capacity_at_or_above_the_ceiling_leaves_it() {
        assert_eq!(
            cap_rate_pair(10_000, 100_000, Some(100)),
            pair(10_000, 100_000),
            "equal"
        );
        assert_eq!(
            cap_rate_pair(10_000, 100_000, Some(200)),
            pair(10_000, 100_000),
            "above"
        );
    }

    #[test]
    fn a_commit_above_the_capped_ceiling_is_lowered_to_it() {
        assert_eq!(
            cap_rate_pair(80_000, 100_000, Some(50)),
            pair(50_000, 50_000)
        );
    }

    #[test]
    fn a_zero_pair_is_bounded_by_the_capacity() {
        // The disabled/full-line-rate sentinel: ceil 0 means "no ceiling", so
        // the cap supplies it rather than leaving the pair at full line rate.
        assert_eq!(cap_rate_pair(0, 0, Some(200)), pair(0, 200_000));
    }

    #[test]
    fn a_cap_bounds_only_the_pairs_it_exceeds() {
        // One direction's pair is capped; another pair under the cap is left
        // untouched — the function carries no direction of its own.
        assert_eq!(
            cap_rate_pair(10_000, 100_000, Some(30)),
            pair(10_000, 30_000)
        );
        assert_eq!(cap_rate_pair(2_000, 20_000, Some(30)), pair(2_000, 20_000));
    }

    #[test]
    fn a_suspended_trickle_survives_a_normal_capacity() {
        assert_eq!(
            cap_rate_pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS, Some(1_000)),
            pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS)
        );
    }

    #[test]
    fn a_capacity_at_the_trickle_floor_bounds_it() {
        // The stated invariant is "below any cap above 1 Mbps"; at the 1 Mbps
        // floor the CAP wins (the trickle is not exempt).
        assert_eq!(
            cap_rate_pair(SUSPEND_RATE_KBPS, SUSPEND_RATE_KBPS, Some(1)),
            pair(1_000, 1_000)
        );
    }
}
