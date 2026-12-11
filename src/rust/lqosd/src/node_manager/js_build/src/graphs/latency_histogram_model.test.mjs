// The arithmetic the RTT and DNS histograms share. `LatencyHistogram` cannot
// load under Node (it imports the echarts runtime), so the bucket maths lives in
// `latency_histogram_model.mjs`; these cases are the ones the two hosts rely on:
// an empty vector (the DNS ticker's no-sample tick), a short vector, and a full
// 50-bucket vector.

import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {
    N_ITEMS,
    computeYAxisMax,
    histogramModel,
    normalizedCounts,
} from "./latency_histogram_model.mjs";

test("an empty or absent vector draws 50 zero bars instead of a division by zero", () => {
    for (const counts of [[], undefined, null, "not a vector"]) {
        const model = histogramModel(counts);
        assert.equal(model.percentages.length, N_ITEMS);
        assert.ok(
            model.percentages.every((percentage) => percentage === 0),
            "an empty vector must not produce NaN or a non-zero bar",
        );
        assert.equal(model.maxPercent, 0);
        assert.deepEqual(model.counts, []);
    }
    assert.equal(computeYAxisMax(0), 1, "an empty histogram keeps the default ceiling");
    assert.equal(computeYAxisMax(Number.NaN), 1);
});

test("a three-bucket vector takes its shares from the sample total", () => {
    const model = histogramModel([1, 1, 1]);
    assert.equal(model.percentages.length, N_ITEMS);
    for (let index = 0; index < 3; index++) {
        assert.ok(Math.abs(model.percentages[index] - 100 / 3) < 1e-9);
    }
    assert.equal(model.percentages[3], 0, "a bucket past the vector stays empty");
    assert.ok(Math.abs(model.maxPercent - 100 / 3) < 1e-9);
    // 36.7% padded to 40.3 -> the next labelled step above it is 50.
    assert.equal(computeYAxisMax(model.maxPercent), 50);
});

test("a 50-bucket vector sums to 100 and keeps the tallest bar on scale", () => {
    const even = histogramModel(new Array(N_ITEMS).fill(1));
    const total = even.percentages.reduce((sum, percentage) => sum + percentage, 0);
    assert.ok(Math.abs(total - 100) < 1e-9);
    assert.ok(Math.abs(even.percentages[0] - 2) < 1e-9);
    assert.equal(computeYAxisMax(even.maxPercent), 5);

    const skewed = new Array(N_ITEMS).fill(0);
    skewed[0] = 1;
    skewed[N_ITEMS - 1] = 99;
    const model = histogramModel(skewed);
    assert.ok(Math.abs(model.percentages[N_ITEMS - 1] - 99) < 1e-9);
    assert.equal(model.percentages[1], 0);
    assert.equal(computeYAxisMax(model.maxPercent), 100);
});

test("short, non-numeric and missing entries read as zero samples", () => {
    const counts = [undefined, "2", 1, Number.NaN];
    assert.deepEqual(normalizedCounts(counts), [0, 2, 1, 0]);
    const model = histogramModel(counts);
    assert.ok(Math.abs(model.percentages[1] - 200 / 3) < 1e-9);
    assert.ok(Math.abs(model.percentages[2] - 100 / 3) < 1e-9);
    assert.equal(model.percentages[3], 0);
    assert.deepEqual(model.counts, [0, 2, 1, 0], "the tooltip reads the coerced vector");
});

test("the y-axis ceiling is the next labelled step above the padded maximum", () => {
    const steps = new Map([
        [-3, 1],
        [1, 5],
        [4, 5],
        [4.6, 10],
        [8, 10],
        [20, 25],
        [23, 50],
        [40, 50],
        [46, 60],
        [90, 100],
    ]);
    for (const [maxPercent, expected] of steps) {
        assert.equal(computeYAxisMax(maxPercent), expected, `computeYAxisMax(${maxPercent})`);
    }
});

test("histogram graphs clear the DashboardGraph muted contrast filter", () => {
    const here = dirname(fileURLToPath(import.meta.url));
    for (const file of ["latency_histogram.js", "rtt_histo_3d.js", "rtt_histo_timeseries.js"]) {
        const source = readFileSync(resolve(here, file), "utf8");
        assert.match(
            source,
            /this\.dom\.classList\.remove\(["']muted["']\)/,
            `${file} must remove the muted class so dark-mode contrast(50%) does not wash it out`,
        );
    }
});
