// The Executive Summary metric card is shared by `executive_snapshot.js` and the
// DNS status dashlet (`REV-D1`). This pins the frame and the initial value, so a
// card that starts blank (instead of the no-value glyph) fails here.

import assert from "node:assert/strict";
import test from "node:test";

import {metricCard, NO_VALUE} from "./executive_card.js";
import {installFakeDocument} from "../../test_support/fake_dom.mjs";

installFakeDocument();

test("the metric card builds the executive frame with an updatable value", () => {
    const {col, valueEl} = metricCard("Median latency", "fa-clock", "text-info");

    assert.equal(col.tagName, "DIV");
    assert.deepEqual(col.classList.values, ["col"]);

    const card = col.children[0];
    assert.deepEqual(card.classList.values, ["executive-card", "h-100"]);

    const row = card.children[0];
    assert.deepEqual(row.classList.values, ["d-flex", "align-items-center", "gap-3"]);

    const icon = row.children[0];
    assert.deepEqual(icon.classList.values, ["exec-icon", "text-info"]);
    assert.equal(icon.innerHTML, '<i class="fas fa-clock"></i>');

    const body = row.children[1];
    const label = body.children[0];
    assert.deepEqual(label.classList.values, ["text-secondary", "small"]);
    assert.equal(label.innerText, "Median latency");

    assert.equal(body.children[1], valueEl);
    assert.deepEqual(valueEl.classList.values, ["exec-metric-value", "text-secondary"]);
    assert.equal(valueEl.textContent, NO_VALUE, "a card with no message yet shows the no-value glyph");
});

test("a card may start with value markup, so a caller can serialise it", () => {
    // `executive_snapshot.insightCard` returns `col.outerHTML`, so its badge has
    // to be inside the card at build time rather than written into a live
    // element the serialisation then drops (REV-D4).
    const badge = '<span class="badge bg-success-subtle text-success exec-badge">Connected</span>';
    const {col, valueEl} = metricCard("Control service", "fa-satellite-dish", "text-success", badge);

    assert.equal(valueEl.innerHTML, badge);
    const row = col.children[0].children[0];
    assert.equal(row.children[1].children[1], valueEl, "the markup lands in the value slot");
});

test("two cards keep independent value elements", () => {
    const median = metricCard("Median latency", "fa-clock", "text-info");
    const p90 = metricCard("p90", "fa-gauge-high", "text-primary");

    median.valueEl.textContent = "0 ms";
    assert.equal(median.valueEl.textContent, "0 ms");
    assert.equal(p90.valueEl.textContent, "—");
});
