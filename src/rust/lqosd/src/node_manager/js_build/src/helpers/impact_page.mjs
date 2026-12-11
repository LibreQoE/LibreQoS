// Pure data normalization, formatting, QoO distribution, DiffServ4 tin view-model,
// congestion attribution, and uPlot series builders for the Impact page.

import {formatAcmBps} from "../circuit_acm.mjs";
import {formatDeltaMs} from "./virtual_lanes_page.mjs";

export function normalizeImpactSummary(data) {
    const qoo = data?.qoo ?? {};
    const attr = data?.congestion_attribution ?? {};
    const sg = data?.stormguard ?? {};
    const eth = data?.ethernet_caps ?? {};
    const peak = data?.peak_comparison ?? null;

    return {
        observeMode: Boolean(data?.observe_mode),
        stale: Boolean(data?.stale),
        monitoredCircuits: Number(data?.monitored_circuits ?? 0),
        activeFlows: Number(data?.active_flows ?? 0),
        throughputDownBps: Number(data?.throughput_down_bps ?? 0),
        throughputUpBps: Number(data?.throughput_up_bps ?? 0),
        fleetRttP50Ms: Number(data?.fleet_rtt_p50_ms ?? 0),
        fleetRttP90Ms: Number(data?.fleet_rtt_p90_ms ?? 0),
        dnsP50Ms: Number(data?.dns_p50_ms ?? 0),
        dnsP90Ms: Number(data?.dns_p90_ms ?? 0),
        cakeSojournP50Us: Number(data?.cake_sojourn_p50_us ?? 0),
        cakeSojournP95Us: Number(data?.cake_sojourn_p95_us ?? 0),
        voiceSojournP95Us: Number(data?.voice_sojourn_p95_us ?? 0),
        videoSojournP95Us: Number(data?.video_sojourn_p95_us ?? 0),
        voiceVideoSojournP95Us: Number(data?.voice_video_sojourn_p95_us ?? 0),
        cakeActiveCircuitsNow: Number(data?.cake_active_circuits_now ?? 0),
        cakePacedCircuits24h: Number(data?.cake_paced_circuits_24h ?? 0),
        totalProtectedCircuits24h: Number(data?.total_protected_circuits_24h ?? 0),
        ecnMarksPerSec: Number(data?.ecn_marks_per_sec ?? 0),
        codelDropsPerSec: Number(data?.codel_drops_per_sec ?? 0),
        overflowDropsPerSec: Number(data?.overflow_drops_per_sec ?? 0),
        ecnMarks24h: Number(data?.ecn_marks_24h ?? 0),
        codelDrops24h: Number(data?.codel_drops_24h ?? 0),
        overflowDrops24h: Number(data?.overflow_drops_24h ?? 0),
        zeroLossEcnPct24h:
            data?.zero_loss_ecn_pct_24h === null || data?.zero_loss_ecn_pct_24h === undefined
                ? null
                : Number(data.zero_loss_ecn_pct_24h),
        overflowFreePct24h:
            data?.overflow_free_pct_24h === null || data?.overflow_free_pct_24h === undefined
                ? null
                : Number(data.overflow_free_pct_24h),
        tins: Array.isArray(data?.tins) ? data.tins : [],
        qoo: {
            excellent: Number(qoo.excellent ?? 0),
            good: Number(qoo.good ?? 0),
            fair: Number(qoo.fair ?? 0),
            poor: Number(qoo.poor ?? 0),
            unscored: Number(qoo.unscored ?? 0),
            scoredTotal: Number(qoo.scored_total ?? 0),
            healthyPct:
                qoo.healthy_pct === null || qoo.healthy_pct === undefined
                    ? null
                    : Number(qoo.healthy_pct),
            busyCircuitsNow: Number(qoo.busy_circuits_now ?? 0),
            busyHealthyNow: Number(qoo.busy_healthy_now ?? 0),
            busyCircuits24h: Number(qoo.busy_circuits_24h ?? 0),
            busyHealthy24h: Number(qoo.busy_healthy_24h ?? 0),
            busyHealthyPct24h:
                qoo.busy_healthy_pct_24h === null || qoo.busy_healthy_pct_24h === undefined
                    ? null
                    : Number(qoo.busy_healthy_pct_24h),
        },
        attribution: {
            localWifi: Number(attr.local_wifi ?? 0),
            sharedAp: Number(attr.shared_ap ?? 0),
            planLimit: Number(attr.plan_limit ?? 0),
            healthy: Number(attr.healthy ?? 0),
            ambiguous: Number(attr.ambiguous ?? 0),
            unclassified: Number(attr.unclassified ?? 0),
        },
        vlActiveNow: Number(data?.virtual_lanes_active_now ?? 0),
        vlTotalNow: Number(data?.virtual_lanes_total_now ?? data?.virtual_lanes_active_now ?? 0),
        vlEnabled: Boolean(data?.virtual_lanes_enabled),
        vlUnique24h: Number(data?.virtual_lanes_unique_24h ?? 0),
        vlEpisodes24h: Number(data?.virtual_lanes_episodes_24h ?? 0),
        vlReductionPct:
            data?.virtual_lanes_latency_reduction_pct === null ||
            data?.virtual_lanes_latency_reduction_pct === undefined
                ? null
                : Number(data.virtual_lanes_latency_reduction_pct),
        vlPreservedPlanBps: Number(data?.virtual_lanes_preserved_plan_bps ?? 0),
        stormguard: {
            enabled: Boolean(sg.enabled),
            monitoredSites: Number(sg.monitored_sites ?? 0),
            clampedSitesNow: Number(sg.clamped_sites_now ?? 0),
            interventions24h: Number(sg.interventions_24h ?? 0),
        },
        ethernetCaps: {
            totalCapped: Number(eth.total_capped ?? 0),
            circuitsCapped: Number(eth.circuits_capped ?? 0),
            nodesCapped: Number(eth.nodes_capped ?? 0),
            tenMCount: Number(eth.ten_m_count ?? 0),
            hundredMCount: Number(eth.hundred_m_count ?? 0),
            preventedOverdriveDownMbps: Number(eth.prevented_overdrive_down_mbps ?? 0),
        },
        peakComparison: peak
            ? {
                peakWindowStartUnix: Number(peak.peak_window_start_unix ?? 0),
                peakThroughputBps: Number(peak.peak_throughput_bps ?? 0),
                peakRttP90Ms: Number(peak.peak_rtt_p90_ms ?? 0),
                peakSojournP95Ms: Number(peak.peak_sojourn_p95_ms ?? 0),
                idleRttP90Ms: Number(peak.idle_rtt_p90_ms ?? 0),
                idleSojournP95Ms: Number(peak.idle_sojourn_p95_ms ?? 0),
                peakVsIdleRttDeltaMs: Number(peak.peak_vs_idle_rtt_delta_ms ?? 0),
            }
            : null,
        historyUptimeSecs: Number(data?.history_uptime_secs ?? 0),
        topSubscribers: Array.isArray(data?.top_subscribers) ? data.top_subscribers : [],
    };
}

/** Compact count formatter (e.g. `14.2M`, `8.4K`, `520`). */
export function formatCompactCount(n) {
    const val = Number(n ?? 0);
    if (!Number.isFinite(val) || val <= 0) return "0";
    if (val >= 1_000_000_000) return `${(val / 1_000_000_000).toFixed(2)}B`;
    if (val >= 1_000_000) return `${(val / 1_000_000).toFixed(1)}M`;
    if (val >= 10_000) return `${(val / 1_000).toFixed(1)}K`;
    if (val >= 1_000) return `${(val / 1_000).toFixed(2)}K`;
    return String(Math.round(val));
}

/** Computes 100%-stacked segment widths for the QoO health bar. */
export function computeQooBarSegments(qoo) {
    const total = Number(qoo?.scoredTotal ?? 0);
    if (total <= 0) {
        return { excPct: 0, goodPct: 0, fairPct: 0, poorPct: 0 };
    }
    return {
        excPct: Number(((qoo.excellent / total) * 100).toFixed(1)),
        goodPct: Number(((qoo.good / total) * 100).toFixed(1)),
        fairPct: Number(((qoo.fair / total) * 100).toFixed(1)),
        poorPct: Number(((qoo.poor / total) * 100).toFixed(1)),
    };
}

/** Filters the Top Subscribers Protected table rows by search and layer filter. */
export function filterImpactSubscribers(rows, filters = {}) {
    const search = String(filters.search || "").trim().toLowerCase();
    const layer = String(filters.layer || "").trim();

    return (rows || []).filter((row) => {
        if (layer === "vl" && !row.vl_active) return false;
        if (layer === "cake" && Number(row.ecn_marks_per_sec ?? 0) + Number(row.codel_drops_per_sec ?? 0) <= 0) {
            return false;
        }
        if (layer === "eth" && !row.ethernet_capped) return false;
        if (search) {
            const hay = `${row.circuit_name || ""} ${row.circuit_id || ""} ${row.parent_node || ""}`.toLowerCase();
            if (!hay.includes(search)) return false;
        }
        return true;
    });
}

/**
 * Converts `ImpactHistory.points` into uPlot columnar arrays:
 * `[timestampsSec, totalThroughputMbps, rttP50Ms, rttP90Ms, sojournMs]`.
 * Prefers smooth fleet median CAKE queue delay (`cake_sojourn_p50_ms`) and falls
 * back to `cake_sojourn_p95_ms` for older payloads.
 */
export function buildImpactHistorySeries(points) {
    const ts = [];
    const mbps = [];
    const p50 = [];
    const p90 = [];
    const soj = [];

    for (const pt of points || []) {
        const tSec = Number(pt?.unix_secs ?? 0);
        if (!Number.isFinite(tSec) || tSec <= 0) continue;
        const down = Number(pt?.throughput_down_bps ?? 0);
        const up = Number(pt?.throughput_up_bps ?? 0);
        const r50 = Number(pt?.rtt_p50_ms ?? 0);
        const r90 = Number(pt?.rtt_p90_ms ?? 0);
        const s50 = Number(pt?.cake_sojourn_p50_ms ?? 0);
        const s95 = Number(pt?.cake_sojourn_p95_ms ?? 0);
        const sVal = s50 > 0 ? s50 : s95;

        ts.push(tSec);
        mbps.push(Number(((down + up) / 1_000_000).toFixed(1)));
        p50.push(r50 > 0 ? Number(r50.toFixed(1)) : null);
        p90.push(r90 > 0 ? Number(r90.toFixed(1)) : null);
        soj.push(sVal > 0 ? Number(sVal.toFixed(2)) : null);
    }

    return [ts, mbps, p50, p90, soj];
}

function medianPositive(values) {
    const clean = values.filter((v) => Number.isFinite(v) && v > 0).sort((a, b) => a - b);
    if (clean.length === 0) return 0;
    return clean[Math.floor((clean.length - 1) / 2)];
}

/**
 * Computes window-scoped aggregates from `ImpactHistory.points` so KPI cards
 * and the chart takeaway stay aligned with the selected `15m` / `1h` / `24h` window.
 */
export function summarizeImpactHistoryWindow(points, windowMins = 15) {
    const bucketSecs = Number(windowMins) <= 15 ? 10 : 60;
    let peakThroughputBps = 0;
    let ecnTotal = 0;
    let codelTotal = 0;
    let overflowTotal = 0;
    const rttP50s = [];
    const sojourns = [];

    for (const pt of points || []) {
        const tSec = Number(pt?.unix_secs ?? 0);
        if (!Number.isFinite(tSec) || tSec <= 0) continue;
        const totalBps = Number(pt?.throughput_down_bps ?? 0) + Number(pt?.throughput_up_bps ?? 0);
        if (totalBps > peakThroughputBps) peakThroughputBps = totalBps;
        rttP50s.push(Number(pt?.rtt_p50_ms ?? 0));
        const s50 = Number(pt?.cake_sojourn_p50_ms ?? 0);
        const s95 = Number(pt?.cake_sojourn_p95_ms ?? 0);
        sojourns.push(s50 > 0 ? s50 : s95);
        ecnTotal += Number(pt?.ecn_marks_per_sec ?? 0) * bucketSecs;
        codelTotal += Number(pt?.codel_drops_per_sec ?? 0) * bucketSecs;
        overflowTotal += Number(pt?.overflow_drops_per_sec ?? 0) * bucketSecs;
    }

    const totalAqm = ecnTotal + codelTotal + overflowTotal;
    return {
        pointCount: (points || []).filter((pt) => Number(pt?.unix_secs ?? 0) > 0).length,
        peakThroughputBps,
        medianRttP50Ms: medianPositive(rttP50s),
        medianSojournMs: medianPositive(sojourns),
        ecnTotal: Math.round(ecnTotal),
        codelTotal: Math.round(codelTotal),
        overflowTotal: Math.round(overflowTotal),
        zeroLossEcnPct: totalAqm > 0 ? (ecnTotal / totalAqm) * 100 : null,
    };
}

/**
 * Returns the integer speedup factor (`Best Effort p95 / Voice p95`) when Voice
 * is at least 2x lower latency than Best Effort, or `null` otherwise.
 */
export function computeVoiceSpeedupRatio(tins) {
    if (!Array.isArray(tins)) return null;
    const voice = tins.find((x) => x?.tin_key === "voice");
    const be = tins.find((x) => x?.tin_key === "best_effort");
    const vUs = Number(voice?.sojourn_p95_us ?? 0);
    const beUs = Number(be?.sojourn_p95_us ?? 0);
    if (vUs <= 0 || beUs <= 0) return null;
    const ratio = Math.round(beUs / vUs);
    return ratio >= 2 ? ratio : null;
}

/** Returns the Bootstrap badge tone (`success` / `warning` / `danger`) per DiffServ4 tin. */
export function tinSojournTone(tinKey, sojournUs) {
    const us = Number(sojournUs ?? 0);
    if (tinKey === "voice") {
        return us < 10_000 ? "success" : us < 25_000 ? "warning" : "danger";
    }
    if (tinKey === "video") {
        return us < 20_000 ? "success" : us < 45_000 ? "warning" : "danger";
    }
    return us < 35_000 ? "success" : us < 75_000 ? "warning" : "danger";
}

/** Formats the Ethernet Caps tier breakdown (e.g. `14 × 100M, 1 × 10M`) without raw huge Mbps totals. */
export function formatEthernetCapBreakdown(ethCaps) {
    const parts = [];
    const h = Number(ethCaps?.hundredMCount ?? 0);
    const t = Number(ethCaps?.tenMCount ?? 0);
    if (h > 0) parts.push(`${h} × 100M`);
    if (t > 0) parts.push(`${t} × 10M`);
    return parts.join(", ");
}

/** Builds structured rows for the "Where Congestion Lives" tab. */
export function buildAttributionRows(attr) {
    const items = [
        { key: "healthy", count: Number(attr?.healthy ?? 0), tone: "success" },
        { key: "local_wifi", count: Number(attr?.localWifi ?? 0), tone: "warning" },
        { key: "plan_limit", count: Number(attr?.planLimit ?? 0), tone: "info" },
        { key: "shared_ap", count: Number(attr?.sharedAp ?? 0), tone: "danger" },
        { key: "ambiguous", count: Number(attr?.ambiguous ?? 0), tone: "secondary" },
        { key: "unclassified", count: Number(attr?.unclassified ?? 0), tone: "secondary" },
    ];
    const total = items.reduce((acc, x) => acc + x.count, 0);
    return items.map((item) => ({
        ...item,
        pct: total > 0 ? Number(((item.count / total) * 100).toFixed(1)) : 0,
    }));
}

export { formatAcmBps, formatDeltaMs };
