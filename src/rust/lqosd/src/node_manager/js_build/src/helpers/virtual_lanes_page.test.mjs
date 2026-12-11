import assert from "node:assert/strict";
import test from "node:test";

import {
    acmLaneStateChipClass,
    buildHistoryChartSeries,
    buildIdleExplainerSvg,
    computeLaneStateBreakdown,
    computeTopAffectedAps,
    computeTopLatencyWins,
    extractUniqueParents,
    filterAndSortActiveLanes,
    formatDeltaMs,
    formatLaneDuration,
    formatLatencyImpactDisplay,
    formatSearchPlanSpeed,
    laneAttentionLabel,
    laneAttentionReason,
    laneDeltaSavedUs,
    lanePlanRatioPct,
    normalizeVirtualLanesSummary,
} from "./virtual_lanes_page.mjs";

function makeFakeElement(tag) {
    return {
        tagName: tag.toUpperCase(),
        className: "",
        textContent: "",
        attrs: {},
        children: [],
        setAttribute(k, v) {
            this.attrs[k] = String(v);
        },
        appendChild(child) {
            this.children.push(child);
            return child;
        },
    };
}

function makeFakeDoc() {
    return {
        createElement: (tag) => makeFakeElement(tag),
        createElementNS: (_ns, tag) => makeFakeElement(tag),
    };
}

const translate = (key, vars) => {
    if (!vars) return key;
    return `${key}:${JSON.stringify(vars)}`;
};

test("normalizeVirtualLanesSummary handles empty/null payloads honestly", () => {
    const summary = normalizeVirtualLanesSummary(null);
    assert.equal(summary.enabled, false);
    assert.equal(summary.globalDefaultEnabled, false);
    assert.equal(summary.overridesOptIn, 0);
    assert.equal(summary.overridesExclude, 0);
    assert.deepEqual(summary.activeLanes, []);
    assert.equal(summary.impact.latencyReductionPct, null);
    assert.equal(summary.impact.uniqueCircuits24h, 0);
});

test("computeLaneStateBreakdown orders and counts active states", () => {
    const lanes = [
        { lane: { state: "probe" } },
        { lane: { state: "hold" } },
        { lane: { state: "hold" } },
        { lane: { state: "drain" } },
    ];
    const breakdown = computeLaneStateBreakdown(lanes);
    assert.deepEqual(
        breakdown.map((b) => [b.state, b.count]),
        [
            ["hold", 2],
            ["probe", 1],
            ["drain", 1],
        ],
    );
});

test("computeTopLatencyWins ranks by measured entry-to-current ΔRTT reduction", () => {
    const lanes = [
        {
            circuit_id: "c-low",
            circuit_name: "Low Win",
            entry_peak_delta_us: 30_000,
            lane: { delta_rtt_us: 25_000, member_flows: 2 },
        },
        {
            circuit_id: "c-big",
            circuit_name: "Big Win",
            entry_peak_delta_us: 140_000,
            lane: { delta_rtt_us: 18_000, member_flows: 5 },
        },
        {
            circuit_id: "c-mid",
            circuit_name: "Mid Win",
            entry_peak_delta_us: 80_000,
            lane: { delta_rtt_us: 20_000, member_flows: 3 },
        },
    ];
    assert.equal(laneDeltaSavedUs(lanes[1]), 122_000);
    const top = computeTopLatencyWins(lanes, 2);
    assert.equal(top.length, 2);
    assert.equal(top[0].item.circuit_id, "c-big");
    assert.equal(top[0].savedUs, 122_000);
    assert.equal(top[1].item.circuit_id, "c-mid");
});

test("filterAndSortActiveLanes filters by search, state, and parent AP", () => {
    const lanes = [
        {
            circuit_id: "c1",
            circuit_name: "Alice Home",
            parent_node: "AP-North",
            entry_peak_delta_us: 90_000,
            lane: { state: "hold", delta_rtt_us: 15_000, lane_rate_bps: 20_000_000, member_flows: 4 },
        },
        {
            circuit_id: "c2",
            circuit_name: "Bob Farm",
            parent_node: "AP-South",
            entry_peak_delta_us: 50_000,
            lane: { state: "probe", delta_rtt_us: 25_000, lane_rate_bps: 12_000_000, member_flows: 8 },
        },
    ];

    assert.deepEqual(extractUniqueParents(lanes), ["AP-North", "AP-South"]);

    const byParent = filterAndSortActiveLanes(lanes, { parent: "AP-South" });
    assert.equal(byParent.length, 1);
    assert.equal(byParent[0].circuit_id, "c2");

    const bySearch = filterAndSortActiveLanes(lanes, { search: "alice" });
    assert.equal(bySearch.length, 1);
    assert.equal(bySearch[0].circuit_id, "c1");

    const byRate = filterAndSortActiveLanes(lanes, { sortBy: "rate_asc" });
    assert.equal(byRate[0].circuit_id, "c2");
});

test("buildHistoryChartSeries converts µs to ms and breaks latency lines when idle", () => {
    const series = buildHistoryChartSeries([
        { unix_secs: 1700000000, active_lanes_max: 0, median_entry_delta_us: 0, median_current_delta_us: 0 },
        { unix_secs: 1700000060, active_lanes_max: 5, median_entry_delta_us: 82_500, median_current_delta_us: 14_200 },
    ]);
    assert.deepEqual(series[0], [1700000000, 1700000060]);
    assert.deepEqual(series[1], [0, 5]);
    assert.deepEqual(series[2], [null, 82.5]);
    assert.deepEqual(series[3], [null, 14.2]);
});

test("formatLatencyImpactDisplay and lanePlanRatioPct handle idle vs active reductions", () => {
    const idle = formatLatencyImpactDisplay({ medianEntryDeltaUs: 0, medianCurrentDeltaUs: 0, latencyReductionPct: null }, 0, translate);
    assert.equal(idle.headline, "—");
    assert.equal(idle.hasReduction, false);

    const active = formatLatencyImpactDisplay(
        { medianEntryDeltaUs: 100_000, medianCurrentDeltaUs: 20_000, latencyReductionPct: 80 },
        4,
        translate,
    );
    assert.equal(active.headline, "−80%");
    assert.equal(active.hasReduction, true);
    assert.equal(active.entryBarPct, 100);
    assert.equal(active.currentBarPct, 20);

    assert.equal(lanePlanRatioPct(25_000_000, 100_000_000), 25);
    assert.equal(lanePlanRatioPct(0, 100_000_000), 0);

    assert.equal(formatDeltaMs(0), "0.0 ms");
    assert.equal(formatDeltaMs(909), "0.9 ms");
    assert.equal(formatDeltaMs(144_800), "144.8 ms");
    assert.equal(normalizeVirtualLanesSummary({ monitored_circuits: 716 }).monitoredCircuits, 716);
});

test("buildIdleExplainerSvg constructs dual-lane SVG visual with translated labels", () => {
    const doc = makeFakeDoc();
    const wrap = buildIdleExplainerSvg(doc, translate);
    assert.equal(wrap.className, "lqos-vl-explainer-wrap");
    assert.equal(wrap.children.length, 2);
    assert.equal(wrap.children[0].tagName, "SVG");
    assert.equal(wrap.children[1].textContent, "virtual_lanes.explainer.takeaway");
});

test("flagged lanes pin to top of Active Lanes and are excluded from Top Latency Wins", () => {
    const lanes = [
        {
            circuit_id: "c-healthy",
            circuit_name: "Healthy Wi-Fi",
            parent_node: "AP-1",
            entry_peak_delta_us: 120_000,
            active_secs: 900,
            overflow_drops: 0,
            lane: { state: "hold", delta_rtt_us: 10_000, lane_rate_bps: 25_000_000, member_flows: 3 },
        },
        {
            circuit_id: "c-flagged",
            circuit_name: "Commercial NAT",
            parent_node: "AP-1",
            entry_peak_delta_us: 200_000,
            active_secs: 3_600,
            overflow_drops: 500,
            attention_reason: "overflow_drops",
            lane: { state: "hold", delta_rtt_us: 40_000, lane_rate_bps: 21_000_000, member_flows: 12 },
        },
    ];

    assert.equal(laneAttentionReason(lanes[0]), null);
    assert.equal(laneAttentionReason(lanes[1]), "overflow_drops");
    assert.equal(laneAttentionLabel("overflow_drops", translate), "virtual_lanes.attention.overflow_drops");
    assert.equal(laneAttentionLabel("low_ratio", translate), "virtual_lanes.attention.low_ratio");
    assert.equal(laneAttentionLabel("long_pinned", translate), "virtual_lanes.attention.long_pinned");

    // Flagged lane must NOT appear in Top Latency Wins despite higher raw entry->now delta.
    const wins = computeTopLatencyWins(lanes, 5);
    assert.equal(wins.length, 1);
    assert.equal(wins[0].item.circuit_id, "c-healthy");

    // Flagged lane must pin to the top of Active Lanes regardless of sort mode.
    const sorted = filterAndSortActiveLanes(lanes, { sortBy: "circuit_asc" });
    assert.equal(sorted[0].circuit_id, "c-flagged");
    assert.equal(sorted[1].circuit_id, "c-healthy");

    assert.equal(normalizeVirtualLanesSummary({ flagged_lanes_now: 2 }).flaggedLanesNow, 2);
    assert.equal(formatLaneDuration(42), "42s");
    assert.equal(formatLaneDuration(725), "12m 05s");
    assert.equal(formatLaneDuration(3_720), "1h 02m");
    assert.equal(formatSearchPlanSpeed(1000, 1000), "1000 / 1000 Mbps");
    assert.equal(formatSearchPlanSpeed(100.5, 20), "100.5 / 20 Mbps");
    assert.equal(formatSearchPlanSpeed(null, null), "");
});

test("computeTopAffectedAps aggregates lanes by AP and acmLaneStateChipClass maps subtle chips", () => {
    const lanes = [
        {
            circuit_id: "c1",
            parent_node: "AP-Alpha",
            entry_peak_delta_us: 120_000,
            lane: { state: "hold", delta_rtt_us: 20_000 },
        },
        {
            circuit_id: "c2",
            parent_node: "AP-Alpha",
            entry_peak_delta_us: 90_000,
            attention_reason: "overflow_drops",
            lane: { state: "probe", delta_rtt_us: 10_000 },
        },
        {
            circuit_id: "c3",
            parent_node: "AP-Beta",
            entry_peak_delta_us: 60_000,
            lane: { state: "drain", delta_rtt_us: 10_000 },
        },
    ];
    const aps = computeTopAffectedAps(lanes, 5);
    assert.equal(aps.length, 2);
    assert.equal(aps[0].parent, "AP-Alpha");
    assert.equal(aps[0].count, 2);
    assert.equal(aps[0].flaggedCount, 1);
    assert.equal(aps[0].barPct, 100);
    assert.equal(aps[0].medianSavedUs, 80_000);
    assert.equal(aps[1].parent, "AP-Beta");
    assert.equal(aps[1].count, 1);
    assert.equal(aps[1].barPct, 50);

    assert.equal(acmLaneStateChipClass("hold"), "lqos-chip--success");
    assert.equal(acmLaneStateChipClass("probe"), "lqos-chip--info");
    assert.equal(acmLaneStateChipClass("drain"), "lqos-chip--amber");
    assert.equal(acmLaneStateChipClass("blind_hold"), "lqos-chip--warning");
    assert.equal(acmLaneStateChipClass("entry"), "lqos-chip--neutral");
});
