// The availability alert is the License & Services page's licence funnel: the
// unlicensed notice names the shaping cap and links to lts_trial.html. Every
// branch of `license_availability.mjs` is asserted here, so a regression that
// drops the funnel link, retargets it, or leaks markup between states fails.
//
// The alert element is a plain object that models the DOM contract the helper
// relies on: writing `innerHTML` or `textContent` replaces all children, so
// each write clears the other's previous value.

import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import test from "node:test";
import {
    copyHardwareId,
    formatMappedCircuitLimit,
    renderAvailabilityAlert,
    renderHardwareId,
} from "./license_availability.mjs";
import {clearCatalogs, EN, installCatalogs} from "../../i18n/test_catalogs.mjs";

// LtsStatus discriminants the server sends (lts2_sys/shared_types.rs):
// Invalid is the unlicensed state, Full is a licensed one.
const STATE_INVALID = 0;
const STATE_FULL = 5;

/** A stand-in for `#licenseAvailabilityAlert`, hidden as the markup ships it. */
function fakeAlert() {
    const classes = new Set(["d-none"]);
    let html = "";
    let text = "";
    return {
        classList: {
            add: (name) => classes.add(name),
            remove: (name) => classes.delete(name),
            contains: (name) => classes.has(name),
        },
        get innerHTML() {
            return html;
        },
        set innerHTML(value) {
            html = String(value);
            text = "";
        },
        get textContent() {
            return text;
        },
        set textContent(value) {
            text = String(value);
            html = "";
        },
    };
}

/** A stand-in for `#hardwareIdRow`, hidden as the markup ships it. */
function fakeHardwareRow() {
    const classes = new Set(["d-none"]);
    return {
        classList: {
            add: (name) => classes.add(name),
            remove: (name) => classes.delete(name),
            contains: (name) => classes.has(name),
        },
    };
}

/** A stand-in for the read-only `#hardwareIdValue` field. */
function fakeHardwareInput() {
    return {value: "", placeholder: "", type: "text", focus() {}, select() {}};
}

/** A stand-in for `#copyHardwareId`, with an authored idle label. */
function fakeHardwareButton(label = "idle") {
    return {disabled: false, innerHTML: label};
}

// The unlicensed shape `current_capabilities` reports: no entitlement, so the
// plain branches cannot fire beside it.
const UNLICENSED = {
    license_state: STATE_INVALID,
    authority_label: "Unlicensed",
    control_service_reachable: false,
    bootstrap_intent: false,
    bootstrap_suppressed: false,
    can_use_support_tickets: false,
    can_use_chatbot: false,
    mapped_circuit_limit: 1000,
};

test.beforeEach(() => {
    installCatalogs();
});

test.afterEach(() => {
    clearCatalogs();
});

test("the limit row formats a number and names an absent cap", () => {
    assert.equal(formatMappedCircuitLimit(2500), "2,500");
    assert.equal(formatMappedCircuitLimit(null), EN.messages["config.lts.status.unlimited"]);
    assert.equal(formatMappedCircuitLimit(undefined), EN.messages["config.lts.status.unlimited"]);
});

test("unlicensed with a numeric limit renders the cap notice with the funnel link", () => {
    const alert = fakeAlert();
    renderAvailabilityAlert(alert, {...UNLICENSED, mapped_circuit_limit: 2500});
    assert.ok(alert.innerHTML.includes("2,500"), "the notice must name the formatted limit");
    assert.ok(
        alert.innerHTML.includes("href=\"lts_trial.html\""),
        "the notice must link to the licence channel entry page",
    );
    assert.equal(alert.classList.contains("d-none"), false, "the notice must be visible");

    // Branch order: a payload that would also match the control-unavailable
    // branch still renders the cap notice, so the funnel cannot be masked.
    const masked = fakeAlert();
    renderAvailabilityAlert(masked, {...UNLICENSED, mapped_circuit_limit: 2500, can_use_support_tickets: true});
    assert.ok(masked.innerHTML.includes("href=\"lts_trial.html\""));
    assert.equal(masked.textContent, "", "the cap branch must not fall through to a sentence");
});

test("the cap decision reads license_state, never the authority label", () => {
    // The label is display text: any wording beside an Invalid state still funnels.
    const relabeled = fakeAlert();
    renderAvailabilityAlert(relabeled, {...UNLICENSED, authority_label: "Not the English token"});
    assert.ok(relabeled.innerHTML.includes("href=\"lts_trial.html\""));

    // And the English token alone cannot reach the branch from a licensed state.
    const licensed = fakeAlert();
    renderAvailabilityAlert(licensed, {...UNLICENSED, license_state: STATE_FULL});
    assert.equal(licensed.innerHTML, "", "a licensed state renders no cap notice");
    assert.equal(licensed.classList.contains("d-none"), true);
});

test("the default 1,000 limit renders the cap notice", () => {
    // A restated fixture, not a Rust-side fallback witness: lts2_sys's
    // load_config-failure payload reports the Invalid state with the
    // default 1,000-circuit limit, and this test proves only the JS-side
    // half — an unlicensed payload with that default limit still funnels
    // to the licence channel.
    const alert = fakeAlert();
    renderAvailabilityAlert(alert, {...UNLICENSED});
    assert.ok(alert.innerHTML.includes("1,000"), "the notice must name the default limit");
    assert.ok(alert.innerHTML.includes("href=\"lts_trial.html\""));
    assert.equal(alert.classList.contains("d-none"), false);
});

test("unlicensed without a numeric limit falls through to the plain branches", () => {
    const alert = fakeAlert();
    renderAvailabilityAlert(alert, {...UNLICENSED, mapped_circuit_limit: 2500});
    assert.ok(alert.innerHTML.includes("href=\"lts_trial.html\""));

    // A null or undefined cap means the plain branches take over, and the
    // funnel markup of the previous render must not survive the handover.
    for (const absent of [null, undefined]) {
        renderAvailabilityAlert(alert, {...UNLICENSED, mapped_circuit_limit: absent, can_use_support_tickets: true});
        assert.equal(alert.textContent, EN.messages["config.lts.alert.control_unavailable"]);
        assert.equal(alert.innerHTML, "", "the plain branch must leave no funnel markup behind");
        assert.equal(alert.classList.contains("d-none"), false);
    }

    renderAvailabilityAlert(alert, {...UNLICENSED, mapped_circuit_limit: null, bootstrap_suppressed: true});
    assert.equal(alert.textContent, EN.messages["config.lts.alert.bootstrap_suppressed"]);

    renderAvailabilityAlert(alert, {
        ...UNLICENSED,
        mapped_circuit_limit: null,
        bootstrap_intent: true,
        authority_label: "Bootstrap pending",
    });
    assert.equal(alert.textContent, EN.messages["config.lts.alert.bootstrap_pending"]);

    // No branch applies: the alert empties and hides again.
    renderAvailabilityAlert(alert, {...UNLICENSED, mapped_circuit_limit: null});
    assert.equal(alert.textContent, "");
    assert.equal(alert.innerHTML, "");
    assert.equal(alert.classList.contains("d-none"), true);
});

// The bundle runs DOM setup at import, so the wiring can only be checked
// from source text, like the page contracts. The fetchCapabilities error
// path fetches the same id on its own, so the lookup and the call are pinned
// as one adjacency inside renderAvailability.
test("the License & Services page wires the alert element to the helper", async () => {
    const page = await readFile(new URL("../config_lts.js", import.meta.url), "utf8");
    const start = page.indexOf("function renderAvailability(");
    assert.ok(start >= 0, "the page must keep the renderAvailability function");
    const body = page.slice(start, page.indexOf("function fetchCapabilities", start));
    assert.match(
        body,
        /const alert = document\.getElementById\("licenseAvailabilityAlert"\);[\s\S]*?renderAvailabilityAlert\(alert, capabilities\);/,
        "renderAvailability must fetch the #licenseAvailabilityAlert element and pass it to the helper",
    );
    assert.match(
        body,
        /renderCapabilityBadges\(capabilities\);/,
        "every refresh of the capability payload must re-render the badges",
    );
});

test("the capability badges show a known wire protocol and omit unknown states", async () => {
    const page = await readFile(new URL("../config_lts.js", import.meta.url), "utf8");
    const start = page.indexOf("function renderCapabilityBadges(");
    assert.ok(start >= 0, "the page must keep the renderCapabilityBadges function");
    const body = page.slice(start, page.indexOf("function renderAvailability", start));
    assert.match(
        body,
        /capabilities\.wire_protocol === 2 \|\| capabilities\.wire_protocol === 3/,
        "only protocol v2 and v3 render a badge; missing/unknown values are omitted",
    );
    assert.match(
        body,
        /t\("circuit\.traffic\.protocol"\)/,
        "the protocol badge reuses the existing Protocol catalog key",
    );
    assert.match(
        body,
        /label: `\$\{t\("circuit\.traffic\.protocol"\)\} v\$\{capabilities\.wire_protocol\}`/,
        "the badge label carries the negotiated version suffix",
    );
});

test("a present fingerprint fills the row and enables copying", () => {
    const row = fakeHardwareRow();
    const input = fakeHardwareInput();
    const button = fakeHardwareButton();
    renderHardwareId(row, input, button, {hardware_id: "0123456789abcdef0123456789abcdef"});

    assert.equal(input.value, "0123456789abcdef0123456789abcdef");
    assert.equal(input.placeholder, "", "a present ID needs no unavailable hint");
    assert.equal(button.disabled, false);
    assert.equal(row.classList.contains("d-none"), false, "the row must be visible");
});

test("an absent fingerprint keeps a translated unavailable row with copy disabled", () => {
    for (const absent of [{}, {hardware_id: null}, {hardware_id: ""}]) {
        const row = fakeHardwareRow();
        const input = fakeHardwareInput();
        const button = fakeHardwareButton();
        renderHardwareId(row, input, button, absent);

        assert.equal(input.value, "");
        assert.equal(input.placeholder, EN.messages["config.lts.status.hardware_id_unavailable"]);
        assert.equal(button.disabled, true, "copying must be disabled without an ID");
        // The mutation this pins: dropping the unhide leaves the row invisible
        // and the operator sees no explanation for the failed binding.
        assert.equal(row.classList.contains("d-none"), false, "the row must stay visible");
    }
});

test("copying a present fingerprint reports success and restores the label", async () => {
    const button = fakeHardwareButton();
    const status = {textContent: ""};
    const input = {value: "0123456789abcdef0123456789abcdef"};
    let copied = null;
    let restore = null;
    let delay = null;

    const failure = await copyHardwareId({
        input,
        button,
        status,
        copy: async (value) => {
            copied = value;
        },
        schedule: (callback, milliseconds) => {
            restore = callback;
            delay = milliseconds;
        },
    });

    assert.equal(failure, "");
    assert.equal(copied, input);
    assert.equal(status.textContent, EN.messages["config.lts.status.hardware_id_copied_status"]);
    assert.ok(button.innerHTML.includes(EN.messages["config.lts.status.hardware_id_copied"]));
    assert.equal(delay, 1500);
    restore();
    assert.equal(button.innerHTML, "idle", "the authored label must return");
});

test("a failed hardware copy reports the hardware wording, not the API-key text", async () => {
    const status = {textContent: "stale"};
    const failure = await copyHardwareId({
        input: {...fakeHardwareInput(), value: "abc"},
        button: fakeHardwareButton(),
        status,
    });

    assert.equal(failure, EN.messages["config.lts.status.hardware_id_copy_failed_manual"]);
    assert.notEqual(failure, EN.messages["config.lts.api_keys.copy_failed_manual"]);
    assert.equal(status.textContent, "", "a failure must clear stale success text");
});

test("an empty hardware value reports the hardware empty message", async () => {
    const failure = await copyHardwareId({
        input: {value: "   "},
        button: fakeHardwareButton(),
        status: {textContent: ""},
    });

    assert.equal(failure, EN.messages["config.lts.status.hardware_id_copy_empty"]);
    assert.notEqual(failure, EN.messages["config.lts.api_keys.copy_no_key"]);
});

test("a non-Error copy failure falls back to the generic hardware message", async () => {
    const failure = await copyHardwareId({
        input: {value: "abc"},
        button: fakeHardwareButton(),
        status: {textContent: ""},
        copy: async () => {
            throw "denied";
        },
    });

    assert.equal(failure, EN.messages["config.lts.status.hardware_id_copy_failed"]);
});

test("the License & Services page wires the hardware row to the helpers", async () => {
    const page = await readFile(new URL("../config_lts.js", import.meta.url), "utf8");
    assert.match(page, /renderHardwareId\(/, "renderAvailability must render the hardware row");
    assert.match(page, /copyHardwareIdButton\.addEventListener\("click"/);
    assert.match(page, /copyHardwareId\(\{/, "the click handler must call the helper");
});

test("the License & Services markup ships every hardware row id", async () => {
    const html = await readFile(
        new URL("../../../static2/config_lts.html", import.meta.url),
        "utf8",
    );
    for (const id of ["hardwareIdRow", "hardwareIdValue", "copyHardwareId", "hardwareIdCopyStatus"]) {
        assert.match(html, new RegExp(`id="${id}"`), `the page markup must keep #${id}`);
    }
});
