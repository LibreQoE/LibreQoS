// Pure DOM builder/updater for the ACM v2 Active Virtual Lanes dashboard table.
// Re-syncs rows in place so 1 Hz WebSocket updates preserve scroll position.

import {
    acmLaneStateBadge,
    acmLaneStateLabel,
    formatAcmBps,
    formatAcmUs,
} from "../circuit_acm.mjs";

function defaultTranslate(key, vars) {
    if (typeof globalThis.t === "function") {
        return globalThis.t(key, vars);
    }
    return key;
}

// Static literal catalog references for i18n/extract.mjs.
function acmV2TableCatalogKeyRefs() {
    return [
        t("dashlet.acm_v2_lanes.status.enabled"),
        t("dashlet.acm_v2_lanes.status.disabled"),
        t("dashlet.acm_v2_lanes.summary.active"),
        t("dashlet.acm_v2_lanes.summary.shared_nodes"),
        t("dashlet.acm_v2_lanes.empty.disabled"),
        t("dashlet.acm_v2_lanes.empty.none_active"),
        t("dashlet.acm_v2_lanes.shared_banner"),
        t("dashlet.acm_v2_lanes.col.circuit"),
        t("dashlet.acm_v2_lanes.col.parent"),
        t("dashlet.acm_v2_lanes.col.state"),
        t("dashlet.acm_v2_lanes.col.rate"),
        t("dashlet.acm_v2_lanes.col.achieved"),
        t("dashlet.acm_v2_lanes.col.rtt"),
        t("dashlet.acm_v2_lanes.col.flows"),
        t("dashlet.acm_v2_lanes.col.aqm"),
        t("common.table.download"),
        t("common.table.upload"),
    ];
}

export function normalizeAcmV2Summary(data) {
    return {
        enabled: Boolean(data?.enabled),
        trackedDirs: Number(data?.tracked_dirs ?? 0),
        sharedNodeSignals: Number(data?.shared_node_signals ?? 0),
        activeLanes: Array.isArray(data?.active_lanes) ? data.active_lanes : [],
        sharedNodes: Array.isArray(data?.shared_nodes) ? data.shared_nodes : [],
    };
}

export function renderAcmV2SummaryView(container, rawData, doc = document, translate = defaultTranslate) {
    if (!container) {
        return;
    }
    const summary = normalizeAcmV2Summary(rawData);

    // Header summary bar
    const header = doc.createElement("div");
    header.className = "d-flex flex-wrap align-items-center gap-2 mb-2";

    const statusBadge = doc.createElement("span");
    statusBadge.className = summary.enabled
        ? "badge text-bg-success"
        : "badge text-bg-info";
    statusBadge.textContent = summary.enabled
        ? translate("dashlet.acm_v2_lanes.status.enabled")
        : translate("dashlet.acm_v2_lanes.status.disabled");
    header.appendChild(statusBadge);

    const activePill = doc.createElement("span");
    activePill.className = "small text-body-secondary";
    activePill.textContent = `${translate("dashlet.acm_v2_lanes.summary.active")}: ${summary.activeLanes.length}`;
    header.appendChild(activePill);

    const sharedPill = doc.createElement("span");
    sharedPill.className = summary.sharedNodes.length > 0
        ? "badge text-bg-warning"
        : "small text-body-secondary";
    sharedPill.textContent = `${translate("dashlet.acm_v2_lanes.summary.shared_nodes")}: ${summary.sharedNodes.length}`;
    header.appendChild(sharedPill);

    const nodes = [header];

    // Optional Shared AP/OLT congestion strip
    if (summary.sharedNodes.length > 0) {
        const alert = doc.createElement("div");
        alert.className = "alert alert-warning py-1 px-2 mb-2 small";
        const names = summary.sharedNodes
            .map((n) => `${n.node_name || `#${n.node_id}`}`)
            .join(", ");
        alert.textContent = `${translate("dashlet.acm_v2_lanes.shared_banner")}: ${names}`;
        nodes.push(alert);
    }

    // Empty state (still renders the active table in per-circuit opt-in mode!)
    if (summary.activeLanes.length === 0) {
        const empty = doc.createElement("div");
        empty.className = "small text-body-secondary py-2";
        empty.textContent = summary.enabled
            ? translate("dashlet.acm_v2_lanes.empty.none_active")
            : translate("dashlet.acm_v2_lanes.empty.disabled");
        nodes.push(empty);
        container.replaceChildren(...nodes);
        return;
    }

    // Active Virtual Lanes table
    const table = doc.createElement("table");
    table.className = "dash-table lqos-table lqos-table-compact small table table-sm align-middle mb-0";

    const thead = doc.createElement("thead");
    const headRow = doc.createElement("tr");
    const columns = [
        { key: "dashlet.acm_v2_lanes.col.circuit", align: "" },
        { key: "dashlet.acm_v2_lanes.col.parent", align: "" },
        { key: "dashlet.acm_v2_lanes.col.state", align: "" },
        { key: "dashlet.acm_v2_lanes.col.rate", align: "text-end" },
        { key: "dashlet.acm_v2_lanes.col.achieved", align: "text-end" },
        { key: "dashlet.acm_v2_lanes.col.rtt", align: "text-end" },
        { key: "dashlet.acm_v2_lanes.col.flows", align: "text-end" },
        { key: "dashlet.acm_v2_lanes.col.aqm", align: "text-end" },
    ];
    for (const col of columns) {
        const th = doc.createElement("th");
        if (col.align) {
            th.className = col.align;
        }
        th.textContent = translate(col.key);
        headRow.appendChild(th);
    }
    thead.appendChild(headRow);
    table.appendChild(thead);

    const tbody = doc.createElement("tbody");
    for (const item of summary.activeLanes) {
        const lane = item.lane ?? {};
        const tr = doc.createElement("tr");

        const tdCircuit = doc.createElement("td");
        if (item.circuit_id && !String(item.circuit_id).startsWith("#")) {
            const link = doc.createElement("a");
            link.href = `circuit.html?id=${encodeURIComponent(item.circuit_id)}`;
            link.className = "redactable";
            link.textContent = item.circuit_name || item.circuit_id;
            tdCircuit.appendChild(link);
        } else {
            tdCircuit.textContent = item.circuit_name || item.circuit_id || "—";
        }
        tr.appendChild(tdCircuit);

        const tdParent = doc.createElement("td");
        tdParent.className = "redactable text-body-secondary";
        tdParent.textContent = item.parent_node || "—";
        tr.appendChild(tdParent);

        const tdState = doc.createElement("td");
        const badge = doc.createElement("span");
        badge.className = `badge ${acmLaneStateBadge(lane.state)}`;
        badge.textContent = acmLaneStateLabel(lane.state, translate);
        tdState.appendChild(badge);
        const isUp = (item.direction || lane.direction) === "upload";
        const dirBadge = doc.createElement("span");
        dirBadge.className = isUp
            ? "badge text-bg-info ms-1"
            : "badge text-bg-secondary ms-1";
        dirBadge.textContent = isUp ? "↑" : "↓";
        dirBadge.title = isUp
            ? translate("common.table.upload")
            : translate("common.table.download");
        tdState.appendChild(dirBadge);
        tr.appendChild(tdState);

        const tdRate = doc.createElement("td");
        tdRate.className = "text-end";
        tdRate.textContent = `${formatAcmBps(lane.lane_rate_bps)} / ${formatAcmBps(lane.plan_rate_bps)}`;
        tr.appendChild(tdRate);

        const tdAchieved = doc.createElement("td");
        tdAchieved.className = "text-end";
        tdAchieved.textContent = formatAcmBps(lane.achieved_bps);
        tr.appendChild(tdAchieved);

        const tdRtt = doc.createElement("td");
        tdRtt.className = "text-end";
        tdRtt.textContent = `${formatAcmUs(lane.base_rtt_us)} (+${formatAcmUs(lane.delta_rtt_us)})`;
        tr.appendChild(tdRtt);

        const tdFlows = doc.createElement("td");
        tdFlows.className = "text-end";
        tdFlows.textContent = `${lane.member_flows ?? 0}`;
        tr.appendChild(tdFlows);

        const tdAqm = doc.createElement("td");
        tdAqm.className = "text-end";
        tdAqm.textContent = `${lane.aqm_marks ?? 0} / ${lane.aqm_drops ?? 0}`;
        tr.appendChild(tdAqm);

        tbody.appendChild(tr);
    }
    table.appendChild(tbody);
    nodes.push(table);
    container.replaceChildren(...nodes);
}
