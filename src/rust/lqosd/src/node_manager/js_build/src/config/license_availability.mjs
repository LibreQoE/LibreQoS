// License & Services hardware and entitlement rendering: the mapped-circuit
// limit and availability alert, plus the Hardware ID row and its Copy action,
// all driven by the server's `LtsCapabilitiesSummary` payload. The alert and
// hardware controls are parameters so a test can witness every branch with a
// plain object standing in for them.

import {t, tHtml} from "../i18n/index.js";
import {formatNumber} from "../i18n/format.js";
import {copyReadonlyValue} from "./clipboard.mjs";

// `license_state` is the numeric `LtsStatus` the server sends
// (lts2_sys/shared_types.rs): Invalid (0) is the unlicensed state — the
// effective-license default and the load_config-failure fallback both land
// there. The cap-notice decision reads that payload field, not the English
// `authority_label` display text beside it.
const LICENSE_STATE_INVALID = 0;

// The unlicensed notice funnels to the licence channel's entry page.
const BUY_LICENSE_URL = "lts_trial.html";
const HIDDEN = "d-none";

/**
 * The mapped-circuit limit as the page shows it: a formatted number, or the
 * localized "unlimited" when the license sets no cap.
 * @param {number|null} limit The payload's `mapped_circuit_limit`.
 * @returns {string}
 */
export function formatMappedCircuitLimit(limit) {
    if (limit === null || limit === undefined) {
        return t("config.lts.status.unlimited");
    }
    return formatNumber(Number(limit));
}

/**
 * Renders the availability alert for one capability payload. The unlicensed
 * notice is the only branch with markup — its funnel link needs `tHtml` — so
 * it renders and returns, while the plain-sentence branches keep
 * `textContent`. The alert is hidden exactly when it carries no message.
 *
 * @param {Element} alertElement The `#licenseAvailabilityAlert` element.
 * @param {object} capabilities An `LtsCapabilitiesSummary`-shaped payload.
 * @returns {void}
 */
export function renderAvailabilityAlert(alertElement, capabilities) {
    if (
        capabilities.license_state === LICENSE_STATE_INVALID
        && capabilities.mapped_circuit_limit !== null
        && capabilities.mapped_circuit_limit !== undefined
    ) {
        alertElement.innerHTML = tHtml("config.lts.alert.unlicensed_cap", {
            limit: formatMappedCircuitLimit(capabilities.mapped_circuit_limit),
            url: BUY_LICENSE_URL,
        });
        alertElement.classList.remove(HIDDEN);
        return;
    }

    let message = "";
    if (
        !capabilities.control_service_reachable
        && (capabilities.can_use_support_tickets || capabilities.can_use_chatbot)
    ) {
        message = t("config.lts.alert.control_unavailable");
    } else if (capabilities.bootstrap_suppressed) {
        message = t("config.lts.alert.bootstrap_suppressed");
    } else if (
        capabilities.bootstrap_intent
        && !capabilities.control_service_reachable
        // translatable: false — "Bootstrap pending" is the authority token the server returns and this branch compares
        && capabilities.authority_label === "Bootstrap pending"
    ) {
        message = t("config.lts.alert.bootstrap_pending");
    }

    if (message) {
        alertElement.textContent = message;
        alertElement.classList.remove(HIDDEN);
    } else {
        alertElement.textContent = "";
        alertElement.classList.add(HIDDEN);
    }
}

const HARDWARE_ID_COPY_RESET_MS = 1500;

/**
 * Renders the Hardware ID row from the capability payload. The row is never
 * hidden: a host with no usable fingerprint shows the translated "unavailable"
 * placeholder with copying disabled, so the operator can tell an absent ID
 * apart from a page that failed to load.
 *
 * @param {{classList: object}} rowElement The `#hardwareIdRow` element.
 * @param {{value: string, placeholder: string}} inputElement The read-only field.
 * @param {{disabled: boolean}} copyButton The Copy button.
 * @param {object} capabilities An `LtsCapabilitiesSummary`-shaped payload.
 * @returns {void}
 */
export function renderHardwareId(rowElement, inputElement, copyButton, capabilities) {
    const hardwareId = typeof capabilities?.hardware_id === "string" ? capabilities.hardware_id : "";
    inputElement.value = hardwareId;
    inputElement.placeholder = hardwareId
        ? ""
        : t("config.lts.status.hardware_id_unavailable");
    copyButton.disabled = hardwareId.length === 0;
    rowElement.classList.remove(HIDDEN);
}

function copyHardwareIdValue(input) {
    return copyReadonlyValue(input, {
        emptyMessage: t("config.lts.status.hardware_id_copy_empty"),
        manualMessage: t("config.lts.status.hardware_id_copy_failed_manual"),
    });
}

/**
 * Copies the hardware ID and reports the outcome on the row's own controls.
 *
 * Returns the message the page should alert on failure, or `""` on success.
 * The label reset is scheduled through a parameter so a test can run it.
 *
 * @param {{input: object, button: object, status: {textContent: string},
 *          copy?: Function, schedule?: Function}} controls
 * @returns {Promise<string>}
 */
export async function copyHardwareId({
    input,
    button,
    status,
    copy = copyHardwareIdValue,
    schedule = setTimeout,
}) {
    const idleLabel = button.innerHTML;
    try {
        await copy(input);
    } catch (error) {
        status.textContent = "";
        return error instanceof Error ? error.message : t("config.lts.status.hardware_id_copy_failed");
    }
    status.textContent = t("config.lts.status.hardware_id_copied_status");
    button.innerHTML = `<i class="fa fa-check me-1"></i> ${t("config.lts.status.hardware_id_copied")}`;
    schedule(() => {
        button.innerHTML = idleLabel;
    }, HARDWARE_ID_COPY_RESET_MS);
    return "";
}
