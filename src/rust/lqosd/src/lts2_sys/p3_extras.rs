//! P3 optional RTT extras for the wire v3 transport-only work.
//!
//! The shaper records the p95 of the poolable RTT samples for the shaper row,
//! each circuit RTT row and each site RTT row. The v2 row types stay unchanged
//! (they are the frozen v2 wire shape), so the extras travel beside the rows and
//! are attached only while converting to the v3 rows. Values are milliseconds,
//! pooled per family, and `None` (no entry) whenever the source has no fresh,
//! matching samples.
//!
//! The maps are built with duplicate keys suppressed: a key that appears twice
//! in one flush window is ambiguous and attaches to nothing, so a stalled or
//! restarted flush cannot mislabel a row.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

/// P95 RTT extras collected for one flush window. Keys are the v3 row identity
/// (`tick` for the shaper row, `(timestamp, hash)` for circuit and site rows).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct P3RttExtras {
    /// `(tick, p95_ms)` for the shaper throughput row.
    pub shaper_p95_ms: Vec<(u64, f32)>,
    /// `(timestamp, circuit_hash, p95_ms)` for circuit RTT rows.
    pub circuit_p95_ms: Vec<(u64, i64, f32)>,
    /// `(timestamp, site_hash, p95_ms)` for site RTT rows.
    pub site_p95_ms: Vec<(u64, i64, f32)>,
}

impl P3RttExtras {
    /// True when no family carries any entry.
    pub fn is_empty(&self) -> bool {
        self.shaper_p95_ms.is_empty()
            && self.circuit_p95_ms.is_empty()
            && self.site_p95_ms.is_empty()
    }

    /// Merge another window's entries into this one. Duplicate keys are kept
    /// for the ambiguity rule at attach time.
    pub fn extend(&mut self, other: P3RttExtras) {
        self.shaper_p95_ms.extend(other.shaper_p95_ms);
        self.circuit_p95_ms.extend(other.circuit_p95_ms);
        self.site_p95_ms.extend(other.site_p95_ms);
    }
}

/// Nearest-rank p95 of one pool of microsecond samples, in milliseconds.
///
/// The rank is `ceil(0.95 * n)`, one-based (so a single sample is its own p95),
/// and the selected sample converts to milliseconds by dividing by 1000. The
/// caller pools both legs' samples; this function never averages per-leg
/// percentiles. `None` when the pool is empty or a conversion cannot be
/// represented as a finite `f32`.
pub fn nearest_rank_p95_ms(samples_us: &[u32]) -> Option<f32> {
    if samples_us.is_empty() {
        return None;
    }
    let mut sorted = samples_us.to_vec();
    sorted.sort_unstable();
    let rank = sorted.len().saturating_mul(95).div_ceil(100);
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    let p95_ms = sorted[index] as f32 / 1000.0;
    p95_ms.is_finite().then_some(p95_ms)
}

/// Build an unambiguous lookup from `(key, value)` entries.
///
/// The first occurrence wins; any later occurrence removes the key and marks it
/// ambiguous. Ambiguous keys are absent from the result, so callers attach
/// nothing rather than a possibly stale value.
pub(crate) fn unique_map<K: Copy + Eq + Hash, V: Copy>(entries: &[(K, V)]) -> HashMap<K, V> {
    let mut map: HashMap<K, V> = HashMap::with_capacity(entries.len());
    let mut ambiguous: HashSet<K> = HashSet::new();
    for (key, value) in entries {
        if ambiguous.contains(key) {
            continue;
        }
        if map.insert(*key, *value).is_some() {
            map.remove(key);
            ambiguous.insert(*key);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_p95_uses_ceil_rank_and_millisecond_units() {
        // One sample is its own p95.
        assert_eq!(nearest_rank_p95_ms(&[4_000]), Some(4.0));
        // n=20 -> rank 19 (1-based), the 19th sorted sample.
        let samples: Vec<u32> = (1..=20).map(|value| value * 1_000).collect();
        assert_eq!(
            nearest_rank_p95_ms(&samples),
            Some(19.0),
            "ceil(0.95 * 20) = 19"
        );
        // n=10 -> ceil(9.5) = 10, the largest sample.
        let samples: Vec<u32> = (1..=10).map(|value| value * 1_000).collect();
        assert_eq!(nearest_rank_p95_ms(&samples), Some(10.0));
        // Unordered input is sorted first: 1..=3 ms -> rank 3 -> 3 ms.
        assert_eq!(nearest_rank_p95_ms(&[3_000, 1_000, 2_000]), Some(3.0));
        // Empty pool is absent, never zero.
        assert_eq!(nearest_rank_p95_ms(&[]), None);
    }

    #[test]
    fn duplicate_extras_are_suppressed() {
        let map = unique_map(&[(7u64, 1.5f32), (7, 2.5), (8, 3.5)]);
        assert!(!map.contains_key(&7), "duplicate key is ambiguous");
        assert_eq!(map.get(&8), Some(&3.5));

        let triple = unique_map(&[(1u64, 1.0f32), (1, 2.0), (1, 3.0), (2, 9.0)]);
        assert!(!triple.contains_key(&1), "a third occurrence stays ambiguous");
        assert_eq!(triple.get(&2), Some(&9.0));
    }
}
