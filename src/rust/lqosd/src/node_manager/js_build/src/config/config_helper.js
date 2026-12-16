import { get_ws_client } from "../pubsub/ws.js";
import {t} from "../i18n/index.js";
import {
    configMenuIntegrationPages,
    configMenuStructure,
} from "./config_menu_data.mjs";
import {
    configMenuSourceState,
    mountConfigMenuRail,
} from "./config_menu_search.mjs";
import {
    TOPOLOGY_SOURCES,
    activeTopologySourceIntegrations,
    buildTopologyConfigUpdate,
    fillTopologyLockBanner,
    topologyEditorsLocked,
    topologyEditorsLockLinks,
    topologyEditorsLockMessage,
    topologySource,
    topologySourceDefinition,
    topologySourceLabel,
} from "./topology_source.js";


const wsClient = get_ws_client();
const secretBindings = [];
const CONFIG_SAVE_TIMEOUT_MS = 10000;

export function sendWsRequest(responseEvent, request, onComplete, onError, options = {}) {
    let done = false;
    let timeoutId = null;
    const finish = (callback, msg) => {
        if (done) return;
        done = true;
        if (timeoutId !== null) {
            clearTimeout(timeoutId);
            timeoutId = null;
        }
        wsClient.off(responseEvent, responseHandler);
        // translatable: false — "Error" is the websocket event name, not a label
        wsClient.off("Error", errorHandler);
        if (callback) {
            callback(msg);
        }
    };
    const responseHandler = (msg) => {
        finish(onComplete, msg);
    };
    const errorHandler = (msg) => {
        finish(onError, msg);
    };
    wsClient.on(responseEvent, responseHandler);
    wsClient.on("Error", errorHandler);
    if (Number.isFinite(options.timeoutMs) && options.timeoutMs > 0) {
        timeoutId = setTimeout(() => {
            finish(onError, {
                message: options.timeoutMessage
                    || t("config.common.timeout.waiting", {event: responseEvent}),
            });
        }, options.timeoutMs);
    }
    wsClient.send(request);
}

function ensureOptionalConfigSections(config) {
    if (!config || typeof config !== "object") {
        return config;
    }

    if (!config.splynx_integration || typeof config.splynx_integration !== "object") {
        config.splynx_integration = {};
    }
    if (!config.integration_common || typeof config.integration_common !== "object") {
        config.integration_common = {};
    }
    if (!config.topology || typeof config.topology !== "object") {
        config.topology = {};
    }
    if (!config.ssl || typeof config.ssl !== "object") {
        config.ssl = {};
    }
    if (!config.local_api || typeof config.local_api !== "object") {
        config.local_api = {};
    }
    if (!config.uisp_integration || typeof config.uisp_integration !== "object") {
        config.uisp_integration = {};
    }

    if (!config.sonar_integration || typeof config.sonar_integration !== "object") {
        config.sonar_integration = {};
    }

    const sonar = config.sonar_integration;
    if (typeof sonar.enable_sonar !== "boolean") sonar.enable_sonar = false;
    if (typeof sonar.sonar_api_url !== "string") sonar.sonar_api_url = "";
    if (typeof sonar.sonar_api_key !== "string") sonar.sonar_api_key = "";
    if (typeof sonar.snmp_community !== "string") sonar.snmp_community = "public";
    if (!Array.isArray(sonar.airmax_model_ids)) sonar.airmax_model_ids = [];
    if (!Array.isArray(sonar.ltu_model_ids)) sonar.ltu_model_ids = [];
    if (!Array.isArray(sonar.active_status_ids)) sonar.active_status_ids = [];
    if (!Array.isArray(sonar.recurring_excluded_service_names)) {
        sonar.recurring_excluded_service_names = [];
    }
    if (!Array.isArray(sonar.recurring_service_rates)) {
        sonar.recurring_service_rates = [];
    }

    const splynx = config.splynx_integration;
    if (typeof splynx.enable_splynx !== "boolean") splynx.enable_splynx = false;
    if (typeof splynx.api_key !== "string") splynx.api_key = "";
    if (typeof splynx.api_secret !== "string") splynx.api_secret = "";
    if (typeof splynx.url !== "string") splynx.url = "";
    if (typeof splynx.strategy !== "string" || splynx.strategy.length === 0) {
        splynx.strategy = "ap_site";
    }

    const topology = config.topology;
    const ssl = config.ssl;
    if (typeof ssl.enabled !== "boolean") ssl.enabled = false;
    if (typeof ssl.managed_by_libreqos !== "boolean") ssl.managed_by_libreqos = false;
    if (typeof ssl.external_hostname !== "string" && ssl.external_hostname !== null) {
        ssl.external_hostname = null;
    }

    const normalizeMode = (mode) => {
        if (typeof mode !== "string") {
            return "";
        }
        const lowered = mode.trim().toLowerCase();
        if (lowered === "full2") {
            return "full";
        }
        return ["flat", "ap_only", "ap_site", "full"].includes(lowered) ? lowered : "";
    };
    const rawTopologyMode = typeof topology.compile_mode === "string"
        ? topology.compile_mode.trim()
        : "";
    if (rawTopologyMode.length === 0) {
        topology.compile_mode = normalizeMode(config.uisp_integration?.strategy)
            || normalizeMode(splynx.strategy)
            || (config.uisp_integration?.enable_uisp ? "full" : "")
            || (splynx.enable_splynx ? "ap_site" : "")
            || "full";
    } else {
        // Keep an unsupported value visible so the selector UI can require an
        // explicit valid choice instead of silently resetting it.
        topology.compile_mode = normalizeMode(rawTopologyMode) || rawTopologyMode;
    }
    return config;
}

export {
    TOPOLOGY_SOURCES,
    activeTopologySourceIntegrations,
    buildTopologyConfigUpdate,
    fillTopologyLockBanner,
    topologyEditorsLocked,
    topologyEditorsLockLinks,
    topologyEditorsLockMessage,
    topologySource,
    topologySourceDefinition,
    topologySourceLabel,
};

/**
 * Make the per-integration enable_* checkbox a read-only display of the
 * selector. Missing sections are left absent (the flag is false); this helper
 * never writes window.config.
 */
export function applyTopologySourceCheckboxState(config) {
    const source = topologySource(config);
    for (const definition of TOPOLOGY_SOURCES) {
        if (!definition.integration || !definition.domId) continue;
        const input = document.getElementById(definition.domId);
        if (!input) continue;
        input.disabled = true;
        input.checked = source === definition.value;
        const wrapper = input.closest(".form-check");
        if (!wrapper) continue;
        let note = wrapper.querySelector(".topology-source-note");
        if (!note) {
            note = document.createElement("div");
            note.className = "form-text topology-source-note";
            wrapper.appendChild(note);
        }
        note.textContent = source === definition.value
            ? t("config.common.topology_source.selected")
            : t("config.common.topology_source.not_active");
    }
}

export function loadConfig(onComplete, onError) {
    sendWsRequest(
        "GetConfig",
        { GetConfig: {} },
        (msg) => {
            const payload = msg && msg.data ? msg.data : {};
            window.config = ensureOptionalConfigSections(payload.config || {});
            window.configView = payload;
            window.configSecretState = payload.secret_state || {};
            window.configSecretClears = {};
            if (onComplete) onComplete(msg);
            setTimeout(() => applyTopologySourceCheckboxState(window.config), 0);
        },
        onError,
    );
}

export function saveConfig(onComplete, onError) {
    const clearSecrets = window.configSecretClears || {};
    const reportError = (msg) => {
        const errorMsg = (msg && msg.message) ? msg.message : t("config.common.request_failed");
        const detail = (msg && typeof msg === "object")
            ? { ...msg, message: errorMsg }
            : { message: errorMsg };
        if (onError) {
            onError(detail);
        } else {
            alert(t("config.common.error.saving", {detail: errorMsg}));
        }
    };
    sendWsRequest(
        "UpdateConfigResult",
        {
            UpdateConfig: {
                config: window.config,
                clear_secrets: clearSecrets,
            },
        },
        (msg) => {
            if (!msg || !msg.ok) {
                reportError(msg);
                return;
            }
            secretBindings.forEach((binding) => {
                const sectionState = secretFieldMap(window.configSecretState || {}, binding.section);
                const inputValue = binding.input.value.trim();
                sectionState[binding.field] = clearSecrets?.[binding.section]?.[binding.field]
                    ? false
                    : (inputValue.length > 0 || sectionState[binding.field]);
                if (window.config?.[binding.section] && typeof window.config[binding.section] === "object") {
                    window.config[binding.section][binding.field] = "";
                }
                binding.input.value = "";
                setSecretClear(binding.section, binding.field, false);
                binding.updateStatus();
            });
            if (onComplete) onComplete(msg);
        },
        reportError,
        {
            timeoutMs: CONFIG_SAVE_TIMEOUT_MS,
            timeoutMessage: t("config.common.timeout.save"),
        },
    );
}

function secretFieldMap(container, section) {
    if (!container[section] || typeof container[section] !== "object") {
        container[section] = {};
    }
    return container[section];
}

export function secretConfigured(section, field) {
    return !!window.configSecretState?.[section]?.[field];
}

export function secretClearMarked(section, field) {
    return !!window.configSecretClears?.[section]?.[field];
}

export function setSecretClear(section, field, clear) {
    if (!window.configSecretClears || typeof window.configSecretClears !== "object") {
        window.configSecretClears = {};
    }
    const sectionMap = secretFieldMap(window.configSecretClears, section);
    if (clear) {
        sectionMap[field] = true;
    } else {
        delete sectionMap[field];
        if (Object.keys(sectionMap).length === 0) {
            delete window.configSecretClears[section];
        }
    }
}

export function secretWillExistAfterSave(section, field, inputId) {
    const input = document.getElementById(inputId);
    const hasReplacement = !!(input && input.value.trim().length > 0);
    if (hasReplacement) {
        return true;
    }
    if (secretClearMarked(section, field)) {
        return false;
    }
    return secretConfigured(section, field);
}

export function bindSecretField({
    section,
    field,
    inputId,
    statusId,
    clearButtonId,
    configuredMessage = t("config.common.secret.stored"),
    emptyMessage = t("config.common.secret.empty"),
}) {
    const input = document.getElementById(inputId);
    const status = document.getElementById(statusId);
    const clearButton = clearButtonId ? document.getElementById(clearButtonId) : null;
    if (!input || !status) {
        return;
    }

    const updateStatus = () => {
        const hasReplacement = input.value.trim().length > 0;
        const configured = secretConfigured(section, field);
        const clearing = secretClearMarked(section, field);

        if (hasReplacement) {
            status.textContent = t("config.common.secret.replacing");
        } else if (clearing) {
            status.textContent = t("config.common.secret.clearing");
        } else if (configured) {
            status.textContent = configuredMessage;
        } else {
            status.textContent = emptyMessage;
        }

        if (clearButton) {
            clearButton.disabled = !configured && !hasReplacement && !clearing;
        }
    };

    input.addEventListener("input", () => {
        if (input.value.trim().length > 0) {
            setSecretClear(section, field, false);
        }
        updateStatus();
    });

    if (clearButton) {
        clearButton.addEventListener("click", () => {
            input.value = "";
            setSecretClear(section, field, secretConfigured(section, field));
            updateStatus();
        });
    }

    secretBindings.push({
        section,
        field,
        input,
        updateStatus,
    });
    updateStatus();
}

export function saveNetworkAndDevices(network_json, shaped_devices, onComplete, onError) {
    if (!network_json || typeof network_json !== "object") {
        alert(t("config.common.validation.invalid_network"));
        return;
    }
    if (!Array.isArray(shaped_devices)) {
        alert(t("config.common.validation.invalid_devices"));
        return;
    }

    const validationErrors = [];
    const validNodes = validNodeList(network_json);
    shaped_devices.forEach((device, index) => {
        if (!device.circuit_id || device.circuit_id.trim() === "") {
            validationErrors.push(t("config.common.validation.device_circuit", {index: index + 1}));
        }
        if (!device.device_id || device.device_id.trim() === "") {
            validationErrors.push(t("config.common.validation.device_id", {index: index + 1}));
        }
        if (
            device.parent_node &&
            validNodes.length > 0 &&
            !validNodes.includes(device.parent_node)
        ) {
            validationErrors.push(
                t("config.common.validation.device_parent", {
                    index: index + 1,
                    node: device.parent_node,
                }),
            );
        }

        const dmin = parseFloat(device.download_min_mbps);
        const umin = parseFloat(device.upload_min_mbps);
        const dmax = parseFloat(device.download_max_mbps);
        const umax = parseFloat(device.upload_max_mbps);
        if (
            Number.isNaN(dmin) ||
            Number.isNaN(umin) ||
            Number.isNaN(dmax) ||
            Number.isNaN(umax)
        ) {
            validationErrors.push(
                t("config.common.validation.device_bandwidth", {index: index + 1}),
            );
        } else {
            if (dmin < 0.1 || umin < 0.1) {
                validationErrors.push(t("config.common.validation.device_min_rates", {index: index + 1}));
            }
            if (dmax < 0.2 || umax < 0.2) {
                validationErrors.push(t("config.common.validation.device_max_rates", {index: index + 1}));
            }
        }
    });

    if (validationErrors.length > 0) {
        alert(`${t("config.common.validation.header")}\n${validationErrors.join("\n")}`);
        return;
    }

    sendWsRequest(
        "UpdateNetworkAndDevicesResult",
        { UpdateNetworkAndDevices: { network_json, shaped_devices } },
        (msg) => {
            if (onComplete) onComplete(!!msg.ok, msg.message);
        },
        (msg) => {
            const errorMsg = msg && msg.message ? msg.message : t("config.common.request_failed");
            if (onComplete) onComplete(false, errorMsg);
            if (onError) {
                onError(msg);
            } else {
                alert(t("config.common.error.saving", {detail: errorMsg}));
            }
        },
    );
}

export function saveNetworkJsonOnly(network_json, onComplete, onError) {
    if (!network_json || typeof network_json !== "object") {
        alert(t("config.common.validation.invalid_network"));
        return;
    }

    sendWsRequest(
        "UpdateNetworkJsonOnlyResult",
        { UpdateNetworkJsonOnly: { network_json } },
        (msg) => {
            if (onComplete) onComplete(!!msg.ok, msg.message);
        },
        (msg) => {
            const errorMsg = (msg && msg.message) ? msg.message : t("config.common.request_failed");
            if (onComplete) onComplete(false, errorMsg);
            if (onError) {
                onError(msg);
            } else {
                alert(t("config.common.error.saving_network", {detail: errorMsg}));
            }
        },
    );
}

export function adminCheck(onComplete, onError) {
    sendWsRequest(
        "AdminCheck",
        { AdminCheck: {} },
        (msg) => {
            if (onComplete) onComplete(!!msg.ok);
        },
        onError,
    );
}

export function listNics(onComplete, onError) {
    sendWsRequest(
        "ListNics",
        { ListNics: {} },
        (msg) => {
            if (onComplete) onComplete(msg.data || []);
        },
        onError,
    );
}

export function loadQooProfiles(onComplete, onError) {
    sendWsRequest(
        "QooProfiles",
        { QooProfiles: {} },
        (msg) => {
            if (onComplete) onComplete(msg.data || null);
        },
        onError,
    );
}

export function loadNetworkJson(onComplete, onError) {
    sendWsRequest(
        "NetworkJson",
        { NetworkJson: {} },
        (msg) => {
            if (onComplete) onComplete(msg.data);
        },
        onError,
    );
}

export function loadAllShapedDevices(onComplete, onError) {
    const pageSize = 250;
    const rows = [];

    const loadPage = (page) => {
        sendWsRequest(
            "ShapedDevicesPage",
            { ShapedDevicesPage: { query: { page, page_size: pageSize } } },
            (msg) => {
                const data = msg && msg.data ? msg.data : {};
                const pageRows = Array.isArray(data.rows) ? data.rows : [];
                rows.push(...pageRows);
                const totalRows = Number.isFinite(Number(data.total_rows))
                    ? Math.max(0, Math.trunc(Number(data.total_rows)))
                    : rows.length;
                if (rows.length >= totalRows || pageRows.length < pageSize) {
                    if (onComplete) onComplete(rows);
                    return;
                }
                loadPage(page + 1);
            },
            onError,
        );
    };

    loadPage(0);
}

export function loadShapedDevicesPage(query, onComplete, onError) {
    sendWsRequest(
        "ShapedDevicesPage",
        { ShapedDevicesPage: { query } },
        (msg) => {
            if (onComplete) onComplete(msg.data || null);
        },
        onError,
    );
}

export function getShapedDevice(deviceId, onComplete, onError) {
    sendWsRequest(
        "GetShapedDeviceResult",
        { GetShapedDevice: { device_id: deviceId } },
        (msg) => {
            if (onComplete) onComplete(msg);
        },
        onError,
    );
}

export function createShapedDevice(device, onComplete, onError) {
    sendWsRequest(
        "CreateShapedDeviceResult",
        { CreateShapedDevice: { device } },
        (msg) => {
            if (onComplete) onComplete(msg);
        },
        onError,
    );
}

export function updateShapedDevice(originalDeviceId, device, onComplete, onError) {
    sendWsRequest(
        "UpdateShapedDeviceResult",
        { UpdateShapedDevice: { original_device_id: originalDeviceId, device } },
        (msg) => {
            if (onComplete) onComplete(msg);
        },
        onError,
    );
}

export function deleteShapedDevice(deviceId, onComplete, onError) {
    sendWsRequest(
        "DeleteShapedDeviceResult",
        { DeleteShapedDevice: { device_id: deviceId } },
        (msg) => {
            if (onComplete) onComplete(msg);
        },
        onError,
    );
}

export function loadCircuitDirectoryPage(query, onComplete, onError) {
    sendWsRequest(
        "CircuitDirectoryPage",
        { CircuitDirectoryPage: { query } },
        (msg) => {
            if (onComplete) onComplete(msg.data || null);
        },
        onError,
    );
}

export function loadAllCircuitDirectoryRows(onComplete, onError) {
    const pageSize = 250;
    const rows = [];

    const loadPage = (page) => {
        loadCircuitDirectoryPage(
            { page, page_size: pageSize },
            (data) => {
                const pageRows = Array.isArray(data?.rows) ? data.rows : [];
                rows.push(...pageRows);
                const totalRows = Number.isFinite(Number(data?.total_rows))
                    ? Math.max(0, Math.trunc(Number(data.total_rows)))
                    : rows.length;
                if (rows.length >= totalRows || pageRows.length < pageSize) {
                    if (onComplete) onComplete(rows);
                    return;
                }
                loadPage(page + 1);
            },
            onError,
        );
    };

    loadPage(0);
}

export function loadNodeDirectory(onComplete, onError) {
    sendWsRequest(
        "NodeDirectory",
        { NodeDirectory: {} },
        (msg) => {
            if (onComplete) onComplete(msg.data || []);
        },
        onError,
    );
}

export function getUsers(onComplete, onError) {
    sendWsRequest(
        "GetUsers",
        { GetUsers: {} },
        (msg) => {
            if (onComplete) onComplete(msg.data || []);
        },
        onError,
    );
}

export function addUser(payload, onComplete, onError) {
    sendWsRequest(
        "AddUserResult",
        { AddUser: payload },
        (msg) => {
            if (onComplete) onComplete(msg);
        },
        onError,
    );
}

export function updateUser(payload, onComplete, onError) {
    sendWsRequest(
        "UpdateUserResult",
        { UpdateUser: payload },
        (msg) => {
            if (onComplete) onComplete(msg);
        },
        onError,
    );
}

export function deleteUser(payload, onComplete, onError) {
    sendWsRequest(
        "DeleteUserResult",
        { DeleteUser: payload },
        (msg) => {
            if (onComplete) onComplete(msg);
        },
        onError,
    );
}

export function validNodeList(network_json) {
    let nodes = [];

    function iterate(data, level) {
        for (const [key, value] of Object.entries(data)) {
            nodes.push(key);
            if (value.children != null)
                iterate(value.children, level+1);
        }
    }

    iterate(network_json, 0);

    return nodes;
}

// The settings nav, grouped so an operator can tell where to start. Every
// config page renders this menu, so its labels live in the shared
// `config.common` namespace. The page ids, hrefs and grouping come from
// `config_menu_data.mjs` (the search index generator reads the same inventory);
// the label keys stay literal here because the i18n menu contract pins them in
// this file, and product names stay literal in both locales.
export {configMenuIntegrationPages} from "./config_menu_data.mjs";

const INTEGRATION_PAGES = configMenuIntegrationPages();
const INTEGRATION_PAGE_IDS = INTEGRATION_PAGES.map((page) => page.id);

const MENU_ITEM_LABELS = {
    general: t("config.common.menu.general"),
    users: t("config.common.menu.users"),
    ssl: t("config.common.menu.ssl"),
    maintenance: t("config.common.menu.maintenance"),
    lts: t("config.common.menu.lts"),
    interface: t("config.common.menu.interface"),
    dataplane: t("config.common.menu.dataplane"),
    iprange: t("config.common.menu.iprange"),
    integration: t("config.common.menu.integration"),
    libreqos_network: t("config.common.menu.libreqos_network"),
    network: t("config.common.menu.network"),
    devices: t("config.common.menu.devices"),
    dynamic_circuits: t("config.common.menu.dynamic_circuits"),
    radius_accounting: t("config.common.menu.radius_accounting"),
    integrations: t("config.common.menu.integrations"),
    queues: t("config.common.menu.queues"),
    tuning: t("config.common.menu.tuning"),
    rtt: t("config.common.menu.rtt"),
    flows: t("config.common.menu.flows"),
    peer_coordination: t("config.common.menu.peer_coordination"),
};

const MENU_GROUP_LABELS = {
    system: t("config.common.menu.group.system"),
    network: t("config.common.menu.group.network"),
    subscribers: t("config.common.menu.group.subscribers"),
    integrations: t("config.common.menu.group.integrations"),
    shaping: t("config.common.menu.group.shaping"),
};

/**
 * The rail groups with their labels translated, and each item's active state
 * resolved for this page (a vendor page activates its hub through activeIds).
 * @param {string} currentPage
 * @returns {{id: string, label: string, items: object[]}[]}
 */
export function configMenuGroups(currentPage) {
    return configMenuStructure(currentPage).map((group) => ({
        id: group.id,
        // A group id without a label key shows its id, as the items do: a
        // renamed group must not render the string "undefined" as a heading.
        label: MENU_GROUP_LABELS[group.id] ?? group.id,
        items: group.items.map((item) => {
            // The Integrations hub lights up for every vendor page too, so its
            // ids are composed once and the flag is read from the same object.
            const activeIds = item.id === "integrations" ? INTEGRATION_PAGE_IDS : item.activeIds;
            const resolved = {...item, text: MENU_ITEM_LABELS[item.id] ?? item.text, activeIds};
            return {...resolved, active: configMenuItemActive(resolved, currentPage)};
        }),
    }));
}

function configMenuItemActive(item, currentPage) {
    return item.id === currentPage || (item.activeIds || []).includes(currentPage);
}

// The rail's live controller: rendering replaces its contents, so every render
// re-mounts the interactions and re-applies the source state to the new DOM.
let railController = null;

/**
 * Mounts the settings rail into a page and wires it to the config.
 *
 * Every browser object and the socket request are injected, so the wiring the
 * 28 config pages run is the same code a Node test can execute:
 * `renderConfigMenu` supplies the real dependencies.
 * @param {{document: object, window: object, sendWsRequest: Function, currentPage: string}} deps
 * @returns {object|null} The mounted rail controller, or null when none mounted.
 */
export function mountConfigMenu({document: doc, window: win, sendWsRequest: send, currentPage}) {
    const groups = configMenuGroups(currentPage);

    // Find the container element and inject the menu into the sticky left settings rail
    const container = doc.getElementById('configMenuContainer');
    if (container) {
        container.classList.add('lqos-settings-rail');
        railController = mountConfigMenuRail(container, {groups});
        const parent = container.parentElement;
        if (parent && !parent.classList.contains('lqos-settings-shell')) {
            const shell = doc.createElement('div');
            shell.className = 'lqos-settings-shell';
            const main = doc.createElement('div');
            main.className = 'lqos-settings-main';
            parent.insertBefore(shell, container);
            shell.appendChild(container);
            shell.appendChild(main);
            const siblings = Array.from(parent.children);
            for (const el of siblings) {
                if (el === shell || el.tagName === 'SCRIPT' || el.classList.contains('modal')) {
                    continue;
                }
                main.appendChild(el);
            }
        }
    } else {
        // If no specific container, mount the rail at the beginning of the body
        const fallback = doc.createElement('div');
        fallback.className = 'lqos-settings-rail';
        doc.body.insertBefore(fallback, doc.body.firstChild);
        railController = mountConfigMenuRail(fallback, {groups});
    }

    // A page that already loaded the config shows its state immediately; the
    // request below repeats it for the pages that never load one.
    if (win.configView) {
        applyConfigMenuSourceState(win.config || {});
    }

    // The menu asks for the config itself so every settings page shows the same
    // state, including pages that never load the config.
    send(
        "GetConfig",
        { GetConfig: {} },
        (msg) => applyConfigMenuSourceState(msg?.data?.config || {}),
        () => {},
    );
    return railController;
}

export function renderConfigMenu(currentPage) {
    mountConfigMenu({document, window, sendWsRequest, currentPage});
}

/**
 * Applies the source state to the rail badges and to the search rows already on
 * screen. The search results reuse the same view-only set, so a locked page is
 * locked from either entry point and no request is made to find out.
 * @param {object} config
 */
export function applyConfigMenuSourceState(config) {
    if (typeof document === "undefined") return;
    if (!railController) return;
    railController.applySourceState(configMenuSourceState(config));
}
