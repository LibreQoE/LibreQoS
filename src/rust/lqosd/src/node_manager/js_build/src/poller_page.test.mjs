import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {notPolledReasonKey} from "./ap_polling_status.mjs";
import {clearCatalogs, EN, ES, installCatalogs} from "../i18n/test_catalogs.mjs";

const sourceDirectory = new URL(".", import.meta.url);
const pagePath = fileURLToPath(new URL("../../static2/poller.html", sourceDirectory));
const templatePath = fileURLToPath(new URL("../../static2/template.html", sourceDirectory));
const configPagePath = fileURLToPath(
    new URL("../../static2/config_integration.html", sourceDirectory),
);
const rendererPath = fileURLToPath(new URL("ap_polling_status.mjs", sourceDirectory));
const entryPointPath = fileURLToPath(new URL("poller.js", sourceDirectory));
const staticPagesPath = fileURLToPath(
    new URL("../../static_pages.rs", sourceDirectory),
);
const entrypointsPath = fileURLToPath(new URL("../entrypoints.txt", sourceDirectory));
const ptBrPath = fileURLToPath(new URL("../../static2/i18n/pt-BR.json", sourceDirectory));

test.beforeEach(() => installCatalogs());
test.afterEach(clearCatalogs);

function assertCatalogKey(key) {
    assert.equal(typeof EN.messages[key], "string", `en.json defines ${key}`);
    assert.equal(typeof ES.messages[key], "string", `es.json defines ${key}`);
}

test("the Poller page carries the shared table and its own entrypoint", async () => {
    const [page, entryPoint, source] = await Promise.all([
        readFile(pagePath, "utf8"),
        readFile(entryPointPath, "utf8"),
        readFile(rendererPath, "utf8"),
    ]);
    assert.match(page, /data-i18n="poller\.title"/);
    assert.match(page, /id="apPollingRefresh"/);
    assert.match(page, /id="apPollingUnavailable"/);
    assert.match(page, /id="apPollingStatusLine"/);
    assert.match(page, /id="apPollingRows"/);
    assert.match(page, /<script src="poller\.js%CACHEBUSTERS%"><\/script>/);
    assert.match(entryPoint, /startApPollingStatus\(\)/);
    assert.match(source, /fetch\("\/local-api\/ap-polling"/);
    assert.match(source, /export function renderApPolling/);
    assert.match(source, /export function startApPollingStatus/);
});

test("poller.html is an authenticated served page and poller.js is a build entrypoint", async () => {
    const [staticPages, entrypoints] = await Promise.all([
        readFile(staticPagesPath, "utf8"),
        readFile(entrypointsPath, "utf8"),
    ]);
    assert.match(staticPages, /"poller\.html",/);
    assert.match(entrypoints, /^poller\.js$/m);
});

test("the left nav links Capacities and Ethernet Caps, and Tree is renamed", async () => {
    const [template, ptBr] = await Promise.all([
        readFile(templatePath, "utf8"),
        readFile(ptBrPath, "utf8").then(JSON.parse),
    ]);
    assert.match(template, /href="capacities\.html" data-i18n="common\.nav\.capacities"/);
    assert.match(template, /href="ethernet_caps\.html" data-i18n="common\.nav\.ethernet_caps"/);
    assert.match(template, /data-i18n="common\.nav\.tree"/);
    assert.equal(EN.messages["common.nav.tree"], "Site / AP / OLT");
    assert.equal(ES.messages["common.nav.tree"], "Sitio / AP / OLT");
    assert.equal(ptBr.messages["common.nav.tree"], "Site / AP / OLT");
    assert.equal(EN.messages["common.nav.capacities"], "Capacities");
    assert.equal(EN.messages["common.nav.ethernet_caps"], "Ethernet Caps");
});

test("the Poller page and not-polled reasons are cataloged in every locale", async () => {
    const ptBr = JSON.parse(await readFile(ptBrPath, "utf8"));
    for (const key of [
        "poller.title",
        "poller.subtitle",
        "poller.summary",
        "poller.state.not_polled",
        "poller.reason.integration_capacity",
        "poller.reason.no_management_ip",
        "poller.reason.unsupported_model",
        "poller.reason.snmpv3_unsupported",
        "config.integration.ap_polling.view_poller",
    ]) {
        assertCatalogKey(key);
        assert.equal(typeof ptBr.messages[key], "string", `pt-BR.json defines ${key}`);
    }
});

test("every API not-polled reason maps to a catalog key", () => {
    assert.equal(
        notPolledReasonKey("integration_capacity"),
        "poller.reason.integration_capacity",
    );
    assert.equal(notPolledReasonKey("no_management_ip"), "poller.reason.no_management_ip");
    assert.equal(
        notPolledReasonKey("unsupported_model"),
        "poller.reason.unsupported_model",
    );
    assert.equal(
        notPolledReasonKey("snmpv3_unsupported"),
        "poller.reason.snmpv3_unsupported",
    );
    assert.equal(notPolledReasonKey("future_reason"), "poller.reason.unknown");
    for (const reason of [
        "integration_capacity",
        "no_management_ip",
        "unsupported_model",
        "snmpv3_unsupported",
        "future_reason",
    ]) {
        assertCatalogKey(notPolledReasonKey(reason));
    }
});

test("the settings page keeps polling settings and links to Capacities", async () => {
    const page = await readFile(configPagePath, "utf8");
    assert.match(page, /href="capacities\.html"/);
    assert.match(page, /id="apPollingEnabled"/);
    assert.doesNotMatch(page, /id="apPollingRows"/);
});
