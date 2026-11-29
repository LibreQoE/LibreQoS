import {
    configMenuIntegrationPages,
    renderConfigMenu,
    sendWsRequest,
    topologySource,
    topologySourceLabel,
} from "./config/config_helper";
import {t} from "./i18n/index.js";

// The Integrations hub: one card per billing / network-management system,
// each showing whether it is the active topology source.

function card(page, active) {
    const col = document.createElement("div");
    col.className = "col-12 col-md-6 col-xl-4";
    const box = document.createElement("div");
    box.className = "lqos-config-section h-100 d-flex flex-column gap-2";

    const head = document.createElement("div");
    head.className = "d-flex justify-content-between align-items-center";
    const name = document.createElement("h6");
    name.className = "lqos-config-section-title mb-0";
    name.textContent = page.text;
    const status = document.createElement("span");
    status.className = active ? "badge text-bg-success" : "badge text-bg-secondary";
    status.textContent = active
        ? t("config.integrations.status_active")
        : t("config.integrations.status_inactive");
    head.append(name, status);

    const link = document.createElement("a");
    link.href = page.href;
    link.className = active ? "btn btn-sm btn-primary mt-auto align-self-start" : "btn btn-sm btn-outline-secondary mt-auto align-self-start";
    link.textContent = t("config.integrations.configure", {integration: page.text});

    box.append(head, link);
    col.appendChild(box);
    return col;
}

function render(config) {
    const source = topologySource(config);
    const cards = document.getElementById("integrationCards");
    if (cards) {
        cards.textContent = "";
        for (const page of configMenuIntegrationPages()) {
            cards.appendChild(card(page, source === page.id));
        }
    }
    const line = document.getElementById("integrationsSourceLine");
    if (line) {
        line.textContent = "";
        const label = topologySourceLabel(source);
        const text = document.createElement("span");
        text.textContent = label
            ? t("config.integrations.current_source", {source: label})
            : t("config.integrations.no_source");
        const change = document.createElement("a");
        change.href = "config_integration.html";
        change.className = "ms-2";
        change.textContent = t("config.common.topology_source.change_source");
        line.append(text, change);
    }
}

renderConfigMenu("integrations");
render({});
sendWsRequest(
    "GetConfig",
    { GetConfig: {} },
    (msg) => render(msg?.data?.config || {}),
    () => {},
);
