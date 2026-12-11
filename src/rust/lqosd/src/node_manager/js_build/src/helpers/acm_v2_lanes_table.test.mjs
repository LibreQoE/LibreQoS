import assert from "node:assert/strict";
import test from "node:test";

import {
    normalizeAcmV2Summary,
    renderAcmV2SummaryView,
} from "./acm_v2_lanes_table.mjs";

const translate = (key) => key;

function makeNode(tag) {
    return {
        tag,
        className: "",
        textContent: "",
        href: "",
        children: [],
        appendChild(child) {
            this.children.push(child);
        },
        replaceChildren(...kids) {
            this.children = kids;
        },
    };
}

function fakeDoc() {
    return {
        createElement: (tag) => makeNode(tag),
    };
}

test("normalizeAcmV2Summary treats null/missing payload as disabled and empty", () => {
    const s = normalizeAcmV2Summary(null);
    assert.equal(s.enabled, false);
    assert.equal(s.activeLanes.length, 0);
    assert.equal(s.sharedNodes.length, 0);
});

test("renderAcmV2SummaryView renders disabled and empty-active states honestly", () => {
    const doc = fakeDoc();
    const box = makeNode("div");
    renderAcmV2SummaryView(box, { enabled: false, active_lanes: [], shared_nodes: [] }, doc, translate);
    assert.equal(box.children.length, 2);
    assert.equal(box.children[0].children[0].textContent, "dashlet.acm_v2_lanes.status.disabled");
    assert.equal(box.children[1].textContent, "dashlet.acm_v2_lanes.empty.disabled");

    renderAcmV2SummaryView(box, { enabled: true, active_lanes: [], shared_nodes: [] }, doc, translate);
    assert.equal(box.children[0].children[0].textContent, "dashlet.acm_v2_lanes.status.enabled");
    assert.equal(box.children[1].textContent, "dashlet.acm_v2_lanes.empty.none_active");
});

test("renderAcmV2SummaryView renders active virtual lanes table and shared AP banner", () => {
    const doc = fakeDoc();
    const box = makeNode("div");
    renderAcmV2SummaryView(
        box,
        {
            enabled: true,
            tracked_dirs: 24,
            shared_node_signals: 12,
            shared_nodes: [{ node_id: 2, node_name: "AP-North-1", signals: 12 }],
            active_lanes: [
                {
                    bridge_circuit_id: 1,
                    circuit_id: "cust-42",
                    circuit_name: "Jane Home",
                    parent_node: "AP-South-3",
                    reason: "LocalMultiFlowSiblingFlow",
                    lane: {
                        lane_epoch: 2,
                        state: "drain",
                        lane_rate_bps: 34_000_000,
                        plan_rate_bps: 500_000_000,
                        achieved_bps: 33_200_000,
                        base_rtt_us: 10_000,
                        delta_rtt_us: 26_000,
                        member_flows: 2,
                        member_ipv6_hosts: 0,
                        queued_pkts: 5,
                        aqm_marks: 7,
                        aqm_drops: 3,
                        overflow_drops: 0,
                        deq_bytes: 2_000_000,
                        drain_pulses: 4,
                        probe_steps: 1,
                    },
                },
            ],
        },
        doc,
        translate,
    );
    // Header + Shared AP alert + Table
    assert.equal(box.children.length, 3);
    assert.match(box.children[1].textContent, /AP-North-1/);
    const table = box.children[2];
    const tbody = table.children[1];
    assert.equal(tbody.children.length, 1);
    const row = tbody.children[0];
    assert.equal(row.children[0].children[0].href, "circuit.html?id=cust-42");
    assert.equal(row.children[0].children[0].textContent, "Jane Home");
    assert.equal(row.children[1].textContent, "AP-South-3");
    assert.equal(row.children[2].children[0].textContent, "circuit.acm.lane.state.drain");
    assert.equal(row.children[3].textContent, "34.0 Mbps / 500.0 Mbps");
    assert.equal(row.children[7].textContent, "7 / 3");

    // Per-circuit opt-in mode (enabled: false) still renders active opted-in lanes.
    renderAcmV2SummaryView(
        box,
        {
            enabled: false,
            shared_nodes: [],
            active_lanes: [
                {
                    bridge_circuit_id: 1,
                    circuit_id: "cust-42",
                    circuit_name: "Jane Home",
                    parent_node: "AP-South-3",
                    reason: "LocalMultiFlowSiblingFlow",
                    lane: {
                        state: "hold",
                        lane_rate_bps: 38_000_000,
                        plan_rate_bps: 500_000_000,
                        achieved_bps: 37_500_000,
                        base_rtt_us: 10_000,
                        delta_rtt_us: 14_000,
                        member_flows: 2,
                        queued_pkts: 2,
                        aqm_marks: 1,
                        aqm_drops: 0,
                    },
                },
            ],
        },
        doc,
        translate,
    );
    assert.equal(box.children.length, 2);
    assert.equal(box.children[0].children[0].textContent, "dashlet.acm_v2_lanes.status.disabled");
    assert.equal(box.children[1].tag, "table");
    assert.equal(box.children[1].children[1].children.length, 1);
});
