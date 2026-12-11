import {loadConfig, renderConfigMenu, saveConfig, sendWsRequest} from "./config/config_helper";
import {
    crossesMidnight,
    minutesInZone,
    parseHhmm,
    timeZoneOptions,
    windowOpenAt,
} from "./config/maintenance_window.mjs";
import {formatDateTime} from "./i18n/format.js";
import {t} from "./i18n/index.js";

// The Maintenance Window page (`[maintenance_window]`, bead lqos-8h8): the
// schedule, whether it is open now, what is held, and the two operator
// overrides lqosd already accepts (apply-now and a time-boxed open).

const DEFAULT_FORCE_HOURS = 24;

function byId(id) {
    return document.getElementById(id);
}

function setText(id, text) {
    const element = byId(id);
    if (element) element.textContent = text;
}

function fillTimezones(current) {
    const select = byId("mwTimezone");
    select.textContent = "";
    const local = document.createElement("option");
    local.value = "";
    local.textContent = t("config.maintenance.timezone_server");
    select.appendChild(local);
    for (const zone of timeZoneOptions(current)) {
        const option = document.createElement("option");
        option.value = zone;
        option.textContent = zone;
        select.appendChild(option);
    }
    select.value = current || "";
}

function scheduleNote() {
    const start = parseHhmm(byId("mwStart").value);
    const end = parseHhmm(byId("mwEnd").value);
    if (start === null || end === null) {
        setText("mwScheduleNote", "");
        return;
    }
    if (start === end) {
        setText("mwScheduleNote", t("config.maintenance.schedule.zero_length"));
    } else if (crossesMidnight(start, end)) {
        setText("mwScheduleNote", t("config.maintenance.schedule.crosses_midnight"));
    } else {
        setText("mwScheduleNote", "");
    }
}

function renderOpenState(windowConfig) {
    if (!windowConfig.enabled) {
        setText("mwOpenState", t("config.maintenance.status.disabled"));
        return;
    }
    const start = parseHhmm(windowConfig.start_local);
    const end = parseHhmm(windowConfig.end_local);
    const zone = (windowConfig.timezone || "").trim();
    if (start === null || end === null) {
        setText("mwOpenState", t("config.maintenance.status.invalid"));
        return;
    }
    if (start === end) {
        setText("mwOpenState", t("config.maintenance.schedule.zero_length"));
        return;
    }
    const range = {start: windowConfig.start_local, end: windowConfig.end_local};
    if (!zone) {
        setText("mwOpenState", t("config.maintenance.status.server_time", range));
        return;
    }
    const now = minutesInZone(new Date(), zone);
    if (now === null) {
        setText("mwOpenState", t("config.maintenance.status.unknown_zone", {...range, zone}));
        return;
    }
    setText("mwOpenState", windowOpenAt(start, end, now)
        ? t("config.maintenance.status.open", {...range, zone})
        : t("config.maintenance.status.closed", {...range, zone}));
}

function renderHeld(snapshot) {
    const held = snapshot?.deferred_maintenance;
    if (!held) {
        setText("mwHeldState", t("config.maintenance.status.nothing_held"));
        byId("mwApplyNow").disabled = true;
        return;
    }
    byId("mwApplyNow").disabled = false;
    setText("mwHeldState", t("config.maintenance.status.held", {
        count: held.held_ops ?? 0,
        since: formatDateTime(new Date((held.first_deferred_unix ?? 0) * 1000)),
    }));
}

function refreshHeld() {
    sendWsRequest(
        "BridgeConvergence",
        {BridgeConvergence: {}},
        (msg) => renderHeld(msg?.data),
        () => setText("mwHeldState", t("config.maintenance.status.unavailable")),
    );
}

function sendOverride(applyNow, breakGlassMinutes) {
    setText("mwActionResult", t("config.maintenance.actions.sending"));
    sendWsRequest(
        "BridgeMaintenanceOverride",
        {BridgeMaintenanceOverride: {apply_now: applyNow, break_glass_minutes: breakGlassMinutes}},
        (msg) => {
            setText("mwActionResult", msg?.ok
                ? t("config.maintenance.actions.accepted")
                : t("config.maintenance.actions.rejected", {reason: msg?.message || ""}));
            setTimeout(refreshHeld, 3000);
        },
        () => setText("mwActionResult", t("config.maintenance.actions.failed")),
    );
}

function validate() {
    if (!byId("mwEnabled").checked) return true;
    if (parseHhmm(byId("mwStart").value) === null || parseHhmm(byId("mwEnd").value) === null) {
        alert(t("config.maintenance.validation.time"));
        return false;
    }
    const hours = Number(byId("mwForceHours").value);
    if (!Number.isInteger(hours) || hours < 1) {
        alert(t("config.maintenance.validation.force_hours"));
        return false;
    }
    return true;
}

function updateConfig() {
    const existing = window.config.maintenance_window || {};
    window.config.maintenance_window = {
        ...existing,
        enabled: byId("mwEnabled").checked,
        start_local: byId("mwStart").value,
        end_local: byId("mwEnd").value,
        timezone: byId("mwTimezone").value,
        force_apply_hours: Number(byId("mwForceHours").value),
    };
}

renderConfigMenu("maintenance");

loadConfig(() => {
    const windowConfig = window.config?.maintenance_window || {};
    byId("mwEnabled").checked = windowConfig.enabled ?? true;
    byId("mwStart").value = windowConfig.start_local || "03:00";
    byId("mwEnd").value = windowConfig.end_local || "04:00";
    byId("mwForceHours").value = windowConfig.force_apply_hours ?? DEFAULT_FORCE_HOURS;
    fillTimezones(windowConfig.timezone || "");
    scheduleNote();
    renderOpenState({
        enabled: windowConfig.enabled ?? true,
        start_local: byId("mwStart").value,
        end_local: byId("mwEnd").value,
        timezone: windowConfig.timezone || "",
    });
    refreshHeld();

    byId("mwStart").addEventListener("input", scheduleNote);
    byId("mwEnd").addEventListener("input", scheduleNote);
    byId("mwApplyNow").addEventListener("click", () => {
        if (confirm(t("config.maintenance.actions.apply_now_confirm"))) sendOverride(true, null);
    });
    byId("mwBreakGlass").addEventListener("click", () => {
        const minutes = Number(byId("mwBreakGlassMinutes").value);
        if (!Number.isInteger(minutes) || minutes < 1 || minutes > 1440) {
            alert(t("config.maintenance.validation.minutes"));
            return;
        }
        if (confirm(t("config.maintenance.actions.open_confirm", {minutes}))) sendOverride(false, minutes);
    });
    byId("saveButton").addEventListener("click", () => {
        if (!validate()) return;
        updateConfig();
        saveConfig(() => {
            alert(t("config.maintenance.saved"));
            renderOpenState(window.config.maintenance_window);
        });
    });
});
