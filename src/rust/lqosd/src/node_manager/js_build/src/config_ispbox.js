import {
    bindSecretField,
    loadConfig,
    renderConfigMenu,
    saveConfig,
    secretWillExistAfterSave,
} from "./config/config_helper";
import {t} from "./i18n/index.js";

function validateConfig() {
    const enabled = document.getElementById("enableIspbox").checked;
    if (!enabled) {
        return true;
    }

    if (!secretWillExistAfterSave("ispbox_integration", "api_key", "ispboxApiKey")) {
        alert(t("config.ispbox.validation.key_required"));
        return false;
    }

    const urlValue = document.getElementById("ispboxApiUrl").value.trim();
    if (!urlValue) {
        alert(t("config.ispbox.validation.url_required"));
        return false;
    }

    try {
        new URL(urlValue);
    } catch (_) {
        alert(t("config.ispbox.validation.url_invalid"));
        return false;
    }

    const timeout = parseInt(document.getElementById("ispboxTimeout").value, 10);
    if (Number.isNaN(timeout) || timeout <= 0) {
        alert(t("config.ispbox.validation.timeout_positive"));
        return false;
    }

    return true;
}

function updateConfig() {
    window.config.ispbox_integration = {
        enable_ispbox: document.getElementById("enableIspbox").checked,
        api_key: document.getElementById("ispboxApiKey").value.trim(),
        api_url: document.getElementById("ispboxApiUrl").value.trim(),
        timeout_secs: parseInt(document.getElementById("ispboxTimeout").value, 10) || 60
    };
}

renderConfigMenu('ispbox');

loadConfig(() => {
    if (!window.config) {
        // translatable: false — "Configuration not loaded" is a console diagnostic, never rendered
        console.error("Configuration not loaded");
        return;
    }

    const cfg = window.config.ispbox_integration ?? {};
    document.getElementById("enableIspbox").checked = cfg.enable_ispbox ?? false;
    document.getElementById("ispboxApiUrl").value = cfg.api_url ?? "";
    document.getElementById("ispboxTimeout").value = cfg.timeout_secs ?? 60;
    bindSecretField({
        section: "ispbox_integration",
        field: "api_key",
        inputId: "ispboxApiKey",
        statusId: "ispboxApiKeyStatus",
        clearButtonId: "clearIspboxApiKey",
    });
    document.getElementById("saveIspbox").addEventListener('click', () => {
        if (validateConfig()) {
            updateConfig();
            saveConfig(() => alert(t("config.ispbox.saved")));
        }
    });
});
