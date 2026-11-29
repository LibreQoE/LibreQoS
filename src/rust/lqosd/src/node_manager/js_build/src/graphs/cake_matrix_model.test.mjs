import test from "node:test";
import assert from "node:assert/strict";

import {CAKE_MATRIX_TIN_COUNT, buildCakeMatrixModel} from "./cake_matrix_model.mjs";

function tin(values = {}) {
    return {
        sent_bytes: values.bytes,
        base_delay_us: values.delay,
        backlog_bytes: values.backlog,
        marks: values.marks,
        drops: values.drops,
    };
}

function sample(down = {}, up = {}) {
    return [
        {
            tins: [tin(down.tin0), tin(down.tin1), tin(down.tin2), tin(down.tin3)],
            qlen: down.qlen,
            marks: down.marks,
            drops: down.drops,
        },
        {
            tins: [tin(up.tin0), tin(up.tin1), tin(up.tin2), tin(up.tin3)],
            qlen: up.qlen,
            marks: up.marks,
            drops: up.drops,
        },
    ];
}

function message(history) {
    return {history, history_head: 0};
}

test("the matrix has four tins and the 180-sample window", () => {
    const model = buildCakeMatrixModel(message([]));
    assert.equal(CAKE_MATRIX_TIN_COUNT, 4);
    assert.equal(model.windowSeconds, 180);
    assert.equal(model.tins.length, 4);
    for (const tin of model.tins) {
        assert.equal(tin.series.traffic.down.length, 180);
        assert.equal(tin.series.delay.down.length, 180);
        assert.equal(tin.series.backlog.down.length, 180);
        assert.equal(tin.series.traffic.down[0], null);
    }
    assert.equal(model.shared.queueLength.down.length, 180);
    assert.equal(model.shared.marks.down[0], null);
});

test("per-tin mapping follows the UI tin order (Bulk is wire index 1)", () => {
    const history = [sample(
        {tin0: {bytes: 20}, tin1: {bytes: 10}, tin2: {bytes: 30}, tin3: {bytes: 40},
            qlen: 3, marks: 4, drops: 5},
        {tin0: {bytes: 2}, tin1: {bytes: 1}, tin2: {bytes: 3}, tin3: {bytes: 4},
            qlen: 6, marks: 7, drops: 8},
    )];
    const model = buildCakeMatrixModel(message(history));
    assert.equal(model.tins[0].wireIndex, 1);
    assert.equal(model.tins[1].wireIndex, 0);
    assert.equal(model.tins[0].series.traffic.down.at(-1), 10 * 8);
    assert.equal(model.tins[1].series.traffic.down.at(-1), 20 * 8);
    assert.equal(model.tins[2].series.traffic.down.at(-1), 30 * 8);
    assert.equal(model.tins[3].series.traffic.down.at(-1), 40 * 8);
});

test("upload is mirrored below zero for every series", () => {
    const history = [sample(
        {tin0: {bytes: 20, delay: 100, backlog: 1000}, qlen: 3, marks: 4, drops: 5},
        {tin0: {bytes: 2, delay: 10, backlog: 100}, qlen: 6, marks: 7, drops: 8},
    )];
    const model = buildCakeMatrixModel(message(history));
    const bulk = model.tins[1];
    assert.equal(bulk.series.traffic.up.at(-1), -16);
    assert.equal(bulk.series.delay.up.at(-1), -10);
    assert.equal(bulk.series.backlog.up.at(-1), -100);
    assert.equal(model.shared.queueLength.up.at(-1), -6);
    assert.equal(model.shared.marks.up.at(-1), -7);
    assert.equal(model.shared.drops.up.at(-1), -8);
});

test("missing samples and missing tins become nulls, not zero", () => {
    const history = [
        null,
        [null, null],
        sample({tin0: {bytes: 1}}, {tin0: {bytes: 2}}),
    ];
    const model = buildCakeMatrixModel(message(history));
    const bestEffort = model.tins[1];
    assert.equal(bestEffort.series.traffic.down[0], null);
    assert.equal(bestEffort.series.traffic.down[1], null);
    assert.equal(bestEffort.series.traffic.down.at(-1), 8);
    assert.equal(bestEffort.series.traffic.up.at(-1), -16);
    // Bulk reads wire index 1, which this sample does not populate.
    assert.equal(model.tins[0].series.traffic.down.at(-1), null);
});

test("aggregate fields feed the shared strip", () => {
    const history = [sample({qlen: 3, marks: 4, drops: 5}, {qlen: 6, marks: 7, drops: 8})];
    const model = buildCakeMatrixModel(message(history));
    assert.equal(model.shared.queueLength.down.at(-1), 3);
    assert.equal(model.shared.queueLength.up.at(-1), -6);
    assert.equal(model.shared.marks.down.at(-1), 4);
    assert.equal(model.shared.marks.up.at(-1), -7);
    assert.equal(model.shared.drops.down.at(-1), 5);
    assert.equal(model.shared.drops.up.at(-1), -8);
});
