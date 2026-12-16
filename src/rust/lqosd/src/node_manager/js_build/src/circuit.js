// Obtain URL parameters
import {DirectChannel} from "./pubsub/direct_channels";
import {clearDiv, formatLastSeen, simpleRow, simpleRowTrustedHtml, theading} from "./helpers/builders";
import {
    formatRetransmitFraction,
    formatRtt,
    formatThroughput,
    lerpGreenToRedViaOrange,
    formatMbps,
    retransmitFractionFromSample,
} from "./helpers/scaling";
import {colorByQoqScore, colorByRttMs} from "./helpers/color_scales";
import {BitsPerSecondGauge} from "./graphs/bits_gauge";
import {QooScoreGauge} from "./graphs/qoo_score_gauge";
import {CircuitTotalGraph} from "./graphs/circuit_throughput_graph";
import {CircuitRetransmitGraph} from "./graphs/circuit_retransmit_graph";
import {scaleNanos, scaleNumber, toNumber} from "./lq_js_common/helpers/scaling";
import {openFlowRttExcludeWizard} from "./lq_js_common/helpers/flow_rtt_exclude_wizard";
import {DevicePingHistogram} from "./graphs/device_ping_graph";
import {DnsHistogram} from "./graphs/dns_histo";
import {buildDnsResolversTable, updateDnsResolversTable} from "./helpers/dns_resolvers_table.mjs";
import {dnsAdvisoryFor, dnsTabRenderState} from "./helpers/dns_values.mjs";
import {WindowedLatencyHistogram} from "./graphs/windowed_latency_histogram";
import {FlowsSankey, getRenderableSankeyFlowCount} from "./graphs/flow_sankey";
import {get_ws_client, subscribeWS} from "./pubsub/ws";
import {
    actionsEnabledForHealth,
    isAdminRole,
    isSuspendedOverride,
    outcomeForGeneration,
    setActionPending,
    setActionSettled,
    validateRateInputs,
} from "./circuit_admin_actions.mjs";
import {sendWsRequest} from "./config/config_helper";
import {CakeTinMatrix} from "./graphs/cake_tin_matrix";
import {
    acmLaneStateBadge,
    acmLaneStateLabel,
    formatAcmBps,
    renderAcmPanel,
} from "./circuit_acm.mjs";
import {
    QueuingActivityWaveform,
    hasPeerReservation,
    peerReservedBpsFromKbps,
} from "./graphs/queuing_activity_uplot";
import {getNodeIdMap, linkToTreeNode} from "./executive_utils";
import {loadConfig} from "./config/config_helper";
import {
    applyMaxRateDisplay,
    formatRatePairValue,
    hasUsableRatePair,
} from "./circuit_rate_display.mjs";
import {t, tAttr, tn} from "./i18n/index.js";

const params = new Proxy(new URLSearchParams(window.location.search), {
    get: (searchParams, prop) => searchParams.get(prop),
});

const CIRCUIT_RATE_REFRESH_MS = 30000;

let circuit_id = decodeURI(params.id);
let plan = null;
let channelLink = null;
let cakeChannel = null;
let cakeNoDataTimeout = null;
let cakeHasReceivedData = false;
let pinger = null;
let funnelSubscription = null;
let speedometer = null;
let qooGauge = null;
let totalThroughput = null;
let totalRetransmits = null;
let deviceGraphs = {};
let devicePings = [];
let flowSankey = null;
let funnelGraphs = {};
let funnelParents = [];
let funnelParentSignature = [];
let funnelInitialized = false;
let funnelParentNodeName = null;
let funnelParentNodeId = null;
let excludeRttToggle = null;
let excludeRttLastValue = false;
let excludeRttBusy = false;
let acmToggle = null;
let acmToggleLabel = null;
let acmOverrideTag = null;
let acmHeaderLanePill = null;
let acmLastEffectiveValue = false;
let acmLastGlobalEnabled = false;
let acmLastOverrideValue = null;
let acmBusy = false;
let acmLaneFilter = "all";
let latestCakeMsg = null;
let cakeMatrix = null;

let cakeQueueUnavailable = false;
let queueStatsMode = "live";
let circuitSqmOverride = "";
let queuingActivityGraph = null;
let queuingActivityLegendThemeObserver = null;
let latestCircuitDevices = [];
let circuitConfigDevices = [];
let latestCircuitSummary = null;
let latestCircuitQooScore = null;
let latestSankeyFlowMsg = { flows: [] };
let latestTopAsnData = { total_asns: 0, rows: [] };
let latestTrafficPage = null;
let dnsHistogramGraph = null;
let dnsResolversTable = null;
// A DNS-bearing CircuitWatcher summary has arrived: until then the DNS pane
// keeps its loading block instead of claiming "No data" on the first tick.
let dnsPayloadSeen = false;
let deviceGraphSpecs = [];
let deviceGraphsInitialized = false;
let devicePollTimer = null;
let deviceRequestInFlight = false;
let sankeyPollTimer = null;
let sankeyRequestInFlight = false;
let topAsnPollTimer = null;
let topAsnRequestInFlight = false;
let trafficPollTimer = null;
let trafficRequestInFlight = false;
let circuitRatePollTimer = null;
let circuitRateRequestInFlight = false;
let queuingActivityVisibilityHandler = null;
const DEFAULT_RTT_THRESHOLDS = { green_ms: 0, yellow_ms: 100, red_ms: 200 };
let currentRttThresholds = { ...DEFAULT_RTT_THRESHOLDS };
const wsClient = get_ws_client();
const RECENT_TRAFFIC_FLOW_WINDOW_NANOS = 30_000_000_000;
const TRAFFIC_FLOW_HIDE_THRESHOLD_BPS = 1024 * 1024;
const DEFAULT_TRAFFIC_PAGE_SIZE = 100;

function formatEthernetPortLabel(mbps) {
    const value = toNumber(mbps, 0);
    if (value >= 1000 && value % 1000 === 0) {
        return `${value / 1000}G`;
    }
    if (value >= 1000) {
        return `${(value / 1000).toFixed(1)}G`;
    }
    return `${Math.round(value)}M`;
}

function ethernetCapsPageHref(advisory) {
    const portLabel = encodeURIComponent(formatEthernetPortLabel(advisory?.negotiated_ethernet_mbps));
    return `/ethernet_caps.html?tier=${portLabel}`;
}

function ethernetTooltipHtml(advisory) {
    const requested = t("common.ethernet.requested_exceeded", {
        down: formatMbps(advisory.requested_download_mbps),
        up: formatMbps(advisory.requested_upload_mbps),
    });
    const applied = t("common.ethernet.auto_capped", {
        down: formatMbps(advisory.applied_download_mbps),
        up: formatMbps(advisory.applied_upload_mbps),
    });
    return `${requested} ${applied}`;
}

function formatPlanSpeedPair(downloadMbps, uploadMbps) {
    return `${formatRatePairValue({down: downloadMbps, up: uploadMbps})} Mbps`;
}

function renderEthernetAdvisory(advisory) {
    const badge = document.getElementById("ethernetAdvisoryBadge");
    const badgeText = document.getElementById("ethernetAdvisoryBadgeText");
    if (!badge || !badgeText) {
        return;
    }

    const disposeTooltip = () => {
        if (typeof bootstrap === "undefined" || !bootstrap.Tooltip) {
            return;
        }
        const existing = bootstrap.Tooltip.getInstance?.(badge);
        existing?.dispose();
    };

    if (!advisory?.auto_capped) {
        badge.classList.add("d-none");
        badgeText.textContent = "";
        badge.removeAttribute("title");
        badge.removeAttribute("data-bs-original-title");
        disposeTooltip();
        return;
    }

    const portLabel = formatEthernetPortLabel(advisory.negotiated_ethernet_mbps);
    const note = ethernetTooltipHtml(advisory);

    badgeText.textContent = portLabel;
    badge.classList.remove("d-none");
    badge.href = ethernetCapsPageHref(advisory);
    badge.setAttribute("title", note);
    badge.setAttribute("data-bs-original-title", note);
    badge.setAttribute("aria-label", t("common.ethernet.review_aria", {tier: portLabel}));
    disposeTooltip();
    initTooltipsWithin(badge.parentElement || document);
}

function renderDnsAdvisory(dns) {
    const row = document.getElementById("dnsAdvisoryRow");
    const badge = document.getElementById("dnsAdvisoryBadge");
    if (!row || !badge) {
        return;
    }
    const advisory = dnsAdvisoryFor(dns);
    if (!advisory.visible) {
        row.classList.add("d-none");
        badge.textContent = "";
        return;
    }
    badge.textContent = advisory.text;
    row.classList.remove("d-none");
}

function retransmitPacketsForNode(node, direction) {
    return toNumber(
        node.current_tcp_retransmit_packets?.[direction] ?? node.current_tcp_packets?.[direction],
        0,
    );
}

const listenOnce = (eventName, handler) => {
    const wrapped = (msg) => {
        wsClient.off(eventName, wrapped);
        handler(msg);
    };
    wsClient.on(eventName, wrapped);
};

function isElementVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
}

function hasRenderableSize(el) {
    if (!el) {
        return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0;
}

function runWhenRenderable(el, callback, attempts = 10) {
    if (!el) {
        return;
    }
    if (hasRenderableSize(el)) {
        callback();
        return;
    }
    if (attempts <= 0) {
        return;
    }
    window.setTimeout(() => {
        runWhenRenderable(el, callback, attempts - 1);
    }, 50);
}

function clearPollingTimer(timerId) {
    if (timerId !== null) {
        window.clearInterval(timerId);
    }
    return null;
}

function loadingBlockHtml(label, sizeClass = "") {
    const size = sizeClass ? ` ${sizeClass}` : "";
    return `<div class="lqos-loading-block${size}"><i class="fa fa-spinner fa-spin"></i><span>${label}</span></div>`;
}

function initTooltipsWithin(rootEl = document) {
    if (typeof bootstrap === "undefined" || !bootstrap.Tooltip) {
        return;
    }
    const elements = rootEl.querySelectorAll('[data-bs-toggle="tooltip"]');
    elements.forEach((element) => {
        if (bootstrap.Tooltip.getOrCreateInstance) {
            bootstrap.Tooltip.getOrCreateInstance(element);
        } else {
            new bootstrap.Tooltip(element);
        }
    });
}

function applyParentNodeLink(parentNode) {
    const parentNodeEl = document.getElementById("parentNode");
    if (!parentNodeEl) {
        return;
    }
    const parentNodeName = parentNode?.name || "";
    parentNodeEl.textContent = parentNodeName || "";

    if (!parentNodeName) {
        parentNodeEl.removeAttribute("href");
        parentNodeEl.removeAttribute("title");
        parentNodeEl.style.pointerEvents = "none";
        return;
    }

    parentNodeEl.style.pointerEvents = "";
    // Prefer the backend-resolved tree locator: the tree's node names
    // can differ from the CSV parent name (artifact-id nodes), and the
    // locator (tree index + node id) always lands on the right node.
    if (parentNode.tree_index !== null && parentNode.tree_index !== undefined) {
        const params = new URLSearchParams();
        params.set("parent", String(parentNode.tree_index));
        if (parentNode.id) {
            params.set("nodeId", parentNode.id);
        }
        parentNodeEl.href = `tree.html?${params.toString()}`;
        parentNodeEl.title = t("circuit.parent_link.open_tree", {name: parentNodeName});
        return;
    }
    getNodeIdMap().then((nodeIdLookup) => {
        const href = linkToTreeNode(parentNodeName, nodeIdLookup);
        if (!href) {
            parentNodeEl.removeAttribute("href");
            parentNodeEl.removeAttribute("title");
            parentNodeEl.style.pointerEvents = "none";
            return;
        }
        parentNodeEl.href = href;
        parentNodeEl.title = t("circuit.parent_link.open_tree", {name: parentNodeName});
    });
}

function resizeGraphIfVisible(graph) {
    if (!graph || !graph.chart || typeof graph.chart.resize !== "function") {
        return;
    }
    const dom = typeof graph.chart.getDom === "function" ? graph.chart.getDom() : graph.dom;
    if (!isElementVisible(dom)) {
        return;
    }
    graph.chart.resize();
}

function formatBitsPerSecondLabel(bitsPerSecond) {
    return `${scaleNumber(bitsPerSecond, 1)}bps`;
}

// §lqos-74t.47: the two rings ARE the legs — subscriber (near) and internet
// (far); full(est.) = subscriber + internet. Honest null on a None leg.
function currentCircuitRttLegMs(leg) {
    const summary = latestCircuitSummary;
    if (!summary) {
        return null;
    }
    const key = leg === "subscriber"
        ? "subscriber_rtt_nanos"
        : leg === "internet"
            ? "internet_rtt_nanos"
            : "full_rtt_nanos";
    const raw = summary[key];
    if (raw === null || raw === undefined) {
        return null;
    }
    const nanos = toNumber(raw, NaN);
    if (!Number.isFinite(nanos) || nanos <= 0) {
        return null;
    }
    return nanos / 1_000_000.0;
}

function formatCircuitRttLabel(rttMs) {
    const value = toNumber(rttMs, NaN);
    if (!Number.isFinite(value) || value <= 0) {
        return "-";
    }
    return `${value.toFixed(value >= 10 ? 0 : 1)} ms`;
}

function normalizeRttThresholds(rawThresholds) {
    const green = Math.max(0, Math.round(toNumber(rawThresholds?.green_ms ?? rawThresholds?.greenMs, DEFAULT_RTT_THRESHOLDS.green_ms)));
    const yellow = Math.max(green, Math.round(toNumber(rawThresholds?.yellow_ms ?? rawThresholds?.yellowMs, DEFAULT_RTT_THRESHOLDS.yellow_ms)));
    const red = Math.max(yellow, 1, Math.round(toNumber(rawThresholds?.red_ms ?? rawThresholds?.redMs, DEFAULT_RTT_THRESHOLDS.red_ms)));
    return {
        green_ms: green,
        yellow_ms: yellow,
        red_ms: red,
    };
}

function applyRttThresholds(rawThresholds) {
    currentRttThresholds = normalizeRttThresholds(rawThresholds);
    if (queuingActivityGraph) {
        queuingActivityGraph.setRttThresholds(currentRttThresholds);
    }
    updateQueuingActivityCards();
}

function loadRttThresholds() {
    loadConfig(
        () => {
            applyRttThresholds(window.config?.rtt_thresholds);
        },
        () => {
            applyRttThresholds(null);
        },
    );
}

function currentDirectionValue(pair, direction, fallback = 0) {
    return toNumber(pair?.[direction], fallback);
}

function currentPeerReservedBps() {
    return peerReservedBpsFromKbps(latestCircuitSummary?.peer_reserved_kbps);
}

function currentQueuingActivitySnapshot() {
    // 3b (rev 851): customer-facing "Throughput" = the DELIVERED (shaped)
    // rate; "Enqueued" = the pre-shaping ingress DEMAND — both labeled, and
    // §`lqos-74t.46` (#1159): BOTH directions at once (no toggle). Flows is a
    // circuit-level scalar, NOT per-direction.
    const directionSnapshot = (direction) => {
        // Backend semantics (lqos_api CircuitTransit, api manual + changelog
        // 2026-08-14): bytes_per_second = ENQUEUED (pre-shaping demand);
        // actual_bytes_per_second = the DELIVERED (shaped) rate. The comment
        // above is the contract; these two assignments matched it backwards
        // and made a perfectly shaped circuit read >100% utilization.
        const throughputBps = currentDirectionValue(latestCircuitSummary?.actual_bytes_per_second, direction, 0) * 8;
        const enqueuedBps = currentDirectionValue(latestCircuitSummary?.bytes_per_second, direction, 0) * 8;
        const ceilingMbps = currentDirectionValue(plan, direction, 0);
        const ceilingBps = ceilingMbps * 1_000_000.0;
        const utilizationPercent = ceilingBps > 0
            ? Math.max(0, Math.min(999, (throughputBps / ceilingBps) * 100))
            : 0;
        return {
            throughputBps,
            enqueuedBps,
            ceilingBps,
            utilizationPercent,
            atCeiling: ceilingBps > 0 && throughputBps >= (ceilingBps * 0.95),
        };
    };
    return {
        down: directionSnapshot("down"),
        up: directionSnapshot("up"),
    };
}

function updateQueuingActivityCards() {
    const snapshot = currentQueuingActivitySnapshot();
    const setText = (id, text) => {
        const el = document.getElementById(id);
        if (el) {
            el.textContent = text;
        }
    };
    const setActive = (id, active) => {
        const el = document.getElementById(id);
        if (el) {
            el.classList.toggle("is-active", active);
        }
    };
    const setRtt = (id, rttP50Ms) => {
        const el = document.getElementById(id);
        if (!el) {
            return;
        }
        el.textContent = formatCircuitRttLabel(rttP50Ms);
        el.style.color = rttP50Ms !== null ? colorByRttMs(rttP50Ms, currentRttThresholds) : "";
    };
    setText("queuingActivityThroughput", formatBitsPerSecondLabel(snapshot.down.throughputBps));
    setText("queuingActivityThroughputUp", formatBitsPerSecondLabel(snapshot.up.throughputBps));
    setText("queuingActivityEnqueued", formatBitsPerSecondLabel(snapshot.down.enqueuedBps));
    setText("queuingActivityEnqueuedUp", formatBitsPerSecondLabel(snapshot.up.enqueuedBps));
    setRtt("queuingActivityRtt", currentCircuitRttLegMs("subscriber"));
    setRtt("queuingActivityRttUp", currentCircuitRttLegMs("internet"));
    setRtt("queuingActivityRttFull", currentCircuitRttLegMs("full"));
    setText("queuingActivityUtilization", `${snapshot.down.utilizationPercent.toFixed(0)}%`);
    setText("queuingActivityUtilizationUp", `${snapshot.up.utilizationPercent.toFixed(0)}%`);
    setActive("queuingActivityUtilization", snapshot.down.atCeiling);
    setActive("queuingActivityUtilizationUp", snapshot.up.atCeiling);
}

function pushQueuingActivitySample() {
    if (!queuingActivityGraph || !latestCircuitSummary || !plan) {
        updateQueuingActivityCards();
        return;
    }

    queuingActivityGraph.pushSample({
        timestamp: Date.now(),
        throughputBps: {
            down: currentDirectionValue(latestCircuitSummary?.bytes_per_second, "down", 0) * 8,
            up: currentDirectionValue(latestCircuitSummary?.bytes_per_second, "up", 0) * 8,
        },
        actualThroughputBps: {
            down: currentDirectionValue(latestCircuitSummary?.actual_bytes_per_second, "down", 0) * 8,
            up: currentDirectionValue(latestCircuitSummary?.actual_bytes_per_second, "up", 0) * 8,
        },
        ceilingBps: {
            down: currentDirectionValue(plan, "down", 0) * 1_000_000.0,
            up: currentDirectionValue(plan, "up", 0) * 1_000_000.0,
        },
        peerReservedBps: currentPeerReservedBps(),
        rttP50Ms: {
            subscriber: currentCircuitRttLegMs("subscriber"),
            internet: currentCircuitRttLegMs("internet"),
            full: currentCircuitRttLegMs("full"),
        },
    });
    updateQueuingActivityCards();
}

function queuingActivityDirectionColor(direction = "down") {
    const normalized = direction === "up" ? "up" : "down";
    const fallback = normalized === "up" ? "#32d3bd" : "#4992ff";
    const paletteIndex = normalized === "up" ? 1 : 0;
    return window.graphPalette?.[paletteIndex] || fallback;
}

// §`lqos-74t.46` (#1159): the legend shows BOTH directions (two dots per entry;
// no toggle). The ceiling pair stays neutral (a reference line, not a series).
function updateQueuingActivityLegend() {
    const colorDot = (id, color) => {
        const el = document.getElementById(id);
        if (!el) {
            return;
        }
        el.style.color = color;
        // Dots whose CSS fixes a background (`is-qoo`) need it set explicitly.
        if (el.classList.contains("is-qoo")) {
            el.style.background = color;
            el.style.boxShadow = "none";
        }
    };
    const downColor = queuingActivityDirectionColor("down");
    const upColor = queuingActivityDirectionColor("up");
    // §lqos-74t.47: align the RTT (leg) dots to the chart's ACTUAL series colours
    // (theme-aware); fall back to palette[0]/[1] + the dark rttLine before the
    // graph exists.
    const legColors = queuingActivityGraph?.legendColors?.() || {
        subscriber: downColor,
        internet: upColor,
        full: "#b7a5ff",
        peerReserved: "#e25c5c",
    };
    colorDot("queuingActivityLegendEnqueuedDown", downColor);
    colorDot("queuingActivityLegendEnqueuedUp", upColor);
    colorDot("queuingActivityLegendThroughputDown", downColor);
    colorDot("queuingActivityLegendThroughputUp", upColor);
    colorDot("queuingActivityLegendRttDown", legColors.subscriber);
    colorDot("queuingActivityLegendRttUp", legColors.internet);
    colorDot("queuingActivityLegendPeerReservedDown", legColors.peerReserved);
    colorDot("queuingActivityLegendPeerReservedUp", legColors.peerReserved);
    const peerReservedItem = document.getElementById("queuingActivityLegendPeerReserved");
    if (peerReservedItem) {
        peerReservedItem.classList.toggle("d-none", !hasPeerReservation(currentPeerReservedBps()));
    }
}

function ensureQueuingActivityGraph() {
    const target = document.getElementById("queuingActivityGraph");
    if (!target || queuingActivityGraph || !isElementVisible(target)) {
        return;
    }
    runWhenRenderable(target, () => {
        if (queuingActivityGraph || !hasRenderableSize(target)) {
            return;
        }
        queuingActivityGraph = new QueuingActivityWaveform("queuingActivityGraph");
        queuingActivityGraph.setRttThresholds(currentRttThresholds);
        // §lqos-74t.47: now that the graph exists, refresh the leg legend dots
        // from its theme-aware `legendColors()` (the init call predates it).
        updateQueuingActivityLegend();
        updateQueuingActivityRenderingState();
        pushQueuingActivitySample();
    });
}

function isQueuingTabActive() {
    return document.getElementById("queuing-tab")?.classList.contains("active") ?? false;
}

function shouldRenderQueuingActivity() {
    return isQueuingTabActive() && document.visibilityState === "visible";
}

function updateQueuingActivityRenderingState() {
    if (!queuingActivityGraph) {
        return;
    }
    queuingActivityGraph.setRenderingEnabled(shouldRenderQueuingActivity());
}

function initQueuingActivityControls() {
    // §`lqos-74t.46` (#1159): no direction toggle — both directions are always
    // shown. Seed the legend + cards.
    updateQueuingActivityLegend();
    updateQueuingActivityCards();
    // §lqos-74t.47: the leg legend dots are theme-aware; refresh them on a
    // theme toggle (queuingActivityGraph.legendColors()).
    if (!queuingActivityLegendThemeObserver) {
        queuingActivityLegendThemeObserver = new MutationObserver(() => {
            updateQueuingActivityLegend();
        });
        queuingActivityLegendThemeObserver.observe(document.documentElement, {
            attributes: true,
            attributeFilter: ["data-bs-theme"],
        });
    }
}

function isTrafficTabActive() {
    return document.getElementById("traffic-tab")?.classList.contains("active") ?? false;
}

function isDevicesTabActive() {
    return document.getElementById("devs-tab")?.classList.contains("active") ?? false;
}

function isTopAsnTabActive() {
    return document.getElementById("top-asns-tab")?.classList.contains("active") ?? false;
}

function isDnsTabActive() {
    return document.getElementById("dns-tab")?.classList.contains("active") ?? false;
}

function isSankeyTabActive() {
    return document.getElementById("sankey-tab")?.classList.contains("active") ?? false;
}

function applyFlowSankeyMessage(msg) {
    $("#activeFlowCount").text(getRenderableSankeyFlowCount(msg));
    if (!flowSankey || !msg) {
        return;
    }
    flowSankey.update(msg);
    resizeGraphIfVisible(flowSankey);
}

function ensureFlowSankey() {
    const target = document.getElementById("flowSankey");
    if (!target || flowSankey || !isElementVisible(target)) {
        return;
    }
    runWhenRenderable(target, () => {
        if (flowSankey || !hasRenderableSize(target)) {
            return;
        }
        flowSankey = new FlowsSankey("flowSankey");
        applyFlowSankeyMessage(latestSankeyFlowMsg);
    });
}

function resizeFunnelGraphs() {
    Object.values(funnelGraphs).forEach((graphSet) => {
        if (!graphSet) return;
        Object.values(graphSet).forEach((graph) => resizeGraphIfVisible(graph));
    });
}

function initializeDeviceGraphs() {
    if (deviceGraphsInitialized) {
        return;
    }
    deviceGraphSpecs.forEach((spec) => {
        if (!document.getElementById(spec.id) || deviceGraphs[spec.id]) {
            return;
        }
        deviceGraphs[spec.id] = spec.factory(spec.id);
    });
    deviceGraphsInitialized = true;
    if (latestCircuitDevices.length > 0) {
        applyDeviceLiveData(latestCircuitDevices);
    }
}

function ensureDeviceGraphs() {
    const target = document.getElementById("devs");
    if (!target || !isElementVisible(target)) {
        return;
    }
    runWhenRenderable(target, () => {
        if (!hasRenderableSize(target)) {
            return;
        }
        initializeDeviceGraphs();
        resizeDeviceGraphs();
    });
}

function resizeDeviceGraphs() {
    Object.values(deviceGraphs).forEach((graph) => resizeGraphIfVisible(graph));
}

function arrayEquals(a, b) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) {
        return false;
    }
    for (let i = 0; i < a.length; i++) {
        if (a[i] !== b[i]) {
            return false;
        }
    }
    return true;
}

function normalizeNodeName(value) {
    return (value ?? "")
        .toString()
        .trim()
        .replace(/\s+/g, " ")
        .toLowerCase();
}

function resolveCircuitParentNode(payload, circuits) {
    const backendParent = payload?.parent_node;
    const backendName = backendParent?.name?.trim?.() || "";
    if (backendName) {
        return {
            id: backendParent?.id || null,
            name: backendName,
            tree_index: backendParent?.tree_index ?? null,
        };
    }

    if (!Array.isArray(circuits)) {
        return null;
    }

    const firstUsableParent = circuits.find((device) => normalizeNodeName(device?.parent_node).length > 0);
    const fallbackName = firstUsableParent?.parent_node?.trim() || "";
    if (!fallbackName) {
        return null;
    }

    return {
        id: null,
        name: fallbackName,
    };
}

function resolveFunnelState(msg, parentNode) {
    const data = msg && msg.data ? msg.data : [];
    const normalizedParentNodeId = normalizeNodeName(parentNode?.id);
    const normalizedParentNodeName = normalizeNodeName(parentNode?.name);
    if (!normalizedParentNodeId && !normalizedParentNodeName) {
        return null;
    }

    const namedEntry = data.find((node) => {
        const details = node[1];
        if (!details) {
            return false;
        }
        const nodeId = normalizeNodeName(details.id);
        if (normalizedParentNodeId && nodeId === normalizedParentNodeId) {
            return true;
        }
        if (normalizedParentNodeName && details.name === parentNode?.name) {
            return true;
        }
        return normalizedParentNodeName && normalizeNodeName(details.name) === normalizedParentNodeName;
    });
    if (!namedEntry) {
        return null;
    }

    const immediateParent = namedEntry[1];
    const parentIndexes = Array.isArray(immediateParent.parents) ? [...immediateParent.parents] : [];
    const parentSignature = parentIndexes.map((parent) => {
        const node = data[parent] && data[parent][1] ? data[parent][1] : null;
        if (!node) {
            return `${parent}:missing`;
        }
        return `${parent}:${node.name}`;
    });

    return {
        data,
        immediateParent,
        parentIndexes,
        parentSignature,
    };
}

function buildFunnelPathCard(state, displayParents) {
    const pathCard = document.createElement("div");
    pathCard.classList.add("lqos-funnel-path-card");

    const topRow = document.createElement("div");
    topRow.classList.add("lqos-funnel-path-top");

    const title = document.createElement("div");
    title.classList.add("lqos-funnel-path-title");
    title.textContent = t("circuit.queue_tree.path_title");
    topRow.appendChild(title);

    const meta = document.createElement("div");
    meta.classList.add("lqos-funnel-path-meta");

    const parentPill = document.createElement("span");
    parentPill.classList.add("lqos-funnel-path-pill");
    parentPill.textContent = t("circuit.queue_tree.circuit_parent");
    meta.appendChild(parentPill);

    const countPill = document.createElement("span");
    countPill.classList.add("lqos-funnel-path-pill");
    countPill.textContent = tn("circuit.queue_tree.upstream_count", displayParents.length);
    meta.appendChild(countPill);

    topRow.appendChild(meta);
    pathCard.appendChild(topRow);

    const chain = document.createElement("div");
    chain.classList.add("lqos-funnel-path-chain");

    const origin = document.createElement("span");
    origin.classList.add("lqos-funnel-path-node", "is-origin", "redactable");
    origin.textContent = state.immediateParent.name || t("circuit.queue_tree.unknown_node");
    chain.appendChild(origin);

    displayParents.forEach(({ node }) => {
        const separator = document.createElement("span");
        separator.classList.add("lqos-funnel-path-separator");
        separator.textContent = "→";
        chain.appendChild(separator);

        const ancestor = document.createElement("span");
        ancestor.classList.add("lqos-funnel-path-node", "redactable");
        ancestor.textContent = node.name || t("circuit.queue_tree.unknown_node");
        chain.appendChild(ancestor);
    });

    pathCard.appendChild(chain);

    const note = document.createElement("p");
    note.classList.add("text-muted", "small", "mb-0");
    note.textContent = displayParents.length > 0
        ? t("circuit.queue_tree.ancestors_note")
        : t("circuit.queue_tree.no_extra_ancestors");
    pathCard.appendChild(note);

    return pathCard;
}

function buildFunnelEmptyState(message) {
    const empty = document.createElement("div");
    empty.classList.add("lqos-funnel-empty-state");

    const icon = document.createElement("i");
    icon.classList.add("fa", "fa-circle-info");
    empty.appendChild(icon);

    const text = document.createElement("span");
    text.textContent = message;
    empty.appendChild(text);

    return empty;
}

function renderFunnel(state) {
    const target = document.getElementById("theFunnel");
    if (!target) {
        return;
    }

    if (!state) {
        funnelGraphs = {};
        funnelParents = [];
        funnelParentSignature = [];
        clearDiv(target);
        target.appendChild(buildFunnelEmptyState(t("circuit.queue_tree.no_parent")));
        return;
    }

    const displayParents = [...state.parentIndexes]
        .reverse()
        .map((parent, index) => {
            const node = state.data[parent] && state.data[parent][1] ? state.data[parent][1] : null;
            if (!node) {
                return null;
            }
            return {
                parent,
                node,
                position: index + 1,
            };
        })
        .filter(Boolean);

    const parentDiv = document.createElement("div");
    parentDiv.classList.add("lqos-funnel-stack");
    parentDiv.appendChild(buildFunnelPathCard(state, displayParents));

    if (displayParents.length === 0) {
        parentDiv.appendChild(buildFunnelEmptyState(t("circuit.queue_tree.no_ancestors")));
    }

    displayParents.forEach(({ parent, node, position }) => {
        const card = document.createElement("section");
        card.classList.add("lqos-funnel-node-card");

        const header = document.createElement("div");
        header.classList.add("lqos-funnel-node-header");

        const titleWrap = document.createElement("div");
        titleWrap.classList.add("lqos-funnel-node-title");

        const heading = document.createElement("h5");
        const icon = document.createElement("i");
        icon.classList.add("fa", "fa-sitemap");
        heading.appendChild(icon);

        const name = document.createElement("span");
        name.classList.add("redactable");
        name.textContent = node.name || t("circuit.queue_tree.unknown_node");
        heading.appendChild(name);
        titleWrap.appendChild(heading);

        const subtitle = document.createElement("p");
        subtitle.classList.add("text-muted", "small", "mb-0");
        subtitle.textContent = t("circuit.queue_tree.node_telemetry");
        titleWrap.appendChild(subtitle);

        header.appendChild(titleWrap);

        const badges = document.createElement("div");
        badges.classList.add("lqos-funnel-node-badges");

        const stepBadge = document.createElement("span");
        stepBadge.classList.add("lqos-funnel-node-step");
        stepBadge.textContent = t("circuit.queue_tree.ancestor_position", {
            position,
            total: displayParents.length,
        });
        badges.appendChild(stepBadge);

        header.appendChild(badges);
        card.appendChild(header);

        const row = document.createElement("div");
        row.classList.add("row", "g-3");

        const chartSpecs = [
            { id: "funnel_tp_" + parent, height: "250px" },
            { id: "funnel_rxmit_" + parent, height: "250px" },
            { id: "funnel_rtt_" + parent, height: "250px" },
        ];

        chartSpecs.forEach((chart) => {
            const col = document.createElement("div");
            col.classList.add("col-12", "col-xl-4");

            const panel = document.createElement("div");
            panel.classList.add("lqos-funnel-chart-panel");

            const graph = document.createElement("div");
            graph.id = chart.id;
            graph.style.height = chart.height;
            panel.appendChild(graph);
            col.appendChild(panel);
            row.appendChild(col);
        });

        card.appendChild(row);
        parentDiv.appendChild(card);
    });

    funnelGraphs = {};
    clearDiv(target);
    target.appendChild(parentDiv);

    requestAnimationFrame(() => {
        setTimeout(() => {
            displayParents.forEach(({ parent }) => {
                if (!document.getElementById("funnel_tp_" + parent)) {
                    return;
                }
                let tpGraph = new CircuitTotalGraph("funnel_tp_" + parent, t("common.table.throughput"));
                let rxmitGraph = new CircuitRetransmitGraph("funnel_rxmit_" + parent, t("common.table.retransmits"));
                let rttGraph = new WindowedLatencyHistogram("funnel_rtt_" + parent, t("circuit.graph.latency_histogram"), 300000);
                funnelGraphs[parent] = {
                    tp: tpGraph,
                    rxmit: rxmitGraph,
                    rtt: rttGraph,
                };
                resizeGraphIfVisible(tpGraph);
                resizeGraphIfVisible(rxmitGraph);
                resizeGraphIfVisible(rttGraph);
            });
        }, 0);
    });

    funnelParents = state.parentIndexes;
    funnelParentSignature = state.parentSignature;
}

function updateCakeTabAvailability(msg) {
    try {
        const kindDown = (msg?.kind_down || "").toLowerCase();
        const kindUp = (msg?.kind_up || "").toLowerCase();
        const tabBtn = document.getElementById("cake-tab");
        const tabLi = tabBtn ? tabBtn.parentElement : null;
        const tabContent = document.getElementById("cake");

        if (kindDown === "none" && kindUp === "none") {
            cakeQueueUnavailable = true;
            if (tabLi) tabLi.style.display = "none";
            if (tabContent) tabContent.style.display = "none";
            return false;
        }

        cakeQueueUnavailable = false;
        if (tabLi) tabLi.style.display = "";
        if (tabContent) tabContent.style.display = "";

        if (tabBtn) {
            tabBtn.innerHTML = '<i class="fa fa-birthday-cake"></i> ' + t("circuit.tab.queue_stats");
        }
    } catch (e) {
        // Ignore label updates; data updates still continue.
    }
    return true;
}

function renderCakeGraphShell() {
    const cakeTab = document.getElementById("cake");
    if (!cakeTab || document.getElementById("cakeMatrix")) {
        return;
    }
    cakeTab.innerHTML = `
        <div class="lqos-cake-panel">
            <div class="lqos-cake-header">
                <div class="lqos-cake-header-copy">
                    <h5><i class="fa fa-birthday-cake"></i> ${t("circuit.tab.queue_stats")}</h5>
                    <p class="text-muted small mb-0">${t("circuit.cake.intro")}</p>
                </div>
                <div class="lqos-cake-meta">
                    <span class="lqos-cake-meta-pill">${t("circuit.cake.last_3_minutes")}</span>
                    <span class="lqos-cake-meta-pill">${t("circuit.cake.samples")}</span>
                    <span class="lqos-cake-meta-pill">${t("circuit.cake.synchronized_hover")}</span>
                </div>
            </div>
            <div class="row g-3">
                <div class="col-12">
                    <div id="cakeMatrix"></div>
                </div>
                <div class="col-12">
                    <div class="lqos-cake-info-card">
                        <div class="lqos-cake-info-item">
                            <div class="lqos-cake-info-label">${t("circuit.cake.queue_memory")}</div>
                            <div class="lqos-cake-info-value"><span id="cakeQueueMemory">?</span></div>
                        </div>
                        <div class="lqos-cake-info-item">
                            <div class="lqos-cake-info-label">${t("circuit.cake.queue_type")}</div>
                            <div class="lqos-cake-info-value"><span id="cakeQueueType">?</span></div>
                        </div>
                        <div class="lqos-cake-info-item">
                            <div class="lqos-cake-info-label">${t("circuit.cake.interpretation")}</div>
                            <div class="lqos-cake-info-value text-muted small">${t("circuit.cake.interpretation_text")}</div>
                        </div>
                    </div>
                </div>
            </div>
        </div>
    `;
    setQueueTypeDisplayFromKinds(latestCakeMsg?.kind_down, latestCakeMsg?.kind_up);
}

function refreshAcmPanelView() {
    renderAcmPanel(latestCakeMsg?.acm ?? null, document, t, {
        effectiveEnabled: acmLastEffectiveValue,
        activeLane: latestCircuitSummary?.acm_virtual_lane ?? null,
        activeLaneUp: latestCircuitSummary?.acm_virtual_lane_upload ?? null,
        planDownBps: currentDirectionValue(plan, "down", 0) * 1_000_000,
        planUpBps: currentDirectionValue(plan, "up", 0) * 1_000_000,
        deliveredDownBps: currentDirectionValue(latestCircuitSummary?.bytes_per_second, "down", 0) * 8,
        deliveredUpBps: currentDirectionValue(latestCircuitSummary?.bytes_per_second, "up", 0) * 8,
        subscriberRttUs: latestCircuitSummary?.subscriber_rtt_nanos
            ? Math.round(Number(latestCircuitSummary.subscriber_rtt_nanos) / 1000)
            : 0,
        cakeMarksDown: latestCakeMsg?.current_download?.marks ?? 0,
        cakeDropsDown: latestCakeMsg?.current_download?.drops ?? 0,
        cakeMarksUp: latestCakeMsg?.current_upload?.marks ?? 0,
        cakeDropsUp: latestCakeMsg?.current_upload?.drops ?? 0,
        parentNodeName: funnelParentNodeName || document.getElementById("parentNode")?.textContent || "",
        laneFlows: Array.isArray(latestCircuitSummary?.lane_flows) ? latestCircuitSummary.lane_flows : [],
        laneFilter: acmLaneFilter,
        onSelectLaneFilter: (next) => {
            acmLaneFilter = next;
            refreshAcmPanelView();
        },
    });
}

function applyCakeMessage(msg) {
    if (!msg) {
        return;
    }
    setQueueTypeDisplayFromKinds(msg.kind_down, msg.kind_up);
    $("#cakeQueueMemory").text(scaleNumber(msg.current_download.memory_used) + " / " + scaleNumber(msg.current_upload.memory_used));
    refreshAcmPanelView();
    if (!cakeMatrix) {
        return;
    }
    cakeMatrix.update(msg);
}

function ensureCakeMatrix() {
    const cakeTab = document.getElementById("cake");
    if (!cakeTab || cakeQueueUnavailable) {
        return;
    }
    if (cakeMatrix) {
        return;
    }
    if (!latestCakeMsg) {
        showCakeWaitingMessage();
        return;
    }
    if (!isElementVisible(cakeTab)) {
        return;
    }
    if (!document.getElementById("cakeMatrix")) {
        renderCakeGraphShell();
    }
    cakeMatrix = new CakeTinMatrix("cakeMatrix");
    cakeMatrix.update(latestCakeMsg);
}

function initTabLifecycle(parentNode) {
    // translatable: false — '#myTab button[data-bs-toggle="tab"]' is a DOM selector, not a label
    const tabs = document.querySelectorAll('#myTab button[data-bs-toggle="tab"]');
    tabs.forEach((tab) => {
        tab.addEventListener("shown.bs.tab", () => {
            window.requestAnimationFrame(() => {
                const target = tab.getAttribute("data-bs-target");
                if (target === "#queuing") {
                    ensureQueuingActivityGraph();
                    updateQueuingActivityRenderingState();
                    updateQueuingActivityCards();
                    syncCircuitDetailSubscriptions();
                    return;
                }
                updateQueuingActivityRenderingState();
                if (target === "#devs") {
                    ensureDeviceGraphs();
                    syncCircuitDetailSubscriptions();
                    return;
                }
                if (target === "#sankey") {
                    ensureFlowSankey();
                    applyFlowSankeyMessage(latestSankeyFlowMsg);
                    syncCircuitDetailSubscriptions();
                    return;
                }
                if (target === "#top-asns") {
                    renderTopAsnTab();
                    syncCircuitDetailSubscriptions();
                    return;
                }
                if (target === "#dns") {
                    renderDnsTab();
                    syncCircuitDetailSubscriptions();
                    return;
                }
                if (target === "#traffic") {
                    renderTrafficTab();
                    syncCircuitDetailSubscriptions();
                    return;
                }
                if (target === "#funnel") {
                    syncCircuitDetailSubscriptions();
                    if (!funnelInitialized) {
                        funnelInitialized = true;
                        initialFunnel(parentNode);
                    } else {
                        resizeFunnelGraphs();
                    }
                    return;
                }
                if (target === "#cake") {
                    startCakeSubscription();
                    ensureCakeMatrix();
                    cakeMatrix?.resume();
                    applyCakeMessage(latestCakeMsg);
                    syncCircuitDetailSubscriptions();
                }
            });
        });
        tab.addEventListener("hidden.bs.tab", () => {
            if (tab.getAttribute("data-bs-target") === "#cake") {
                stopCakeSubscription();
                cakeMatrix?.pause();
            }
        });
    });

    if (!queuingActivityVisibilityHandler) {
        queuingActivityVisibilityHandler = () => {
            updateQueuingActivityRenderingState();
        };
        document.addEventListener("visibilitychange", queuingActivityVisibilityHandler);
    }

    window.requestAnimationFrame(() => {
        ensureQueuingActivityGraph();
        updateQueuingActivityRenderingState();
        updateQueuingActivityCards();
        syncCircuitDetailSubscriptions();
    });
}

function formatIpBytes(bytes) {
    const list = Array.from(bytes);
    if (list.length === 4) {
        return list.join(".");
    }
    if (list.length === 16) {
        const parts = [];
        for (let i = 0; i < list.length; i += 2) {
            const part = (list[i] << 8) | list[i + 1];
            parts.push(part.toString(16).padStart(4, "0"));
        }
        return parts.join(":");
    }
    return list.join(".");
}

function ipToString(ip) {
    if (typeof ip === "string") {
        return ip;
    }
    if (ip instanceof Uint8Array || Array.isArray(ip)) {
        return formatIpBytes(ip);
    }
    return String(ip);
}

function parseDirectionalSqmToken(token) {
    const raw = (token ?? "").toString().trim().toLowerCase();
    if (!raw) {
        return { down: "", up: "" };
    }
    if (!raw.includes("/")) {
        return { down: raw, up: raw };
    }
    const [down, up] = raw.split("/", 2);
    return {
        down: (down ?? "").toString().trim(),
        up: (up ?? "").toString().trim(),
    };
}

function formatQueueTypeDisplay(sqmToken) {
    const { down, up } = parseDirectionalSqmToken(sqmToken);
    return formatDirectionalQueueTypeDisplay(down, up);
}

function formatDirectionalQueueTypeDisplay(downToken, upToken) {
    const down = (downToken ?? "").toString().trim().toLowerCase();
    const up = (upToken ?? "").toString().trim().toLowerCase();
    const downLabel = down || t("circuit.cake.queue_type_unknown");
    const upLabel = up || down || t("circuit.cake.queue_type_unknown");
    return `${downLabel} / ${upLabel}`;
}

function setQueueTypeDisplayText(label) {
    const queueTypeEl = document.getElementById("cakeQueueType");
    if (!queueTypeEl) {
        return;
    }
    queueTypeEl.textContent = label;
}

function setQueueTypeDisplay(sqmToken) {
    const queueTypeEl = document.getElementById("cakeQueueType");
    if (!queueTypeEl) {
        return;
    }
    queueTypeEl.textContent = formatQueueTypeDisplay(sqmToken);
}

function setQueueTypeDisplayFromKinds(kindDown, kindUp) {
    const down = (kindDown ?? "").toString().trim().toLowerCase();
    const up = (kindUp ?? "").toString().trim().toLowerCase();
    setQueueTypeDisplayText(formatDirectionalQueueTypeDisplay(down, up));
}

function requestCircuitById(onSuccess, onError) {
    listenOnce("CircuitByIdResult", (msg) => {
        if (!msg || !msg.ok) {
            if (onError) onError();
            return;
        }
        if (msg.id && msg.id !== circuit_id) {
            if (onError) onError();
            return;
        }
        const payload = msg.data || {};
        onSuccess(payload);
    });
    wsClient.send({ CircuitById: { id: circuit_id } });
}

function applyCircuitRatePayload(payload) {
    const circuits = payload.devices || [];
    const circuit = circuits[0];
    if (!circuit) {
        return null;
    }

    const assignedRate = {
        down: toNumber(circuit.download_max_mbps, 0),
        up: toNumber(circuit.upload_max_mbps, 0),
    };
    const effectiveRate = hasUsableRatePair(payload.effective_rate_mbps)
        ? payload.effective_rate_mbps
        : null;
    applyMaxRateDisplay(
        document.getElementById("bwMax"),
        assignedRate,
        effectiveRate,
        initTooltipsWithin,
    );
    return {assignedRate, circuit};
}

function applyCircuitHeaderPayload(payload) {
    const circuits = payload.devices || [];
    const rateHeader = applyCircuitRatePayload(payload);
    if (!rateHeader) {
        return null;
    }

    const {assignedRate, circuit} = rateHeader;
    const advisory = payload.ethernet_advisory || null;
    const parentNode = resolveCircuitParentNode(payload, circuits);
    $("#circuitName").text(circuit.circuit_name);
    $("#circuitName").attr("title", circuit.circuit_name || "");
    applyParentNodeLink(parentNode);
    $("#bwMin").text(formatPlanSpeedPair(circuit.download_min_mbps, circuit.upload_min_mbps));
    renderEthernetAdvisory(advisory);
    renderDnsAdvisory(payload.dns_advisory);
    return {assignedRate, circuit, parentNode};
}

function requestCircuitRateRefresh() {
    if (circuitRateRequestInFlight) {
        return;
    }
    circuitRateRequestInFlight = true;
    requestCircuitById(
        (payload) => {
            circuitRateRequestInFlight = false;
            const header = applyCircuitRatePayload(payload);
            if (header) {
                plan = header.assignedRate;
            }
        },
        () => {
            circuitRateRequestInFlight = false;
        },
    );
}

function startCircuitRateRefresh() {
    if (circuitRatePollTimer === null) {
        circuitRatePollTimer = window.setInterval(requestCircuitRateRefresh, CIRCUIT_RATE_REFRESH_MS);
    }
}

function applyCircuitSummary(summary) {
    latestCircuitSummary = summary || null;
    latestCircuitQooScore = toNumber(summary?.qoo_score, NaN);
    if (!Number.isFinite(latestCircuitQooScore)) {
        latestCircuitQooScore = null;
    }
    if (excludeRttToggle && summary?.rtt_excluded !== undefined) {
        excludeRttLastValue = !!summary.rtt_excluded;
        excludeRttToggle.checked = excludeRttLastValue;
    }
    renderAcmHeaderControl(summary);
    refreshAcmPanelView();
    if (speedometer) {
        // 3b display semantics (rev 846): customer-facing throughput = the
        // DELIVERED (shaped, `bytes_per_second`) rate — the ingress demand is a
        // separate labeled overlay, never the headline.
        speedometer.update(
            currentDirectionValue(summary?.bytes_per_second, "down", 0) * 8,
            currentDirectionValue(summary?.bytes_per_second, "up", 0) * 8,
            currentDirectionValue(plan, "down", 0),
            currentDirectionValue(plan, "up", 0)
        );
    }
    if (totalThroughput) {
        totalThroughput.update(
            currentDirectionValue(summary?.bytes_per_second, "down", 0) * 8,
            currentDirectionValue(summary?.bytes_per_second, "up", 0) * 8
        );
    }
    if (totalRetransmits) {
        totalRetransmits.update(
            retransmitFractionFromSample(summary?.tcp_retransmit_sample?.down) * 100.0,
            retransmitFractionFromSample(summary?.tcp_retransmit_sample?.up) * 100.0
        );
    }
    if (qooGauge !== null) {
        qooGauge.update(summary?.qoo_score);
    }
    updateTopAsnCountBadge();
    updateTrafficCountBadge();
    renderDnsAdvisory(summary?.dns);
    if (isDnsTabActive()) {
        renderDnsTab();
    }
    pushQueuingActivitySample();
    updateQueuingActivityLegend();
}

function applyDeviceLiveData(devices) {
    latestCircuitDevices = devices || [];
    fillLiveDevices(latestCircuitDevices);

    latestCircuitDevices.forEach((device) => {
        const throughputGraph = deviceGraphs["throughputGraph_" + device.device_id];
        if (throughputGraph !== undefined) {
            throughputGraph.update(
                toNumber(device.bytes_per_second?.down, 0) * 8,
                toNumber(device.bytes_per_second?.up, 0) * 8
            );
        }

        const retransmitGraph = deviceGraphs["tcpRetransmitsGraph_" + device.device_id];
        if (retransmitGraph !== undefined) {
            retransmitGraph.update(
                retransmitFractionFromSample(device.tcp_retransmit_sample?.down) * 100.0,
                retransmitFractionFromSample(device.tcp_retransmit_sample?.up) * 100.0
            );
        }
    });
}

function initExcludeRttToggle() {
    excludeRttToggle = document.getElementById("excludeRttToggle");
    if (!excludeRttToggle) return;

    const listenOnceMatch = (eventName, predicate, handler) => {
        const wrapped = (msg) => {
            if (!predicate(msg)) return;
            wsClient.off(eventName, wrapped);
            handler(msg);
        };
        wsClient.on(eventName, wrapped);
    };

    excludeRttToggle.addEventListener("change", () => {
        if (excludeRttBusy) return;
        const desired = !!excludeRttToggle.checked;
        excludeRttBusy = true;
        listenOnceMatch(
            "SetCircuitRttExcludedResult",
            (msg) => !msg?.circuit_id || msg.circuit_id === circuit_id,
            (msg) => {
                excludeRttBusy = false;
                if (!msg || !msg.ok) {
                    alert((msg && msg.message) ? msg.message : t("circuit.rtt.update_failed"));
                    excludeRttToggle.checked = !!excludeRttLastValue;
                    return;
                }
                excludeRttLastValue = desired;
            },
        );
        wsClient.send({ SetCircuitRttExcluded: { circuit_id, excluded: desired } });
    });
}

function renderAcmHeaderControl(summary) {
    if (!acmToggle) return;
    if (summary && summary.acm_effective_enabled !== undefined) {
        acmLastGlobalEnabled = !!summary.acm_v2_enabled;
        acmLastOverrideValue =
            summary.acm_override === undefined ? null : summary.acm_override;
        acmLastEffectiveValue = !!summary.acm_effective_enabled;
    }
    if (!acmBusy) {
        acmToggle.checked = acmLastEffectiveValue;
    }
    if (acmToggleLabel) {
        if (acmLastEffectiveValue) {
            acmToggleLabel.textContent = t("circuit.acm.toggle.enabled");
        } else if (acmLastOverrideValue === false) {
            acmToggleLabel.textContent = t("circuit.acm.toggle.excluded");
        } else {
            acmToggleLabel.textContent = t("circuit.acm.toggle.disabled");
        }
    }
    if (acmOverrideTag) {
        if (acmLastOverrideValue !== null && acmLastOverrideValue !== undefined) {
            acmOverrideTag.textContent = t("circuit.acm.toggle.override");
            acmOverrideTag.classList.remove("d-none");
        } else {
            acmOverrideTag.textContent = "";
            acmOverrideTag.classList.add("d-none");
        }
    }
    if (acmHeaderLanePill) {
        const downLane = summary?.acm_virtual_lane || null;
        const upLane = summary?.acm_virtual_lane_upload || null;
        const laneRateBps = (l) => Number(l?.lane_rate_bps ?? (Number(l?.lane_rate_kbps ?? 0) * 1000));
        const laneState = (l) => l?.state ?? l?.ctrl_state ?? "entry";
        const parts = [];
        const titleParts = [];
        if (downLane && laneRateBps(downLane) > 0) {
            parts.push(`↓ ${formatAcmBps(laneRateBps(downLane))}`);
            titleParts.push(`↓ ${formatAcmBps(laneRateBps(downLane))} · ${acmLaneStateLabel(laneState(downLane), t)}`);
        }
        if (upLane && laneRateBps(upLane) > 0) {
            parts.push(`↑ ${formatAcmBps(laneRateBps(upLane))}`);
            titleParts.push(`↑ ${formatAcmBps(laneRateBps(upLane))} · ${acmLaneStateLabel(laneState(upLane), t)}`);
        }
        const primaryLane = (downLane && laneRateBps(downLane) > 0) ? downLane : upLane;
        if (parts.length > 0 && primaryLane) {
            acmHeaderLanePill.textContent = parts.join(" | ");
            acmHeaderLanePill.className = `badge rounded-pill text-decoration-none text-nowrap ms-auto ${acmLaneStateBadge(laneState(primaryLane))}`;
            acmHeaderLanePill.title = `${t("circuit.acm.toggle.lane_pill_title")} (${titleParts.join(" | ")})`;
        } else {
            acmHeaderLanePill.textContent = "";
            acmHeaderLanePill.className =
                "badge rounded-pill text-bg-primary text-decoration-none text-nowrap ms-auto d-none";
            acmHeaderLanePill.removeAttribute("title");
        }
    }
}

function initAcmToggle() {
    acmToggle = document.getElementById("acmToggle");
    acmToggleLabel = document.getElementById("acmToggleLabel");
    acmOverrideTag = document.getElementById("acmOverrideTag");
    acmHeaderLanePill = document.getElementById("acmHeaderLanePill");
    if (!acmToggle) return;

    if (!isAdminRole(window.USER_ROLE)) {
        acmToggle.disabled = true;
    }

    if (acmHeaderLanePill) {
        acmHeaderLanePill.addEventListener("click", (ev) => {
            ev.preventDefault();
            const cakeTab = document.getElementById("cake-tab");
            if (cakeTab && window.bootstrap?.Tab) {
                window.bootstrap.Tab.getOrCreateInstance(cakeTab).show();
            } else if (cakeTab) {
                cakeTab.click();
            }
            const panel = document.getElementById("acmPanel");
            if (panel && typeof panel.scrollIntoView === "function") {
                panel.scrollIntoView({ behavior: "smooth", block: "start" });
            }
        });
    }

    const listenOnceMatch = (eventName, predicate, handler) => {
        const wrapped = (msg) => {
            if (!predicate(msg)) return;
            wsClient.off(eventName, wrapped);
            handler(msg);
        };
        wsClient.on(eventName, wrapped);
    };

    acmToggle.addEventListener("change", () => {
        if (acmBusy) return;
        const desired = !!acmToggle.checked;
        // Return to inherit (null) when toggling back to match the global default so
        // routine circuit-page toggles do not fill override slots; explicit pre-exclusion
        // while global default is OFF is persisted via the Virtual Lanes Exclude button.
        const payloadEnabled = desired === !!acmLastGlobalEnabled ? null : desired;
        acmBusy = true;
        listenOnceMatch(
            // translatable: false — WebSocket event name
            "SetCircuitAcmOverrideResult",
            (msg) => !msg?.circuit_id || msg.circuit_id === circuit_id,
            (msg) => {
                acmBusy = false;
                if (!msg || !msg.ok) {
                    alert(
                        msg && msg.message
                            ? msg.message
                            : t("circuit.acm.toggle.update_failed")
                    );
                    acmToggle.checked = !!acmLastEffectiveValue;
                    return;
                }
                acmLastOverrideValue =
                    msg.acm_override === undefined ? null : msg.acm_override;
                acmLastEffectiveValue = !!msg.acm_effective_enabled;
                renderAcmHeaderControl(latestCircuitSummary);
                refreshAcmPanelView();
            },
        );
        wsClient.send({
            SetCircuitAcmOverride: { circuit_id, enabled: payloadEnabled },
        });
    });
}

function connectCircuitSummaryChannel() {
    channelLink = new DirectChannel({
        CircuitWatcher: {
            circuit: circuit_id
        }
    }, (msg) => {
        if (msg?.data) {
            applyCircuitSummary(msg.data);
        }
    });
}

function fullIpList(circuits) {
    let ipList = [];
    circuits.forEach((circuit) => {
        circuit.ipv4.forEach((ip) => {
            ipList.push([ipToString(ip[0]), circuit.device_id]);
        });
        circuit.ipv6.forEach((ip) => {
            ipList.push([ipToString(ip[0]), circuit.device_id]);
        });
    });
    return ipList;
}

function startPingMonitor(circuits) {
    let ipList = fullIpList(circuits);

    pinger = new DirectChannel({
        PingMonitor: {
            ips: ipList
        }
    },(msg) => {
        //console.log(msg);
        if (msg.ip != null && msg.ip !== "test") {
            // Stats Updates
            if (devicePings[msg.ip] === undefined) {
                devicePings[msg.ip] = {
                    count: 0,
                    timeout: 0,
                    success: 0,
                    times: [],
                }
            }

                devicePings[msg.ip].count++;
                if (msg.result === "NoResponse") {
                    devicePings[msg.ip].timeout++;
                } else {
                    devicePings[msg.ip].success++;
                    const pingNanos = toNumber(msg.result.Ping.time_nanos, 0);
                    devicePings[msg.ip].times.push(pingNanos);
                    if (devicePings[msg.ip].times.length > 300) {
                        devicePings[msg.ip].times.shift();
                    }
                    let graphId = "pingGraph_" + msg.result.Ping.label;
                    let graph = deviceGraphs[graphId];
                    if (graph !== undefined) {
                        graph.update(pingNanos);
                    }
                }

            // Visual Updates
            let target = document.getElementById("ip_" + msg.ip);
            if (target != null) {
                let myPing = devicePings[msg.ip];
                if (myPing.count === myPing.timeout) {
                    target.innerHTML = "<i class='fa fa-minus-circle text-secondary' data-bs-toggle='tooltip' data-bs-placement='top' title='" + tAttr("circuit.devices.ping_timeout_title") + "'></i>";
                } else {
                    let loss = ((myPing.timeout / myPing.count) * 100);
                    let lossStr = loss.toFixed(1);
                    let avg = 0;
                    myPing.times.forEach((time) => {
                        avg += time;
                    });
                    avg = avg / myPing.times.length;
                    let lossColor = "text-success";
                    if (loss > 0 && loss < 10) {
                        lossColor = "text-warning";
                    } else if (loss >= 10) {
                        lossColor = "text-danger";
                    }
                    let pingRamp = Math.min(avg / 200, 1);
                    let pingColor = lerpGreenToRedViaOrange(pingRamp, 1);
                    target.innerHTML = "<i class='fa fa-check text-success' data-bs-toggle='tooltip' data-bs-placement='top' title='" + tAttr("circuit.devices.ping_responding_title") + "'></i> <span class='tiny'><span class='" + lossColor + "'>" + lossStr + "%</span> / <span style='color: " + pingColor + "'>" + scaleNanos(avg) + "</span></span>";
                }
            }
        }
    });
}

function stopPingMonitor() {
    if (pinger) {
        wsClient.send({ Private: { StopPingMonitorWatch: null } });
        pinger.close();
        pinger = null;
    }
}

function requestCircuitDevicesSnapshot() {
    if (deviceRequestInFlight) {
        return;
    }
    deviceRequestInFlight = true;
    listenOnce("CircuitDevicesResult", (msg) => {
        deviceRequestInFlight = false;
        if (!msg?.data?.ok || msg.data.circuit_id !== circuit_id) {
            return;
        }
        applyDeviceLiveData(msg.data.devices || []);
    });
    wsClient.send({ CircuitDevices: { circuit: circuit_id } });
}

function requestCircuitFlowSankey() {
    if (sankeyRequestInFlight) {
        return;
    }
    sankeyRequestInFlight = true;
    listenOnce("CircuitFlowSankeyResult", (msg) => {
        sankeyRequestInFlight = false;
        if (msg?.circuit_id !== circuit_id) {
            return;
        }
        latestSankeyFlowMsg = { flows: Array.isArray(msg.flows) ? msg.flows : [] };
        if (isSankeyTabActive()) {
            ensureFlowSankey();
            applyFlowSankeyMessage(latestSankeyFlowMsg);
        } else {
            $("#activeFlowCount").text(getRenderableSankeyFlowCount(latestSankeyFlowMsg));
        }
    });
    wsClient.send({ CircuitFlowSankey: { circuit: circuit_id } });
}

function requestCircuitTopAsns() {
    if (topAsnRequestInFlight) {
        return;
    }
    topAsnRequestInFlight = true;
    listenOnce("CircuitTopAsnsResult", (msg) => {
        topAsnRequestInFlight = false;
        if (msg?.circuit_id !== circuit_id) {
            return;
        }
        latestTopAsnData = msg.data || { total_asns: 0, rows: [] };
        if (isTopAsnTabActive()) {
            renderTopAsnTab();
        } else {
            updateTopAsnCountBadge();
        }
    });
    wsClient.send({
        CircuitTopAsns: {
            query: {
                circuit: circuit_id,
                hide_small: hideSmallFlowsEnabled(),
            },
        },
    });
}

function requestTrafficFlowsPage() {
    if (trafficRequestInFlight) {
        return;
    }
    trafficRequestInFlight = true;
    const query = {
        circuit: circuit_id,
        page: trafficCurrentPage,
        page_size: trafficPageSize,
        hide_small: hideSmallFlowsEnabled(),
        sort_column: trafficSortColumn,
        sort_direction: trafficSortDirection,
    };
    listenOnce("CircuitTrafficFlowsPageResult", (msg) => {
        trafficRequestInFlight = false;
        if (msg?.circuit_id !== circuit_id) {
            return;
        }
        latestTrafficPage = msg.data || null;
        trafficCurrentPage = Math.max(1, toNumber(latestTrafficPage?.query?.page, query.page));
        trafficPageSize = Math.max(1, toNumber(latestTrafficPage?.query?.page_size, query.page_size));
        if (isTrafficTabActive()) {
            renderTrafficTab();
        } else {
            updateTrafficCountBadge();
            updateTrafficPaginationControls();
        }
    });
    wsClient.send({ CircuitTrafficFlowsPage: { query } });
}

function syncCircuitDetailSubscriptions(circuits = null) {
    const pingSourceCircuits = Array.isArray(circuits) && circuits.length > 0 ? circuits : circuitConfigDevices;
    if (isDevicesTabActive()) {
        if (!pinger && Array.isArray(pingSourceCircuits) && pingSourceCircuits.length > 0) {
            startPingMonitor(pingSourceCircuits);
        }
        requestCircuitDevicesSnapshot();
        if (devicePollTimer === null) {
            devicePollTimer = window.setInterval(requestCircuitDevicesSnapshot, 1000);
        }
    } else {
        devicePollTimer = clearPollingTimer(devicePollTimer);
        stopPingMonitor();
    }

    if (isSankeyTabActive()) {
        requestCircuitFlowSankey();
        if (sankeyPollTimer === null) {
            sankeyPollTimer = window.setInterval(requestCircuitFlowSankey, 1000);
        }
    } else {
        sankeyPollTimer = clearPollingTimer(sankeyPollTimer);
    }

    if (isTopAsnTabActive()) {
        requestCircuitTopAsns();
        if (topAsnPollTimer === null) {
            topAsnPollTimer = window.setInterval(requestCircuitTopAsns, 1000);
        }
    } else {
        topAsnPollTimer = clearPollingTimer(topAsnPollTimer);
    }

    if (isTrafficTabActive()) {
        requestTrafficFlowsPage();
        if (trafficPollTimer === null) {
            trafficPollTimer = window.setInterval(requestTrafficFlowsPage, 1000);
        }
    } else {
        trafficPollTimer = clearPollingTimer(trafficPollTimer);
    }
}

function initFlowFilters() {
    const hideSmallFlows = document.getElementById("hideSmallFlows");
    const pageSize = document.getElementById("trafficPageSize");
    const prev = document.getElementById("trafficPagePrev");
    const next = document.getElementById("trafficPageNext");
    const trafficContainer = document.getElementById("allTraffic");

    if (hideSmallFlows) {
        hideSmallFlows.addEventListener("change", () => {
            trafficCurrentPage = 1;
            if (isTrafficTabActive()) {
                requestTrafficFlowsPage();
            } else {
                updateTrafficCountBadge();
                updateTrafficPaginationControls();
            }
            if (isTopAsnTabActive()) {
                requestCircuitTopAsns();
            } else {
                updateTopAsnCountBadge();
            }
            if (isSankeyTabActive()) {
                requestCircuitFlowSankey();
            }
        });
    }
    if (pageSize) {
        pageSize.value = String(trafficPageSize);
        pageSize.addEventListener("change", () => {
            const parsed = parseInt(pageSize.value, 10);
            trafficPageSize = Number.isFinite(parsed) && parsed > 0 ? parsed : DEFAULT_TRAFFIC_PAGE_SIZE;
            trafficCurrentPage = 1;
            requestTrafficFlowsPage();
        });
    }
    if (prev) {
        prev.addEventListener("click", () => {
            if (trafficCurrentPage > 1) {
                trafficCurrentPage--;
                requestTrafficFlowsPage();
            }
        });
    }
    if (next) {
        next.addEventListener("click", () => {
            const totalPages = getTrafficTotalPages();
            if (trafficCurrentPage < totalPages) {
                trafficCurrentPage++;
                requestTrafficFlowsPage();
            }
        });
    }
    if (trafficContainer) {
        trafficContainer.addEventListener("click", (event) => {
            const button = event.target.closest(".flow-rtt-exclude-btn");
            if (!button) {
                return;
            }
            event.preventDefault();
            event.stopPropagation();
            const remoteIp = String(button.dataset.remoteIp || "").trim();
            if (!remoteIp) {
                return;
            }
            // translatable: false — "Circuit" is a value the flow-RTT wizard renders inside its own English sentence
            openFlowRttExcludeWizard({ remoteIp, sourceLabel: "Circuit" });
        });
    }
}

let trafficSortColumn = 'rate'; // Default sort by rate
let trafficSortDirection = 'desc'; // 'asc' or 'desc'
let topAsnSortColumn = 'rate';
let topAsnSortDirection = 'desc';
let trafficCurrentPage = 1;
let trafficPageSize = DEFAULT_TRAFFIC_PAGE_SIZE;
const TOP_ASN_TABLE_COLUMNS = [
    { group: "attribution" },
    { group: "attribution" },
    { group: "rates", numeric: true },
    { group: "rates", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "flows", numeric: true },
];
const TRAFFIC_TABLE_COLUMNS = [
    { group: "identity" },
    { group: "rates", numeric: true },
    { group: "rates", numeric: true },
    { group: "volume", numeric: true },
    { group: "volume", numeric: true },
    { group: "volume", numeric: true },
    { group: "volume", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "quality", numeric: true },
    { group: "attribution" },
    { group: "attribution" },
    { group: "attribution" },
    { group: "actions", action: true },
];

function formatQooScore(score0to100, fallback = "-") {
    if (score0to100 === null || score0to100 === undefined) {
        return fallback;
    }
    const numeric = Number(score0to100);
    // QoqScores uses 255 for unknown.
    if (!Number.isFinite(numeric) || numeric === 255) {
        return fallback;
    }
    const clamped = Math.min(100, Math.max(0, Math.round(numeric)));
    const color = colorByQoqScore(clamped);
    return "<span class='lqos-metric-inline'><span class='lqos-dot' style='background-color: " + color + "'></span><span class='lqos-num'>" + clamped + "</span></span>";
}

function formatRttNanos(rttNanos) {
    const n = toNumber(rttNanos, 0);
    if (n === 0) {
        return "<span class='lqos-metric-inline'><span class='lqos-dot' style='background-color: var(--bs-border-color)'></span><span class='lqos-num'>-</span></span>";
    }
    const rttInMs = n / 1000000;
    const color = colorByRttMs(rttInMs);
    return "<span class='lqos-metric-inline'><span class='lqos-dot' style='background-color: " + color + "'></span><span class='lqos-num'>" + scaleNanos(n) + "</span></span>";
}

function formatRttPair(p50Nanos, p95Nanos) {
    const p50 = toNumber(p50Nanos, 0);
    const p95 = toNumber(p95Nanos, 0);
    if (p50 === 0 && p95 === 0) {
        return "-";
    }
    return formatRttNanos(p50) + " / " + scaleNanos(p95);
}

function truncatedTrafficCell(text, cellClass) {
    const td = document.createElement("td");
    if (cellClass) {
        td.classList.add(cellClass);
    }

    const value = String(text || "");
    td.title = value;

    const span = document.createElement("span");
    span.classList.add("lqos-table-cell-ellipsis");
    span.textContent = value;
    td.appendChild(span);
    return td;
}

function applyCircuitTableCellChrome(cell, columns, startIndex, endIndex) {
    const descriptor = columns[startIndex];
    if (!descriptor) {
        return;
    }

    const group = String(descriptor.group || "default");
    cell.classList.add("lqos-circuit-table-cell", `lqos-circuit-colgroup-${group}`);
    if (descriptor.numeric) {
        cell.classList.add("lqos-circuit-cell-numeric");
    }
    if (descriptor.action) {
        cell.classList.add("lqos-circuit-cell-action");
    }

    if (startIndex > 0 && columns[startIndex - 1]?.group !== group) {
        cell.classList.add("lqos-circuit-col-start");
    }
    if (endIndex < columns.length - 1 && columns[endIndex + 1]?.group !== group) {
        cell.classList.add("lqos-circuit-col-end");
    }

    cell.dataset.columnStart = String(startIndex);
    cell.dataset.columnEnd = String(endIndex);
}

function annotateCircuitDataTable(table, columns) {
    const headRow = table.tHead?.rows?.[0];
    if (headRow) {
        let columnIndex = 0;
        Array.from(headRow.cells).forEach((cell) => {
            const span = Math.max(1, Number(cell.colSpan) || 1);
            const startIndex = columnIndex;
            const endIndex = Math.min(columns.length - 1, startIndex + span - 1);
            applyCircuitTableCellChrome(cell, columns, startIndex, endIndex);
            columnIndex += span;
        });
    }

    Array.from(table.tBodies).forEach((tbody) => {
        Array.from(tbody.rows).forEach((row) => {
            if (row.cells.length !== columns.length) {
                return;
            }
            Array.from(row.cells).forEach((cell, index) => {
                applyCircuitTableCellChrome(cell, columns, index, index);
            });
        });
    });

    wireCircuitDataTableHover(table);
}

function wireCircuitDataTableHover(table) {
    let activeStart = null;
    let activeEnd = null;

    const paintRange = (start, end) => {
        Array.from(table.querySelectorAll("[data-column-start][data-column-end]")).forEach((cell) => {
            const cellStart = Number.parseInt(cell.dataset.columnStart || "", 10);
            const cellEnd = Number.parseInt(cell.dataset.columnEnd || "", 10);
            const shouldHighlight = Number.isFinite(cellStart)
                && Number.isFinite(cellEnd)
                && cellStart <= end
                && cellEnd >= start;
            cell.classList.toggle("is-column-hover", shouldHighlight);
        });
    };

    const clearRange = () => {
        activeStart = null;
        activeEnd = null;
        Array.from(table.querySelectorAll(".is-column-hover")).forEach((cell) => {
            cell.classList.remove("is-column-hover");
        });
    };

    table.addEventListener("pointerover", (event) => {
        // translatable: false — "th, td" is a DOM selector
        const cell = event.target.closest("th, td");
        if (!cell || !table.contains(cell)) {
            return;
        }
        const start = Number.parseInt(cell.dataset.columnStart || "", 10);
        const end = Number.parseInt(cell.dataset.columnEnd || "", 10);
        if (!Number.isFinite(start) || !Number.isFinite(end)) {
            return;
        }
        if (activeStart === start && activeEnd === end) {
            return;
        }
        activeStart = start;
        activeEnd = end;
        paintRange(start, end);
    });

    table.addEventListener("pointerleave", () => {
        clearRange();
    });
}

function visibleTrafficRows() {
    return Array.isArray(latestTrafficPage?.rows) ? latestTrafficPage.rows : [];
}

function hideSmallFlowsEnabled() {
    return document.getElementById("hideSmallFlows")?.checked ?? false;
}

function getTrafficTotalPages() {
    const totalRows = toNumber(latestTrafficPage?.total_rows, 0);
    return Math.max(1, Math.ceil(totalRows / trafficPageSize));
}

function updateTrafficPaginationControls() {
    const totalPages = getTrafficTotalPages();
    trafficCurrentPage = Math.min(Math.max(1, trafficCurrentPage), totalPages);

    const info = document.getElementById("trafficPageInfo");
    const prev = document.getElementById("trafficPagePrev");
    const next = document.getElementById("trafficPageNext");
    if (info) {
        info.textContent = t("circuit.traffic.page_info", {
            page: trafficCurrentPage,
            total: totalPages,
        });
    }
    if (prev) {
        prev.disabled = trafficCurrentPage <= 1;
    }
    if (next) {
        next.disabled = trafficCurrentPage >= totalPages;
    }
}

function updateTrafficCountBadge() {
    $("#trafficFlowCount").text(toNumber(latestTrafficPage?.total_rows, latestCircuitSummary?.active_flow_count ?? 0));
}

function updateTopAsnCountBadge() {
    $("#topAsnCount").text(toNumber(latestTopAsnData?.total_asns, latestCircuitSummary?.active_asn_count ?? 0));
}

function sortTopAsnRows(rows) {
    rows.sort((a, b) => {
        const asc = topAsnSortDirection === "asc";
        const normalize = (value) => typeof value === "string" ? value.toLowerCase() : value;
        const totalQoo = (row) => {
            const scores = [row?.qoo_down, row?.qoo_up]
                .map((value) => Number(value))
                .filter((value) => Number.isFinite(value));
            if (!scores.length) {
                return asc ? Number.POSITIVE_INFINITY : Number.NEGATIVE_INFINITY;
            }
            return scores.reduce((sum, value) => sum + value, 0);
        };
        let aVal;
        let bVal;
        switch (topAsnSortColumn) {
            case "asn":
                aVal = normalize(a.asn_name);
                bVal = normalize(b.asn_name);
                break;
            case "country":
                aVal = normalize(a.asn_country);
                bVal = normalize(b.asn_country);
                break;
            case "rtt":
                aVal = toNumber(a.full_rtt_nanos, 0);
                bVal = toNumber(b.full_rtt_nanos, 0);
                break;
            case "qoo":
                aVal = totalQoo(a);
                bVal = totalQoo(b);
                break;
            case "retransmits":
                aVal = a.retransmit_down_pct + a.retransmit_up_pct;
                bVal = b.retransmit_down_pct + b.retransmit_up_pct;
                break;
            case "flows":
                aVal = a.flow_count;
                bVal = b.flow_count;
                break;
            case "rate":
            default:
                aVal = a.down_bps + a.up_bps;
                bVal = b.down_bps + b.up_bps;
                break;
        }
        if (aVal === bVal) {
            return 0;
        }
        return asc ? (aVal < bVal ? -1 : 1) : (aVal > bVal ? -1 : 1);
    });
}

function renderDnsTab() {
    if (!latestCircuitSummary) {
        return;
    }
    const dns = latestCircuitSummary.dns ?? null;
    const state = dnsTabRenderState(dns, dnsPayloadSeen);
    if (state === "ready") {
        dnsPayloadSeen = true;
    }
    ensureDnsTabGraph();
    if (state === "waiting") {
        // No DNS sample has arrived yet: leave the pane's loading block (and
        // the graph's own loading spinner) rather than rendering "No data".
        return;
    }
    applyDnsHistogram(dns, state);
    const target = document.getElementById("dnsResolvers");
    if (!target) {
        return;
    }
    if (dnsResolversTable && target.contains(dnsResolversTable)) {
        updateDnsResolversTable(dnsResolversTable, dns?.resolvers);
        return;
    }
    const wrap = document.createElement("div");
    wrap.classList.add("lqos-table-wrap");
    dnsResolversTable = buildDnsResolversTable(dns?.resolvers, [
        "lqos-table", "lqos-table-tight", "lqos-circuit-traffic-table", "lqos-circuit-data-table",
    ]);
    wrap.appendChild(dnsResolversTable);
    target.replaceChildren(wrap);
}

function applyDnsHistogram(dns, state) {
    if (!dnsHistogramGraph) {
        return;
    }
    if (state === "waiting") {
        // Nothing measured yet: keep the chart's loading spinner up.
        return;
    }
    dnsHistogramGraph.update(dns?.histogram);
}

function ensureDnsTabGraph() {
    if (dnsHistogramGraph) {
        return;
    }
    const target = document.getElementById("dnsHistogram");
    if (!target || !isElementVisible(target)) {
        return;
    }
    runWhenRenderable(target, () => {
        if (dnsHistogramGraph || !hasRenderableSize(target)) {
            return;
        }
        dnsHistogramGraph = new DnsHistogram("dnsHistogram", { circuitTheme: true });
        // The pane only became paintable now: re-run the one tab render so the
        // graph receives the current summary and `dnsPayloadSeen` keeps its
        // single reader in `renderDnsTab`.
        renderDnsTab();
    });
}

function renderTopAsnTab() {
    const target = document.getElementById("topAsnsTable");
    if (!target) {
        return;
    }

    const displayRows = Array.isArray(latestTopAsnData?.rows) ? latestTopAsnData.rows.slice() : [];
    sortTopAsnRows(displayRows);

    const tableWrap = document.createElement("div");
    tableWrap.classList.add("lqos-table-wrap");

    const table = document.createElement("table");
    table.classList.add("lqos-table", "lqos-table-dense", "lqos-table-auto", "lqos-circuit-traffic-table", "lqos-circuit-data-table");
    const thead = document.createElement("thead");

    const createSortableHeader = (text, sortKey, colspan = 1) => {
        const th = theading(text, colspan);
        th.style.cursor = "pointer";
        th.onclick = () => {
            if (topAsnSortColumn === sortKey) {
                topAsnSortDirection = topAsnSortDirection === "asc" ? "desc" : "asc";
            } else {
                topAsnSortColumn = sortKey;
                topAsnSortDirection = sortKey === "qoo" ? "asc" : "desc";
            }
            renderTopAsnTab();
        };
        if (topAsnSortColumn === sortKey) {
            th.innerHTML += topAsnSortDirection === "asc" ? " ▲" : " ▼";
        }
        return th;
    };

    thead.appendChild(createSortableHeader("ASN", "asn"));
    thead.appendChild(createSortableHeader(t("circuit.traffic.country"), "country"));
    thead.appendChild(createSortableHeader(t("circuit.traffic.current_rate"), "rate", 2));
    // §lqos-74t.47: D=Subscriber leg, U=Internet leg; Full(est.) = D+U.
    thead.appendChild(createSortableHeader(t("circuit.traffic.rtt_columns"), "rtt", 3));
    thead.appendChild(createSortableHeader(t("circuit.traffic.qoo_columns"), "qoo", 2));
    thead.appendChild(createSortableHeader(t("circuit.traffic.rxmit_columns"), "retransmits", 2));
    thead.appendChild(createSortableHeader(t("circuit.traffic.flows"), "flows"));
    table.appendChild(thead);

    const tbody = document.createElement("tbody");
    if (displayRows.length === 0) {
        const empty = document.createElement("tr");
        const td = document.createElement("td");
        td.colSpan = 11;
        td.classList.add("text-center", "text-muted", "small");
        td.textContent = t("circuit.traffic.no_asn_activity");
        empty.appendChild(td);
        tbody.appendChild(empty);
    } else {
        displayRows.forEach((rowData) => {
            const row = document.createElement("tr");
            row.classList.add("small");

            row.appendChild(truncatedTrafficCell(rowData.asn_name, "lqos-circuit-traffic-asn-cell"));
            row.appendChild(truncatedTrafficCell(rowData.asn_country, "lqos-circuit-traffic-country-cell"));
            row.appendChild(simpleRowTrustedHtml(formatThroughput(rowData.down_bps, plan.down)));
            row.appendChild(simpleRowTrustedHtml(formatThroughput(rowData.up_bps, plan.up)));
            row.appendChild(simpleRowTrustedHtml(formatRttNanos(rowData.rtt_down_nanos)));
            row.appendChild(simpleRowTrustedHtml(formatRttNanos(rowData.rtt_up_nanos)));
            // §lqos-74t.47: Full(est.) = subscriber + internet; honest "-" on a None leg.
            row.appendChild(simpleRowTrustedHtml(formatRttNanos(rowData.full_rtt_nanos)));
            row.appendChild(simpleRowTrustedHtml(formatQooScore(rowData.qoo_down)));
            row.appendChild(simpleRowTrustedHtml(formatQooScore(rowData.qoo_up)));
            row.appendChild(simpleRowTrustedHtml(rowData.retransmit_down_pct > 0 ? formatRetransmitFraction(rowData.retransmit_down_pct) : "-"));
            row.appendChild(simpleRowTrustedHtml(rowData.retransmit_up_pct > 0 ? formatRetransmitFraction(rowData.retransmit_up_pct) : "-"));
            row.appendChild(simpleRow(scaleNumber(rowData.flow_count)));

            tbody.appendChild(row);
        });
    }

    table.appendChild(tbody);
    annotateCircuitDataTable(table, TOP_ASN_TABLE_COLUMNS);
    tableWrap.appendChild(table);
    clearDiv(target);
    target.appendChild(tableWrap);
    updateTopAsnCountBadge();
}

function renderTrafficTab() {
    const target = document.getElementById("allTraffic");
    if (!target) {
        return;
    }

    const visibleRows = visibleTrafficRows().slice();
    const totalPages = Math.max(1, Math.ceil(toNumber(latestTrafficPage?.total_rows, 0) / trafficPageSize));
    trafficCurrentPage = Math.min(Math.max(1, trafficCurrentPage), totalPages);
    const pagedRows = visibleRows;

    let tableWrap = document.createElement("div");
    tableWrap.classList.add("lqos-table-wrap");

    let table = document.createElement("table");
    table.classList.add("lqos-table", "lqos-table-dense", "lqos-table-auto", "lqos-circuit-traffic-table", "lqos-circuit-data-table");
    let thead = document.createElement("thead");

    const createSortableHeader = (text, sortKey, colspan = 1) => {
        let th = theading(text, colspan);
        th.style.cursor = "pointer";
        th.onclick = () => {
            if (trafficSortColumn === sortKey) {
                trafficSortDirection = trafficSortDirection === "asc" ? "desc" : "asc";
            } else {
                trafficSortColumn = sortKey;
                trafficSortDirection = "desc";
            }
            trafficCurrentPage = 1;
            requestTrafficFlowsPage();
        };
        if (trafficSortColumn === sortKey) {
            th.innerHTML += trafficSortDirection === "asc" ? " ▲" : " ▼";
        }
        return th;
    };

    thead.appendChild(createSortableHeader(t("circuit.traffic.protocol"), "protocol"));
    thead.appendChild(createSortableHeader(t("circuit.traffic.current_rate"), "rate", 2));
    thead.appendChild(createSortableHeader(t("circuit.traffic.total_bytes"), "bytes", 2));
    thead.appendChild(createSortableHeader(t("circuit.traffic.total_packets"), "packets", 2));
    thead.appendChild(createSortableHeader(t("circuit.traffic.rxmit_columns"), "retransmits", 2));
    thead.appendChild(createSortableHeader(t("circuit.traffic.rtt"), "rtt", 2));
    thead.appendChild(createSortableHeader(t("circuit.traffic.qoo_columns"), "qoo", 2));
    thead.appendChild(createSortableHeader("ASN", "asn"));
    thead.appendChild(createSortableHeader(t("circuit.traffic.country"), "country"));
    thead.appendChild(createSortableHeader(t("circuit.traffic.remote_ip"), "ip"));
    thead.appendChild(theading(t("circuit.traffic.rtt_exclude")));
    table.appendChild(thead);

    let tbody = document.createElement("tbody");
    if (pagedRows.length === 0) {
        const empty = document.createElement("tr");
        const td = document.createElement("td");
        td.colSpan = 17;
        td.classList.add("text-center", "text-muted", "small");
        td.textContent = t("circuit.traffic.no_flows");
        empty.appendChild(td);
        tbody.appendChild(empty);
    } else {
        pagedRows.forEach((rowData) => {
            let row = document.createElement("tr");
            row.classList.add("small");
            row.style.opacity = toNumber(rowData.opacity, 1);

            const protoCell = truncatedTrafficCell(rowData.protocol_name, "lqos-circuit-traffic-protocol-cell");
            if (rowData.virtual_lane) {
                const vlBadge = document.createElement("span");
                vlBadge.className = "badge text-bg-primary ms-1";
                vlBadge.textContent = t("circuit.acm.flows.badge_virtual");
                protoCell.appendChild(vlBadge);
            }
            row.appendChild(protoCell);
            row.appendChild(simpleRowTrustedHtml(formatThroughput(rowData.down_bps, plan.down)));
            row.appendChild(simpleRowTrustedHtml(formatThroughput(rowData.up_bps, plan.up)));
            row.appendChild(simpleRow(scaleNumber(rowData.bytes_sent_down)));
            row.appendChild(simpleRow(scaleNumber(rowData.bytes_sent_up)));
            row.appendChild(simpleRow(scaleNumber(rowData.packets_sent_down)));
            row.appendChild(simpleRow(scaleNumber(rowData.packets_sent_up)));
            row.appendChild(simpleRowTrustedHtml(rowData.retransmit_down_pct > 0 ? formatRetransmitFraction(rowData.retransmit_down_pct) : "-"));
            row.appendChild(simpleRowTrustedHtml(rowData.retransmit_up_pct > 0 ? formatRetransmitFraction(rowData.retransmit_up_pct) : "-"));
            row.appendChild(simpleRowTrustedHtml(formatRttNanos(rowData.rtt_down_nanos)));
            row.appendChild(simpleRowTrustedHtml(formatRttNanos(rowData.rtt_up_nanos)));
            row.appendChild(simpleRowTrustedHtml(formatQooScore(rowData.qoo_down)));
            row.appendChild(simpleRowTrustedHtml(formatQooScore(rowData.qoo_up)));
            row.appendChild(truncatedTrafficCell(rowData.asn_name, "lqos-circuit-traffic-asn-cell"));
            row.appendChild(truncatedTrafficCell(rowData.asn_country, "lqos-circuit-traffic-country-cell"));
            row.appendChild(simpleRow(rowData.remote_ip));

            const td = document.createElement("td");
            td.classList.add("text-center");
            const button = document.createElement("button");
            button.type = "button";
            button.className = "btn btn-outline-secondary btn-sm flow-rtt-exclude-btn";
            button.textContent = t("circuit.rtt.exclude");
            button.disabled = !rowData.remote_ip;
            button.title = t("circuit.rtt.wizard_title");
            button.dataset.remoteIp = rowData.remote_ip;
            td.appendChild(button);
            row.appendChild(td);

            tbody.appendChild(row);
        });
    }

    table.appendChild(tbody);
    annotateCircuitDataTable(table, TRAFFIC_TABLE_COLUMNS);
    tableWrap.appendChild(table);
    clearDiv(target);
    target.appendChild(tableWrap);
    updateTrafficCountBadge();
    updateTrafficPaginationControls();
}

function fillLiveDevices(devices) {
    devices.forEach((device) => {
        let last_seen = document.getElementById("last_seen_" + device.device_id);
        let throughputDown = document.getElementById("throughputDown_" + device.device_id);
        let throughputUp = document.getElementById("throughputUp_" + device.device_id);
        let rttDown = document.getElementById("rttDown_" + device.device_id);
        let rttUp = document.getElementById("rttUp_" + device.device_id);
        let tcp_retransmitsDown = document.getElementById("tcp_retransmitsDown_" + device.device_id);
        let tcp_retransmitsUp = document.getElementById("tcp_retransmitsUp_" + device.device_id);

        if (last_seen !== null) {
            last_seen.innerHTML = formatLastSeen(device.last_seen_nanos);
        }

        if (throughputDown !== null) {
            throughputDown.innerHTML = formatThroughput(
                toNumber(device.bytes_per_second?.down, 0) * 8,
                toNumber(device.plan?.down, 0)
            );
        }

        if (throughputUp !== null) {
            throughputUp.innerHTML = formatThroughput(
                toNumber(device.bytes_per_second?.up, 0) * 8,
                toNumber(device.plan?.up, 0)
            );
        }

        if (rttDown !== null) {
            const curP50 = device.rtt_current_p50_nanos || {};
            const curP95 = device.rtt_current_p95_nanos || {};
            const totP50 = device.rtt_total_p50_nanos || {};
            const totP95 = device.rtt_total_p95_nanos || {};
            rttDown.innerHTML = formatRttMetricBlock(
                formatRttPair(curP50.down, curP95.down),
                formatRttPair(totP50.down, totP95.down)
            );
        }

        if (rttUp !== null) {
            const curP50 = device.rtt_current_p50_nanos || {};
            const curP95 = device.rtt_current_p95_nanos || {};
            const totP50 = device.rtt_total_p50_nanos || {};
            const totP95 = device.rtt_total_p95_nanos || {};
            rttUp.innerHTML = formatRttMetricBlock(
                formatRttPair(curP50.up, curP95.up),
                formatRttPair(totP50.up, totP95.up)
            );
        }

        if (tcp_retransmitsDown !== null) {
            tcp_retransmitsDown.innerHTML = formatRetransmitFraction(
                retransmitFractionFromSample(device.tcp_retransmit_sample?.down)
            );
        }

        if (tcp_retransmitsUp !== null) {
            tcp_retransmitsUp.innerHTML = formatRetransmitFraction(
                retransmitFractionFromSample(device.tcp_retransmit_sample?.up)
            );
        }

        // Local RTT histogram (5-minute window, p50 samples)
        let rttHistogram = deviceGraphs["rttHistogramGraph_" + device.device_id];
        if (rttHistogram !== undefined) {
            const curP50 = device.rtt_current_p50_nanos || {};
            const downNanos = toNumber(curP50.down, 0);
            const upNanos = toNumber(curP50.up, 0);
            const samples = [];
            if (downNanos > 0) samples.push(downNanos / 1000000);
            if (upNanos > 0) samples.push(upNanos / 1000000);
            rttHistogram.updateManyMs(samples);
        }
    });
}

function formatRttMetricBlock(currentText, totalText) {
    return "<div class='lqos-rtt-metric'>" +
        "<div class='lqos-rtt-metric-line'>" +
        "<span class='lqos-rtt-metric-label'>C:</span>" +
        "<span class='lqos-rtt-metric-value'>" + currentText + "</span>" +
        "</div>" +
        "<div class='lqos-rtt-metric-line text-secondary'>" +
        "<span class='lqos-rtt-metric-label'>T:</span>" +
        "<span class='lqos-rtt-metric-value'>" + totalText + "</span>" +
        "</div>" +
        "</div>";
}

function initialDevices(circuits) {
    let target = document.getElementById("devices");
    clearDiv(target);
    deviceGraphs = {};
    deviceGraphSpecs = [];
    deviceGraphsInitialized = false;

    circuits.forEach((circuit) => {
        let outer = document.createElement("div");
        outer.classList.add("col-12", "mb-3");
        target.appendChild(outer);

        let card = document.createElement("div");
        card.classList.add("lqos-circuit-device-card");
        outer.appendChild(card);

        let row = document.createElement("div");
        row.classList.add("row", "g-2");
        card.appendChild(row);

        let d = document.createElement("div");
        d.classList.add("col-12", "col-xl-5", "col-xxl-4", "lqos-circuit-device-summary");
        row.appendChild(d);

        // Device Information Section

        let name = document.createElement("h5");
        name.classList.add("redactable");
        const deviceIcon = document.createElement("i");
        deviceIcon.classList.add("fa", "fa-computer");
        name.appendChild(deviceIcon);
        name.appendChild(document.createTextNode(` ${circuit.device_name ?? ""}`));
        d.appendChild(name);

        let infoTableWrap = document.createElement("div");
        infoTableWrap.classList.add("lqos-table-wrap");

        let infoTable = document.createElement("table");
        infoTable.classList.add("lqos-table", "lqos-table-dense", "lqos-table-auto");
        let tbody = document.createElement("tbody");

        // MAC Row
        let tr = document.createElement("tr");
        let td = document.createElement("td");
        td.textContent = t("circuit.devices.mac");
        td.classList.add("table-label-cell");
        tr.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.classList.add("redactable");
        td.colSpan = 2;
        td.textContent = circuit.mac ?? "";
        tr.appendChild(td);
        tbody.appendChild(tr);

        // Comment Row
        let tr2 = document.createElement("tr");
        td = document.createElement("td");
        td.textContent = t("circuit.devices.comment");
        td.classList.add("table-label-cell");
        tr2.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.colSpan = 2;
        td.textContent = circuit.comment ?? "";
        tr2.appendChild(td);
        tbody.appendChild(tr2);

        // IPv4 Row
        let tr3 = document.createElement("tr");
        td = document.createElement("td");
        td.textContent = t("circuit.devices.ipv4");
        td.classList.add("table-label-cell");
        tr3.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.colSpan = 2;
        let ipv4Table = document.createElement("table");
        ipv4Table.classList.add("lqos-table", "lqos-table-dense", "lqos-table-auto");
        let ipv4Body = document.createElement("tbody");
        circuit.ipv4.forEach((ip) => {
            const ipStr = ipToString(ip[0]);
            let tr = document.createElement("tr");
            let label = document.createElement("td");
            label.textContent = ipStr + "/" + ip[1];
            label.classList.add("redactable");
            label.classList.add("small");
            tr.appendChild(label);
            let value = document.createElement("td");
            value.id = "ip_" + ipStr;
            value.innerText = "-";
            tr.appendChild(value);
            ipv4Body.appendChild(tr);
        });
        if (circuit.ipv4.length === 0) {
            let tr = document.createElement("tr");
            let label = document.createElement("td");
            label.textContent = t("circuit.devices.no_ipv4");
            tr.appendChild(label);
            ipv4Body.appendChild(tr);
        }
        ipv4Table.appendChild(ipv4Body);
        td.appendChild(ipv4Table);

        tr3.appendChild(td);
        tbody.appendChild(tr3);

        // IPv6 Row
        let tr4 = document.createElement("tr");
        td = document.createElement("td");
        td.textContent = t("circuit.devices.ipv6");
        td.classList.add("table-label-cell");
        tr4.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.colSpan = 2;

        let ipv6 = document.createElement("table");
        ipv6.classList.add("lqos-table", "lqos-table-dense", "lqos-table-auto");
        let ipv6Body = document.createElement("tbody");
        circuit.ipv6.forEach((ip) => {
            const ipStr = ipToString(ip[0]);
            let tr = document.createElement("tr");
            let label = document.createElement("td");
            label.textContent = ipStr + "/" + ip[1];
            label.classList.add("redactable");
            label.classList.add("small");
            tr.appendChild(label);
            let value = document.createElement("td");
            value.id = "ip_" + ipStr;
            value.innerText = "-";
            tr.appendChild(value);
            ipv6Body.appendChild(tr);
        });
        if (circuit.ipv6.length === 0) {
            let tr = document.createElement("tr");
            let label = document.createElement("td");
            label.textContent = t("circuit.devices.no_ipv6");
            tr.appendChild(label);
            ipv6Body.appendChild(tr);
        }
        ipv6.appendChild(ipv6Body);
        td.appendChild(ipv6);

        /*let ipv6 = "";
        circuit.ipv6.forEach((ip) => {
            ipv6 += ip[0] + "/" + ip[1] + "<br>";
        });
        if (ipv6 === "") ipv6 = "No IPv6 addresses assigned";
        td.innerHTML = ipv6;*/
        tr4.appendChild(td);
        tbody.appendChild(tr4);

        // Placeholder for Last Seen
        let tr8 = document.createElement("tr");
        td = document.createElement("td");
        td.textContent = t("common.table.last_seen");
        td.classList.add("table-label-cell");
        tr8.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.colSpan = 2;
        td.id = "last_seen_" + circuit.device_id;
        td.innerHTML = "<i class='fa fa-spinner fa-spin'></i> " + t("common.state.loading");
        tr8.appendChild(td);
        tbody.appendChild(tr8);

        // Placeholder for throughput
        let tr5 = document.createElement("tr");
        td = document.createElement("td");
        td.textContent = t("common.table.throughput");
        td.classList.add("table-label-cell");
        tr5.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.id = "throughputDown_" + circuit.device_id;
        td.innerHTML = "<i class='fa fa-spinner fa-spin'></i> " + t("common.state.loading");
        tr5.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.id = "throughputUp_" + circuit.device_id;
        td.innerHTML = "<i class='fa fa-spinner fa-spin'></i> " + t("common.state.loading");
        tr5.appendChild(td);
        tbody.appendChild(tr5);

        // Placeholder for RTT
        let tr6 = document.createElement("tr");
        td = document.createElement("td");
        td.textContent = t("circuit.devices.rtt_p50_p95");
        td.classList.add("table-label-cell");
        tr6.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell", "lqos-rtt-metric-cell");
        td.id = "rttDown_" + circuit.device_id;
        td.innerHTML = formatRttMetricBlock(t("circuit.devices.sampling"), t("circuit.devices.sampling"));
        tr6.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell", "lqos-rtt-metric-cell");
        td.id = "rttUp_" + circuit.device_id;
        td.innerHTML = formatRttMetricBlock(t("circuit.devices.sampling"), t("circuit.devices.sampling"));
        tr6.appendChild(td);
        tbody.appendChild(tr6);

        // Placeholder for TCP Retransmits
        let tr7 = document.createElement("tr");
        td = document.createElement("td");
        td.textContent = t("circuit.devices.tcp_rexmits");
        td.classList.add("table-label-cell");
        tr7.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.id = "tcp_retransmitsDown_" + circuit.device_id;
        td.innerHTML = "<i class='fa fa-spinner fa-spin'></i> " + t("common.state.loading");
        tr7.appendChild(td);
        td = document.createElement("td");
        td.classList.add("table-value-cell");
        td.id = "tcp_retransmitsUp_" + circuit.device_id;
        td.innerHTML = "<i class='fa fa-spinner fa-spin'></i> " + t("common.state.loading");
        tr7.appendChild(td);
        tbody.appendChild(tr7);

        infoTable.appendChild(tbody);
        infoTableWrap.appendChild(infoTable);
        d.appendChild(infoTableWrap);

        // Graph container (2x2)
        let graphCol = document.createElement("div");
        graphCol.classList.add("col-12", "col-xl-7", "col-xxl-8", "lqos-circuit-device-graphs");
        row.appendChild(graphCol);

        let graphRow = document.createElement("div");
        graphRow.classList.add("row", "g-2", "lqos-circuit-device-graphs-row");
        graphCol.appendChild(graphRow);

        function addGraph(divId, graphFactory) {
            let col = document.createElement("div");
            col.classList.add("col-12", "col-md-6");
            let div = document.createElement("div");
            div.id = divId;
            div.classList.add("lqos-circuit-device-graph");
            div.style.height = "250px";
            div.innerHTML = loadingBlockHtml(t("circuit.loading.chart"), "lqos-loading-block-sm");
            col.appendChild(div);
            graphRow.appendChild(col);
            deviceGraphSpecs.push({
                id: divId,
                factory: graphFactory,
            });
        }

        addGraph("throughputGraph_" + circuit.device_id, (id) => new CircuitTotalGraph(id, t("common.table.throughput")));
        addGraph("tcpRetransmitsGraph_" + circuit.device_id, (id) => new CircuitRetransmitGraph(id, t("common.table.retransmits")));
        addGraph("rttHistogramGraph_" + circuit.device_id, (id) => new WindowedLatencyHistogram(id, t("circuit.graph.rtt_histogram"), 300000));
        addGraph("pingGraph_" + circuit.device_id, (id) => new DevicePingHistogram(id));

    });
}

function initialFunnel(parentNode) {
    funnelParentNodeName = parentNode?.name || null;
    funnelParentNodeId = parentNode?.id || null;
    listenOnce("NetworkTreeLite", (msg) => {
        renderFunnel(resolveFunnelState(msg, parentNode));
        if (funnelSubscription) {
            funnelSubscription.dispose();
        }
        funnelSubscription = subscribeWS(["NetworkTreeLite"], onTreeEvent);
    });
    wsClient.send({ NetworkTreeLite: {} });
}

function onTreeEvent(msg) {
    if (msg.event !== "NetworkTreeLite" || (!funnelParentNodeName && !funnelParentNodeId)) {
        return;
    }

    const state = resolveFunnelState(msg, {
        id: funnelParentNodeId,
        name: funnelParentNodeName,
    });
    const nextParents = state ? state.parentIndexes : [];
    const nextSignature = state ? state.parentSignature : [];
    const shouldRebuild =
        !arrayEquals(nextParents, funnelParents) ||
        !arrayEquals(nextSignature, funnelParentSignature);

    if (shouldRebuild) {
        renderFunnel(state);
    }

    funnelParents.forEach((parent) => {
        const nodeEntry = msg.data[parent];
        if (!nodeEntry || !nodeEntry[1] || !funnelGraphs[parent]) return;
        let myMessage = nodeEntry[1];
        let tpGraph = funnelGraphs[parent].tp;
        let rxmitGraph = funnelGraphs[parent].rxmit;
        let rttGraph = funnelGraphs[parent].rtt;

        tpGraph.update(
            toNumber(myMessage.current_throughput[0], 0) * 8,
            toNumber(myMessage.current_throughput[1], 0) * 8
        );
        let rxmit = [0, 0];
        const packetsDown = retransmitPacketsForNode(myMessage, 0);
        const packetsUp = retransmitPacketsForNode(myMessage, 1);
        const retransmitsDown = toNumber(myMessage.current_retransmits[0], 0);
        const retransmitsUp = toNumber(myMessage.current_retransmits[1], 0);
        if (retransmitsDown > 0 && packetsDown > 0) {
            rxmit[0] = (retransmitsDown / packetsDown) * 100.0;
        }
        if (retransmitsUp > 0 && packetsUp > 0) {
            rxmit[1] = (retransmitsUp / packetsUp) * 100.0;
        }
        rxmitGraph.update(rxmit[0], rxmit[1]);
        rttGraph.updateManyMs(myMessage.rtts);
    });
}

function isCakeTabActive() {
    return document.getElementById("cake-tab")?.classList.contains("active") ?? false;
}

function showCakeWaitingMessage() {
    if (cakeHasReceivedData || !isCakeTabActive()) {
        return;
    }
    const root = document.getElementById("cakeMatrix");
    if (root && !cakeMatrix && root.childElementCount === 0) {
        root.innerHTML = `<div class="lqos-loading-block lqos-loading-block-sm"><i class="fa fa-spinner fa-spin"></i><span>${t("circuit.cake.waiting_samples")}</span></div>`;
    }
}

function startCakeSubscription() {
    if (cakeChannel) {
        return;
    }
    cakeHasReceivedData = false;
    cakeNoDataTimeout = setTimeout(showCakeWaitingMessage, 3000);
    cakeChannel = new DirectChannel({
        CakeWatcher: {
            circuit: circuit_id
        }
    }, (msg) => {
        latestCakeMsg = msg;
        setQueueTypeDisplayFromKinds(msg?.kind_down, msg?.kind_up);
        if (cakeNoDataTimeout) {
            clearTimeout(cakeNoDataTimeout);
            cakeNoDataTimeout = null;
        }
        if (!cakeHasReceivedData) {
            cakeHasReceivedData = true;
            if (!updateCakeTabAvailability(msg)) {
                stopCakeSubscription();
                return;
            }
        }
        ensureCakeMatrix();
        applyCakeMessage(msg);
    });
}

function stopCakeSubscription() {
    if (cakeNoDataTimeout) {
        clearTimeout(cakeNoDataTimeout);
        cakeNoDataTimeout = null;
    }
    if (cakeChannel) {
        wsClient.send({ Private: { StopCakeWatcher: null } });
        cakeChannel.close();
        cakeChannel = null;
    }
}

// ---------------------------------------------------------------------------
// E3 — admin actions (rate edit, remove) + the bridge publish lifecycle.
// Affordances render for Admin sessions only (window.USER_ROLE from the
// template); the backend re-checks the role on every write. The lifecycle
// follows the broker's own publish records (BridgePublishStatus): saves
// settle ✓/✗ honestly, rejects are never retried, bridge-down disables the
// bar (F-E3).
// ---------------------------------------------------------------------------

const ADMIN_POLL_INTERVAL_MS = 1000;
const ADMIN_POLL_TIMEOUT_MS = 90000;

let adminBar = null;
let adminPollTimer = null;
let overrideSpeedsState = null;

function adminButtons() {
    if (!adminBar) {
        return [];
    }
    return Array.from(adminBar.querySelectorAll("button"));
}

function fetchPublishStatus(onComplete, onError) {
    sendWsRequest(
        "BridgePublishStatus",
        { BridgePublishStatus: {} },
        (msg) => onComplete(msg?.data ?? []),
        onError,
    );
}

function refreshAdminHealthGate() {
    sendWsRequest(
        "BridgeHealthStatus",
        { BridgeHealthStatus: {} },
        (msg) => {
            const verdict = msg?.data?.verdict ?? null;
            const enabled = actionsEnabledForHealth(verdict);
            adminButtons().forEach((button) => {
                button.disabled = !enabled;
                button.title = enabled ? "" : t("circuit.actions.bridge_unreachable");
            });
        },
        () => { /* no supervisor data: leave buttons as-is */ },
    );
}

function stopAdminPoll() {
    if (adminPollTimer !== null) {
        window.clearInterval(adminPollTimer);
        adminPollTimer = null;
    }
}

function startOutcomePoll(generation, onApplied) {
    stopAdminPoll();
    const startedAt = Date.now();
    adminPollTimer = window.setInterval(() => {
        fetchPublishStatus((records) => {
            // F-NA: correlate by the MINTED generation (the ws response
            // carries it) — never by new-generation-key diffing, which
            // is blind to return-to-base dispatches (revert-to-plan
            // lands on a generation the ring already retains). A null
            // outcome just means the publisher has not reached the
            // minted generation yet (the mint can land a round later
            // than a pre-write-loaded publish round) — keep polling.
            const outcome = outcomeForGeneration(records, generation);
            if (!outcome) {
                if (Date.now() - startedAt > ADMIN_POLL_TIMEOUT_MS) {
                    stopAdminPoll();
                    // Watchdog: no ack from the broker within the window.
                    // Honest terminal text; never retried from the UI.
                    setActionSettled(adminBar, { status: "rejected", reason: "NO_ACK_FROM_BRIDGE" });
                }
                return;
            }
            if (outcome.status === "pending") {
                setActionSettled(adminBar, outcome);
                return; // keep polling until it settles
            }
            stopAdminPoll();
            const verdict = setActionSettled(adminBar, outcome);
            refreshAdminHealthGate();
            if (verdict === "applied") {
                requestCircuitRateRefresh();
                if (onApplied) {
                    onApplied();
                }
            }
        }, () => { /* transient ws hiccup: keep polling */ });
    }, ADMIN_POLL_INTERVAL_MS);
}

/// Runs one admin action: the save dispatches, the ws response carries
/// the minted post-write generation, and the publish lifecycle is
/// followed for THAT generation to a settled outcome.
function dispatchAdminAction(saveFn, onApplied) {
    saveFn((generation) => {
        setActionPending(adminBar, t("circuit.actions.applying"));
        startOutcomePoll(generation, onApplied);
    }, (message) => {
        // Save rejected locally (validation/authz/persistence).
        setActionSettled(adminBar, { status: "rejected", reason: message || "SAVE_FAILED" });
    });
}

function makeAdminButton(iconClasses, label, buttonClass, onClick) {
    const button = document.createElement("button");
    button.classList.add("btn", "btn-sm", buttonClass, "me-2");
    const icon = document.createElement("i");
    icon.classList.add(...iconClasses, "me-1");
    button.appendChild(icon);
    button.appendChild(document.createTextNode(label));
    button.addEventListener("click", onClick);
    return button;
}

function circuitOverrideBadge() {
    return document.getElementById("circuitOverrideBadge");
}

/// Display pin (a), cheap slice: when an operator override exists the
/// header carries an honest marker (SUSPENDED for the 0.01 floor,
/// "overridden" otherwise) — the base plan stays visible in the
/// Min/Max slots and the programmed (effective) rates update from the
/// bridge once applied.
function renderOverrideBadge(speeds) {
    const badge = circuitOverrideBadge();
    if (!badge) {
        return;
    }
    badge.textContent = "";
    if (!speeds) {
        badge.classList.add("d-none");
        return;
    }
    badge.classList.remove("d-none");
    if (isSuspendedOverride(speeds)) {
        badge.classList.add("text-bg-danger");
        badge.title = t("circuit.badge.suspended_title");
        badge.appendChild(document.createTextNode(t("circuit.badge.suspended")));
    } else {
        badge.classList.add("text-bg-warning");
        const rates = [
            speeds.min_download_bandwidth,
            speeds.max_download_bandwidth,
            speeds.min_upload_bandwidth,
            speeds.max_upload_bandwidth,
        ].map((value) => (value === null || value === undefined ? "plan" : value)).join("/");
        badge.title = t("circuit.badge.override_title", {rates});
        badge.appendChild(document.createTextNode(t("circuit.badge.overridden")));
    }
}

function refreshCircuitOverrideState() {
    sendWsRequest(
        "GetCircuitSpeedOverrideResult",
        { GetCircuitSpeedOverride: { circuit_id } },
        (msg) => {
            if (msg && msg.circuit_id === circuit_id) {
                overrideSpeedsState = msg.data ?? null;
                renderOverrideBadge(overrideSpeedsState);
            }
        },
        () => { /* transient: state stays as-is */ },
    );
}

function dispatchSpeedOverride(speeds, onApplied) {
    dispatchAdminAction((onSaved, onSaveError) => {
        sendWsRequest(
            "SetCircuitSpeedOverrideResult",
            { SetCircuitSpeedOverride: { circuit_id, speeds } },
            (msg) => {
                if (msg && msg.ok) {
                    if (msg.changed === false) {
                        // No-op dispatch: the stored override already
                        // equaled the request — no file write, no new
                        // generation. Settle immediately; polling would
                        // run to the watchdog and false-NO_ACK.
                        stopAdminPoll();
                        setActionSettled(adminBar, { status: "noop" });
                        refreshAdminHealthGate();
                        refreshCircuitOverrideState();
                    } else if (msg.generation) {
                        // F-NA: the response carries the MINTED post-write
                        // generation — the poll follows THIS generation.
                        onSaved(msg.generation);
                    } else {
                        // A real write whose mint failed: no correlation
                        // key exists. Honest terminal state rather than a
                        // guess (the bridge may still apply it; the badge
                        // refresh on next load shows the truth).
                        onSaveError("NO_GENERATION_MINTED");
                    }
                } else {
                    onSaveError(msg?.message ?? "OVERRIDE_REJECTED");
                }
            },
            (message) => onSaveError(message?.message ?? "OVERRIDE_FAILED"),
        );
    }, onApplied);
}

function openRateModal() {
    const fields = document.getElementById("circuitRateFields");
    const errorBox = document.getElementById("circuitRateError");
    clearDiv(fields);
    errorBox.classList.add("d-none");
    // Prefill from the operator override when one exists; otherwise
    // the circuit's base plan (first device row).
    const base = circuitConfigDevices?.[0] ?? {};
    const speeds = overrideSpeedsState ?? {
        min_download_bandwidth: base.download_min_mbps,
        max_download_bandwidth: base.download_max_mbps,
        min_upload_bandwidth: base.upload_min_mbps,
        max_upload_bandwidth: base.upload_max_mbps,
    };
    const note = document.createElement("div");
    note.classList.add("text-muted", "small", "mb-2");
    note.textContent = overrideSpeedsState
        ? t("circuit.rates.intro")
        : t("circuit.rates.intro_edit");
    fields.appendChild(note);
    [
        ["min_download_bandwidth", () => t("circuit.rates.down_min")],
        ["max_download_bandwidth", () => t("circuit.rates.down_max")],
        ["min_upload_bandwidth", () => t("circuit.rates.up_min")],
        ["max_upload_bandwidth", () => t("circuit.rates.up_max")],
    ].forEach(([key, label]) => {
        const row = document.createElement("div");
        row.classList.add("mb-2");
        const inputLabel = document.createElement("label");
        inputLabel.classList.add("form-label", "mb-0", "small");
        inputLabel.textContent = label();
        const input = document.createElement("input");
        input.type = "number";
        input.step = "any";
        input.min = "0.01";
        input.classList.add("form-control", "form-control-sm");
        input.dataset.field = key;
        const value = speeds[key];
        input.value = value === null || value === undefined ? "" : String(value);
        row.appendChild(inputLabel);
        row.appendChild(input);
        fields.appendChild(row);
    });
    bootstrap.Modal.getOrCreateInstance(document.getElementById("circuitRateModal")).show();
}

function saveRateModal() {
    const errorBox = document.getElementById("circuitRateError");
    const rates = {};
    // translatable: false — "#circuitRateFields input[data-field]" is a DOM selector, not a label
    document.querySelectorAll("#circuitRateFields input[data-field]").forEach((input) => {
        rates[input.dataset.field] = input.value === "" ? null : Number(input.value);
    });
    const errors = validateRateInputs({
        download_min_mbps: rates.min_download_bandwidth,
        upload_min_mbps: rates.min_upload_bandwidth,
        download_max_mbps: rates.max_download_bandwidth,
        upload_max_mbps: rates.max_upload_bandwidth,
    });
    if (errors.length > 0) {
        errorBox.textContent = errors[0];
        errorBox.classList.remove("d-none");
        return;
    }
    bootstrap.Modal.getOrCreateInstance(document.getElementById("circuitRateModal")).hide();
    dispatchSpeedOverride(rates, null);
    refreshCircuitOverrideState();
}

function revertRateOverride() {
    bootstrap.Modal.getOrCreateInstance(document.getElementById("circuitRateModal")).hide();
    dispatchSpeedOverride(null, null);
    refreshCircuitOverrideState();
}

function initAdminActions() {
    const root = document.getElementById("circuitAdminActions");
    if (!root || !isAdminRole(window.USER_ROLE)) {
        return; // read-only sessions get no affordances (backend still re-checks)
    }
    clearDiv(root);
    adminBar = document.createElement("div");
    adminBar.classList.add("d-flex", "align-items-center", "flex-wrap");
    adminBar.appendChild(makeAdminButton(["fa", "fa-pencil"], t("circuit.rates.edit"), "btn-outline-primary", openRateModal));
    root.appendChild(adminBar);
    document.getElementById("circuitRateSave").addEventListener("click", saveRateModal);
    document.getElementById("circuitRateRevert").addEventListener("click", revertRateOverride);
    refreshAdminHealthGate();
    refreshCircuitOverrideState();
}

function loadInitial() {
    initTooltipsWithin(document);
    initExcludeRttToggle();
    initAcmToggle();
    initFlowFilters();
    initQueuingActivityControls();
    loadRttThresholds();
    requestCircuitById((payload) => {
        const circuits = payload.devices || [];
        queueStatsMode = payload.queue_stats_mode || "live";
        const header = applyCircuitHeaderPayload(payload);
        if (!header) {
            return;
        }
        const {circuit, parentNode, assignedRate} = header;
        circuitConfigDevices = circuits;
        plan = assignedRate;
        latestCircuitDevices = circuits;
        circuitSqmOverride = circuit.sqm_override || "";
        setQueueTypeDisplayFromKinds(latestCakeMsg?.kind_down, latestCakeMsg?.kind_up);
        initialDevices(circuits);
        speedometer = new BitsPerSecondGauge("bitsGauge", t("common.table.plan"));
        qooGauge = new QooScoreGauge("qooGauge");
        totalThroughput = new CircuitTotalGraph("throughputGraph", t("circuit.stats.throughput"));
        totalRetransmits = new CircuitRetransmitGraph("rxmitGraph", t("circuit.stats.retransmits"));
        initTabLifecycle(parentNode);
        updateQueuingActivityCards();

        connectCircuitSummaryChannel();
        startCircuitRateRefresh();
        initAdminActions();
    }, () => {
        alert(t("circuit.not_found", {id: circuit_id}));
    });
}

function cleanupCircuitPage() {
    if (queuingActivityVisibilityHandler) {
        document.removeEventListener("visibilitychange", queuingActivityVisibilityHandler);
        queuingActivityVisibilityHandler = null;
    }
    if (channelLink) {
        wsClient.send({ Private: { StopCircuitWatcher: null } });
        channelLink.close();
        channelLink = null;
    }
    stopCakeSubscription();
    if (cakeMatrix) {
        cakeMatrix.destroy();
        cakeMatrix = null;
    }
    if (pinger) {
        stopPingMonitor();
    }
    devicePollTimer = clearPollingTimer(devicePollTimer);
    sankeyPollTimer = clearPollingTimer(sankeyPollTimer);
    topAsnPollTimer = clearPollingTimer(topAsnPollTimer);
    trafficPollTimer = clearPollingTimer(trafficPollTimer);
    circuitRatePollTimer = clearPollingTimer(circuitRatePollTimer);
    stopAdminPoll();
    if (funnelSubscription) {
        funnelSubscription.dispose();
        funnelSubscription = null;
    }
    funnelInitialized = false;
    funnelParentNodeName = null;
    funnelParentNodeId = null;
    if (queuingActivityGraph) {
        queuingActivityGraph.dispose();
        queuingActivityGraph = null;
    }
    Object.values(deviceGraphs).forEach((graph) => {
        if (graph && typeof graph.dispose === "function") {
            graph.dispose();
        }
    });
    if (dnsHistogramGraph) {
        dnsHistogramGraph.chart?.dispose?.();
        dnsHistogramGraph = null;
    }
    dnsResolversTable = null;
    dnsPayloadSeen = false;
    deviceGraphs = {};
    deviceGraphSpecs = [];
    deviceGraphsInitialized = false;
}

window.addEventListener("beforeunload", cleanupCircuitPage);
loadInitial();
