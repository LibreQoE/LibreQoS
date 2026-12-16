import {
    bindSecretField,
    loadConfig,
    renderConfigMenu,
    saveConfig,
    secretWillExistAfterSave,
} from "./config/config_helper.js";
import {parseIpv4Address, parseIpv6Address} from "./config/shaped_device_wire.mjs";
import {t} from "./i18n/index.js";

const DEFAULT_PORT = 9736;
const MIN_PORT = 1;
const MAX_PORT = 65535;
const MIN_SHARED_KEY_BYTES = 32;
const SECTION = "peer_coordination";

function bytesToGroups(bytes) {
    const groups = [];
    for (let index = 0; index < bytes.length; index += 2) {
        groups.push((bytes[index] << 8) | bytes[index + 1]);
    }
    return groups;
}

function isIpv4Mapped(bytes) {
    for (let index = 0; index < 10; index += 1) {
        if (bytes[index] !== 0) return false;
    }
    return bytes[10] === 0xff && bytes[11] === 0xff;
}

function formatIpv6(groups) {
    let bestStart = -1;
    let bestLength = 0;
    let index = 0;
    while (index < 8) {
        if (groups[index] !== 0) {
            index += 1;
            continue;
        }
        let end = index;
        while (end < 8 && groups[end] === 0) end += 1;
        const length = end - index;
        if (length > bestLength && length >= 2) {
            bestStart = index;
            bestLength = length;
        }
        index = end;
    }

    const hex = groups.map((group) => group.toString(16));
    if (bestStart < 0) return hex.join(":");
    const head = hex.slice(0, bestStart).join(":");
    const tail = hex.slice(bestStart + bestLength).join(":");
    if (head && tail) return `${head}::${tail}`;
    if (head) return `${head}::`;
    if (tail) return `::${tail}`;
    return "::";
}

function parsePeerAddress(text) {
    if (text.includes(":")) {
        const bytes = parseIpv6Address(text);
        if (!bytes) return null;
        if (isIpv4Mapped(bytes)) {
            const octets = bytes.slice(12);
            return {
                canonical: octets.join("."),
                unspecified: octets.every((octet) => octet === 0),
            };
        }
        const groups = bytesToGroups(bytes);
        return {
            canonical: formatIpv6(groups),
            unspecified: groups.every((group) => group === 0),
        };
    }
    const octets = parseIpv4Address(text);
    if (!octets) return null;
    return {
        canonical: octets.join("."),
        unspecified: octets.every((octet) => octet === 0),
    };
}

/**
 * Parse the textarea's one-address-per-line list into canonical peer strings.
 * Blank lines are skipped; malformed, duplicate and unspecified addresses are
 * reported with their 1-based line number so the page can name the bad row.
 */
export function parsePeerList(text) {
    const lines = String(text ?? "").split(/\r\n|\r|\n/);
    const peers = [];
    const seen = new Set();
    for (let index = 0; index < lines.length; index += 1) {
        const value = lines[index].trim();
        if (!value) continue;
        const parsed = parsePeerAddress(value);
        if (!parsed) return {ok: false, reason: "invalid", value, line: index + 1};
        if (parsed.unspecified) {
            return {ok: false, reason: "unspecified", value, line: index + 1};
        }
        if (seen.has(parsed.canonical)) {
            return {ok: false, reason: "duplicate", value, line: index + 1};
        }
        seen.add(parsed.canonical);
        peers.push(parsed.canonical);
    }
    return {ok: true, peers};
}

/** Parse the port field as an integer in 1..65535, or null when invalid. */
export function parsePort(raw) {
    const text = String(raw ?? "").trim();
    if (!/^\d+$/.test(text)) return null;
    const port = Number(text);
    if (!Number.isInteger(port) || port < MIN_PORT || port > MAX_PORT) return null;
    return port;
}

/** Defaults for a configuration that omits the optional section. */
export function defaultPeerCoordinationConfig() {
    return {
        enabled: false,
        shared_key: "",
        peers: [],
        port: DEFAULT_PORT,
    };
}

/**
 * Ensure window.config has a usable peer_coordination section, filling absent
 * or partial fields with the server's defaults while preserving unknown keys.
 */
export function ensurePeerCoordinationSection(config) {
    if (!config || typeof config !== "object") {
        return defaultPeerCoordinationConfig();
    }
    if (!config[SECTION] || typeof config[SECTION] !== "object" || Array.isArray(config[SECTION])) {
        config[SECTION] = defaultPeerCoordinationConfig();
    }
    const section = config[SECTION];
    if (typeof section.enabled !== "boolean") section.enabled = false;
    if (typeof section.shared_key !== "string") section.shared_key = "";
    if (!Array.isArray(section.peers)) section.peers = [];
    if (
        section.port === undefined
        || section.port === null
        || section.port === ""
        || !Number.isFinite(Number(section.port))
    ) {
        section.port = DEFAULT_PORT;
    }
    return section;
}

function readControls() {
    return {
        enabled: !!document.getElementById("peerCoordinationEnabled")?.checked,
        sharedKey: document.getElementById("peerCoordinationSharedKey")?.value ?? "",
        peerList: parsePeerList(document.getElementById("peerCoordinationPeers")?.value ?? ""),
        port: parsePort(document.getElementById("peerCoordinationPort")?.value),
    };
}

/**
 * Validate the page controls. `notify` defaults to the browser alert and is
 * injectable so tests can capture validation messages without a dialog.
 */
export function validateControls(controls, {notify = (message) => alert(message)} = {}) {
    if (controls.port === null) {
        notify(t("config.peer_coordination.validation.port_invalid"));
        return false;
    }
    if (!controls.peerList.ok) {
        const failure = controls.peerList;
        if (failure.reason === "duplicate") {
            notify(t("config.peer_coordination.validation.peer_duplicate", {
                line: failure.line,
                value: failure.value,
            }));
        } else if (failure.reason === "unspecified") {
            notify(t("config.peer_coordination.validation.peer_unspecified", {
                line: failure.line,
                value: failure.value,
            }));
        } else {
            notify(t("config.peer_coordination.validation.peer_invalid", {
                line: failure.line,
                value: failure.value,
            }));
        }
        return false;
    }
    if (!controls.enabled) return true;
    if (controls.peerList.peers.length === 0) {
        notify(t("config.peer_coordination.validation.peers_required"));
        return false;
    }
    if (!secretWillExistAfterSave(SECTION, "shared_key", "peerCoordinationSharedKey")) {
        notify(t("config.peer_coordination.validation.key_required"));
        return false;
    }
    if (
        controls.sharedKey.trim().length > 0
        && new TextEncoder().encode(controls.sharedKey).length < MIN_SHARED_KEY_BYTES
    ) {
        notify(t("config.peer_coordination.validation.key_too_short"));
        return false;
    }
    return true;
}

/**
 * Apply the controls to `targetConfig` (defaults to window.config), creating
 * the section and config container when absent. Returns the written config.
 */
export function updateConfig(controls, targetConfig) {
    let config = targetConfig;
    if (!config || typeof config !== "object") {
        config = window.config && typeof window.config === "object"
            ? window.config
            : (window.config = {});
    }
    const section = ensurePeerCoordinationSection(config);
    section.enabled = controls.enabled;
    // The stored key never comes back from GetConfig: a blank input preserves
    // it server-side and the Clear button records the explicit clear request.
    section.shared_key = controls.sharedKey;
    section.peers = controls.peerList.peers;
    section.port = controls.port;
    return config;
}

/**
 * Bind the loaded config to the form and install the clear/save handlers.
 * `notify` is injectable so tests can capture alerts; the secret helpers run
 * against the current document/window globals.
 */
export function loadUiFromConfig({notify = (message) => alert(message)} = {}) {
    const section = ensurePeerCoordinationSection(window.config);
    document.getElementById("peerCoordinationEnabled").checked = !!section.enabled;
    document.getElementById("peerCoordinationPeers").value = section.peers
        .map((peer) => String(peer ?? "").trim())
        .filter((peer) => peer.length > 0)
        .join("\n");
    document.getElementById("peerCoordinationPort").value = section.port;

    bindSecretField({
        section: SECTION,
        field: "shared_key",
        inputId: "peerCoordinationSharedKey",
        statusId: "peerCoordinationSharedKeyStatus",
        clearButtonId: "clearPeerCoordinationSharedKey",
    });

    document.getElementById("saveButton").addEventListener("click", () => {
        const controls = readControls();
        if (!validateControls(controls, {notify})) return;
        updateConfig(controls);
        saveConfig(() => {
            notify(t("config.peer_coordination.saved"));
        });
    });
}

renderConfigMenu("peer_coordination");
loadConfig(() => {
    loadUiFromConfig();
});
