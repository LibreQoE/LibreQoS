// Local API key dialog: the validation and copy outcomes are user-facing, so
// the words come from the catalog. Key ids, names and tokens never do.

import {t} from "../i18n/index.js";
import {copyReadonlyValue} from "./clipboard.mjs";

export const MAX_LOCAL_API_KEYS = 16;

export function validateLocalApiKeyName(name, existingNames = []) {
    const trimmed = String(name ?? "").trim();
    if (!trimmed) return { ok: false, message: t("config.lts.api_keys.validation.name_required") };
    if (Array.from(trimmed).length > 64) {
        return { ok: false, message: t("config.lts.api_keys.validation.name_too_long") };
    }
    const normalized = trimmed.toLocaleLowerCase();
    if (existingNames.some((entry) => String(entry).trim().toLocaleLowerCase() === normalized)) {
        return { ok: false, message: t("config.lts.api_keys.validation.name_duplicate") };
    }
    return { ok: true, name: trimmed };
}

export function abbreviateLocalApiKeyId(id) {
    const value = String(id ?? "");
    return value.length > 8 ? `${value.slice(0, 8)}…` : value;
}

export function formatLocalApiKeyCreatedAt(createdAtUnix, locale) {
    const seconds = Number(createdAtUnix);
    if (!Number.isFinite(seconds) || seconds <= 0) return t("config.lts.api_keys.created_unknown");
    return new Date(seconds * 1000).toLocaleString(locale);
}

export function clearLocalApiKeyInput(input) {
    input.value = "";
    input.type = "password";
}

export function setLocalApiKeyCreationPending(confirmButton, modalElement, status, pending) {
    confirmButton.disabled = pending;
    if (pending) {
        confirmButton.setAttribute("aria-busy", "true");
    } else {
        confirmButton.removeAttribute("aria-busy");
    }
    for (const button of modalElement.querySelectorAll('[data-bs-dismiss="modal"]')) {
        button.disabled = pending;
    }
    status.className = "small text-secondary mt-3";
    status.textContent = pending ? t("config.lts.api_keys.generating") : "";
}

/** Copy a local API token, with the dialog's own empty/fallback wording. */
export async function copyLocalApiToken(
    input,
    clipboard = globalThis.navigator?.clipboard,
    documentApi = globalThis.document,
    secureContext = globalThis.isSecureContext,
) {
    return copyReadonlyValue(
        input,
        {
            emptyMessage: t("config.lts.api_keys.copy_no_key"),
            manualMessage: t("config.lts.api_keys.copy_failed_manual"),
        },
        clipboard,
        documentApi,
        secureContext,
    );
}
