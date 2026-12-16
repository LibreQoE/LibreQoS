import assert from "node:assert/strict";
import test from "node:test";

import {EN} from "../../i18n/test_catalogs.mjs";
import {FakeElement} from "../../test_support/fake_dom.mjs";
import {
    QueuingActivityWaveform,
    hasPeerReservation,
    normalizePeerReservedBps,
    peerReservedBpsFromKbps,
} from "./queuing_activity_uplot.js";
import {formatBps, getWaveformTheme, niceAxisMax} from "./uplot_common.mjs";

class MockUPlot {
    constructor(options, data, target) {
        this.options = options;
        this.data = data;
        this.target = target;
        this.destroyed = false;
    }

    setData(data) {
        this.data = data;
    }

    destroy() {
        this.destroyed = true;
    }

    setSize() {}
}
MockUPlot.paths = {stepped: (options) => ({stepped: options})};
MockUPlot.sync = (key) => ({key});

function installEnvironment(theme = "dark") {
    let currentTheme = theme;
    const elements = new Map();
    const graphElement = new FakeElement("div");
    graphElement.id = "graph";
    graphElement.clientWidth = 640;
    graphElement.clientHeight = 320;
    elements.set("graph", graphElement);

    globalThis.document = {
        documentElement: {
            lang: "en",
            cookie: "",
            getAttribute: (name) => (name === "data-bs-theme" && currentTheme === "light" ? "light" : null),
        },
        getElementById: (id) => elements.get(id) ?? null,
        createElement: (tagName) => new FakeElement(tagName),
    };
    globalThis.window = {
        LQOS_I18N_EN: EN,
        requestAnimationFrame: () => 1,
        cancelAnimationFrame: () => {},
        addEventListener: () => {},
        removeEventListener: () => {},
    };
    globalThis.localStorage = {getItem: () => null, setItem: () => {}};
    globalThis.uPlot = MockUPlot;
    globalThis.MutationObserver = class {
        observe() {}
        disconnect() {}
    };
    return {
        setTheme(next) {
            currentTheme = next;
        },
    };
}

function sample(timestamp, overrides = {}) {
    return {
        timestamp,
        throughputBps: {down: 100_000, up: 50_000},
        actualThroughputBps: {down: 90_000, up: 40_000},
        ceilingBps: {down: 1_000_000, up: 500_000},
        rttP50Ms: {subscriber: 10, internet: 20, full: 30},
        ...overrides,
    };
}

function tooltipRows(html) {
    return [...html.matchAll(/<span[^>]*><\/span>([^<]+): <b>([^<]+)<\/b><\/div>/g)]
        .map((match) => [match[1], match[2]]);
}

test.afterEach(() => {
    delete globalThis.document;
    delete globalThis.window;
    delete globalThis.localStorage;
    delete globalThis.uPlot;
    delete globalThis.MutationObserver;
});

test("peer_reserved_kbps converts to bps and absent values default to zero", () => {
    assert.deepEqual(peerReservedBpsFromKbps(undefined), {down: 0, up: 0});
    assert.deepEqual(peerReservedBpsFromKbps(null), {down: 0, up: 0});
    assert.deepEqual(peerReservedBpsFromKbps({}), {down: 0, up: 0});
    assert.deepEqual(peerReservedBpsFromKbps({down: 12.5}), {down: 12_500, up: 0});
    assert.deepEqual(peerReservedBpsFromKbps({down: 12.5, up: 3.25}), {down: 12_500, up: 3_250});
    assert.deepEqual(peerReservedBpsFromKbps({down: 0, up: 0}), {down: 0, up: 0});
    assert.deepEqual(normalizePeerReservedBps({down: -4, up: 5}), {down: 0, up: 5});

    assert.equal(hasPeerReservation(peerReservedBpsFromKbps(undefined)), false);
    assert.equal(hasPeerReservation(peerReservedBpsFromKbps({down: 1})), true);
    assert.equal(hasPeerReservation(peerReservedBpsFromKbps({up: 1})), true);
    assert.equal(hasPeerReservation(peerReservedBpsFromKbps({down: 0, up: 0})), false);
});

test("reserved reference line follows the latest sample and clears immediately", () => {
    installEnvironment();
    const graph = new QueuingActivityWaveform("graph");
    const t0 = 1_700_000_000_000;

    graph.pushSample(sample(t0));
    assert.deepEqual(graph.samples[0].peerReservedBps, {down: 0, up: 0});
    assert.equal(graph.cached.xs.length, 2);
    assert.deepEqual(graph.cached.reservedDown, [null, null]);
    assert.deepEqual(graph.cached.reservedUp, [null, null]);

    graph.pushSample(sample(t0 + 1_000, {peerReservedBps: {down: 5_000_000, up: 0}}));
    assert.equal(graph.cached.xs.length, 3);
    assert.deepEqual(graph.cached.reservedDown, [5_000_000, 5_000_000, 5_000_000]);
    assert.deepEqual(graph.cached.reservedUp, [null, null, null]);

    graph.pushSample(sample(t0 + 2_000, {peerReservedBps: {down: 5_000_000, up: 2_000_000}}));
    assert.equal(graph.cached.xs.length, 4);
    assert.deepEqual(graph.cached.reservedDown, [5_000_000, 5_000_000, 5_000_000, 5_000_000]);
    assert.deepEqual(graph.cached.reservedUp, [2_000_000, 2_000_000, 2_000_000, 2_000_000]);

    graph.pushSample(sample(t0 + 3_000, {peerReservedBps: {down: 0, up: 0}}));
    assert.equal(graph.cached.xs.length, 5);
    assert.deepEqual(graph.cached.reservedDown, [null, null, null, null, null]);
    assert.deepEqual(graph.cached.reservedUp, [null, null, null, null, null]);
    assert.deepEqual(graph.buildTopData()[4], [null, null, null, null, null]);
    assert.deepEqual(graph.buildTopData()[8], [null, null, null, null, null]);

    graph.pushSample(sample(t0 + 4_000, {peerReservedBps: {down: 7_000_000, up: 1_500_000}}));
    const reservedDown = graph.cached.reservedDown;
    const reservedUp = graph.cached.reservedUp;
    assert.equal(reservedDown.length, 6);
    assert.ok(reservedDown.every((value) => value === 7_000_000));
    assert.ok(reservedUp.every((value) => value === 1_500_000));
});

test("reserved series labels, styling and data arrays align with the top chart", () => {
    installEnvironment();
    const graph = new QueuingActivityWaveform("graph");
    graph.pushSample(sample(1_700_000_000_000, {
        peerReservedBps: {down: 5_000_000, up: 2_000_000},
    }));

    const options = graph.topOptions(640, 200, {key: "sync"});
    const labels = options.series.slice(1).map((series) => series.label);
    assert.deepEqual(labels, [
        EN.messages["graph.queuing.enqueued_down"],
        EN.messages["graph.queuing.throughput_down"],
        EN.messages["graph.queuing.ceiling_down"],
        EN.messages["graph.queuing.peer_reserved_down"],
        EN.messages["graph.queuing.enqueued_up"],
        EN.messages["graph.queuing.throughput_up"],
        EN.messages["graph.queuing.ceiling_up"],
        EN.messages["graph.queuing.peer_reserved_up"],
    ]);

    const data = graph.buildTopData();
    assert.equal(data.length, options.series.length);
    assert.equal(data[0], graph.cached.xs);
    assert.equal(data[1], graph.cached.enqDown);
    assert.equal(data[2], graph.cached.tpDown);
    assert.equal(data[3], graph.cached.ceilDown);
    assert.equal(data[4], graph.cached.reservedDown);
    assert.equal(data[5], graph.cached.enqUp);
    assert.equal(data[6], graph.cached.tpUp);
    assert.equal(data[7], graph.cached.ceilUp);
    assert.equal(data[8], graph.cached.reservedUp);
    for (const series of data) {
        assert.equal(series.length, graph.cached.xs.length);
    }

    for (const index of [4, 8]) {
        const reserved = options.series[index];
        assert.equal(reserved.stroke, "#e25c5c");
        assert.equal(reserved.width, 1.2);
        assert.deepEqual(reserved.dash, [5, 3]);
        assert.equal(reserved.points.show, false);
        assert.equal(reserved.paths, graph.stepped);
    }

    // Ceiling reference lines keep their existing treatment.
    assert.equal(options.series[3].width, 1);
    assert.deepEqual(options.series[3].dash, [4, 4]);
    assert.equal(options.series[7].width, 1);
    assert.deepEqual(options.series[7].dash, [4, 4]);
});

test("bps axis max expands to include the peer reservation", () => {
    installEnvironment();
    const graph = new QueuingActivityWaveform("graph");
    const t0 = 1_700_000_000_000;

    graph.pushSample(sample(t0));
    assert.equal(graph.bpsAxisMax, niceAxisMax(1_000_000));

    graph.pushSample(sample(t0 + 1_000, {peerReservedBps: {down: 50_000_000, up: 20_000_000}}));
    assert.equal(graph.bpsAxisMax, niceAxisMax(50_000_000));
    assert.ok(graph.bpsAxisMax >= 50_000_000);

    graph.pushSample(sample(t0 + 2_000, {peerReservedBps: {down: 0, up: 0}}));
    assert.equal(graph.bpsAxisMax, niceAxisMax(1_000_000));
});

test("tooltip rows include reserved entries only when positive", () => {
    installEnvironment();
    const graph = new QueuingActivityWaveform("graph");
    const plugin = graph.makeTooltipPlugin("bps");
    const host = new FakeElement("div");
    host.clientWidth = 500;
    const u = {
        over: host,
        cursor: {idx: 0, left: 10, top: 10},
        bbox: {top: 0, height: 100, left: 0, width: 500},
    };
    plugin.hooks.init(u);
    const tip = host.children[0];

    const baseNames = [
        EN.messages["graph.queuing.enqueued_down"],
        EN.messages["graph.queuing.throughput_down"],
        EN.messages["graph.queuing.ceiling_down"],
        EN.messages["graph.queuing.enqueued_up"],
        EN.messages["graph.queuing.throughput_up"],
        EN.messages["graph.queuing.ceiling_up"],
    ];

    graph.pushSample(sample(1_700_000_000_000));
    plugin.hooks.setCursor(u);
    assert.deepEqual(tooltipRows(tip.innerHTML).map(([name]) => name), baseNames);

    const downOnlyRows = [
        [baseNames[0], formatBps(90_000)],
        [baseNames[1], formatBps(100_000)],
        [baseNames[2], formatBps(1_000_000)],
        [EN.messages["graph.queuing.peer_reserved_down"], formatBps(5_000_000)],
        [baseNames[3], formatBps(40_000)],
        [baseNames[4], formatBps(50_000)],
        [baseNames[5], formatBps(500_000)],
    ];
    graph.pushSample(sample(1_700_000_001_000, {peerReservedBps: {down: 5_000_000, up: 0}}));
    plugin.hooks.setCursor(u);
    assert.deepEqual(tooltipRows(tip.innerHTML), downOnlyRows);

    graph.pushSample(sample(1_700_000_002_000, {peerReservedBps: {down: 5_000_000, up: 2_000_000}}));
    plugin.hooks.setCursor(u);
    assert.deepEqual(tooltipRows(tip.innerHTML), [
        ...downOnlyRows,
        [EN.messages["graph.queuing.peer_reserved_up"], formatBps(2_000_000)],
    ]);

    graph.pushSample(sample(1_700_000_003_000, {peerReservedBps: {down: 0, up: 0}}));
    plugin.hooks.setCursor(u);
    assert.deepEqual(tooltipRows(tip.innerHTML).map(([name]) => name), baseNames);
});

test("waveform theme and legend colors expose the peer reserved red in both themes", () => {
    const env = installEnvironment("dark");
    assert.equal(getWaveformTheme("down").peerReservedLine, "#e25c5c");
    assert.equal(getWaveformTheme("up").peerReservedLine, "#e25c5c");
    const graph = new QueuingActivityWaveform("graph");
    assert.equal(graph.legendColors().peerReserved, "#e25c5c");

    env.setTheme("light");
    assert.equal(getWaveformTheme("down").peerReservedLine, "#c44545");
    assert.equal(getWaveformTheme("up").peerReservedLine, "#c44545");
    graph.onThemeChange();
    assert.equal(graph.legendColors().peerReserved, "#c44545");
});
