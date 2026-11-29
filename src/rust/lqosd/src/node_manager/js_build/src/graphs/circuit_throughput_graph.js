import {t} from "../i18n/index.js";
import {BlockySeriesChart} from "./blocky_series_chart";

/// Circuit throughput: 30s of stepped (held) samples, download above zero and
/// upload mirrored below zero (the historical orientation). The shared
/// BlockySeriesChart owns the axis, tooltip, theme and 5 Hz window ticker.
export class CircuitTotalGraph {
    constructor(id, title) {
        this.id = id;
        this.plot = new BlockySeriesChart({
            id,
            title,
            windowSeconds: 30,
            unit: "bps",
            series: [
                {label: t("graph.series.download"), colorIndex: 0},
                {label: t("graph.series.upload"), colorIndex: 1},
            ],
        });
        this.dom = this.plot.dom;
        // `resizeGraphIfVisible()` in circuit.js speaks the ECharts surface.
        this.chart = {
            resize: () => this.plot.resize(),
            getDom: () => this.plot.dom,
        };
    }

    update(download, upload) {
        this.plot.push([download, -Math.abs(upload)]);
    }

    resize() {
        this.plot.resize();
    }

    onThemeChange() {
        // BlockySeriesChart watches data-bs-theme itself.
    }

    dispose() {
        this.plot.dispose();
    }
}
