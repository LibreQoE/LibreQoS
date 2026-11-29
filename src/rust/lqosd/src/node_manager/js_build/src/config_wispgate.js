import {
    bindSecretField,
    loadConfig,
    renderConfigMenu,
    saveConfig,
    secretWillExistAfterSave,
} from "./config/config_helper";
import {t} from "./i18n/index.js";

function validateConfig() {
    // Validate required fields when enabled
    if (document.getElementById("enableWispgate").checked) {
        if (!secretWillExistAfterSave("wispgate_integration", "wispgate_api_token", "wispgate_api_token")) {
            alert(t("config.wispgate.validation.key_required"));
            return false;
        }

        const apiUrl = document.getElementById("wispgate_api_url").value.trim();
        if (!apiUrl) {
            alert(t("config.wispgate.validation.url_required"));
            return false;
        }
        try {
            new URL(apiUrl);
        } catch {
            alert(t("config.wispgate.validation.url_invalid"));
            return false;
        }
    }
    return true;
}

function updateConfig() {
    // Update only the powercode_integration section
    window.config.wispgate_integration = {
        enable_wispgate: document.getElementById("enableWispgate").checked,
        wispgate_api_token: document.getElementById("wispgate_api_token").value.trim(),
        wispgate_api_url: document.getElementById("wispgate_api_url").value.trim()
    };
}

// Render the configuration menu
renderConfigMenu('wispgate');

loadConfig(() => {
    // window.config now contains the configuration.
    // Populate form fields with config values
    if (window.config && window.config.wispgate_integration) {
        const wispgateIntegration = window.config.wispgate_integration;

        // Boolean field
        document.getElementById("enableWispgate").checked =
            wispgateIntegration.enable_wispgate ?? false;

        // String fields
        bindSecretField({
            section: "wispgate_integration",
            field: "wispgate_api_token",
            inputId: "wispgate_api_token",
            statusId: "wispgateApiTokenStatus",
            clearButtonId: "clearWispgateApiToken",
        });
        document.getElementById("wispgate_api_url").value =
            wispgateIntegration.wispgate_api_url ?? "";

        // Add save button click handler
        document.getElementById('saveButton').addEventListener('click', () => {
            if (validateConfig()) {
                updateConfig();
                saveConfig(() => {
                    alert(t("config.wispgate.saved"));
                });
            }
        });
    }
});
