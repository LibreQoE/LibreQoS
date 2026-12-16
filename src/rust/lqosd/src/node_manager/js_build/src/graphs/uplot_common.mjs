// Shared uPlot styling primitives for the LibreQoS step/blocky charts.
//
// Extracted from `queuing_activity_uplot.js` (74t212/74t.47 lineage) so the
// Queue Dynamics waveform and the circuit throughput/retransmit charts can
// share one palette, axis style and "nice" y-scale. The charts stay separate;
// only the pieces that must look identical live here.

import {scaleNumber, toNumber} from "../lq_js_common/helpers/scaling.js";

// translatable: false — "11px InterVar, -apple-system, BlinkMacSystemFont, sans-serif" is the axis font stack, not a label
export const AXIS_FONT = "11px InterVar, -apple-system, BlinkMacSystemFont, sans-serif";

export function formatBps(value) {
    return `${scaleNumber(Math.abs(toNumber(value, 0)), 1)}bps`;
}

export function hexToRgba(hex, alpha) {
    if (typeof hex !== "string" || !hex.startsWith("#")) return hex;
    const n = hex.length === 4 ? `#${hex[1]}${hex[1]}${hex[2]}${hex[2]}${hex[3]}${hex[3]}` : hex;
    const r = parseInt(n.slice(1, 3), 16);
    const g = parseInt(n.slice(3, 5), 16);
    const b = parseInt(n.slice(5, 7), 16);
    // translatable: false — "rgba( , , , )" is the CSS colour function the channel triple builds
    return `rgba(${r}, ${g}, ${b}, ${alpha})`;
}

export function throughputPaletteColor(direction, fallback) {
    const idx = direction === "up" ? 1 : 0;
    return window.graphPalette?.[idx] || fallback;
}

/// The dark/light axis, grid and band colours used by the waveform charts.
/// `direction` only changes the throughput accent; axis/grid colours are shared.
export function getWaveformTheme(direction = "down") {
    const isDark = document.documentElement.getAttribute("data-bs-theme") !== "light";
    const throughputColor = throughputPaletteColor(direction, direction === "up" ? "#32d3bd" : "#4992ff");
    if (isDark) {
        // translatable: false — "rgba(216, 226, 244, 0.62)" "rgba(216, 226, 244, 0.28)" "rgba(216, 226, 244, 0.045)" "rgba(9, 20, 31, 0.03)" "rgba(255, 255, 255, 0.32)" "rgba(42, 168, 108, 0.08)" "rgba(228, 154, 44, 0.07)" "rgba(225, 84, 84, 0.08)" — the dark waveform axis, ceiling and RTT band colours, not labels
        return {
            axisText: "rgba(216, 226, 244, 0.62)",
            axisLine: "rgba(216, 226, 244, 0.28)",
            splitLine: "rgba(216, 226, 244, 0.045)",
            enqueuedLine: throughputColor,
            throughputLine: throughputColor,
            throughputAreaTop: hexToRgba(throughputColor, 0.36),
            throughputAreaBottom: "rgba(9, 20, 31, 0.03)",
            rttLine: "#b7a5ff",
            ceilingInactive: "rgba(255, 255, 255, 0.32)",
            peerReservedLine: "#e25c5c",
            rttBandGood: "rgba(42, 168, 108, 0.08)",
            rttBandWarn: "rgba(228, 154, 44, 0.07)",
            rttBandBad: "rgba(225, 84, 84, 0.08)",
        };
    }
    // translatable: false — "rgba(54, 67, 86, 0.72)" "rgba(77, 94, 118, 0.28)" "rgba(77, 94, 118, 0.08)" "rgba(255, 255, 255, 0.02)" "rgba(110, 120, 134, 0.34)" "rgba(46, 163, 111, 0.06)" "rgba(214, 148, 40, 0.06)" "rgba(196, 82, 82, 0.06)" — the light waveform axis, ceiling and RTT band colours, not labels
    return {
        axisText: "rgba(54, 67, 86, 0.72)",
        axisLine: "rgba(77, 94, 118, 0.28)",
        splitLine: "rgba(77, 94, 118, 0.08)",
        enqueuedLine: throughputColor,
        throughputLine: throughputColor,
        throughputAreaTop: hexToRgba(throughputColor, 0.24),
        throughputAreaBottom: "rgba(255, 255, 255, 0.02)",
        rttLine: "#6f63cf",
        ceilingInactive: "rgba(110, 120, 134, 0.34)",
        peerReservedLine: "#c44545",
        rttBandGood: "rgba(46, 163, 111, 0.06)",
        rttBandWarn: "rgba(214, 148, 40, 0.06)",
        rttBandBad: "rgba(196, 82, 82, 0.06)",
    };
}

/// A stable "nice" axis max (1/1.25/1.5/2/2.5/3/4/5/6/8 x 10^k).
export function niceAxisMax(max) {
    if (!Number.isFinite(max) || max <= 0) return 1;
    const target = max * 1.05;
    const mag = Math.pow(10, Math.floor(Math.log10(target)));
    const n = target / mag;
    const step = n <= 1 ? 1 : n <= 1.25 ? 1.25 : n <= 1.5 ? 1.5 : n <= 2 ? 2 : n <= 2.5 ? 2.5 : n <= 3 ? 3 : n <= 4 ? 4 : n <= 5 ? 5 : n <= 6 ? 6 : n <= 8 ? 8 : 10;
    return step * mag;
}

export function formatAxisNumber(value) {
    if (!Number.isFinite(value)) return "";
    const abs = Math.abs(value);
    if (abs >= 1e9) return (value / 1e9).toFixed(1) + "G";
    if (abs >= 1e6) return (value / 1e6).toFixed(1) + "M";
    if (abs >= 1e3) return (value / 1e3).toFixed(1) + "K";
    return value.toFixed(0);
}
