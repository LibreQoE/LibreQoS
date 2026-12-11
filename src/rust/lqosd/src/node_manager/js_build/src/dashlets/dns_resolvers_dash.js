import {buildDnsResolversTable, updateDnsResolversTable} from "../helpers/dns_resolvers_table.mjs";
import {BaseDashlet} from "../lq_js_common/dashboard/base_dashlet.js";
import {t} from "../i18n/index.js";

// translatable: false — "DnsSummary" is the websocket event name this dashlet filters on, not a label

export class DnsResolversDash extends BaseDashlet {
    constructor(slot) {
        super(slot);
        this.table = null;
        this.scroll = null;
    }

    title() {
        return t("dashlet.name.dns_resolvers");
    }

    canBeSlowedDown() {
        return true;
    }

    tooltip() {
        return `<h5>${this.title()}</h5><p>${t("dashlet.dns_resolvers.tooltip")}</p>`;
    }

    subscribeTo() {
        return [ "DnsSummary" ];
    }

    buildContainer() {
        let base = super.buildContainer();
        // The scroll box is the inner wrapper: the table ticks at 1 Hz, so its
        // rows are re-synced in place and the scroll position survives.
        this.scroll = document.createElement("div");
        this.scroll.style.height = "250px";
        this.scroll.style.overflow = "auto";
        this.table = null;
        base.appendChild(this.scroll);
        return base;
    }

    onMessage(msg) {
        if (msg.event !== "DnsSummary" || !this.scroll) {
            return;
        }
        const resolvers = msg.data?.resolvers;
        if (!this.table) {
            this.table = buildDnsResolversTable(resolvers, [
                "dash-table", "lqos-table", "lqos-table-compact", "small",
            ]);
            this.scroll.replaceChildren(this.table);
            return;
        }
        updateDnsResolversTable(this.table, resolvers);
    }
}
