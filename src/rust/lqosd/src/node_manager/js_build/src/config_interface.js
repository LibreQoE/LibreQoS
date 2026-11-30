import {loadConfig, renderConfigMenu, saveConfig} from "./config/config_helper";
import {t, tHtml} from "./i18n/index.js";

// LibreQoS v3: the dataplane ports and mode are set by setup (`lqos_setup tui`),
// which binds the ports to the DPDK bridge. This page shows them read-only and
// never touches netplan (driver ruling 2026-11-24; card
// docs/setup_bound_ports_and_boot_gate_card.md, follow-ups #1/#2).

function escapeHtml(value) {
    return String(value ?? "")
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;")
        .replace(/'/g, "&#039;");
}

// translatable: false — "Accept" and "Content-Type" are HTTP request header names, not UI text
function postJson(url, body) {
    return fetch(url, {
        method: "POST",
        headers: {
            "Accept": "application/json",
            "Content-Type": "application/json",
        },
        credentials: "same-origin",
        body: JSON.stringify(body),
    }).then(async (response) => {
        const data = await response.json().catch(() => ({}));
        if (!response.ok) {
            throw new Error(data?.message || t("config.interface.error.request_failed", {status: response.status}));
        }
        return data;
    });
}

function setText(id, value) {
    const el = document.getElementById(id);
    if (el) el.textContent = value;
}

function renderSummary(config) {
    const hint = document.getElementById("ifaceChangeHint");
    if (hint) hint.innerHTML = tHtml("config.interface.readonly.change_hint");

    const bridge = config?.bridge || null;
    const single = config?.single_interface || null;
    const vlansLabel = document.getElementById("ifaceVlansLabel");
    const vlans = document.getElementById("ifaceVlans");
    if (bridge) {
        const wireCount = Array.isArray(bridge.wires) ? bridge.wires.length : 0;
        setText(
            "ifaceMode",
            wireCount > 1
                ? t("config.interface.readonly.mode_wires", {count: wireCount})
                : t("config.interface.readonly.mode_bridge"),
        );
        setText("ifaceMtu", bridge.mtu ? String(bridge.mtu) : t("config.interface.readonly.default"));
        vlansLabel?.classList.add("d-none");
        vlans?.classList.add("d-none");
    } else if (single) {
        setText("ifaceMode", t("config.interface.readonly.mode_single"));
        setText("ifaceMtu", single.mtu ? String(single.mtu) : t("config.interface.readonly.default"));
        setText("ifaceVlans", `${single.internet_vlan} / ${single.network_vlan}`);
        vlansLabel?.classList.remove("d-none");
        vlans?.classList.remove("d-none");
    } else {
        setText("ifaceMode", t("config.interface.readonly.mode_none"));
        setText("ifaceMtu", "-");
    }
}

// translatable: false — "WAN" is the backend role token from DataplanePortView
function isWanRole(role) {
    const normalized = String(role || "").trim().toUpperCase();
    return normalized === "WAN" || normalized.endsWith(" WAN");
}

function roleLabelFor(port) {
    const wan = isWanRole(port.role);
    if (port.wire_index !== null && port.wire_index !== undefined) {
        return wan
            ? t("config.interface.readonly.role_wire_wan", {wire: port.wire_index})
            : t("config.interface.readonly.role_wire_lan", {wire: port.wire_index});
    }
    return wan
        ? t("config.interface.readonly.role_wan")
        : t("config.interface.readonly.role_lan");
}

function interfaceNameFor(port, config) {
    if (config?.single_interface) return config.single_interface.interface || "";
    const wires = config?.bridge?.wires;
    if (
        Array.isArray(wires)
        && wires.length > 0
        && port.wire_index !== null
        && port.wire_index !== undefined
    ) {
        const wire = wires[port.wire_index];
        if (wire) {
            return isWanRole(port.role) ? (wire.to_internet || "") : (wire.to_network || "");
        }
    }
    if (isWanRole(port.role)) return config?.bridge?.to_internet || "";
    return config?.bridge?.to_network || "";
}

// lqos-74t.207.2: the operator's port name is the only editable field here.
// It is stored in `lqos.conf` `[port_aliases]`, keyed by PCI address, and the
// server validates it (unique, at most 32 characters).
const PORT_ALIAS_MAX = 32;

function isAdmin() {
    return window.USER_ROLE === "admin";
}

function aliasCell(port) {
    const value = escapeHtml(port.alias || "");
    const bdf = escapeHtml(port.bdf);
    if (!isAdmin()) {
        return value ? `<strong>${value}</strong>` : "-";
    }
    return `<div class="input-group input-group-sm" style="min-width: 14rem;">
        <input type="text" class="form-control port-alias-input" maxlength="${PORT_ALIAS_MAX}"
            data-bdf="${bdf}" value="${value}"
            placeholder="${escapeHtml(t("config.interface.alias.placeholder"))}"
            aria-label="${escapeHtml(t("config.interface.alias.aria", {bdf: port.bdf}))}">
        <button type="button" class="btn btn-outline-primary port-alias-save" data-bdf="${bdf}">
            ${escapeHtml(t("config.interface.alias.save"))}
        </button>
    </div>`;
}

function nicCell(port) {
    if (!port.vendor && !port.model) return "-";
    const vendor = escapeHtml(port.vendor || "");
    const model = escapeHtml(port.model || "");
    return `<div>${model}</div><div class="small text-secondary">${vendor}</div>`;
}

function linkCell(port) {
    if (port.link_up === null || port.link_up === undefined) {
        return `<span class="text-secondary">${escapeHtml(t("config.interface.link.unknown"))}</span>`;
    }
    const badge = port.link_up
        ? `<span class="badge text-bg-success">${escapeHtml(t("config.interface.link.up"))}</span>`
        : `<span class="badge text-bg-danger">${escapeHtml(t("config.interface.link.down"))}</span>`;
    const text = port.link_text ? `<div class="small text-secondary">${escapeHtml(port.link_text)}</div>` : "";
    const mac = port.mac ? `<div class="small"><code>${escapeHtml(port.mac)}</code></div>` : "";
    const isWire = port.wire_index !== null && port.wire_index !== undefined;
    const dropCount = typeof port.wire_down_drops === "number" ? port.wire_down_drops : 0;
    const dropsClass = dropCount > 0 ? "small text-danger fw-semibold" : "small text-secondary";
    const wireDrops = (isWire || dropCount > 0)
        ? `<div class="${dropsClass}">${escapeHtml(t("config.interface.link.wire_down_drops", {count: dropCount}))}</div>`
        : "";
    return `${badge}${text}${mac}${wireDrops}`;
}

function saveAlias(bdf, rawValue, button) {
    const alias = String(rawValue || "").trim();
    const config = window.config || {};
    const previous = {...(config.port_aliases || {})};
    const next = {...previous};
    Object.keys(next).forEach((key) => {
        if (key.toLowerCase() === bdf.toLowerCase()) delete next[key];
    });
    if (alias) next[bdf] = alias;
    config.port_aliases = next;
    if (button) button.disabled = true;
    saveConfig(() => {
        if (button) button.disabled = false;
        const port = (window.dataplanePorts || []).find((p) => p.bdf === bdf);
        if (port) port.alias = alias || null;
        renderPorts(window.dataplanePorts || [], window.config);
    }, (detail) => {
        config.port_aliases = previous;
        if (button) button.disabled = false;
        alert(t("config.interface.alias.save_failed", {detail: detail?.message || ""}));
    });
}

function renderPorts(ports, config) {
    window.dataplanePorts = ports;
    const body = document.getElementById("ifacePorts");
    if (!body) return;
    if (!Array.isArray(ports) || ports.length === 0) {
        body.innerHTML = `<tr><td colspan="7" class="text-secondary">${escapeHtml(t("config.interface.readonly.no_ports"))}</td></tr>`;
        return;
    }
    body.innerHTML = ports.map((port) => {
        const role = roleLabelFor(port);
        const name = interfaceNameFor(port, config) || "-";
        const driver = port.driver || t("config.interface.readonly.no_driver");
        const bound = port.bound_to_dpdk
            ? ` <span class="badge text-bg-success">${escapeHtml(t("config.interface.readonly.bound"))}</span>`
            : "";
        return `<tr>
            <td>${escapeHtml(role)}</td>
            <td>${aliasCell(port)}</td>
            <td><code>${escapeHtml(name)}</code></td>
            <td><code>${escapeHtml(port.bdf)}</code></td>
            <td>${nicCell(port)}</td>
            <td>${linkCell(port)}</td>
            <td>${escapeHtml(driver)}${bound}</td>
        </tr>`;
    }).join("");
    const inputs = Array.from(body.querySelectorAll(".port-alias-input"));
    const buttons = Array.from(body.querySelectorAll(".port-alias-save"));
    const peer = (list, bdf) => list.find((el) => el.dataset.bdf === bdf);
    buttons.forEach((button) => {
        button.addEventListener("click", () => {
            saveAlias(button.dataset.bdf, peer(inputs, button.dataset.bdf)?.value, button);
        });
    });
    // translatable: false — "Enter" is a keyboard key name, not a label
    const ENTER_KEY = "Enter";
    inputs.forEach((input) => {
        input.addEventListener("keydown", (event) => {
            if (event.key !== ENTER_KEY) return;
            event.preventDefault();
            saveAlias(input.dataset.bdf, input.value, peer(buttons, input.dataset.bdf));
        });
    });
}

// translatable: false — "Active", "Starting", "Inactive" and "Degraded" are the shaping state enums the
// server reports. The badge shows the token verbatim.
function badgeClassForShapingState(state) {
    switch (state) {
        case "Active":
            return "text-bg-success";
        case "Starting":
            return "text-bg-info";
        case "Inactive":
            return "text-bg-secondary";
        case "ErrorPreflight":
        case "ErrorKernelAttach":
        case "ErrorInterfaceMissing":
        case "ErrorConfig":
            return "text-bg-danger";
        case "Degraded":
            return "text-bg-warning";
        default:
            return "text-bg-secondary";
    }
}

function renderShapingStatus(status) {
    const badge = document.getElementById("shapingStatusBadge");
    const summary = document.getElementById("shapingStatusSummary");
    const detail = document.getElementById("shapingStatusDetail");
    const banner = document.getElementById("shapingBanner");
    const retryButton = document.getElementById("retryShapingButton");
    if (!badge || !summary || !detail || !banner || !retryButton) return;

    const state = status?.state || t("config.interface.state.unknown");
    badge.className = `badge ${badgeClassForShapingState(state)}`;
    badge.textContent = state;
    summary.textContent = status?.summary || t("config.interface.shaping.none");

    if (status?.detail) {
        detail.classList.remove("d-none");
        detail.textContent = status.detail;
    } else {
        detail.classList.add("d-none");
        detail.textContent = "";
    }

    banner.innerHTML = status?.degraded
        ? `<div class="alert alert-danger" role="alert">${tHtml("config.interface.shaping.degraded_banner", {summary: status.summary || ""})}</div>`
        : "";

    const canRetry = Boolean(status?.can_retry);
    retryButton.disabled = !canRetry;
    retryButton.classList.toggle("d-none", !canRetry);
}

function retryShaping() {
    const button = document.getElementById("retryShapingButton");
    if (button) {
        button.disabled = true;
        button.textContent = t("config.interface.actions.retrying");
    }
    postJson("/local-api/network-mode/retry-shaping", {})
        .then((response) => {
            alert(response?.message || t("config.interface.shaping.retry_requested"));
        })
        .catch((err) => {
            alert(err.message || t("config.interface.error.retry_failed"));
        })
        .finally(() => {
            if (button) {
                button.disabled = false;
                button.textContent = t("config.interface.shaping.retry");
            }
        });
}

renderConfigMenu("interface");

loadConfig((msg) => {
    const payload = msg?.data || {};
    window.config = payload.config || window.config || {};
    renderShapingStatus(payload.shaping_status || {});
    renderSummary(window.config);
    renderPorts(payload.dataplane_ports || [], window.config);
    document.getElementById("retryShapingButton")?.addEventListener("click", retryShaping);
}, () => {
    alert(t("config.interface.error.load_failed"));
});
