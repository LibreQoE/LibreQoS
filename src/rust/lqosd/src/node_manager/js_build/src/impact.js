// Dedicated Impact ("Shaping Impact") page: live & 24h value storytelling
// for CAKE DiffServ4, Virtual Lanes, StormGuard, Ethernet Caps, and QoO.

import {t} from "./i18n/index.js";
import {get_ws_client, subscribeWS} from "./pubsub/ws";
import {AXIS_FONT, getWaveformTheme, hexToRgba, niceAxisMax} from "./graphs/uplot_common.mjs";
import {
    buildAttributionRows,
    buildImpactHistorySeries,
    computeQooBarSegments,
    computeVoiceSpeedupRatio,
    filterImpactSubscribers,
    formatAcmBps,
    formatCompactCount,
    formatDeltaMs,
    formatEthernetCapBreakdown,
    normalizeImpactSummary,
    summarizeImpactHistoryWindow,
    tinSojournTone,
} from "./helpers/impact_page.mjs";

const wsClient = get_ws_client();

// Static catalog key references for dynamic lookups so `i18n/extract.mjs --check` tracks every key.
function impactCatalogKeyRefs() {
    return [
        t("impact.tin.voice"),
        t("impact.tin.video"),
        t("impact.tin.best_effort"),
        t("impact.tin.bulk"),
        t("impact.qoo.excellent"),
        t("impact.qoo.good"),
        t("impact.qoo.fair"),
        t("impact.qoo.poor"),
        t("impact.qoo.unscored"),
        t("impact.attr.healthy"),
        t("impact.attr.local_wifi"),
        t("impact.attr.plan_limit"),
        t("impact.attr.shared_ap"),
        t("impact.attr.ambiguous"),
        t("impact.attr.unclassified"),
        t("impact.attr.desc.healthy"),
        t("impact.attr.desc.local_wifi"),
        t("impact.attr.desc.plan_limit"),
        t("impact.attr.desc.shared_ap"),
        t("impact.attr.desc.ambiguous"),
        t("impact.attr.desc.unclassified"),
        t("impact.col.subscriber"),
        t("impact.col.parent"),
        t("impact.col.protection"),
        t("impact.col.throughput_plan"),
        t("impact.col.sojourn"),
        t("impact.col.aqm"),
        t("impact.col.vl_saved"),
        t("impact.col.qoo"),
    ];
}

const TIN_LABEL_KEYS = {
    voice: "impact.tin.voice",
    video: "impact.tin.video",
    best_effort: "impact.tin.best_effort",
    bulk: "impact.tin.bulk",
};

const ATTR_LABEL_KEYS = {
    healthy: "impact.attr.healthy",
    local_wifi: "impact.attr.local_wifi",
    plan_limit: "impact.attr.plan_limit",
    shared_ap: "impact.attr.shared_ap",
    ambiguous: "impact.attr.ambiguous",
    unclassified: "impact.attr.unclassified",
};

const ATTR_DESC_KEYS = {
    healthy: "impact.attr.desc.healthy",
    local_wifi: "impact.attr.desc.local_wifi",
    plan_limit: "impact.attr.desc.plan_limit",
    shared_ap: "impact.attr.desc.shared_ap",
    ambiguous: "impact.attr.desc.ambiguous",
    unclassified: "impact.attr.desc.unclassified",
};

let latestSummary = null;
let latestHistoryPoints = [];
let selectedWindowMins = 15;
let historyTimer = null;
let chartInstance = null;
let chartResizeObserver = null;

// 1 Hz visual stability guardrails: Y-axis step-down hysteresis & 5s table re-order throttle.
let heldMbpsAxisMax = 0;
let heldMbpsAxisAt = 0;
let heldMsAxisMax = 0;
let heldMsAxisAt = 0;
let tableHovered = false;
let lastRowOrderAt = 0;
let stableRowOrder = [];

function applyHysteresisMax(rawMax, held, heldAt, nowMs, minFloor) {
    const target = niceAxisMax(Math.max(minFloor, rawMax * 1.15));
    if (target >= held || nowMs - heldAt > 15_000) {
        return { value: target, updatedAt: nowMs };
    }
    return { value: held, updatedAt: heldAt };
}

function formatWindowLabel(mins) {
    if (mins >= 1440) return "24h";
    if (mins >= 60) return "1h";
    return "15m";
}

function formatMsValue(ms) {
    const v = Number(ms);
    if (!Number.isFinite(v) || v <= 0) return "—";
    return `${v.toFixed(1)} ms`;
}

function renderChartTakeaway(summary, points) {
    const subEl = document.getElementById("impactChartSubtitle");
    if (!subEl) return;
    const winStats = summarizeImpactHistoryWindow(points, selectedWindowMins);
    if (winStats.pointCount >= 2 && winStats.peakThroughputBps > 0 && winStats.medianRttP50Ms > 0) {
        const sojMs = winStats.medianSojournMs > 0
            ? formatMsValue(winStats.medianSojournMs)
            : formatDeltaMs(summary?.cakeSojournP50Us ?? 0);
        subEl.textContent = t("impact.chart.takeaway", {
            window: formatWindowLabel(selectedWindowMins),
            peak: formatAcmBps(winStats.peakThroughputBps),
            rtt: formatMsValue(winStats.medianRttP50Ms),
            soj: sojMs,
        });
    } else {
        subEl.textContent = t("impact.chart.subtitle");
    }
}

function renderAqmCard(summary, points) {
    const winLabel = formatWindowLabel(selectedWindowMins);
    const titleEl = document.getElementById("impactKpiAqmTitle");
    if (titleEl) {
        titleEl.textContent = t("impact.kpi.aqm_pacing", { window: winLabel });
    }

    const useHistoryWindow = selectedWindowMins < 1440 && Array.isArray(points) && points.length >= 2;
    let aqmTotal = summary.ecnMarks24h + summary.codelDrops24h;
    let overflowTotal = summary.overflowDrops24h;
    let zeroLossPct = summary.zeroLossEcnPct24h;
    if (useHistoryWindow) {
        const winStats = summarizeImpactHistoryWindow(points, selectedWindowMins);
        aqmTotal = winStats.ecnTotal + winStats.codelTotal;
        overflowTotal = winStats.overflowTotal;
        zeroLossPct = winStats.zeroLossEcnPct;
    }

    const aqmRate = summary.ecnMarksPerSec + summary.codelDropsPerSec;
    const aqmTotalEl = document.getElementById("impactKpiAqmTotal");
    const aqmRateEl = document.getElementById("impactKpiAqmRate");
    const aqmDetailEl = document.getElementById("impactKpiAqmDetail");
    if (aqmTotalEl) {
        aqmTotalEl.textContent = formatCompactCount(aqmTotal);
    }
    if (aqmRateEl) {
        aqmRateEl.textContent = t("impact.kpi.per_sec", {
            rate: formatCompactCount(aqmRate),
        });
    }
    if (aqmDetailEl) {
        if (zeroLossPct !== null) {
            aqmDetailEl.textContent = t("impact.kpi.ecn_zero_loss", {
                pct: Math.round(zeroLossPct),
                overflow: formatCompactCount(overflowTotal),
            });
        } else {
            aqmDetailEl.textContent = t("impact.kpi.aqm_standby");
        }
    }
}

function renderHeaderAndObserve(summary) {
    const modeBadge = document.getElementById("impactModeBadge");
    const modeBadgeText = document.getElementById("impactModeBadgeText");
    const observeBanner = document.getElementById("impactObserveBanner");
    if (modeBadge) {
        if (summary.observeMode) {
            modeBadge.className = "lqos-chip lqos-chip--warning lqos-vl-mode-pill";
            if (modeBadgeText) {
                modeBadgeText.textContent = t("impact.mode.observe");
            } else {
                modeBadge.textContent = t("impact.mode.observe");
            }
        } else {
            modeBadge.className = "lqos-chip lqos-chip--success lqos-vl-mode-pill";
            if (modeBadgeText) {
                modeBadgeText.textContent = t("impact.mode.shaping");
            } else {
                modeBadge.textContent = t("impact.mode.shaping");
            }
        }
    }
    if (observeBanner) {
        observeBanner.classList.toggle("d-none", !summary.observeMode);
    }

    const peakBadge = document.getElementById("impactPeakBadge");
    if (peakBadge) {
        if (summary.peakComparison) {
            const delta = summary.peakComparison.peakVsIdleRttDeltaMs;
            const sign = delta >= 0 ? "+" : "−";
            const deltaText = `${sign}${Math.abs(delta).toFixed(1)} ms`;
            peakBadge.className = "lqos-chip lqos-chip--success";
            peakBadge.classList.remove("d-none");
            peakBadge.textContent = t("impact.peak.badge", {
                delta: deltaText,
            });
        } else {
            peakBadge.classList.add("d-none");
        }
    }
}

function renderKpis(summary) {
    // KPI 1: Subscriber Queues Protected (shaper-owned overflow-free protection)
    const busyPctEl = document.getElementById("impactKpiBusyPct");
    const busySubEl = document.getElementById("impactKpiBusySub");
    const busyDetailEl = document.getElementById("impactKpiBusyDetail");
    if (busyPctEl) {
        if (summary.observeMode) {
            busyPctEl.textContent = t("impact.layer.standby");
            busyPctEl.classList.remove("text-success");
        } else if (summary.overflowFreePct24h !== null) {
            const pct = summary.overflowFreePct24h;
            busyPctEl.textContent = pct >= 99.95 ? "100%" : `${pct.toFixed(1)}%`;
            busyPctEl.classList.toggle("text-success", pct >= 99);
        } else if (summary.totalProtectedCircuits24h > 0) {
            busyPctEl.textContent = "100%";
            busyPctEl.classList.add("text-success");
        } else {
            busyPctEl.textContent = "—";
            busyPctEl.classList.remove("text-success");
        }
    }
    if (busySubEl) {
        if (!summary.observeMode && summary.totalProtectedCircuits24h > 0) {
            busySubEl.textContent = t("impact.kpi.shaped_24h_sub", {
                count: summary.totalProtectedCircuits24h,
            });
        } else if (summary.monitoredCircuits > 0) {
            busySubEl.textContent = t("impact.kpi.monitored_sub", {
                count: summary.monitoredCircuits,
            });
        } else {
            busySubEl.textContent = "";
        }
    }
    if (busyDetailEl) {
        if (summary.observeMode) {
            busyDetailEl.textContent = t("impact.kpi.queues_protected_observe", {
                monitored: summary.monitoredCircuits,
            });
        } else if (summary.vlActiveNow > 0) {
            busyDetailEl.textContent = t("impact.kpi.queues_protected_detail", {
                vl: summary.vlActiveNow,
                monitored: summary.monitoredCircuits,
            });
        } else if (summary.monitoredCircuits > 0) {
            busyDetailEl.textContent = t("impact.kpi.queues_protected_detail_no_vl", {
                monitored: summary.monitoredCircuits,
            });
        } else {
            busyDetailEl.textContent = t("impact.kpi.busy_idle");
        }
    }

    // KPI 2: Queue Delay Controlled
    const sojEl = document.getElementById("impactKpiSojourn");
    const sojP95El = document.getElementById("impactKpiSojournP95");
    const rttLineEl = document.getElementById("impactKpiRttLine");
    if (sojEl) {
        sojEl.textContent = formatDeltaMs(summary.cakeSojournP50Us);
    }
    if (sojP95El) {
        sojP95El.textContent = t("impact.kpi.p95_label", {
            ms: formatDeltaMs(summary.cakeSojournP95Us),
        });
    }
    if (rttLineEl) {
        if (summary.vlReductionPct !== null && summary.vlReductionPct >= 1) {
            rttLineEl.textContent = t("impact.kpi.rtt_with_vl", {
                p50: formatMsValue(summary.fleetRttP50Ms),
                p90: formatMsValue(summary.fleetRttP90Ms),
                vlPct: Math.round(summary.vlReductionPct),
            });
        } else {
            rttLineEl.textContent = t("impact.kpi.rtt_fleet", {
                p50: formatMsValue(summary.fleetRttP50Ms),
                p90: formatMsValue(summary.fleetRttP90Ms),
            });
        }
    }

    // KPI 3: Proactive AQM Pacing (synced to selected 15m / 1h / 24h window)
    renderAqmCard(summary, latestHistoryPoints);

    // KPI 4: Voice & Video Protection (aligned with DiffServ4 Voice p95 + Video p95 + DNS p50)
    const vvEl = document.getElementById("impactKpiVvSojourn");
    const dnsEl = document.getElementById("impactKpiDns");
    const vvDetailEl = document.getElementById("impactKpiVvDetail");
    const voiceUs = summary.voiceSojournP95Us > 0
        ? summary.voiceSojournP95Us
        : summary.voiceVideoSojournP95Us;
    if (vvEl) {
        vvEl.textContent = formatDeltaMs(voiceUs);
        vvEl.classList.toggle("text-success", voiceUs > 0 && voiceUs < 15_000);
    }
    if (dnsEl) {
        if (summary.dnsP50Ms > 0) {
            dnsEl.textContent = t("impact.kpi.dns_p50", { ms: formatMsValue(summary.dnsP50Ms) });
            dnsEl.classList.remove("d-none");
        } else {
            dnsEl.classList.add("d-none");
        }
    }
    if (vvDetailEl) {
        const ratio = computeVoiceSpeedupRatio(summary.tins);
        const videoStr = formatDeltaMs(summary.videoSojournP95Us);
        if (summary.videoSojournP95Us > 0 && ratio !== null) {
            vvDetailEl.textContent = t("impact.kpi.vv_detail_video", {
                video: videoStr,
                ratio,
            });
        } else if (summary.videoSojournP95Us > 0) {
            vvDetailEl.textContent = t("impact.kpi.vv_detail_video_only", {
                video: videoStr,
            });
        } else {
            vvDetailEl.textContent = t("impact.kpi.vv_explain");
        }
    }
}

function renderQooAndTins(summary) {
    const segs = computeQooBarSegments(summary.qoo);
    const setW = (id, pct) => {
        const el = document.getElementById(id);
        if (el) el.style.width = `${pct}%`;
    };
    setW("impactQooExc", segs.excPct);
    setW("impactQooGood", segs.goodPct);
    setW("impactQooFair", segs.fairPct);
    setW("impactQooPoor", segs.poorPct);

    const scoredEl = document.getElementById("impactQooScored");
    if (scoredEl) {
        scoredEl.textContent = t("impact.qoo.scored_summary", {
            scored: summary.qoo.scoredTotal,
            total: summary.monitoredCircuits,
        });
    }

    const legend = document.getElementById("impactQooLegend");
    if (legend) {
        const items = [
            { cls: "lqos-impact-dot--exc", key: "impact.qoo.excellent", count: summary.qoo.excellent },
            { cls: "lqos-impact-dot--good", key: "impact.qoo.good", count: summary.qoo.good },
            { cls: "lqos-impact-dot--fair", key: "impact.qoo.fair", count: summary.qoo.fair },
            { cls: "lqos-impact-dot--poor", key: "impact.qoo.poor", count: summary.qoo.poor },
        ];
        const chips = items.map((item) => {
            const chip = document.createElement("span");
            chip.className = "lqos-impact-qoo-chip";
            const dot = document.createElement("span");
            dot.className = `lqos-vl-dot ${item.cls}`;
            const label = document.createElement("span");
            label.textContent = `${t(item.key)} `;
            const val = document.createElement("strong");
            val.className = "font-monospace";
            val.textContent = String(item.count);
            chip.appendChild(dot);
            chip.appendChild(label);
            chip.appendChild(val);
            return chip;
        });
        if (summary.qoo.unscored > 0) {
            const idle = document.createElement("span");
            idle.className = "lqos-impact-qoo-chip text-body-secondary";
            idle.textContent = `${t("impact.qoo.unscored")} ${summary.qoo.unscored}`;
            chips.push(idle);
        }
        legend.replaceChildren(...chips);
    }

    // DiffServ4 Priority Protection 4-row CSS micro-bar matrix
    const tinsWrap = document.getElementById("impactTinsBody");
    if (tinsWrap) {
        const tins = summary.tins.length > 0
            ? summary.tins
            : [
                { tin_key: "voice", bytes_per_sec: 0, traffic_share_pct: 0, sojourn_p95_us: 0 },
                { tin_key: "video", bytes_per_sec: 0, traffic_share_pct: 0, sojourn_p95_us: 0 },
                { tin_key: "best_effort", bytes_per_sec: 0, traffic_share_pct: 0, sojourn_p95_us: 0 },
                { tin_key: "bulk", bytes_per_sec: 0, traffic_share_pct: 0, sojourn_p95_us: 0 },
            ];
        const rows = tins.map((tin) => {
            const row = document.createElement("div");
            row.className = "lqos-impact-tin-row";

            const top = document.createElement("div");
            top.className = "d-flex align-items-center justify-content-between gap-2 small";
            const name = document.createElement("span");
            name.className = "fw-semibold";
            name.textContent = t(TIN_LABEL_KEYS[tin.tin_key] || "impact.tin.best_effort");

            const meta = document.createElement("span");
            meta.className = "font-monospace text-nowrap";
            const share = `${Number(tin.traffic_share_pct ?? 0).toFixed(1)}% · ${formatAcmBps(tin.bytes_per_sec)} `;
            const shareSpan = document.createElement("span");
            shareSpan.className = "text-body-secondary";
            shareSpan.textContent = share;
            const sojBadge = document.createElement("span");
            const sojUs = Number(tin.sojourn_p95_us ?? 0);
            const tone = tinSojournTone(tin.tin_key, sojUs);
            sojBadge.className = `lqos-chip lqos-chip--${tone === "secondary" ? "neutral" : tone} ms-1`;
            sojBadge.textContent = formatDeltaMs(sojUs);
            meta.appendChild(shareSpan);
            meta.appendChild(sojBadge);

            top.appendChild(name);
            top.appendChild(meta);
            row.appendChild(top);

            const track = document.createElement("div");
            track.className = "lqos-vl-ratio-track mt-1";
            const fill = document.createElement("div");
            fill.className = `lqos-impact-tin-fill lqos-impact-tin-fill--${tin.tin_key}`;
            fill.style.width = `${Math.max(2, Math.min(100, Number(tin.traffic_share_pct ?? 0)))}%`;
            track.appendChild(fill);
            row.appendChild(track);
            return row;
        });
        tinsWrap.replaceChildren(...rows);
    }
}

function renderProtectionLayers(summary) {
    // 1. Ethernet Caps
    const ethBadge = document.getElementById("impactLayerEthBadge");
    const ethMetric = document.getElementById("impactLayerEthMetric");
    const ethSub = document.getElementById("impactLayerEthSub");
    if (ethBadge) {
        ethBadge.textContent = String(summary.ethernetCaps.totalCapped);
        ethBadge.className = summary.ethernetCaps.totalCapped > 0
            ? "lqos-chip lqos-chip--info"
            : "lqos-chip lqos-chip--neutral";
    }
    if (ethMetric) {
        ethMetric.textContent = t("impact.layer.ethernet_caps.metric", {
            count: summary.ethernetCaps.totalCapped,
        });
    }
    if (ethSub) {
        const tierBreakdown = formatEthernetCapBreakdown(summary.ethernetCaps);
        if (tierBreakdown) {
            ethSub.textContent = t("impact.layer.ethernet_caps.sub_tiers", {
                tiers: tierBreakdown,
            });
        } else if (summary.ethernetCaps.preventedOverdriveDownMbps > 0) {
            ethSub.textContent = t("impact.layer.ethernet_caps.sub_active", {
                rate: formatAcmBps(summary.ethernetCaps.preventedOverdriveDownMbps * 1_000_000),
            });
        } else {
            ethSub.textContent = t("impact.layer.ethernet_caps.sub_idle");
        }
        ethSub.title = ethSub.textContent;
    }

    // 2. StormGuard & HTB
    const sgCard = document.getElementById("impactLayerSgCard");
    const sgBadge = document.getElementById("impactLayerSgBadge");
    const sgMetric = document.getElementById("impactLayerSgMetric");
    const sgSub = document.getElementById("impactLayerSgSub");
    if (sgCard) {
        sgCard.classList.toggle("lqos-impact-strip-item--muted", !summary.stormguard.enabled);
    }
    if (sgBadge) {
        if (!summary.stormguard.enabled) {
            sgBadge.className = "lqos-chip lqos-chip--neutral";
            sgBadge.textContent = t("impact.layer.off");
        } else if (summary.stormguard.clampedSitesNow > 0) {
            sgBadge.className = "lqos-chip lqos-chip--warning";
            sgBadge.textContent = t("impact.layer.clamping", { count: summary.stormguard.clampedSitesNow });
        } else {
            sgBadge.className = "lqos-chip lqos-chip--success";
            sgBadge.textContent = t("impact.layer.monitoring");
        }
    }
    if (sgMetric) {
        sgMetric.textContent = summary.stormguard.enabled
            ? t("impact.layer.stormguard.metric", {
                count: summary.stormguard.interventions24h,
            })
            : t("impact.layer.stormguard.disabled_metric");
    }
    if (sgSub) {
        sgSub.textContent = summary.stormguard.enabled
            ? t("impact.layer.stormguard.sub", {
                sites: summary.stormguard.monitoredSites,
                clamped: summary.stormguard.clampedSitesNow,
            })
            : t("impact.layer.stormguard.disabled_sub");
        sgSub.title = sgSub.textContent;
    }

    // 3. CAKE DiffServ4
    const cakeBadge = document.getElementById("impactLayerCakeBadge");
    const cakeMetric = document.getElementById("impactLayerCakeMetric");
    const cakeSub = document.getElementById("impactLayerCakeSub");
    if (cakeBadge) {
        cakeBadge.className = summary.observeMode
            ? "lqos-chip lqos-chip--neutral"
            : "lqos-chip lqos-chip--success";
        cakeBadge.textContent = summary.observeMode
            ? t("impact.layer.standby")
            : t("impact.layer.active_now", { count: summary.cakeActiveCircuitsNow });
    }
    if (cakeMetric) {
        cakeMetric.textContent = t("impact.layer.cake.metric", {
            count: summary.cakePacedCircuits24h,
        });
    }
    if (cakeSub) {
        cakeSub.textContent = t("impact.layer.cake.sub", {
            p50: formatDeltaMs(summary.cakeSojournP50Us),
            p95: formatDeltaMs(summary.cakeSojournP95Us),
        });
        cakeSub.title = cakeSub.textContent;
    }

    // 4. Virtual Lanes
    const vlBadge = document.getElementById("impactLayerVlBadge");
    const vlMetric = document.getElementById("impactLayerVlMetric");
    const vlSub = document.getElementById("impactLayerVlSub");
    if (vlBadge) {
        const total = Math.max(summary.vlTotalNow, summary.vlActiveNow);
        vlBadge.textContent = total > 0
            ? t("impact.layer.active_now", { count: total })
            : String(total);
        vlBadge.className = total > 0
            ? "lqos-chip lqos-chip--amber"
            : summary.vlEnabled
                ? "lqos-chip lqos-chip--success"
                : "lqos-chip lqos-chip--neutral";
    }
    if (vlMetric) {
        vlMetric.textContent = summary.vlReductionPct !== null && summary.vlReductionPct >= 1
            ? t("impact.layer.virtual_lanes.metric_pct", { pct: Math.round(summary.vlReductionPct) })
            : t("impact.layer.virtual_lanes.metric_count", { count: summary.vlUnique24h });
    }
    if (vlSub) {
        vlSub.textContent = summary.vlPreservedPlanBps > 0
            ? t("impact.layer.virtual_lanes.sub_active", {
                rate: formatAcmBps(summary.vlPreservedPlanBps),
                circuits: summary.vlUnique24h,
            })
            : t("impact.layer.virtual_lanes.sub_idle");
        vlSub.title = vlSub.textContent;
    }
}

function stabilizeSubscriberOrder(rows) {
    const now = Date.now();
    if (!tableHovered && (stableRowOrder.length === 0 || now - lastRowOrderAt >= 5_000)) {
        stableRowOrder = rows.map((r) => r.circuit_id);
        lastRowOrderAt = now;
        return rows;
    }
    const orderIdx = new Map(stableRowOrder.map((id, i) => [id, i]));
    return [...rows].sort((a, b) => {
        const ia = orderIdx.has(a.circuit_id) ? orderIdx.get(a.circuit_id) : 9999;
        const ib = orderIdx.has(b.circuit_id) ? orderIdx.get(b.circuit_id) : 9999;
        return ia - ib;
    });
}

function renderTopSubscribersTable(summary) {
    const badge = document.getElementById("impactTabWinsBadge");
    if (badge) {
        const vlCount = summary.topSubscribers.filter((r) => r.vl_active).length;
        const cakeOnlyCount = summary.topSubscribers.length - vlCount;
        badge.textContent = vlCount > 0 && cakeOnlyCount > 0
            ? t("impact.tabs.badge_split", { vl: vlCount, cake: cakeOnlyCount })
            : String(summary.topSubscribers.length);
        badge.className = "lqos-chip lqos-chip--neutral ms-2";
    }

    const wrap = document.getElementById("impactTopSubsWrap");
    if (!wrap) return;

    const filtered = filterImpactSubscribers(summary.topSubscribers, {
        search: document.getElementById("impactSubSearch")?.value || "",
        layer: document.getElementById("impactLayerFilter")?.value || "",
    });
    const rows = stabilizeSubscriberOrder(filtered);

    const tableWrap = document.createElement("div");
    tableWrap.className = "lqos-table-wrap";
    const table = document.createElement("table");
    table.className = "lqos-table lqos-table-dense lqos-vl-table-fixed";

    const columns = [
        { key: "impact.col.subscriber", cls: "", width: "20%" },
        { key: "impact.col.parent", cls: "", width: "14%" },
        { key: "impact.col.protection", cls: "", width: "16%" },
        { key: "impact.col.throughput_plan", cls: "text-end", width: "14%" },
        { key: "impact.col.sojourn", cls: "text-end", width: "9%" },
        { key: "impact.col.aqm", cls: "text-end", width: "10%" },
        { key: "impact.col.vl_saved", cls: "text-end", width: "10%" },
        { key: "impact.col.qoo", cls: "text-end", width: "7%" },
    ];

    const colgroup = document.createElement("colgroup");
    for (const col of columns) {
        const c = document.createElement("col");
        c.style.width = col.width;
        colgroup.appendChild(c);
    }
    table.appendChild(colgroup);

    const thead = document.createElement("thead");
    const headRow = document.createElement("tr");
    for (const col of columns) {
        const th = document.createElement("th");
        th.scope = "col";
        if (col.cls) th.className = col.cls;
        th.textContent = t(col.key);
        headRow.appendChild(th);
    }
    thead.appendChild(headRow);
    table.appendChild(thead);

    const tbody = document.createElement("tbody");
    if (rows.length === 0) {
        const tr = document.createElement("tr");
        const td = document.createElement("td");
        td.colSpan = columns.length;
        td.className = "lqos-table-empty";
        td.textContent = summary.observeMode
            ? t("impact.table.empty_observe")
            : t("impact.table.empty");
        tr.appendChild(td);
        tbody.appendChild(tr);
    } else {
        for (const row of rows) {
            const tr = document.createElement("tr");

            const tdSub = document.createElement("td");
            tdSub.className = "lqos-vl-cell-truncate";
            const link = document.createElement("a");
            link.href = `circuit.html?id=${encodeURIComponent(row.circuit_id)}`;
            link.className = "fw-semibold redactable";
            link.textContent = row.circuit_name || row.circuit_id;
            link.title = row.circuit_id;
            tdSub.appendChild(link);
            tr.appendChild(tdSub);

            const tdParent = document.createElement("td");
            tdParent.className = "lqos-vl-cell-truncate redactable text-body-secondary";
            tdParent.textContent = row.parent_node || "—";
            tdParent.title = row.parent_node || "";
            tr.appendChild(tdParent);

            const tdProt = document.createElement("td");
            tdProt.className = "text-nowrap";
            const pills = [];
            if (row.vl_active) {
                const b = document.createElement("span");
                b.className = "lqos-chip lqos-chip--amber me-1";
                b.textContent = t("impact.badge.vl");
                pills.push(b);
            }
            if (Number(row.ecn_marks_per_sec ?? 0) + Number(row.codel_drops_per_sec ?? 0) > 0) {
                const b = document.createElement("span");
                b.className = "lqos-chip lqos-chip--success me-1";
                b.textContent = t("impact.badge.cake");
                pills.push(b);
            }
            if (row.ethernet_capped) {
                const b = document.createElement("span");
                b.className = "lqos-chip lqos-chip--info";
                b.textContent = t("impact.badge.eth");
                pills.push(b);
            }
            tdProt.replaceChildren(...pills);
            tr.appendChild(tdProt);

            const tdRate = document.createElement("td");
            tdRate.className = "text-end font-monospace text-nowrap";
            tdRate.textContent = row.plan_down_bps > 0
                ? `${formatAcmBps(row.down_bps)} / ${formatAcmBps(row.plan_down_bps)}`
                : formatAcmBps(row.down_bps);
            tr.appendChild(tdRate);

            const tdSoj = document.createElement("td");
            tdSoj.className = "text-end font-monospace text-nowrap";
            tdSoj.textContent = formatDeltaMs(row.sojourn_p99_us);
            tr.appendChild(tdSoj);

            const tdAqm = document.createElement("td");
            tdAqm.className = "text-end font-monospace text-nowrap";
            const totalEcn = Number(row.ecn_marks_per_sec ?? 0) + Number(row.vl_aqm_marks_per_sec ?? 0);
            const totalCodel = Number(row.codel_drops_per_sec ?? 0) + Number(row.vl_aqm_drops_per_sec ?? 0);
            tdAqm.textContent = `${totalEcn} / ${totalCodel}`;
            tdAqm.title = t("impact.col.aqm_tooltip", {
                ecn: totalEcn,
                codel: totalCodel,
            });
            tr.appendChild(tdAqm);

            const tdSaved = document.createElement("td");
            tdSaved.className = "text-end font-monospace text-nowrap";
            if (Number(row.vl_delta_saved_us ?? 0) >= 1000) {
                const savedEl = document.createElement("span");
                savedEl.className = "lqos-impact-vl-saved";
                savedEl.textContent = `−${formatDeltaMs(row.vl_delta_saved_us)}`;
                if (Number(row.vl_before_delta_us ?? 0) >= 1000) {
                    tdSaved.title = `${formatDeltaMs(row.vl_before_delta_us)} → ${formatDeltaMs(row.vl_after_delta_us)}`;
                }
                tdSaved.appendChild(savedEl);
            } else {
                tdSaved.className = "text-end font-monospace text-nowrap text-body-secondary";
                tdSaved.textContent = "—";
            }
            tr.appendChild(tdSaved);

            const tdQoo = document.createElement("td");
            tdQoo.className = "text-end font-monospace";
            if (row.qoo_score !== null && row.qoo_score !== undefined) {
                const s = Math.round(Number(row.qoo_score));
                const qb = document.createElement("span");
                qb.className = s >= 90
                    ? "lqos-chip lqos-chip--success"
                    : s >= 70
                        ? "lqos-chip lqos-chip--info"
                        : s >= 50
                            ? "lqos-chip lqos-chip--warning"
                            : "badge text-bg-danger";
                qb.textContent = String(s);
                tdQoo.appendChild(qb);
            } else {
                tdQoo.className = "text-end font-monospace text-body-secondary";
                tdQoo.textContent = "—";
            }
            tr.appendChild(tdQoo);

            tbody.appendChild(tr);
        }
    }

    table.appendChild(tbody);
    tableWrap.appendChild(table);
    wrap.replaceChildren(tableWrap);
}

function renderCongestionAttribution(summary) {
    const wrap = document.getElementById("impactAttrWrap");
    if (!wrap) return;
    const rows = buildAttributionRows(summary.attribution);
    const grid = document.createElement("div");
    grid.className = "row g-3";

    for (const item of rows) {
        const col = document.createElement("div");
        col.className = "col-md-6 col-xl-4";
        const card = document.createElement("div");
        card.className = "lqos-impact-attr-card h-100";

        const top = document.createElement("div");
        top.className = "d-flex align-items-center justify-content-between gap-2 mb-1";
        const title = document.createElement("span");
        title.className = "small fw-semibold";
        title.textContent = t(ATTR_LABEL_KEYS[item.key]);
        const badge = document.createElement("span");
        const chipTone = item.tone === "secondary" ? "neutral" : item.tone;
        badge.className = `lqos-chip lqos-chip--${chipTone} font-monospace`;
        badge.textContent = `${item.count} (${item.pct}%)`;
        top.appendChild(title);
        top.appendChild(badge);
        card.appendChild(top);

        const track = document.createElement("div");
        track.className = "lqos-vl-ratio-track mb-2";
        const fill = document.createElement("div");
        fill.className = `lqos-impact-attr-fill lqos-impact-attr-fill--${item.tone}`;
        fill.style.width = `${Math.max(item.count > 0 ? 3 : 0, item.pct)}%`;
        track.appendChild(fill);
        card.appendChild(track);

        const desc = document.createElement("p");
        desc.className = "small text-body-secondary mb-0";
        desc.textContent = t(ATTR_DESC_KEYS[item.key]);
        card.appendChild(desc);

        col.appendChild(card);
        grid.appendChild(col);
    }

    wrap.replaceChildren(grid);
}

function renderHistoryChart(points) {
    const mount = document.getElementById("impactChart");
    const empty = document.getElementById("impactChartEmpty");
    if (!mount || !empty) return;

    const seriesData = buildImpactHistorySeries(points);
    const hasPoints = seriesData[0].length >= 2;
    empty.classList.toggle("d-none", hasPoints);
    if (!hasPoints || typeof window.uPlot !== "function") {
        if (chartInstance) {
            chartInstance.destroy();
            chartInstance = null;
        }
        return;
    }

    const theme = getWaveformTheme("down");
    const width = Math.max(300, Math.floor(mount.clientWidth || mount.parentElement?.clientWidth || 640));
    const height = 240;
    const stepPaths = window.uPlot.paths?.stepped?.({ align: 1 });
    const nowMs = Date.now();

    const rawMaxMbps = Math.max(10, ...seriesData[1].map((v) => Number(v || 0)));
    const rawMaxMs = Math.max(
        10,
        ...seriesData[2].map((v) => Number(v || 0)),
        ...seriesData[3].map((v) => Number(v || 0)),
        ...seriesData[4].map((v) => Number(v || 0)),
    );
    const mbpsScale = applyHysteresisMax(rawMaxMbps, heldMbpsAxisMax, heldMbpsAxisAt, nowMs, 10);
    heldMbpsAxisMax = mbpsScale.value;
    heldMbpsAxisAt = mbpsScale.updatedAt;
    const msScale = applyHysteresisMax(rawMaxMs, heldMsAxisMax, heldMsAxisAt, nowMs, 10);
    heldMsAxisMax = msScale.value;
    heldMsAxisAt = msScale.updatedAt;

    const TP_COLOR = theme.throughputLine;
    const TP_FILL = hexToRgba(TP_COLOR, 0.16);
    // translatable: false — uPlot chart series hex color tokens
    const P50_COLOR = "#a78bfa";
    const P90_COLOR = "#f59e0b";
    const SOJ_COLOR = "#22c55e";

    const opts = {
        width,
        height,
        padding: [14, 12, 0, 4],
        legend: { show: false },
        cursor: { drag: { x: false, y: false } },
        hooks: {
            setCursor: [
                (u) => {
                    const readout = document.getElementById("impactChartHover");
                    if (!readout) return;
                    const idx = u.cursor.idx;
                    if (idx === null || idx === undefined || idx < 0 || idx >= seriesData[0].length) {
                        readout.textContent = "";
                        return;
                    }
                    const ts = seriesData[0][idx];
                    const tp = seriesData[1][idx] ?? 0;
                    const r50 = seriesData[2][idx];
                    const r90 = seriesData[3][idx];
                    const s95 = seriesData[4][idx];
                    const timeStr = new Date(ts * 1000).toLocaleTimeString([], {
                        hour: "2-digit",
                        minute: "2-digit",
                        second: "2-digit",
                    });
                    readout.textContent = t("impact.chart.hover_readout", {
                        time: timeStr,
                        tp: formatAcmBps(tp * 1_000_000),
                        p50: r50 !== null && r50 !== undefined ? formatMsValue(r50) : "—",
                        p90: r90 !== null && r90 !== undefined ? formatMsValue(r90) : "—",
                        soj: s95 !== null && s95 !== undefined ? formatMsValue(s95) : "—",
                    });
                },
            ],
        },
        scales: {
            x: { time: true },
            mbps: { range: () => [0, heldMbpsAxisMax] },
            ms: { range: () => [0, heldMsAxisMax] },
        },
        axes: [
            {
                stroke: theme.axisText,
                font: AXIS_FONT,
                grid: { stroke: theme.splitLine, width: 1 },
                ticks: { stroke: theme.axisLine, width: 1 },
            },
            {
                scale: "mbps",
                side: 3,
                stroke: TP_COLOR,
                font: AXIS_FONT,
                size: 56,
                grid: { stroke: theme.splitLine, width: 1 },
                ticks: { stroke: theme.axisLine, width: 1 },
                values: (_u, vals) => vals.map((v) => (v >= 1000 ? `${(v / 1000).toFixed(1)}G` : `${Math.round(v)}M`)),
            },
            {
                scale: "ms",
                side: 1,
                stroke: SOJ_COLOR,
                font: AXIS_FONT,
                size: 52,
                grid: { show: false },
                ticks: { stroke: theme.axisLine, width: 1 },
                values: (_u, vals) => vals.map((v) => `${Math.round(v)} ms`),
            },
        ],
        series: [
            {},
            {
                label: t("impact.chart.series_throughput"),
                scale: "mbps",
                stroke: TP_COLOR,
                fill: TP_FILL,
                width: 1.75,
                paths: stepPaths,
                points: { show: false },
            },
            {
                label: t("impact.chart.series_rtt_p50"),
                scale: "ms",
                stroke: P50_COLOR,
                width: 1.75,
                spanGaps: false,
                points: { show: false },
            },
            {
                label: t("impact.chart.series_rtt_p90"),
                scale: "ms",
                stroke: P90_COLOR,
                width: 1.75,
                dash: [5, 4],
                spanGaps: false,
                points: { show: false },
            },
            {
                label: t("impact.chart.series_sojourn"),
                scale: "ms",
                stroke: SOJ_COLOR,
                width: 2.25,
                spanGaps: false,
                points: { show: false },
            },
        ],
    };

    if (chartInstance) {
        chartInstance.destroy();
        chartInstance = null;
    }
    mount.replaceChildren();
    chartInstance = new window.uPlot(opts, seriesData, mount);
}

function requestHistory() {
    wsClient.send({ ImpactHistory: { window_mins: selectedWindowMins } });
}

function scheduleHistoryPolling() {
    if (historyTimer) clearInterval(historyTimer);
    const periodMs = selectedWindowMins <= 15 ? 10_000 : 30_000;
    historyTimer = setInterval(requestHistory, periodMs);
}

function onSummaryMessage(msg) {
    if (!msg || msg.event !== "ImpactSummary") return;
    const summary = normalizeImpactSummary(msg.data);
    latestSummary = summary;

    renderHeaderAndObserve(summary);
    renderKpis(summary);
    renderChartTakeaway(summary, latestHistoryPoints);
    renderQooAndTins(summary);
    renderProtectionLayers(summary);
    renderTopSubscribersTable(summary);
    renderCongestionAttribution(summary);
}

function bindEvents() {
    const howBtn = document.getElementById("impactHowBtn");
    const howClose = document.getElementById("impactHowClose");
    const howCard = document.getElementById("impactHowCard");
    const setHowOpen = (open) => {
        if (!howCard || !howBtn) return;
        howCard.classList.toggle("d-none", !open);
        howBtn.setAttribute("aria-expanded", open ? "true" : "false");
    };
    howBtn?.addEventListener("click", () => setHowOpen(howCard?.classList.contains("d-none")));
    howClose?.addEventListener("click", () => setHowOpen(false));

    document.querySelectorAll("[data-impact-window]").forEach((btn) => {
        btn.addEventListener("click", () => {
            const mins = Number(btn.getAttribute("data-impact-window") || 15);
            if (!Number.isFinite(mins)) return;
            selectedWindowMins = mins;
            heldMbpsAxisMax = 0;
            heldMsAxisMax = 0;
            document.querySelectorAll("[data-impact-window]").forEach((other) => {
                other.classList.toggle("active", other === btn);
            });
            if (latestSummary) {
                renderAqmCard(latestSummary, latestHistoryPoints);
                renderChartTakeaway(latestSummary, latestHistoryPoints);
            }
            requestHistory();
            scheduleHistoryPolling();
        });
    });

    for (const id of ["impactSubSearch", "impactLayerFilter"]) {
        const el = document.getElementById(id);
        const evt = id === "impactSubSearch" ? "input" : "change";
        el?.addEventListener(evt, () => {
            if (latestSummary) renderTopSubscribersTable(latestSummary);
        });
    }

    const tableHost = document.getElementById("impactTopSubsWrap");
    tableHost?.addEventListener("mouseenter", () => { tableHovered = true; });
    tableHost?.addEventListener("mouseleave", () => { tableHovered = false; });

    // translatable: false — WebSocket event name
    wsClient.on("ImpactHistory", (msg) => {
        if (!msg?.data) return;
        if (Number(msg.data.window_mins) !== selectedWindowMins) return;
        latestHistoryPoints = Array.isArray(msg.data.points) ? msg.data.points : [];
        renderHistoryChart(latestHistoryPoints);
        if (latestSummary) {
            renderAqmCard(latestSummary, latestHistoryPoints);
            renderChartTakeaway(latestSummary, latestHistoryPoints);
        }
    });

    const chartWrap = document.getElementById("impactChartWrap");
    if (chartWrap && typeof ResizeObserver === "function") {
        chartResizeObserver = new ResizeObserver(() => {
            if (latestHistoryPoints.length >= 2) renderHistoryChart(latestHistoryPoints);
        });
        chartResizeObserver.observe(chartWrap);
    }

    const themeObserver = new MutationObserver(() => {
        if (latestHistoryPoints.length >= 2) renderHistoryChart(latestHistoryPoints);
    });
    themeObserver.observe(document.documentElement, {
        attributes: true,
        attributeFilter: ["data-bs-theme"],
    });
}

function init() {
    bindEvents();
    // translatable: false — WebSocket channel name
    subscribeWS(["ImpactSummary"], onSummaryMessage);
    requestHistory();
    scheduleHistoryPolling();
}

init();
