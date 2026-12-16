// The page wiring every config page runs: `config_helper.mountConfigMenu` mounts
// the rail into `#configMenuContainer`, asks for the config over the socket and
// applies the reply to the rail badges.
//
// `renderConfigMenu` is the thin wrapper that supplies the browser's own
// objects, so this file injects the same dependencies the wrapper passes and
// drives the same function body: the rail mount, the label composition and the
// Integrations hub's vendor-page rule are asserted here against the real helper
// instead of being mirrored in a fixture.
//
// The helper reads `window` while it evaluates (the websocket client captures
// it), so the page globals are installed before the dynamic import. The fixture
// is shaped like the templates — a `.lqos-config-page` parent holding a form,
// the container and the page script — so the settings-shell restructuring every
// real page runs is executed here rather than skipped on a detached node.

import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {FALLBACK_LOCALE} from "../i18n/locale.mjs";
import {CONFIG_INDEX} from "./config_index.generated.mjs";
import {configMenuIntegrationPages} from "./config_menu_data.mjs";
import {FakeElement, installFakeDocument} from "../../test_support/fake_dom.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const CATALOG_DIR = resolve(HERE, "../../../static2/i18n");
const CATALOGS = new Map(
    CONFIG_INDEX.locales.map((tag) => [tag, JSON.parse(readFileSync(resolve(CATALOG_DIR, `${tag}.json`), "utf8"))]),
);
const EN = CATALOGS.get(FALLBACK_LOCALE);

const TOPOLOGY_EDITORS = ["libreqos_network", "network", "devices"];

/**
 * A config page shaped like the 28 templates: `<body>` holds
 * `<div class="lqos-config-page">`, which holds the page's form, the
 * `#configMenuContainer` rail container and the page script. `withContainer:
 * false` builds a page that never had a rail container, for the fallback mount.
 */
function installPage({configView, config, withContainer = true} = {}) {
    const document = installFakeDocument();
    document.documentElement = {lang: FALLBACK_LOCALE};
    const body = new FakeElement("body");
    document.body = body;
    globalThis.document = document;
    globalThis.localStorage = {getItem: () => null, setItem: () => {}};
    globalThis.window = {LQOS_I18N_EN: EN};
    if (configView) globalThis.window.configView = configView;
    if (config) globalThis.window.config = config;
    if (!withContainer) {
        const content = new FakeElement("div");
        content.className = "lqos-config-page";
        body.appendChild(content);
        document.getElementById = () => null;
        return {document, body, content};
    }
    const page = new FakeElement("div");
    page.className = "lqos-config-page";
    const form = new FakeElement("form");
    const container = new FakeElement("div");
    container.setAttribute("id", "configMenuContainer");
    const script = new FakeElement("script");
    page.appendChild(form);
    page.appendChild(container);
    page.appendChild(script);
    body.appendChild(page);
    document.getElementById = (id) => (id === "configMenuContainer" ? container : null);
    return {document, body, page, form, container, script};
}

let helper = null;

// The page's own socket client, which `get_ws_client()` prefers over creating
// one. `renderConfigMenu` supplies the real `sendWsRequest`, so this recorder is
// how a test sees what that path sends without a websocket.
const socket = {
    sends: [],
    on() {},
    off() {},
    send(request) {
        this.sends.push(request);
    },
};

async function loadHelper() {
    if (!helper) {
        globalThis.window.__lqos_ws_client = socket;
        helper = await import("./config_helper.js");
    }
    return helper;
}

test.afterEach(() => {
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.localStorage;
});

/** Mounts through the real page wiring and captures the socket request. */
async function mountPage({currentPage = "general", configView, config, withContainer = true} = {}) {
    const page = installPage({configView, config, withContainer});
    const configHelper = await loadHelper();
    const requests = [];
    const controller = configHelper.mountConfigMenu({
        document: page.document,
        window: globalThis.window,
        sendWsRequest: (event, request, onComplete, onError) => {
            requests.push({event, request, onComplete, onError});
        },
        currentPage,
    });
    return {...page, configHelper, controller, requests};
}

test("the wiring mounts the rail into the page's container and asks for the config", async () => {
    const {container, controller, requests} = await mountPage({currentPage: "general"});
    assert.ok(controller, "the mount reports the rail it mounted");

    // The rail is inside `#configMenuContainer`, search box above the groups.
    assert.equal(container.children.length, 2);
    assert.equal(container.children[0].className, "config-menu-search");
    assert.equal(container.children[1].className, "config-menu-groups");
    assert.ok(container.classList.contains("lqos-settings-rail"));
    assert.equal(container.children[1].children.length, 5, "the five rail groups");
    assert.equal(controller.elements.search.input.getAttribute("type"), "search");

    // The menu asks for the config itself instead of assuming the page loaded one.
    assert.equal(requests.length, 1);
    assert.equal(requests[0].event, "GetConfig");
    assert.deepEqual(requests[0].request, {GetConfig: {}});
});

test("renderConfigMenu, the wrapper every config page calls, mounts the rail and asks for the config", async () => {
    const page = installPage();
    const configHelper = await loadHelper();
    socket.sends.length = 0;

    configHelper.renderConfigMenu("general");

    // The wrapper supplies the page's own document, window and socket request;
    // the rail lands in the container the templates ship.
    assert.ok(page.container.classList.contains("lqos-settings-rail"));
    assert.equal(page.container.children[0].className, "config-menu-search");
    assert.equal(page.container.children[1].className, "config-menu-groups");
    assert.equal(page.container.children[1].children.length, 5, "the five rail groups");
    assert.equal(socket.sends.length, 1, "one GetConfig per page, through the real client path");
    assert.deepEqual(socket.sends[0], {GetConfig: {}});
});

test("a page that never loaded a config is badged from the reply alone", async () => {
    const {controller, requests} = await mountPage({currentPage: "uisp"});

    // Neither `window.configView` nor `window.config` exists: the rail knows
    // nothing until the socket answers, which is the case the request is for.
    for (const id of TOPOLOGY_EDITORS) {
        assert.equal(controller.elements.links.get(id).badge.children.length, 0, `${id} is unbadged before the reply`);
    }

    requests[0].onComplete({data: {config: {topology: {source: "uisp"}}}});

    for (const id of TOPOLOGY_EDITORS) {
        const badge = controller.elements.links.get(id).badge;
        assert.equal(badge.children.length, 1, `${id} is view-only once the reply names UISP`);
        assert.match(badge.children[0].getAttribute("class"), /fa-lock/);
        assert.equal(badge.children[0].getAttribute("aria-hidden"), "true");
    }
    assert.equal(controller.elements.links.get("dynamic_circuits").badge.children.length, 0);

    const dot = controller.elements.links.get("uisp").badge.children[0];
    assert.ok(dot, "the active source is dotted by the reply alone");
    assert.ok(dot.getAttribute("class").includes("config-menu-dot"));
    for (const page of configMenuIntegrationPages()) {
        if (page.id === "uisp") continue;
        assert.equal(controller.elements.links.get(page.id).badge.children.length, 0, `${page.id} is not the active source`);
    }
});

test("a page that already loaded its config shows the state before the reply", async () => {
    const {controller, requests} = await mountPage({
        currentPage: "general",
        configView: {topology_editor_lock: "uisp"},
        config: {topology: {source: "uisp"}},
    });

    // No reply yet: the page's own config already badges the editors.
    for (const id of TOPOLOGY_EDITORS) {
        assert.equal(controller.elements.links.get(id).badge.children.length, 1, `${id} is badged from window.config`);
    }
    assert.equal(requests.length, 1, "the socket request is still made for the pages without a config");
});

test("a vendor page activates the integrations hub, a plain page does not", async () => {
    const {configHelper, controller} = await mountPage({currentPage: "uisp"});

    const hub = (groups) => groups.find((group) => group.id === "integrations").items[0];
    const vendor = configHelper.configMenuGroups("uisp");
    const general = configHelper.configMenuGroups("general");

    assert.equal(hub(vendor).active, true, "the hub is the operator's section on a vendor page");
    assert.equal(hub(vendor).text, "Integrations", "the hub carries its catalogue label");
    assert.deepEqual(
        hub(vendor).activeIds,
        configMenuIntegrationPages().map((page) => page.id),
        "the hub matches on every vendor page id",
    );
    assert.equal(hub(general).active, false);

    // The rail renders the helper's flag, so the hub link is highlighted too.
    assert.ok(controller.elements.links.get("integrations").anchor.classList.contains("active"));
    assert.ok(controller.elements.links.get("uisp").anchor.classList.contains("active"));

    // The group that owns the current page opens from that same resolved flag,
    // not from a second active-page lookup.
    assert.equal(
        controller.elements.groups.get("integrations").button.getAttribute("aria-expanded"),
        "true",
        "the vendor page's group is open",
    );
    assert.equal(controller.elements.groups.get("system").button.getAttribute("aria-expanded"), "true");
});

test("the rail container is moved into the settings shell, and only once", async () => {
    const {document, page, form, container, script, configHelper, controller} = await mountPage({currentPage: "general"});
    assert.ok(controller);

    const shells = () => page.children.filter((child) => child.classList.contains("lqos-settings-shell"));
    const shell = shells()[0];
    assert.ok(shell, "the page the templates ship gets a settings shell");
    assert.equal(shells().length, 1);
    assert.equal(container.parentElement, shell, "the rail sits inside the shell");
    assert.equal(shell.children.length, 2);
    assert.equal(shell.children[0], container, "the rail stays the shell's first child");

    const main = shell.children[1];
    assert.equal(main.className, "lqos-settings-main");
    assert.equal(main.children.length, 1);
    assert.equal(main.children[0], form, "the page's content moves beside the rail");
    assert.equal(form.parentElement, main);
    assert.equal(script.parentElement, page, "the page script is left where the page put it");
    assert.equal(page.children.length, 2, "the page keeps its shell and its script");

    // A second render finds the container already inside the shell: no second shell.
    configHelper.mountConfigMenu({
        document,
        window: globalThis.window,
        sendWsRequest: () => {},
        currentPage: "general",
    });
    assert.equal(shells().length, 1, "a re-render adds no second shell");
    assert.equal(page.children.length, 2);
    assert.equal(main.children.length, 1);
    assert.equal(main.children[0], form);
    assert.equal(container.children.length, 2, "the rail is still mounted once in the container");
});

test("a page without the rail container mounts it at the top of the body", async () => {
    const {body, content, controller, requests} = await mountPage({withContainer: false});
    assert.ok(controller, "the fallback mount reports a rail");
    assert.equal(body.children.length, 2);

    const fallback = body.children[0];
    assert.equal(fallback.className, "lqos-settings-rail");
    assert.equal(fallback.children.length, 2);
    assert.equal(fallback.children[0].className, "config-menu-search");
    assert.equal(fallback.children[1].className, "config-menu-groups");
    assert.equal(body.children[1], content, "the page's own content stays below the rail");
    assert.equal(requests.length, 1, "the fallback still shows the config state");
});

test("every rail label is the catalogue message for its id", async () => {
    const {configHelper} = await mountPage({currentPage: "general"});

    // The five group headings are the rail's only other visible text: each one
    // must resolve to its own catalogue message in every served locale.
    const groups = configHelper.configMenuGroups("general");
    assert.equal(groups.length, 5, "the five rail groups");
    for (const group of groups) {
        const key = `config.common.menu.group.${group.id}`;
        for (const [tag, catalog] of CATALOGS) {
            const message = catalog.messages[key];
            assert.equal(typeof message, "string", `${key} is missing from the ${tag} catalogue`);
            assert.ok(message.trim().length > 0, `${key} is blank in the ${tag} catalogue`);
        }
        assert.equal(group.label, EN.messages[key], `${group.id} renders its catalogue heading instead of its id`);
    }

    const labelled = [];
    const literal = [];
    for (const group of configHelper.configMenuGroups("general")) {
        for (const item of group.items) {
            const message = EN.messages[`config.common.menu.${item.id}`];
            if (message === undefined) {
                literal.push(item);
                continue;
            }
            labelled.push(item.id);
            assert.equal(item.text, message, `${item.id} renders its catalogue label instead of the raw page id`);
        }
    }

    assert.equal(labelled.length, 20, "the 20 catalogue-labelled rail items");
    assert.equal(new Set(labelled).size, labelled.length, "every labelled item appears once");
    // Product names are literals in the inventory, so the only item without a
    // catalogue key must be StormGuard: a new unlabelled id fails here.
    assert.deepEqual(literal.map((item) => item.id), ["stormguard"], "product names stay literal");
    assert.equal(literal[0].text, "StormGuard");

    // The label is only shown correctly while every served locale carries it.
    for (const [tag, catalog] of CATALOGS) {
        for (const id of labelled) {
            assert.equal(
                typeof catalog.messages[`config.common.menu.${id}`],
                "string",
                `${id} has no label in the ${tag} catalogue`,
            );
        }
    }
});
