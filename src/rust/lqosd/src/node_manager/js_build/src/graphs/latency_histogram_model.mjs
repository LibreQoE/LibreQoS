// The pure arithmetic behind `LatencyHistogram` (`latency_histogram.js`).
//
// The graph module imports the echarts runtime, so a Node test cannot load it;
// the shape decisions live here instead. `counts` is the wire histogram: 50
// buckets of 10 ms each for both hosts, but the DNS ticker sends an EMPTY
// vector when the poll carried no samples, so a short or missing vector is a
// normal production input rather than a malformed one.

import {toNumber} from "../lq_js_common/helpers/scaling.js";

/** Buckets in the 50 x 10 ms latency histogram (the wire `latency_bucket`). */
export const N_ITEMS = 50;

/** Milliseconds covered by one bucket, i.e. the label step on the x axis. */
export const BUCKET_MS = 10;

/** The wire count vector as numbers; a missing/odd vector reads as empty. */
export function normalizedCounts(counts) {
    if (!Array.isArray(counts)) {
        return [];
    }
    return counts.map((count) => toNumber(count, 0));
}

/**
 * Per-bucket percentages for the drawn histogram, the maximum percentage (the
 * y-axis input) and the coerced counts the tooltip reads.
 *
 * An empty or all-zero vector yields 50 zero percentages: no sample is drawn as
 * a zero bar, never as a division by an undefined bucket.
 */
export function histogramModel(counts) {
    const normalized = normalizedCounts(counts);
    let total = 0;
    for (let index = 0; index < N_ITEMS; index++) {
        total += toNumber(normalized[index], 0);
    }

    const percentages = new Array(N_ITEMS).fill(0);
    let maxPercent = 0;
    if (total > 0) {
        for (let index = 0; index < N_ITEMS; index++) {
            const percentage = (toNumber(normalized[index], 0) / total) * 100;
            percentages[index] = percentage;
            if (percentage > maxPercent) {
                maxPercent = percentage;
            }
        }
    }

    return {counts: normalized, percentages, maxPercent};
}

/** The y-axis ceiling: the next labelled step above the tallest bar (10% pad). */
export function computeYAxisMax(maxPercent) {
    if (!Number.isFinite(maxPercent) || maxPercent <= 0) {
        return 1;
    }

    const padded = maxPercent * 1.1;
    if (padded <= 5) {
        return 5;
    }
    if (padded <= 10) {
        return 10;
    }
    if (padded <= 25) {
        return 25;
    }
    if (padded <= 50) {
        return 50;
    }
    return Math.min(100, Math.ceil(padded / 10) * 10);
}
