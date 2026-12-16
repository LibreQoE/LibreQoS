// Pure data normalization, ranking, filtering, chart-series transformation, and
// SVG explainer builders for the dedicated Virtual Lanes Node Manager page.

import {
    acmLaneStateBadge,
    acmLaneStateLabel,
    formatAcmBps,
    formatAcmUs,
} from "../circuit_acm.mjs";

const SVG_NS = "http://www.w3.org/2000/svg";

function defaultTranslate(key, vars) {
    if (typeof globalThis.t === "function") {
        return globalThis.t(key, vars);
    }
    return key;
}

// Static literal catalog references so `i18n/extract.mjs --check` tracks every key used here.
function virtualLanesPageHelperKeyRefs() {
    return [
        t("virtual_lanes.explainer.plan_lane"),
        t("virtual_lanes.explainer.plan_sub"),
        t("virtual_lanes.explainer.virtual_lane"),
        t("virtual_lanes.explainer.virtual_sub"),
        t("virtual_lanes.explainer.takeaway"),
        t("virtual_lanes.kpi.latency_saved_ms", { ms: "" }),
        t("virtual_lanes.kpi.latency_measuring"),
        t("virtual_lanes.kpi.latency_idle"),
        t("virtual_lanes.attention.overflow_drops"),
        t("virtual_lanes.attention.low_ratio"),
        t("virtual_lanes.attention.long_pinned"),
    ];
}

export function normalizeVirtualLanesSummary(data) {
    const impact = data?.impact ?? {};
    const reductionRaw = impact?.latency_reduction_pct;
    const latencyReductionPct =
        reductionRaw === null || reductionRaw === undefined || !Number.isFinite(Number(reductionRaw))
            ? null
            : Number(reductionRaw);

    return {
        enabled: Boolean(data?.enabled),
        globalDefaultEnabled: Boolean(data?.global_default_enabled ?? data?.enabled),
        overridesOptIn: Number(data?.overrides_opt_in ?? 0),
        overridesExclude: Number(data?.overrides_exclude ?? 0),
        overridesLoadFailed: Boolean(data?.overrides_load_failed),
        trackedDirs: Number(data?.tracked_dirs ?? 0),
        monitoredCircuits: Number(data?.monitored_circuits ?? 0),
        sharedNodeSignals: Number(data?.shared_node_signals ?? 0),
        flaggedLanesNow: Number(data?.flagged_lanes_now ?? 0),
        activeLanes: Array.isArray(data?.active_lanes) ? data.active_lanes : [],
        sharedNodes: Array.isArray(data?.shared_nodes) ? data.shared_nodes : [],
        impact: {
            medianEntryDeltaUs: Number(impact?.median_entry_delta_us ?? 0),
            medianCurrentDeltaUs: Number(impact?.median_current_delta_us ?? 0),
            latencyReductionPct,
            uniqueCircuits24h: Number(impact?.unique_circuits_24h ?? 0),
            episodes24h: Number(impact?.episodes_24h ?? 0),
            preservedPlanBps: Number(impact?.preserved_plan_bps ?? 0),
            sharedVetoNodes24h: Number(impact?.shared_veto_nodes_24h ?? 0),
            historyUptimeSecs: Number(impact?.history_uptime_secs ?? 0),
        },
    };
}

/** Counts active lanes by state in a stable display order. */
export function computeLaneStateBreakdown(activeLanes) {
    const order = ["hold", "probe", "drain", "entry", "blind_hold", "dissolving"];
    const counts = Object.create(null);
    for (const item of activeLanes || []) {
        const st = String(item?.lane?.state || "entry");
        counts[st] = (counts[st] || 0) + 1;
    }
    return order
        .filter((st) => counts[st] > 0)
        .map((st) => ({
            state: st,
            count: counts[st],
            badgeClass: acmLaneStateBadge(st),
        }));
}

/**
 * Returns the measured ΔRTT reduction in microseconds for one lane row.
 * Always strictly non-negative: `max(0, entry_peak_delta_us - current_delta_us)`.
 */
export function laneDeltaSavedUs(item) {
    const current = Number(item?.lane?.delta_rtt_us ?? 0);
    const entry = Number(item?.entry_peak_delta_us ?? current);
    if (!Number.isFinite(entry) || !Number.isFinite(current) || entry <= current) {
        return 0;
    }
    return entry - current;
}

/**
 * Returns the single-source backend `attention_reason` string if this lane is
 * flagged for operator attention, or `null` otherwise.
 */
export function laneAttentionReason(item) {
    const raw = item?.attention_reason;
    if (typeof raw !== "string") return null;
    const trimmed = raw.trim();
    return trimmed.length > 0 ? trimmed : null;
}

/** Maps a backend `attention_reason` token to its localized short pill label. */
export function laneAttentionLabel(reason, translate = defaultTranslate) {
    if (reason === "overflow_drops") {
        return translate("virtual_lanes.attention.overflow_drops");
    }
    if (reason === "low_ratio") {
        return translate("virtual_lanes.attention.low_ratio");
    }
    if (reason === "long_pinned") {
        return translate("virtual_lanes.attention.long_pinned");
    }
    return reason || "";
}

/** Formats an active lane duration in seconds concisely (e.g. `42s`, `12m 05s`, `1h 14m`). */
export function formatLaneDuration(secs) {
    const value = Number(secs);
    if (!Number.isFinite(value) || value < 0) {
        return "—";
    }
    const total = Math.floor(value);
    if (total < 60) {
        return `${total}s`;
    }
    const mins = Math.floor(total / 60);
    const remSecs = total % 60;
    if (mins < 60) {
        // translatable: false — "m s" is a compact duration format
        return `${mins}m ${String(remSecs).padStart(2, "0")}s`;
    }
    const hours = Math.floor(mins / 60);
    const remMins = mins % 60;
    // translatable: false — "h m" is a compact duration format
    return `${hours}h ${String(remMins).padStart(2, "0")}m`;
}

/** Formats optional plan speeds from search results (e.g. `1000 / 1000 Mbps`). */
export function formatSearchPlanSpeed(downMbps, upMbps) {
    const d = Number(downMbps);
    const u = Number(upMbps);
    const hasD = Number.isFinite(d) && d > 0;
    const hasU = Number.isFinite(u) && u > 0;
    if (!hasD && !hasU) return "";
    const fmt = (v) => (Math.abs(v - Math.round(v)) < 0.05 ? String(Math.round(v)) : v.toFixed(1));
    if (hasD && hasU) return `${fmt(d)} / ${fmt(u)} Mbps`;
    return `${fmt(hasD ? d : u)} Mbps`;
}

/** Returns the subtle tinted `.lqos-chip--*` modifier class for a Virtual Lane state. */
export function acmLaneStateChipClass(state) {
    const key = String(state || "").toLowerCase();
    if (key === "hold") return "lqos-chip--success";
    if (key === "probe") return "lqos-chip--info";
    if (key === "drain") return "lqos-chip--amber";
    if (key === "blind_hold") return "lqos-chip--warning";
    return "lqos-chip--neutral";
}

/**
 * Aggregates currently active lanes by parent AP / site so the Virtual Lanes
 * insight panel surfaces AP-level hotspots instead of duplicating the table.
 */
export function computeTopAffectedAps(activeLanes, limit = 6) {
    if (!Array.isArray(activeLanes) || activeLanes.length === 0) {
        return [];
    }
    const byParent = new Map();
    for (const item of activeLanes) {
        const parent = String(item?.parent_node || "").trim() || "—";
        let bucket = byParent.get(parent);
        if (!bucket) {
            bucket = { parent, count: 0, flaggedCount: 0, savedUsList: [] };
            byParent.set(parent, bucket);
        }
        bucket.count += 1;
        if (laneAttentionReason(item)) {
            bucket.flaggedCount += 1;
        }
        const savedUs = laneDeltaSavedUs(item);
        if (savedUs >= 1000) {
            bucket.savedUsList.push(savedUs);
        }
    }
    const rows = [...byParent.values()].map((b) => {
        b.savedUsList.sort((a, c) => a - c);
        const medianSavedUs = b.savedUsList.length > 0
            ? b.savedUsList[Math.floor((b.savedUsList.length - 1) / 2)]
            : 0;
        return {
            parent: b.parent,
            count: b.count,
            flaggedCount: b.flaggedCount,
            medianSavedUs,
        };
    });
    rows.sort((a, b) => {
        if (b.count !== a.count) return b.count - a.count;
        if (b.medianSavedUs !== a.medianSavedUs) return b.medianSavedUs - a.medianSavedUs;
        return a.parent.localeCompare(b.parent);
    });
    const maxCount = rows[0]?.count ?? 1;
    return rows.slice(0, limit).map((r) => ({
        ...r,
        barPct: Math.max(10, Math.round((r.count / maxCount) * 100)),
    }));
}

/**
 * Selects up to `limit` active non-flagged circuits ordered by measured latency saved
 * (`entry_peak_delta_us - delta_rtt_us`), breaking ties by highest `delta_rtt_us`
 * and then highest `member_flows`.
 */
export function computeTopLatencyWins(activeLanes, limit = 5) {
    if (!Array.isArray(activeLanes) || activeLanes.length === 0) {
        return [];
    }
    return [...activeLanes]
        .filter((item) => !laneAttentionReason(item))
        .map((item) => {
            const currentUs = Number(item?.lane?.delta_rtt_us ?? 0);
            const entryUs = Math.max(currentUs, Number(item?.entry_peak_delta_us ?? currentUs));
            const savedUs = Math.max(0, entryUs - currentUs);
            const savedPct = entryUs > 0 && savedUs > 0 ? (savedUs / entryUs) * 100 : 0;
            return {
                item,
                entryUs,
                currentUs,
                savedUs,
                savedPct,
            };
        })
        .sort((a, b) => {
            if (b.savedUs !== a.savedUs) return b.savedUs - a.savedUs;
            if (b.currentUs !== a.currentUs) return b.currentUs - a.currentUs;
            return Number(b.item?.lane?.member_flows ?? 0) - Number(a.item?.lane?.member_flows ?? 0);
        })
        .slice(0, limit);
}

/** Extracts sorted unique non-empty parent AP / site names from active lanes. */
export function extractUniqueParents(activeLanes) {
    const set = new Set();
    for (const item of activeLanes || []) {
        const parent = String(item?.parent_node || "").trim();
        if (parent) {
            set.add(parent);
        }
    }
    return [...set].sort((a, b) => a.localeCompare(b));
}

/** Filters and sorts active lanes according to toolbar controls. */
export function filterAndSortActiveLanes(activeLanes, filters = {}) {
    const search = String(filters.search || "").trim().toLowerCase();
    const direction = String(filters.direction || "").trim();
    const state = String(filters.state || "").trim();
    const parent = String(filters.parent || "").trim();
    const sortBy = String(filters.sortBy || "saved_desc");

    const filtered = (activeLanes || []).filter((item) => {
        if (direction) {
            const itemDir = String(item?.direction || item?.lane?.direction || "download");
            if (itemDir !== direction) {
                return false;
            }
        }
        if (state && String(item?.lane?.state || "") !== state) {
            return false;
        }
        if (parent && String(item?.parent_node || "").trim() !== parent) {
            return false;
        }
        if (search) {
            const hay = `${item?.circuit_name || ""} ${item?.circuit_id || ""} ${item?.parent_node || ""}`.toLowerCase();
            if (!hay.includes(search)) {
                return false;
            }
        }
        return true;
    });

    filtered.sort((a, b) => {
        // Always pin flagged lanes to the top so operators see them next to 1-click Exclude.
        const flagA = laneAttentionReason(a) ? 1 : 0;
        const flagB = laneAttentionReason(b) ? 1 : 0;
        if (flagB !== flagA) return flagB - flagA;

        if (sortBy === "delta_desc") {
            return Number(b?.lane?.delta_rtt_us ?? 0) - Number(a?.lane?.delta_rtt_us ?? 0);
        }
        if (sortBy === "rate_asc") {
            return Number(a?.lane?.lane_rate_bps ?? 0) - Number(b?.lane?.lane_rate_bps ?? 0);
        }
        if (sortBy === "flows_desc") {
            return Number(b?.lane?.member_flows ?? 0) - Number(a?.lane?.member_flows ?? 0);
        }
        if (sortBy === "circuit_asc") {
            const na = String(a?.circuit_name || a?.circuit_id || "");
            const nb = String(b?.circuit_name || b?.circuit_id || "");
            return na.localeCompare(nb);
        }
        // Default: saved_desc
        const sa = laneDeltaSavedUs(a);
        const sb = laneDeltaSavedUs(b);
        if (sb !== sa) return sb - sa;
        return Number(b?.lane?.delta_rtt_us ?? 0) - Number(a?.lane?.delta_rtt_us ?? 0);
    });

    return filtered;
}

/**
 * Converts `VirtualLanesHistory.points` into uPlot columnar arrays:
 * `[timestampsSec, activeLanesMax, entryPeakDeltaMs, controlledDeltaMs]`.
 * Zero-active points yield `null` for latency series so uPlot breaks cleanly
 * rather than plotting misleading 0 ms lines during idle periods.
 */
export function buildHistoryChartSeries(points) {
    const ts = [];
    const active = [];
    const entryMs = [];
    const currentMs = [];

    for (const pt of points || []) {
        const tSec = Number(pt?.unix_secs ?? 0);
        if (!Number.isFinite(tSec) || tSec <= 0) continue;
        const count = Number(pt?.active_lanes_max ?? 0);
        const entryUs = Number(pt?.median_entry_delta_us ?? 0);
        const curUs = Number(pt?.median_current_delta_us ?? 0);

        ts.push(tSec);
        active.push(count);
        entryMs.push(count > 0 && entryUs > 0 ? Number((entryUs / 1000).toFixed(1)) : null);
        currentMs.push(count > 0 && curUs > 0 ? Number((curUs / 1000).toFixed(1)) : null);
    }

    return [ts, active, entryMs, currentMs];
}

/** Computes lane-to-plan width percentage for the inline rate proportion bar. */
export function lanePlanRatioPct(laneRateBps, planRateBps) {
    const lane = Number(laneRateBps || 0);
    const plan = Number(planRateBps || 0);
    if (!Number.isFinite(lane) || !Number.isFinite(plan) || plan <= 0 || lane <= 0) {
        return 0;
    }
    return Math.max(4, Math.min(100, Math.round((lane / plan) * 100)));
}

/** Formats a ΔRTT microsecond value consistently in milliseconds (e.g. `0.0 ms`, `14.2 ms`). */
export function formatDeltaMs(us) {
    const value = Number(us);
    if (!Number.isFinite(value) || value < 0) {
        return "—";
    }
    return `${(value / 1000).toFixed(1)} ms`;
}

/** Formats a measured latency reduction string for KPI / leaderboard display. */
export function formatLatencyImpactDisplay(impact, activeCount, translate = defaultTranslate) {
    const entryUs = Number(impact?.medianEntryDeltaUs ?? 0);
    const currentUs = Number(impact?.medianCurrentDeltaUs ?? 0);
    const pct = impact?.latencyReductionPct;

    if (activeCount <= 0) {
        return {
            headline: "—",
            deltaText: "",
            entryBarPct: 0,
            currentBarPct: 0,
            caption: translate("virtual_lanes.kpi.latency_idle"),
            hasReduction: false,
        };
    }

    if (pct !== null && Number.isFinite(pct) && pct >= 1 && entryUs > currentUs) {
        const savedUs = entryUs - currentUs;
        const currentRatio = Math.max(8, Math.min(100, Math.round((currentUs / entryUs) * 100)));
        return {
            headline: `−${Math.round(pct)}%`,
            deltaText: `${formatDeltaMs(entryUs)} → ${formatDeltaMs(currentUs)}`,
            entryBarPct: 100,
            currentBarPct: currentRatio,
            caption: translate("virtual_lanes.kpi.latency_saved_ms", {
                ms: formatDeltaMs(savedUs),
            }),
            hasReduction: true,
        };
    }

    return {
        headline: currentUs > 0 ? `+${formatDeltaMs(currentUs)}` : "—",
        deltaText: entryUs > 0 ? `${formatDeltaMs(entryUs)} → ${formatDeltaMs(currentUs)}` : "",
        entryBarPct: entryUs > 0 ? 100 : 0,
        currentBarPct: entryUs > 0 ? 100 : 0,
        caption: translate("virtual_lanes.kpi.latency_measuring"),
        hasReduction: false,
    };
}

function svgEl(doc, tag, attrs = {}) {
    const el = typeof doc.createElementNS === "function"
        ? doc.createElementNS(SVG_NS, tag)
        : doc.createElement(tag);
    if (typeof el.setAttribute === "function") {
        for (const [k, v] of Object.entries(attrs)) {
            el.setAttribute(k, String(v));
        }
    }
    return el;
}

/**
 * Compact dual-lane SVG visual shown in the Insight card when 0 lanes are active
 * so operators immediately see how Plan Lane (cyan) and Virtual Lane (amber) separate traffic.
 */
export function buildIdleExplainerSvg(doc, translate = defaultTranslate) {
    const wrap = doc.createElement("div");
    wrap.className = "lqos-vl-explainer-wrap";

    const svg = svgEl(doc, "svg", {
        viewBox: "0 0 360 170",
        class: "lqos-vl-explainer-svg",
        role: "img",
        "aria-label": translate("virtual_lanes.explainer.plan_lane"),
    });

    const defs = svgEl(doc, "defs");
    const gPlan = svgEl(doc, "linearGradient", { id: "vlExpPlanGrad", x1: "0%", y1: "0%", x2: "100%", y2: "0%" });
    gPlan.appendChild(svgEl(doc, "stop", { offset: "0%", "stop-color": "#38bdf8", "stop-opacity": "0.92" }));
    gPlan.appendChild(svgEl(doc, "stop", { offset: "100%", "stop-color": "#0284c7", "stop-opacity": "0.86" }));
    defs.appendChild(gPlan);

    const gVl = svgEl(doc, "linearGradient", { id: "vlExpAmberGrad", x1: "0%", y1: "0%", x2: "100%", y2: "0%" });
    gVl.appendChild(svgEl(doc, "stop", { offset: "0%", "stop-color": "#38bdf8", "stop-opacity": "0.7" }));
    gVl.appendChild(svgEl(doc, "stop", { offset: "45%", "stop-color": "#f59e0b", "stop-opacity": "0.92" }));
    gVl.appendChild(svgEl(doc, "stop", { offset: "100%", "stop-color": "#fbbf24", "stop-opacity": "0.96" }));
    defs.appendChild(gVl);
    svg.appendChild(defs);

    // Left subscriber rail
    svg.appendChild(svgEl(doc, "rect", {
        x: 16,
        y: 18,
        width: 14,
        height: 134,
        rx: 4,
        fill: "url(#vlExpPlanGrad)",
        stroke: "#7dd3fc",
        "stroke-width": "1",
    }));

    // Top cyan highway — Plan Lane
    // translatable: false — "M 30 24 C 66 24, 72 24, 100 24 L 340 24 L 340 72 L 100 72 C 72 72, 62 84, 30 88 Z" is an SVG path
    svg.appendChild(svgEl(doc, "path", {
        d: "M 30 24 C 66 24, 72 24, 100 24 L 340 24 L 340 72 L 100 72 C 72 72, 62 84, 30 88 Z",
        fill: "url(#vlExpPlanGrad)",
        stroke: "#7dd3fc",
        "stroke-width": "1",
    }));
    const planTitle = svgEl(doc, "text", {
        x: 215,
        y: 44,
        "text-anchor": "middle",
        fill: "#ffffff",
        "font-size": "11.5",
        "font-weight": "600",
    });
    planTitle.textContent = translate("virtual_lanes.explainer.plan_lane");
    svg.appendChild(planTitle);

    const planSub = svgEl(doc, "text", {
        x: 215,
        y: 60,
        "text-anchor": "middle",
        fill: "rgba(255,255,255,0.88)",
        "font-size": "9.5",
    });
    planSub.textContent = translate("virtual_lanes.explainer.plan_sub");
    svg.appendChild(planSub);

    // Curved congested flow strands converging into amber Virtual Lane
    const strands = [104, 122, 140];
    for (const sy of strands) {
        // translatable: false — "M 30 C 82 , 100 124, 148 124" is an SVG Bezier path
        svg.appendChild(svgEl(doc, "path", {
            d: `M 30 ${sy} C 82 ${sy}, 100 124, 148 124`,
            fill: "none",
            stroke: "url(#vlExpAmberGrad)",
            "stroke-width": "2",
            opacity: "0.88",
        }));
    }

    // Bottom amber pipe — Virtual Lane
    svg.appendChild(svgEl(doc, "rect", {
        x: 146,
        y: 112,
        width: 194,
        height: 24,
        rx: 5,
        fill: "url(#vlExpAmberGrad)",
        stroke: "#fcd34d",
        "stroke-width": "1",
    }));
    const vlTitle = svgEl(doc, "text", {
        x: 243,
        y: 128,
        "text-anchor": "middle",
        fill: "#111827",
        "font-size": "10.5",
        "font-weight": "700",
    });
    vlTitle.textContent = translate("virtual_lanes.explainer.virtual_lane");
    svg.appendChild(vlTitle);

    const vlSub = svgEl(doc, "text", {
        x: 243,
        y: 152,
        "text-anchor": "middle",
        fill: "currentColor",
        opacity: "0.78",
        "font-size": "9.5",
    });
    vlSub.textContent = translate("virtual_lanes.explainer.virtual_sub");
    svg.appendChild(vlSub);

    wrap.appendChild(svg);

    const takeaway = doc.createElement("p");
    takeaway.className = "small text-body-secondary mb-0 mt-2";
    takeaway.textContent = translate("virtual_lanes.explainer.takeaway");
    wrap.appendChild(takeaway);

    return wrap;
}

export { acmLaneStateBadge, acmLaneStateLabel, formatAcmBps, formatAcmUs };
