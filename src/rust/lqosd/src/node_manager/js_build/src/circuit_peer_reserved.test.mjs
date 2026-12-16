import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {hasPeerReservation, peerReservedBpsFromKbps} from "./graphs/queuing_activity_uplot.js";

const HERE = dirname(fileURLToPath(import.meta.url));
const NODE_MANAGER_DIR = resolve(HERE, "../..");
const STATIC_DIR = resolve(NODE_MANAGER_DIR, "static2");
const JS_BUILD_DIR = resolve(NODE_MANAGER_DIR, "js_build");

function read(path) {
    return readFileSync(path, "utf8");
}

function functionBody(source, name) {
    const start = source.indexOf(`function ${name}(`);
    assert.notEqual(start, -1, `${name} must exist in circuit.js`);
    const open = source.indexOf("{", start);
    let depth = 0;
    for (let index = open; index < source.length; index += 1) {
        if (source[index] === "{") depth += 1;
        if (source[index] === "}") {
            depth -= 1;
            if (depth === 0) return source.slice(open + 1, index);
        }
    }
    throw new Error(`unterminated function ${name}`);
}

const circuitSource = read(resolve(JS_BUILD_DIR, "src/circuit.js"));
const circuitMarkup = read(resolve(STATIC_DIR, "circuit.html"));
const css = read(resolve(STATIC_DIR, "node_manager.css"));

test("peer reserved legend item sits beside Ceiling and starts hidden", () => {
    const ceilingIndex = circuitMarkup.indexOf('id="queuingActivityLegendCeilingUp"');
    const reservedIndex = circuitMarkup.indexOf('id="queuingActivityLegendPeerReserved"');
    const rttIndex = circuitMarkup.indexOf('id="queuingActivityLegendRttDown"');
    assert.ok(ceilingIndex > 0 && reservedIndex > ceilingIndex && rttIndex > reservedIndex);

    const markup = circuitMarkup.slice(reservedIndex, rttIndex);
    assert.match(markup, /class="lqos-circuit-activity-legend-item d-none"/);
    assert.match(markup, /data-i18n-title="circuit\.queuing\.peer_reserved_title"/);
    assert.match(markup, /title="Bandwidth set aside for active peer nodes on this circuit\."/);
    assert.match(markup, /id="queuingActivityLegendPeerReservedDown" class="lqos-circuit-activity-legend-dot is-peer-reserved"/);
    assert.match(markup, /id="queuingActivityLegendPeerReservedUp" class="lqos-circuit-activity-legend-dot is-peer-reserved is-peer-reserved-up"/);
    assert.match(markup, /data-i18n="circuit\.queuing\.peer_reserved"[^>]*>Reserved by peer</);
});

test("peer reserved legend dots use currentColor solid and dashed patterns", () => {
    assert.match(css, /\.lqos-circuit-activity-legend-dot\.is-peer-reserved\s*\{\s*background:\s*currentColor;\s*\}/);
    assert.match(css, /\.lqos-circuit-activity-legend-dot\.is-peer-reserved-up\s*\{\s*background:\s*transparent;\s*border:\s*2px dashed currentColor;\s*\}/);
    assert.match(css, /\.lqos-circuit-activity-legend-dot\.is-ceiling\s*\{\s*background:\s*color-mix/);
    assert.match(css, /\.lqos-circuit-activity-legend-dot\.is-ceiling-up\s*\{\s*background:\s*transparent;\s*border:\s*2px dashed/);
});

test("legend visibility follows the current peer reservation, not history", () => {
    const visible = (summary) => hasPeerReservation(peerReservedBpsFromKbps(summary?.peer_reserved_kbps));
    assert.equal(visible(undefined), false);
    assert.equal(visible({}), false);
    assert.equal(visible({peer_reserved_kbps: {down: 0, up: 0}}), false);
    assert.equal(visible({peer_reserved_kbps: {down: 12.5, up: 0}}), true);
    assert.equal(visible({peer_reserved_kbps: {down: 0, up: 3}}), true);
    assert.equal(visible({peer_reserved_kbps: {down: 12.5, up: 3}}), true);
    assert.equal(visible({peer_reserved_kbps: {down: 0, up: 0}}), false);
});

test("circuit.js passes the kbps reservation and refreshes the legend on every summary", () => {
    assert.match(
        circuitSource,
        /import\s*\{[\s\S]*?QueuingActivityWaveform[\s\S]*?hasPeerReservation[\s\S]*?peerReservedBpsFromKbps[\s\S]*?\}\s*from\s*"\.\/graphs\/queuing_activity_uplot"/,
    );
    assert.match(
        functionBody(circuitSource, "currentPeerReservedBps"),
        /return peerReservedBpsFromKbps\(latestCircuitSummary\?\.peer_reserved_kbps\);/,
    );
    assert.match(functionBody(circuitSource, "pushQueuingActivitySample"), /peerReservedBps:\s*currentPeerReservedBps\(\)/);
    assert.match(functionBody(circuitSource, "applyCircuitSummary"), /updateQueuingActivityLegend\(\);/);
    assert.match(functionBody(circuitSource, "ensureQueuingActivityGraph"), /updateQueuingActivityLegend\(\);/);
    assert.match(functionBody(circuitSource, "initQueuingActivityControls"), /updateQueuingActivityLegend\(\);/);
    assert.match(
        functionBody(circuitSource, "initQueuingActivityControls"),
        /new MutationObserver\(\(\) => \{\s*updateQueuingActivityLegend\(\);\s*\}\)[\s\S]*?"data-bs-theme"/,
    );
});

test("circuit.js colors and hides the peer reserved legend from the graph theme", () => {
    const body = functionBody(circuitSource, "updateQueuingActivityLegend");
    assert.match(body, /peerReserved:\s*"#e25c5c"/);
    assert.match(body, /colorDot\("queuingActivityLegendPeerReservedDown",\s*legColors\.peerReserved\)/);
    assert.match(body, /colorDot\("queuingActivityLegendPeerReservedUp",\s*legColors\.peerReserved\)/);
    assert.match(
        body,
        /const peerReservedItem = document\.getElementById\("queuingActivityLegendPeerReserved"\);/,
    );
    assert.match(
        body,
        /peerReservedItem\.classList\.toggle\("d-none",\s*!hasPeerReservation\(currentPeerReservedBps\(\)\)\)/,
    );
});

test("peer reserved catalog keys exist in all shipped locales", () => {
    const catalogs = Object.fromEntries(
        ["en", "es", "pt-BR"].map((tag) => [
            tag,
            JSON.parse(read(resolve(STATIC_DIR, "i18n", `${tag}.json`))).messages,
        ]),
    );
    const keys = [
        "circuit.queuing.peer_reserved",
        "circuit.queuing.peer_reserved_title",
        "graph.queuing.peer_reserved_down",
        "graph.queuing.peer_reserved_up",
    ];
    for (const key of keys) {
        for (const [tag, messages] of Object.entries(catalogs)) {
            assert.equal(typeof messages[key], "string", `${tag}.json must define ${key}`);
            assert.ok(messages[key].trim().length > 0, `${tag}.json ${key} must not be empty`);
            if (tag !== "en") {
                assert.notEqual(messages[key], catalogs.en[key], `${tag}.json ${key} must be translated`);
            }
        }
    }
    assert.equal(catalogs.en["circuit.queuing.peer_reserved"], "Reserved by peer");
});
