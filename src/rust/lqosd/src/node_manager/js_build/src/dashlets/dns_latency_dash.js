import {DnsHistogram} from "../graphs/dns_histo";
import {BaseDashlet} from "../lq_js_common/dashboard/base_dashlet";
import {t} from "../i18n/index.js";

// translatable: false — "DnsSummary" is the websocket event name this dashlet filters on, not a label

export class DnsLatencyDash extends BaseDashlet {
    constructor(slot) {
        super(slot);
    }

    title() {
        return t("dashlet.name.dns_latency_histogram");
    }

    tooltip() {
        return `<h5>${this.title()}</h5><p>${t("dashlet.dns_histo.tooltip")}</p>`;
    }

    subscribeTo() {
        return [ "DnsSummary" ];
    }

    buildContainer() {
        let base = super.buildContainer();
        base.appendChild(this.graphDiv());
        return base;
    }

    setup() {
        super.setup();
        this.graph = new DnsHistogram(this.graphDivId());
    }

    onMessage(msg) {
        if (msg.event === "DnsSummary") {
            this.graph.update(msg.data?.histogram);
        }
    }
}
