import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {clearCatalogs, EN, ES, installCatalogs} from "../i18n/test_catalogs.mjs";

const sourceDirectory = new URL(".", import.meta.url);
const pagePath = fileURLToPath(new URL("../../static2/capacities.html", sourceDirectory));
const scriptPath = fileURLToPath(new URL("capacities.js", sourceDirectory));
const templatePath = fileURLToPath(new URL("../../static2/template.html", sourceDirectory));
const staticPagesPath = fileURLToPath(new URL("../../static_pages.rs", sourceDirectory));
const entrypointsPath = fileURLToPath(new URL("../entrypoints.txt", sourceDirectory));
const ptBrPath = fileURLToPath(new URL("../../static2/i18n/pt-BR.json", sourceDirectory));

test.beforeEach(() => installCatalogs());
test.afterEach(clearCatalogs);

function assertCatalogKey(key) {
    assert.equal(typeof EN.messages[key], "string", `en.json defines ${key}`);
    assert.equal(typeof ES.messages[key], "string", `es.json defines ${key}`);
}

test("the Capacities page is the hierarchy table + always-on inspector", async () => {
    const [page, script] = await Promise.all([
        readFile(pagePath, "utf8"),
        readFile(scriptPath, "utf8"),
    ]);
    assert.match(page, /data-i18n="capacities\.title"/);
    assert.match(page, /id="capRows"/);
    assert.match(page, /id="capInspector"/);
    assert.match(page, /id="capAttention"/);
    assert.match(page, /id="capSearch"/);
    assert.match(page, /data-i18n="capacities\.column\.circuits"/);
    assert.match(page, /<script src="capacities\.js%CACHEBUSTERS%"><\/script>/);
    assert.match(script, /fetch\("\/local-api\/capacities"/);
    assert.match(script, /tree\.html\?nodeId=/);
    assert.match(script, /topology_manager\.html/);
    assert.match(script, /capacities\.action\.attach/);
    assert.match(script, /device_polling_mode/);
    assert.match(script, /SetNodeRateOverrideResult/);
    assert.match(script, /ClearNodeRateOverrideResult/);
    assert.match(script, /SetTopologyManagerAttachmentRateOverrideResult/);
    assert.match(script, /ClearTopologyManagerAttachmentRateOverrideResult/);
    assert.match(script, /SetTopologyManagerOverrideResult/);
    assert.match(script, /capacities\.mode\.use_poller/);
    assert.match(script, /KIND_ORDER\s*=\s*\{link:\s*0,\s*site:\s*1,\s*backhaul:\s*2,\s*ap:\s*3,\s*olt:\s*4/);
});

test("capacities.html is served and capacities.js is a build entrypoint", async () => {
    const [staticPages, entrypoints] = await Promise.all([
        readFile(staticPagesPath, "utf8"),
        readFile(entrypointsPath, "utf8"),
    ]);
    assert.match(staticPages, /"capacities\.html",/);
    assert.match(entrypoints, /^capacities\.js$/m);
});

test("the nav uses Capacities and keeps Ethernet Caps", async () => {
    const template = await readFile(templatePath, "utf8");
    assert.match(template, /href="capacities\.html" data-i18n="common\.nav\.capacities"/);
    assert.match(template, /href="ethernet_caps\.html" data-i18n="common\.nav\.ethernet_caps"/);
    assert.equal(EN.messages["common.nav.capacities"], "Capacities");
    assert.equal(EN.messages["common.nav.devices"], "Subscribers");
    assert.equal(EN.messages["common.nav.tree_overview"], "Sankey");
    assert.match(template, /data-i18n="common\.nav\.devices"/);
    assert.match(template, /data-i18n="common\.nav\.tree_overview"/);
});

test("the Capacities keys are cataloged in every locale", async () => {
    const ptBr = JSON.parse(await readFile(ptBrPath, "utf8"));
    for (const key of [
        "capacities.title",
        "capacities.subtitle",
        "capacities.summary.attention",
        "capacities.column.node",
        "capacities.source.operator_override",
        "capacities.source.integration_default",
        "capacities.source.poller",
        "capacities.status.not_polled",
        "capacities.status.capped",
        "capacities.status.below_plan",
        "capacities.status.probe_unavailable",
        "capacities.status.unconfirmed",
        "capacities.mode.use_poller",
        "capacities.override.title",
        "capacities.inspector.identity",
        "capacities.chain.transport_cap",
        "capacities.action.attach",
        "capacities.how.title",
        "capacities.unavailable",
    ]) {
        assertCatalogKey(key);
        assert.equal(typeof ptBr.messages[key], "string", `pt-BR.json defines ${key}`);
    }
});
