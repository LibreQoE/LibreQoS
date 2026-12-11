// The DNS readings the KPI cards and the resolver table share. These are the
// branches the browser pass cannot reach on demand: a measured zero (fast DNS)
// against absent data, and the advisory's hidden state.

import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {dnsAdvisoryFor, dnsTabRenderState, formatMicros, formatMillis} from "./dns_values.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const CATALOG_DIR = resolve(HERE, "../../../static2/i18n");
const EN = JSON.parse(readFileSync(resolve(CATALOG_DIR, "en.json"), "utf8"));

globalThis.window = {LQOS_I18N_EN: EN};
globalThis.localStorage = {getItem: () => null, setItem: () => {}};
globalThis.document = {documentElement: {lang: "en"}, cookie: ""};

test("a measured zero millisecond reading is a value, not the absent glyph", () => {
    // Server p90_ms is a 10 ms bucket lower bound, so 0 means every sample was
    // under 10 ms: fast DNS, not missing data.
    assert.equal(formatMillis(0), "0ms", "the zero reading uses the same no-space frame as 10ms");
    assert.equal(formatMillis(10), "10ms");
    assert.equal(formatMillis(21.5), "21.5ms");
    assert.equal(formatMillis(1), "1ms");
    assert.equal(formatMillis(0.5), "500µs");
    // A sub-millisecond value converts back to the integer nanoseconds the wire
    // carries, so float noise cannot leak into the text.
    assert.equal(formatMillis(0.000249), "249ns");
});

test("absent or unusable readings render the no-value glyph", () => {
    for (const value of [null, undefined, Number.NaN, Number.POSITIVE_INFINITY, "not a number"]) {
        assert.equal(formatMillis(value), "—", `formatMillis(${String(value)})`);
    }
});

test("resolver medians are formatted from microseconds through the same rule", () => {
    assert.equal(formatMicros(1500), "1.5ms");
    assert.equal(formatMicros(1000), "1ms");
    assert.equal(formatMicros(250), "250µs");
    assert.equal(formatMicros(0), "0ms");
    assert.equal(formatMicros(null), "—");
});

test("the circuit advisory is visible only with a pooled median", () => {
    assert.deepEqual(dnsAdvisoryFor(null), {visible: false, text: ""});
    assert.deepEqual(dnsAdvisoryFor({}), {visible: false, text: ""});
    assert.deepEqual(dnsAdvisoryFor({p50_nanos: null}), {visible: false, text: ""});
    assert.deepEqual(dnsAdvisoryFor({p50_nanos: 0}), {visible: false, text: ""});
    assert.deepEqual(dnsAdvisoryFor({p50_nanos: 20_000_000}), {visible: true, text: "20ms"});
    assert.deepEqual(dnsAdvisoryFor({p50_nanos: 700}), {visible: true, text: "700ns"});
    // 1 ms is the boundary where `scaleNanos` says "1000µs" but the cards say
    // "1ms": the advisory goes through the cards' rule, so the two end here.
    assert.deepEqual(dnsAdvisoryFor({p50_nanos: 1_000_000}), {visible: true, text: formatMillis(1)});
    assert.equal(dnsAdvisoryFor({p50_nanos: 1_000_000}).text, "1ms");
});

test("the DNS tab waits for the first sample instead of claiming no data", () => {
    // The circuit summary arrives before the first DNS sample; rendering
    // "No data" on that tick reads as a broken feed.
    assert.equal(dnsTabRenderState(null, false), "waiting");
    assert.equal(dnsTabRenderState(undefined, false), "waiting");
    // Once a payload has been seen, an absent field is an honest empty state.
    assert.equal(dnsTabRenderState(null, true), "empty");
    assert.equal(dnsTabRenderState({histogram: [], resolvers: []}, true), "ready");
    assert.equal(dnsTabRenderState({histogram: [1]}, false), "ready");
});
