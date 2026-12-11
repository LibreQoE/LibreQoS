import {LatencyHistogram} from "./latency_histogram";
import {t} from "../i18n/index.js";

// translatable: false — "DNS" is the GLOSSARY §6 protocol token naming the measured axis, not a label
function dnsHistogramMessages() {
    return {
        axisName: "DNS",
        yAxisName: t("graph.latency_histogram.percent_of_samples"),
        range: (start, end) => t("graph.dns_histo.tooltip_latency", {start, end}),
        samples: (samples) => t("graph.latency_histogram.tooltip_samples", {samples}),
        percentage: (percentage) => t("graph.latency_histogram.tooltip_percentage", {percentage}),
    };
}

export class DnsHistogram extends LatencyHistogram {
    constructor(id, options = {}) {
        super(id, dnsHistogramMessages(), options);
    }
}
