import {isColorBlindMode} from "./colorblind.js";
import {lerpColor, lerpGreenToRedViaOrange} from "./scaling.js";

// Viridis color scale interpolation (0..1)
function lerpViridis(t) {
    const stops = [
        [68, 1, 84],    // #440154
        [59, 82, 139],  // #3B528B
        [33, 145, 140], // #21918C
        [94, 201, 98],  // #5EC962
        [253, 231, 37], // #FDE725
    ];
    if (t <= 0) return "#440154";
    if (t >= 1) return "#FDE725";
    let idx = t * (stops.length - 1);
    let i = Math.floor(idx);
    let frac = idx - i;
    let c0 = stops[i], c1 = stops[i + 1];
    let r = Math.round(c0[0] + frac * (c1[0] - c0[0]));
    let g = Math.round(c0[1] + frac * (c1[1] - c0[1]));
    let b = Math.round(c0[2] + frac * (c1[2] - c0[2]));
    return "#" + ((1 << 24) + (r << 16) + (g << 8) + b).toString(16).slice(1);
}

// Color by retransmit percentage (0..10).
// Normal mode: green->red by lower is better.
// Color blind mode: viridis gradient (0..1) where higher moves toward yellow.
export function colorByRetransmitPct(pct0to10) {
    const p = Math.min(10, Math.max(0, pct0to10));
    if (isColorBlindMode()) {
        return lerpViridis(p / 10.0);
    } else {
        return lerpGreenToRedViaOrange(10 - p, 10);
    }
}

export function resolveRttThresholds(scale) {
    const defaults = { greenMs: 0, yellowMs: 100, redMs: 200 };

    // Back-compat: if a number is provided, treat it as a cap (red point).
    if (typeof scale === "number" && Number.isFinite(scale) && scale > 0) {
        const red = Math.round(scale);
        const yellow = Math.round(red / 2);
        return { greenMs: 0, yellowMs: yellow, redMs: red };
    }

    // Explicit thresholds object.
    const fromObj = (obj) => {
        if (!obj || typeof obj !== "object") return null;
        const g = Number(obj.greenMs ?? obj.green_ms ?? obj.green ?? defaults.greenMs);
        const y = Number(obj.yellowMs ?? obj.yellow_ms ?? obj.yellow ?? defaults.yellowMs);
        const r = Number(obj.redMs ?? obj.red_ms ?? obj.red ?? defaults.redMs);
        if (!Number.isFinite(g) || !Number.isFinite(y) || !Number.isFinite(r)) return null;
        return { greenMs: Math.max(0, Math.round(g)), yellowMs: Math.max(0, Math.round(y)), redMs: Math.max(0, Math.round(r)) };
    };

    const fromScale = fromObj(scale);
    const fromWindow = fromObj(window.rttThresholds || window.rtt_thresholds || window.config?.rtt_thresholds);
    const t = fromScale || fromWindow || defaults;

    // Normalize ordering.
    const greenMs = t.greenMs;
    const yellowMs = Math.max(t.yellowMs, greenMs);
    const redMs = Math.max(t.redMs, yellowMs, 1);
    return { greenMs, yellowMs, redMs };
}

function clamp01(x) {
    if (x <= 0) return 0;
    if (x >= 1) return 1;
    return x;
}

function semanticStops() {
    const isLight = typeof document !== "undefined"
        && document.documentElement.getAttribute("data-bs-theme") === "light";
    if (isLight) {
        return {
            green: [5, 150, 105],   // #059669
            teal: [13, 148, 136],   // #0d9488
            gold: [217, 119, 6],    // #d97706
            amber: [234, 88, 12],   // #ea580c
            red: [225, 29, 72],     // #e11d48
        };
    }
    return {
        green: [30, 242, 125],      // #1ef27d Cyberpunk Neon Green
        teal: [20, 201, 104],       // #14c968 Neon Emerald
        gold: [255, 214, 10],       // #ffd60a Cyberpunk Acid Gold
        amber: [255, 123, 0],       // #ff7b00 Neon Orange
        red: [255, 42, 109],        // #ff2a6d Hot Neon Magenta-Red
    };
}

function lerpCyberRamp(frac0to1, stops) {
    const f = clamp01(frac0to1);
    if (f < 0.35) {
        // Hold crisp luminous aqua across healthy range (avoids olive mud)
        return lerpColor(stops.green, stops.teal, f / 0.35);
    }
    if (f < 0.55) {
        return lerpColor(stops.teal, stops.gold, (f - 0.35) / 0.20);
    }
    if (f < 0.78) {
        return lerpColor(stops.gold, stops.amber, (f - 0.55) / 0.23);
    }
    return lerpColor(stops.amber, stops.red, (f - 0.78) / 0.22);
}

// Color by RTT ms using a 3-point ramp (aqua/orange/pink-red).
export function colorByRttMs(rttMs, scale = null) {
    const t = resolveRttThresholds(scale);
    const raw = Number(rttMs);
    const r = Number.isFinite(raw) ? raw : 0;

    // Clamp into [green..red] for continuous scales.
    const minV = t.greenMs;
    const maxV = t.redMs;
    const clamped = Math.min(maxV, Math.max(minV, r));
    const denom = Math.max(1, maxV - minV);
    const frac = (clamped - minV) / denom;

    if (isColorBlindMode()) {
        return lerpViridis(frac);
    }

    const stops = semanticStops();

    if (t.yellowMs <= t.greenMs) {
        const w = clamp01((clamped - t.yellowMs) / Math.max(1, t.redMs - t.yellowMs));
        return lerpColor(stops.amber, stops.red, w);
    }
    if (t.redMs <= t.yellowMs) {
        const w = clamp01((clamped - t.greenMs) / Math.max(1, t.yellowMs - t.greenMs));
        return lerpCyberRamp(w * 0.55, stops);
    }

    if (clamped <= t.yellowMs) {
        const w = clamp01((clamped - t.greenMs) / Math.max(1, t.yellowMs - t.greenMs));
        return lerpCyberRamp(w * 0.65, stops);
    }
    const w = clamp01((clamped - t.yellowMs) / Math.max(1, t.redMs - t.yellowMs));
    return lerpCyberRamp(0.65 + w * 0.35, stops);
}

// Color by QoQ score (0..100, higher is better).
export function colorByQoqScore(score0to100) {
    // Distinguish "no data" from a real 0 score (which is legitimately bad).
    if (score0to100 === null || score0to100 === undefined) {
        return "#8893a5";
    }
    const raw = Number(score0to100);
    if (!Number.isFinite(raw)) {
        return "#8893a5";
    }
    const s = Math.min(100, Math.max(0, raw));
    if (isColorBlindMode()) {
        return lerpViridis(s / 100.0);
    }
    return lerpCyberRamp(1.0 - (s / 100.0), semanticStops());
}
