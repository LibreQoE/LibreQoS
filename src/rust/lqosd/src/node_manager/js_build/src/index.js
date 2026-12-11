import {Dashboard} from "./lq_js_common/dashboard/dashboard";
import {sponsorTag} from "./toasts/sponsor_us";
import {globalWarningToasts} from "./toasts/global_warnings";
import {showTimeControls} from "./components/timescale";
import {DashletMenu, widgetFactory} from "./dashlets/dashlet_index";
import {t} from "./i18n/index.js";

const defaultLayout = {
    version: 3,
    activeTab: 0,
    tabs: [
        {
            id: "executive-summary",
            name: t("dashboard.tab.executive_summary"),
            dashlets: [
                { tag: "throughputRing30", size: 12 },
                { tag: "executiveGlobalHeatmap", size: 12 },
                { tag: "executiveHeatmapDownload", size: 6 },
                { tag: "executiveHeatmapUpload", size: 6 },
                { tag: "executiveHeatmapRtt", size: 6 },
                { tag: "executiveHeatmapRetrans", size: 6 },
                { tag: "executiveHelpers", size: 12 },
                { tag: "dnsStatus", size: 12 }
            ]
        },
        {
            id: "overview",
            name: t("dashboard.tab.overview"),
            dashlets: [
                { tag: "throughputRing", size: 12 },
                { tag: "shaperTopAsnDown", size: 6 },
                { tag: "shaperTopAsnUp", size: 6 },
                { tag: "shaperChildrenDown", size: 6 },
                { tag: "shaperChildrenUp", size: 6 },
                { tag: "shaperWorldMapDown", size: 6 },
                { tag: "shaperWorldMapUp", size: 6 }
            ]
        },
        {
            id: "system-overview",
            name: t("dashboard.tab.system_overview"),
            dashlets: [
                { tag: "throughputBps", size: 2 },
                { tag: "shapedUnshaped", size: 2 },
                { tag: "ram", size: 2 },
                { tag: "cpu", size: 5 },
                { tag: "rttHistogram", size: 3 },
                { tag: "throughputPps", size: 4 },
                { tag: "trackedFlowsCount", size: 4 }
            ]
        },
        {
            id: "network",
            name: t("dashboard.tab.network"),
            dashlets: [
                { tag: "networkTreeSankey", size: 6 },
                { tag: "treeSummary", size: 6 }
            ]
        },
        {
            id: "top-10",
            name: t("dashboard.tab.top_10"),
            dashlets: [
                { tag: "top10downloaders", size: 6 },
                { tag: "worst10downloaders", size: 6 },
                { tag: "worst10retransmits", size: 6 },
                { tag: "top10flowsBytes", size: 6 },
                { tag: "top10flowsRate", size: 6 },
                { tag: "top10endpointsCountry", size: 6 },
                { tag: "combinedTop10", size: 6 }
            ]
        },
        {
            id: "dns",
            name: t("dashboard.tab.dns"),
            dashlets: [
                { tag: "dnsLatencyHistogram", size: 6 },
                { tag: "dnsResolvers", size: 6 }
            ]
        },
        {
            id: "protocols-cake",
            name: t("dashboard.tab.protocols_cake"),
            dashlets: [
                { tag: "etherProtocols", size: 6 },
                { tag: "ipProtocols", size: 6 },
                { tag: "totalCakeStats", size: 6 },
                { tag: "acmV2Lanes", size: 12 }
            ]
        },
        {
            id: "stormguard",
            name: "StormGuard",
            dashlets: [
                { tag: "stormguardSummary", size: 12 },
                { tag: "stormguardSiteList", size: 4 },
                { tag: "stormguardSiteDetail", size: 8 },
                { tag: "stormguardRecentActivity", size: 12 }
            ]
        }
    ]
};

window.timeGraphs = [];
showTimeControls("timescale");
sponsorTag("toasts");
globalWarningToasts();
const dashboard = new Dashboard("dashboard", "mainDashboard", defaultLayout, widgetFactory, DashletMenu, false, "");
dashboard.build();
