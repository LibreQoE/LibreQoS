import {LatencyHistogram, N_ITEMS} from "./latency_histogram";
import {t} from "../i18n/index.js";

export {N_ITEMS};

// translatable: false — "RTT" is the GLOSSARY §6 protocol token naming the measured axis, not a label
function rttHistogramMessages() {
    return {
        axisName: "RTT",
        yAxisName: t("graph.latency_histogram.percent_of_samples"),
        range: (start, end) => t("graph.rtt_histo.tooltip_rtt", {start, end}),
        samples: (samples) => t("graph.latency_histogram.tooltip_samples", {samples}),
        percentage: (percentage) => t("graph.latency_histogram.tooltip_percentage", {percentage}),
    };
}

export class RttHistogram extends LatencyHistogram {
    constructor(id) {
        super(id, rttHistogramMessages());
    }
}
