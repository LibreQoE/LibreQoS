import {enableTooltips} from "../helpers/content_builders.js";
import {t} from "../../i18n/index.js";

// translatable: false — "_graph" "_zoomed_graph" "_zoomed" "_btn_" "_btn" are DOM id suffixes this class appends, not labels
// translatable: false — "hover focus" is the Bootstrap tooltip trigger list
// translatable: false — "Failed to set up zoomed dashlet" and "Failed to tear down zoomed dashlet" are developer console diagnostics
// translatable: false — "Live" is the time-period token the period buttons compare against, not a label

export class BaseDashlet {
    constructor(slotNumber) {
        this.slotNumber = slotNumber;
        this.id = "dash_" + slotNumber;
        this.size = 3;
        this.setupDone = false;
        // For multi-period LTS support
        this.buttons = [];
        this.graphs = [];
        this.graphDivs = [];
        this.zoomed = false;
        this.zoomReturnFocus = null;
        this.disposed = false;
    }

    canBeSlowedDown() {
        return false;
    }

    sizeClasses() {
        switch (this.size) {
            case 1: return  ["col-xs-12", "col-sm-12", "col-md-6", "col-lg-3", "col-xl-1", "col-xxl-1"];
            case 2: return  ["col-xs-12", "col-sm-12", "col-md-6", "col-lg-3", "col-xl-2", "col-xxl-2"];
            case 3: return  ["col-xs-12", "col-sm-12", "col-md-6", "col-lg-3", "col-xl-3", "col-xxl-3"];
            case 4: return  ["col-xs-12", "col-sm-12", "col-md-6", "col-lg-6", "col-xl-4", "col-xxl-4"];
            case 5: return  ["col-xs-12", "col-sm-12", "col-md-6", "col-lg-6", "col-xl-5", "col-xxl-5"];
            case 6: return  ["col-xs-12", "col-sm-12", "col-md-6", "col-lg-6", "col-xl-6", "col-xxl-6"];
            case 7: return  ["col-xs-12", "col-sm-12", "col-md-12", "col-lg-12", "col-xl-7", "col-xxl-7"];
            case 8: return  ["col-xs-12", "col-sm-12", "col-md-12", "col-lg-12", "col-xl-8", "col-xxl-8"];
            case 9: return  ["col-xs-12", "col-sm-12", "col-md-12", "col-lg-12", "col-xl-9", "col-xxl-9"];
            case 10: return ["col-xs-12", "col-sm-12", "col-md-12", "col-lg-12", "col-xl-10", "col-xxl-10"];
            case 11: return ["col-xs-12", "col-sm-12", "col-md-12", "col-lg-12", "col-xl-11", "col-xxl-11"];
            case 12: return ["col-xs-12", "col-sm-12", "col-md-12", "col-lg-12", "col-xl-12", "col-xxl-12"];
            default: return ["col-3"];
        }
    }

    title() {
        return t("dashlet.title_missing");
    }

    tooltip() {
        return null;
    }

    subscribeTo() {
        return [];
    }

    keepAliveWhenHidden() {
        return false;
    }

    keepSubscribedWhenHidden() {
        return this.keepAliveWhenHidden();
    }

    renderWhenHidden() {
        return false;
    }

    onMessage(msg) {
    }

    onBackgroundMessage(_msg) {
    }

    flushBackgroundMessages() {
        return false;
    }

    traceRender(stage, details = {}) {
        if (typeof window !== "undefined" && typeof window.__lqosDashboardRenderHook === "function") {
            window.__lqosDashboardRenderHook({
                dashletId: this.id,
                title: this.title(),
                stage,
                ...details,
            });
        }
    }

    setupOnce(msg) {
        if (this.disposed) {
            return;
        }
        if (!this.setupDone) {
            this.setup(msg);
        }
        this.setupDone = true;
        if (typeof window !== "undefined" && typeof window.__lqosDashboardDashletHook === "function") {
            window.__lqosDashboardDashletHook({
                type: "setup",
                dashletId: this.id,
                title: this.title(),
                setupDone: this.setupDone,
            });
        }
        enableTooltips();
    }

    setup() {}

    onTabActivated() {}

    onTabDeactivated() {}

    graphDivId() {
        return this.id + "_graph";
    }

    zoomGraphDivId() {
        return this.id + "_zoomed_graph";
    }

    zoomContainerId() {
        return this.id + "_zoomed";
    }

    setupZoomed() {
        // Optional: override in dashlets that support zoom.
    }

    teardownZoomed() {
        // Best-effort cleanup for zoom graphs. Dashlets can override for custom teardown.
        try {
            const el = document.getElementById(this.zoomGraphDivId());
            if (el && typeof echarts !== "undefined" && echarts.getInstanceByDom) {
                const existing = echarts.getInstanceByDom(el);
                if (existing) existing.dispose();
            }
        } catch (_) {}

        if (window.graphList !== undefined) {
            window.graphList = window.graphList.filter((g) => {
                if (!g || !g.dom || !g.dom.id) return false;
                if (g.dom.id === this.zoomGraphDivId()) return false;
                if (typeof g.dom.isConnected === "boolean") return g.dom.isConnected;
                return document.body && document.body.contains ? document.body.contains(g.dom) : true;
            });
        }
    }

    graphDiv() {
        let graphDiv = document.createElement("div");
        graphDiv.id = this.id + "_graph";
        graphDiv.classList.add("dashgraph");
        return graphDiv;
    }

    buildContainer() {
        let div = document.createElement("div");
        div.id = this.id;
        let sizeClasses = this.sizeClasses();
        for (let i=0; i<sizeClasses.length; i++) {
            div.classList.add(sizeClasses[i]);
        }
        div.classList.add("dashbox");

        let title = document.createElement("h5");
        title.classList.add("dashbox-title");
        title.innerText = this.title();

        let tt = this.tooltip();
        if (tt !== null) {
            let tooltip = document.createElement("span");
            tooltip.style.marginLeft = "5px";
            let button = document.createElement("button");
            button.type = "button";
            button.title = tt;
            button.setAttribute("aria-label", t("dashlet.info_button", {title: this.title()}));
            button.setAttribute("data-bs-toggle", "tooltip");
            button.setAttribute("data-bs-placement", "top");
            button.setAttribute("data-bs-html", "true");
            button.setAttribute("data-bs-trigger", "hover focus");
            button.innerHTML = "<i class='fas fa-info-circle'></i>";
            tooltip.appendChild(button);
            title.appendChild(tooltip);
        }

        if (this.supportsZoom()) {
            let zoom = document.createElement("span");
            zoom.style.marginLeft = "5px";
            let button = document.createElement("button");
            button.type = "button";
            button.title = t("dashlet.zoom");
            button.setAttribute("aria-label", t("dashlet.zoom_label", {title: this.title()}));
            button.innerHTML = "<i class='fas fa-search-plus'></i>";
            button.onclick = () => {
                this.openZoom();
            }
            zoom.appendChild(button);
            title.appendChild(zoom);
        }

        div.appendChild(title);

        return div;
    }

    supportsZoom() {
        return false;
    }

    openZoom() {
        if (this.zoomed) {
            return;
        }
        const content = document.getElementById("content");
        if (!content) {
            return;
        }

        this.zoomed = true;
        this.zoomReturnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;

        let zoomDiv = document.createElement("div");
        zoomDiv.classList.add("zoomed");
        zoomDiv.id = this.zoomContainerId();
        zoomDiv.classList.add("dashbox");
        zoomDiv.setAttribute("role", "dialog");
        zoomDiv.setAttribute("aria-modal", "false");
        zoomDiv.setAttribute("aria-label", t("dashlet.zoomed_label", {title: this.title()}));

        let title = document.createElement("h5");
        title.classList.add("dashbox-title");
        title.innerText = this.title();

        let closeBtn = document.createElement("button");
        closeBtn.type = "button";
        closeBtn.title = t("dashlet.close_zoom");
        closeBtn.setAttribute("aria-label", t("dashlet.close_zoomed_label", {title: this.title()}));
        closeBtn.innerHTML = "<i class='fas fa-search-minus'></i>";
        closeBtn.style.marginLeft = "5px";
        closeBtn.onclick = () => {
            this.closeZoom();
        };
        title.appendChild(closeBtn);

        zoomDiv.appendChild(title);

        let graphDiv = document.createElement("div");
        graphDiv.id = this.zoomGraphDivId();
        graphDiv.classList.add("dashgraphZoomed");
        zoomDiv.appendChild(graphDiv);

        content.insertBefore(zoomDiv, content.firstChild);

        requestAnimationFrame(() => {
            try {
                this.setupZoomed();
            } catch (e) {
                console.error("Failed to set up zoomed dashlet", e);
            }
            zoomDiv.scrollIntoView({behavior: "smooth"});
            closeBtn.focus();
        });
    }

    closeZoom() {
        if (!this.zoomed) {
            return;
        }
        try {
            this.teardownZoomed();
        } catch (e) {
            console.error("Failed to tear down zoomed dashlet", e);
        }
        const zoomDiv = document.getElementById(this.zoomContainerId());
        if (zoomDiv) {
            zoomDiv.remove();
        }
        this.zoomed = false;
        if (this.zoomReturnFocus?.isConnected) {
            this.zoomReturnFocus.focus();
        }
        this.zoomReturnFocus = null;
    }

    dispose() {
        if (this.disposed) {
            return;
        }
        this.disposed = true;
        this.closeZoom();
        this.#disposeGraph(this.graph);
        this.#disposeGraph(this.zoomGraph);
        for (let i = 0; i < this.graphs.length; i++) {
            this.#disposeGraph(this.graphs[i]);
        }
        if (window.timeGraphs !== undefined) {
            window.timeGraphs = window.timeGraphs.filter((graph) => graph && graph !== this);
        }
    }

    #disposeGraph(graph) {
        if (!graph) {
            return;
        }
        try {
            if (typeof graph.dispose === "function") {
                graph.dispose();
            } else if (graph.chart && graph.chart.dispose) {
                graph.chart.dispose();
            }
        } catch (_) {}

        if (window.graphList !== undefined) {
            window.graphList = window.graphList.filter((entry) => entry && entry !== graph);
        }
    }

    makePeriodBtn(name) {
        let btn = document.createElement("button");
        btn.classList.add("btn", "btn-sm", "btn-outline-primary", "tiny", "me-1");
        btn.innerText = name;
        btn.id = this.graphDivId() + "_btn_" + name;
        btn.onclick = () => {
            this.buttons.forEach((b) => {
                b.classList.remove("active");
                let targetName = "#" + b.id.replace("_btn", "");
                if (targetName.lastIndexOf("Live") > 0) {
                    targetName = "#" + this.graphDivId();
                }
                if (b === btn) {
                    b.classList.add("active");
                    $(targetName).show();
                } else {
                    $(targetName).hide();
                }
            });
            this.graphs.forEach((g) => {
                g.chart.resize();
            });
        }
        this.buttons.push(btn);
        return btn;
    }
}
