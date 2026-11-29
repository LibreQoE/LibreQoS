import test from "node:test";
import assert from "node:assert/strict";

import {BLOCKY_SAMPLE_MS, buildSeriesData, pruneSamples, quantizeSampleTime} from "./blocky_window.mjs";

test("quantizeSampleTime snaps to the 1s grid and never goes backwards", () => {
    assert.equal(quantizeSampleTime(10_400, null), 10_000);
    assert.equal(quantizeSampleTime(10_600, null), 11_000);
    assert.equal(quantizeSampleTime(10_100, 10_000), 11_000);
    assert.equal(quantizeSampleTime(10_000, 10_000), 11_000);
    assert.equal(BLOCKY_SAMPLE_MS, 1000);
});

test("pruneSamples drops old samples and caps the list", () => {
    const samples = [0, 1, 2, 3, 4].map((i) => ({ts: i * 1000, values: [i, -i]}));
    const kept = pruneSamples(samples, {now: 5000, windowMs: 3000, maxSamples: 10});
    assert.deepEqual(kept.map((s) => s.ts), [0, 1000, 2000, 3000, 4000]);
    const capped = pruneSamples(samples, {now: 5000, windowMs: 10_000, maxSamples: 2});
    assert.deepEqual(capped.map((s) => s.ts), [3000, 4000]);
    assert.equal(samples.length, 5, "input is not mutated");
});

test("buildSeriesData holds a fresh last value to now", () => {
    const samples = [
        {ts: 1000, values: [10, -2]},
        {ts: 2000, values: [20, -4]},
    ];
    const data = buildSeriesData(samples, {now: 2500, windowMs: 30_000, seriesCount: 2});
    assert.deepEqual(data.xs, [1000, 2000, 2500]);
    assert.deepEqual(data.series[0], [10, 20, 20]);
    assert.deepEqual(data.series[1], [-2, -4, -4]);
});

test("buildSeriesData does not invent a current value for a stale feed", () => {
    const samples = [{ts: 1000, values: [10, -2]}];
    const data = buildSeriesData(samples, {now: 10_000, windowMs: 30_000, seriesCount: 2, staleMs: 3000});
    assert.deepEqual(data.xs, [1000, 1001]);
    assert.deepEqual(data.series[0], [10, 10]);
    assert.deepEqual(data.series[1], [-2, -2]);
});

test("buildSeriesData handles an empty feed", () => {
    const data = buildSeriesData([], {now: 60_000, windowMs: 30_000, seriesCount: 2});
    assert.deepEqual(data.xs, [30_000, 60_000]);
    assert.deepEqual(data.series, [[null, null], [null, null]]);
});
