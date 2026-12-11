// Contract tests for the settings rail: collapse state, vendor children, the
// topology-source lock matrix the rail and the search results share.
//
// `mountConfigMenuRail` is the mount `config_helper.renderConfigMenu` calls; the
// page wiring around it (group composition, the GetConfig callback) is executed
// by `config_menu_mount.test.mjs`. Both drive the rail into the shared bounded
// DOM stub, twice per container here, which is the re-render the pages perform
// when they call `renderConfigMenu` again.

import assert from "node:assert/strict";
import test from "node:test";

import {FALLBACK_LOCALE} from "../i18n/locale.mjs";
import {FakeElement, installFakeDocument} from "../../test_support/fake_dom.mjs";
import {EN} from "../../i18n/test_catalogs.mjs";
import {CONFIG_INDEX} from "./config_index.generated.mjs";
import {INTEGRATION_PAGES, configMenuStructure} from "./config_menu_data.mjs";
import {configMenuSourceState, mountConfigMenuRail} from "./config_menu_search.mjs";

const TOPOLOGY_EDITORS = ["libreqos_network", "network", "devices"];

// ── per-test browser globals ───────────────────────────────────────────────

function memoryStorage(initial = {}) {
    const values = new Map(Object.entries(initial));
    return {
        values,
        getItem: (key) => (values.has(key) ? values.get(key) : null),
        setItem: (key, value) => values.set(key, String(value)),
    };
}

function blockedStorage() {
    return {
        getItem() {
            throw new Error("storage is blocked");
        },
        setItem() {
            throw new Error("storage is blocked");
        },
    };
}

function installBrowser() {
    globalThis.window = {LQOS_I18N_EN: EN};
    const document = installFakeDocument();
    document.documentElement = {lang: FALLBACK_LOCALE};
    globalThis.document = document;
    globalThis.localStorage = memoryStorage();
}

test.afterEach(() => {
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.localStorage;
});

function setConfigView(value) {
    globalThis.window.configView = value;
}

/**
 * The rail reads only an item's translated `text` and its `active` flag, so the
 * fixture supplies ids as labels and the page's own id as the active rule. The
 * Integrations hub's vendor-page rule is `config_helper.configMenuGroups`' and
 * is asserted against the real helper in `config_menu_mount.test.mjs` instead of
 * being mirrored here.
 */
function menuGroups(currentPage) {
    return configMenuStructure(currentPage).map((group) => ({
        id: group.id,
        label: group.id,
        items: group.items.map((item) => ({
            ...item,
            text: item.id,
            active: item.id === currentPage,
        })),
    }));
}

function mount({currentPage = "general", storage, localeTag = FALLBACK_LOCALE, onNavigate = () => {}} = {}) {
    installBrowser();
    const container = new FakeElement("div");
    const groups = menuGroups(currentPage);
    const controller = mountConfigMenuRail(container, {
        groups,
        index: CONFIG_INDEX,
        localeTag,
        storage: storage ?? globalThis.localStorage,
        navigate: onNavigate,
    });
    return {container, controller, groups};
}

function groupView(controller, id) {
    const view = controller.elements.groups.get(id);
    assert.ok(view, `no rail group ${id}`);
    return view;
}

/** The layout the CSS depends on: the search box above the groups, outside them. */
test("the rail renders the search box above five collapsible groups", () => {
    const {container, controller} = mount();
    assert.equal(container.children.length, 2);
    const [search, nav] = container.children;
    assert.equal(search.className, "config-menu-search");
    assert.equal(nav.className, "config-menu-groups");
    assert.equal(nav.getAttribute("aria-label"), "Settings sections");
    assert.equal(nav.children.length, 5);
    assert.deepEqual(
        nav.children.map((group) => group.getAttribute("data-group")),
        ["system", "network", "subscribers", "integrations", "shaping"],
    );

    for (const group of nav.children) {
        const toggle = group.children[0];
        const list = group.children[1];
        assert.equal(toggle.tagName, "BUTTON");
        assert.equal(toggle.getAttribute("type"), "button");
        assert.equal(toggle.getAttribute("aria-controls"), list.getAttribute("id"));
        assert.ok(list.classList.contains("config-menu"), "the list keeps the class the CSS and lock scan target");
        assert.ok(controller.elements.search.wrapper !== list);
    }
    // The search box is not inside a `.config-menu`, which becomes a horizontal
    // row on mobile: it would join that row instead of sitting above it.
    assert.equal(container.children[0], controller.elements.search.wrapper);
});

test("all five groups collapse and expand, with the marker and ARIA following", () => {
    const {controller} = mount();
    for (const id of ["system", "network", "subscribers", "integrations", "shaping"]) {
        const view = groupView(controller, id);
        assert.equal(view.marker.textContent, "−", `${id} starts expanded`);
        assert.equal(view.button.getAttribute("aria-expanded"), "true");
        assert.equal(view.list.hasAttribute("hidden"), false);

        view.button.dispatch("click");
        assert.equal(view.marker.textContent, "+", `${id} shows the collapsed marker`);
        assert.equal(view.button.getAttribute("aria-expanded"), "false");
        assert.equal(view.list.hasAttribute("hidden"), true);

        view.button.dispatch("click");
        assert.equal(view.marker.textContent, "−");
        assert.equal(view.button.getAttribute("aria-expanded"), "true");
        assert.equal(view.list.hasAttribute("hidden"), false);
    }
});

test("per-group state persists across a re-render", () => {
    const storage = memoryStorage();
    const first = mount({storage});
    groupView(first.controller, "network").button.dispatch("click");
    groupView(first.controller, "network").button.dispatch("click");
    groupView(first.controller, "shaping").button.dispatch("click");
    assert.equal(storage.getItem("lqosConfigMenuGroup:shaping"), "collapsed");

    // Render again into the same container, as renderConfigMenu does when a page
    // script calls it a second time.
    const groups = menuGroups("general");
    first.controller = mountConfigMenuRail(first.container, {
        groups, index: CONFIG_INDEX, localeTag: FALLBACK_LOCALE, storage,
    });
    assert.equal(first.container.children.length, 2, "a re-render replaces the rail instead of stacking a second one");
    assert.equal(groupView(first.controller, "shaping").list.hasAttribute("hidden"), true);
    assert.equal(groupView(first.controller, "system").list.hasAttribute("hidden"), false);
});

test("blocked storage leaves the toggles working", () => {
    const storage = blockedStorage();
    const {controller} = mount({storage});
    const view = groupView(controller, "network");
    assert.equal(view.list.hasAttribute("hidden"), false);
    assert.doesNotThrow(() => view.button.dispatch("click"));
    assert.equal(view.list.hasAttribute("hidden"), true);
});

test("a browser that denies the storage property still mounts the rail", () => {
    installBrowser();
    // Browsers that block site data throw on `window.localStorage` itself, not
    // only from `getItem`/`setItem`, so the accessor needs the guard as much as
    // the methods do. Every config page mounts this rail at the top of its
    // script: a throw here would abort the rest of the page.
    Object.defineProperty(globalThis, "localStorage", {
        configurable: true,
        get() {
            throw new Error("SecurityError: storage is denied");
        },
    });

    const container = new FakeElement("div");
    let controller;
    assert.doesNotThrow(() => {
        controller = mountConfigMenuRail(container, {
            groups: menuGroups("general"),
            index: CONFIG_INDEX,
            localeTag: FALLBACK_LOCALE,
        });
    }, "the rail mounts even when the storage accessor throws");

    assert.equal(container.children.length, 2);
    assert.equal(container.children[0].className, "config-menu-search");
    assert.equal(controller.elements.groups.size, 5);

    // No stored state is readable, so every group opens, and the toggle still
    // works for this visit.
    const view = groupView(controller, "network");
    assert.equal(view.list.hasAttribute("hidden"), false);
    assert.doesNotThrow(() => view.button.dispatch("click"));
    assert.equal(view.list.hasAttribute("hidden"), true);
});

test("the current page's group opens even when storage left it collapsed", () => {
    const storage = memoryStorage({"lqosConfigMenuGroup:system": "collapsed"});
    const collapsed = mount({storage, currentPage: "general"});
    assert.equal(groupView(collapsed.controller, "system").button.getAttribute("aria-expanded"), "true");
    assert.equal(groupView(collapsed.controller, "system").list.hasAttribute("hidden"), false);

    const integration = mount({storage: memoryStorage({"lqosConfigMenuGroup:integrations": "collapsed"}), currentPage: "uisp"});
    assert.equal(groupView(integration.controller, "integrations").button.getAttribute("aria-expanded"), "true");
});

test("a second mount on another page opens that page's group", () => {
    const storage = memoryStorage({"lqosConfigMenuGroup:integrations": "collapsed"});
    const first = mount({storage, currentPage: "general"});
    assert.equal(groupView(first.controller, "system").list.hasAttribute("hidden"), false);

    // The same container, rendered for a vendor page: the override follows the
    // new current page instead of staying on the first one.
    const remounted = mountConfigMenuRail(first.container, {
        groups: menuGroups("uisp"),
        index: CONFIG_INDEX,
        localeTag: FALLBACK_LOCALE,
        storage,
    });
    assert.equal(groupView(remounted, "integrations").button.getAttribute("aria-expanded"), "true");
    assert.equal(groupView(remounted, "integrations").list.hasAttribute("hidden"), false);
    assert.equal(groupView(remounted, "system").list.hasAttribute("hidden"), false, "a group without a stored state opens");
});

test("vendor children exist only on an integration page, as before", () => {
    const general = mount({currentPage: "general"});
    const generalHub = groupView(general.controller, "integrations").list;
    assert.equal(generalHub.children.length, 1, "the hub alone off the integration pages");
    assert.equal(generalHub.children[0].children[0].getAttribute("data-menu-id"), "integrations");

    const vendor = mount({currentPage: "uisp"});
    const vendorList = groupView(vendor.controller, "integrations").list;
    assert.equal(vendorList.children.length, INTEGRATION_PAGES.length + 1);
    const children = vendorList.children.map((item) => item.children[0]);
    assert.deepEqual(
        children.slice(1).map((anchor) => anchor.getAttribute("data-menu-id")),
        INTEGRATION_PAGES.map((page) => page.id),
    );
    for (const item of vendorList.children.slice(1)) {
        assert.ok(item.classList.contains("config-menu-item-sub"), "vendor children keep their sub style");
    }
});

test("the active item is marked", () => {
    const general = mount({currentPage: "general"});
    assert.ok(general.controller.elements.links.get("general").anchor.classList.contains("active"));
    assert.ok(!general.controller.elements.links.get("integrations").anchor.classList.contains("active"));

    const vendor = mount({currentPage: "uisp"});
    assert.ok(vendor.controller.elements.links.get("uisp").anchor.classList.contains("active"));
    assert.ok(!vendor.controller.elements.links.get("general").anchor.classList.contains("active"));
});

test("exactly the three topology editors lock, and Dynamic Circuits never does", () => {
    const {controller} = mount();
    const lockedIds = () => TOPOLOGY_EDITORS.filter((id) => controller.elements.links.get(id).anchor.classList.contains("config-menu-link-viewonly"));

    // An integration owns the topology: every manual editor is read-only.
    setConfigView({topology_editor_lock: "uisp"});
    const integration = configMenuSourceState({topology: {source: "uisp"}});
    assert.deepEqual([...integration.viewOnly].sort(), [...TOPOLOGY_EDITORS].sort());
    assert.equal(integration.activeIntegration, "uisp");
    controller.applySourceState(integration);
    assert.deepEqual(lockedIds().sort(), [...TOPOLOGY_EDITORS].sort());
    assert.ok(!controller.elements.links.get("dynamic_circuits").anchor.classList.contains("config-menu-link-viewonly"));

    for (const id of TOPOLOGY_EDITORS) {
        const badge = controller.elements.links.get(id).badge;
        assert.equal(badge.children.length, 1, `${id} shows its lock icon`);
        assert.match(badge.children[0].getAttribute("class"), /fa-lock/);
        assert.equal(badge.children[0].getAttribute("aria-hidden"), "true");
        assert.equal(
            controller.elements.links.get(id).anchor.getAttribute("title"),
            "View only: this is not the active topology source.",
        );
    }

    // The LibreQoS network editor with the legacy pair unlocked: nothing locks.
    setConfigView({topology_editor_lock: ""});
    const editable = configMenuSourceState({topology: {source: "libreqos_network"}});
    assert.deepEqual([...editable.viewOnly], []);
    controller.applySourceState(editable);
    assert.deepEqual(lockedIds(), []);
    for (const id of TOPOLOGY_EDITORS) {
        assert.equal(controller.elements.links.get(id).badge.children.length, 0);
    }

    // Shaped Devices as the source leaves only the LibreQoS network page.
    const shaped = configMenuSourceState({topology: {source: "shaped_devices"}});
    assert.deepEqual([...shaped.viewOnly], ["libreqos_network"]);
    controller.applySourceState(shaped);
    assert.deepEqual(lockedIds(), ["libreqos_network"]);
    assert.equal(shaped.activeIntegration, null);

    // A plain array instead of a Set is accepted: it is wrapped, never iterated
    // as one, so an older caller cannot silently unlock everything.
    controller.applySourceState({viewOnly: ["network"], activeIntegration: null});
    assert.deepEqual(lockedIds(), ["network"]);
});

test("the active integration gets the dot, and only it", () => {
    const {controller} = mount({currentPage: "integrations"});
    setConfigView({topology_editor_lock: "uisp"});
    controller.applySourceState(configMenuSourceState({topology: {source: "uisp"}}));

    const dot = controller.elements.links.get("uisp").badge.children[0];
    assert.ok(dot, "the active vendor shows a dot");
    assert.ok(dot.getAttribute("class").includes("config-menu-dot"));
    assert.equal(controller.elements.links.get("uisp").anchor.getAttribute("title"), "Active topology source");
    for (const page of INTEGRATION_PAGES) {
        if (page.id === "uisp") continue;
        assert.equal(controller.elements.links.get(page.id).badge.children.length, 0, `${page.id} is not the active source`);
        assert.equal(controller.elements.links.get(page.id).anchor.getAttribute("title"), "");
    }
});

test("search rows carry the same lock badge, before and after the state arrives", () => {
    const {controller} = mount();
    const input = controller.elements.search.input;
    const rows = controller.elements.search.results;

    // Rows rendered after the state is known are badged at build time.
    setConfigView({topology_editor_lock: "uisp"});
    controller.applySourceState(configMenuSourceState({topology: {source: "uisp"}}));
    input.value = "shaped devices";
    input.dispatch("input");
    const row = rows.children[0].children[0];
    assert.equal(row.getAttribute("href"), "config_devices.html");
    const lockedBadge = row.children.find((child) => child.className === "config-menu-search-badge");
    assert.equal(lockedBadge.children.length, 1);
    assert.match(lockedBadge.children[0].getAttribute("class"), /fa-lock/);
    assert.ok(row.classList.contains("config-menu-search-result-locked"));

    // A state that arrives later updates the rows already on screen.
    setConfigView({topology_editor_lock: ""});
    controller.applySourceState(configMenuSourceState({topology: {source: "libreqos_network"}}));
    assert.equal(lockedBadge.children.length, 0);
    assert.ok(!row.classList.contains("config-menu-search-result-locked"));
    assert.equal(row.getAttribute("title"), null);
});

test("a re-render keeps the search working and does not duplicate the groups", () => {
    const storage = memoryStorage();
    const {container, controller} = mount({storage});
    assert.equal(groupView(controller, "system").list.children.length, 5);

    const groups = menuGroups("general");
    const remounted = mountConfigMenuRail(container, {
        groups, index: CONFIG_INDEX, localeTag: FALLBACK_LOCALE, storage,
    });
    assert.equal(container.children.length, 2);
    assert.equal(container.children[1].children.length, 5);
    assert.equal(remounted.elements.groups.get("system").list.children.length, 5);

    remounted.elements.search.input.value = "Web Server Listen Address";
    remounted.elements.search.input.dispatch("input");
    assert.equal(remounted.elements.search.results.children.length, 1);
});
