// Reusable single-panel blocky time-series chart for LibreQoS.
//
// The Queue Dynamics tab proved the uPlot "held staircase" look (30s window,
// stepped paths, relative-seconds axis). This component packages that look as
// a drop-in for the older simple two-series charts (circuit throughput and
// retransmits first, other ECharts migrations later).
//
// One shared 60 fps ticker advances the visible window for every chart; charts
// outside the viewport or in an inactive tab are skipped, so a page with many
// device charts does not run one requestAnimationFrame loop per chart.
//
// translatable: false — "BlockySeriesChart: missing uPlot global" is a programmer diagnostic, never rendered
import {toNumber} from "../lq_js_common/helpers/scaling";
import {t} from "../i18n/index.js";
import {AXIS_FONT, formatAxisNumber, formatBps, getWaveformTheme, niceAxisMax} from "./uplot_common.mjs";
import {BLOCKY_SAMPLE_MS, buildSeriesData, pruneSamples, quantizeSampleTime} from "./blocky_window.mjs";

const TICK_MS = 16;
const MAX_SAMPLES = 120;

const activeCharts = new Set();
let tickerRaf = null;
let lastTick = 0;

function scheduleTicker() {
    if (tickerRaf !== null || activeCharts.size === 0) return;
    tickerRaf = window.requestAnimationFrame(tick);
}

function tick(timestamp) {
    tickerRaf = null;
    if (activeCharts.size === 0) return;
    if (timestamp - lastTick >= TICK_MS) {
        lastTick = timestamp;
        const now = Date.now();
        for (const chart of Array.from(activeCharts)) {
            if (!chart.dom.isConnected) {
                chart.dispose();
                continue;
            }
            if (chart.isVisible()) chart.render(now);
        }
    }
    scheduleTicker();
}

function registerChart(chart) {
    activeCharts.add(chart);
    scheduleTicker();
}

function unregisterChart(chart) {
    activeCharts.delete(chart);
}

function seriesColor(series, index) {
    if (series.color) return series.color;
    const paletteIndex = Number.isFinite(Number(series.colorIndex)) ? Number(series.colorIndex) : index;
    return window.graphPalette?.[paletteIndex] || (paletteIndex === 1 ? "#7cffb2" : "#4992ff");
}

export class BlockySeriesChart {
    /**
     * @param {object} options
     * @param {string} options.id DOM id of the chart container.
     * @param {string} options.title Chart title shown in the compact header.
     * @param {number} [options.windowSeconds=30] Visible time window.
     * @param {"bps"|"percent"|"number"} [options.unit="bps"] Value formatter.
     * @param {Array<{label: string, color?: string, colorIndex?: number}>} options.series
     */
    constructor(options) {
        this.id = options.id;
        this.title = options.title || "";
        this.windowSeconds = Number(options.windowSeconds) > 0 ? Number(options.windowSeconds) : 30;
        this.windowMs = this.windowSeconds * 1000;
        this.unit = options.unit || "bps";
        this.series = Array.isArray(options.series) ? options.series : [];
        this.dom = document.getElementById(this.id);
        if (!this.dom) {
            // translatable: false — "BlockySeriesChart: missing DOM element ' '" is a programmer diagnostic, never rendered
            throw new Error(`BlockySeriesChart: missing DOM element '${this.id}'`);
        }
        if (typeof uPlot === "undefined") {
            throw new Error("BlockySeriesChart: missing uPlot global");
        }

        this.dom.classList.remove("muted");
        this.dom.classList.add("lqos-blocky-chart");
        this.dom.replaceChildren();

        this.samples = [];
        this.lastSampleTs = null;
        this.lastData = null;
        this.hasSize = false;
        this.renderNow = Date.now();
        this.xRange = [this.renderNow - this.windowMs, this.renderNow];
        this.yRange = [-1, 1];
        this.intersecting = true;
        this.resizeRaf = null;
        this.stepped = uPlot.paths.stepped({align: 1});

        this.buildHeader();
        this.plotDom = document.createElement("div");
        this.plotDom.className = "lqos-blocky-plot";
        this.dom.appendChild(this.plotDom);

        this.theme = getWaveformTheme("down");
        this.seriesColors = this.series.map((series, index) => seriesColor(series, index));
        this.paintHeader();
        this.buildPlot();
        this.resize();
        this.observe();
        registerChart(this);
    }

    buildHeader() {
        this.headerDom = document.createElement("div");
        this.headerDom.className = "lqos-blocky-head";
        this.titleDom = document.createElement("span");
        this.titleDom.className = "lqos-blocky-title";
        this.titleDom.textContent = this.title;
        if (!this.title) this.titleDom.hidden = true;
        this.headerDom.appendChild(this.titleDom);
        this.legendDom = document.createElement("span");
        this.legendDom.className = "lqos-blocky-legend";
        this.headerDom.appendChild(this.legendDom);
        this.dom.appendChild(this.headerDom);
    }

    paintHeader() {
        this.legendDom.replaceChildren();
        this.series.forEach((series, index) => {
            const item = document.createElement("span");
            item.className = "lqos-blocky-legend-item";
            const dot = document.createElement("span");
            dot.className = "lqos-blocky-dot";
            dot.style.backgroundColor = this.seriesColors[index];
            const label = document.createElement("span");
            label.textContent = series.label || "";
            item.appendChild(dot);
            item.appendChild(label);
            this.legendDom.appendChild(item);
        });
    }

    observe() {
        if (typeof MutationObserver !== "undefined") {
            this.themeObserver = new MutationObserver(() => this.rebuild());
            this.themeObserver.observe(document.documentElement, {attributes: true, attributeFilter: ["data-bs-theme"]});
        }
        if (typeof ResizeObserver !== "undefined") {
            this.resizeObserver = new ResizeObserver(() => this.scheduleResize());
            this.resizeObserver.observe(this.dom);
        }
        if (typeof IntersectionObserver !== "undefined") {
            this.intersectionObserver = new IntersectionObserver((entries) => {
                for (const entry of entries) {
                    this.intersecting = entry.isIntersecting;
                }
                if (this.intersecting) {
                    this.resize();
                    this.render(Date.now());
                }
            });
            this.intersectionObserver.observe(this.dom);
        }
    }

    scheduleResize() {
        if (this.resizeRaf !== null) return;
        this.resizeRaf = window.requestAnimationFrame(() => {
            this.resizeRaf = null;
            this.resize();
        });
    }

    isVisible() {
        if (typeof document !== "undefined" && document.visibilityState === "hidden") return false;
        if (!this.dom.isConnected) return false;
        if (this.intersecting === false) return false;
        return this.hasSize === true;
    }

    formatValue(value) {
        const numeric = toNumber(value, 0);
        switch (this.unit) {
        case "percent":
            return `${Math.abs(numeric).toFixed(2)}%`;
        case "number":
            return formatAxisNumber(Math.abs(numeric));
        default:
            return formatBps(numeric);
        }
    }

    formatAxisValue(value) {
        const numeric = toNumber(value, 0);
        switch (this.unit) {
        case "percent":
            return `${Math.abs(numeric).toFixed(2)}%`;
        default:
            return formatAxisNumber(Math.abs(numeric));
        }
    }

    axisCommon(scale, side) {
        return {
            scale,
            side,
            stroke: this.theme.axisText,
            grid: {stroke: this.theme.splitLine, width: 1},
            ticks: {stroke: this.theme.axisText, width: 1},
            font: AXIS_FONT,
        };
    }

    topOptions(width, height) {
        return {
            width,
            height,
            padding: [6, 16, 15, 4],
            legend: {show: false},
            cursor: {show: true, x: true, y: false, points: {show: false}},
            scales: {
                x: {time: false, range: () => this.xRange},
                y: {range: () => this.yRange},
            },
            axes: [
                {
                    ...this.axisCommon("x", 2),
                    size: 15,
                    values: (_u, splits) => splits.map((v) => {
                        const secs = Math.max(0, Math.round((this.xRange[1] - v) / 1000));
                        return secs === 0 ? t("graph.axis.now") : `-${secs}s`;
                    }),
                },
                {
                    ...this.axisCommon("y", 3),
                    size: 56,
                    values: (_u, splits) => splits.map((v) => this.formatAxisValue(v)),
                },
            ],
            series: [
                {},
                ...this.series.map((series, index) => ({
                    label: series.label,
                    stroke: this.seriesColors[index],
                    width: 1.6,
                    points: {show: false},
                    paths: this.stepped,
                })),
            ],
            plugins: [this.makeTooltipPlugin()],
        };
    }

    makeTooltipPlugin() {
        let tip = null;
        const self = this;
        return {
            hooks: {
                init: (u) => {
                    tip = document.createElement("div");
                    tip.style.cssText = "position:absolute;pointer-events:none;z-index:10;display:none;"
                        + "background:var(--bs-body-bg, rgba(9,20,31,0.94));color:var(--bs-body-color, #d8e2f4);"
                        + "border:1px solid var(--bs-border-color, rgba(216,226,244,0.18));border-radius:6px;"
                        + "padding:6px 8px;font:11px/1.45 system-ui, sans-serif;white-space:nowrap;"
                        + "box-shadow:0 4px 14px rgba(0,0,0,0.35);";
                    u.over.appendChild(tip);
                },
                setCursor: (u) => {
                    if (!tip) return;
                    const idx = u.cursor.idx;
                    const data = self.lastData;
                    if (idx == null || !data || !data.xs || !Number.isFinite(data.xs[idx])) {
                        tip.style.display = "none";
                        return;
                    }
                    const when = data.xs[idx];
                    const secs = Math.max(0, Math.round((self.renderNow - when) / 1000));
                    let html = `<div style="font-weight:700;margin-bottom:3px;">${secs === 0 ? t("graph.axis.now") : `-${secs}s`}</div>`;
                    let anyValue = false;
                    self.series.forEach((series, index) => {
                        const value = data.series[index]?.[idx];
                        if (!Number.isFinite(value)) return;
                        anyValue = true;
                        html += `<div><span style="display:inline-block;width:9px;height:9px;border-radius:10px;margin-right:5px;background-color:${self.seriesColors[index]};"></span>${series.label}: <b>${self.formatValue(value)}</b></div>`;
                    });
                    if (!anyValue) {
                        tip.style.display = "none";
                        return;
                    }
                    tip.innerHTML = html;
                    tip.style.display = "block";
                    const w = u.over.clientWidth;
                    const left = u.cursor.left + 12 + tip.offsetWidth > w ? u.cursor.left - 12 - tip.offsetWidth : u.cursor.left + 12;
                    tip.style.left = `${Math.max(2, left)}px`;
                    tip.style.top = `${u.cursor.top + 12}px`;
                },
            },
        };
    }

    buildPlot() {
        const width = Math.max(160, this.plotDom.clientWidth || this.dom.clientWidth || 320);
        const height = Math.max(60, this.plotDom.clientHeight || 180);
        if (this.u) {
            this.u.destroy();
            this.u = null;
        }
        this.plotDom.replaceChildren();
        this.u = new uPlot(this.topOptions(width, height), this.buildPlotData(Date.now()), this.plotDom);
    }

    buildPlotData(now) {
        const data = buildSeriesData(this.samples, {
            now,
            windowMs: this.windowMs,
            seriesCount: this.series.length,
            staleMs: 3000,
        });
        this.lastData = data;
        return [data.xs, ...data.series];
    }

    recomputeYRange() {
        let maxDown = 0;
        let maxUp = 0;
        for (const sample of this.samples) {
            maxDown = Math.max(maxDown, Math.abs(toNumber(sample.values?.[0], 0)));
            maxUp = Math.max(maxUp, Math.abs(toNumber(sample.values?.[1], 0)));
        }
        const top = niceAxisMax(Math.max(maxDown, 1));
        const bottom = -niceAxisMax(Math.max(maxUp, 1));
        this.yRange = [bottom, top];
    }

    push(values, timestamp = Date.now()) {
        const ts = quantizeSampleTime(timestamp, this.lastSampleTs);
        this.lastSampleTs = ts;
        const normalized = this.series.map((_series, index) => toNumber(values?.[index], 0));
        this.samples.push({ts, values: normalized});
        this.samples = pruneSamples(this.samples, {
            now: ts,
            windowMs: this.windowMs,
            maxSamples: MAX_SAMPLES,
            sampleMs: BLOCKY_SAMPLE_MS,
        });
        this.recomputeYRange();
    }

    render(now = Date.now()) {
        if (!this.u) return;
        this.renderNow = now;
        this.xRange = [now - this.windowMs, now];
        this.u.setData(this.buildPlotData(now), true);
    }

    resize() {
        if (!this.u) return;
        const width = this.plotDom.clientWidth;
        const height = this.plotDom.clientHeight;
        if (width <= 0 || height <= 0) {
            this.hasSize = false;
            return;
        }
        this.hasSize = true;
        this.u.setSize({width, height});
    }

    rebuild() {
        this.theme = getWaveformTheme("down");
        this.seriesColors = this.series.map((series, index) => seriesColor(series, index));
        this.paintHeader();
        this.buildPlot();
        this.resize();
        if (this.isVisible()) this.render(Date.now());
    }

    dispose() {
        unregisterChart(this);
        if (this.themeObserver) this.themeObserver.disconnect();
        if (this.resizeObserver) this.resizeObserver.disconnect();
        if (this.intersectionObserver) this.intersectionObserver.disconnect();
        if (this.resizeRaf !== null) {
            window.cancelAnimationFrame(this.resizeRaf);
            this.resizeRaf = null;
        }
        if (this.u) {
            this.u.destroy();
            this.u = null;
        }
    }
}
