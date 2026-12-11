//! Pure translation from bridge analytics snapshots to per-circuit live
//! rows (E2 card §5.1.3 — this is the actual repoint work).
//!
//! Bridge counters are CUMULATIVE enqueued/sent bytes per host row; live
//! rates are produced by differencing across `captured_at_millis`:
//!
//! - FIRST-POLL SEED: a host row seen for the first time produces NO rate
//!   this interval ("no rate yet" — never 0, never the lifetime total;
//!   the bootstrap rule #10 precedent). The row's counters become the
//!   seed for the next interval.
//! - COUNTER-RESET: if any counter DECREASES between polls (retention
//!   eviction resets rows to low values), that row yields no rate for
//!   this interval and re-seeds from the new values.
//! - Rows that vanish from the snapshot are pruned from the seed state.
//!
//! Rates use the `actual` (enqueued, pre-shaping) counters — the same
//! basis as the kernel `bytes_per_second` (observed device traffic); the
//! `shaped` (post-shaper) counters remain available for GA surfaces.
//!
//! Directionality: bridge host rows are NOT direction-split for RTT
//! samples or TCP retransmit totals. The circuit-level p50 and the
//! interval retransmit sample are placed in BOTH down and up slots (the
//! page has two columns; the measurement itself is circuit-wide). This
//! is a presentation choice on real data, not a fabricated value; flip
//! to empty (None) if the deriver rules directional slots must carry
//! directional data only.
//!
//! DNS resolution samples ride the same host rows. They are per-poll
//! instantaneous values tagged with the answering resolver (like the RTT
//! rings, so no differencing and no seed state), and they pool into a
//! circuit-wide median, a 50 × 10 ms histogram, and a top-resolver list. A
//! poll with no DNS sample yields `None`/empty fields, never a zeroed
//! latency.

use std::collections::BTreeMap;
use std::net::IpAddr;

use analytics_ipc::{
    AnalyticsSnapshot, DirectionalCounters, DirectionalPackets, DnsSample, HostRow,
    LATENCY_BUCKETS, RttHistogram, latency_bucket,
};
use fxhash::FxHashMap;
use lqos_utils::rtt::histogram_p90_ms;
use lqos_utils::units::{DownUpOrder, TcpRetransmitSample};

/// House cap on echoed resolver rows (the `TOP_ASN_LIMIT` precedent in
/// `local_api::circuit_activity`): the per-tick websocket payloads stay small,
/// and the publisher drops on a full buffer rather than blocking.
pub(crate) const DNS_RESOLVER_LIMIT: usize = 10;

/// Identity of one bridge host row (a circuit's slot-table index plus the
/// subscriber IP). The slot index is BRIDGE-INTERNAL (the classifier storage
/// slot — not derivable from config); rows are joined to product circuit-id
/// STRINGS by IP first, then by the broker's reported slot->circuit table for
/// tunnel-only circuits (`lqos-74t.219`).
pub type HostKey = (u64, IpAddr);

/// Interval deltas for one host row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostDelta {
    /// Differenced enqueued bytes per second.
    pub bytes_per_second: DownUpOrder<u64>,
    /// Differenced shaped (sent) bytes per second (T2: the circuit
    /// summary's headline rate — actual stays the saturation-honest
    /// companion).
    pub shaped_bytes_per_second: DownUpOrder<u64>,
    /// K2 slice 2 §7: differenced per-direction ENQUEUED packets per second
    /// (the observed-traffic analog — the pps companion to
    /// `bytes_per_second`; feeds lqtop's Down/Up pps columns).
    pub enqueued_packets_per_second: DownUpOrder<u64>,
    /// K2 slice 2 §7: differenced per-direction SENT (dequeued) packets per
    /// second (post-shaper; the pps companion to `shaped_bytes_per_second`).
    pub sent_packets_per_second: DownUpOrder<u64>,
    /// `insight-g24`: differenced per-direction UDP/ICMP SENT packets per second
    /// — the per-protocol split of `sent_packets_per_second`, from the wire's
    /// per-host `udp_sent_packets_*`/`icmp_sent_packets_*`. Same base, same
    /// first-poll/reset semantics: an older bridge that never fills them
    /// differences to zero rather than fabricating a rate.
    pub udp_packets_per_second: DownUpOrder<u64>,
    pub icmp_packets_per_second: DownUpOrder<u64>,
    /// Differenced TCP packets in the interval.
    pub tcp_packets: u64,
    /// Differenced TCP retransmits in the interval.
    pub tcp_retransmits: u64,
}

/// Cumulative seed state for one host row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostSeed {
    actual: DirectionalCounters,
    shaped: DirectionalCounters,
    enqueued_packets: DirectionalPackets,
    sent_packets: DirectionalPackets,
    /// `insight-g24`: cumulative per-direction UDP/ICMP SENT packet seeds (the
    /// differencing base for `udp_packets_per_second`/`icmp_packets_per_second`).
    udp_sent_packets: DownUpOrder<u64>,
    icmp_sent_packets: DownUpOrder<u64>,
    tcp_sent_packets: u64,
    tcp_retransmits: u64,
}

/// Diffs two snapshots into per-host interval deltas.
///
/// `prev_seeds` is the seed state left by the previous poll (pruned to
/// the rows that were present then) and `prev_captured_millis` that
/// poll's `captured_at_millis`; the returned map is the seed state for
/// the NEXT poll (rows present in `next` only — vanished rows are
/// dropped so state cannot grow without bound).
pub fn difference(
    prev_seeds: &FxHashMap<HostKey, HostSeed>,
    prev_captured_millis: u64,
    next: &AnalyticsSnapshot,
) -> (FxHashMap<HostKey, HostDelta>, FxHashMap<HostKey, HostSeed>) {
    let mut deltas = FxHashMap::default();
    let mut seeds = FxHashMap::default();
    let elapsed_ms = next.captured_at_millis.saturating_sub(prev_captured_millis);
    // A zero/negative window (same-millis poll or clock oddity) yields no
    // rates at all — only the fresh seeds.
    let window_ok = elapsed_ms > 0;
    for row in &next.hosts {
        let key = (row.id.circuit_id, row.id.subscriber_ip);
        let seed = HostSeed {
            actual: row.actual.clone(),
            shaped: row.shaped.clone(),
            enqueued_packets: row.enqueued_packets,
            sent_packets: row.sent_packets,
            udp_sent_packets: DownUpOrder::new(
                row.udp_sent_packets_down,
                row.udp_sent_packets_up,
            ),
            icmp_sent_packets: DownUpOrder::new(
                row.icmp_sent_packets_down,
                row.icmp_sent_packets_up,
            ),
            tcp_sent_packets: row.tcp_sent_packets,
            tcp_retransmits: row.tcp_retransmits,
        };
        let Some(prev) = prev_seeds.get(&key) else {
            // First-poll seed: no rate yet.
            seeds.insert(key, seed);
            continue;
        };
        seeds.insert(key, seed);
        if !window_ok {
            continue;
        }
        let down = row.actual.download_bytes.checked_sub(prev.actual.download_bytes);
        let up = row.actual.upload_bytes.checked_sub(prev.actual.upload_bytes);
        let shaped_down = row.shaped.download_bytes.checked_sub(prev.shaped.download_bytes);
        let shaped_up = row.shaped.upload_bytes.checked_sub(prev.shaped.upload_bytes);
        let enqueued_down = row
            .enqueued_packets
            .download_packets
            .checked_sub(prev.enqueued_packets.download_packets);
        let enqueued_up = row
            .enqueued_packets
            .upload_packets
            .checked_sub(prev.enqueued_packets.upload_packets);
        let sent_down = row
            .sent_packets
            .download_packets
            .checked_sub(prev.sent_packets.download_packets);
        let sent_up = row
            .sent_packets
            .upload_packets
            .checked_sub(prev.sent_packets.upload_packets);
        // `insight-g24`: the per-protocol split differences with the SAME seed
        // pattern — a reset in any series suppresses the whole row's rate for
        // this interval (the conservative convention above).
        let udp_down = row
            .udp_sent_packets_down
            .checked_sub(prev.udp_sent_packets.down);
        let udp_up = row
            .udp_sent_packets_up
            .checked_sub(prev.udp_sent_packets.up);
        let icmp_down = row
            .icmp_sent_packets_down
            .checked_sub(prev.icmp_sent_packets.down);
        let icmp_up = row
            .icmp_sent_packets_up
            .checked_sub(prev.icmp_sent_packets.up);
        let packets = row
            .tcp_sent_packets
            .checked_sub(prev.tcp_sent_packets);
        let retransmits = row
            .tcp_retransmits
            .checked_sub(prev.tcp_retransmits);
        if let (
            Some(down),
            Some(up),
            Some(shaped_down),
            Some(shaped_up),
            Some(enqueued_down),
            Some(enqueued_up),
            Some(sent_down),
            Some(sent_up),
            Some(udp_down),
            Some(udp_up),
            Some(icmp_down),
            Some(icmp_up),
            Some(packets),
            Some(retransmits),
        ) = (
            down,
            up,
            shaped_down,
            shaped_up,
            enqueued_down,
            enqueued_up,
            sent_down,
            sent_up,
            udp_down,
            udp_up,
            icmp_down,
            icmp_up,
            packets,
            retransmits,
        ) {
            deltas.insert(
                key,
                HostDelta {
                    bytes_per_second: DownUpOrder {
                        down: per_second(down, elapsed_ms),
                        up: per_second(up, elapsed_ms),
                    },
                    shaped_bytes_per_second: DownUpOrder {
                        down: per_second(shaped_down, elapsed_ms),
                        up: per_second(shaped_up, elapsed_ms),
                    },
                    enqueued_packets_per_second: DownUpOrder {
                        down: per_second(enqueued_down, elapsed_ms),
                        up: per_second(enqueued_up, elapsed_ms),
                    },
                    sent_packets_per_second: DownUpOrder {
                        down: per_second(sent_down, elapsed_ms),
                        up: per_second(sent_up, elapsed_ms),
                    },
                    udp_packets_per_second: DownUpOrder {
                        down: per_second(udp_down, elapsed_ms),
                        up: per_second(udp_up, elapsed_ms),
                    },
                    icmp_packets_per_second: DownUpOrder {
                        down: per_second(icmp_down, elapsed_ms),
                        up: per_second(icmp_up, elapsed_ms),
                    },
                    tcp_packets: packets,
                    tcp_retransmits: retransmits,
                },
            );
        }
        // A None on any field is a counter reset: no rate this interval
        // (the seed above already re-bases from the new values).
    }
    (deltas, seeds)
}

fn per_second(bytes: u64, elapsed_ms: u64) -> u64 {
    ((bytes as u128 * 1_000) / elapsed_ms as u128).min(u64::MAX as u128) as u64
}

/// One aggregated per-circuit live row (compact card shape).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CircuitLiveRow {
    /// Differenced enqueued (actual) bytes per second.
    pub bytes_per_second: DownUpOrder<u64>,
    /// Differenced shaped (sent) bytes per second (T2: the circuit
    /// summary's headline rate).
    pub shaped_bytes_per_second: DownUpOrder<u64>,
    /// `insight-g13`: differenced per-direction SENT (post-shaper) packets per
    /// second, summed over the circuit's host rows. The pps companion to
    /// `shaped_bytes_per_second` — the same SENT window, so the LTS
    /// per-circuit packet and byte columns describe one measurement.
    pub sent_packets_per_second: DownUpOrder<u64>,
    /// `insight-g24`: the per-protocol split of `sent_packets_per_second`,
    /// summed over the circuit's host rows. PER-DIRECTION (unlike
    /// `tcp_retransmit_sample`, whose combined denominator is duplicated into
    /// both cells): the wire carries the split per direction, so these are real
    /// directional rates on the same SENT base as `sent_packets_per_second`.
    pub udp_packets_per_second: DownUpOrder<u64>,
    pub icmp_packets_per_second: DownUpOrder<u64>,
    pub rtt_current_p50_nanos: DownUpOrder<Option<u64>>,
    /// K2 slice 2 729b: the circuit's pooled RTT histogram, bucketed from the
    /// SAME host samples with the bridge wire's `latency_bucket` (a
    /// compute-identity with the wire histogram by construction).
    pub rtt_histogram: RttHistogram,
    pub tcp_retransmit_sample: DownUpOrder<TcpRetransmitSample>,
    /// AGE since last seen in nanoseconds (the page convention);
    /// `u64::MAX` = never seen.
    pub last_seen_nanos: u64,
    /// Bridge-internal slot-table index (`HostId.circuit_id`; diagnostics and
    /// the broker's placement/slot join identity — never a product circuit id).
    pub bridge_circuit_id: u64,
    /// Pooled DNS resolution median across every answering resolver, in
    /// nanos (the page convention). `None` when the circuit produced no DNS
    /// sample this poll — never a fabricated zero.
    pub dns_current_p50_nanos: Option<u64>,
    /// The circuit's pooled DNS histogram: the same 50 × 10 ms
    /// `latency_bucket` bins the RTT histogram uses. EMPTY (not zeroed) when
    /// the circuit produced no DNS sample, so "no data" and "measured zero"
    /// stay distinguishable; a populated histogram always holds
    /// `LATENCY_BUCKETS` entries and its sum is the sample count.
    pub dns_histogram: Vec<u64>,
    /// Top answering resolvers by sample count (`DNS_RESOLVER_LIMIT` cap).
    /// Empty when the circuit produced no DNS sample.
    pub dns_resolvers: Vec<DnsResolverStat>,
}

/// One answering resolver's share of a circuit's (or the network's) pooled DNS
/// samples. Sorted by `samples` descending, then resolver IP ascending so the
/// per-tick payload order is deterministic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsResolverStat {
    /// The first-hop resolver that answered the samples.
    pub resolver_ip: IpAddr,
    /// How many of the pooled samples this resolver answered.
    pub samples: u64,
    /// Upper-median resolution latency for THIS resolver's samples, in
    /// microseconds.
    pub median_us: u32,
}

/// The poll's network-wide DNS resolution summary: the current poll's shaped
/// host rows pooled, folded once per poll and published inside
/// [`crate::bridge_analytics::BridgeStatsSnapshot`].
///
/// This is a PROXY for the union of the per-circuit rows, not an identity:
/// a row whose subscriber IP fails `resolve()` counts here but joins no
/// circuit, and a carried last-good circuit row carries no DNS (see
/// `carry_last_good_rows`), so the two views may diverge in either direction.
///
/// Honesty rule: an empty poll yields `p50_ms`/`p90_ms` of `None`, an empty
/// histogram, and no resolver rows — never zeroed latency.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NetworkDnsSummary {
    /// 50 × 10 ms bins (the wire's `latency_bucket` convention); empty when no
    /// DNS sample arrived this poll.
    pub histogram: Vec<u64>,
    /// Total DNS samples pooled across all host rows.
    pub samples: u64,
    /// Exact upper-median of the pooled samples, in milliseconds; `None`
    /// without samples.
    pub p50_ms: Option<f64>,
    /// p90 from the histogram's rank (the bucket LOWER bound in ms, the
    /// `lqos_utils::rtt::histogram_p90_ms` convention); `None` without
    /// samples.
    pub p90_ms: Option<f64>,
    /// Top resolvers by sample count (`DNS_RESOLVER_LIMIT` cap).
    pub resolvers: Vec<DnsResolverStat>,
}

#[derive(Default)]
struct CircuitAccumulator {
    bytes_per_second: DownUpOrder<u64>,
    shaped_bytes_per_second: DownUpOrder<u64>,
    sent_packets_per_second: DownUpOrder<u64>,
    /// `insight-g24`: the per-protocol split of `sent_packets_per_second`.
    udp_packets_per_second: DownUpOrder<u64>,
    icmp_packets_per_second: DownUpOrder<u64>,
    tcp_packets: u64,
    tcp_retransmits: u64,
    last_seen_nanos: Option<u64>,
    /// The MERGED union (kept for `rtt_histogram`; the QoO source split is a
    /// separate card).
    rtt_samples_us: Vec<u32>,
    /// `lqos-74t.47`: the two PER-DIRECTION rings — `down` = the subscriber-side
    /// (near) leg, `up` = the internet-side (far) leg. Carried separately so the
    /// per-direction p50s are the two legs (the merged union made them equal).
    rtt_samples_down_us: Vec<u32>,
    rtt_samples_up_us: Vec<u32>,
    /// DNS resolution samples pooled across the circuit's host rows, each
    /// tagged with its answering resolver (per-poll instantaneous, like the
    /// RTT rings — no differencing).
    dns_samples: Vec<DnsSample>,
    bridge_circuit_id: u64,
    /// At least one row of this circuit has a measured interval. Circuits
    /// seen for the first time THIS poll stay absent ("no rate yet" —
    /// the first-poll seed rule; they appear at the next poll with a
    /// measured rate, idle or not).
    has_measured_interval: bool,
}

/// Joins host rows to product circuit-id strings and aggregates them.
///
/// The primary join is BY SUBSCRIBER IP through the caller's resolver (the
/// network-devices catalog longest-prefix match — the same join the
/// kernel rollup performs on tracker IPs).
///
/// `lqos-74t.219`: tunnel-only circuits have NO IPv4/IPv6 (and no MAC) in the
/// shaped-devices catalog, so IP resolution returns `None` for every one of
/// their host rows. The bridge's `HostId.circuit_id` is the classifier
/// storage SLOT, and the authoritative slot->circuit-name table comes from the
/// broker's consistency-gated applied report. `resolve_slot` maps that slot
/// to the product id. IP resolution keeps PRECEDENCE (normal IP/MAC circuits
/// are byte-for-byte unchanged); the slot is consulted only when IP fails.
///
/// The bridge's numeric ownership ids are boot-history-dependent (monotonic
/// first-sight assignment) and CANNOT be replayed safely on this side — an
/// offline config edit plus bridge reboot reorders them, and after a middle
/// remove+add the numeric differs from the slot. The slot resolver therefore
/// returns `None` for a hole, the reserved slot 0, or a missing/inconsistent
/// report; the row is then dropped (fail closed) rather than mislabeled.
///
/// One bounded exception: if the bridge has published a slot reuse but this
/// process has not yet adopted that report, the PREVIOUS occupant's name can
/// label a row for one poll. The table is snapshotted once per poll and the
/// next adoption corrects it; a wire slot+incarnation would close it fully.
///
/// Rows that fail to resolve are skipped (undercount for that circuit),
/// exactly like the kernel rollup skips unresolvable devices.
pub fn join_by_circuit<'a>(
    next: &AnalyticsSnapshot,
    deltas: &FxHashMap<HostKey, HostDelta>,
    resolve: impl Fn(&IpAddr) -> Option<&'a str>,
    resolve_slot: impl Fn(u64) -> Option<String>,
) -> FxHashMap<String, CircuitLiveRow> {
    let mut by_circuit: FxHashMap<String, CircuitAccumulator> = FxHashMap::default();
    for row in &next.hosts {
        let ip = row.id.subscriber_ip;
        let Some(circuit_id) = resolve(&ip)
            .map(str::to_string)
            .or_else(|| resolve_slot(row.id.circuit_id))
        else {
            continue;
        };
        let entry = by_circuit.entry(circuit_id).or_default();
        entry.bridge_circuit_id = row.id.circuit_id;
        if let Some(delta) = deltas.get(&(row.id.circuit_id, ip)) {
            entry.has_measured_interval = true;
            entry.bytes_per_second.down += delta.bytes_per_second.down;
            entry.bytes_per_second.up += delta.bytes_per_second.up;
            entry.shaped_bytes_per_second.down += delta.shaped_bytes_per_second.down;
            entry.shaped_bytes_per_second.up += delta.shaped_bytes_per_second.up;
            entry.sent_packets_per_second.down += delta.sent_packets_per_second.down;
            entry.sent_packets_per_second.up += delta.sent_packets_per_second.up;
            entry.udp_packets_per_second.down += delta.udp_packets_per_second.down;
            entry.udp_packets_per_second.up += delta.udp_packets_per_second.up;
            entry.icmp_packets_per_second.down += delta.icmp_packets_per_second.down;
            entry.icmp_packets_per_second.up += delta.icmp_packets_per_second.up;
            entry.tcp_packets += delta.tcp_packets;
            entry.tcp_retransmits += delta.tcp_retransmits;
        }
        entry.rtt_samples_us.extend_from_slice(&row.rtt_samples_us);
        // lqos-74t.47: the two rings are the two LEGS (the merged union made
        // down == up). Same rings `circuit_heatmap`/`aggregate_hosts` consume.
        entry
            .rtt_samples_down_us
            .extend_from_slice(&row.rtt_samples_down_us);
        entry
            .rtt_samples_up_us
            .extend_from_slice(&row.rtt_samples_up_us);
        entry.dns_samples.extend_from_slice(&row.dns_samples_us);
        let age = age_nanos(next.captured_at_millis, row);
        entry.last_seen_nanos = Some(match entry.last_seen_nanos {
            Some(current) => current.min(age),
            None => age,
        });
    }

    by_circuit
        .into_iter()
        .filter(|(_, value)| value.has_measured_interval)
        .map(|(circuit_id, value)| {
            // lqos-74t.47: per-direction p50s — `down` = subscriber leg,
            // `up` = internet leg (were both the merged-union p50).
            let p50_down = percentile_nanos(&value.rtt_samples_down_us);
            let p50_up = percentile_nanos(&value.rtt_samples_up_us);
            let dns_latencies_us: Vec<u32> = value
                .dns_samples
                .iter()
                .map(|sample| sample.latency_us)
                .collect();
            (
                circuit_id,
                CircuitLiveRow {
                    bytes_per_second: value.bytes_per_second,
                    shaped_bytes_per_second: value.shaped_bytes_per_second,
                    sent_packets_per_second: value.sent_packets_per_second,
                    udp_packets_per_second: value.udp_packets_per_second,
                    icmp_packets_per_second: value.icmp_packets_per_second,
                    rtt_current_p50_nanos: DownUpOrder {
                        down: p50_down,
                        up: p50_up,
                    },
                    rtt_histogram: bucket_rtt_samples(&value.rtt_samples_us),
                    tcp_retransmit_sample: DownUpOrder {
                        down: TcpRetransmitSample::new(value.tcp_retransmits, value.tcp_packets),
                        up: TcpRetransmitSample::new(value.tcp_retransmits, value.tcp_packets),
                    },
                    last_seen_nanos: value.last_seen_nanos.unwrap_or(u64::MAX),
                    bridge_circuit_id: value.bridge_circuit_id,
                    dns_current_p50_nanos: percentile_nanos(&dns_latencies_us),
                    dns_histogram: dns_histogram_us(&dns_latencies_us),
                    dns_resolvers: dns_resolver_stats(&value.dns_samples),
                },
            )
        })
        .collect()
}

/// Age since last seen in nanoseconds; `u64::MAX` for never-seen rows.
///
/// `.49.1`: `pub(crate)` — the best-effort class (`build_best_effort_by_ip`)
/// populates `IpLiveRow.last_seen_nanos` through this SAME age math.
pub(crate) fn age_nanos(captured_at_millis: u64, row: &HostRow) -> u64 {
    if row.last_seen_millis == 0 {
        return u64::MAX;
    }
    captured_at_millis
        .saturating_sub(row.last_seen_millis)
        .saturating_mul(1_000_000)
}

/// Buckets latency samples into the wire's canonical 50 × 10 ms bins using the
/// SAME `latency_bucket` mapping the bridge uses. PURE.
fn bucket_latencies_us(samples_us: &[u32]) -> [u64; LATENCY_BUCKETS] {
    let mut bins = [0u64; LATENCY_BUCKETS];
    for &sample in samples_us {
        bins[latency_bucket(sample)] += 1;
    }
    bins
}

/// Bucket RTT samples into the bridge wire's `[u64; 50]` histogram shape
/// using the SAME `latency_bucket` mapping the bridge uses (K2 slice 2 §7):
/// a compute-identity with the wire histogram by construction.
pub fn bucket_rtt_samples(samples_us: &[u32]) -> RttHistogram {
    RttHistogram(bucket_latencies_us(samples_us))
}

/// DNS-shaped histogram: the same 50 × 10 ms bins, but EMPTY when there is no
/// sample. The RTT wire shape has no "absent" representation; a DNS row must
/// distinguish "no measurement" from "measured", so the emptiness rule lives
/// here rather than at each caller.
fn dns_histogram_us(samples_us: &[u32]) -> Vec<u64> {
    if samples_us.is_empty() {
        Vec::new()
    } else {
        bucket_latencies_us(samples_us).to_vec()
    }
}

/// Upper median of a sorted, NON-EMPTY sample set, in the samples' own unit.
/// The one selection rule shared by [`percentile_nanos`] and the
/// per-resolver medians.
fn upper_median(sorted_samples: &[u32]) -> u32 {
    sorted_samples[sorted_samples.len() / 2]
}

/// Median of the RTT sample set in nanos (sorted upper-median).
pub(crate) fn percentile_nanos(samples_us: &[u32]) -> Option<u64> {
    if samples_us.is_empty() {
        return None;
    }
    let mut sorted = samples_us.to_vec();
    sorted.sort_unstable();
    Some(u64::from(upper_median(&sorted)) * 1_000)
}

/// Groups DNS samples by answering resolver, most samples first (resolver IP
/// ascending breaks ties so the payload order is deterministic), capped at
/// [`DNS_RESOLVER_LIMIT`]. PURE.
///
/// Each row's `median_us` is the upper median of THAT resolver's samples; the
/// pooled circuit/network median is a separate figure (see
/// [`percentile_nanos`]). The value IS one of the `u32` sample values: no
/// nanos round trip and no fallible narrowing, so a resolver row can never be
/// dropped by a conversion.
pub fn dns_resolver_stats(samples: &[DnsSample]) -> Vec<DnsResolverStat> {
    let mut by_resolver: FxHashMap<IpAddr, Vec<u32>> = FxHashMap::default();
    for sample in samples {
        by_resolver
            .entry(sample.resolver_ip)
            .or_default()
            .push(sample.latency_us);
    }
    let mut stats: Vec<DnsResolverStat> = by_resolver
        .into_iter()
        .map(|(resolver_ip, mut latencies_us)| {
            // A resolver key exists only because at least one sample was
            // pushed, so the upper median always exists here.
            latencies_us.sort_unstable();
            DnsResolverStat {
                resolver_ip,
                samples: latencies_us.len() as u64,
                median_us: upper_median(&latencies_us),
            }
        })
        .collect();
    stats.sort_unstable_by(|left, right| {
        right
            .samples
            .cmp(&left.samples)
            .then_with(|| left.resolver_ip.cmp(&right.resolver_ip))
    });
    stats.truncate(DNS_RESOLVER_LIMIT);
    stats
}

/// Folds every host row's DNS samples into the poll's network-wide summary —
/// the union across circuits, with the same bucketing and top-resolver fold a
/// circuit row uses. PURE.
///
/// Only the shaped host rows are read (the best-effort rows are a separate,
/// unmapped population), so the result is the current poll's shaped host rows
/// — a proxy for the union of the per-circuit rows in the same snapshot, not
/// an identity (unresolvable subscriber IPs join no circuit; carried last-good
/// rows carry no DNS).
pub fn network_dns_summary(hosts: &[HostRow]) -> NetworkDnsSummary {
    let mut dns_samples: Vec<DnsSample> = Vec::new();
    for row in hosts {
        dns_samples.extend_from_slice(&row.dns_samples_us);
    }
    let latencies_us: Vec<u32> = dns_samples.iter().map(|sample| sample.latency_us).collect();
    let histogram = dns_histogram_us(&latencies_us);
    NetworkDnsSummary {
        samples: latencies_us.len() as u64,
        p50_ms: percentile_nanos(&latencies_us).map(|nanos| nanos as f64 / 1_000_000.0),
        p90_ms: histogram_p90_ms(&histogram),
        histogram,
        resolvers: dns_resolver_stats(&dns_samples),
    }
}

/// Deterministic iteration order helper for tests and diagnostics.
pub fn sorted_circuit_ids(rows: &FxHashMap<String, CircuitLiveRow>) -> Vec<String> {
    let mut ids: BTreeMap<String, ()> = BTreeMap::new();
    for id in rows.keys() {
        ids.insert(id.clone(), ());
    }
    ids.into_keys().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use analytics_ipc::{DirectionalCounters, HostId};
    use std::net::Ipv4Addr;

    fn host(circuit: u64, _ip: &str, actual: DirectionalCounters) -> HostRow {
        HostRow {
            id: HostId {
                circuit_id: circuit,
                subscriber_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
            actual,
            shaped: DirectionalCounters::default(),
            enqueued_packets: DirectionalPackets::default(),
            sent_packets: DirectionalPackets::default(),
            rtt_samples_us: Vec::new(),
            dns_samples_us: Vec::new(),
            tcp_sent_packets: 0,
            tcp_retransmits: 0,
            last_seen_millis: 0,
            ..HostRow::default()
        }
    }

    fn row(circuit: u64, ip: &str, down: u64, up: u64, retrans: u64, pkts: u64) -> HostRow {
        HostRow {
            id: HostId {
                circuit_id: circuit,
                subscriber_ip: ip.parse().expect("valid ip"),
            },
            actual: DirectionalCounters {
                download_bytes: down,
                upload_bytes: up,
            },
            shaped: DirectionalCounters::default(),
            enqueued_packets: DirectionalPackets::default(),
            sent_packets: DirectionalPackets::default(),
            rtt_samples_us: Vec::new(),
            dns_samples_us: Vec::new(),
            tcp_sent_packets: pkts,
            tcp_retransmits: retrans,
            last_seen_millis: 0,
            ..HostRow::default()
        }
    }

    fn snapshot(captured: u64, hosts: Vec<HostRow>) -> AnalyticsSnapshot {
        AnalyticsSnapshot {
            captured_at_millis: captured,
            hosts,
            ..Default::default()
        }
    }

    fn dns_sample(latency_us: u32, resolver_ip: &str) -> DnsSample {
        DnsSample {
            latency_us,
            resolver_ip: resolver_ip.parse().expect("valid resolver ip"),
        }
    }

    fn resolver_v4(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, last))
    }

    fn resolver(ip: &str) -> IpAddr {
        ip.parse().expect("valid resolver ip")
    }

    fn resolve_known(ip: &IpAddr) -> Option<&'static str> {
        match ip.to_string().as_str() {
            "192.0.2.10" | "192.0.2.11" => Some("circuit-a"),
            "198.51.100.5" => Some("circuit-b"),
            _ => None,
        }
    }

    /// The slot fallback is inert for the IP-resolvable tests (`lqos-74t.219`).
    fn no_slots(_: u64) -> Option<String> {
        None
    }

    #[test]
    fn first_poll_seeds_without_rate() {
        let snap = snapshot(
            1_000,
            vec![row(1, "192.0.2.10", 5_000, 2_000, 1, 100)],
        );
        let (deltas, seeds) = difference(&FxHashMap::default(), 0, &snap);
        assert!(deltas.is_empty(), "no rate on first sight");
        assert_eq!(seeds.len(), 1);

        // Second poll over 1s: rate = delta bytes exactly.
        let snap2 = snapshot(
            2_000,
            vec![row(1, "192.0.2.10", 6_000, 2_500, 2, 220)],
        );
        let (deltas2, _) = difference(&seeds, snap.captured_at_millis, &snap2);
        let delta = deltas2
            .get(&(1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")))
            .expect("rate after seed");
        assert_eq!(delta.bytes_per_second.down, 1_000);
        assert_eq!(delta.bytes_per_second.up, 500);
        assert_eq!(delta.tcp_packets, 120);
        assert_eq!(delta.tcp_retransmits, 1);
    }

    #[test]
    fn counter_reset_yields_no_rate_and_reseeds() {
        let snap1 = snapshot(
            1_000,
            vec![row(1, "192.0.2.10", 9_000, 9_000, 50, 900)],
        );
        let (_, seeds) = difference(&FxHashMap::default(), 0, &snap1);

        // Retention eviction: counters reset to low values.
        let snap2 = snapshot(
            2_000,
            vec![row(1, "192.0.2.10", 100, 100, 1, 10)],
        );
        let (deltas, seeds2) = difference(&seeds, snap1.captured_at_millis, &snap2);
        assert!(deltas.is_empty(), "reset interval carries no rate");
        assert_eq!(
            seeds2
                .get(&(1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")))
                .map(|s| s.actual.download_bytes),
            Some(100),
            "reseeded from the reset values"
        );

        // Next interval recovers normally.
        let snap3 = snapshot(
            3_000,
            vec![row(1, "192.0.2.10", 1_100, 100, 1, 10)],
        );
        let (deltas3, _) = difference(&seeds2, snap2.captured_at_millis, &snap3);
        assert_eq!(
            deltas3
                .get(&(1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")))
                .expect("test invariant")
                .bytes_per_second
                .down,
            1_000
        );
    }

    #[test]
    fn vanished_rows_are_pruned_from_seeds() {
        let snap1 = snapshot(
            1_000,
            vec![
                row(1, "192.0.2.10", 100, 100, 0, 10),
                row(2, "198.51.100.5", 100, 100, 0, 10),
            ],
        );
        let (_, seeds) = difference(&FxHashMap::default(), 0, &snap1);
        assert_eq!(seeds.len(), 2);
        let snap2 = snapshot(2_000, vec![row(1, "192.0.2.10", 200, 100, 0, 10)]);
        let (deltas, seeds2) = difference(&seeds, snap1.captured_at_millis, &snap2);
        assert_eq!(seeds2.len(), 1, "vanished row pruned");
        assert_eq!(deltas.len(), 1);
    }

    #[test]
    fn zero_elapsed_window_yields_no_rates_but_fresh_seeds() {
        let snap1 = snapshot(5_000, vec![row(1, "192.0.2.10", 100, 100, 0, 10)]);
        let (_, seeds) = difference(&FxHashMap::default(), 0, &snap1);
        let snap2 = snapshot(5_000, vec![row(1, "192.0.2.10", 500, 500, 0, 10)]);
        let (deltas, seeds2) = difference(&seeds, snap1.captured_at_millis, &snap2);
        assert!(deltas.is_empty());
        assert_eq!(
            seeds2
                .get(&(1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")))
                .map(|s| s.actual.download_bytes),
            Some(500)
        );
    }

    #[test]
    fn join_aggregates_rows_into_circuits_and_skips_unknown_ips() {
        let snap = snapshot(
            10_000,
            vec![
                row(1, "192.0.2.10", 1_000, 100, 1, 100),
                row(1, "192.0.2.11", 2_000, 200, 0, 100),
                row(2, "198.51.100.5", 500, 50, 0, 50),
                row(9, "203.0.113.99", 999_999, 999_999, 0, 0),
            ],
        );
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta {
                bytes_per_second: DownUpOrder { down: 900, up: 90 },
                shaped_bytes_per_second: DownUpOrder { down: 890, up: 89 },
                enqueued_packets_per_second: DownUpOrder { down: 90, up: 9 },
                sent_packets_per_second: DownUpOrder { down: 89, up: 8 },
                udp_packets_per_second: DownUpOrder::zeroed(),
                icmp_packets_per_second: DownUpOrder::zeroed(),
                tcp_packets: 90,
                tcp_retransmits: 1,
            },
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, no_slots);
        // circuit-b's only row has NO measured interval (first sight) —
        // the circuit stays absent this poll ("no rate yet"); the
        // unknown-IP row never joins.
        assert_eq!(joined.len(), 1, "unknown IP skipped; first-sight circuit absent");
        let a = joined.get("circuit-a").expect("circuit-a joined");
        // 192.0.2.11 has no delta (first sight) — only .10's rate shows.
        assert_eq!(a.bytes_per_second.down, 900);
        assert_eq!(a.bytes_per_second.up, 90);
        // The retransmit sample uses only differenced windows — none
        // for .11, so the sample reflects .10's interval only.
        assert_eq!(
            a.tcp_retransmit_sample.down.packets.get(),
            90,
            "no first-sight sample"
        );
    }

    /// `lqos-74t.219`: a tunnel-only circuit has no catalog IP, so its host
    /// rows resolve through the bridge SLOT table. The first poll has no
    /// measured interval (seeded, absent); the next poll joins with real
    /// deltas under the product id.
    #[test]
    fn slot_mapped_tunnel_circuit_joins_after_a_measured_interval() {
        let tunnel_ip = "203.0.113.9";
        let snap1 = snapshot(1_000, vec![row(42, tunnel_ip, 5_000, 1_000, 0, 100)]);
        let (first_deltas, seeds) = difference(&FxHashMap::default(), 0, &snap1);
        let first = join_by_circuit(&snap1, &first_deltas, |_| None, |slot| {
            (slot == 42).then(|| "unit-1000".to_string())
        });
        assert!(
            first.is_empty(),
            "a first-poll tunnel row has no measured interval — stays absent"
        );

        let snap2 = snapshot(2_000, vec![row(42, tunnel_ip, 9_000, 1_500, 0, 160)]);
        let (deltas, _) = difference(&seeds, snap1.captured_at_millis, &snap2);
        let joined = join_by_circuit(&snap2, &deltas, |_| None, |slot| {
            (slot == 42).then(|| "unit-1000".to_string())
        });
        assert_eq!(joined.len(), 1);
        let live = joined.get("unit-1000").expect("tunnel circuit joined by slot");
        assert_eq!(live.bytes_per_second.down, 4_000);
        assert_eq!(live.bytes_per_second.up, 500);
        assert_eq!(live.bridge_circuit_id, 42, "the slot is preserved");
    }

    /// `lqos-74t.219`: IP resolution keeps PRECEDENCE. The slot resolver must
    /// not even be consulted for a normal IP/MAC circuit's row.
    #[test]
    fn ip_resolution_takes_precedence_over_the_slot_fallback() {
        let snap = snapshot(1_000, vec![row(42, "192.0.2.10", 1_000, 100, 0, 10)]);
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (42, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta {
                bytes_per_second: DownUpOrder { down: 900, up: 90 },
                ..HostDelta::default()
            },
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, |_| {
            panic!("the slot resolver must not run when the IP resolves")
        });
        assert_eq!(joined.len(), 1);
        assert!(joined.contains_key("circuit-a"));
        assert!(!joined.contains_key("unit-1000"));
    }

    /// `lqos-74t.219` fail-closed: a row whose IP is absent from the catalog
    /// AND whose slot is unknown (dead/reused numeric, a hole, or no consistent
    /// report) is DROPPED — never joined to a neighbour or a fabricated zero.
    #[test]
    fn unresolved_row_with_no_slot_is_dropped_never_mislabelled() {
        let snap = snapshot(1_000, vec![row(7, "203.0.113.9", 1_000, 100, 0, 10)]);
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (7, "203.0.113.9".parse::<IpAddr>().expect("test invariant")),
            HostDelta {
                bytes_per_second: DownUpOrder { down: 900, up: 90 },
                ..HostDelta::default()
            },
        );
        // Slot 7 is a dead/reused numeric, not a live slot: no mapping.
        let joined = join_by_circuit(&snap, &deltas, |_| None, |slot| {
            (slot == 2).then(|| "unit-1000".to_string())
        });
        assert!(
            joined.is_empty(),
            "no circuit is fabricated for an unresolved row"
        );
    }

    #[test]
    fn join_sums_the_hosts_sent_packet_rates_into_the_circuit() {
        // `insight-g13`: the circuit packet rate is the SUM of its hosts' SENT
        // (post-shaper) pps, exactly as the byte rates are summed — so the
        // per-circuit LTS packet and byte columns share one SENT window.
        let snap = snapshot(
            10_000,
            vec![
                row(1, "192.0.2.10", 1_000, 100, 0, 100),
                row(1, "192.0.2.11", 2_000, 200, 0, 100),
                row(2, "198.51.100.5", 500, 50, 0, 50),
            ],
        );
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta {
                sent_packets_per_second: DownUpOrder { down: 700, up: 40 },
                ..HostDelta::default()
            },
        );
        deltas.insert(
            (1, "192.0.2.11".parse::<IpAddr>().expect("test invariant")),
            HostDelta {
                sent_packets_per_second: DownUpOrder { down: 250, up: 60 },
                ..HostDelta::default()
            },
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, no_slots);
        assert_eq!(
            joined.len(),
            1,
            "only the circuit with a measured interval joins"
        );
        assert_eq!(
            joined["circuit-a"].sent_packets_per_second,
            DownUpOrder { down: 950, up: 100 },
            "the circuit rate is the sum of its hosts' SENT pps"
        );
        assert!(
            !joined.contains_key("circuit-b"),
            "a first-sight circuit stays absent, never a fabricated zero"
        );
    }

    #[test]
    fn idle_circuit_stays_visible_with_measured_zero_rate() {
        // §5.1.6 idle-visibility: a circuit whose rows persist with no
        // traffic must render as a visible ZERO rate (measured), never
        // vanish — the population request carries the full row set.
        let snap1 = snapshot(1_000, vec![row(1, "192.0.2.10", 5_000, 1_000, 0, 100)]);
        let (_, seeds) = difference(&FxHashMap::default(), 0, &snap1);
        let snap2 = snapshot(4_000, vec![row(1, "192.0.2.10", 5_000, 1_000, 0, 100)]);
        let (deltas, _) = difference(&seeds, snap1.captured_at_millis, &snap2);
        let joined = join_by_circuit(&snap2, &deltas, resolve_known, no_slots);
        let a = joined.get("circuit-a").expect("idle circuit visible");
        assert_eq!(a.bytes_per_second.down, 0);
        assert_eq!(a.bytes_per_second.up, 0);
    }

    #[test]
    fn last_seen_converts_to_age_nanos() {
        let mut snap = snapshot(10_000, vec![row(1, "192.0.2.10", 0, 0, 0, 0)]);
        snap.hosts[0].last_seen_millis = 9_500;
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta::default(),
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, no_slots);
        assert_eq!(
            joined["circuit-a"].last_seen_nanos,
            500 * 1_000_000,
            "500ms age in nanos"
        );

        let mut never = host(1, "192.0.2.10", DirectionalCounters::default());
        never.id.subscriber_ip = "192.0.2.10".parse().expect("test invariant");
        never.last_seen_millis = 0;
        let snap_never = snapshot(10_000, vec![never]);
        let mut deltas2 = FxHashMap::default();
        deltas2.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta::default(),
        );
        let joined2 = join_by_circuit(&snap_never, &deltas2, resolve_known, no_slots);
        assert_eq!(joined2["circuit-a"].last_seen_nanos, u64::MAX);
    }

    #[test]
    fn rtt_p50_pools_each_direction_ring_into_its_own_leg() {
        // lqos-74t.47: the two rings are the two LEGS — the old merged union set
        // down == up, which made neither a leg. Each direction p50s its OWN ring.
        let mut snap = snapshot(
            1_000,
            vec![row(1, "192.0.2.10", 0, 0, 0, 0)],
        );
        snap.hosts[0].rtt_samples_down_us = vec![10_000, 20_000, 60_000];
        snap.hosts[0].rtt_samples_up_us = vec![1_000, 3_000, 5_000];
        // The merged union still feeds `rtt_histogram` (the QoO source split is
        // a separate card) — carry it so the histogram assertion stays valid.
        snap.hosts[0].rtt_samples_us = vec![10_000, 20_000, 60_000];
        // The circuit needs one measured interval to join.
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta::default(),
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, no_slots);
        let a = &joined["circuit-a"];
        assert_eq!(
            a.rtt_current_p50_nanos.down,
            Some(20_000 * 1_000),
            "subscriber leg = median(down ring)"
        );
        assert_eq!(
            a.rtt_current_p50_nanos.up,
            Some(3_000 * 1_000),
            "internet leg = median(up ring)"
        );
        assert_ne!(
            a.rtt_current_p50_nanos.down, a.rtt_current_p50_nanos.up,
            "the legs must DIFFER (the merged union made them equal)"
        );
    }

    #[test]
    fn qoo_is_absent_and_renders_empty() {
        // QoO is not carried by the bridge snapshot; CircuitLiveRow has
        // no qoo field — the endpoint layer maps it to None (empty).
        // Asserting the row type shape here pins that decision.
        let snap = snapshot(1_000, vec![row(1, "192.0.2.10", 0, 0, 0, 0)]);
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta::default(),
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, no_slots);
        assert!(joined.contains_key("circuit-a"));
    }

    #[test]
    fn bucketing_matches_the_bridge_histogram_by_construction() {
        // K2 slice 2 729b compute-identity: our local bucketing uses the SAME
        // latency_bucket the bridge wire uses, so the histogram is identical.
        let samples: Vec<u32> = vec![1_000, 9_999, 10_000, 25_000, 500_000, 5_000];
        let ours = bucket_rtt_samples(&samples);
        let bridge = analytics_ipc::latency_histogram(&samples);
        assert_eq!(ours.0, bridge.map(u64::from));
        // The pure p90 reads the top bucket here (rank 6 of 6).
        assert_eq!(lqos_utils::rtt::histogram_p90_ms(&ours.0), Some(490.0));
    }

    #[test]
    fn packet_counters_difference_into_per_second_rates() {
        // K2 slice 2 §7: the per-direction cumulative packet counters
        // (enqueued/sent) difference into pps over the poll window, with
        // the same first-poll/reset semantics as the byte counters.
        let mut first = row(1, "192.0.2.10", 1_000, 500, 0, 0);
        first.enqueued_packets = DirectionalPackets {
            download_packets: 1_000,
            upload_packets: 500,
        };
        first.sent_packets = DirectionalPackets {
            download_packets: 900,
            upload_packets: 450,
        };
        let snap1 = snapshot(1_000, vec![first]);
        let (deltas_seed, seeds) = difference(&FxHashMap::default(), 0, &snap1);
        assert!(deltas_seed.is_empty(), "no pps on first sight");

        let mut second = row(1, "192.0.2.10", 2_000, 1_000, 0, 0);
        second.enqueued_packets = DirectionalPackets {
            download_packets: 2_000,
            upload_packets: 900,
        };
        second.sent_packets = DirectionalPackets {
            download_packets: 1_800,
            upload_packets: 900,
        };
        let snap2 = snapshot(2_000, vec![second]);
        let (deltas, _) = difference(&seeds, snap1.captured_at_millis, &snap2);
        let delta = deltas
            .get(&(1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")))
            .expect("pps after seed");
        assert_eq!(delta.enqueued_packets_per_second.down, 1_000);
        assert_eq!(delta.enqueued_packets_per_second.up, 400);
        assert_eq!(delta.sent_packets_per_second.down, 900);
        assert_eq!(delta.sent_packets_per_second.up, 450);
    }

    #[test]
    fn dns_samples_pool_into_the_circuit_median_histogram_and_resolvers() {
        // DNS samples are per-poll instantaneous (like the RTT rings): they
        // pool across the circuit's host rows and keep their resolver tags.
        let mut first = row(1, "192.0.2.10", 0, 0, 0, 0);
        first.dns_samples_us = vec![dns_sample(1_000, "8.8.8.8"), dns_sample(300_000, "8.8.8.8")];
        let mut second = row(1, "192.0.2.11", 0, 0, 0, 0);
        second.dns_samples_us = vec![dns_sample(20_000, "1.1.1.1")];
        let snap = snapshot(1_000, vec![first, second]);
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta::default(),
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, no_slots);
        let a = &joined["circuit-a"];

        // Pooled latencies {1 ms, 20 ms, 300 ms}: upper median = 20 ms.
        assert_eq!(a.dns_current_p50_nanos, Some(20_000 * 1_000));
        // The two resolvers stay DISTINCT; most samples first, each with its
        // OWN median (upper median of {1 ms, 300 ms} is 300 ms).
        assert_eq!(a.dns_resolvers.len(), 2);
        assert_eq!(a.dns_resolvers[0].resolver_ip, resolver("8.8.8.8"));
        assert_eq!(a.dns_resolvers[0].samples, 2);
        assert_eq!(a.dns_resolvers[0].median_us, 300_000);
        assert_eq!(a.dns_resolvers[1].resolver_ip, resolver("1.1.1.1"));
        assert_eq!(a.dns_resolvers[1].samples, 1);
        assert_eq!(a.dns_resolvers[1].median_us, 20_000);
        // Every sample lands in exactly one bucket.
        assert_eq!(a.dns_histogram.iter().sum::<u64>(), 3);
    }

    #[test]
    fn circuit_without_dns_samples_has_no_dns_row() {
        let snap = snapshot(1_000, vec![row(1, "192.0.2.10", 0, 0, 0, 0)]);
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta::default(),
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, no_slots);
        let a = &joined["circuit-a"];
        assert_eq!(a.dns_current_p50_nanos, None, "no fabricated latency");
        assert!(a.dns_histogram.is_empty(), "no fabricated zero buckets");
        assert!(a.dns_resolvers.is_empty());
    }

    #[test]
    fn dns_histogram_pins_the_wire_bucket_boundaries() {
        // Wire bins are 10 ms wide: 9_999 us is still bin 0, 10_000 us opens
        // bin 1, and a >= 490 ms sample clamps into the last bin.
        let latencies_us = [1_000u32, 9_999, 10_000, 25_000, 500_000, 5_000];
        let mut host = row(1, "192.0.2.10", 0, 0, 0, 0);
        host.dns_samples_us = latencies_us
            .iter()
            .map(|&latency_us| dns_sample(latency_us, "9.9.9.9"))
            .collect();
        let snap = snapshot(1_000, vec![host]);
        let mut deltas = FxHashMap::default();
        deltas.insert(
            (1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")),
            HostDelta::default(),
        );
        let joined = join_by_circuit(&snap, &deltas, resolve_known, no_slots);
        let histogram = &joined["circuit-a"].dns_histogram;
        assert_eq!(histogram.len(), LATENCY_BUCKETS);
        assert_eq!(histogram[0], 3, "1 ms, 9.999 ms and 5 ms share bin 0");
        assert_eq!(histogram[1], 1, "10 ms opens bin 1");
        assert_eq!(histogram[2], 1, "25 ms lands in bin 2");
        assert_eq!(
            histogram[LATENCY_BUCKETS - 1],
            1,
            "500 ms clamps into the last bin"
        );
        assert_eq!(histogram.iter().sum::<u64>(), latencies_us.len() as u64);
    }

    #[test]
    fn resolver_median_keeps_the_exact_sample_value() {
        // No nanos round trip and no fallible narrowing: the median IS one of
        // the u32 samples, even at the type's top end.
        let stats = dns_resolver_stats(&[dns_sample(u32::MAX, "8.8.8.8")]);
        assert_eq!(stats.len(), 1, "a resolver row is never dropped");
        assert_eq!(stats[0].median_us, u32::MAX);
    }

    #[test]
    fn dns_resolvers_cap_at_ten_most_sampled_with_deterministic_ties() {
        // Twelve resolvers with one sample each, plus three extra samples for
        // the highest address: the cap keeps ten, most samples first.
        let mut samples: Vec<DnsSample> = (1..=12u8)
            .map(|last| dns_sample(5_000, &format!("10.0.0.{last}")))
            .collect();
        for _ in 0..3 {
            samples.push(dns_sample(5_000, "10.0.0.12"));
        }
        let stats = dns_resolver_stats(&samples);
        assert_eq!(stats.len(), DNS_RESOLVER_LIMIT);
        assert_eq!(stats[0].resolver_ip, resolver_v4(12));
        assert_eq!(stats[0].samples, 4);
        // Ties break by resolver IP ascending: 10.0.0.1 .. 10.0.0.9 fill the rest.
        assert_eq!(stats[1].resolver_ip, resolver_v4(1));
        assert_eq!(stats[9].resolver_ip, resolver_v4(9));
    }

    #[test]
    fn network_dns_summary_is_the_union_across_circuits() {
        let mut a1 = row(1, "192.0.2.10", 0, 0, 0, 0);
        a1.dns_samples_us = vec![dns_sample(10_000, "8.8.8.8"), dns_sample(30_000, "8.8.8.8")];
        let mut a2 = row(1, "192.0.2.11", 0, 0, 0, 0);
        a2.dns_samples_us = vec![dns_sample(40_000, "1.1.1.1")];
        let mut b = row(2, "198.51.100.5", 0, 0, 0, 0);
        b.dns_samples_us = vec![dns_sample(50_000, "8.8.8.8")];
        let snap = snapshot(1_000, vec![a1, a2, b]);

        let summary = network_dns_summary(&snap.hosts);
        assert_eq!(summary.samples, 4, "the union of both circuits");
        assert_eq!(summary.histogram.len(), LATENCY_BUCKETS);
        assert_eq!(summary.histogram.iter().sum::<u64>(), 4);
        // Latencies {10, 30, 40, 50} ms: exact upper median = 40 ms.
        assert_eq!(summary.p50_ms, Some(40.0));
        // Histogram rank p90 of 4 samples is rank 4 -> the 50-60 ms bucket.
        assert_eq!(summary.p90_ms, Some(50.0));
        assert_eq!(summary.resolvers.len(), 2);
        assert_eq!(summary.resolvers[0].resolver_ip, resolver("8.8.8.8"));
        assert_eq!(summary.resolvers[0].samples, 3);
        assert_eq!(summary.resolvers[1].samples, 1);
    }

    #[test]
    fn network_dns_summary_without_samples_stays_empty() {
        let snap = snapshot(1_000, vec![row(1, "192.0.2.10", 100, 100, 0, 10)]);
        let summary = network_dns_summary(&snap.hosts);
        assert_eq!(summary, NetworkDnsSummary::default());
        assert_eq!(summary.samples, 0);
        assert_eq!(summary.p50_ms, None);
        assert_eq!(summary.p90_ms, None);
        assert!(summary.histogram.is_empty());
        assert!(summary.resolvers.is_empty());
    }

    /// `insight-g24`: the per-protocol UDP/ICMP SENT counters difference into
    /// per-direction rates over the same window, and `join_by_circuit` SUMS them
    /// across a circuit's host rows — each circuit keeping only its own hosts.
    /// The fixture leaves `sent_packets` at zero, so a split derived from the
    /// all-protocol total (instead of its own wire counters) would read 0.
    #[test]
    fn protocol_splits_difference_and_sum_across_a_circuits_hosts() {
        let mut host_a = row(1, "192.0.2.10", 1_000, 500, 0, 0);
        host_a.udp_sent_packets_down = 100;
        host_a.udp_sent_packets_up = 40;
        host_a.icmp_sent_packets_down = 10;
        host_a.icmp_sent_packets_up = 4;
        let mut host_b = row(1, "192.0.2.11", 1_000, 500, 0, 0);
        host_b.udp_sent_packets_down = 50;
        host_b.udp_sent_packets_up = 20;
        host_b.icmp_sent_packets_down = 5;
        host_b.icmp_sent_packets_up = 2;
        let mut other_circuit = row(2, "198.51.100.5", 1_000, 500, 0, 0);
        other_circuit.udp_sent_packets_down = 999;
        let snap1 = snapshot(1_000, vec![host_a, host_b, other_circuit]);
        let (first_poll, seeds) = difference(&FxHashMap::default(), 0, &snap1);
        assert!(first_poll.is_empty(), "no split rate on first sight");

        let mut host_a = row(1, "192.0.2.10", 2_000, 1_000, 0, 0);
        host_a.udp_sent_packets_down = 300;
        host_a.udp_sent_packets_up = 90;
        host_a.icmp_sent_packets_down = 30;
        host_a.icmp_sent_packets_up = 14;
        let mut host_b = row(1, "192.0.2.11", 2_000, 1_000, 0, 0);
        host_b.udp_sent_packets_down = 150;
        host_b.udp_sent_packets_up = 40;
        host_b.icmp_sent_packets_down = 15;
        host_b.icmp_sent_packets_up = 6;
        let mut other_circuit = row(2, "198.51.100.5", 2_000, 1_000, 0, 0);
        other_circuit.udp_sent_packets_down = 1_999;
        let snap2 = snapshot(2_000, vec![host_a, host_b, other_circuit]);
        let (deltas, _) = difference(&seeds, snap1.captured_at_millis, &snap2);

        let a = deltas
            .get(&(1, "192.0.2.10".parse::<IpAddr>().expect("test invariant")))
            .expect("host a rate after seed");
        assert_eq!(
            a.udp_packets_per_second,
            DownUpOrder { down: 200, up: 50 },
            "host a: the UDP wire counters difference into pps"
        );
        assert_eq!(
            a.icmp_packets_per_second,
            DownUpOrder { down: 20, up: 10 },
            "host a: the ICMP wire counters difference into pps"
        );
        assert_eq!(
            a.sent_packets_per_second,
            DownUpOrder::zeroed(),
            "the fixture's all-protocol total is zero: the split is not derived from it"
        );

        let joined = join_by_circuit(&snap2, &deltas, resolve_known, no_slots);
        let circuit_a = &joined["circuit-a"];
        assert_eq!(
            circuit_a.udp_packets_per_second,
            DownUpOrder { down: 300, up: 70 },
            "circuit-a sums BOTH its hosts' UDP rates"
        );
        assert_eq!(
            circuit_a.icmp_packets_per_second,
            DownUpOrder { down: 30, up: 14 },
            "circuit-a sums BOTH its hosts' ICMP rates"
        );
        assert_eq!(
            joined["circuit-b"].udp_packets_per_second,
            DownUpOrder { down: 1_000, up: 0 },
            "circuit-b carries only its own host (no leak across circuits)"
        );
    }
}
