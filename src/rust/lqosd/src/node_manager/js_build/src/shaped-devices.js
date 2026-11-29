import {clearDiv, formatLastSeen} from "./helpers/builders";
import {get_ws_client} from "./pubsub/ws";
import {
    formatRetransmit,
    formatRtt,
    formatThroughput,
    retransmitFractionFromSample,
} from "./helpers/scaling";
import {colorByQoqScore} from "./helpers/color_scales";
import {toNumber} from "./lq_js_common/helpers/scaling";
import {t, tAttr, tn} from "./i18n/index.js";
import {pageWindow} from "./ui/pagination.mjs";
import {formatOrDash, rowKey} from "./ui/format.mjs";

let shapedDevices = [];
let devicesPerPage = 50;
let page = 0;
let searchTerm = "";
// translatable: false — "Static", "Dynamic" are the view-kind tokens stored and compared here, never shown
let shapedDevicesKind = "Static";
let metricElsByCircuitId = new Map();
const latestByCircuitId = new Map();
const planByCircuitId = new Map();
let totalRows = 0;
let totalCircuits = 0;
let circuitMetricsWatchSignature = null;
const wsClient = get_ws_client();
let drawer = null;
let drawerCircuitId = null;
let drawerReturnFocus = null;

function dynamicEmptyReason() {
    return t("shaped_devices.dynamic_empty");
}

function qooTooltipHtml() {
    return "<h5>" + t("shaped_devices.qoo.title") + "</h5>" +
        "<p>" + t("shaped_devices.qoo.intro") + "<br>" +
        "https://datatracker.ietf.org/doc/draft-ietf-ippm-qoo/<br>" +
        t("shaped_devices.qoo.model") + "</p>";
}

// translatable: false — "Enter" "Escape" "Error" — keyboard keys and the pubsub client's websocket event name, not UI labels
function sendWsRequest(responseEvent, request) {
    return new Promise((resolve, reject) => {
        let done = false;
        const responseHandler = (msg) => {
            if (done) return;
            done = true;
            wsClient.off(responseEvent, responseHandler);
            wsClient.off("Error", errorHandler);
            resolve(msg);
        };
        const errorHandler = (msg) => {
            if (done) return;
            done = true;
            wsClient.off(responseEvent, responseHandler);
            wsClient.off("Error", errorHandler);
            reject(msg);
        };
        wsClient.on(responseEvent, responseHandler);
        wsClient.on("Error", errorHandler);
        wsClient.send(request);
    });
}

function sendPrivateRequest(command) {
    wsClient.send({Private: command});
}

function initTooltipsWithin(rootEl) {
    if (!rootEl) return;
    if (typeof bootstrap === "undefined" || !bootstrap.Tooltip) return;
    const elements = rootEl.querySelectorAll('[data-bs-toggle="tooltip"]');
    elements.forEach((element) => {
        if (bootstrap.Tooltip.getOrCreateInstance) {
            bootstrap.Tooltip.getOrCreateInstance(element);
        } else {
            new bootstrap.Tooltip(element);
        }
    });
}

function formatPlanValue(value) {
    const asNumber = toNumber(value, 0);
    let formatted = parseFloat(asNumber).toFixed(3);
    formatted = formatted.replace(/\.?0+$/, "");
    return formatted;
}

function countCircuits() {
    return totalCircuits;
}

function updateKindTabs() {
    const staticTab = document.getElementById("sdTabStatic");
    const dynamicTab = document.getElementById("sdTabDynamic");
    if (!staticTab || !dynamicTab) {
        return;
    }
    const isDynamic = shapedDevicesKind === "Dynamic";
    staticTab.classList.toggle("active", !isDynamic);
    dynamicTab.classList.toggle("active", isDynamic);
    staticTab.setAttribute("aria-selected", (!isDynamic).toString());
    dynamicTab.setAttribute("aria-selected", isDynamic.toString());
}

function renderCounts() {
    const countEl = $("#count");
    const circuitEl = $("#countCircuit");
    if (shapedDevicesKind === "Dynamic") {
        countEl.text(tn("shaped_devices.dynamic_count", totalRows));
        circuitEl.text("");
        circuitEl.addClass("d-none");
    } else {
        countEl.text(tn("shaped_devices.device_count", totalRows));
        circuitEl.text(tn("shaped_devices.circuit_count", totalCircuits));
        circuitEl.removeClass("d-none");
    }
}

function setShapedDevicesKind(kind) {
    if (!kind || (kind !== "Static" && kind !== "Dynamic")) {
        kind = "Static";
    }
    if (shapedDevicesKind === kind) {
        return;
    }
    shapedDevicesKind = kind;
    page = 0;
    searchTerm = "";
    const searchBox = document.getElementById("sdSearch");
    if (searchBox) {
        searchBox.value = "";
    }
    circuitMetricsWatchSignature = null;
    closeDrawer();
    updateKindTabs();
    requestShapedDevicesPage();
}

function filterDevices() {
    page = 0;
    closeDrawer();
    requestShapedDevicesPage();
}

function formatQooScore(score0to100, fallback = "-") {
    if (score0to100 === null || score0to100 === undefined) {
        return fallback;
    }
    const numeric = Number(score0to100);
    if (!Number.isFinite(numeric) || numeric === 255) {
        return fallback;
    }
    const clamped = Math.min(100, Math.max(0, Math.round(numeric)));
    const color = colorByQoqScore(clamped);
    return "<span class='lqos-metric-inline'><span class='lqos-dot' style='background-color: " + color + "'></span><span class='lqos-num'>" + clamped + "</span></span>";
}

function formatRttFromNanosOpt(nanosOpt, fallback = "-") {
    if (nanosOpt === null || nanosOpt === undefined) {
        return fallback;
    }
    const nanos = toNumber(nanosOpt, 0);
    if (!Number.isFinite(nanos) || nanos <= 0) {
        return fallback;
    }
    return formatRtt(nanos / 1_000_000.0);
}

function formatIpAddress(address, family) {
    if (address === null || address === undefined) return "";
    if (Array.isArray(address)) {
        if (family === 4 && address.length === 4) {
            return address.map((part) => String(part)).join(".");
        }
        if (family === 6) {
            if (address.length === 16) {
                const groups = [];
                for (let i = 0; i < 16; i += 2) {
                    const high = Number(address[i]) || 0;
                    const low = Number(address[i + 1]) || 0;
                    const value = ((high << 8) | low) >>> 0;
                    groups.push(value.toString(16));
                }
                return groups.join(":");
            }
            if (address.length === 8) {
                return address.map((part) => Number(part).toString(16)).join(":");
            }
            return address.map((part) => String(part)).join(":");
        }
        return address.map((part) => String(part)).join(".");
    }
    return String(address);
}

function formatIpTuple(tuple, defaultPrefix) {
    if (!tuple || tuple.length === 0) return "";
    const family = defaultPrefix === 128 ? 6 : 4;
    const addr = formatIpAddress(tuple[0], family);
    const prefix = Number.isFinite(tuple[1]) ? tuple[1] : defaultPrefix;
    if (!addr) return "";
    return `${addr}/${prefix}`;
}

function deviceIpStrings(device) {
    const ips = [];
    if (Array.isArray(device.ipv4)) {
        device.ipv4.forEach((ip) => {
            const formatted = formatIpTuple(ip, 32);
            if (formatted) ips.push(formatted);
        });
    }
    if (Array.isArray(device.ipv6)) {
        device.ipv6.forEach((ip) => {
            const formatted = formatIpTuple(ip, 128);
            if (formatted) ips.push(formatted);
        });
    }
    return ips;
}

function registerMetricEl(circuitId, metricName, el) {
    if (!circuitId || circuitId === "") return;
    let metrics = metricElsByCircuitId.get(circuitId);
    if (!metrics) {
        metrics = {};
        metricElsByCircuitId.set(circuitId, metrics);
    }
    if (!metrics[metricName]) {
        metrics[metricName] = [];
    }
    metrics[metricName].push(el);
}

function updateMetricHtml(circuitId, metricName, html) {
    const metrics = metricElsByCircuitId.get(circuitId);
    if (!metrics || !metrics[metricName]) return;
    metrics[metricName].forEach((el) => {
        el.innerHTML = html;
    });
}

function updateMetricText(circuitId, metricName, text) {
    const metrics = metricElsByCircuitId.get(circuitId);
    if (!metrics || !metrics[metricName]) return;
    metrics[metricName].forEach((el) => {
        el.innerText = text;
    });
}

function applyCircuitUpdate(device) {
    if (!device || !device.circuit_id) return;
    const circuitId = device.circuit_id;
    latestByCircuitId.set(circuitId, device);
    const plan = planByCircuitId.get(circuitId) || {down: 0, up: 0};
    const staleSuffix = device.stale
        ? ` <span class="badge text-bg-warning" title="${tAttr("shaped_devices.stale_title")}">${t("shaped_devices.stale")}</span>`
        : "";

    updateMetricText(circuitId, "lastSeen", formatLastSeen(device.last_seen_nanos));
    updateMetricHtml(
        circuitId,
        "tpDown",
        formatThroughput(toNumber(device.bytes_per_second?.down, 0) * 8, toNumber(plan.down, 0)) + staleSuffix,
    );
    updateMetricHtml(
        circuitId,
        "tpUp",
        formatThroughput(toNumber(device.bytes_per_second?.up, 0) * 8, toNumber(plan.up, 0)) + staleSuffix,
    );
    updateMetricHtml(
        circuitId,
        "rttDown",
        formatRttFromNanosOpt(device.rtt_current_p50_nanos ? device.rtt_current_p50_nanos.down : null),
    );
    updateMetricHtml(
        circuitId,
        "rttUp",
        formatRttFromNanosOpt(device.rtt_current_p50_nanos ? device.rtt_current_p50_nanos.up : null),
    );
    updateMetricHtml(circuitId, "qooDown", formatQooScore(device.qoo ? device.qoo.down : null));
    updateMetricHtml(circuitId, "qooUp", formatQooScore(device.qoo ? device.qoo.up : null));

    const fractionDown = retransmitFractionFromSample(device.tcp_retransmit_sample?.down);
    const fractionUp = retransmitFractionFromSample(device.tcp_retransmit_sample?.up);
    updateMetricHtml(circuitId, "reXmitDown", formatRetransmit(fractionDown));
    updateMetricHtml(circuitId, "reXmitUp", formatRetransmit(fractionUp));
}

function makeMetricValue(circuitId, metricName) {
    const span = document.createElement("span");
    span.innerHTML = "-";
    registerMetricEl(circuitId, metricName, span);
    return span;
}

function buildIdentityCell(device) {
    const wrapper = document.createElement("div");
    wrapper.style.minWidth = "0";

    if (device.circuit_id) {
        const circuitLink = document.createElement("a");
        circuitLink.href = "circuit.html?id=" + encodeURI(device.circuit_id);
        circuitLink.classList.add("redactable", "fw-semibold");
        circuitLink.innerText = device.circuit_name || t("shaped_devices.unknown_circuit");
        circuitLink.addEventListener("click", (event) => event.stopPropagation());
        wrapper.appendChild(circuitLink);

        if (device.device_name) {
            const deviceName = document.createElement("div");
            deviceName.className = "small text-body-secondary redactable";
            deviceName.innerText = device.device_name;
            wrapper.appendChild(deviceName);
        }
    } else {
        const circuitName = document.createElement("div");
        circuitName.classList.add("fw-semibold");
        circuitName.innerText = device.circuit_name || t("shaped_devices.unknown_circuit");
        wrapper.appendChild(circuitName);
    }

    return wrapper;
}

function buildEffectiveCell(device) {
    const wrapper = document.createElement("div");
    wrapper.className = "lqos-metric-pair";
    const add = (labelText, metricName) => {
        const line = document.createElement("span");
        line.className = "lqos-metric-pair-item";
        const label = document.createElement("span");
        label.className = "lqos-metric-pair-label";
        label.innerText = labelText;
        line.appendChild(label);
        line.appendChild(makeMetricValue(device.circuit_id, metricName));
        wrapper.appendChild(line);
    };
    add(t("common.table.dl"), "tpDown");
    add(t("common.table.ul"), "tpUp");
    return wrapper;
}

function buildSourceStateCell(device) {
    const wrapper = document.createElement("span");
    wrapper.className = "lqos-source-state";
    const dot = document.createElement("span");
    dot.className = "lqos-source-dot " + (shapedDevicesKind === "Dynamic" ? "dynamic" : "static");
    wrapper.appendChild(dot);
    const label = document.createElement("span");
    label.innerText = shapedDevicesKind === "Dynamic"
        ? t("shaped_devices.source.dynamic")
        : t("shaped_devices.source.static");
    wrapper.appendChild(label);
    const latest = latestByCircuitId.get(device.circuit_id);
    if (latest && latest.stale) {
        const stale = document.createElement("span");
        stale.className = "badge text-bg-warning ms-1";
        stale.title = tAttr("shaped_devices.stale_title");
        stale.innerText = t("shaped_devices.stale");
        wrapper.appendChild(stale);
    }
    return wrapper;
}

function buildIpMacCell(device) {
    const ips = deviceIpStrings(device);
    const parts = [];
    if (ips.length > 0) {
        parts.push(ips[0]);
        if (ips.length > 1) parts.push("+" + (ips.length - 1));
    }
    if (device.mac) parts.push(device.mac);
    const wrapper = document.createElement("div");
    wrapper.className = "redactable";
    wrapper.innerText = parts.length > 0 ? parts.join(" · ") : "-";
    return wrapper;
}

function buildActionsCell(device) {
    const wrapper = document.createElement("div");
    wrapper.className = "lqos-row-actions";
    const detail = document.createElement("button");
    detail.type = "button";
    detail.className = "btn btn-sm btn-outline-secondary";
    detail.innerText = t("common.table.details");
    detail.addEventListener("click", (event) => {
        event.stopPropagation();
        openDrawer(device);
    });
    wrapper.appendChild(detail);

    if (device.circuit_id) {
        const open = document.createElement("a");
        open.className = "btn btn-sm btn-outline-secondary";
        open.href = "circuit.html?id=" + encodeURI(device.circuit_id);
        open.innerText = t("shaped_devices.open_circuit");
        open.addEventListener("click", (event) => event.stopPropagation());
        wrapper.appendChild(open);
    }
    return wrapper;
}

function buildTableRow(device) {
    const tr = document.createElement("tr");
    tr.className = "lqos-row-clickable";
    tr.tabIndex = 0;
    if (device.circuit_id) {
        tr.dataset.circuitId = rowKey(device);
    }

    const identityTd = document.createElement("td");
    identityTd.appendChild(buildIdentityCell(device));
    tr.appendChild(identityTd);

    const parentTd = document.createElement("td");
    parentTd.className = "redactable";
    parentTd.innerText = formatOrDash(device.parent_node);
    parentTd.title = device.parent_node || "";
    tr.appendChild(parentTd);

    const planTd = document.createElement("td");
    planTd.className = "lqos-num";
    planTd.innerText = `${formatPlanValue(device.download_max_mbps)} / ${formatPlanValue(device.upload_max_mbps)}` + " " + "Mbps";
    tr.appendChild(planTd);

    const effectiveTd = document.createElement("td");
    effectiveTd.appendChild(buildEffectiveCell(device));
    tr.appendChild(effectiveTd);

    const sourceTd = document.createElement("td");
    sourceTd.appendChild(buildSourceStateCell(device));
    tr.appendChild(sourceTd);

    const ipTd = document.createElement("td");
    ipTd.appendChild(buildIpMacCell(device));
    tr.appendChild(ipTd);

    const actionsTd = document.createElement("td");
    actionsTd.appendChild(buildActionsCell(device));
    tr.appendChild(actionsTd);

    tr.addEventListener("click", () => openDrawer(device));
    tr.addEventListener("keydown", (event) => {
        if (event.target.closest("button") || event.target.closest("a")) return;
        // translatable: false — "Enter" is the keyboard event key compared against, not a label
        if (event.key === "Enter") {
            event.preventDefault();
            openDrawer(device);
        }
    });
    return tr;
}

function ensureDrawer() {
    if (drawer) return drawer;
    drawer = document.createElement("div");
    drawer.className = "lqos-drawer";
    drawer.id = "sdDrawer";
    drawer.hidden = true;
    drawer.addEventListener("click", (event) => {
        if (event.target === drawer) closeDrawer();
    });

    const panel = document.createElement("div");
    panel.className = "lqos-drawer-panel";
    panel.setAttribute("role", "dialog");
    panel.setAttribute("aria-modal", "true");
    panel.setAttribute("aria-labelledby", "sdDrawerTitle");
    drawer.appendChild(panel);
    document.body.appendChild(drawer);
    return drawer;
}

function drawerSection(title, builder) {
    const section = document.createElement("section");
    section.className = "lqos-drawer-section";
    const heading = document.createElement("h3");
    heading.className = "lqos-drawer-section-title";
    heading.innerText = title;
    section.appendChild(heading);
    builder(section);
    return section;
}

function drawerKv(section, rows) {
    const grid = document.createElement("div");
    grid.className = "lqos-drawer-kv";
    rows.forEach(([key, value]) => {
        const k = document.createElement("span");
        k.className = "k";
        k.innerText = key;
        const v = document.createElement("span");
        v.className = "v";
        if (value instanceof Node) {
            v.appendChild(value);
        } else {
            v.innerText = value;
        }
        grid.appendChild(k);
        grid.appendChild(v);
    });
    section.appendChild(grid);
}

function metricValue(circuitId, metricName) {
    const span = document.createElement("span");
    span.innerHTML = "-";
    registerMetricEl(circuitId, metricName, span);
    return span;
}

function buildDrawerContent(device) {
    const panel = drawer.querySelector(".lqos-drawer-panel");
    clearDiv(panel);

    const header = document.createElement("div");
    header.className = "lqos-drawer-header";
    const titleWrap = document.createElement("div");
    const title = document.createElement("h2");
    title.className = "lqos-drawer-title";
    title.id = "sdDrawerTitle";
    title.innerText = device.circuit_name || t("shaped_devices.unknown_circuit");
    const subtitle = document.createElement("p");
    subtitle.className = "lqos-drawer-subtitle";
    subtitle.innerText = [device.device_name, device.circuit_id].filter(Boolean).join(" · ");
    titleWrap.appendChild(title);
    titleWrap.appendChild(subtitle);

    const close = document.createElement("button");
    close.type = "button";
    close.className = "btn-close";
    close.setAttribute("aria-label", t("common.action.close"));
    close.addEventListener("click", closeDrawer);
    header.appendChild(titleWrap);
    header.appendChild(close);
    panel.appendChild(header);

    const latest = latestByCircuitId.get(device.circuit_id) || null;
    const staleBadge = latest && latest.stale ? t("shaped_devices.stale") : "";

    panel.appendChild(drawerSection(t("common.table.plan"), (section) => {
        drawerKv(section, [
            [t("common.table.parent"), formatOrDash(device.parent_node)],
            ["DL", `${formatPlanValue(device.download_min_mbps)} - ${formatPlanValue(device.download_max_mbps)}` + " " + "Mbps"],
            ["UL", `${formatPlanValue(device.upload_min_mbps)} - ${formatPlanValue(device.upload_max_mbps)}` + " " + "Mbps"],
            [t("shaped_devices.column.source_state"), staleBadge
                ? `${shapedDevicesKind === "Dynamic" ? t("shaped_devices.source.dynamic") : t("shaped_devices.source.static")} · ${staleBadge}`
                : (shapedDevicesKind === "Dynamic" ? t("shaped_devices.source.dynamic") : t("shaped_devices.source.static"))],
            [t("common.table.last_seen"), metricValue(device.circuit_id, "lastSeen")],
        ]);
    }));

    panel.appendChild(drawerSection(t("shaped_devices.section.metrics"), (section) => {
        const heading = section.querySelector(".lqos-drawer-section-title");
        const info = document.createElement("i");
        info.className = "fas fa-info-circle ms-1";
        info.setAttribute("data-bs-toggle", "tooltip");
        info.setAttribute("data-bs-placement", "top");
        info.setAttribute("data-bs-html", "true");
        info.setAttribute("title", qooTooltipHtml());
        heading.appendChild(info);
        drawerKv(section, [
            [t("common.table.throughput") + " " + t("common.table.dl"), metricValue(device.circuit_id, "tpDown")],
            [t("common.table.throughput") + " " + t("common.table.ul"), metricValue(device.circuit_id, "tpUp")],
            [t("common.table.rtt_dl"), metricValue(device.circuit_id, "rttDown")],
            [t("common.table.rtt_ul"), metricValue(device.circuit_id, "rttUp")],
            ["QoO " + t("common.table.dl"), metricValue(device.circuit_id, "qooDown")],
            ["QoO " + t("common.table.ul"), metricValue(device.circuit_id, "qooUp")],
            [t("common.table.rxmits_dl"), metricValue(device.circuit_id, "reXmitDown")],
            [t("common.table.rxmits_ul"), metricValue(device.circuit_id, "reXmitUp")],
        ]);
    }));

    panel.appendChild(drawerSection(t("shaped_devices.section.inventory"), (section) => {
        const ips = deviceIpStrings(device);
        drawerKv(section, [
            [t("shaped_devices.field.circuit_id"), formatOrDash(device.circuit_id)],
            [t("shaped_devices.field.device_id"), formatOrDash(device.device_id)],
            [t("shaped_devices.field.mac"), formatOrDash(device.mac)],
            [t("shaped_devices.column.ip_mac"), formatOrDash(ips.join(", "))],
            [t("shaped_devices.field.comment"), formatOrDash(device.comment)],
            [t("shaped_devices.field.sqm_override"), formatOrDash(device.sqm_override)],
        ]);
    }));

    const actions = document.createElement("div");
    actions.className = "lqos-drawer-actions";
    if (device.circuit_id) {
        const open = document.createElement("a");
        open.className = "btn btn-primary";
        open.href = "circuit.html?id=" + encodeURI(device.circuit_id);
        open.innerText = t("shaped_devices.open_circuit");
        actions.appendChild(open);
    }
    panel.appendChild(actions);

    initTooltipsWithin(panel);
    applyCircuitUpdate(latest || {circuit_id: device.circuit_id});
}

function openDrawer(device) {
    if (!device) return;
    ensureDrawer();
    drawerCircuitId = device.circuit_id || null;
    drawerReturnFocus = document.activeElement;
    buildDrawerContent(device);
    drawer.hidden = false;
    const close = drawer.querySelector(".btn-close");
    close?.focus();
}

function closeDrawer() {
    if (!drawer || drawer.hidden) return;
    drawer.hidden = true;
    drawerCircuitId = null;
    if (drawerReturnFocus && typeof drawerReturnFocus.focus === "function") {
        drawerReturnFocus.focus();
    }
    drawerReturnFocus = null;
}

function currentShapedDevicesPageQuery() {
    const query = {
        page,
        page_size: devicesPerPage,
        kind: shapedDevicesKind,
    };
    if (searchTerm && searchTerm.trim() !== "") {
        query.search = searchTerm;
    }
    return query;
}

function visibleCircuitIds() {
    const seen = new Set();
    const ids = [];
    shapedDevices.forEach((device) => {
        const id = device && device.circuit_id ? String(device.circuit_id).trim() : "";
        if (!id || seen.has(id)) return;
        seen.add(id);
        ids.push(id);
    });
    return ids;
}

function requestCircuitMetricsWatch(force = false) {
    const circuitIds = visibleCircuitIds();
    const signature = JSON.stringify(circuitIds);
    if (!force && circuitMetricsWatchSignature === signature) {
        return;
    }
    circuitMetricsWatchSignature = signature;
    if (circuitIds.length === 0) {
        sendPrivateRequest({StopCircuitMetricsWatch: null});
        return;
    }
    sendPrivateRequest({
        WatchCircuitMetrics: {
            query: {
                circuit_ids: circuitIds,
            },
        },
    });
}

async function requestShapedDevicesPage() {
    try {
        const msg = await sendWsRequest("ShapedDevicesPage", {
            ShapedDevicesPage: {
                query: currentShapedDevicesPageQuery(),
            },
        });
        const data = msg && msg.data ? msg.data : {};
        shapedDevices = Array.isArray(data.rows) ? data.rows : [];
        totalRows = Number.isFinite(Number(data.total_rows)) ? Number(data.total_rows) : shapedDevices.length;
        totalCircuits = Number.isFinite(Number(data.total_circuits)) ? Number(data.total_circuits) : countCircuits();
        planByCircuitId.clear();
        shapedDevices.forEach((device) => {
            if (!device || !device.circuit_id) return;
            const current = planByCircuitId.get(device.circuit_id) || {down: 0, up: 0};
            current.down = Math.max(toNumber(current.down, 0), toNumber(device.download_max_mbps, 0));
            current.up = Math.max(toNumber(current.up, 0), toNumber(device.upload_max_mbps, 0));
            planByCircuitId.set(device.circuit_id, current);
        });
        closeDrawer();
        renderDevices();
        requestCircuitMetricsWatch(true);
        renderCounts();
    } catch (_error) {
        shapedDevices = [];
        totalRows = 0;
        totalCircuits = 0;
        page = 0;
        renderDevices();
        renderCounts();
    }
}

function ensureLayout() {
    const target = document.getElementById("deviceTable");
    if (!target) return null;

    let toolbar = document.getElementById("sdToolbar");
    let tableWrap = document.getElementById("sdTableWrap");
    let tableBody = document.getElementById("sdTableBody");
    let pager = document.getElementById("sdPager");
    let prevButton = document.getElementById("sdPrevPage");
    let nextButton = document.getElementById("sdNextPage");
    if (toolbar && tableWrap && tableBody && pager && prevButton && nextButton) {
        return {
            target,
            toolbar,
            tableBody,
            pager,
            prevButton,
            nextButton,
            searchInput: document.getElementById("sdSearch"),
            perPageSelect: document.getElementById("sdPerPage"),
        };
    }

    clearDiv(target);

    toolbar = document.createElement("div");
    toolbar.id = "sdToolbar";
    toolbar.className = "lqos-toolbar";

    const searchInput = document.createElement("input");
    searchInput.type = "search";
    searchInput.id = "sdSearch";
    searchInput.className = "form-control lqos-toolbar-search";
    searchInput.placeholder = t("shaped_devices.search_placeholder");
    searchInput.setAttribute("aria-label", t("common.search.action"));
    searchInput.value = searchTerm;
    searchInput.addEventListener("input", () => {
        searchTerm = searchInput.value;
        filterDevices();
    });
    toolbar.appendChild(searchInput);

    const perPageLabel = document.createElement("label");
    perPageLabel.className = "small text-body-secondary";
    perPageLabel.htmlFor = "sdPerPage";
    perPageLabel.innerText = t("common.toolbar.per_page");
    toolbar.appendChild(perPageLabel);

    const perPageSelect = document.createElement("select");
    perPageSelect.id = "sdPerPage";
    perPageSelect.className = "form-select";
    perPageSelect.setAttribute("aria-label", t("common.toolbar.devices_per_page"));
    [25, 50, 100, 250].forEach((n) => {
        const opt = document.createElement("option");
        opt.value = String(n);
        opt.innerText = String(n);
        if (n === devicesPerPage) opt.selected = true;
        perPageSelect.appendChild(opt);
    });
    perPageSelect.addEventListener("change", () => {
        const nextSize = parseInt(perPageSelect.value, 10);
        devicesPerPage = Number.isFinite(nextSize) && nextSize > 0 ? nextSize : 50;
        page = 0;
        requestShapedDevicesPage();
    });
    toolbar.appendChild(perPageSelect);

    // E2 honesty badge: which dataplane feeds the live counters, and
    // whether bridge stats are stale (last-good, socket unreachable).
    const statsSource = document.createElement("span");
    statsSource.id = "sdStatsSource";
    statsSource.className = "small text-body-secondary";
    statsSource.style.marginLeft = "auto";
    toolbar.appendChild(statsSource);

    target.appendChild(toolbar);

    tableWrap = document.createElement("div");
    tableWrap.id = "sdTableWrap";
    tableWrap.className = "lqos-table-wrap";
    const table = document.createElement("table");
    table.className = "lqos-table lqos-table-dense";
    const colgroup = document.createElement("colgroup");
    ["21%", "11%", "11%", "19%", "10%", "12%", "16%"].forEach((width) => {
        const col = document.createElement("col");
        col.style.width = width;
        colgroup.appendChild(col);
    });
    table.appendChild(colgroup);
    const thead = document.createElement("thead");
    const headRow = document.createElement("tr");
    [
        t("shaped_devices.column.subscriber"),
        t("common.table.parent"),
        t("common.table.plan"),
        t("shaped_devices.column.effective"),
        t("shaped_devices.column.source_state"),
        t("shaped_devices.column.ip_mac"),
        t("common.table.actions"),
    ].forEach((label) => {
        const th = document.createElement("th");
        th.scope = "col";
        th.textContent = label;
        headRow.appendChild(th);
    });
    thead.appendChild(headRow);
    table.appendChild(thead);
    tableBody = document.createElement("tbody");
    tableBody.id = "sdTableBody";
    table.appendChild(tableBody);
    tableWrap.appendChild(table);
    target.appendChild(tableWrap);

    pager = document.createElement("div");
    pager.className = "lqos-pagination";
    pager.id = "sdPager";
    const info = document.createElement("span");
    info.className = "lqos-pagination-info";
    info.id = "sdPagerInfo";
    pager.appendChild(info);

    prevButton = document.createElement("button");
    prevButton.id = "sdPrevPage";
    prevButton.type = "button";
    prevButton.className = "btn btn-sm btn-outline-secondary";
    prevButton.setAttribute("aria-label", t("common.toolbar.previous_devices_page"));
    prevButton.innerHTML = "<i class='fa fa-arrow-left'></i>";
    prevButton.addEventListener("click", () => {
        page = Math.max(0, page - 1);
        requestShapedDevicesPage();
    });
    pager.appendChild(prevButton);

    nextButton = document.createElement("button");
    nextButton.id = "sdNextPage";
    nextButton.type = "button";
    nextButton.className = "btn btn-sm btn-outline-secondary";
    nextButton.setAttribute("aria-label", t("common.toolbar.next_devices_page"));
    nextButton.innerHTML = "<i class='fa fa-arrow-right'></i>";
    nextButton.addEventListener("click", () => {
        page = Math.min(pageWindow(totalRows, devicesPerPage, page).pages - 1, page + 1);
        requestShapedDevicesPage();
    });
    pager.appendChild(nextButton);
    target.appendChild(pager);

    return {
        target,
        toolbar,
        tableBody,
        pager,
        prevButton,
        nextButton,
        searchInput,
        perPageSelect,
    };
}

function renderDevices() {
    const layout = ensureLayout();
    if (!layout) return;

    const view = pageWindow(totalRows, devicesPerPage, page);
    const clamped = view.page !== page;
    page = view.page;

    if (clamped && totalRows > 0) {
        requestShapedDevicesPage();
        return;
    }

    if (layout.perPageSelect && String(devicesPerPage) !== layout.perPageSelect.value) {
        layout.perPageSelect.value = String(devicesPerPage);
    }
    layout.prevButton.disabled = view.page <= 0;
    layout.nextButton.disabled = view.page >= view.pages - 1;
    const info = document.getElementById("sdPagerInfo");
    if (info) {
        if (totalRows === 0) {
            info.innerText = shapedDevicesKind === "Dynamic"
                ? dynamicEmptyReason()
                : t("shaped_devices.no_matches");
        } else {
            const range = {start: view.start, end: view.end, total: totalRows};
            const position = t("shaped_devices.page_of", {page: view.page + 1, total: view.pages});
            info.innerText = (shapedDevicesKind === "Dynamic"
                ? t("shaped_devices.showing_first", range)
                : t("shaped_devices.showing", range)) + " · " + position;
        }
    }

    metricElsByCircuitId = new Map();
    clearDiv(layout.tableBody);

    if (shapedDevices.length === 0) {
        const tr = document.createElement("tr");
        const td = document.createElement("td");
        td.colSpan = 7;
        td.className = "lqos-table-empty";
        td.innerText = shapedDevicesKind === "Dynamic"
            ? dynamicEmptyReason()
            : t("shaped_devices.no_match");
        tr.appendChild(td);
        layout.tableBody.appendChild(tr);
    } else {
        shapedDevices.forEach((device) => {
            layout.tableBody.appendChild(buildTableRow(device));
        });
    }

    // Fill visible metrics from cached live data immediately.
    metricElsByCircuitId.forEach((_metrics, circuitId) => {
        const latest = latestByCircuitId.get(circuitId);
        if (latest) {
            applyCircuitUpdate(latest);
        }
    });

    initTooltipsWithin(layout.target);
    if (drawerCircuitId) {
        const current = shapedDevices.find((device) => device.circuit_id === drawerCircuitId);
        if (current) {
            buildDrawerContent(current);
        } else {
            closeDrawer();
        }
    }
}

function handleCircuitMetrics(msg) {
    const metrics = msg && Array.isArray(msg.data) ? msg.data : [];
    let source = null;
    let stale = false;
    metrics.forEach((metric) => {
        if (!metric || !metric.circuit_id) return;
        source = metric.source || source;
        if (metric.stale) stale = true;
        applyCircuitUpdate(metric);
    });
    renderStatsSource(source, stale);
}

function renderStatsSource(source, stale) {
    const el = document.getElementById("sdStatsSource");
    if (!el) return;
    if (source === "bridge") {
        el.innerHTML = stale
            ? ` <span class="badge text-bg-warning">${t("shaped_devices.stats_bridge_stale")}</span>`
            : ` <span class="badge text-bg-secondary">${t("shaped_devices.stats_bridge")}</span>`;
    } else if (source === "kernel") {
        el.innerHTML = ` <span class="badge text-bg-secondary">${t("shaped_devices.stats_kernel")}</span>`;
    } else {
        el.innerHTML = "";
    }
}

wsClient.on("CircuitMetricsSnapshot", handleCircuitMetrics);
wsClient.on("CircuitMetricsUpdate", handleCircuitMetrics);
wsClient.on("join", () => {
    updateKindTabs();
    requestShapedDevicesPage();
});

document.getElementById("sdTabStatic")?.addEventListener("click", () => {
    setShapedDevicesKind("Static");
});
document.getElementById("sdTabDynamic")?.addEventListener("click", () => {
    setShapedDevicesKind("Dynamic");
});

document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") closeDrawer();
});

updateKindTabs();
requestShapedDevicesPage();
