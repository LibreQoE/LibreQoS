import {renderAcmV2SummaryView} from "../helpers/acm_v2_lanes_table.mjs";
import {BaseDashlet} from "../lq_js_common/dashboard/base_dashlet.js";
import {t} from "../i18n/index.js";

// translatable: false — "AcmV2Summary" is the websocket event name this dashlet filters on, not a label

export class AcmV2LanesDash extends BaseDashlet {
    constructor(slot) {
        super(slot);
        this.scroll = null;
    }

    title() {
        return t("dashlet.name.acm_v2_lanes");
    }

    canBeSlowedDown() {
        return true;
    }

    tooltip() {
        return `<h5>${this.title()}</h5><p>${t("dashlet.acm_v2_lanes.tooltip")}</p>`;
    }

    subscribeTo() {
        return [ "AcmV2Summary" ];
    }

    buildContainer() {
        const base = super.buildContainer();
        this.scroll = document.createElement("div");
        this.scroll.style.height = "260px";
        this.scroll.style.overflow = "auto";
        base.appendChild(this.scroll);
        renderAcmV2SummaryView(this.scroll, null, document, t);
        return base;
    }

    onMessage(msg) {
        if (msg.event !== "AcmV2Summary" || !this.scroll) {
            return;
        }
        renderAcmV2SummaryView(this.scroll, msg.data, document, t);
    }
}
