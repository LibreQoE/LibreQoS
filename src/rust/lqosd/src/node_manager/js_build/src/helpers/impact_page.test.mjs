import assert from "node:assert/strict";
import test from "node:test";

import {
    buildAttributionRows,
    buildImpactHistorySeries,
    computeQooBarSegments,
    computeVoiceSpeedupRatio,
    filterImpactSubscribers,
    formatCompactCount,
    formatEthernetCapBreakdown,
    normalizeImpactSummary,
    summarizeImpactHistoryWindow,
    tinSojournTone,
} from "./impact_page.mjs";

test("normalizeImpactSummary safely defaults missing payload fields", () => {
    const out = normalizeImpactSummary({});
    assert.equal(out.observeMode, false);
    assert.equal(out.monitoredCircuits, 0);
    assert.equal(out.zeroLossEcnPct24h, null);
    assert.equal(out.qoo.busyHealthyPct24h, null);
    assert.equal(out.vlReductionPct, null);
    assert.equal(out.peakComparison, null);
    assert.deepEqual(out.tins, []);
    assert.deepEqual(out.topSubscribers, []);
});

test("normalizeImpactSummary maps populated payload cleanly", () => {
    const out = normalizeImpactSummary({
        observe_mode: false,
        monitored_circuits: 512,
        throughput_down_bps: 1_250_000_000,
        cake_sojourn_p50_us: 1_800,
        cake_sojourn_p95_us: 6_400,
        zero_loss_ecn_pct_24h: 82.5,
        virtual_lanes_latency_reduction_pct: 61.4,
        qoo: {
            excellent: 320,
            good: 100,
            fair: 30,
            poor: 10,
            unscored: 52,
            scored_total: 460,
            healthy_pct: 91.3,
            busy_circuits_24h: 120,
            busy_healthy_24h: 112,
            busy_healthy_pct_24h: 93.3,
        },
        stormguard: {
            enabled: true,
            monitored_sites: 18,
            clamped_sites_now: 2,
            interventions_24h: 14,
        },
        ethernet_caps: {
            total_capped: 7,
            prevented_overdrive_down_mbps: 1400,
        },
        peak_comparison: {
            peak_window_start_unix: 1700000000,
            peak_throughput_bps: 2_500_000_000,
            peak_rtt_p90_ms: 28.4,
            idle_rtt_p90_ms: 25.1,
            peak_vs_idle_rtt_delta_ms: 3.3,
        },
    });
    assert.equal(out.monitoredCircuits, 512);
    assert.equal(out.zeroLossEcnPct24h, 82.5);
    assert.equal(out.qoo.busyHealthyPct24h, 93.3);
    assert.equal(out.vlReductionPct, 61.4);
    assert.equal(out.stormguard.interventions24h, 14);
    assert.equal(out.ethernetCaps.preventedOverdriveDownMbps, 1400);
    assert.equal(out.peakComparison.peakVsIdleRttDeltaMs, 3.3);
});

test("formatCompactCount scales counts cleanly", () => {
    assert.equal(formatCompactCount(0), "0");
    assert.equal(formatCompactCount(450), "450");
    assert.equal(formatCompactCount(1_250), "1.25K");
    assert.equal(formatCompactCount(42_500), "42.5K");
    assert.equal(formatCompactCount(14_200_000), "14.2M");
    assert.equal(formatCompactCount(2_340_000_000), "2.34B");
});

test("computeQooBarSegments computes percentages and handles empty", () => {
    assert.deepEqual(computeQooBarSegments({ scoredTotal: 0 }), {
        excPct: 0,
        goodPct: 0,
        fairPct: 0,
        poorPct: 0,
    });
    assert.deepEqual(
        computeQooBarSegments({
            excellent: 50,
            good: 25,
            fair: 15,
            poor: 10,
            scoredTotal: 100,
        }),
        { excPct: 50, goodPct: 25, fairPct: 15, poorPct: 10 },
    );
});

test("filterImpactSubscribers filters by search query and protection layer", () => {
    const rows = [
        {
            circuit_id: "c1",
            circuit_name: "Alice Smith",
            parent_node: "North-AP1",
            vl_active: true,
            ecn_marks_per_sec: 12,
            codel_drops_per_sec: 0,
            ethernet_capped: false,
        },
        {
            circuit_id: "c2",
            circuit_name: "Bob Motel",
            parent_node: "South-AP2",
            vl_active: false,
            ecn_marks_per_sec: 0,
            codel_drops_per_sec: 4,
            ethernet_capped: true,
        },
    ];
    assert.equal(filterImpactSubscribers(rows, { search: "alice" }).length, 1);
    assert.equal(filterImpactSubscribers(rows, { search: "south-ap2" }).length, 1);
    assert.equal(filterImpactSubscribers(rows, { layer: "vl" }).length, 1);
    assert.equal(filterImpactSubscribers(rows, { layer: "eth" }).length, 1);
    assert.equal(filterImpactSubscribers(rows, { layer: "cake" }).length, 2);
});

test("buildImpactHistorySeries produces aligned uPlot arrays and filters zero timestamps", () => {
    const [ts, mbps, p50, p90, soj] = buildImpactHistorySeries([
        { unix_secs: 0, throughput_down_bps: 100_000_000 },
        {
            unix_secs: 1700000060,
            throughput_down_bps: 800_000_000,
            throughput_up_bps: 200_000_000,
            rtt_p50_ms: 14.2,
            rtt_p90_ms: 24.8,
            cake_sojourn_p95_ms: 3.15,
        },
        {
            unix_secs: 1700000120,
            throughput_down_bps: 500_000_000,
            throughput_up_bps: 0,
            rtt_p50_ms: 0,
            rtt_p90_ms: 0,
            cake_sojourn_p95_ms: 0,
        },
    ]);
    assert.deepEqual(ts, [1700000060, 1700000120]);
    assert.deepEqual(mbps, [1000, 500]);
    assert.deepEqual(p50, [14.2, null]);
    assert.deepEqual(p90, [24.8, null]);
    assert.deepEqual(soj, [3.15, null]);
});

test("buildAttributionRows computes share percentages across all 6 domains", () => {
    const rows = buildAttributionRows({
        healthy: 60,
        localWifi: 20,
        planLimit: 10,
        sharedAp: 5,
        ambiguous: 3,
        unclassified: 2,
    });
    assert.equal(rows.length, 6);
    assert.equal(rows[0].key, "healthy");
    assert.equal(rows[0].pct, 60);
    assert.equal(rows[1].key, "local_wifi");
    assert.equal(rows[1].pct, 20);
});

test("summarizeImpactHistoryWindow aggregates 15m and 1h window totals accurately", () => {
    const summary15 = summarizeImpactHistoryWindow([
        {
            unix_secs: 1700000010,
            throughput_down_bps: 1_500_000_000,
            throughput_up_bps: 200_000_000,
            rtt_p50_ms: 20.0,
            cake_sojourn_p50_ms: 8.5,
            ecn_marks_per_sec: 30,
            codel_drops_per_sec: 10,
            overflow_drops_per_sec: 0,
        },
        {
            unix_secs: 1700000020,
            throughput_down_bps: 2_200_000_000,
            throughput_up_bps: 300_000_000,
            rtt_p50_ms: 22.0,
            cake_sojourn_p50_ms: 10.5,
            ecn_marks_per_sec: 40,
            codel_drops_per_sec: 20,
            overflow_drops_per_sec: 0,
        },
    ], 15);
    assert.equal(summary15.peakThroughputBps, 2_500_000_000);
    assert.equal(summary15.ecnTotal, 700);
    assert.equal(summary15.codelTotal, 300);
    assert.equal(summary15.overflowTotal, 0);
    assert.equal(summary15.zeroLossEcnPct, 70);
    assert.equal(summary15.medianSojournMs, 8.5);
});

test("computeVoiceSpeedupRatio, tinSojournTone, and formatEthernetCapBreakdown behave predictably", () => {
    assert.equal(
        computeVoiceSpeedupRatio([
            { tin_key: "voice", sojourn_p95_us: 3_100 },
            { tin_key: "best_effort", sojourn_p95_us: 99_200 },
        ]),
        32,
    );
    assert.equal(
        computeVoiceSpeedupRatio([
            { tin_key: "voice", sojourn_p95_us: 5_000 },
            { tin_key: "best_effort", sojourn_p95_us: 6_000 },
        ]),
        null,
    );
    assert.equal(tinSojournTone("voice", 4_200), "success");
    assert.equal(tinSojournTone("video", 25_200), "warning");
    assert.equal(tinSojournTone("video", 50_000), "danger");
    assert.equal(tinSojournTone("best_effort", 30_000), "success");
    assert.equal(tinSojournTone("best_effort", 100_000), "danger");
    assert.equal(
        formatEthernetCapBreakdown({ hundredMCount: 14, tenMCount: 1 }),
        "14 × 100M, 1 × 10M",
    );
    assert.equal(formatEthernetCapBreakdown({ hundredMCount: 0, tenMCount: 0 }), "");
});
