import test from "node:test";
import assert from "node:assert/strict";

import {
    heatRow,
    rttHeatRow,
    retransmitHeatRow,
    utilizationHeatRow,
} from "./executive_heatmap_shared.js";

// The heat-row renderers use t() for tooltips/aria labels. Node has no DOM;
// the locale runtime tolerates that, but localStorage is read by the colour
// helpers, so stub it before any row renderer runs.
globalThis.localStorage ??= {
    getItem: () => "false",
    setItem: () => {},
};

const color = () => "#000000";
const asPercent = (v) => `${v}%`;
const blocks = {
    retransmit_up: [1.5, 2.5],
    retransmit_down: [0.5, 3.5],
    upload: [42.4, 119.9],
    download: [10, 20],
    rtt: [5, 6],
    rtt_p50_up: [5, 6],
    rtt_p90_up: [7, 8],
    rtt_p50_down: [9, 10],
    rtt_p90_down: [11, 12],
};

// Every renderer must be callable with plain data and no DOM. The retransmit
// row once called a `rawValue` that only existed in the utilization row's
// scope, throwing a ReferenceError on every dashboard summary update.
test("heat rows render without undefined identifiers", () => {
    const rendered = [
        retransmitHeatRow("c1", "Circuit", blocks, color, asPercent),
        utilizationHeatRow("c2", "Circuit", blocks, color, asPercent, null, asPercent),
        heatRow("c3", "Circuit", blocks.upload, color, asPercent),
        rttHeatRow("c4", "Circuit", blocks, color, (v) => `${v} ms`),
    ];

    assert.equal(rendered.length, 4);
    for (const html of rendered) {
        assert.match(html, /exec-heat-row/);
        assert.doesNotMatch(html, /undefined/);
    }
});
