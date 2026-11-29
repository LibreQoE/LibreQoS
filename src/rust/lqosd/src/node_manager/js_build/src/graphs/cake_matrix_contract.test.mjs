// Page contract for the Queue Stats tin x metric matrix.
//
// The old tab had six ECharts cards (cakeTraffic/cakeDelays/...); the matrix
// replaces them with one container. This guards the page wiring and the
// "1 Hz history, not a 60 fps live chart" decision.

import test from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import {fileURLToPath} from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const STATIC = resolve(HERE, "../../../static2");
const OLD_IDS = ["cakeTraffic", "cakeDelays", "cakeBacklog", "cakeQueueLength", "cakeMarks", "cakeDrops"];

const html = readFileSync(resolve(STATIC, "circuit.html"), "utf8");
const circuit = readFileSync(resolve(HERE, "../circuit.js"), "utf8");
const matrix = readFileSync(resolve(HERE, "cake_tin_matrix.js"), "utf8");

test("Queue Stats renders the matrix container, not the six legacy cards", () => {
    assert.match(html, /id="cakeMatrix"/);
    for (const id of OLD_IDS) {
        assert.doesNotMatch(html, new RegExp(`id="${id}"`), `${id} still in circuit.html`);
        assert.doesNotMatch(circuit, new RegExp(`new Cake${id.slice(4)}`), `${id} is still constructed`);
    }
});

test("circuit.js uses the matrix component", () => {
    assert.match(circuit, /CakeTinMatrix/);
    assert.doesNotMatch(circuit, /echarts\.connect\("circuitCakeQueueStats"\)/);
});

test("the matrix updates on data, not a live ticker", () => {
    assert.match(matrix, /buildCakeMatrixModel/);
    assert.doesNotMatch(matrix, /setInterval/);
    assert.doesNotMatch(matrix, /requestAnimationFrame\(tick/);
});
