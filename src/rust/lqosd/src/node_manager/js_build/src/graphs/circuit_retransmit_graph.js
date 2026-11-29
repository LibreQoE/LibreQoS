import {t} from "../i18n/index.js";
import {BlockySeriesChart} from "./blocky_series_chart";

/// Circuit TCP retransmits: 30s of stepped percentage samples, download above
/// zero and upload mirrored below zero. Values arrive as percentages; the
/// chart's tooltip/axis formats with abs().
export class CircuitRetransmitGraph {
    constructor(id, title) {
        this.id = id;
        this.plot = new BlockySeriesChart({
            id,
            title,
            windowSeconds: 30,
            unit: "percent",
            series: [
                {label: t("graph.series.download"), colorIndex: 0},
                {label: t("graph.series.upload"), colorIndex: 1},
            ],
        });
        this.dom = this.plot.dom;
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
