// Dedicated Virtual Lanes (ACM v2) fleet overview, impact telemetry,
// timeline chart, active lanes table, and per-circuit opt-in/exclusion page.

import {t} from "./i18n/index.js";
import {get_ws_client, subscribeWS} from "./pubsub/ws";
import {AXIS_FONT, getWaveformTheme, niceAxisMax} from "./graphs/uplot_common.mjs";
import {
    acmLaneStateChipClass,
    acmLaneStateLabel,
    buildHistoryChartSeries,
    buildIdleExplainerSvg,
    computeLaneStateBreakdown,
    computeTopAffectedAps,
    extractUniqueParents,
    filterAndSortActiveLanes,
    formatAcmBps,
    formatDeltaMs,
    formatLaneDuration,
    formatLatencyImpactDisplay,
    formatSearchPlanSpeed,
    laneAttentionLabel,
    laneAttentionReason,
    laneDeltaSavedUs,
    lanePlanRatioPct,
    normalizeVirtualLanesSummary,
} from "./helpers/virtual_lanes_page.mjs";

const wsClient = get_ws_client();

// Static catalog references for dynamic table-header keys so `i18n/extract.mjs` tracks them.
function virtualLanesCatalogKeyRefs() {
    return [
        t("virtual_lanes.col.delta_rtt"),
        t("virtual_lanes.col.duration"),
        t("virtual_lanes.col.overflow"),
        t("virtual_lanes.col.action"),
        t("virtual_lanes.overrides.col_policy"),
        t("virtual_lanes.table.measuring"),
        t("virtual_lanes.tabs.flagged_badge", { count: 0 }),
        t("virtual_lanes.kpi.flagged_count", { count: 0 }),
        t("virtual_lanes.insight.ap_count", { count: 0 }),
        t("virtual_lanes.chart.hover_readout", { time: "", active: 0, entry: "", controlled: "" }),
        t("common.table.download"),
        t("common.table.upload"),
    ];
}

let isAdmin = false;
let latestSummary = null;
let latestOverrides = null;
let latestHistoryPoints = [];
let selectedWindowMins = 15;
let historyTimer = null;
let actionAlertTimer = null;
let userToggledHowTo = false;
let howToAutoEvaluated = false;
let globalToggleBusy = false;
let lastLookupTerm = "";
let lookupDebounceTimer = null;
let chartInstance = null;
let chartResizeObserver = null;

function listenOnce(eventName, handler) {
    const wrapped = (msg) => {
        wsClient.off(eventName, wrapped);
        handler(msg);
    };
    wsClient.on(eventName, wrapped);
}

function showActionAlert(message, tone = "success") {
    const el = document.getElementById("vlActionAlert");
    const textEl = document.getElementById("vlActionAlertText");
    if (!el || !textEl) return;
    if (actionAlertTimer) {
        clearTimeout(actionAlertTimer);
        actionAlertTimer = null;
    }
    if (!message) {
        el.classList.add("d-none");
        textEl.textContent = "";
        return;
    }
    el.className = `alert alert-${tone} lqos-vl-action-alert small mb-3`;
    textEl.textContent = message;
    if (tone !== "danger") {
        actionAlertTimer = setTimeout(() => {
            el.classList.add("d-none");
            textEl.textContent = "";
            actionAlertTimer = null;
        }, 8_000);
    }
}

function setHowToOpen(open) {
    const card = document.getElementById("vlHowToCard");
    const btn = document.getElementById("vlHowToBtn");
    if (!card || !btn) return;
    card.classList.toggle("d-none", !open);
    btn.setAttribute("aria-expanded", open ? "true" : "false");
}

function renderHeaderControls(summary) {
    const modeBadge = document.getElementById("vlModeBadge");
    const modeBadgeText = document.getElementById("vlModeBadgeText");
    if (modeBadge) {
        if (summary.globalDefaultEnabled) {
            modeBadge.className = "lqos-chip lqos-chip--success lqos-vl-mode-pill";
            if (modeBadgeText) {
                modeBadgeText.textContent = t("virtual_lanes.mode.all_circuits");
            } else {
                modeBadge.textContent = t("virtual_lanes.mode.all_circuits");
            }
        } else {
            modeBadge.className = "lqos-chip lqos-chip--info lqos-vl-mode-pill";
            if (modeBadgeText) {
                modeBadgeText.textContent = t("virtual_lanes.mode.opt_in");
            } else {
                modeBadge.textContent = t("virtual_lanes.mode.opt_in");
            }
        }
    }

    const masterWrap = document.getElementById("vlMasterToggleWrap");
    const masterSwitch = document.getElementById("vlGlobalSwitch");
    if (masterWrap && masterSwitch) {
        masterWrap.classList.toggle("d-none", !isAdmin);
        if (!globalToggleBusy) {
            masterSwitch.checked = summary.globalDefaultEnabled;
            masterSwitch.disabled = summary.overridesLoadFailed;
        }
    }

    const loadFailedAlert = document.getElementById("vlLoadFailedAlert");
    if (loadFailedAlert) {
        loadFailedAlert.classList.toggle("d-none", !summary.overridesLoadFailed);
    }

    const chip = document.getElementById("vlOverridesChip");
    if (chip) {
        const totalOverrides = summary.overridesOptIn + summary.overridesExclude;
        if (totalOverrides > 0) {
            chip.classList.remove("d-none");
            const parts = [];
            if (summary.overridesOptIn > 0) {
                parts.push(t("virtual_lanes.control.opted_in_count", { count: summary.overridesOptIn }));
            }
            if (summary.overridesExclude > 0) {
                parts.push(t("virtual_lanes.control.excluded_count", { count: summary.overridesExclude }));
            }
            chip.textContent = parts.join(" · ");
        } else {
            chip.classList.add("d-none");
        }
    }

    const tabActiveBadge = document.getElementById("vlTabActiveBadge");
    if (tabActiveBadge) {
        tabActiveBadge.textContent = String(summary.activeLanes.length);
        tabActiveBadge.className = summary.activeLanes.length > 0
            ? "lqos-chip lqos-chip--amber ms-2"
            : "lqos-chip lqos-chip--neutral ms-2";
    }

    const tabFlaggedBadge = document.getElementById("vlTabFlaggedBadge");
    if (tabFlaggedBadge) {
        if (summary.flaggedLanesNow > 0) {
            tabFlaggedBadge.classList.remove("d-none");
            tabFlaggedBadge.textContent = t("virtual_lanes.tabs.flagged_badge", {
                count: summary.flaggedLanesNow,
            });
        } else {
            tabFlaggedBadge.classList.add("d-none");
            tabFlaggedBadge.textContent = "";
        }
    }

    const tabOverridesBadge = document.getElementById("vlTabOverridesBadge");
    if (tabOverridesBadge) {
        const total = summary.overridesOptIn + summary.overridesExclude;
        tabOverridesBadge.textContent = String(total);
        tabOverridesBadge.className = total > 0
            ? "lqos-chip lqos-chip--info ms-2"
            : "lqos-chip lqos-chip--neutral ms-2";
    }

    if (typeof window.updateVirtualLanesNavBadge === "function") {
        window.updateVirtualLanesNavBadge(
            summary.activeLanes.length,
            summary.globalDefaultEnabled,
        );
    }
}

function renderKpiCards(summary) {
    const activeCount = summary.activeLanes.length;
    const countEl = document.getElementById("vlKpiActiveCount");
    if (countEl) {
        countEl.textContent = String(activeCount);
    }

    const shareEl = document.getElementById("vlKpiActiveShare");
    if (shareEl) {
        const denom = summary.monitoredCircuits > 0
            ? summary.monitoredCircuits
            : summary.trackedDirs;
        if (denom > 0) {
            const pct = ((activeCount / denom) * 100).toFixed(1);
            shareEl.textContent = t("virtual_lanes.kpi.active_of_tracked", {
                tracked: denom,
                pct,
            });
        } else {
            shareEl.textContent = "";
        }
    }

    const pillsEl = document.getElementById("vlKpiStatePills");
    if (pillsEl) {
        const breakdown = computeLaneStateBreakdown(summary.activeLanes);
        if (breakdown.length === 0) {
            const idle = document.createElement("span");
            idle.className = "small text-body-secondary";
            idle.textContent = summary.globalDefaultEnabled
                ? t("virtual_lanes.kpi.no_local_bottlenecks")
                : t("virtual_lanes.kpi.standby_opt_in");
            pillsEl.replaceChildren(idle);
        } else {
            const total = Math.max(1, activeCount);
            const bar = document.createElement("div");
            bar.className = "lqos-vl-state-bar";
            const legend = document.createElement("div");
            legend.className = "lqos-vl-state-legend";

            for (const entry of breakdown) {
                const seg = document.createElement("div");
                seg.className = `lqos-vl-state-seg--${entry.state}`;
                seg.style.width = `${((entry.count / total) * 100).toFixed(1)}%`;
                seg.title = `${acmLaneStateLabel(entry.state, t)}: ${entry.count}`;
                bar.appendChild(seg);

                const item = document.createElement("span");
                item.className = "lqos-vl-state-item";
                const dot = document.createElement("span");
                dot.className = `lqos-vl-dot lqos-vl-state-seg--${entry.state}`;
                const lbl = document.createElement("span");
                lbl.textContent = acmLaneStateLabel(entry.state, t);
                const val = document.createElement("strong");
                val.className = "font-monospace";
                val.textContent = String(entry.count);
                item.appendChild(dot);
                item.appendChild(lbl);
                item.appendChild(val);
                legend.appendChild(item);
            }

            if (summary.flaggedLanesNow > 0) {
                const flagged = document.createElement("span");
                flagged.className = "lqos-vl-state-item text-warning fw-semibold";
                flagged.textContent = t("virtual_lanes.kpi.flagged_count", {
                    count: summary.flaggedLanesNow,
                });
                legend.appendChild(flagged);
            }
            pillsEl.replaceChildren(bar, legend);
        }
    }

    // KPI 2: Measured Latency Improvement
    const lat = formatLatencyImpactDisplay(summary.impact, activeCount, t);
    const pctEl = document.getElementById("vlKpiLatencyPct");
    if (pctEl) {
        pctEl.textContent = lat.headline;
        pctEl.classList.toggle("text-success", lat.hasReduction);
    }
    const deltaEl = document.getElementById("vlKpiLatencyDelta");
    if (deltaEl) {
        deltaEl.textContent = lat.deltaText;
    }
    const captionEl = document.getElementById("vlKpiLatencyCaption");
    if (captionEl) {
        captionEl.textContent = lat.caption;
    }

    // KPI 3: Subscribers Protected (24h) + Preserved Plan Capacity
    const uniqueEl = document.getElementById("vlKpiUnique24h");
    if (uniqueEl) {
        uniqueEl.textContent = String(summary.impact.uniqueCircuits24h);
    }
    const episodesEl = document.getElementById("vlKpiEpisodes24h");
    if (episodesEl) {
        episodesEl.textContent = t("virtual_lanes.kpi.episodes_count", {
            count: summary.impact.episodes24h,
        });
    }
    const planEl = document.getElementById("vlKpiPreservedPlan");
    if (planEl) {
        if (summary.impact.preservedPlanBps > 0) {
            planEl.textContent = t("virtual_lanes.kpi.plan_preserved", {
                rate: formatAcmBps(summary.impact.preservedPlanBps),
            });
        } else {
            planEl.textContent = t("virtual_lanes.kpi.plan_preserved_idle");
        }
    }

    // KPI 4: Shared AP / OLT Vetoes
    const sharedNowEl = document.getElementById("vlKpiSharedNow");
    if (sharedNowEl) {
        sharedNowEl.textContent = String(summary.sharedNodes.length);
        sharedNowEl.classList.toggle("text-warning", summary.sharedNodes.length > 0);
    }
    const shared24El = document.getElementById("vlKpiShared24h");
    if (shared24El) {
        shared24El.textContent = t("virtual_lanes.kpi.shared_24h", {
            count: summary.impact.sharedVetoNodes24h,
        });
    }
    const sharedSubEl = document.getElementById("vlKpiSharedSub");
    if (sharedSubEl) {
        if (summary.sharedNodes.length > 0) {
            const names = summary.sharedNodes
                .map((n) => n.node_name || `#${n.node_id}`)
                .join(", ");
            sharedSubEl.className = "small text-body-secondary text-truncate mt-2";
            sharedSubEl.textContent = names;
            sharedSubEl.title = names;
        } else {
            sharedSubEl.className = "small text-body-secondary mt-2";
            sharedSubEl.textContent = t("virtual_lanes.kpi.shared_explain");
            sharedSubEl.title = "";
        }
    }
}

function renderInsightPanel(summary) {
    const titleEl = document.getElementById("vlInsightTitle");
    const metaEl = document.getElementById("vlInsightMeta");
    const bodyEl = document.getElementById("vlInsightBody");
    if (!titleEl || !bodyEl) return;

    const aps = computeTopAffectedAps(summary.activeLanes, 6);
    if (aps.length === 0) {
        titleEl.textContent = t("virtual_lanes.insight.explainer_title");
        if (metaEl) {
            metaEl.classList.add("d-none");
            metaEl.textContent = "";
        }
        bodyEl.replaceChildren(buildIdleExplainerSvg(document, t));
        return;
    }

    const totalAps = extractUniqueParents(summary.activeLanes).length;
    titleEl.textContent = t("virtual_lanes.insight.top_wins_title");
    if (metaEl) {
        metaEl.classList.remove("d-none");
        metaEl.textContent = t("virtual_lanes.insight.ap_count", { count: totalAps });
    }

    const parentFilterEl = document.getElementById("vlParentFilter");
    const selectedParent = parentFilterEl?.value || "";

    const list = document.createElement("div");
    list.className = "lqos-vl-ap-list";

    for (const ap of aps) {
        const rowBtn = document.createElement("button");
        rowBtn.type = "button";
        rowBtn.className = selectedParent === ap.parent
            ? "lqos-vl-ap-row is-active"
            : "lqos-vl-ap-row";
        rowBtn.addEventListener("click", () => {
            if (!parentFilterEl) return;
            parentFilterEl.value = parentFilterEl.value === ap.parent ? "" : ap.parent;
            if (latestSummary) {
                renderInsightPanel(latestSummary);
                renderActiveLanesTable(latestSummary);
            }
        });

        const topLine = document.createElement("div");
        topLine.className = "d-flex align-items-center justify-content-between gap-2 small";

        const nameSpan = document.createElement("span");
        nameSpan.className = "fw-semibold text-truncate redactable";
        nameSpan.textContent = ap.parent;
        nameSpan.title = ap.parent;
        topLine.appendChild(nameSpan);

        const metricsWrap = document.createElement("span");
        metricsWrap.className = "d-inline-flex align-items-center gap-2 font-monospace flex-shrink-0";
        if (ap.medianSavedUs >= 1000) {
            const savedSpan = document.createElement("span");
            savedSpan.className = "lqos-impact-vl-saved";
            savedSpan.textContent = `−${formatDeltaMs(ap.medianSavedUs)}`;
            metricsWrap.appendChild(savedSpan);
        }
        const countSpan = document.createElement("span");
        countSpan.className = ap.flaggedCount > 0
            ? "lqos-chip lqos-chip--warning"
            : "lqos-chip lqos-chip--neutral";
        countSpan.textContent = String(ap.count);
        metricsWrap.appendChild(countSpan);
        topLine.appendChild(metricsWrap);
        rowBtn.appendChild(topLine);

        const track = document.createElement("div");
        track.className = "lqos-vl-ratio-track mt-1";
        const fill = document.createElement("div");
        fill.className = ap.flaggedCount > 0
            ? "lqos-vl-ratio-fill lqos-vl-ratio-fill--low"
            : "lqos-vl-ratio-fill";
        fill.style.width = `${ap.barPct}%`;
        track.appendChild(fill);
        rowBtn.appendChild(track);

        list.appendChild(rowBtn);
    }

    bodyEl.replaceChildren(list);
}

function syncParentFilterOptions(activeLanes) {
    const select = document.getElementById("vlParentFilter");
    if (!select) return;
    const current = select.value;
    const parents = extractUniqueParents(activeLanes);
    const existing = Array.from(select.options).slice(1).map((o) => o.value);
    if (
        existing.length === parents.length &&
        existing.every((val, idx) => val === parents[idx])
    ) {
        return;
    }
    const allOpt = document.createElement("option");
    allOpt.value = "";
    allOpt.textContent = t("virtual_lanes.filter.all_parents");
    const opts = [allOpt];
    for (const parent of parents) {
        const opt = document.createElement("option");
        opt.value = parent;
        opt.textContent = parent;
        opts.push(opt);
    }
    select.replaceChildren(...opts);
    if (current && parents.includes(current)) {
        select.value = current;
    } else {
        select.value = "";
    }
}

function renderActiveLanesTable(summary) {
    syncParentFilterOptions(summary.activeLanes);

    const wrap = document.getElementById("vlActiveTableWrap");
    if (!wrap) return;

    const filters = {
        search: document.getElementById("vlActiveSearch")?.value || "",
        direction: document.getElementById("vlDirectionFilter")?.value || "",
        state: document.getElementById("vlStateFilter")?.value || "",
        parent: document.getElementById("vlParentFilter")?.value || "",
        sortBy: document.getElementById("vlSortSelect")?.value || "saved_desc",
    };
    const rows = filterAndSortActiveLanes(summary.activeLanes, filters);

    const tableWrap = document.createElement("div");
    tableWrap.className = "lqos-table-wrap";

    const table = document.createElement("table");
    table.className = "lqos-table lqos-table-dense lqos-vl-table-fixed";

    const columns = [
        { key: "dashlet.acm_v2_lanes.col.circuit", cls: "", width: isAdmin ? "16%" : "19%" },
        { key: "dashlet.acm_v2_lanes.col.parent", cls: "", width: isAdmin ? "11%" : "13%" },
        { key: "dashlet.acm_v2_lanes.col.state", cls: "", width: "7%" },
        { key: "virtual_lanes.col.delta_rtt", cls: "text-end", width: isAdmin ? "15%" : "17%" },
        { key: "dashlet.acm_v2_lanes.col.rate", cls: "", width: isAdmin ? "13%" : "15%" },
        { key: "dashlet.acm_v2_lanes.col.achieved", cls: "text-end", width: "7%" },
        { key: "virtual_lanes.col.duration", cls: "text-end", width: "6%" },
        { key: "dashlet.acm_v2_lanes.col.flows", cls: "text-end", width: "4%" },
        { key: "dashlet.acm_v2_lanes.col.aqm", cls: "text-end", width: "7%" },
        { key: "virtual_lanes.col.overflow", cls: "text-end", width: "5%" },
    ];
    if (isAdmin) {
        columns.push({ key: "virtual_lanes.col.action", cls: "text-end", width: "9%" });
    }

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
    if (summary.activeLanes.length === 0) {
        const tr = document.createElement("tr");
        const td = document.createElement("td");
        td.colSpan = columns.length;
        td.className = "lqos-table-empty";
        td.textContent = summary.globalDefaultEnabled
            ? t("dashlet.acm_v2_lanes.empty.none_active")
            : t("dashlet.acm_v2_lanes.empty.disabled");
        tr.appendChild(td);
        tbody.appendChild(tr);
    } else if (rows.length === 0) {
        const tr = document.createElement("tr");
        const td = document.createElement("td");
        td.colSpan = columns.length;
        td.className = "lqos-table-empty";
        td.textContent = t("virtual_lanes.table.no_matches");
        tr.appendChild(td);
        tbody.appendChild(tr);
    } else {
        for (const item of rows) {
            const lane = item.lane ?? {};
            const attentionReason = laneAttentionReason(item);
            const tr = document.createElement("tr");
            if (attentionReason) {
                tr.className = "lqos-vl-row-flagged";
            }

            // Circuit link (friendly subscriber name + UUID hover tooltip)
            const tdCircuit = document.createElement("td");
            tdCircuit.className = "lqos-vl-cell-truncate";
            const displayName = item.circuit_name || item.circuit_id || "—";
            if (item.circuit_id && !String(item.circuit_id).startsWith("#")) {
                const link = document.createElement("a");
                link.href = `circuit.html?id=${encodeURIComponent(item.circuit_id)}`;
                link.className = "fw-semibold redactable";
                link.textContent = displayName;
                link.title = displayName !== item.circuit_id
                    ? `${displayName} (${item.circuit_id})`
                    : item.circuit_id;
                tdCircuit.appendChild(link);
            } else {
                tdCircuit.textContent = displayName;
            }
            tr.appendChild(tdCircuit);

            // Parent AP / Site
            const tdParent = document.createElement("td");
            tdParent.className = "lqos-vl-cell-truncate redactable text-body-secondary";
            tdParent.textContent = item.parent_node || "—";
            tdParent.title = item.parent_node || "";
            tr.appendChild(tdParent);

            // State + direction chip (plus subtle attention warning icon for non-overflow flags)
            const tdState = document.createElement("td");
            const isUp = (item.direction || lane.direction) === "upload";
            const dirBadge = document.createElement("span");
            dirBadge.className = isUp
                ? "lqos-chip lqos-chip-info me-1"
                : "lqos-chip lqos-chip-neutral me-1";
            dirBadge.textContent = isUp ? "↑" : "↓";
            dirBadge.title = isUp
                ? t("common.table.upload")
                : t("common.table.download");
            tdState.appendChild(dirBadge);
            const stateBadge = document.createElement("span");
            stateBadge.className = `lqos-chip ${acmLaneStateChipClass(lane.state)}`;
            stateBadge.textContent = acmLaneStateLabel(lane.state, t);
            tdState.appendChild(stateBadge);
            if (attentionReason && attentionReason !== "overflow_drops") {
                const warnIcon = document.createElement("i");
                warnIcon.className = "fa fa-triangle-exclamation lqos-vl-attn-icon ms-1";
                warnIcon.title = laneAttentionLabel(attentionReason, t);
                warnIcon.setAttribute("aria-label", laneAttentionLabel(attentionReason, t));
                tdState.appendChild(warnIcon);
            }
            tr.appendChild(tdState);

            // Entry -> Now ΔRTT with consistent ms units
            const tdRtt = document.createElement("td");
            tdRtt.className = "text-end font-monospace text-nowrap";
            const savedUs = laneDeltaSavedUs(item);
            const curUs = Number(lane.delta_rtt_us ?? 0);
            const entryUs = Math.max(curUs, Number(item.entry_peak_delta_us ?? curUs));
            if (savedUs >= 1000) {
                const pair = document.createElement("span");
                pair.className = "text-body-secondary";
                pair.textContent = `${formatDeltaMs(entryUs)} → ${formatDeltaMs(curUs)} `;
                const pill = document.createElement("span");
                pill.className = "lqos-chip lqos-chip--success ms-1";
                pill.textContent = `−${formatDeltaMs(savedUs)}`;
                tdRtt.appendChild(pair);
                tdRtt.appendChild(pill);
            } else {
                const dashSpan = document.createElement("span");
                dashSpan.className = "text-body-secondary";
                dashSpan.textContent = curUs >= 1000 ? `+${formatDeltaMs(curUs)} ` : "— ";
                const hint = document.createElement("span");
                hint.className = "small text-body-secondary";
                hint.textContent = t("virtual_lanes.table.measuring");
                tdRtt.appendChild(dashSpan);
                tdRtt.appendChild(hint);
            }
            tr.appendChild(tdRtt);

            // Lane / Plan rate + proportional bar
            const tdRate = document.createElement("td");
            const rateText = document.createElement("div");
            rateText.className = "font-monospace small text-nowrap";
            rateText.textContent = `${formatAcmBps(lane.lane_rate_bps)} / ${formatAcmBps(lane.plan_rate_bps)}`;
            tdRate.appendChild(rateText);
            const ratioPct = lanePlanRatioPct(lane.lane_rate_bps, lane.plan_rate_bps);
            const barTrack = document.createElement("div");
            barTrack.className = "lqos-vl-ratio-track mt-1";
            const barFill = document.createElement("div");
            barFill.className = ratioPct > 0 && ratioPct < 15
                ? "lqos-vl-ratio-fill lqos-vl-ratio-fill--low"
                : "lqos-vl-ratio-fill";
            barFill.style.width = `${ratioPct}%`;
            barTrack.appendChild(barFill);
            tdRate.appendChild(barTrack);
            tr.appendChild(tdRate);

            // Achieved
            const tdAch = document.createElement("td");
            tdAch.className = "text-end font-monospace text-nowrap";
            tdAch.textContent = formatAcmBps(lane.achieved_bps);
            tr.appendChild(tdAch);

            // Duration
            const tdDur = document.createElement("td");
            tdDur.className = "text-end font-monospace text-nowrap";
            tdDur.textContent = formatLaneDuration(item.active_secs ?? 0);
            tr.appendChild(tdDur);

            // Flows
            const tdFlows = document.createElement("td");
            tdFlows.className = "text-end font-monospace";
            tdFlows.textContent = String(lane.member_flows ?? 0);
            tr.appendChild(tdFlows);

            // AQM Marks / Drops
            const tdAqm = document.createElement("td");
            tdAqm.className = "text-end font-monospace text-nowrap";
            tdAqm.textContent = `${lane.aqm_marks ?? 0} / ${lane.aqm_drops ?? 0}`;
            tr.appendChild(tdAqm);

            // Overflow Drops (inline warning indicator when flagged — never crowds Action column)
            const overflowDrops = Number(item.overflow_drops ?? lane.overflow_drops ?? 0);
            const tdOverflow = document.createElement("td");
            tdOverflow.className = overflowDrops > 0
                ? "text-end font-monospace text-nowrap text-warning fw-semibold"
                : "text-end font-monospace text-nowrap text-body-secondary";
            if (attentionReason === "overflow_drops") {
                const warnIcon = document.createElement("i");
                warnIcon.className = "fa fa-triangle-exclamation lqos-vl-attn-icon";
                warnIcon.title = laneAttentionLabel(attentionReason, t);
                warnIcon.setAttribute("aria-label", laneAttentionLabel(attentionReason, t));
                tdOverflow.appendChild(warnIcon);
                tdOverflow.title = laneAttentionLabel(attentionReason, t);
            }
            tdOverflow.appendChild(document.createTextNode(String(overflowDrops)));
            tr.appendChild(tdOverflow);

            // Admin 1-click Exclude button (always fits cleanly without overflow)
            if (isAdmin) {
                const tdAct = document.createElement("td");
                tdAct.className = "text-end text-nowrap";
                if (item.circuit_id && !String(item.circuit_id).startsWith("#")) {
                    const btn = document.createElement("button");
                    btn.type = "button";
                    btn.className = attentionReason
                        ? "btn btn-sm btn-outline-warning py-0 px-2"
                        : "btn btn-sm btn-outline-secondary py-0 px-2";
                    btn.textContent = t("virtual_lanes.action.exclude");
                    if (attentionReason) {
                        btn.title = laneAttentionLabel(attentionReason, t);
                    }
                    btn.addEventListener("click", () => {
                        applyCircuitOverride(item.circuit_id, false, item.circuit_name || item.circuit_id);
                    });
                    tdAct.appendChild(btn);
                }
                tr.appendChild(tdAct);
            }

            tbody.appendChild(tr);
        }
    }

    table.appendChild(tbody);
    tableWrap.appendChild(table);
    wrap.replaceChildren(tableWrap);
}

function renderOverridesTab(data) {
    const readOnlyNote = document.getElementById("vlOverridesReadOnlyNote");
    const quickBox = document.getElementById("vlQuickOptInBox");
    if (readOnlyNote) readOnlyNote.classList.toggle("d-none", isAdmin);
    if (quickBox) quickBox.classList.toggle("d-none", !isAdmin);

    const summaryText = document.getElementById("vlOverridesSummaryText");
    if (summaryText && data) {
        summaryText.textContent = data.global_default_enabled
            ? t("virtual_lanes.overrides.default_on_hint")
            : t("virtual_lanes.overrides.default_off_hint");
    }

    const wrap = document.getElementById("vlOverridesTableWrap");
    if (!wrap) return;
    const rows = Array.isArray(data?.overrides) ? data.overrides : [];

    const tableWrap = document.createElement("div");
    tableWrap.className = "lqos-table-wrap";

    const table = document.createElement("table");
    table.className = "lqos-table lqos-table-dense lqos-vl-table-fixed";

    const cols = [
        { key: "dashlet.acm_v2_lanes.col.circuit", cls: "", width: isAdmin ? "38%" : "44%" },
        { key: "dashlet.acm_v2_lanes.col.parent", cls: "", width: isAdmin ? "28%" : "34%" },
        { key: "virtual_lanes.overrides.col_policy", cls: "", width: isAdmin ? "20%" : "22%" },
    ];
    if (isAdmin) {
        cols.push({ key: "virtual_lanes.col.action", cls: "text-end", width: "14%" });
    }

    const colgroup = document.createElement("colgroup");
    for (const col of cols) {
        const c = document.createElement("col");
        c.style.width = col.width;
        colgroup.appendChild(c);
    }
    table.appendChild(colgroup);

    const thead = document.createElement("thead");
    const headRow = document.createElement("tr");
    for (const col of cols) {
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
        td.colSpan = cols.length;
        td.className = "lqos-table-empty";
        td.textContent = t("virtual_lanes.overrides.empty");
        tr.appendChild(td);
        tbody.appendChild(tr);
    } else {
        for (const row of rows) {
            const tr = document.createElement("tr");

            const tdCircuit = document.createElement("td");
            tdCircuit.className = "lqos-vl-cell-truncate";
            const link = document.createElement("a");
            link.href = `circuit.html?id=${encodeURIComponent(row.circuit_id)}`;
            link.className = "fw-semibold redactable";
            link.textContent = row.circuit_name || row.circuit_id;
            link.title = row.circuit_id;
            tdCircuit.appendChild(link);
            tr.appendChild(tdCircuit);

            const tdParent = document.createElement("td");
            tdParent.className = "lqos-vl-cell-truncate redactable text-body-secondary";
            tdParent.textContent = row.parent_node || "—";
            tdParent.title = row.parent_node || "";
            tr.appendChild(tdParent);

            const tdPolicy = document.createElement("td");
            const badge = document.createElement("span");
            badge.className = row.enabled ? "badge text-bg-success" : "badge text-bg-secondary";
            badge.textContent = row.enabled
                ? t("virtual_lanes.overrides.policy_forced_on")
                : t("virtual_lanes.overrides.policy_excluded");
            tdPolicy.appendChild(badge);
            tr.appendChild(tdPolicy);

            if (isAdmin) {
                const tdAct = document.createElement("td");
                tdAct.className = "text-end text-nowrap";
                const btn = document.createElement("button");
                btn.type = "button";
                btn.className = "btn btn-sm btn-outline-secondary py-0 px-2";
                btn.textContent = t("virtual_lanes.overrides.reset_default");
                btn.addEventListener("click", () => {
                    applyCircuitOverride(row.circuit_id, null, row.circuit_name || row.circuit_id);
                });
                tdAct.appendChild(btn);
                tr.appendChild(tdAct);
            }

            tbody.appendChild(tr);
        }
    }

    table.appendChild(tbody);
    tableWrap.appendChild(table);
    wrap.replaceChildren(tableWrap);
}

function renderLookupResults(results) {
    const box = document.getElementById("vlCircuitLookupResults");
    if (!box) return;

    // Deduplicate Circuit and Device hits by circuit_id
    const seen = new Set();
    const circuits = [];
    for (const item of results || []) {
        if (item.Circuit && item.Circuit.id && !seen.has(item.Circuit.id)) {
            seen.add(item.Circuit.id);
            circuits.push({
                id: item.Circuit.id,
                name: item.Circuit.name || item.Circuit.id,
                planDownMbps: item.Circuit.plan_down_mbps,
                planUpMbps: item.Circuit.plan_up_mbps,
            });
        } else if (item.Device && item.Device.circuit_id && !seen.has(item.Device.circuit_id)) {
            seen.add(item.Device.circuit_id);
            circuits.push({
                id: item.Device.circuit_id,
                name: item.Device.circuit_name || item.Device.name || item.Device.circuit_id,
                planDownMbps: item.Device.plan_down_mbps,
                planUpMbps: item.Device.plan_up_mbps,
            });
        }
        if (circuits.length >= 10) break;
    }

    box.classList.remove("d-none");
    if (circuits.length === 0) {
        const empty = document.createElement("div");
        empty.className = "small text-body-secondary py-1";
        empty.textContent = t("virtual_lanes.overrides.no_search_matches");
        box.replaceChildren(empty);
        return;
    }

    const list = document.createElement("div");
    list.className = "list-group list-group-flush border rounded";
    for (const c of circuits) {
        const row = document.createElement("div");
        row.className = "list-group-item d-flex flex-wrap align-items-center justify-content-between gap-2 py-2 px-3 bg-transparent";

        const label = document.createElement("div");
        label.className = "small";
        const link = document.createElement("a");
        link.href = `circuit.html?id=${encodeURIComponent(c.id)}`;
        link.className = "fw-semibold text-decoration-none redactable";
        link.textContent = c.name;
        label.appendChild(link);
        const planText = formatSearchPlanSpeed(c.planDownMbps, c.planUpMbps);
        if (planText) {
            const planBadge = document.createElement("span");
            planBadge.className = "badge text-bg-secondary ms-2 font-monospace";
            planBadge.textContent = planText;
            label.appendChild(planBadge);
        }
        if (c.name !== c.id) {
            const cid = document.createElement("span");
            cid.className = "text-body-secondary ms-2 font-monospace";
            cid.textContent = c.id;
            label.appendChild(cid);
        }
        row.appendChild(label);

        const actions = document.createElement("div");
        actions.className = "btn-group btn-group-sm";
        const btnOn = document.createElement("button");
        btnOn.type = "button";
        btnOn.className = "btn btn-outline-success";
        btnOn.textContent = t("virtual_lanes.action.opt_in");
        btnOn.addEventListener("click", () => applyCircuitOverride(c.id, true, c.name));

        const btnOff = document.createElement("button");
        btnOff.type = "button";
        btnOff.className = "btn btn-outline-secondary";
        btnOff.textContent = t("virtual_lanes.action.exclude");
        btnOff.addEventListener("click", () => applyCircuitOverride(c.id, false, c.name));

        actions.appendChild(btnOn);
        actions.appendChild(btnOff);
        row.appendChild(actions);
        list.appendChild(row);
    }

    box.replaceChildren(list);
}

function applyCircuitOverride(circuitId, enabled, label) {
    if (!isAdmin || !circuitId) return;
    // translatable: false — WebSocket response event name
    listenOnce("SetCircuitAcmOverrideResult", (msg) => {
        if (!msg || !msg.ok) {
            showActionAlert(
                msg?.message || t("virtual_lanes.alert.update_failed"),
                "danger",
            );
            return;
        }
        if (enabled === true) {
            showActionAlert(t("virtual_lanes.alert.circuit_opted_in", { circuit: label }), "success");
        } else if (enabled === false) {
            showActionAlert(t("virtual_lanes.alert.circuit_excluded", { circuit: label }), "info");
        } else {
            showActionAlert(t("virtual_lanes.alert.circuit_reset", { circuit: label }), "secondary");
        }
        requestOverrides();
    });
    wsClient.send({
        SetCircuitAcmOverride: { circuit_id: circuitId, enabled },
    });
}

function renderHistoryChart(points) {
    const mount = document.getElementById("vlHistoryChart");
    const empty = document.getElementById("vlHistoryChartEmpty");
    if (!mount || !empty) return;

    const seriesData = buildHistoryChartSeries(points);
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
    const width = Math.max(300, Math.floor(mount.clientWidth || mount.parentElement?.clientWidth || 600));
    const height = 220;
    const stepPaths = window.uPlot.paths?.stepped?.({ align: 1 });

    const maxActive = Math.max(1, ...seriesData[1].map((v) => Number(v || 0)));
    const maxLatency = Math.max(
        10,
        ...seriesData[2].map((v) => Number(v || 0)),
        ...seriesData[3].map((v) => Number(v || 0)),
    );

    // translatable: false — "rgba(100, 116, 139, 0.16)" is a uPlot series fill color
    const ACTIVE_LINE = "#64748b";
    const ACTIVE_FILL = "rgba(100, 116, 139, 0.16)";
    const ENTRY_LINE = "#f59e0b";
    const CTRL_LINE = "#22c55e";

    const opts = {
        width,
        height,
        padding: [14, 12, 0, 4],
        legend: { show: false },
        cursor: { drag: { x: false, y: false } },
        hooks: {
            setCursor: [
                (u) => {
                    const readout = document.getElementById("vlChartHoverReadout");
                    if (!readout) return;
                    const idx = u.cursor.idx;
                    if (idx === null || idx === undefined || idx < 0 || idx >= seriesData[0].length) {
                        readout.textContent = "";
                        return;
                    }
                    const ts = seriesData[0][idx];
                    const active = seriesData[1][idx] ?? 0;
                    const entry = seriesData[2][idx];
                    const controlled = seriesData[3][idx];
                    const timeStr = new Date(ts * 1000).toLocaleTimeString([], {
                        hour: "2-digit",
                        minute: "2-digit",
                        second: "2-digit",
                    });
                    const entryText = entry !== null && entry !== undefined
                        ? formatDeltaMs(entry * 1000)
                        : "—";
                    const controlledText = controlled !== null && controlled !== undefined
                        ? formatDeltaMs(controlled * 1000)
                        : "—";
                    readout.textContent = t("virtual_lanes.chart.hover_readout", {
                        time: timeStr,
                        active,
                        entry: entryText,
                        controlled: controlledText,
                    });
                },
            ],
        },
        scales: {
            x: { time: true },
            lanes: { range: () => [0, Math.max(2, Math.ceil(niceAxisMax(maxActive * 1.12)))] },
            ms: { range: () => [0, niceAxisMax(maxLatency * 1.18)] },
        },
        axes: [
            {
                stroke: theme.axisText,
                font: AXIS_FONT,
                grid: { stroke: theme.splitLine, width: 1 },
                ticks: { stroke: theme.axisLine, width: 1 },
            },
            {
                scale: "lanes",
                side: 3,
                stroke: ACTIVE_LINE,
                font: AXIS_FONT,
                size: 42,
                grid: { stroke: theme.splitLine, width: 1 },
                ticks: { stroke: theme.axisLine, width: 1 },
                values: (_u, vals) => vals.map((v) => (Number.isInteger(v) ? String(v) : "")),
            },
            {
                scale: "ms",
                side: 1,
                stroke: CTRL_LINE,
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
                label: t("virtual_lanes.chart.series_active"),
                scale: "lanes",
                stroke: ACTIVE_LINE,
                fill: ACTIVE_FILL,
                width: 1.5,
                paths: stepPaths,
                points: { show: false },
            },
            {
                label: t("virtual_lanes.chart.series_entry"),
                scale: "ms",
                stroke: ENTRY_LINE,
                width: 1.75,
                dash: [5, 4],
                spanGaps: false,
                points: { show: false },
            },
            {
                label: t("virtual_lanes.chart.series_controlled"),
                scale: "ms",
                stroke: CTRL_LINE,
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
    wsClient.send({ VirtualLanesHistory: { window_mins: selectedWindowMins } });
}

function requestOverrides() {
    wsClient.send({ VirtualLanesOverrides: {} });
}

function scheduleHistoryPolling() {
    if (historyTimer) {
        clearInterval(historyTimer);
    }
    const periodMs = selectedWindowMins <= 15 ? 10_000 : 30_000;
    historyTimer = setInterval(requestHistory, periodMs);
}

function onSummaryMessage(msg) {
    if (!msg || msg.event !== "AcmV2Summary") return;
    const summary = normalizeVirtualLanesSummary(msg.data);
    latestSummary = summary;

    if (!howToAutoEvaluated) {
        howToAutoEvaluated = true;
        if (!userToggledHowTo && !summary.globalDefaultEnabled && summary.activeLanes.length === 0) {
            setHowToOpen(true);
        }
    }

    renderHeaderControls(summary);
    renderKpiCards(summary);
    renderInsightPanel(summary);
    renderActiveLanesTable(summary);
}

function bindEvents() {
    document.getElementById("vlActionAlertClose")?.addEventListener("click", () => {
        showActionAlert("");
    });

    const howToBtn = document.getElementById("vlHowToBtn");
    const howToClose = document.getElementById("vlHowToClose");
    howToBtn?.addEventListener("click", () => {
        userToggledHowTo = true;
        const card = document.getElementById("vlHowToCard");
        setHowToOpen(card?.classList.contains("d-none"));
    });
    howToClose?.addEventListener("click", () => {
        userToggledHowTo = true;
        setHowToOpen(false);
    });

    // Clicking the override chip jumps straight to the Overrides tab
    document.getElementById("vlOverridesChip")?.addEventListener("click", () => {
        const tabBtn = document.getElementById("vlTabOverridesBtn");
        if (tabBtn && window.bootstrap?.Tab) {
            window.bootstrap.Tab.getOrCreateInstance(tabBtn).show();
        } else {
            tabBtn?.click();
        }
    });

    // Master fleet-wide live toggle
    const masterSwitch = document.getElementById("vlGlobalSwitch");
    masterSwitch?.addEventListener("change", () => {
        if (!isAdmin || globalToggleBusy) return;
        const desired = Boolean(masterSwitch.checked);
        globalToggleBusy = true;
        masterSwitch.disabled = true;
        // translatable: false — WebSocket response event name
        listenOnce("SetVirtualLanesDefaultResult", (msg) => {
            globalToggleBusy = false;
            masterSwitch.disabled = false;
            if (!msg || !msg.ok) {
                masterSwitch.checked = !desired;
                showActionAlert(
                    msg?.message || t("virtual_lanes.alert.update_failed"),
                    "danger",
                );
                return;
            }
            masterSwitch.checked = Boolean(msg.enabled);
            showActionAlert(
                msg.enabled
                    ? t("virtual_lanes.alert.global_enabled")
                    : t("virtual_lanes.alert.global_opt_in"),
                msg.enabled ? "success" : "info",
            );
            requestOverrides();
        });
        wsClient.send({ SetVirtualLanesDefault: { enabled: desired } });
    });

    // History window buttons (15m / 1h / 24h)
    document.querySelectorAll("[data-vl-window]").forEach((btn) => {
        btn.addEventListener("click", () => {
            const mins = Number(btn.getAttribute("data-vl-window") || 15);
            if (!Number.isFinite(mins)) return;
            selectedWindowMins = mins;
            document.querySelectorAll("[data-vl-window]").forEach((other) => {
                other.classList.toggle("active", other === btn);
            });
            requestHistory();
            scheduleHistoryPolling();
        });
    });

    // Active lanes table filters
    for (const id of [
        "vlActiveSearch",
        "vlDirectionFilter",
        "vlStateFilter",
        "vlParentFilter",
        "vlSortSelect",
    ]) {
        const el = document.getElementById(id);
        const evt = id === "vlActiveSearch" ? "input" : "change";
        el?.addEventListener(evt, () => {
            if (latestSummary) {
                renderInsightPanel(latestSummary);
                renderActiveLanesTable(latestSummary);
            }
        });
    }

    // Tab 2 quick subscriber lookup
    const lookupInput = document.getElementById("vlCircuitLookupInput");
    lookupInput?.addEventListener("input", () => {
        const term = lookupInput.value.trim();
        if (lookupDebounceTimer) clearTimeout(lookupDebounceTimer);
        if (term.length < 3) {
            lastLookupTerm = "";
            const box = document.getElementById("vlCircuitLookupResults");
            if (box) {
                box.classList.add("d-none");
                box.replaceChildren();
            }
            return;
        }
        lookupDebounceTimer = setTimeout(() => {
            lastLookupTerm = term;
            wsClient.send({ Search: { term } });
        }, 220);
    });

    // Persistent WS listeners for History, Overrides, and SearchResults
    // translatable: false — WebSocket event name
    wsClient.on("VirtualLanesHistory", (msg) => {
        if (!msg?.data) return;
        if (Number(msg.data.window_mins) !== selectedWindowMins) return;
        latestHistoryPoints = Array.isArray(msg.data.points) ? msg.data.points : [];
        renderHistoryChart(latestHistoryPoints);
    });

    // translatable: false — WebSocket event name
    wsClient.on("VirtualLanesOverrides", (msg) => {
        if (!msg?.data) return;
        latestOverrides = msg.data;
        renderOverridesTab(latestOverrides);
    });

    // translatable: false — WebSocket event name
    wsClient.on("SearchResults", (msg) => {
        if (!msg || !lastLookupTerm || msg.term !== lastLookupTerm) return;
        renderLookupResults(msg.results || []);
    });

    // Responsive uPlot resizing & theme switching
    const chartWrap = document.getElementById("vlHistoryChartWrap");
    if (chartWrap && typeof ResizeObserver === "function") {
        chartResizeObserver = new ResizeObserver(() => {
            if (latestHistoryPoints.length >= 2) {
                renderHistoryChart(latestHistoryPoints);
            }
        });
        chartResizeObserver.observe(chartWrap);
    }

    const themeObserver = new MutationObserver(() => {
        if (latestHistoryPoints.length >= 2) {
            renderHistoryChart(latestHistoryPoints);
        }
    });
    themeObserver.observe(document.documentElement, {
        attributes: true,
        attributeFilter: ["data-bs-theme"],
    });
}

function init() {
    bindEvents();

    // Check admin capability first so write controls unlock cleanly.
    // translatable: false — WebSocket event name
    listenOnce("AdminCheck", (msg) => {
        isAdmin = Boolean(msg && msg.ok);
        if (latestSummary) {
            renderHeaderControls(latestSummary);
            renderActiveLanesTable(latestSummary);
        }
        if (latestOverrides) {
            renderOverridesTab(latestOverrides);
        } else {
            renderOverridesTab({ global_default_enabled: false, overrides: [] });
        }
    });
    wsClient.send({ AdminCheck: {} });

    // Subscribe to live 1 Hz ACM v2 summary + load initial history and overrides.
    // translatable: false — WebSocket channel name
    subscribeWS(["AcmV2Summary"], onSummaryMessage);
    requestHistory();
    requestOverrides();
    scheduleHistoryPolling();
}

init();
