// Contract tests for the settings search: matching, ranking, rendering and keys.
//
// Query matching is tested against a small hand-built index (so a ranking claim
// is not hostage to a page edit) and against the generated index in all three
// served locales. The interaction tests mount the real rail into the shared
// bounded DOM stub, instead of adding a browser dependency.

import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {CONFIG_INDEX} from "./config_index.generated.mjs";
import {FALLBACK_LOCALE} from "../i18n/locale.mjs";
import {FakeElement, installFakeDocument} from "../../test_support/fake_dom.mjs";
import {
    mountConfigMenuRail,
    normalizeSearchText,
    resolveIndexLocale,
    searchConfigIndex,
} from "./config_menu_search.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const CATALOG_DIR = resolve(HERE, "../../../static2/i18n");
const SEARCH_SOURCE = resolve(HERE, "config_menu_search.mjs");

const CATALOGS = new Map(
    CONFIG_INDEX.locales.map((tag) => [tag, JSON.parse(readFileSync(resolve(CATALOG_DIR, `${tag}.json`), "utf8"))]),
);
const EN = CATALOGS.get(FALLBACK_LOCALE);

// ── per-test browser globals ───────────────────────────────────────────────

function installBrowser(localeTag) {
    globalThis.window = {LQOS_I18N_EN: EN};
    if (localeTag !== FALLBACK_LOCALE) globalThis.window.LQOS_I18N = CATALOGS.get(localeTag);
    globalThis.localStorage = {getItem: () => null, setItem: () => {}};
    const document = installFakeDocument();
    document.documentElement = {lang: localeTag};
    globalThis.document = document;
}

test.afterEach(() => {
    delete globalThis.window;
    delete globalThis.localStorage;
    delete globalThis.document;
    delete globalThis.fetch;
    delete globalThis.WebSocket;
    delete globalThis.XMLHttpRequest;
    delete globalThis.EventSource;
    delete globalThis.location;
});

// Installed for every test and removed in `afterEach`, so a failing assertion
// cannot leave a spy (or a `location` whose `assign` pushes into a dead array)
// behind for the next test.
const networkCalls = [];
const productionNav = [];

test.beforeEach(() => {
    networkCalls.length = 0;
    productionNav.length = 0;
    globalThis.fetch = (...args) => networkCalls.push(["fetch", ...args]);
    globalThis.WebSocket = function () { networkCalls.push(["websocket"]); };
    globalThis.XMLHttpRequest = function () { networkCalls.push(["xhr"]); };
    globalThis.EventSource = function () { networkCalls.push(["eventsource"]); };
    globalThis.location = {assign: (href) => productionNav.push(href)};
});

// ── the hand-built index and groups ────────────────────────────────────────

const FIXTURE_INDEX = {
    version: 1,
    locales: CONFIG_INDEX.locales,
    fallback: FALLBACK_LOCALE,
    pages: {
        general: {
            href: "config_general.html",
            title: {en: "General Settings", es: "Configuración general", "pt-BR": "Configurações gerais"},
        },
        devices: {
            href: "config_devices.html",
            title: {en: "Shaped Devices", es: "Dispositivos con shaping", "pt-BR": "Dispositivos com shaping"},
        },
    },
    sections: {
        "general.node": {en: "Node and WebUI", es: "Nodo e interfaz web", "pt-BR": "Nó e interface web"},
    },
    entries: [
        {
            page: "general", section: "general.node", scope: "field", key: "k.listen", target: "webserverListen",
            labels: {
                en: ["Web Server Listen Address"],
                es: ["Dirección de escucha del servidor web"],
                "pt-BR": ["Endereço de escuta do servidor web"],
            },
        },
        {
            page: "general", section: "general.node", scope: "field", key: "k.name", target: "nodeName",
            labels: {en: ["Node Name"], es: ["Nombre del nodo"], "pt-BR": ["Nome do nó"]},
        },
        {
            page: "general", section: null, scope: "section", key: "k.section", target: null,
            labels: {en: ["Node and WebUI"], es: ["Nodo e interfaz web"], "pt-BR": ["Nó e interface web"]},
        },
        {
            page: "devices", section: null, scope: "field", key: "k.rows", target: null,
            labels: {en: ["Rows", "Many rows"], es: ["Filas"], "pt-BR": ["Linhas"]},
        },
        {
            page: "devices", section: null, scope: "field", key: "k.list", target: null,
            labels: {en: ["The Node List"], es: ["La lista de nodos"], "pt-BR": ["A lista de nós"]},
        },
        {
            page: "devices", section: null, scope: "page", key: "k.page", target: null,
            labels: {en: ["Shaped Devices"], es: ["Dispositivos con shaping"], "pt-BR": ["Dispositivos com shaping"]},
        },
    ],
};

const FIXTURE_GROUPS = [
    {
        id: "system",
        label: "System",
        items: [
            {href: "config_general.html", icon: "fa-server", text: "General", id: "general", activeIds: []},
            {href: "config_devices.html", icon: "fa-table", text: "Shaped Devices", id: "devices", activeIds: []},
        ],
    },
];

function mountSearch({localeTag = FALLBACK_LOCALE, index = FIXTURE_INDEX, navigate} = {}) {
    installBrowser(localeTag);
    const container = new FakeElement("div");
    const options = {groups: FIXTURE_GROUPS, index, localeTag};
    // No `navigate` leaves the production `defaultNavigate`, which is the path a
    // real Enter takes; the tests that navigate inject their own spy instead.
    if (navigate) options.navigate = navigate;
    const controller = mountConfigMenuRail(container, options);
    return {container, controller, input: controller.elements.search.input, results: controller.elements.search.results};
}

/** The row currently marked selected, or -1 when nothing is. */
function selectedIndex(results) {
    return results.children
        .map((item) => item.children[0])
        .findIndex((anchor) => anchor.getAttribute("aria-selected") === "true");
}

// ── matching ───────────────────────────────────────────────────────────────

test("matching ignores case, accents and repeated spaces", () => {
    assert.equal(normalizeSearchText("Árbol"), "arbol");
    assert.equal(normalizeSearchText("  Node   and\tWebUI "), "node and webui");
    assert.equal(normalizeSearchText("Dirección"), "direccion");

    const accented = searchConfigIndex("DIRECCION", {index: FIXTURE_INDEX, locale: "es"});
    assert.equal(accented.total, 1);
    assert.equal(accented.results[0].label, "Dirección de escucha del servidor web");

    const unaccented = searchConfigIndex("direccion", {index: FIXTURE_INDEX, locale: "es"});
    assert.deepEqual(unaccented.results.map((result) => result.label), accented.results.map((result) => result.label));
});

test("an empty or blank query has no results and no rows to announce", () => {
    for (const query of ["", "   ", "\t\n"]) {
        assert.deepEqual(searchConfigIndex(query, {index: FIXTURE_INDEX, locale: FALLBACK_LOCALE}), {results: [], total: 0});
    }
});

test("the active locale and English both match, and the matched variant is shown", () => {
    const spanish = searchConfigIndex("escucha", {index: FIXTURE_INDEX, locale: "es"});
    assert.deepEqual(spanish.results.map((result) => result.label), ["Dirección de escucha del servidor web"]);

    // An operator on a Spanish node pastes an English term they read in a
    // ticket: the row must still appear, showing the English text they typed.
    const english = searchConfigIndex("listen", {index: FIXTURE_INDEX, locale: "es"});
    assert.deepEqual(english.results.map((result) => result.label), ["Web Server Listen Address"]);
    assert.equal(english.results[0].href, "config_general.html#webserverListen");
});

test("a plural message is matched variant by variant", () => {
    const second = searchConfigIndex("many rows", {index: FIXTURE_INDEX, locale: FALLBACK_LOCALE});
    assert.deepEqual(second.results.map((result) => result.label), ["Many rows"]);
    const portuguese = searchConfigIndex("linha", {index: FIXTURE_INDEX, locale: "pt-BR"});
    assert.deepEqual(portuguese.results.map((result) => result.label), ["Linhas"]);
});

test("a prefix match outranks a match in the middle of a label", () => {
    const {results} = searchConfigIndex("node", {index: FIXTURE_INDEX, locale: FALLBACK_LOCALE});
    const labels = results.map((result) => result.label);
    assert.deepEqual(labels.slice(0, 3), ["Node Name", "Node and WebUI", "The Node List"]);
    assert.equal(labels[labels.length - 1], "The Node List", "the contained match sorts last");
});

test("results carry the page and section context a row displays", () => {
    const {results} = searchConfigIndex("listen", {index: FIXTURE_INDEX, locale: FALLBACK_LOCALE});
    assert.equal(results[0].pageLabel, "General Settings");
    assert.equal(results[0].sectionLabel, "Node and WebUI");
    assert.equal(results[0].context, "General Settings · Node and WebUI");
    assert.equal(results[0].scope, "field");

    const page = searchConfigIndex("shaped devices", {index: FIXTURE_INDEX, locale: FALLBACK_LOCALE}).results[0];
    assert.equal(page.scope, "page");
    assert.equal(page.context, "", "a page row shows its own title, not a page context repeating it");
});

test("resolveIndexLocale takes the exact tag, then its language, then the fallback", () => {
    assert.equal(resolveIndexLocale("pt-BR"), "pt-BR");
    assert.equal(resolveIndexLocale("es-MX"), "es");
    assert.equal(resolveIndexLocale("fr"), FALLBACK_LOCALE);
    assert.equal(resolveIndexLocale("", ["es"]), "es");
});

// ── the generated index, in the three served locales ───────────────────────

test("en, es and pt-BR each find the same destination in their own words", () => {
    const queries = new Map([
        ["en", "listen"],
        ["es", "escucha"],
        ["pt-BR", "escuta"],
    ]);
    for (const locale of CONFIG_INDEX.locales) {
        const query = queries.get(locale) ?? "listen";
        const {results} = searchConfigIndex(query, {locale});
        const listen = results.find((result) => result.href === "config_general.html#webserverListen");
        assert.ok(listen, `${locale} could not find the listen address with "${query}"`);
        assert.match(listen.label, locale === "en" ? /Web Server Listen Address/ : /escuch|escut/);
        assert.equal(listen.context, `${CONFIG_INDEX.pages.general.title[locale]} · ${CONFIG_INDEX.sections["config.general.node.title"][locale]}`);
    }
});

test("an English term still matches while another locale is served", () => {
    for (const locale of CONFIG_INDEX.locales) {
        const {results} = searchConfigIndex("Web Server Listen Address", {locale});
        assert.ok(
            results.some((result) => result.href === "config_general.html#webserverListen"),
            `${locale} must still match the English label`,
        );
    }
});

test("a page-name query matches labels, not the page's whole field list", () => {
    const pageEntries = CONFIG_INDEX.entries.filter((entry) => entry.page === "devices").length;
    const {results, total} = searchConfigIndex("Shaped Devices", {locale: FALLBACK_LOCALE});
    const titled = results.filter((result) => result.pageId === "devices" && result.scope === "page");
    assert.equal(titled.length, 1, "the page title is one row");
    // The page's three matched labels are not forty: a page name does not fan
    // out to every field the page contains.
    assert.ok(total < pageEntries, `${total} rows for one page title out of ${pageEntries} fields`);
});

test("a panel heading that is not the page's title still shows its page as context", () => {
    // "Host" is a panel heading inside General Settings. Only the page's own
    // title is a `page` row; the other panel headings are section rows, so the
    // operator still sees which page a heading belongs to.
    const rows = searchConfigIndex("Host", {locale: FALLBACK_LOCALE}).results
        .filter((result) => result.pageId === "general");
    assert.equal(rows.length, 1);
    assert.equal(rows[0].label, "Host");
    assert.equal(rows[0].scope, "section");
    assert.equal(rows[0].context, CONFIG_INDEX.pages.general.title[FALLBACK_LOCALE]);
});

// ── interaction ────────────────────────────────────────────────────────────

test("typing filters, announces the count and never touches the network", () => {
    const {input, results, controller} = mountSearch();

    input.value = "listen";
    input.dispatch("input");
    assert.equal(results.children.length, 1);
    assert.equal(controller.elements.search.status.textContent, "1 result");
    assert.equal(controller.elements.search.status.getAttribute("role"), "status");
    assert.equal(controller.elements.search.status.getAttribute("aria-live"), "polite");
    assert.equal(input.getAttribute("aria-expanded"), "true");

    for (const query of ["node", "n", "shaped", "device", "webui"]) {
        input.value = query;
        input.dispatch("input");
    }
    assert.deepEqual(networkCalls, [], "a keystroke must not open a socket, fetch, XHR or an event stream");

    // The module has no other way to reach the network: no XHR or EventSource
    // constructor is named, and nothing is loaded lazily per keystroke.
    const source = readFileSync(SEARCH_SOURCE, "utf8");
    for (const forbidden of ["XMLHttpRequest", "EventSource", "import("]) {
        assert.equal(source.includes(forbidden), false, `config_menu_search.mjs must not use ${forbidden}`);
    }

    controller.search.clear();
    assert.equal(input.getAttribute("aria-expanded"), "false");
    assert.equal(results.hasAttribute("hidden"), true);
});

test("every match is rendered, so the announced count is the rows on screen", () => {
    const {input, results, controller} = mountSearch({index: CONFIG_INDEX, localeTag: FALLBACK_LOCALE});
    const found = searchConfigIndex("e", {index: CONFIG_INDEX, locale: FALLBACK_LOCALE});
    assert.ok(found.total > 25, `expected a broad result set, found ${found.total}`);

    input.value = "e";
    input.dispatch("input");
    assert.equal(results.children.length, found.total, "no cap: a row exists for every announced match");
    assert.equal(controller.elements.search.status.textContent, `${found.total} results`);
});

test("the count is announced in the served locale, pluralized", () => {
    const {input, controller} = mountSearch({localeTag: "es"});
    input.value = "node";
    input.dispatch("input");
    assert.equal(controller.elements.search.status.textContent, "3 resultados");
    input.value = "nombre del nodo";
    input.dispatch("input");
    assert.equal(controller.elements.search.status.textContent, "1 resultado");
});

test("a query with no match shows the empty message and announces zero", () => {
    const {input, controller} = mountSearch();
    input.value = "zzzz";
    input.dispatch("input");
    assert.equal(controller.elements.search.status.textContent, "0 results");
    assert.equal(controller.elements.search.empty.hasAttribute("hidden"), false);
    // No listbox is expanded: an empty one would announce options that do not exist.
    assert.equal(controller.elements.search.results.hasAttribute("hidden"), true);
    assert.equal(controller.elements.search.results.children.length, 0);
    assert.equal(input.getAttribute("aria-expanded"), "false");
    // Localized empty state.
    const spanish = mountSearch({localeTag: "es"});
    spanish.input.value = "zzzz";
    spanish.input.dispatch("input");
    assert.equal(spanish.controller.elements.search.empty.textContent, "No hay coincidencias de configuración");
});

test("a result row shows the matched label, page and section, and links to the fragment", () => {
    const {input, results} = mountSearch();
    input.value = "listen";
    input.dispatch("input");
    const anchor = results.children[0].children[0];
    assert.equal(anchor.tagName, "A");
    assert.equal(anchor.getAttribute("href"), "config_general.html#webserverListen");
    assert.equal(anchor.getAttribute("role"), "option");
    const spans = anchor.children;
    assert.equal(spans[0].textContent, "Web Server Listen Address");
    assert.equal(spans[spans.length - 1].textContent, "General Settings · Node and WebUI");
});

test("the results listbox owns its options", () => {
    const {input, results} = mountSearch();
    assert.equal(results.getAttribute("role"), "listbox");
    input.value = "node";
    input.dispatch("input");
    assert.ok(results.children.length > 0, "the query matches rows to check");

    for (const row of results.children) {
        const role = row.getAttribute("role");
        // Every child the listbox owns is an option, directly or through a
        // presentational wrapper: anything else breaks the combobox contract.
        assert.ok(role === "none" || role === "option", `unexpected listbox child role: ${role}`);
        const option = role === "none" ? row.children[0] : row;
        assert.equal(option.getAttribute("role"), "option");
        assert.equal(option.tagName, "A");
        assert.equal(row.children.length, 1, "one option per row");
    }
});

test("ArrowUp, ArrowDown, Enter and Escape drive the result list", () => {
    const navigated = [];
    const {input, results, controller} = mountSearch({navigate: (href) => navigated.push(href)});
    // Escape before any query ran: nothing to clear, nothing thrown.
    input.dispatch("keydown", {key: "Escape"});
    assert.equal(input.value, "");
    assert.equal(results.hasAttribute("hidden"), true);

    input.value = "node";
    input.dispatch("input");
    assert.equal(results.children.length, 3);

    input.dispatch("keydown", {key: "ArrowDown"});
    assert.equal(selectedIndex(results), 0);
    assert.equal(input.getAttribute("aria-activedescendant"), "configMenuSearchResult-0");
    input.dispatch("keydown", {key: "ArrowDown"});
    assert.equal(selectedIndex(results), 1);
    input.dispatch("keydown", {key: "ArrowUp"});
    assert.equal(selectedIndex(results), 0);

    input.dispatch("keydown", {key: "Enter"});
    assert.deepEqual(navigated, ["config_general.html#nodeName"]);

    input.dispatch("keydown", {key: "Escape"});
    assert.equal(input.value, "");
    assert.equal(results.children.length, 0);
    assert.equal(controller.elements.search.status.textContent, "");
    assert.equal(input.getAttribute("aria-expanded"), "false");

    // The same keys on an empty result set are inert guards, not an error.
    for (const key of ["ArrowDown", "ArrowUp"]) {
        input.dispatch("keydown", {key});
    }
    assert.equal(selectedIndex(results), -1);
    assert.equal(input.getAttribute("aria-activedescendant"), null);
});

test("ArrowUp from no selection starts at the last row, and both ends wrap", () => {
    const {input, results} = mountSearch();
    input.value = "node";
    input.dispatch("input");
    assert.equal(results.children.length, 3, "three rows to wrap around");

    input.dispatch("keydown", {key: "ArrowUp"});
    assert.equal(selectedIndex(results), 2, "the first ArrowUp selects the last row, not the second-to-last");
    input.dispatch("keydown", {key: "ArrowDown"});
    assert.equal(selectedIndex(results), 0, "ArrowDown on the last row wraps to the first");
    input.dispatch("keydown", {key: "ArrowUp"});
    assert.equal(selectedIndex(results), 2, "ArrowUp on the first row wraps to the last");

    // A fresh query resets the selection, so Up starts at the last row again.
    input.value = "listen";
    input.dispatch("input");
    input.dispatch("keydown", {key: "ArrowUp"});
    assert.equal(selectedIndex(results), 0, "a single row is its own last row");
});

test("Enter follows the only result without an explicit selection", () => {
    const navigated = [];
    const {input} = mountSearch({navigate: (href) => navigated.push(href)});
    input.value = "listen";
    input.dispatch("input");
    input.dispatch("keydown", {key: "Enter"});
    assert.deepEqual(navigated, ["config_general.html#webserverListen"]);
});

test("Enter navigates through the production location path", () => {
    const {input} = mountSearch();
    input.value = "listen";
    input.dispatch("input");
    input.dispatch("keydown", {key: "Enter"});
    assert.deepEqual(productionNav, ["config_general.html#webserverListen"], "a real page moves to the row's href");
});

test("Enter with several rows and no selection does not navigate", () => {
    const navigated = [];
    const {input, results} = mountSearch({navigate: (href) => navigated.push(href)});
    input.value = "node";
    input.dispatch("input");
    assert.equal(results.children.length, 3);
    input.dispatch("keydown", {key: "Enter"});
    assert.deepEqual(navigated, [], "several rows without a chosen one cannot guess a destination");
});

test("hostile query text is never interpreted as markup or an href", () => {
    const {input, results, controller} = mountSearch();
    const hostile = `<img src=x onerror="alert(1)">node`;
    input.value = hostile;
    input.dispatch("input");
    // No result row can exist for that text, and nothing was built from it.
    assert.equal(results.children.length, 0);
    assert.equal(controller.elements.search.empty.hasAttribute("hidden"), false);
    assert.doesNotMatch(controller.elements.search.empty.textContent, /img|onerror/);

    // A matching query still yields only index-derived hrefs.
    input.value = "listen";
    input.dispatch("input");
    assert.equal(results.children[0].children[0].getAttribute("href"), "config_general.html#webserverListen");
});

test("the real index filters without a page bundle or a request", () => {
    const {input, results} = mountSearch({index: CONFIG_INDEX, localeTag: FALLBACK_LOCALE});
    input.value = "netflow";
    input.dispatch("input");
    const labels = results.children.map((item) => item.children[0].children[0].textContent);
    assert.ok(labels.some((label) => label === "Netflow Port"), `expected the Netflow field, found ${JSON.stringify(labels)}`);
});
