//! Transport-only P4 row projections for the wire v3 ingest.
//!
//! These builders read the already-published bridge data (Impact summary, DNS
//! summary / circuit rows, bulk qdisc row refs) and produce the P4a–c wire
//! rows. They never change the UI or tracker outputs: the data is
//! transport-to-ingestor only and the server validates, counts and discards it.
//!
//! Absence is preserved. A latency scalar that has no measurement is `None`,
//! never a zero row or a sentinel zero, and an unsampled DNS scope emits no row.

use crate::bridge_analytics::impact_tracker::ImpactSummaryData;
use crate::bridge_analytics::translate::{DnsResolverStat, NetworkDnsSummary};
use crate::bridge_analytics::{BridgeStatsSnapshot, impact_summary_snapshot};
use crate::lts2_sys::control_channel::{WireProtocolSnapshot, wire_protocol_snapshot};
use crate::lts2_sys::protocol_v3::{
    CakeTin, Direction, DnsLatency, DnsResolver, DnsScope, ImpactCongestion, ImpactKpi, ImpactQoo,
    ImpactStormguard, ImpactTin, WIRE_VERSION_V3,
};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use std::time::{Duration, Instant};
use tracing::warn;

/// Minimum elapsed time between P4 transport-only emissions.
const P4_EMIT_INTERVAL: Duration = Duration::from_secs(60);

/// Monotonic cadence stamp for the P4 transport-only emission. Starts unset so
/// the first eligible fresh poll emits immediately.
static LAST_P4_EMIT: Lazy<Mutex<Option<Instant>>> = Lazy::new(|| Mutex::new(None));

/// True when the connection negotiated protocol v3, which enables every
/// populated family without per-family negotiation.
fn p4_emission_allowed(snapshot: WireProtocolSnapshot) -> bool {
    snapshot.protocol == Some(WIRE_VERSION_V3)
}

/// True when the 60 s P4 cadence is due at `now`; `None` is a cold, first-due
/// emitter.
fn p4_cadence_due(last_emit: Option<Instant>, now: Instant) -> bool {
    last_emit.is_none_or(|previous| now.saturating_duration_since(previous) >= P4_EMIT_INTERVAL)
}

/// Emit P4a–c rows when protocol v3 is negotiated and the 60 s cadence is due.
///
/// Gates run in cost order before any row is built: submission/license gate,
/// negotiation gate (protocol v3 alone), freshness gate (stale polls emit
/// nothing), then the cadence gate. A poll that passes all gates advances the
/// cadence stamp even when a family has no rows, and each populated family is
/// sent independently with no per-family gate.
pub(crate) fn maybe_emit_p4(
    now_unix_secs: u64,
    snapshot: &BridgeStatsSnapshot,
    qdisc_rows: &[(String, analytics_ipc::QdiscDetailRow)],
    availability: ImpactAvailability,
) {
    if !crate::lts2_sys::can_submit_long_term_stats() {
        return;
    }
    let negotiation = wire_protocol_snapshot();
    if !p4_emission_allowed(negotiation) {
        return;
    }
    let summary = impact_summary_snapshot();
    if snapshot.stale || summary.stale {
        return;
    }
    {
        let mut last = LAST_P4_EMIT.lock();
        if !p4_cadence_due(*last, Instant::now()) {
            return;
        }
        *last = Some(Instant::now());
    }

    let row = impact_kpi_row(now_unix_secs, &summary, &snapshot.dns, availability);
    if let Err(error) = crate::lts2_sys::impact_kpi(std::slice::from_ref(&row)) {
        warn!("Error sending impact_kpi row to LTS2: {error:?}");
    }
    let rows = dns_latency_rows(now_unix_secs, snapshot);
    if !rows.is_empty()
        && let Err(error) = crate::lts2_sys::dns_latency(&rows)
    {
        warn!("Error sending dns_latency rows to LTS2: {error:?}");
    }
    let rows = cake_tin_rows(now_unix_secs, qdisc_rows);
    if !rows.is_empty()
        && let Err(error) = crate::lts2_sys::cake_tin(&rows)
    {
        warn!("Error sending cake_tin rows to LTS2: {error:?}");
    }
}

/// Which optional Impact inputs were actually available on this tick. The
/// summary carries UI-sentinel defaults for absent inputs, so availability is
/// passed in from the fold rather than inferred from zero counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ImpactAvailability {
    pub qoo: bool,
    pub acm: bool,
    pub stormguard: bool,
}

/// A latency scalar from a source that uses `0.0` for "no measurement". Keep
/// real measured values and drop the sentinel.
fn positive_f32(value: f32) -> Option<f32> {
    (value.is_finite() && value > 0.0).then_some(value)
}

/// A microsecond/nanosecond latency from a source that uses `0` for "no
/// measurement".
fn nonzero_u32(value: u32) -> Option<u32> {
    (value != 0).then_some(value)
}

fn resolver_rows(resolvers: &[DnsResolverStat]) -> Vec<DnsResolver> {
    resolvers
        .iter()
        .map(|resolver| DnsResolver {
            resolver_ip: resolver.resolver_ip,
            samples: resolver.samples,
            median_us: resolver.median_us,
        })
        .collect()
}

/// P4a: the 60 s fleet Impact/KPI row.
///
/// `summary` is the published Impact fold; `dns` is the poll's network DNS
/// summary (its `Option` latencies replace the summary's UI sentinel zeros).
/// QoO, congestion attribution and StormGuard are present only when their
/// input existed on this tick.
pub(crate) fn impact_kpi_row(
    now_unix_secs: u64,
    summary: &ImpactSummaryData,
    dns: &NetworkDnsSummary,
    availability: ImpactAvailability,
) -> ImpactKpi {
    ImpactKpi {
        timestamp: now_unix_secs,
        observe_mode: summary.observe_mode,
        stale: summary.stale,
        monitored_circuits: summary.monitored_circuits,
        active_flows: summary.active_flows,
        throughput_down_bps: summary.throughput_down_bps,
        throughput_up_bps: summary.throughput_up_bps,
        fleet_rtt_p50_ms: positive_f32(summary.fleet_rtt_p50_ms),
        fleet_rtt_p90_ms: positive_f32(summary.fleet_rtt_p90_ms),
        dns_p50_ms: dns.p50_ms.map(|value| value as f32),
        dns_p90_ms: dns.p90_ms.map(|value| value as f32),
        cake_sojourn_p50_us: nonzero_u32(summary.cake_sojourn_p50_us),
        cake_sojourn_p95_us: nonzero_u32(summary.cake_sojourn_p95_us),
        voice_sojourn_p95_us: nonzero_u32(summary.voice_sojourn_p95_us),
        video_sojourn_p95_us: nonzero_u32(summary.video_sojourn_p95_us),
        voice_video_sojourn_p95_us: nonzero_u32(summary.voice_video_sojourn_p95_us),
        cake_active_circuits_now: summary.cake_active_circuits_now,
        cake_paced_circuits_24h: summary.cake_paced_circuits_24h,
        total_protected_circuits_24h: summary.total_protected_circuits_24h,
        ecn_marks_per_sec: summary.ecn_marks_per_sec,
        codel_drops_per_sec: summary.codel_drops_per_sec,
        overflow_drops_per_sec: summary.overflow_drops_per_sec,
        ecn_marks_24h: summary.ecn_marks_24h,
        codel_drops_24h: summary.codel_drops_24h,
        overflow_drops_24h: summary.overflow_drops_24h,
        zero_loss_ecn_pct_24h: summary.zero_loss_ecn_pct_24h,
        overflow_free_pct_24h: summary.overflow_free_pct_24h,
        tins: summary
            .tins
            .iter()
            .map(|tin| ImpactTin {
                tin_key: tin.tin_key.clone(),
                bytes_per_sec: tin.bytes_per_sec,
                traffic_share_pct: tin.traffic_share_pct,
                sojourn_p50_us: nonzero_u32(tin.sojourn_p50_us),
                sojourn_p95_us: nonzero_u32(tin.sojourn_p95_us),
                backlog_bytes: tin.backlog_bytes,
                active_circuits: tin.active_circuits,
            })
            .collect(),
        qoo: availability.qoo.then_some(ImpactQoo {
            excellent: summary.qoo.excellent,
            good: summary.qoo.good,
            fair: summary.qoo.fair,
            poor: summary.qoo.poor,
            unscored: summary.qoo.unscored,
            scored_total: summary.qoo.scored_total,
            healthy_pct: summary.qoo.healthy_pct,
            busy_circuits_now: summary.qoo.busy_circuits_now,
            busy_healthy_now: summary.qoo.busy_healthy_now,
            busy_circuits_24h: summary.qoo.busy_circuits_24h,
            busy_healthy_24h: summary.qoo.busy_healthy_24h,
            busy_healthy_pct_24h: summary.qoo.busy_healthy_pct_24h,
        }),
        congestion_attribution: availability.acm.then_some(ImpactCongestion {
            local_wifi: summary.congestion_attribution.local_wifi,
            shared_ap: summary.congestion_attribution.shared_ap,
            plan_limit: summary.congestion_attribution.plan_limit,
            healthy: summary.congestion_attribution.healthy,
            ambiguous: summary.congestion_attribution.ambiguous,
            unclassified: summary.congestion_attribution.unclassified,
        }),
        stormguard: availability.stormguard.then_some(ImpactStormguard {
            enabled: summary.stormguard.enabled,
            monitored_sites: summary.stormguard.monitored_sites,
            clamped_sites_now: summary.stormguard.clamped_sites_now,
            interventions_24h: summary.stormguard.interventions_24h,
        }),
        history_uptime_secs: summary.history_uptime_secs,
    }
}

/// P4b: DNS latency rows for the scopes this tick can project.
///
/// The network scope is the poll's pooled network DNS summary (it includes
/// unresolved hosts, so it need not equal the sum of circuit scopes). Circuit
/// scopes come from the joined circuit rows and are omitted when unsampled.
/// Site scopes require per-site raw-sample pools that are not retained by the
/// current poll snapshot, so they are absent rather than approximated.
pub(crate) fn dns_latency_rows(
    now_unix_secs: u64,
    snapshot: &BridgeStatsSnapshot,
) -> Vec<DnsLatency> {
    let mut rows = Vec::new();
    let network = &snapshot.dns;
    if network.samples > 0 && !network.histogram.is_empty() {
        rows.push(DnsLatency {
            timestamp: now_unix_secs,
            scope: DnsScope::Network,
            samples: network.samples,
            p50_ms: network.p50_ms,
            p90_ms: network.p90_ms,
            histogram: network.histogram.clone(),
            resolvers: resolver_rows(&network.resolvers),
        });
    }

    let mut circuits: Vec<(&str, &crate::bridge_analytics::translate::CircuitLiveRow)> = snapshot
        .by_circuit_id
        .iter()
        .map(|(circuit_id, row)| (circuit_id.as_str(), row))
        .collect();
    circuits.sort_unstable_by_key(|(circuit_id, _)| *circuit_id);
    for (circuit_id, row) in circuits {
        if row.dns_histogram.is_empty() {
            continue;
        }
        let samples: u64 = row.dns_histogram.iter().sum();
        if samples == 0 {
            continue;
        }
        rows.push(DnsLatency {
            timestamp: now_unix_secs,
            scope: DnsScope::Circuit(lqos_utils::hash_to_i64(circuit_id)),
            samples,
            p50_ms: row
                .dns_current_p50_nanos
                .map(|nanos| nanos as f64 / 1_000_000.0),
            p90_ms: lqos_utils::rtt::histogram_p90_ms(&row.dns_histogram),
            histogram: row.dns_histogram.clone(),
            resolvers: resolver_rows(&row.dns_resolvers),
        });
    }
    rows
}

/// P4c: per-circuit, per-direction, per-tin CAKE rows from the bulk qdisc row
/// refs the Impact fold already fetched.
///
/// The current IPC exposes `sent_bytes`, `backlog_bytes` and `sojourn_p99_ns`
/// only. `sojourn_p50_ns`, drops, marks and the flow gauges stay `None` rather
/// than being substituted from a direction total or a legacy placeholder.
pub(crate) fn cake_tin_rows(
    now_unix_secs: u64,
    qdisc_rows: &[(String, analytics_ipc::QdiscDetailRow)],
) -> Vec<CakeTin> {
    let mut sorted: Vec<&(String, analytics_ipc::QdiscDetailRow)> = qdisc_rows.iter().collect();
    sorted.sort_by(|left, right| left.0.cmp(&right.0));
    let mut rows = Vec::new();
    for (circuit_id, qdisc) in sorted {
        let circuit_hash = lqos_utils::hash_to_i64(circuit_id);
        for (direction, direction_row) in [
            (Direction::Download, &qdisc.download),
            (Direction::Upload, &qdisc.upload),
        ] {
            for (index, tin) in direction_row.tins.iter().take(4).enumerate() {
                let Ok(tin_index) = u8::try_from(index) else {
                    continue;
                };
                rows.push(CakeTin {
                    timestamp: now_unix_secs,
                    circuit_hash,
                    direction,
                    tin_index,
                    sent_bytes: tin.sent_bytes,
                    backlog_bytes: tin.backlog_bytes,
                    sojourn_p50_ns: None,
                    sojourn_p99_ns: (tin.sojourn_p99_ns != 0).then_some(tin.sojourn_p99_ns),
                    drops: None,
                    marks: None,
                    sparse_flows: None,
                    bulk_flows: None,
                    unresponsive_flows: None,
                });
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_analytics::impact_tracker::{
        ImpactCongestionAttribution, ImpactQooDistribution, ImpactStormguardSummary, ImpactTinSummary,
    };
    use crate::bridge_analytics::translate::CircuitLiveRow;
    use analytics_ipc::{QdiscDetailRow, QdiscDirectionRow, QdiscTinRow};

    fn summary() -> ImpactSummaryData {
        ImpactSummaryData {
            observe_mode: false,
            stale: false,
            monitored_circuits: 4,
            active_flows: 12,
            throughput_down_bps: 250_000_000,
            throughput_up_bps: 40_000_000,
            fleet_rtt_p50_ms: 8.5,
            fleet_rtt_p90_ms: 17.25,
            dns_p50_ms: 0.0,
            dns_p90_ms: 0.0,
            cake_sojourn_p50_us: 450,
            cake_sojourn_p95_us: 1_800,
            voice_sojourn_p95_us: 900,
            video_sojourn_p95_us: 1_200,
            voice_video_sojourn_p95_us: 1_500,
            cake_active_circuits_now: 3,
            cake_paced_circuits_24h: 2,
            total_protected_circuits_24h: 5,
            ecn_marks_per_sec: 40,
            codel_drops_per_sec: 3,
            overflow_drops_per_sec: 1,
            ecn_marks_24h: 1_200,
            codel_drops_24h: 90,
            overflow_drops_24h: 30,
            zero_loss_ecn_pct_24h: Some(97.5),
            overflow_free_pct_24h: Some(99.0),
            tins: vec![ImpactTinSummary {
                tin_key: "voice".to_string(),
                bytes_per_sec: 100_000_000,
                traffic_share_pct: 25.0,
                sojourn_p50_us: 0,
                sojourn_p95_us: 900,
                backlog_bytes: 1_500,
                active_circuits: 2,
            }],
            qoo: ImpactQooDistribution {
                excellent: 2,
                good: 1,
                poor: 1,
                scored_total: 4,
                healthy_pct: Some(75.0),
                busy_circuits_now: 1,
                busy_healthy_now: 1,
                busy_circuits_24h: 2,
                busy_healthy_24h: 2,
                busy_healthy_pct_24h: Some(100.0),
                ..Default::default()
            },
            congestion_attribution: ImpactCongestionAttribution {
                local_wifi: 1,
                plan_limit: 2,
                healthy: 1,
                ..Default::default()
            },
            stormguard: ImpactStormguardSummary {
                enabled: true,
                monitored_sites: 2,
                clamped_sites_now: 1,
                interventions_24h: 4,
            },
            history_uptime_secs: 3_600,
            ..Default::default()
        }
    }

    fn dns_summary(histogram: Vec<u64>, samples: u64) -> NetworkDnsSummary {
        NetworkDnsSummary {
            histogram,
            samples,
            p50_ms: Some(5.0),
            p90_ms: Some(10.0),
            resolvers: vec![DnsResolverStat {
                resolver_ip: "8.8.8.8".parse().expect("valid resolver IP"),
                samples,
                median_us: 5_000,
            }],
        }
    }

    #[test]
    fn p4_emission_gate_requires_protocol_v3_only() {
        assert!(p4_emission_allowed(WireProtocolSnapshot {
            protocol: Some(3)
        }));
        assert!(!p4_emission_allowed(WireProtocolSnapshot {
            protocol: Some(2)
        }));
        assert!(!p4_emission_allowed(WireProtocolSnapshot::FRESH));
        assert!(!p4_emission_allowed(WireProtocolSnapshot {
            protocol: Some(4)
        }));
    }

    #[test]
    fn p4_cadence_is_cold_first_due_then_sixty_seconds_and_resets() {
        let t0 = Instant::now();
        assert!(p4_cadence_due(None, t0), "cold emitter is first-due");
        assert!(!p4_cadence_due(Some(t0), t0 + Duration::from_secs(59)));
        assert!(p4_cadence_due(Some(t0), t0 + Duration::from_secs(60)));
        // Clearing the stamp resets the cadence, so the next poll is due.
        assert!(p4_cadence_due(None, t0 + Duration::from_secs(60)));
    }

    #[test]
    fn impact_row_preserves_availability_and_omits_sentinel_zeros() {
        let mut histogram = vec![0u64; 50];
        histogram[0] = 4;
        let dns = dns_summary(histogram, 4);
        let row = impact_kpi_row(
            1_700_000_000,
            &summary(),
            &dns,
            ImpactAvailability {
                qoo: true,
                acm: false,
                stormguard: true,
            },
        );
        assert_eq!(row.timestamp, 1_700_000_000);
        assert_eq!(row.fleet_rtt_p50_ms, Some(8.5));
        assert_eq!(row.dns_p50_ms, Some(5.0), "DNS presence comes from the poll");
        assert_eq!(row.cake_sojourn_p50_us, Some(450));
        assert_eq!(row.congestion_attribution, None, "ACM absent on this tick");
        assert!(row.qoo.is_some());
        assert!(row.stormguard.is_some());
        assert_eq!(row.tins.len(), 1);
        assert_eq!(
            row.tins[0].sojourn_p50_us, None,
            "a zero sojourn is absent, never a measured zero"
        );
        assert_eq!(row.tins[0].sojourn_p95_us, Some(900));
    }

    #[test]
    fn impact_row_keeps_counters_and_drops_absent_latencies() {
        let mut summary = summary();
        summary.fleet_rtt_p50_ms = 0.0;
        summary.fleet_rtt_p90_ms = 0.0;
        summary.cake_sojourn_p50_us = 0;
        summary.cake_sojourn_p95_us = 0;
        let row = impact_kpi_row(
            1_700_000_000,
            &summary,
            &NetworkDnsSummary::default(),
            ImpactAvailability::default(),
        );
        assert_eq!(row.fleet_rtt_p50_ms, None);
        assert_eq!(row.fleet_rtt_p90_ms, None);
        assert_eq!(row.dns_p50_ms, None, "unsampled DNS is absent");
        assert_eq!(row.cake_sojourn_p50_us, None);
        assert_eq!(row.qoo, None);
        assert_eq!(row.congestion_attribution, None);
        assert_eq!(row.stormguard, None);
        assert_eq!(row.throughput_down_bps, 250_000_000);
        assert_eq!(row.monitored_circuits, 4);
    }

    #[test]
    fn dns_rows_cover_network_and_only_sampled_circuits() {
        let mut histogram = vec![0u64; 50];
        histogram[0] = 3;
        let mut snapshot = BridgeStatsSnapshot {
            dns: dns_summary(histogram.clone(), 3),
            ..Default::default()
        };
        snapshot.by_circuit_id.insert(
            "circuit-a".to_string(),
            CircuitLiveRow {
                dns_current_p50_nanos: Some(12_000_000),
                dns_histogram: histogram.clone(),
                dns_resolvers: vec![DnsResolverStat {
                    resolver_ip: "1.1.1.1".parse().expect("valid resolver IP"),
                    samples: 3,
                    median_us: 12_000,
                }],
                ..Default::default()
            },
        );
        snapshot.by_circuit_id.insert(
            "circuit-b".to_string(),
            CircuitLiveRow {
                dns_current_p50_nanos: None,
                dns_histogram: Vec::new(),
                dns_resolvers: Vec::new(),
                ..Default::default()
            },
        );
        let rows = dns_latency_rows(1_700_000_500, &snapshot);
        assert_eq!(rows.len(), 2, "network plus one sampled circuit");
        assert_eq!(rows[0].scope, DnsScope::Network);
        assert_eq!(rows[0].samples, 3);
        assert_eq!(rows[1].scope, DnsScope::Circuit(lqos_utils::hash_to_i64("circuit-a")));
        assert_eq!(rows[1].samples, 3);
        assert_eq!(rows[1].p50_ms, Some(12.0));
        assert_eq!(rows[1].resolvers.len(), 1);
    }

    #[test]
    fn cake_rows_use_only_available_tin_fields_and_both_directions() {
        let tin = |sent: u64, backlog: u64, p99: u64| QdiscTinRow {
            sent_bytes: sent,
            backlog_bytes: backlog,
            sojourn_p99_ns: p99,
            ..Default::default()
        };
        let qdisc = QdiscDetailRow {
            slot_id: 1,
            download: QdiscDirectionRow {
                tins: vec![tin(100, 10, 0), tin(0, 0, 5_000)],
                ..Default::default()
            },
            upload: QdiscDirectionRow {
                tins: vec![tin(50, 2, 1_000)],
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = cake_tin_rows(1_700_000_600, &[("circuit-a".to_string(), qdisc)]);
        assert_eq!(rows.len(), 3, "two download tins plus one upload tin");
        let hash = lqos_utils::hash_to_i64("circuit-a");
        assert_eq!(rows[0].circuit_hash, hash);
        assert_eq!(rows[0].direction, Direction::Download);
        assert_eq!(rows[0].tin_index, 0);
        assert_eq!(rows[0].sent_bytes, 100);
        assert_eq!(rows[0].backlog_bytes, 10);
        assert_eq!(rows[0].sojourn_p99_ns, None, "zero p99 is absent");
        assert_eq!(rows[1].tin_index, 1);
        assert_eq!(rows[1].sojourn_p99_ns, Some(5_000));
        assert_eq!(rows[1].sojourn_p50_ns, None);
        assert_eq!(rows[1].drops, None);
        assert_eq!(rows[1].marks, None);
        assert_eq!(rows[2].direction, Direction::Upload);
        assert_eq!(rows[2].sent_bytes, 50);
    }
}
