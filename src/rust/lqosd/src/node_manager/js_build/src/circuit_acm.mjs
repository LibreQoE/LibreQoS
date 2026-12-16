// Virtual Lanes (ACM v2) circuit panel: ISP-friendly live status, lanes overview
// (Plan Lane vs. active Virtual Lane), per-lane Flows & ASNs table, and a
// collapsible Advanced Diagnostics drawer for internal CAKE/detector counters.

export const ACM_CLASS_KEYS = {
    local: "circuit.acm.class.local",
    shared: "circuit.acm.class.shared",
    ambiguous: "circuit.acm.class.ambiguous",
    app_limited: "circuit.acm.class.app_limited",
    own_queue: "circuit.acm.class.own_queue",
    unclassified: "circuit.acm.class.unclassified",
};

export const ACM_CLASS_BADGES = {
    local: "text-bg-success",
    shared: "text-bg-warning",
    ambiguous: "text-bg-secondary",
    app_limited: "text-bg-info",
    own_queue: "text-bg-info",
    unclassified: "text-bg-secondary",
};

export const ACM_LANE_STATE_KEYS = {
    entry: "circuit.acm.lane.state.entry",
    drain: "circuit.acm.lane.state.drain",
    hold: "circuit.acm.lane.state.hold",
    probe: "circuit.acm.lane.state.probe",
    blind_hold: "circuit.acm.lane.state.blind_hold",
    dissolving: "circuit.acm.lane.state.dissolving",
};

export const ACM_LANE_STATE_BADGES = {
    entry: "text-bg-info",
    drain: "text-bg-warning",
    hold: "text-bg-success",
    probe: "text-bg-primary",
    blind_hold: "text-bg-secondary",
    dissolving: "text-bg-secondary",
};

function defaultTranslate(key, vars) {
    if (typeof globalThis.t === "function") {
        return globalThis.t(key, vars);
    }
    return key;
}

// Static catalog references for the i18n extractor.
function acmCatalogKeyRefs() {
    return [
        t("circuit.acm.confidence"),
        t("circuit.acm.base_rtt"),
        t("circuit.acm.p50_rtt"),
        t("circuit.acm.p90_rtt"),
        t("circuit.acm.local_sojourn"),
        t("circuit.acm.delivered"),
        t("circuit.acm.offered"),
        t("circuit.acm.flow_rate_spread"),
        t("circuit.acm.retransmits"),
        t("circuit.acm.sampled_flows"),
        t("circuit.acm.active_flows"),
        t("circuit.acm.buckets"),
        t("circuit.acm.way_hits"),
        t("circuit.acm.way_collisions"),
        t("circuit.acm.memory"),
        t("circuit.acm.class.local"),
        t("circuit.acm.class.shared"),
        t("circuit.acm.class.ambiguous"),
        t("circuit.acm.class.app_limited"),
        t("circuit.acm.class.own_queue"),
        t("circuit.acm.class.unclassified"),
        t("circuit.acm.visibility_only"),
        t("circuit.acm.lane.active_badge"),
        t("circuit.acm.lane.heading"),
        t("circuit.acm.lane.rate"),
        t("circuit.acm.lane.achieved"),
        t("circuit.acm.lane.rtt"),
        t("circuit.acm.lane.members"),
        t("circuit.acm.lane.queued"),
        t("circuit.acm.lane.aqm"),
        t("circuit.acm.lane.shaped"),
        t("circuit.acm.lane.state.entry"),
        t("circuit.acm.lane.state.drain"),
        t("circuit.acm.lane.state.hold"),
        t("circuit.acm.lane.state.probe"),
        t("circuit.acm.lane.state.blind_hold"),
        t("circuit.acm.lane.state.dissolving"),
        t("circuit.acm.status.active"),
        t("circuit.acm.status.monitoring"),
        t("circuit.acm.status.plan_limit"),
        t("circuit.acm.status.shared_ap"),
        t("circuit.acm.status.off"),
        t("circuit.acm.explain.active", { flows: 0, rate: "", delta: "", plan: "" }),
        t("circuit.acm.explain.monitoring"),
        t("circuit.acm.explain.plan_limit", { sojourn: "" }),
        t("circuit.acm.explain.shared_ap", { parent: "" }),
        t("circuit.acm.explain.off"),
        t("circuit.acm.lanes.heading"),
        t("circuit.acm.lanes.col.lane"),
        t("circuit.acm.lanes.col.state"),
        t("circuit.acm.lanes.col.ceiling"),
        t("circuit.acm.lanes.col.throughput"),
        t("circuit.acm.lanes.col.latency"),
        t("circuit.acm.lanes.col.flows_asns"),
        t("circuit.acm.lanes.col.aqm"),
        t("circuit.acm.lanes.plan_lane"),
        t("circuit.acm.lanes.plan_state"),
        t("circuit.acm.lanes.virtual_lane_down"),
        t("circuit.acm.lanes.virtual_lane_up"),
        t("circuit.acm.lanes.filter.all"),
        t("circuit.acm.lanes.filter.virtual"),
        t("circuit.acm.lanes.filter.plan"),
        t("circuit.acm.flows.heading"),
        t("circuit.acm.flows.col.lane"),
        t("circuit.acm.flows.col.asn"),
        t("circuit.acm.flows.col.remote_ip"),
        t("circuit.acm.flows.col.subscriber_ip"),
        t("circuit.acm.flows.col.protocol"),
        t("circuit.acm.flows.col.rate"),
        t("circuit.acm.flows.col.rtt"),
        t("circuit.acm.flows.badge_virtual"),
        t("circuit.acm.flows.badge_plan"),
        t("circuit.acm.flows.empty"),
        t("circuit.acm.flows.unknown_asn"),
    ];
}

export function acmLaneStateLabel(stateId, translate = defaultTranslate) {
    return translate(ACM_LANE_STATE_KEYS[stateId] ?? ACM_LANE_STATE_KEYS.entry);
}

export function acmLaneStateBadge(stateId) {
    return ACM_LANE_STATE_BADGES[stateId] ?? ACM_LANE_STATE_BADGES.entry;
}

export function acmClassLabel(classId, translate = defaultTranslate) {
    return translate(ACM_CLASS_KEYS[classId] ?? ACM_CLASS_KEYS.unclassified);
}

export function acmClassBadge(classId) {
    return ACM_CLASS_BADGES[classId] ?? ACM_CLASS_BADGES.unclassified;
}

export function formatAcmUs(us) {
    const value = Number(us);
    if (!Number.isFinite(value) || value < 0) {
        return "—";
    }
    if (value >= 1000) {
        return `${(value / 1000).toFixed(1)} ms`;
    }
    return `${Math.round(value)} µs`;
}

export function formatAcmBps(bps) {
    const value = Number(bps);
    if (!Number.isFinite(value) || value <= 0) {
        return "—";
    }
    const mbps = value / 1_000_000;
    if (mbps >= 1000) {
        return `${(mbps / 1000).toFixed(2)} Gbps`;
    }
    if (mbps >= 10) {
        return `${mbps.toFixed(1)} Mbps`;
    }
    if (mbps >= 1) {
        return `${mbps.toFixed(2)} Mbps`;
    }
    return `${Math.round(value / 1_000)} Kbps`;
}

export function formatAcmBytes(bytes) {
    const value = Number(bytes);
    if (!Number.isFinite(value) || value < 0) {
        return "—";
    }
    if (value >= 1024 * 1024 * 1024) {
        return `${(value / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
    }
    if (value >= 1024 * 1024) {
        return `${(value / (1024 * 1024)).toFixed(1)} MiB`;
    }
    if (value >= 1024) {
        return `${(value / 1024).toFixed(1)} KiB`;
    }
    return `${value} B`;
}

function summarizeTopAsns(flows, translate, limit = 3) {
    if (!Array.isArray(flows) || flows.length === 0) {
        return "";
    }
    const seen = new Set();
    const names = [];
    for (const f of flows) {
        const name = (f?.asn_name || "").trim()
            || (Number(f?.asn_id) > 0 ? `AS${f.asn_id}` : translate("circuit.acm.flows.unknown_asn"));
        if (!seen.has(name)) {
            seen.add(name);
            names.push(name);
            if (names.length >= limit) {
                break;
            }
        }
    }
    return names.join(", ");
}

function formatFlowAsnLabel(flow, translate) {
    const name = (flow?.asn_name || "").trim();
    const id = Number(flow?.asn_id || 0);
    if (name && id > 0) {
        // translatable: false — "(AS )" is a BGP autonomous system identifier prefix
        return `${name} (AS${id})`;
    }
    if (name) {
        return name;
    }
    if (id > 0) {
        return `AS${id}`;
    }
    return translate("circuit.acm.flows.unknown_asn");
}

function formatFlowRate(flow) {
    const down = Number(flow?.down_bps || 0);
    const up = Number(flow?.up_bps || 0);
    if (down <= 0 && up <= 0) {
        return "—";
    }
    if (up <= 0) {
        return `${formatAcmBps(down)} ↓`;
    }
    if (down <= 0) {
        return `${formatAcmBps(up)} ↑`;
    }
    return `${formatAcmBps(down)} ↓ / ${formatAcmBps(up)} ↑`;
}

function formatFlowRtt(flow) {
    const downNs = Number(flow?.rtt_down_nanos || 0);
    const upNs = Number(flow?.rtt_up_nanos || 0);
    const chosenNs = downNs > 0 ? downNs : upNs;
    if (chosenNs <= 0) {
        return "—";
    }
    return formatAcmUs(chosenNs / 1_000);
}

/** The per-direction table rows (label key + both formatted values). */
export function acmRows(acm) {
    const down = acm?.download ?? {};
    const up = acm?.upload ?? {};
    return [
        {
            labelKey: "circuit.acm.base_rtt",
            down: formatAcmUs(down.base_rtt_us),
            up: formatAcmUs(up.base_rtt_us),
        },
        {
            labelKey: "circuit.acm.p50_rtt",
            down: formatAcmUs(down.p50_rtt_us),
            up: formatAcmUs(up.p50_rtt_us),
        },
        {
            labelKey: "circuit.acm.p90_rtt",
            down: formatAcmUs(down.p90_rtt_us),
            up: formatAcmUs(up.p90_rtt_us),
        },
        {
            labelKey: "circuit.acm.local_sojourn",
            down: formatAcmUs(down.local_sojourn_p99_us),
            up: formatAcmUs(up.local_sojourn_p99_us),
        },
        {
            labelKey: "circuit.acm.delivered",
            down: formatAcmBps(down.delivered_bps),
            up: formatAcmBps(up.delivered_bps),
        },
        {
            labelKey: "circuit.acm.offered",
            down: formatAcmBps(down.offered_bps),
            up: formatAcmBps(up.offered_bps),
        },
        {
            labelKey: "circuit.acm.flow_rate_spread",
            down: `${formatAcmBps(down.fastest_flow_bps)} / ${formatAcmBps(down.slowest_flow_bps)}`,
            up: `${formatAcmBps(up.fastest_flow_bps)} / ${formatAcmBps(up.slowest_flow_bps)}`,
        },
        {
            labelKey: "circuit.acm.retransmits",
            down: String(down.retransmits ?? 0),
            up: String(up.retransmits ?? 0),
        },
        {
            labelKey: "circuit.acm.sampled_flows",
            down: `${down.inflated_flows ?? 0} / ${down.flows ?? 0}`,
            up: `${up.inflated_flows ?? 0} / ${up.flows ?? 0}`,
        },
    ];
}

function resolveStatusBanner(acm, laneDown, laneUp, context, translate) {
    const primaryLane = laneDown || laneUp;
    if (primaryLane) {
        const isUpOnly = !laneDown && Boolean(laneUp);
        const totalFlows = Number(laneDown?.member_flows ?? 0) + Number(laneUp?.member_flows ?? 0);
        const peakDelta = Math.max(Number(laneDown?.delta_rtt_us ?? 0), Number(laneUp?.delta_rtt_us ?? 0));
        const fallbackPlan = isUpOnly
            ? (context?.planUpBps || 0)
            : (context?.planDownBps || 0);
        return {
            badgeClass: "badge text-bg-primary",
            badgeText: translate("circuit.acm.status.active"),
            modeBadgeClass: `badge ${acmLaneStateBadge(primaryLane.state)}`,
            modeBadgeText: acmLaneStateLabel(primaryLane.state, translate),
            summaryText: translate("circuit.acm.explain.active", {
                flows: totalFlows,
                rate: formatAcmBps(primaryLane.lane_rate_bps),
                delta: formatAcmUs(peakDelta),
                plan: formatAcmBps(primaryLane.plan_rate_bps || fallbackPlan),
            }),
        };
    }
    if (context && context.effectiveEnabled === false) {
        return {
            badgeClass: "badge text-bg-secondary",
            badgeText: translate("circuit.acm.status.off"),
            modeBadgeClass: "badge text-bg-secondary d-none",
            modeBadgeText: "",
            summaryText: translate("circuit.acm.explain.off"),
        };
    }
    const sojournUs = Math.max(
        Number(acm?.download?.local_sojourn_p99_us ?? 0),
        Number(acm?.upload?.local_sojourn_p99_us ?? 0),
    );
    if (acm?.class === "own_queue" || sojournUs >= 50_000) {
        return {
            badgeClass: "badge text-bg-info",
            badgeText: translate("circuit.acm.status.plan_limit"),
            modeBadgeClass: "badge text-bg-secondary d-none",
            modeBadgeText: "",
            summaryText: translate("circuit.acm.explain.plan_limit", {
                sojourn: formatAcmUs(sojournUs),
            }),
        };
    }
    if (acm?.class === "shared") {
        // translatable: false — network hardware acronym fallback when parent node name is absent
        const parent = (context?.parentNodeName || "").trim() || "AP/OLT";
        return {
            badgeClass: "badge text-bg-warning",
            badgeText: translate("circuit.acm.status.shared_ap"),
            modeBadgeClass: "badge text-bg-secondary d-none",
            modeBadgeText: "",
            summaryText: translate("circuit.acm.explain.shared_ap", { parent }),
        };
    }
    return {
        badgeClass: "badge text-bg-success",
        badgeText: translate("circuit.acm.status.monitoring"),
        modeBadgeClass: "badge text-bg-secondary d-none",
        modeBadgeText: "",
        summaryText: translate("circuit.acm.explain.monitoring"),
    };
}

function appendCell(doc, tr, text, className = "") {
    const td = doc.createElement("td");
    if (className) {
        td.className = className;
    }
    td.textContent = text;
    tr.appendChild(td);
    return td;
}

const SVG_NS = "http://www.w3.org/2000/svg";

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

function buildSankeySvg(lane, vlFlows, planFlows, context, doc, translate) {
    const planDown = Number(context?.planDownBps || lane?.plan_rate_bps || 0);
    const delDown = Number(context?.deliveredDownBps || 0);
    const laneRate = Number(lane?.lane_rate_bps || 0);
    const vlAchieved = Number(lane?.achieved_bps || 0);
    const planLabel = planDown > 0 ? formatAcmBps(planDown) : translate("circuit.acm.lanes.plan_state");
    const laneFilter = context?.laneFilter || "all";
    const onSelect = typeof context?.onSelectLaneFilter === "function"
        ? context.onSelectLaneFilter
        : null;

    const svg = svgEl(doc, "svg", {
        viewBox: "0 0 640 210",
        class: "lqos-vl-sankey-svg",
        role: "img",
        "aria-label": translate("circuit.acm.lanes.heading"),
    });

    const defs = svgEl(doc, "defs");
    // Plan highway blue gradient
    const gPlan = svgEl(doc, "linearGradient", { id: "vlPlanGrad", x1: "0%", y1: "0%", x2: "100%", y2: "0%" });
    gPlan.appendChild(svgEl(doc, "stop", { offset: "0%", "stop-color": "#38bdf8", "stop-opacity": "0.92" }));
    gPlan.appendChild(svgEl(doc, "stop", { offset: "55%", "stop-color": "#0ea5e9", "stop-opacity": "0.82" }));
    gPlan.appendChild(svgEl(doc, "stop", { offset: "100%", "stop-color": "#38bdf8", "stop-opacity": "0.92" }));
    defs.appendChild(gPlan);

    // Virtual lane branch blue -> amber gradient
    const gVl = svgEl(doc, "linearGradient", { id: "vlBranchGrad", x1: "0%", y1: "0%", x2: "100%", y2: "0%" });
    gVl.appendChild(svgEl(doc, "stop", { offset: "0%", "stop-color": "#38bdf8", "stop-opacity": "0.75" }));
    gVl.appendChild(svgEl(doc, "stop", { offset: "42%", "stop-color": "#f59e0b", "stop-opacity": "0.88" }));
    gVl.appendChild(svgEl(doc, "stop", { offset: "100%", "stop-color": "#fbbf24", "stop-opacity": "0.95" }));
    defs.appendChild(gVl);

    // Subtle glow filter
    const glow = svgEl(doc, "filter", { id: "vlGlow", x: "-10%", y: "-20%", width: "120%", height: "140%" });
    glow.appendChild(svgEl(doc, "feGaussianBlur", { stdDeviation: "2.4", result: "blur" }));
    const merge = svgEl(doc, "feMerge");
    merge.appendChild(svgEl(doc, "feMergeNode", { in: "blur" }));
    merge.appendChild(svgEl(doc, "feMergeNode", { in: "SourceGraphic" }));
    glow.appendChild(merge);
    defs.appendChild(glow);
    svg.appendChild(defs);

    // Left vertical Plan Capacity rail
    const railX = 96;
    const railW = 18;
    const railTop = 18;
    const railBot = 192;
    const railMid = (railTop + railBot) / 2;

    // Subtle tick scale left of rail
    for (let y = railTop + 8; y < railBot; y += 16) {
        svg.appendChild(svgEl(doc, "circle", {
            cx: railX - 10,
            cy: y,
            r: 1.2,
            fill: "#38bdf8",
            opacity: "0.35",
        }));
    }

    // Left capacity badge ("58.0 Mbps")
    // translatable: false — "rgba(14, 165, 233, 0.14)", "rgba(56, 189, 248, 0.7)" are SVG color tokens
    svg.appendChild(svgEl(doc, "rect", {
        x: 4,
        y: railMid - 14,
        width: 74,
        height: 28,
        rx: 6,
        fill: "rgba(14, 165, 233, 0.14)",
        stroke: "rgba(56, 189, 248, 0.7)",
        "stroke-width": "1.2",
    }));
    // translatable: false — "ui-monospace, SFMono-Regular, Menlo, monospace" is a CSS font stack
    const MONO_FONT = "ui-monospace, SFMono-Regular, Menlo, monospace";
    const capText = svgEl(doc, "text", {
        x: 41,
        y: railMid + 4,
        "text-anchor": "middle",
        fill: "currentColor",
        "font-size": "11",
        "font-weight": "600",
        "font-family": MONO_FONT,
    });
    capText.textContent = planLabel;
    svg.appendChild(capText);
    svg.appendChild(svgEl(doc, "line", {
        x1: 78,
        y1: railMid,
        x2: railX,
        y2: railMid,
        stroke: "#38bdf8",
        "stroke-width": "1.4",
    }));
    svg.appendChild(svgEl(doc, "circle", {
        cx: railX,
        cy: railMid,
        r: 3.2,
        fill: "#38bdf8",
    }));

    // Main left vertical bar
    svg.appendChild(svgEl(doc, "rect", {
        x: railX,
        y: railTop,
        width: railW,
        height: railBot - railTop,
        rx: 4,
        fill: "url(#vlPlanGrad)",
        stroke: "#7dd3fc",
        "stroke-width": "1.2",
        filter: "url(#vlGlow)",
    }));

    // Compute proportional ribbon thickness for top Plan Lane vs bottom Virtual Lane
    const denom = Math.max(planDown, delDown, laneRate, 1);
    const vlShare = lane
        ? Math.min(0.45, Math.max(0.14, (laneRate || vlAchieved) / denom))
        : 0;
    const planThick = lane ? Math.round(52 * (1 - vlShare * 0.45)) : 56;
    const planY0 = 26;
    const planY1 = planY0 + planThick;
    const planEndX = 612;

    // Top Blue Highway (Plan Lane)
    const planGroup = svgEl(doc, "g", {
        style: onSelect ? "cursor:pointer" : "",
        opacity: laneFilter === "virtual" ? "0.42" : "1",
    });
    if (onSelect && typeof planGroup.addEventListener === "function") {
        planGroup.addEventListener("click", () => onSelect(laneFilter === "plan" ? "all" : "plan"));
    }
    const planPath = [
        `M ${railX + railW} ${railTop + 4}`,
        `C ${railX + railW + 26} ${railTop + 4}, ${railX + railW + 28} ${planY0}, ${railX + railW + 64} ${planY0}`,
        `L ${planEndX - 18} ${planY0}`,
        `C ${planEndX - 6} ${planY0}, ${planEndX - 4} ${planY0 - 4}, ${planEndX} ${planY0 - 4}`,
        `L ${planEndX} ${planY1 + 4}`,
        `C ${planEndX - 4} ${planY1 + 4}, ${planEndX - 6} ${planY1}, ${planEndX - 18} ${planY1}`,
        `L ${railX + railW + 64} ${planY1}`,
        `C ${railX + railW + 28} ${planY1}, ${railX + railW + 22} ${planY1 + 20}, ${railX + railW} ${planY1 + 26}`,
        "Z",
    ].join(" ");
    planGroup.appendChild(svgEl(doc, "path", {
        d: planPath,
        fill: "url(#vlPlanGrad)",
        stroke: "#7dd3fc",
        "stroke-width": "1.2",
        filter: "url(#vlGlow)",
    }));

    // Right terminator cap for Plan Lane
    // translatable: false — "rgba(56, 189, 248, 0.25)" is an SVG fill color token
    planGroup.appendChild(svgEl(doc, "rect", {
        x: planEndX,
        y: planY0 - 5,
        width: 14,
        height: planThick + 10,
        rx: 3,
        fill: "rgba(56, 189, 248, 0.25)",
        stroke: "#7dd3fc",
        "stroke-width": "1.2",
    }));

    // Label centered inside top blue highway
    const planFlowSummary = summarizeTopAsns(planFlows, translate, 3);
    const planTitle = svgEl(doc, "text", {
        x: (railX + railW + planEndX) / 2,
        y: planY0 + planThick / 2 - (planFlowSummary ? 3 : -4),
        "text-anchor": "middle",
        fill: "#ffffff",
        "font-size": "12",
        "font-weight": "600",
    });
    const planTpLabel = delDown > 0 ? ` · ${formatAcmBps(delDown)} ↓` : "";
    planTitle.textContent = `${translate("circuit.acm.lanes.plan_lane")}${planTpLabel}`;
    planGroup.appendChild(planTitle);
    if (planFlowSummary) {
        const planSub = svgEl(doc, "text", {
            x: (railX + railW + planEndX) / 2,
            y: planY0 + planThick / 2 + 13,
            "text-anchor": "middle",
            fill: "rgba(255,255,255,0.88)",
            "font-size": "10.5",
        });
        planSub.textContent = `${planFlows.length} · ${planFlowSummary}`;
        planGroup.appendChild(planSub);
    }
    svg.appendChild(planGroup);

    // Bottom Virtual Lane branch (Active amber convergence OR standby dashed slot)
    const vlY = 152;
    const vlGroup = svgEl(doc, "g", {
        style: lane && onSelect ? "cursor:pointer" : "",
        opacity: laneFilter === "plan" ? "0.38" : "1",
    });
    if (lane && onSelect && typeof vlGroup.addEventListener === "function") {
        vlGroup.addEventListener("click", () => onSelect(laneFilter === "virtual" ? "all" : "virtual"));
    }

    if (lane) {
        const strandCount = Math.min(5, Math.max(2, vlFlows.length || Number(lane.member_flows || 2)));
        const pinchStartX = 285;
        const pipeHalf = Math.max(6, Math.min(14, Math.round(18 * vlShare)));

        // Individual curved flow strands peeling from the main bar & converging into the amber lane
        for (let i = 0; i < strandCount; i++) {
            const frac = strandCount === 1 ? 0.5 : i / (strandCount - 1);
            const srcY = Math.round(planY1 + 14 + frac * (railBot - (planY1 + 22)));
            const dstY = vlY - pipeHalf + frac * (pipeHalf * 2);
            // translatable: false — "M C , ," is an SVG cubic Bezier path command
            const d = `M ${railX + railW} ${srcY} C ${railX + railW + 65} ${srcY}, ${pinchStartX - 65} ${dstY}, ${pinchStartX} ${dstY}`;
            vlGroup.appendChild(svgEl(doc, "path", {
                d,
                fill: "none",
                stroke: "url(#vlBranchGrad)",
                "stroke-width": i === 0 ? "2.1" : "1.5",
                "stroke-dasharray": i >= 3 ? "4 3" : "none",
                opacity: "0.85",
            }));
            // Flow node dot on the strand
            vlGroup.appendChild(svgEl(doc, "circle", {
                cx: railX + railW + 44,
                cy: srcY,
                r: 2.5,
                fill: "#38bdf8",
            }));
            // Annotate top 3 strands with live ASN/service name if available
            const flow = vlFlows[i];
            if (flow && i < 3) {
                const strandLbl = svgEl(doc, "text", {
                    x: railX + railW + 52,
                    y: srcY + 3.5,
                    fill: "currentColor",
                    opacity: "0.85",
                    "font-size": "9.5",
                });
                const shortAsn = (flow.asn_name || "").trim()
                    || (flow.asn_id > 0 ? `AS${flow.asn_id}` : flow.remote_ip);
                const isUpLane = lane.direction === "upload";
                const flowRate = isUpLane ? flow.up_bps : flow.down_bps;
                strandLbl.textContent = `${shortAsn} (${formatAcmBps(flowRate)})`;
                vlGroup.appendChild(strandLbl);
            }
        }

        // Pinched smooth Amber Virtual Lane pipe
        const vlPipePath = [
            `M ${pinchStartX - 6} ${vlY - pipeHalf}`,
            `L ${planEndX - 18} ${vlY - pipeHalf}`,
            `C ${planEndX - 8} ${vlY - pipeHalf}, ${planEndX - 5} ${vlY - pipeHalf - 7}, ${planEndX} ${vlY - pipeHalf - 7}`,
            `L ${planEndX} ${vlY + pipeHalf + 7}`,
            `C ${planEndX - 5} ${vlY + pipeHalf + 7}, ${planEndX - 8} ${vlY + pipeHalf}, ${planEndX - 18} ${vlY + pipeHalf}`,
            `L ${pinchStartX - 6} ${vlY + pipeHalf}`,
            "Z",
        ].join(" ");
        vlGroup.appendChild(svgEl(doc, "path", {
            d: vlPipePath,
            fill: "url(#vlBranchGrad)",
            stroke: "#fcd34d",
            "stroke-width": "1.2",
            filter: "url(#vlGlow)",
        }));

        // Right terminator cap for Virtual Lane
        // translatable: false — "rgba(245, 158, 11, 0.28)" is an SVG fill color token
        vlGroup.appendChild(svgEl(doc, "rect", {
            x: planEndX,
            y: vlY - pipeHalf - 8,
            width: 14,
            height: (pipeHalf + 8) * 2,
            rx: 3,
            fill: "rgba(245, 158, 11, 0.28)",
            stroke: "#fcd34d",
            "stroke-width": "1.2",
        }));

        // Pipe label
        const vlTitle = svgEl(doc, "text", {
            x: (pinchStartX + planEndX) / 2,
            y: vlY - pipeHalf - 8,
            "text-anchor": "middle",
            fill: "#fbbf24",
            "font-size": "11",
            "font-weight": "600",
        });
        const isUpLane = lane.direction === "upload";
        const vlTitleKey = isUpLane
            ? "circuit.acm.lanes.virtual_lane_up"
            : "circuit.acm.lanes.virtual_lane_down";
        vlTitle.textContent = `${translate(vlTitleKey)} · ${formatAcmBps(laneRate)} · ${acmLaneStateLabel(lane.state, translate)}`;
        vlGroup.appendChild(vlTitle);

        const vlSub = svgEl(doc, "text", {
            x: (pinchStartX + planEndX) / 2,
            y: vlY + pipeHalf + 15,
            "text-anchor": "middle",
            fill: "currentColor",
            opacity: "0.78",
            "font-size": "10",
            "font-family": MONO_FONT,
        });
        vlSub.textContent = `${formatAcmBps(vlAchieved)} ${isUpLane ? "↑" : "↓"} · ${formatAcmUs(lane.base_rtt_us)} (+${formatAcmUs(lane.delta_rtt_us)})`;
        vlGroup.appendChild(vlSub);
    } else {
        // Standby / no virtual lane active: clean subtle dashed branch showing empty standby slot
        // translatable: false — "M C , 240 ," is an SVG cubic Bezier path command
        const standbyPath = `M ${railX + railW} ${vlY} C ${railX + railW + 90} ${vlY}, 240 ${vlY}, ${planEndX} ${vlY}`;
        vlGroup.appendChild(svgEl(doc, "path", {
            d: standbyPath,
            fill: "none",
            stroke: "currentColor",
            "stroke-width": "1.5",
            "stroke-dasharray": "5 5",
            opacity: "0.28",
        }));
        vlGroup.appendChild(svgEl(doc, "rect", {
            x: planEndX,
            y: vlY - 12,
            width: 14,
            height: 24,
            rx: 3,
            fill: "none",
            stroke: "currentColor",
            "stroke-dasharray": "3 2",
            opacity: "0.35",
        }));
        const standbyLabel = svgEl(doc, "text", {
            x: (railX + railW + planEndX) / 2,
            y: vlY - 9,
            "text-anchor": "middle",
            fill: "currentColor",
            opacity: "0.55",
            "font-size": "11",
        });
        standbyLabel.textContent = translate("circuit.acm.lanes.virtual_lane_down");
        vlGroup.appendChild(standbyLabel);
    }

    svg.appendChild(vlGroup);
    return svg;
}

function buildMetricRow(doc, label, value) {
    const row = doc.createElement("div");
    row.className = "d-flex justify-content-between align-items-baseline gap-2 small";
    const k = doc.createElement("span");
    k.className = "text-body-secondary";
    k.textContent = label;
    const v = doc.createElement("span");
    v.className = "font-monospace fw-semibold";
    v.textContent = value;
    row.appendChild(k);
    row.appendChild(v);
    return row;
}

function buildVirtualLaneCard(laneObj, titleKey, arrow, laneFilter, onSelect, doc, translate) {
    const vlCard = doc.createElement("div");
    vlCard.className = laneObj
        ? `lqos-vl-lane-card lqos-vl-lane-card--virtual${laneFilter === "virtual" ? " is-selected" : ""}`
        : "lqos-vl-lane-card lqos-vl-lane-card--standby";
    if (laneObj && onSelect && typeof vlCard.addEventListener === "function") {
        vlCard.addEventListener("click", () => onSelect(laneFilter === "virtual" ? "all" : "virtual"));
    }
    const vlHdr = doc.createElement("div");
    vlHdr.className = "d-flex justify-content-between align-items-center gap-1 mb-1";
    const vlTitle = doc.createElement("strong");
    vlTitle.className = "small";
    vlTitle.textContent = laneObj
        ? `${translate(titleKey)} #${laneObj.lane_epoch ?? 1}`
        : translate(titleKey);
    const vlBadge = doc.createElement("span");
    vlBadge.className = laneObj
        ? `badge ${acmLaneStateBadge(laneObj.state)}`
        : "badge text-bg-secondary";
    vlBadge.textContent = laneObj
        ? acmLaneStateLabel(laneObj.state, translate)
        : translate("circuit.acm.status.monitoring");
    vlHdr.appendChild(vlTitle);
    vlHdr.appendChild(vlBadge);
    vlCard.appendChild(vlHdr);

    if (laneObj) {
        vlCard.appendChild(buildMetricRow(
            doc,
            translate("circuit.acm.lanes.col.ceiling"),
            `${formatAcmBps(laneObj.lane_rate_bps)} / ${formatAcmBps(laneObj.plan_rate_bps)}`,
        ));
        vlCard.appendChild(buildMetricRow(
            doc,
            translate("circuit.acm.lanes.col.throughput"),
            `${formatAcmBps(laneObj.achieved_bps)} ${arrow}`,
        ));
        vlCard.appendChild(buildMetricRow(
            doc,
            translate("circuit.acm.lanes.col.latency"),
            `${formatAcmUs(laneObj.base_rtt_us)} (+${formatAcmUs(laneObj.delta_rtt_us)})`,
        ));
        vlCard.appendChild(buildMetricRow(
            doc,
            translate("circuit.acm.lanes.col.aqm"),
            `${laneObj.aqm_marks ?? 0} / ${laneObj.aqm_drops ?? 0}`,
        ));
    } else {
        const idleNote = doc.createElement("div");
        idleNote.className = "small text-body-secondary";
        idleNote.textContent = translate("circuit.acm.flows.empty");
        vlCard.appendChild(idleNote);
    }
    return vlCard;
}

function renderLanesTable(container, laneDown, laneUp, flows, context, doc, translate) {
    container.innerHTML = "";
    const primaryLane = laneDown || laneUp;
    const laneFilter = context?.laneFilter || "all";
    const onSelect = typeof context?.onSelectLaneFilter === "function"
        ? context.onSelectLaneFilter
        : null;
    const vlFlows = flows.filter((f) => Boolean(f.virtual_lane));
    const planFlows = flows.filter((f) => !f.virtual_lane);

    const wrap = doc.createElement("div");
    wrap.className = "lqos-vl-sankey-wrap";
    const grid = doc.createElement("div");
    grid.className = "lqos-vl-sankey-grid";

    // Left: Herbert-inspired Flow-Split SVG Sankey
    grid.appendChild(buildSankeySvg(primaryLane, vlFlows, planFlows, context, doc, translate));

    // Right: Live lane readout cards (Plan Lane blue + active Download/Upload Virtual Lanes)
    const cards = doc.createElement("div");
    cards.className = "lqos-vl-sankey-cards";

    // Top Card — Plan Lane (Blue)
    const planCard = doc.createElement("div");
    planCard.className = `lqos-vl-lane-card lqos-vl-lane-card--plan${laneFilter === "plan" ? " is-selected" : ""}`;
    if (onSelect && typeof planCard.addEventListener === "function") {
        planCard.addEventListener("click", () => onSelect(laneFilter === "plan" ? "all" : "plan"));
    }
    const planHdr = doc.createElement("div");
    planHdr.className = "d-flex justify-content-between align-items-center gap-1 mb-1";
    const planTitle = doc.createElement("strong");
    planTitle.className = "small";
    planTitle.textContent = translate("circuit.acm.lanes.plan_lane");
    const planBadge = doc.createElement("span");
    planBadge.className = "badge lqos-vl-badge-plan";
    planBadge.textContent = translate("circuit.acm.lanes.plan_state");
    planHdr.appendChild(planTitle);
    planHdr.appendChild(planBadge);
    planCard.appendChild(planHdr);

    const planDown = Number(context?.planDownBps || laneDown?.plan_rate_bps || 0);
    const planUp = Number(context?.planUpBps || laneUp?.plan_rate_bps || 0);
    const delDown = Number(context?.deliveredDownBps || 0);
    const delUp = Number(context?.deliveredUpBps || 0);
    const subRttUs = Number(context?.subscriberRttUs || 0);
    planCard.appendChild(buildMetricRow(
        doc,
        translate("circuit.acm.lanes.col.ceiling"),
        planDown > 0 || planUp > 0 ? `${formatAcmBps(planDown)} / ${formatAcmBps(planUp)}` : "—",
    ));
    planCard.appendChild(buildMetricRow(
        doc,
        translate("circuit.acm.lanes.col.throughput"),
        delDown > 0 || delUp > 0 ? `${formatAcmBps(delDown)} ↓ / ${formatAcmBps(delUp)} ↑` : "—",
    ));
    planCard.appendChild(buildMetricRow(
        doc,
        translate("circuit.acm.lanes.col.latency"),
        subRttUs > 0 ? formatAcmUs(subRttUs) : "—",
    ));
    planCard.appendChild(buildMetricRow(
        doc,
        translate("circuit.acm.lanes.col.aqm"),
        `${Number(context?.cakeMarksDown ?? 0) + Number(context?.cakeMarksUp ?? 0)} / ${Number(context?.cakeDropsDown ?? 0) + Number(context?.cakeDropsUp ?? 0)}`,
    ));
    cards.appendChild(planCard);

    // Virtual Lane Card(s): Download (or standby when neither active) + Upload when active
    if (laneDown || !laneUp) {
        cards.appendChild(buildVirtualLaneCard(
            laneDown,
            "circuit.acm.lanes.virtual_lane_down",
            "↓",
            laneFilter,
            onSelect,
            doc,
            translate,
        ));
    }
    if (laneUp) {
        cards.appendChild(buildVirtualLaneCard(
            laneUp,
            "circuit.acm.lanes.virtual_lane_up",
            "↑",
            laneFilter,
            onSelect,
            doc,
            translate,
        ));
    }

    grid.appendChild(cards);
    wrap.appendChild(grid);
    container.appendChild(wrap);
}

function renderLaneFlowsTable(container, flows, lane, context, doc, translate) {
    container.innerHTML = "";
    const heading = doc.createElement("div");
    heading.className = "small fw-semibold text-body-secondary mb-1";
    heading.textContent = translate("circuit.acm.flows.heading");
    container.appendChild(heading);

    const laneFilter = lane ? (context?.laneFilter || "all") : "all";
    const visible = flows.filter((f) => {
        if (laneFilter === "virtual") return Boolean(f.virtual_lane);
        if (laneFilter === "plan") return !f.virtual_lane;
        return true;
    });

    if (visible.length === 0) {
        const empty = doc.createElement("div");
        empty.className = "small text-body-secondary py-1";
        empty.textContent = translate("circuit.acm.flows.empty");
        container.appendChild(empty);
        return;
    }

    const wrap = doc.createElement("div");
    wrap.className = "table-responsive";
    const table = doc.createElement("table");
    table.className = "table table-sm align-middle mb-0 small";

    const thead = doc.createElement("thead");
    const headRow = doc.createElement("tr");
    const cols = [
        { key: "circuit.acm.flows.col.lane", cls: "" },
        { key: "circuit.acm.flows.col.asn", cls: "" },
        { key: "circuit.acm.flows.col.remote_ip", cls: "" },
        { key: "circuit.acm.flows.col.subscriber_ip", cls: "" },
        { key: "circuit.acm.flows.col.protocol", cls: "" },
        { key: "circuit.acm.flows.col.rate", cls: "text-end" },
        { key: "circuit.acm.flows.col.rtt", cls: "text-end" },
    ];
    for (const c of cols) {
        const th = doc.createElement("th");
        th.className = c.cls;
        th.textContent = translate(c.key);
        headRow.appendChild(th);
    }
    thead.appendChild(headRow);
    table.appendChild(thead);

    const tbody = doc.createElement("tbody");
    for (const flow of visible) {
        const tr = doc.createElement("tr");
        const laneTd = doc.createElement("td");
        const badge = doc.createElement("span");
        badge.className = flow.virtual_lane
            ? "badge lqos-vl-badge-virtual"
            : "badge lqos-vl-badge-plan";
        const dirSuffix = flow.virtual_lane_down && flow.virtual_lane_up
            ? " ↓↑"
            : flow.virtual_lane_up
                ? " ↑"
                : flow.virtual_lane_down
                    ? " ↓"
                    : "";
        badge.textContent = flow.virtual_lane
            ? `${translate("circuit.acm.flows.badge_virtual")}${dirSuffix}`
            : translate("circuit.acm.flows.badge_plan");
        laneTd.appendChild(badge);
        tr.appendChild(laneTd);

        appendCell(doc, tr, formatFlowAsnLabel(flow, translate));
        appendCell(doc, tr, flow.remote_ip || "—", "font-monospace");

        const subTd = doc.createElement("td");
        subTd.className = "font-monospace";
        const subSpan = doc.createElement("span");
        subSpan.className = "redactable";
        subSpan.textContent = flow.subscriber_ip || "—";
        subTd.appendChild(subSpan);
        tr.appendChild(subTd);

        appendCell(doc, tr, flow.protocol_name || "—");
        appendCell(doc, tr, formatFlowRate(flow), "text-end font-monospace");
        appendCell(doc, tr, formatFlowRtt(flow), "text-end font-monospace");
        tbody.appendChild(tr);
    }

    table.appendChild(tbody);
    wrap.appendChild(table);
    container.appendChild(wrap);
}

function renderLaneFilterButtons(groupEl, lane, flows, context, doc, translate) {
    if (!groupEl) {
        return;
    }
    const onSelect = typeof context?.onSelectLaneFilter === "function"
        ? context.onSelectLaneFilter
        : null;
    if (!lane || !onSelect) {
        groupEl.classList.add("d-none");
        groupEl.innerHTML = "";
        return;
    }
    const current = context?.laneFilter || "all";
    const vlCount = flows.filter((f) => Boolean(f.virtual_lane)).length;
    const planCount = flows.length - vlCount;
    const options = [
        { id: "all", label: `${translate("circuit.acm.lanes.filter.all")} (${flows.length})` },
        { id: "virtual", label: `${translate("circuit.acm.lanes.filter.virtual")} (${vlCount})` },
        { id: "plan", label: `${translate("circuit.acm.lanes.filter.plan")} (${planCount})` },
    ];
    groupEl.classList.remove("d-none");
    groupEl.innerHTML = "";
    for (const opt of options) {
        const btn = doc.createElement("button");
        btn.type = "button";
        btn.className = current === opt.id ? "btn btn-primary" : "btn btn-outline-secondary";
        btn.textContent = opt.label;
        if (typeof btn.addEventListener === "function") {
            btn.addEventListener("click", () => onSelect(opt.id));
        }
        groupEl.appendChild(btn);
    }
}

/**
 * Renders the Virtual Lanes card from `QueueStoreTransit.acm` plus optional
 * live circuit context (`effectiveEnabled`, plan/live rates, `laneFlows`).
 * Never throws for a missing DOM.
 */
export function renderAcmPanel(
    acm,
    doc = globalThis.document,
    translate = defaultTranslate,
    context = null,
) {
    if (!doc) {
        return;
    }
    const panel = doc.getElementById("acmPanel");
    if (!panel) {
        return;
    }
    const classEl = doc.getElementById("acmClass");
    const confidenceEl = doc.getElementById("acmConfidence");
    const modeBadgeEl = doc.getElementById("acmModeBadge");
    const statusSummaryEl = doc.getElementById("acmStatusSummary");
    const filterGroupEl = doc.getElementById("acmLaneFilterGroup");
    const virtualLaneEl = doc.getElementById("acmVirtualLane");
    const laneFlowsEl = doc.getElementById("acmLaneFlowsWrap");
    const unavailable = doc.getElementById("acmUnavailable");
    const body = doc.getElementById("acmBody");
    const tbody = doc.getElementById("acmRows");
    const censusEl = doc.getElementById("acmCensus");

    const laneDown = acm?.virtual_lane ?? context?.activeLane ?? null;
    const laneUp = acm?.virtual_lane_upload ?? context?.activeLaneUp ?? null;
    const anyLane = laneDown || laneUp;
    const flows = Array.isArray(context?.laneFlows) ? context.laneFlows : [];

    // Legacy / no-context unavailable state (when called with null and no circuit context).
    if (!acm && !context) {
        if (classEl) {
            classEl.textContent = acmClassLabel("unclassified", translate);
            classEl.className = `badge ${acmClassBadge("unclassified")}`;
        }
        if (confidenceEl) {
            confidenceEl.textContent = "";
        }
        if (modeBadgeEl) {
            modeBadgeEl.textContent = translate("circuit.acm.visibility_only");
            modeBadgeEl.className = "badge text-bg-secondary d-none";
        }
        if (statusSummaryEl) {
            statusSummaryEl.textContent = translate("circuit.acm.unavailable");
        }
        if (filterGroupEl) {
            filterGroupEl.classList.add("d-none");
            filterGroupEl.innerHTML = "";
        }
        if (virtualLaneEl) {
            virtualLaneEl.classList.add("d-none");
            virtualLaneEl.innerHTML = "";
        }
        if (laneFlowsEl) {
            laneFlowsEl.innerHTML = "";
        }
        if (unavailable) {
            unavailable.classList.remove("d-none");
        }
        if (body) {
            body.classList.add("d-none");
        }
        if (tbody) {
            tbody.innerHTML = "";
        }
        if (censusEl) {
            censusEl.textContent = "";
        }
        return;
    }

    const status = resolveStatusBanner(acm, laneDown, laneUp, context, translate);
    if (classEl) {
        if (context) {
            classEl.textContent = status.badgeText;
            classEl.className = status.badgeClass;
        } else {
            classEl.textContent = acmClassLabel(acm.class, translate);
            classEl.className = `badge ${acmClassBadge(acm.class)}`;
        }
    }
    if (modeBadgeEl) {
        if (anyLane) {
            modeBadgeEl.textContent = context
                ? status.modeBadgeText
                : translate("circuit.acm.lane.active_badge");
            modeBadgeEl.className = context
                ? status.modeBadgeClass
                : "badge text-bg-primary";
        } else {
            modeBadgeEl.textContent = "";
            modeBadgeEl.className = "badge text-bg-secondary d-none";
        }
    }
    if (statusSummaryEl) {
        statusSummaryEl.textContent = status.summaryText;
    }
    if (unavailable) {
        unavailable.classList.add("d-none");
    }
    if (body) {
        body.classList.remove("d-none");
    }

    renderLaneFilterButtons(filterGroupEl, anyLane, flows, context, doc, translate);

    if (virtualLaneEl) {
        if (context || anyLane) {
            virtualLaneEl.classList.remove("d-none");
            renderLanesTable(virtualLaneEl, laneDown, laneUp, flows, context, doc, translate);
        } else {
            virtualLaneEl.classList.add("d-none");
            virtualLaneEl.innerHTML = "";
        }
    }
    if (laneFlowsEl) {
        if (context) {
            renderLaneFlowsTable(laneFlowsEl, flows, anyLane, context, doc, translate);
        } else {
            laneFlowsEl.innerHTML = "";
        }
    }

    // Advanced Diagnostics drawer (internal Phase-0 / CAKE counters)
    if (confidenceEl) {
        confidenceEl.textContent = acm
            ? `${acmClassLabel(acm.class, translate)} · ${translate("circuit.acm.confidence")} ${acm.confidence ?? 0}%`
            : "";
    }
    if (tbody) {
        tbody.innerHTML = "";
        if (acm) {
            for (const row of acmRows(acm)) {
                const tr = doc.createElement("tr");
                const label = doc.createElement("th");
                label.className = "fw-normal";
                label.textContent = translate(row.labelKey);
                tr.appendChild(label);
                const down = doc.createElement("td");
                down.className = "text-end";
                down.textContent = row.down;
                tr.appendChild(down);
                const up = doc.createElement("td");
                up.className = "text-end";
                up.textContent = row.up;
                tr.appendChild(up);
                tbody.appendChild(tr);
            }
        }
    }
    if (censusEl) {
        if (acm) {
            const d = acm.download ?? {};
            const u = acm.upload ?? {};
            const parts = [
                `${translate("circuit.acm.active_flows")} ${d.cake_active_flows ?? 0} / ${u.cake_active_flows ?? 0}`,
                `${translate("circuit.acm.buckets")} ${d.flow_buckets ?? 0} / ${u.flow_buckets ?? 0}`,
                `${translate("circuit.acm.way_hits")} ${d.way_hits ?? 0} / ${u.way_hits ?? 0}`,
                `${translate("circuit.acm.way_collisions")} ${d.way_collisions ?? 0} / ${u.way_collisions ?? 0}`,
                `${translate("circuit.acm.memory")} ${formatAcmBytes(d.leaf_memory_bytes ?? 0)}`,
            ];
            censusEl.textContent = parts.join(" · ");
        } else {
            censusEl.textContent = "";
        }
    }
}
