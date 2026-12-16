import {t} from "../i18n/index.js";

// One entry per topology source. Product names stay literal in both locales;
// the labels and descriptions operators read are catalog text.
export const TOPOLOGY_SOURCES = [
    {
        value: "uisp",
        label: "UISP",
        integration: true,
        domId: "enableUisp",
        modes: ["flat", "ap_only", "ap_site", "full"],
        description: t("config.common.topology_source.producer", {integration: "UISP"}),
    },
    {
        value: "splynx",
        label: "Splynx",
        integration: true,
        domId: "enableSplynx",
        modes: ["flat", "ap_only", "ap_site", "full"],
        description: t("config.common.topology_source.producer", {integration: "Splynx"}),
    },
    {
        value: "netzur",
        label: "Netzur",
        integration: true,
        domId: "enableNetzur",
        modes: ["full"],
        description: t("config.common.topology_source.producer", {integration: "Netzur"}),
    },
    {
        value: "ispbox",
        label: "ISPBox",
        integration: true,
        domId: "enableIspbox",
        modes: ["full"],
        description: t("config.common.topology_source.producer", {integration: "ISPBox"}),
    },
    {
        value: "visp",
        label: "VISP",
        integration: true,
        domId: "enableVisp",
        modes: ["full"],
        description: t("config.common.topology_source.producer", {integration: "VISP"}),
    },
    {
        value: "sonar",
        label: "Sonar",
        integration: true,
        domId: "enableSonar",
        modes: ["flat", "full"],
        description: t("config.common.topology_source.producer", {integration: "Sonar"}),
    },
    {
        value: "powercode",
        label: "Powercode",
        integration: true,
        domId: "enablePowercode",
        modes: ["full"],
        description: t("config.common.topology_source.producer", {integration: "Powercode"}),
    },
    {
        value: "wispgate",
        label: "WispGate",
        integration: true,
        domId: "enableWispgate",
        modes: ["full"],
        description: t("config.common.topology_source.producer", {integration: "WispGate"}),
    },
    {
        value: "shaped_devices",
        label: t("config.common.topology_source.shaped_devices"),
        integration: false,
        domId: null,
        modes: ["flat", "ap_only", "ap_site", "full"],
        description: t("config.common.topology_source.shaped_devices_help"),
    },
    {
        value: "libreqos_network",
        label: t("config.common.topology_source.libreqos_network"),
        integration: false,
        domId: null,
        modes: ["flat", "ap_only", "ap_site", "full"],
        description: t("config.common.topology_source.libreqos_network_help"),
    },
];

const TOPOLOGY_SOURCE_BY_VALUE = new Map(TOPOLOGY_SOURCES.map((entry) => [entry.value, entry]));

export function topologySource(config) {
    const value = config?.topology?.source;
    return typeof value === "string" && value.trim().length > 0 ? value : null;
}

export function topologySourceDefinition(source) {
    return TOPOLOGY_SOURCE_BY_VALUE.get(source) || null;
}

export function topologySourceLabel(source) {
    return TOPOLOGY_SOURCE_BY_VALUE.get(source)?.label || null;
}

export function topologyConflictMessage() {
    if (typeof window === "undefined") {
        return "";
    }
    return window.configView?.topology_source_conflict?.message || "";
}

export function activeTopologySourceIntegrations(config) {
    const definition = topologySourceDefinition(topologySource(config));
    return definition?.integration ? [definition.label] : [];
}

export function topologyEditorsLocked(config) {
    // The server is the authority on whether the generic Network/Devices pages
    // are editable. The only manual editor in v3 is the LibreQoS Network page;
    // the legacy pair and every integration are read-only here.
    const serverLock = typeof window === "undefined"
        ? undefined
        : window.configView?.topology_editor_lock;
    if (typeof serverLock === "string") {
        return serverLock.length > 0;
    }
    // Pre-configView fallback: no generic page is an editor.
    return true;
}

export function topologyEditorsLockMessage(config) {
    const source = topologySource(config);
    const conflict = topologyConflictMessage();
    if (source === "shaped_devices") {
        const base = t("config.common.topology_source.from_classic");
        if (!conflict) return base;
        // The server's conflict text is English and already self-describing;
        // it is only re-prefixed when the payload arrives without one.
        // translatable: false — "topology source conflict" is the server message prefix this check matches verbatim
        return conflict.toLowerCase().startsWith("topology source conflict")
            ? `${base} ${conflict}`
            : `${base} ${t("config.common.topology_source.conflict", {detail: conflict})}`;
    }
    if (!source) {
        return conflict
            ? t("config.common.topology_source.none_selected_detail", {detail: conflict})
            : t("config.common.topology_source.none_selected");
    }
    const base = source === "libreqos_network"
        ? t("config.common.topology_source.from_drop")
        : t("config.common.topology_source.from_integration", {
            integration: topologySourceLabel(source) || source,
        });
    return conflict ? `${base} ${conflict}` : base;
}

export function buildTopologyConfigUpdate(config, source, compileMode) {
    return {
        ...(config?.topology || {}),
        source,
        compile_mode: compileMode,
    };
}

/**
 * Where an operator goes from a locked topology editor: the editor that owns
 * the topology now, then the source picker. Pure; the page renders it.
 */
export function topologyEditorsLockLinks(config) {
    const source = topologySource(config);
    const links = [];
    if (source === "libreqos_network") {
        links.push({
            href: "config_libreqos_network.html",
            text: t("config.common.topology_source.edit_in_libreqos_network"),
        });
    } else if (source === "shaped_devices") {
        links.push({
            href: "config_libreqos_network.html",
            text: t("config.common.topology_source.libreqos_network"),
        });
    } else {
        const definition = topologySourceDefinition(source);
        if (definition?.integration) {
            links.push({
                href: `config_${definition.value}.html`,
                text: t("config.common.topology_source.open_integration", {integration: definition.label}),
            });
        }
    }
    links.push({
        href: "config_integration.html",
        text: t("config.common.topology_source.change_source"),
    });
    return links;
}

/** Fill a lock banner with its message and its links, as text nodes. */
export function fillTopologyLockBanner(element, message, links) {
    if (!element) return;
    element.textContent = "";
    const text = document.createElement("span");
    text.textContent = message;
    element.appendChild(text);
    for (const link of links || []) {
        element.appendChild(document.createTextNode(" "));
        const anchor = document.createElement("a");
        anchor.href = link.href;
        anchor.className = "alert-link ms-2";
        anchor.textContent = link.text;
        element.appendChild(anchor);
    }
}
