// Queue Stats tin x metric matrix.
//
// Four tin rows (Bulk / Best Effort / RT Video / Voice) across the three
// per-tin metrics (Traffic, Delay p99, Backlog), plus a fixed shared strip for
// the per-direction Queue Length / ECN / Drops metrics. Each cell is a small
// 2D canvas line chart with its own y-scale; the cells share the 3-minute x
// domain and one custom crosshair. Clicking a cell opens an in-tab detail chart
// (the one uPlot instance in this component).
//
// The cells deliberately do not use uPlot each: 15 uPlot constructors on first
// open block the main thread long enough to stutter the rest of the page.
//
// v3 is bridge/DPDK only, so the shared strip is always per-direction.

import {t} from "../i18n/index.js";
import {
    formatCakeBitsPerSecond,
    formatCakeBytes,
    formatCakeMillisecondsFromUs,
    formatCakePackets,
} from "./cake_history.js";
import {CAKE_TIN_LEGEND_PAIRS} from "./cake_tin_order.mjs";
import {cakeTinLabel} from "./cake_tin_labels.mjs";
import {buildCakeMatrixModel} from "./cake_matrix_model.mjs";
import {AXIS_FONT, getWaveformTheme, niceAxisMax} from "./uplot_common.mjs";

// translatable: false — "- m s" "tin- -" "Escape" — relative-time unit concatenation, a DOM key, and a keyboard key, not UI labels
const TIN_METRICS = [
    {id: "traffic", labelKey: "graph.cake.traffic", unitKey: "graph.axis.bits_per_second", format: formatCakeBitsPerSecond},
    {id: "delay", labelKey: "graph.cake.delay_p99", unitKey: "graph.axis.milliseconds", format: formatCakeMillisecondsFromUs},
    {id: "backlog", labelKey: "graph.cake.backlog", unitKey: "graph.axis.bytes", format: formatCakeBytes},
];

const SHARED_METRICS = [
    {id: "queueLength", labelKey: "graph.cake.queue_length", unitKey: "graph.axis.packets", format: formatCakePackets},
    {id: "marks", labelKey: "graph.cake.ecn_marks", unitKey: "graph.axis.packets_per_sample", format: formatCakePackets},
    {id: "drops", labelKey: "graph.cake.shaper_drops", unitKey: "graph.axis.packets_per_sample", format: formatCakePackets},
];

function div(className, parent = null) {
    const el = document.createElement("div");
    if (className) el.className = className;
    if (parent) parent.appendChild(el);
    return el;
}

function lastFinite(values) {
    for (let i = values.length - 1; i >= 0; i -= 1) {
        if (Number.isFinite(values[i])) return values[i];
    }
    return null;
}

function peakAbs(values) {
    let peak = 0;
    for (const value of values) {
        if (Number.isFinite(value)) peak = Math.max(peak, Math.abs(value));
    }
    return peak;
}

function relativeTime(index, lastIndex) {
    if (index >= lastIndex) return t("graph.axis.now");
    const secs = lastIndex - index + 1;
    if (secs < 60) return `-${secs}s`;
    const minutes = Math.floor(secs / 60);
    const remainder = secs % 60;
    return remainder === 0 ? `-${minutes}m` : `-${minutes}m${remainder}s`;
}

export class CakeTinMatrix {
    constructor(id) {
        this.id = id;
        this.root = document.getElementById(id);
        if (!this.root) {
            // translatable: false — "CakeTinMatrix: missing DOM element ' '" is a programmer diagnostic, never rendered
            throw new Error(`CakeTinMatrix: missing DOM element '${id}'`);
        }
        if (typeof uPlot === "undefined") {
            // translatable: false — "CakeTinMatrix: missing uPlot global" is a programmer diagnostic, never rendered
            throw new Error("CakeTinMatrix: missing uPlot global");
        }
        this.root.classList.add("lqos-cake-matrix-root");
        this.root.replaceChildren();
        this.xs = Array.from({length: 180}, (_value, index) => index);
        this.lastIndex = this.xs.length - 1;
        this.cells = new Map();
        this.activeCell = null;
        this.pointer = {x: 0, y: 0};
        this.selected = null;
        this.model = buildCakeMatrixModel(null);
        this.hasData = false;
        this.theme = getWaveformTheme("down");
        this.resizeRaf = null;

        this.build();
        this.observe();
        this.update(null);
    }

    seriesColor(tinIndex) {
        return window.graphPalette?.[tinIndex] || (tinIndex === 1 ? "#7cffb2" : tinIndex === 2 ? "#fddd60" : tinIndex === 3 ? "#ff6e76" : "#4992ff");
    }

    sharedColor(direction) {
        return window.graphPalette?.[direction === "up" ? 1 : 0] || (direction === "up" ? "#7cffb2" : "#4992ff");
    }

    build() {
        this.tooltipDom = div("lqos-cake-tooltip", this.root);
        this.tooltipDom.hidden = true;

        const grid = div("lqos-cake-matrix-grid", this.root);
        TIN_METRICS.forEach((metric) => {
            const panel = div("lqos-cake-metric-panel", grid);
            const head = div("lqos-cake-metric-head", panel);
            const title = document.createElement("span");
            title.textContent = t(metric.labelKey);
            const unit = document.createElement("span");
            unit.className = "lqos-cake-metric-unit";
            unit.textContent = t(metric.unitKey);
            head.appendChild(title);
            head.appendChild(unit);

            const rows = div("lqos-cake-metric-rows", panel);
            CAKE_TIN_LEGEND_PAIRS.forEach((pair, tinIndex) => {
                const row = div("lqos-cake-tin-row", rows);
                const label = div("lqos-cake-tin-label", row);
                const dot = document.createElement("span");
                dot.className = "lqos-cake-tin-dot";
                dot.style.backgroundColor = this.seriesColor(tinIndex);
                const text = document.createElement("span");
                text.textContent = cakeTinLabel(pair.down);
                label.appendChild(dot);
                label.appendChild(text);

                const cell = this.makeCell({
                    key: `tin-${tinIndex}-${metric.id}`,
                    metric,
                    tinIndex,
                    color: this.seriesColor(tinIndex),
                    parent: row,
                });
                this.cells.set(cell.key, cell);
            });
            const axis = div("lqos-cake-axis", panel);
            ["-3m", "-2m", "-1m", t("graph.axis.now")].forEach((label) => {
                const span = document.createElement("span");
                span.textContent = label;
                axis.appendChild(span);
            });
        });

        const shared = div("lqos-cake-shared", this.root);
        const sharedHead = div("lqos-cake-shared-head", shared);
        sharedHead.textContent = t("graph.cake.shared_direction");
        const sharedGrid = div("lqos-cake-shared-grid", shared);
        SHARED_METRICS.forEach((metric) => {
            const panel = div("lqos-cake-shared-panel", sharedGrid);
            const head = div("lqos-cake-metric-head", panel);
            const title = document.createElement("span");
            title.textContent = t(metric.labelKey);
            const unit = document.createElement("span");
            unit.className = "lqos-cake-metric-unit";
            unit.textContent = t(metric.unitKey);
            head.appendChild(title);
            head.appendChild(unit);

            const cell = this.makeCell({
                key: `shared-${metric.id}`,
                metric,
                shared: true,
                color: this.sharedColor("down"),
                parent: panel,
            });
            this.cells.set(cell.key, cell);

            const axis = div("lqos-cake-axis", panel);
            ["-3m", "-2m", "-1m", t("graph.axis.now")].forEach((label) => {
                const span = document.createElement("span");
                span.textContent = label;
                axis.appendChild(span);
            });
        });

        this.detail = div("lqos-cake-detail", this.root);
        this.detail.hidden = true;
        const detailHead = div("lqos-cake-detail-head", this.detail);
        const detailTitle = div("lqos-cake-detail-title", detailHead);
        this.detailTitleDom = document.createElement("span");
        this.detailSubtitleDom = document.createElement("span");
        this.detailSubtitleDom.className = "lqos-cake-detail-subtitle";
        detailTitle.appendChild(this.detailTitleDom);
        detailTitle.appendChild(this.detailSubtitleDom);
        const back = document.createElement("button");
        back.type = "button";
        back.className = "btn btn-sm btn-outline-secondary";
        back.textContent = t("graph.cake.back_to_matrix");
        back.addEventListener("click", () => this.closeDetail());
        detailHead.appendChild(back);
        this.detailLegend = div("lqos-cake-detail-legend", detailHead);
        const downLegend = document.createElement("span");
        downLegend.className = "lqos-cake-legend-item";
        const downDot = document.createElement("span");
        downDot.className = "lqos-cake-legend-dot";
        downDot.style.backgroundColor = this.sharedColor("down");
        downLegend.appendChild(downDot);
        downLegend.appendChild(document.createTextNode(t("common.table.download")));
        const upLegend = document.createElement("span");
        upLegend.className = "lqos-cake-legend-item";
        const upDot = document.createElement("span");
        upDot.className = "lqos-cake-legend-dot is-dashed";
        upDot.style.backgroundColor = this.sharedColor("up");
        upLegend.appendChild(upDot);
        upLegend.appendChild(document.createTextNode(t("common.table.upload")));
        this.detailLegend.appendChild(downLegend);
        this.detailLegend.appendChild(upLegend);
        this.detailPlotDom = div("lqos-cake-detail-plot", this.detail);

        this.root.addEventListener("mouseleave", () => this.hideCrosshair());
        this.escHandler = (event) => {
            if (event.key === "Escape" && this.selected) this.closeDetail();
        };
        document.addEventListener("keydown", this.escHandler);
    }

    makeCell({key, metric, tinIndex = null, shared = false, color, parent}) {
        const cellDom = div(shared ? "lqos-cake-shared-cell" : "lqos-cake-cell", parent);
        const plotDom = div("lqos-cake-cell-plot", cellDom);
        const canvas = document.createElement("canvas");
        canvas.className = "lqos-cake-cell-canvas";
        plotDom.appendChild(canvas);
        const crosshair = div("lqos-cake-cell-crosshair", plotDom);
        crosshair.hidden = true;
        const valueDom = div("lqos-cake-cell-value", cellDom);
        const empty = new Array(this.xs.length).fill(null);
        const cell = {
            key,
            metric,
            tinIndex,
            shared,
            color,
            upColor: shared ? this.sharedColor("up") : color,
            dom: cellDom,
            plotDom,
            canvas,
            crosshair,
            valueDom,
            data: {down: empty.slice(), up: empty.slice()},
            yRange: [-1, 1],
        };
        valueDom.textContent = t("graph.cake.no_samples");
        cellDom.addEventListener("mousemove", (event) => this.handlePointer(cell, event));
        cellDom.addEventListener("mouseenter", () => {
            this.activeCell = cell;
        });
        cellDom.addEventListener("click", (event) => {
            event.stopPropagation();
            this.toggleDetail(cell);
        });
        return cell;
    }

    handlePointer(cell, event) {
        const plotRect = cell.plotDom.getBoundingClientRect();
        if (plotRect.width <= 0) return;
        const localX = Math.max(0, Math.min(plotRect.width, event.clientX - plotRect.left));
        const idx = Math.round((localX / plotRect.width) * this.lastIndex);
        const rootRect = this.root.getBoundingClientRect();
        this.activeCell = cell;
        this.pointer = {x: event.clientX - rootRect.left, y: event.clientY - rootRect.top};
        this.showCrosshair(idx);
        this.showTooltip(cell, idx);
    }

    showCrosshair(idx) {
        this.cells.forEach((cell) => {
            const width = cell.plotDom.clientWidth;
            if (width <= 0) return;
            const plotW = Math.max(1, width - 4);
            cell.crosshair.style.left = `${2 + (idx / Math.max(1, this.lastIndex)) * plotW}px`;
            cell.crosshair.style.backgroundColor = this.theme.axisText;
            cell.crosshair.hidden = false;
        });
    }

    hideCrosshair() {
        this.cells.forEach((cell) => {
            cell.crosshair.hidden = true;
        });
        this.activeCell = null;
        this.hideTooltip();
    }

    setSeries(cell) {
        let series = {down: [], up: []};
        if (this.hasData) {
            if (cell.shared) {
                series = this.model.shared[cell.metric.id] || series;
            } else {
                series = this.model.tins[cell.tinIndex]?.series[cell.metric.id] || series;
            }
        }
        cell.data = series;
        const maxDown = series.down.length ? Math.max(0, ...series.down.filter(Number.isFinite)) : 0;
        const maxUp = series.up.length ? Math.max(0, ...series.up.filter(Number.isFinite)) : 0;
        cell.yRange = [-niceAxisMax(Math.max(maxUp, 1)), niceAxisMax(Math.max(maxDown, 1))];

        if (!this.hasData || (series.down.length === 0 && series.up.length === 0)) {
            cell.valueDom.textContent = t("graph.cake.no_samples");
            return;
        }
        const currentDown = lastFinite(series.down);
        const currentUp = lastFinite(series.up);
        const peak = Math.max(peakAbs(series.down), peakAbs(series.up));
        if (currentDown === null && currentUp === null && peak === 0) {
            cell.valueDom.textContent = t("graph.cake.no_samples");
            return;
        }
        const downText = currentDown === null ? "-" : cell.metric.format(currentDown);
        const upText = currentUp === null ? "-" : cell.metric.format(Math.abs(currentUp));
        cell.valueDom.textContent = `${t("graph.cake.cell_now", {value: `${downText} / ${upText}`})} · ${t("graph.cake.cell_peak", {value: cell.metric.format(peak)})}`;
    }

    drawSeries(ctx, values, y, x, color, dash) {
        if (!values || values.length === 0) return;
        ctx.save();
        ctx.strokeStyle = color;
        ctx.lineWidth = 1.4;
        ctx.setLineDash(dash || []);
        ctx.beginPath();
        let open = false;
        for (let i = 0; i < values.length; i += 1) {
            const value = values[i];
            if (!Number.isFinite(value)) {
                open = false;
                continue;
            }
            const px = x(i);
            const py = y(value);
            if (!open) {
                ctx.moveTo(px, py);
                open = true;
            } else {
                ctx.lineTo(px, py);
            }
        }
        ctx.stroke();
        ctx.restore();
    }

    drawCell(cell) {
        const width = cell.plotDom.clientWidth;
        const height = cell.plotDom.clientHeight;
        if (width <= 0 || height <= 0) return;
        const dpr = window.devicePixelRatio || 1;
        if (cell.canvas.width !== Math.round(width * dpr) || cell.canvas.height !== Math.round(height * dpr)) {
            cell.canvas.width = Math.round(width * dpr);
            cell.canvas.height = Math.round(height * dpr);
            cell.canvas.style.width = `${width}px`;
            cell.canvas.style.height = `${height}px`;
        }
        const ctx = cell.canvas.getContext("2d");
        if (!ctx) return;
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        ctx.clearRect(0, 0, width, height);
        const pad = 2;
        const plotW = Math.max(1, width - pad * 2);
        const plotH = Math.max(1, height - pad * 2);
        const [bottom, top] = cell.yRange;
        const span = Math.max(1e-9, top - bottom);
        const y = (value) => pad + ((top - value) / span) * plotH;
        const x = (index) => pad + (index / Math.max(1, this.lastIndex)) * plotW;

        const zeroY = y(0);
        if (zeroY >= pad && zeroY <= pad + plotH) {
            ctx.save();
            ctx.strokeStyle = this.theme.axisLine;
            ctx.lineWidth = 1;
            ctx.beginPath();
            ctx.moveTo(pad, zeroY);
            ctx.lineTo(pad + plotW, zeroY);
            ctx.stroke();
            ctx.restore();
        }
        this.drawSeries(ctx, cell.data.down, y, x, cell.color, null);
        this.drawSeries(ctx, cell.data.up, y, x, cell.upColor, [3, 3]);
    }

    drawAll() {
        this.cells.forEach((cell) => this.drawCell(cell));
    }

    update(msg) {
        this.model = buildCakeMatrixModel(msg);
        this.hasData = Boolean(msg && Array.isArray(msg.history) && msg.history.length > 0);
        this.cells.forEach((cell) => this.setSeries(cell));
        this.drawAll();
        if (this.selected) this.renderDetail();
        if (this.activeCell) this.hideTooltip();
    }

    showTooltip(cell, idx) {
        const time = relativeTime(idx, this.lastIndex);
        const metricLabel = t(cell.metric.labelKey);
        let html = `<div class="lqos-cake-tooltip-head">${time} · ${metricLabel}</div>`;
        if (cell.shared) {
            const series = this.model.shared[cell.metric.id] || {down: [], up: []};
            const down = series.down[idx];
            const up = series.up[idx];
            if (Number.isFinite(down)) {
                html += `<div class="lqos-cake-tooltip-row"><span class="lqos-cake-tooltip-dot" style="background:${this.sharedColor("down")}"></span>${t("common.table.download")}: <b>${cell.metric.format(down)}</b></div>`;
            }
            if (Number.isFinite(up)) {
                html += `<div class="lqos-cake-tooltip-row"><span class="lqos-cake-tooltip-dot is-dashed" style="background:${this.sharedColor("up")}"></span>${t("common.table.upload")}: <b>${cell.metric.format(Math.abs(up))}</b></div>`;
            }
        } else {
            CAKE_TIN_LEGEND_PAIRS.forEach((pair, tinIndex) => {
                const series = this.model.tins[tinIndex]?.series[cell.metric.id];
                if (!series) return;
                const down = series.down[idx];
                const up = series.up[idx];
                if (!Number.isFinite(down) && !Number.isFinite(up)) return;
                const downText = Number.isFinite(down) ? cell.metric.format(down) : "-";
                const upText = Number.isFinite(up) ? cell.metric.format(Math.abs(up)) : "-";
                html += `<div class="lqos-cake-tooltip-row"><span class="lqos-cake-tooltip-dot" style="background:${this.seriesColor(tinIndex)}"></span><b>${cakeTinLabel(pair.down)}</b> <span>${t("common.table.download")} ${downText} · ${t("common.table.upload")} ${upText}</span></div>`;
            });
        }
        this.tooltipDom.innerHTML = html;
        this.tooltipDom.hidden = false;
        let left = this.pointer.x + 12;
        const top = this.pointer.y + 12;
        const maxLeft = this.root.clientWidth - this.tooltipDom.offsetWidth - 8;
        left = Math.max(4, Math.min(left, maxLeft));
        this.tooltipDom.style.left = `${left}px`;
        this.tooltipDom.style.top = `${Math.max(4, top)}px`;
    }

    hideTooltip() {
        if (this.tooltipDom) this.tooltipDom.hidden = true;
    }

    toggleDetail(cell) {
        if (this.selected && this.selected.key === cell.key) {
            this.closeDetail();
            return;
        }
        this.selected = cell;
        this.detail.hidden = false;
        this.renderDetail();
        this.detail.scrollIntoView({block: "nearest"});
    }

    detailOptions(cell, width, height) {
        return {
            width,
            height,
            padding: [8, 12, 24, 46],
            legend: {show: false},
            cursor: {show: true, x: true, y: false, points: {show: false}},
            scales: {
                x: {time: false, range: [0, this.lastIndex]},
                y: {range: () => cell.yRange},
            },
            axes: [
                {
                    stroke: this.theme.axisText,
                    grid: {show: false},
                    ticks: {stroke: this.theme.axisText, width: 1},
                    font: AXIS_FONT,
                    size: 20,
                    splits: () => [0, 60, 120, this.lastIndex],
                    values: (_u, splits) => splits.map((v) => relativeTime(Math.round(v), this.lastIndex)),
                },
                {
                    stroke: this.theme.axisText,
                    grid: {stroke: this.theme.splitLine, width: 1},
                    ticks: {stroke: this.theme.axisText, width: 1},
                    font: AXIS_FONT,
                    size: 52,
                    values: (_u, splits) => splits.map((v) => cell.metric.format(Math.abs(v))),
                },
            ],
            series: [
                {},
                {stroke: cell.color, width: 1.6, points: {show: false}},
                {stroke: cell.upColor, width: 1.6, dash: [4, 3], points: {show: false}},
            ],
            plugins: [this.zeroLinePlugin()],
        };
    }

    zeroLinePlugin() {
        return {
            hooks: {
                drawClear: (u) => {
                    const y = u.valToPos(0, "y", true);
                    if (!Number.isFinite(y)) return;
                    const {ctx, bbox} = u;
                    ctx.save();
                    ctx.strokeStyle = this.theme.axisLine;
                    ctx.lineWidth = 1;
                    ctx.beginPath();
                    ctx.moveTo(bbox.left, y);
                    ctx.lineTo(bbox.left + bbox.width, y);
                    ctx.stroke();
                    ctx.restore();
                },
            },
        };
    }

    renderDetail() {
        const cell = this.selected;
        if (!cell) return;
        const width = Math.max(320, this.detailPlotDom.clientWidth || this.root.clientWidth - 24);
        const height = Math.max(180, this.detailPlotDom.clientHeight || 260);
        if (this.detailU) {
            this.detailU.destroy();
            this.detailU = null;
        }
        this.detailPlotDom.replaceChildren();
        this.detailTitleDom.textContent = cell.shared
            ? t(cell.metric.labelKey)
            : `${cakeTinLabel(CAKE_TIN_LEGEND_PAIRS[cell.tinIndex].down)} · ${t(cell.metric.labelKey)}`;
        this.detailSubtitleDom.textContent = t(cell.metric.unitKey);
        this.paintDetailLegend(cell);
        this.detailU = new uPlot(
            this.detailOptions(cell, width, height),
            [this.xs, cell.data.down, cell.data.up],
            this.detailPlotDom,
        );
    }

    paintDetailLegend(cell = this.selected) {
        if (!this.detailLegend) return;
        const dots = this.detailLegend.querySelectorAll(".lqos-cake-legend-dot");
        if (dots.length < 2) return;
        const down = cell?.shared ? this.sharedColor("down") : (cell?.color || this.sharedColor("down"));
        const up = cell?.shared ? this.sharedColor("up") : (cell?.upColor || this.sharedColor("up"));
        dots[0].style.backgroundColor = down;
        dots[1].style.backgroundColor = up;
    }

    closeDetail() {
        if (this.detailU) {
            this.detailU.destroy();
            this.detailU = null;
        }
        this.detailPlotDom?.replaceChildren();
        this.detail.hidden = true;
        this.selected = null;
    }

    observe() {
        if (typeof MutationObserver !== "undefined") {
            this.themeObserver = new MutationObserver(() => this.rebuildTheme());
            this.themeObserver.observe(document.documentElement, {attributes: true, attributeFilter: ["data-bs-theme"]});
        }
        if (typeof ResizeObserver !== "undefined") {
            this.resizeObserver = new ResizeObserver(() => this.scheduleResize());
            this.resizeObserver.observe(this.root);
        }
        this.windowResize = () => this.scheduleResize();
        window.addEventListener("resize", this.windowResize);
    }

    scheduleResize() {
        if (this.resizeRaf !== null) return;
        this.resizeRaf = window.requestAnimationFrame(() => {
            this.resizeRaf = null;
            this.resize();
        });
    }

    resize() {
        this.drawAll();
        if (this.detailU && this.selected) {
            const width = this.detailPlotDom.clientWidth;
            const height = this.detailPlotDom.clientHeight;
            if (width > 0 && height > 0) this.detailU.setSize({width, height});
        }
    }

    pause() {
        // Cells are static canvases; there is no per-frame builder to pause.
    }

    resume() {
        this.resize();
    }

    rebuildTheme() {
        this.theme = getWaveformTheme("down");
        this.cells.forEach((cell) => {
            cell.color = cell.shared ? this.sharedColor("down") : this.seriesColor(cell.tinIndex);
            cell.upColor = cell.shared ? this.sharedColor("up") : cell.color;
            cell.crosshair.style.backgroundColor = this.theme.axisText;
            this.drawCell(cell);
        });
        this.root.querySelectorAll(".lqos-cake-metric-panel").forEach((panel) => {
            panel.querySelectorAll(".lqos-cake-tin-dot").forEach((dot, index) => {
                dot.style.backgroundColor = this.seriesColor(index);
            });
        });
        if (this.selected) this.renderDetail();
    }

    destroy() {
        if (this.themeObserver) this.themeObserver.disconnect();
        if (this.resizeObserver) this.resizeObserver.disconnect();
        if (this.windowResize) window.removeEventListener("resize", this.windowResize);
        if (this.escHandler) document.removeEventListener("keydown", this.escHandler);
        if (this.resizeRaf !== null) window.cancelAnimationFrame(this.resizeRaf);
        if (this.detailU) this.detailU.destroy();
        this.detailU = null;
        this.cells.clear();
    }
}
