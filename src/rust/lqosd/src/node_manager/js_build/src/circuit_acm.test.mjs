import assert from "node:assert/strict";
import test from "node:test";

import {
    acmClassBadge,
    acmClassLabel,
    acmLaneStateBadge,
    acmLaneStateLabel,
    acmRows,
    formatAcmBps,
    formatAcmBytes,
    formatAcmUs,
    renderAcmPanel,
} from "./circuit_acm.mjs";

const translate = (key) => key;

function acmFixture() {
    return {
        class: "local",
        confidence: 70,
        download: {
            samples: 24,
            flows: 3,
            inflated_flows: 2,
            base_rtt_us: 17,
            p50_rtt_us: 58,
            p90_rtt_us: 126,
            fastest_flow_p50_us: 45,
            slowest_flow_p50_us: 848,
            fastest_flow_bps: 451_500_000,
            slowest_flow_bps: 19_900_000,
            local_sojourn_p99_us: 8_388,
            delivered_bytes: 490_354_878,
            offered_bytes: 490_270_147,
            delivered_bps: 430_000_000,
            offered_bps: 460_000_000,
            retransmits: 6,
            cake_active_flows: 1,
            flow_buckets: 4096,
            way_directs: 1_303_171,
            way_hits: 0,
            way_misses: 6_129,
            way_collisions: 0,
            leaf_memory_bytes: 1_734_368,
        },
        upload: {
            samples: 0,
            flows: 0,
            inflated_flows: 0,
            base_rtt_us: 0,
            p50_rtt_us: 0,
            p90_rtt_us: 0,
            fastest_flow_p50_us: 0,
            slowest_flow_p50_us: 0,
            fastest_flow_bps: 0,
            slowest_flow_bps: 0,
            local_sojourn_p99_us: 0,
            delivered_bytes: 0,
            offered_bytes: 0,
            delivered_bps: 0,
            offered_bps: 0,
            retransmits: 0,
            cake_active_flows: 0,
            flow_buckets: 0,
            way_directs: 0,
            way_hits: 0,
            way_misses: 0,
            way_collisions: 0,
            leaf_memory_bytes: 0,
        },
    };
}

function fakeDoc() {
    const elements = new Map();
    const mk = (id) => {
        const classes = new Set();
        const el = {
            id,
            textContent: "",
            className: "",
            children: [],
            classList: {
                add: (name) => classes.add(name),
                remove: (name) => classes.delete(name),
                contains: (name) => classes.has(name),
            },
            appendChild(child) {
                this.children.push(child);
            },
        };
        Object.defineProperty(el, "innerHTML", {
            get() {
                return "";
            },
            set() {
                this.children = [];
            },
        });
        elements.set(id, el);
        return el;
    };
    for (const id of [
        "acmPanel",
        "acmClass",
        "acmConfidence",
        "acmModeBadge",
        "acmStatusSummary",
        "acmLaneFilterGroup",
        "acmVirtualLane",
        "acmLaneFlowsWrap",
        "acmUnavailable",
        "acmBody",
        "acmRows",
        "acmCensus",
    ]) {
        mk(id);
    }
    return {
        getElementById: (id) => elements.get(id) ?? null,
        createElement: () => ({
            textContent: "",
            className: "",
            children: [],
            appendChild(child) {
                this.children.push(child);
            },
        }),
        elements,
    };
}

test("ACM units render human-scale", () => {
    assert.equal(formatAcmUs(17), "17 µs");
    assert.equal(formatAcmUs(8388), "8.4 ms");
    assert.equal(formatAcmBps(19_900_000), "19.9 Mbps");
    assert.equal(formatAcmBps(451_500_000), "451.5 Mbps");
    assert.equal(formatAcmBps(1_500_000_000), "1.50 Gbps");
    assert.equal(formatAcmBytes(1_734_368), "1.7 MiB");
});

test("ACM rows carry both directions and the rate spread", () => {
    const rows = acmRows(acmFixture());
    assert.equal(rows.length, 9);
    assert.equal(rows[0].labelKey, "circuit.acm.base_rtt");
    assert.equal(rows[0].down, "17 µs");
    assert.equal(rows[6].labelKey, "circuit.acm.flow_rate_spread");
    assert.equal(rows[6].down, "451.5 Mbps / 19.9 Mbps");
    assert.equal(rows[8].labelKey, "circuit.acm.sampled_flows");
    assert.equal(rows[8].down, "2 / 3");
});

test("ACM class labels and badges map every bridge class", () => {
    assert.equal(acmClassLabel("local", translate), "circuit.acm.class.local");
    assert.equal(acmClassLabel("shared", translate), "circuit.acm.class.shared");
    assert.equal(acmClassLabel("app_limited", translate), "circuit.acm.class.app_limited");
    assert.equal(acmClassLabel("own_queue", translate), "circuit.acm.class.own_queue");
    assert.equal(acmClassLabel("unclassified", translate), "circuit.acm.class.unclassified");
    assert.equal(acmClassBadge("local"), "text-bg-success");
    assert.equal(acmClassBadge("shared"), "text-bg-warning");
});

test("renderer shows the local row and the flow census", () => {
    const doc = fakeDoc();
    renderAcmPanel(acmFixture(), doc, translate);
    const classEl = doc.elements.get("acmClass");
    assert.equal(classEl.textContent, "circuit.acm.class.local");
    assert.match(classEl.className, /text-bg-success/);
    assert.match(doc.elements.get("acmConfidence").textContent, /70/);
    assert.equal(doc.elements.get("acmUnavailable").classList.contains("d-none"), true);
    assert.equal(doc.elements.get("acmBody").classList.contains("d-none"), false);
    assert.equal(doc.elements.get("acmRows").children.length, 9);
    assert.match(doc.elements.get("acmCensus").textContent, /circuit\.acm\.active_flows/);
});

test("renderer treats no ACM row as unavailable, never as zero measurements", () => {
    const doc = fakeDoc();
    renderAcmPanel(null, doc, translate);
    assert.equal(doc.elements.get("acmClass").textContent, "circuit.acm.class.unclassified");
    assert.equal(doc.elements.get("acmUnavailable").classList.contains("d-none"), false);
    assert.equal(doc.elements.get("acmBody").classList.contains("d-none"), true);
    assert.equal(doc.elements.get("acmRows").children.length, 0);
    assert.equal(doc.elements.get("acmConfidence").textContent, "");
    assert.equal(doc.elements.get("acmVirtualLane").classList.contains("d-none"), true);
});

test("renderer displays active ACM v2 virtual lane metrics and switches mode badge", () => {
    const doc = fakeDoc();
    const row = acmFixture();
    row.virtual_lane = {
        lane_epoch: 4,
        state: "hold",
        lane_rate_bps: 34_200_000,
        plan_rate_bps: 500_000_000,
        achieved_bps: 33_900_000,
        base_rtt_us: 10_200,
        delta_rtt_us: 14_100,
        member_flows: 2,
        member_ipv6_hosts: 1,
        queued_pkts: 3,
        aqm_marks: 11,
        aqm_drops: 5,
        overflow_drops: 0,
        deq_bytes: 4_500_000,
        drain_pulses: 2,
        probe_steps: 7,
    };
    renderAcmPanel(row, doc, translate);
    assert.equal(acmLaneStateLabel("hold", translate), "circuit.acm.lane.state.hold");
    assert.equal(acmLaneStateBadge("drain"), "text-bg-warning");
    assert.equal(doc.elements.get("acmModeBadge").textContent, "circuit.acm.lane.active_badge");
    assert.match(doc.elements.get("acmModeBadge").className, /text-bg-primary/);
    const laneBox = doc.elements.get("acmVirtualLane");
    assert.equal(laneBox.classList.contains("d-none"), false);
    assert.equal(laneBox.children.length, 1);
});

test("renderer builds ISP-friendly lanes table and per-lane flow/ASN breakdown with context", () => {
    const doc = fakeDoc();
    const row = acmFixture();
    row.virtual_lane = {
        lane_epoch: 2,
        state: "hold",
        lane_rate_bps: 34_200_000,
        plan_rate_bps: 58_000_000,
        achieved_bps: 33_100_000,
        base_rtt_us: 12_000,
        delta_rtt_us: 14_000,
        member_flows: 1,
        member_ipv6_hosts: 0,
        queued_pkts: 2,
        aqm_marks: 5,
        aqm_drops: 2,
        overflow_drops: 0,
        deq_bytes: 2_000_000,
        drain_pulses: 1,
        probe_steps: 3,
    };
    renderAcmPanel(row, doc, translate, {
        effectiveEnabled: true,
        planDownBps: 58_000_000,
        planUpBps: 12_000_000,
        deliveredDownBps: 36_000_000,
        deliveredUpBps: 500_000,
        subscriberRttUs: 15_000,
        cakeMarksDown: 0,
        cakeDropsDown: 7,
        parentNodeName: "JR_AP_LD_C",
        laneFilter: "all",
        onSelectLaneFilter: () => {},
        laneFlows: [
            {
                virtual_lane: true,
                asn_id: 2906,
                asn_name: "Netflix",
                protocol_name: "TCP/443",
                remote_ip: "198.38.120.1",
                subscriber_ip: "10.0.1.5",
                down_bps: 33_000_000,
                up_bps: 200_000,
                rtt_down_nanos: 26_000_000,
                rtt_up_nanos: 0,
            },
            {
                virtual_lane: false,
                asn_id: 13335,
                asn_name: "Cloudflare",
                protocol_name: "QUIC/443",
                remote_ip: "1.1.1.1",
                subscriber_ip: "10.0.1.8",
                down_bps: 3_000_000,
                up_bps: 100_000,
                rtt_down_nanos: 11_000_000,
                rtt_up_nanos: 0,
            },
        ],
    });
    assert.equal(doc.elements.get("acmClass").textContent, "circuit.acm.status.active");
    assert.equal(doc.elements.get("acmModeBadge").textContent, "circuit.acm.lane.state.hold");
    assert.equal(doc.elements.get("acmLaneFilterGroup").classList.contains("d-none"), false);
    assert.equal(doc.elements.get("acmLaneFilterGroup").children.length, 3);
    // Sankey wrapper holds SVG + right-side lane cards (Plan Lane + Virtual Lane)
    const sankeyGrid = doc.elements.get("acmVirtualLane").children[0].children[0];
    assert.equal(sankeyGrid.children.length, 2);
    assert.equal(sankeyGrid.children[1].children.length, 2);
    // Flows table has 2 rows (Netflix in VL, Cloudflare in Plan)
    const flowsTable = doc.elements.get("acmLaneFlowsWrap").children[1].children[0];
    assert.equal(flowsTable.children[1].children.length, 2);
});

test("renderer displays both download and upload virtual lane cards when active simultaneously", () => {
    const doc = fakeDoc();
    const row = acmFixture();
    row.virtual_lane = {
        direction: "download",
        lane_epoch: 2,
        state: "hold",
        lane_rate_bps: 34_200_000,
        plan_rate_bps: 500_000_000,
        achieved_bps: 33_100_000,
        base_rtt_us: 12_000,
        delta_rtt_us: 14_000,
        member_flows: 1,
        member_ipv6_hosts: 0,
        queued_pkts: 2,
        aqm_marks: 5,
        aqm_drops: 2,
        overflow_drops: 0,
        deq_bytes: 2_000_000,
        drain_pulses: 1,
        probe_steps: 3,
    };
    row.virtual_lane_upload = {
        ...row.virtual_lane,
        direction: "upload",
        lane_epoch: 3,
        lane_rate_bps: 12_000_000,
        plan_rate_bps: 100_000_000,
        achieved_bps: 11_500_000,
    };
    renderAcmPanel(row, doc, translate, {
        effectiveEnabled: true,
        planDownBps: 500_000_000,
        planUpBps: 100_000_000,
        deliveredDownBps: 36_000_000,
        deliveredUpBps: 12_000_000,
        subscriberRttUs: 15_000,
        laneFilter: "all",
        onSelectLaneFilter: () => {},
        laneFlows: [],
    });
    const sankeyGrid = doc.elements.get("acmVirtualLane").children[0].children[0];
    // Plan Lane + Download Virtual Lane + Upload Virtual Lane = 3 cards
    assert.equal(sankeyGrid.children[1].children.length, 3);
});
