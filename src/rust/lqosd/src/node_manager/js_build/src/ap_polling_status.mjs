// Shared renderer for GET /local-api/ap-polling.
//
// The Poller page owns the full table; the integration settings page links to
// it. Keeping one renderer here means the unavailable states, badges and
// not-polled reasons cannot drift between the two entry points.

import {
    capacitySourceBadge,
    driftClass,
    driftText,
    isUnavailable,
    statusBadge,
    summaryCounts,
    unavailableKey,
} from "./config/ap_polling.mjs";
import {formatDateTime, formatNumber} from "./i18n/format.js";
import {t} from "./i18n/index.js";

export const AP_POLLING_REFRESH_MS = 60000;

// The catalog scanner only sees literal keys, so these switches are also the
// single place where the renderer's dynamic keys are declared.
function apCapacitySourceTitle(token) {
    switch (token) {
        case "phy": return t("config.integration.ap_polling.source.phy");
        case "per_sm_rate": return t("config.integration.ap_polling.source.per_sm_rate");
        case "crm": return t("config.integration.ap_polling.source.crm");
        default: return t("config.integration.ap_polling.source.unknown");
    }
}

function apStateLabel(token) {
    switch (token) {
        case "ok": return t("config.integration.ap_polling.state.ok");
        case "failing": return t("config.integration.ap_polling.state.failing");
        case "not_polled": return t("poller.state.not_polled");
        default: return t("config.integration.ap_polling.state.observing");
    }
}

function apUnavailableMessage(reasons) {
    switch (unavailableKey(reasons)) {
        case "config.integration.ap_polling.unavailable.not_started":
            return t("config.integration.ap_polling.unavailable.not_started");
        case "config.integration.ap_polling.unavailable.disabled":
            return t("config.integration.ap_polling.unavailable.disabled");
        case "config.integration.ap_polling.unavailable.pending":
            return t("config.integration.ap_polling.unavailable.pending");
        case "config.integration.ap_polling.unavailable.stopped":
            return t("config.integration.ap_polling.unavailable.stopped");
        case "config.integration.ap_polling.unavailable.request_failed":
            return t("config.integration.ap_polling.unavailable.request_failed");
        default:
            return t("config.integration.ap_polling.unavailable.unknown", {
                reason: (reasons || [])[0] || "",
            });
    }
}

/** The catalog key for one API not-polled reason token. */
export function notPolledReasonKey(reason) {
    // translatable: false — these are API reason tokens, not labels
    switch (reason) {
        case "integration_capacity": return "poller.reason.integration_capacity";
        case "no_management_ip": return "poller.reason.no_management_ip";
        case "unsupported_model": return "poller.reason.unsupported_model";
        case "snmpv3_unsupported": return "poller.reason.snmpv3_unsupported";
        default: return "poller.reason.unknown";
    }
}

function notPolledReasonText(reason) {
    // The literal calls are also how the catalog scanner sees these keys.
    switch (reason) {
        case "integration_capacity": return t("poller.reason.integration_capacity");
        case "no_management_ip": return t("poller.reason.no_management_ip");
        case "unsupported_model": return t("poller.reason.unsupported_model");
        case "snmpv3_unsupported": return t("poller.reason.snmpv3_unsupported");
        default: return t("poller.reason.unknown", {reason});
    }
}

function polledDeviceRow(device) {
    const row = document.createElement("tr");

    const deviceCell = document.createElement("td");
    const node = document.createElement("div");
    node.className = "fw-semibold";
    node.textContent = device.node_id || "—";
    const meta = document.createElement("div");
    meta.className = "small text-muted";
    meta.textContent = [device.model, device.mgmt_ip].filter(Boolean).join(" · ") || "—";
    deviceCell.append(node, meta);
    row.appendChild(deviceCell);

    const adapterCell = document.createElement("td");
    adapterCell.textContent = device.adapter_id || "—";
    row.appendChild(adapterCell);

    const capacityCell = document.createElement("td");
    if (typeof device.capacity_mbps === "number" && Number.isFinite(device.capacity_mbps)) {
        capacityCell.appendChild(document.createTextNode(
            formatNumber(device.capacity_mbps, {maximumFractionDigits: 1}),
        ));
        capacityCell.appendChild(document.createTextNode(" "));
    } else {
        capacityCell.appendChild(document.createTextNode("—"));
        capacityCell.appendChild(document.createTextNode(" "));
    }
    const source = capacitySourceBadge(device.capacity_source);
    const badge = document.createElement("span");
    badge.className = `badge ${source.className}`;
    badge.textContent = source.token;
    badge.title = apCapacitySourceTitle(source.token);
    capacityCell.appendChild(badge);
    row.appendChild(capacityCell);

    const numberCell = (value) => {
        const cell = document.createElement("td");
        cell.textContent = typeof value === "number" && Number.isFinite(value)
            ? formatNumber(value)
            : "—";
        return cell;
    };
    row.appendChild(numberCell(device.station_count));
    row.appendChild(numberCell(device.crm_pinned_count));

    const driftCell = document.createElement("td");
    driftCell.textContent = driftText(device.drift_delta);
    driftCell.className = driftClass(device.drift_delta);
    row.appendChild(driftCell);

    const lastPollCell = document.createElement("td");
    lastPollCell.textContent = Number(device.last_poll) > 0
        ? formatDateTime(Number(device.last_poll) * 1000)
        : "—";
    row.appendChild(lastPollCell);

    const stateCell = document.createElement("td");
    const state = statusBadge(device.state);
    const stateBadge = document.createElement("span");
    stateBadge.className = `badge ${state.className}`;
    stateBadge.textContent = apStateLabel(state.token);
    stateCell.appendChild(stateBadge);
    if (device.state === "not_polled" && device.not_polled_reason) {
        const reason = document.createElement("div");
        reason.className = "small text-muted";
        reason.textContent = notPolledReasonText(device.not_polled_reason);
        stateCell.appendChild(reason);
    }
    row.appendChild(stateCell);

    return row;
}

/** Render one endpoint document into the Poller page's fixed element ids. */
export function renderApPolling(payload) {
    const box = document.getElementById("apPollingUnavailable");
    const table = document.getElementById("apPollingTable");
    const line = document.getElementById("apPollingStatusLine");
    const body = document.getElementById("apPollingRows");
    if (!box || !table || !line || !body) return;

    if (isUnavailable(payload)) {
        table.classList.add("d-none");
        box.classList.remove("d-none");
        const reasons = Array.isArray(payload?.unavailable_reasons) ? payload.unavailable_reasons : [];
        box.textContent = apUnavailableMessage(reasons);
        line.textContent = "";
        body.innerHTML = "";
        return;
    }

    box.classList.add("d-none");
    table.classList.remove("d-none");
    body.innerHTML = "";
    const devices = Array.isArray(payload.devices) ? payload.devices : [];
    if (devices.length === 0) {
        line.textContent = t("poller.status.empty");
        return;
    }
    for (const device of devices) {
        body.appendChild(polledDeviceRow(device));
    }
    line.textContent = t("poller.summary", summaryCounts(payload.aggregate));
}

/** Fetch and render one sweep. */
export async function refreshApPolling() {
    try {
        const response = await fetch("/local-api/ap-polling", {
            method: "GET",
            // translatable: false — "Accept" is an HTTP header name, not a label
            headers: {"Accept": "application/json"},
            credentials: "same-origin",
        });
        if (!response.ok) {
            renderApPolling({state: "unavailable", unavailable_reasons: ["request_failed"]});
            return;
        }
        renderApPolling(await response.json());
    } catch {
        renderApPolling({state: "unavailable", unavailable_reasons: ["request_failed"]});
    }
}

/** Wire the refresh button and the periodic refresh for the Poller page. */
export function startApPollingStatus(intervalMs = AP_POLLING_REFRESH_MS) {
    document.getElementById("apPollingRefresh")?.addEventListener("click", refreshApPolling);
    refreshApPolling();
    setInterval(refreshApPolling, intervalMs);
}
