import {BaseDashlet} from "../lq_js_common/dashboard/base_dashlet.js";
import {scaleNumber, toNumber} from "../lq_js_common/helpers/scaling.js";
import {metricCard} from "./executive_card.js";
import {formatMillis} from "../helpers/dns_values.mjs";
import {t} from "../i18n/index.js";

// translatable: false — "DnsSummary" is the websocket event name this dashlet filters on, not a label

export class DnsStatusDash extends BaseDashlet {
    constructor(slot) {
        super(slot);
    }

    title() {
        return t("dashlet.name.dns_status");
    }

    canBeSlowedDown() {
        return true;
    }

    tooltip() {
        return `<h5>${this.title()}</h5><p>${t("dashlet.dns_status.tooltip")}</p>`;
    }

    subscribeTo() {
        return [ "DnsSummary" ];
    }

    buildContainer() {
        let base = super.buildContainer();
        let row = document.createElement("div");
        row.classList.add("row", "row-cols-1", "row-cols-md-3", "g-3");

        this.medianCard = metricCard(t("dashlet.dns_status.median"), "fa-clock", "text-info");
        this.p90Card = metricCard(t("dashlet.dns_status.p90"), "fa-gauge-high", "text-primary");
        this.samplesCard = metricCard(t("common.table.samples"), "fa-list-ol", "text-secondary");

        row.appendChild(this.medianCard.col);
        row.appendChild(this.p90Card.col);
        row.appendChild(this.samplesCard.col);
        base.appendChild(row);
        return base;
    }

    onMessage(msg) {
        if (msg.event !== "DnsSummary") {
            return;
        }
        this.medianCard.valueEl.textContent = formatMillis(msg.data?.p50_ms);
        this.p90Card.valueEl.textContent = formatMillis(msg.data?.p90_ms);
        this.samplesCard.valueEl.textContent = scaleNumber(toNumber(msg.data?.samples, 0));
    }
}
