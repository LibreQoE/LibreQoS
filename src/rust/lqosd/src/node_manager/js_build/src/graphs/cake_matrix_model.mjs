// Pure data mapping for the Queue Stats tin x metric matrix.
//
// The CAKE wire carries a ring of 1-second `[down, up]` samples. Only Traffic,
// Delay p99 and Backlog are per-tin in LibreQoS v3 (bridge/DPDK); Queue Length,
// ECN Marks and Shaper Drops are per-direction aggregates. Keeping that mapping
// here makes both facts testable and keeps the renderer free of wire details.

import {CAKE_CHART_WINDOW_SECONDS, cakeHistoryWindow} from "./cake_history_window.mjs";
import {CAKE_TIN_LEGEND_PAIRS, cakeTinIndexFor} from "./cake_tin_order.mjs";

export const CAKE_MATRIX_TIN_COUNT = CAKE_TIN_LEGEND_PAIRS.length;

function numberOrNull(value) {
    if (value === null || value === undefined) return null;
    const numeric = Number(value);
    return Number.isFinite(numeric) ? numeric : null;
}

function tinField(sample, wireIndex, field) {
    const tins = sample?.tins;
    if (!Array.isArray(tins) || !tins[wireIndex]) return null;
    return numberOrNull(tins[wireIndex][field]);
}

function aggregateField(sample, field) {
    if (!sample) return null;
    return numberOrNull(sample[field]);
}

/// Build `{down, up}` arrays for the 180-sample window. `up` is mirrored below
/// zero, matching the existing CAKE chart convention.
function series(samples, read, scale = 1) {
    const down = [];
    const up = [];
    for (const sample of samples) {
        const d = read(sample?.[0]);
        const u = read(sample?.[1]);
        down.push(d === null ? null : d * scale);
        up.push(u === null ? null : -u * scale);
    }
    return {down, up};
}

/**
 * The matrix model for one CakeWatcher message.
 *
 * `tins[labelIndex].series.{traffic,delay,backlog}` are per-tin; `shared` holds
 * the per-direction Queue Length/ECN/Drops series. Labels and colors live in
 * the UI layer (cake_tin_order/cake_tin_labels), not here.
 */
export function buildCakeMatrixModel(msg) {
    const samples = cakeHistoryWindow(msg, CAKE_CHART_WINDOW_SECONDS);
    const tins = CAKE_TIN_LEGEND_PAIRS.map((_pair, labelIndex) => {
        const wireIndex = cakeTinIndexFor(labelIndex);
        return {
            labelIndex,
            wireIndex,
            series: {
                traffic: series(samples, (sample) => tinField(sample, wireIndex, "sent_bytes"), 8),
                delay: series(samples, (sample) => tinField(sample, wireIndex, "base_delay_us")),
                backlog: series(samples, (sample) => tinField(sample, wireIndex, "backlog_bytes")),
            },
        };
    });

    return {
        windowSeconds: CAKE_CHART_WINDOW_SECONDS,
        sampleCount: samples.length,
        tins,
        shared: {
            queueLength: series(samples, (sample) => aggregateField(sample, "qlen")),
            marks: series(samples, (sample) => aggregateField(sample, "marks")),
            drops: series(samples, (sample) => aggregateField(sample, "drops")),
        },
    };
}
