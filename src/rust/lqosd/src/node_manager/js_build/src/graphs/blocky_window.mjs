// Pure window arithmetic for the blocky uPlot charts (74t212 follow-up).
//
// The charts used to keep a fixed 300-sample ring, so the visible time span
// depended on the feed cadence. These helpers keep a time window instead:
// samples carry their own timestamp, the chart prunes by wall clock, and the
// last value is only extended to "now" while the feed is fresh (so a stalled
// feed shows a gap instead of inventing a current value).

export const BLOCKY_SAMPLE_MS = 1000;

/** Quantise an arrival time onto the 1s sample grid, never going backwards. */
export function quantizeSampleTime(timestamp, lastTimestamp, intervalMs = BLOCKY_SAMPLE_MS) {
    const raw = Number(timestamp);
    let ts = Number.isFinite(raw)
        ? Math.round(raw / intervalMs) * intervalMs
        : Math.round(Date.now() / intervalMs) * intervalMs;
    if (Number.isFinite(lastTimestamp) && ts <= lastTimestamp) {
        ts = lastTimestamp + intervalMs;
    }
    return ts;
}

/** Drop samples older than the window (plus a small edge guard) and cap length. */
export function pruneSamples(samples, {now, windowMs, maxSamples, sampleMs = BLOCKY_SAMPLE_MS}) {
    if (!Array.isArray(samples) || samples.length === 0) return [];
    const cutoff = now - windowMs - sampleMs * 2;
    let start = 0;
    while (start < samples.length && samples[start].ts < cutoff) start += 1;
    let kept = start > 0 ? samples.slice(start) : samples.slice();
    if (kept.length > maxSamples) {
        kept = kept.slice(kept.length - maxSamples);
    }
    return kept;
}

/**
 * uPlot's `[xs, series...]` shape for the current window.
 *
 * The final real sample is held to `now` only while the feed is fresh
 * (`staleMs`); an older feed leaves the right-hand gap honest.
 */
export function buildSeriesData(samples, {
    now,
    windowMs,
    seriesCount,
    staleMs = 3000,
}) {
    const empty = Array.from({length: seriesCount}, () => [null, null]);
    if (!Array.isArray(samples) || samples.length === 0) {
        return {xs: [now - windowMs, now], series: empty};
    }

    const xs = [];
    const series = Array.from({length: seriesCount}, () => []);
    for (const sample of samples) {
        xs.push(sample.ts);
        for (let i = 0; i < seriesCount; i += 1) {
            const value = sample.values?.[i];
            series[i].push(Number.isFinite(Number(value)) ? Number(value) : 0);
        }
    }

    const last = samples[samples.length - 1];
    const gap = now - last.ts;
    if (gap > 0 && gap <= staleMs) {
        xs.push(now);
        for (let i = 0; i < seriesCount; i += 1) {
            series[i].push(series[i][series[i].length - 1]);
        }
    }

    if (xs.length === 1) {
        // A single point has no width; hold it for one sample interval.
        xs.push(xs[0] + 1);
        for (let i = 0; i < seriesCount; i += 1) series[i].push(series[i][0]);
    }
    return {xs, series};
}
