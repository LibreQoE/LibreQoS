// Search and interactive state for the settings rail.
//
// Two jobs, one surface: the query box filters the generated index in memory
// (nothing here opens a socket or fetches, so a keystroke cannot cause a
// request), and the rail's own state — the collapse toggles and the badges the
// rail and the results share — is mounted and re-applied by the same controller.
// `renderConfigMenu` calls `mountConfigMenuRail` after every render, because
// rendering replaces the rail's contents and takes the listeners with it.
//
// Query text never reaches markup: every row is built with `createElement` and
// `textContent`, and a result's href and fragment come only from the generated
// artefact. Labels are matched after an NFD strip of combining marks, so "arbol"
// finds "Árbol" and matching is case-insensitive in every locale.

import {t, tn} from "../i18n/index.js";
import {FALLBACK_LOCALE, locale} from "../i18n/locale.mjs";
import {CONFIG_INDEX} from "./config_index.generated.mjs";
import {INTEGRATION_PAGES} from "./config_menu_data.mjs";
import {topologyEditorsLocked, topologySource, topologySourceDefinition} from "./topology_source.js";

// The three topology editors and which source makes each one editable. The
// search results reuse the rail's answer for them instead of asking again.
const TOPOLOGY_EDITOR_IDS = ["libreqos_network", "network", "devices"];
const GROUP_STORAGE_PREFIX = "lqosConfigMenuGroup:";
const GROUP_COLLAPSED = "collapsed";
const GROUP_EXPANDED = "expanded";
const SEPARATOR = "·";
// translatable: false — FontAwesome class names, not labels
const LOCK_ICON_CLASS = "fa fa-lock";
// translatable: false — FontAwesome and rail class names, not labels
const VENDOR_DOT_CLASS = "fa fa-circle ms-1 text-success config-menu-dot";

/** Case- and accent-insensitive comparison form: NFD, marks stripped, lower case. */
export function normalizeSearchText(value) {
    return String(value ?? "")
        .normalize("NFD")
        .replace(/\p{M}+/gu, "")
        .toLowerCase()
        .replace(/\s+/g, " ")
        .trim();
}

/**
 * The index locale to read for a browser locale tag: the exact tag, then its
 * language, then the fallback catalog.
 * @param {string} tag Active UI locale, as `locale()` reports it.
 * @param {string[]} [available] Locale tags the index was built for.
 * @returns {string}
 */
export function resolveIndexLocale(tag, available = CONFIG_INDEX.locales) {
    const wanted = String(tag ?? "").trim();
    if (available.includes(wanted)) return wanted;
    const language = wanted.split(/[-_]/)[0];
    if (available.includes(language)) return language;
    return available.includes(FALLBACK_LOCALE) ? FALLBACK_LOCALE : available[0];
}

/** One label variant match, or null. `score` orders the rows. */
function matchLabels(entry, needle, primaryLocale) {
    let best = null;
    const consider = (text, baseScore) => {
        if (typeof text !== "string" || text.length === 0) return;
        const normalized = normalizeSearchText(text);
        if (!normalized.includes(needle)) return;
        const score = baseScore + (normalized.startsWith(needle) ? 0 : 2);
        if (best === null || score < best.score) best = {score, label: text};
    };
    for (const text of entry.labels[primaryLocale] ?? []) consider(text, 0);
    for (const text of entry.labels[FALLBACK_LOCALE] ?? []) consider(text, 1);
    return best;
}

/**
 * Filters the index in memory.
 *
 * Only a row's own label matches: a page or section title is its own row, so a
 * page-name query lands on the page once instead of on every field it contains.
 * @param {string} query Raw query text; surrounding whitespace is ignored.
 * @param {{locale?: string, index?: object}} [options]
 * @returns {{results: {pageId: string, href: string, label: string, pageLabel: string,
 *   sectionLabel: string, scope: string, score: number}[], total: number}}
 */
export function searchConfigIndex(query, options = {}) {
    const index = options.index ?? CONFIG_INDEX;
    const localeTag = options.locale ?? locale();
    const needle = normalizeSearchText(query);
    if (needle.length === 0) return {results: [], total: 0};

    const primaryLocale = resolveIndexLocale(localeTag, index.locales);
    const fallbackLocale = index.locales.includes(FALLBACK_LOCALE) ? FALLBACK_LOCALE : primaryLocale;
    const pageTitle = (pageId) => {
        const titles = index.pages[pageId]?.title ?? {};
        return titles[primaryLocale] ?? titles[fallbackLocale] ?? pageId;
    };
    const sectionTitle = (sectionKey) => {
        if (!sectionKey) return "";
        const titles = index.sections[sectionKey] ?? {};
        return titles[primaryLocale] ?? titles[fallbackLocale] ?? "";
    };

    const matches = [];
    for (const [order, entry] of index.entries.entries()) {
        const match = matchLabels(entry, needle, primaryLocale);
        if (match === null) continue;
        const pageLabel = pageTitle(entry.page);
        const sectionLabel = entry.scope === "field" ? sectionTitle(entry.section) : "";
        let context = "";
        if (entry.scope === "field") context = sectionLabel ? `${pageLabel} ${SEPARATOR} ${sectionLabel}` : pageLabel;
        else if (entry.scope === "section") context = pageLabel;
        matches.push({
            order,
            score: match.score,
            pageId: entry.page,
            href: `${index.pages[entry.page].href}${entry.target ? `#${entry.target}` : ""}`,
            label: match.label,
            pageLabel,
            sectionLabel,
            context,
            scope: entry.scope,
        });
    }

    matches.sort((left, right) => left.score - right.score || left.order - right.order);
    // Every match is returned: the rail scrolls inside its own max-height, and
    // a silent cap would announce a count the keyboard could not reach. With the
    // prose sites out of the index a wide query is a few hundred rows.
    const results = matches.map(({order, ...rest}) => rest);
    return {results, total: results.length};
}

/**
 * Which editors are view-only and which integration is the active source, for
 * the rail badges and the search rows. Pure: the caller applies it to the DOM.
 */
export function configMenuSourceState(config) {
    const source = topologySource(config);
    const legacyLocked = topologyEditorsLocked(config);
    const viewOnly = new Set();
    if (source !== "libreqos_network") viewOnly.add("libreqos_network");
    if (legacyLocked) {
        viewOnly.add("network");
        viewOnly.add("devices");
    }
    const definition = topologySourceDefinition(source);
    return {
        viewOnly,
        activeIntegration: definition?.integration ? source : null,
    };
}

// ── DOM ────────────────────────────────────────────────────────────────────

function element(tagName, className) {
    const node = document.createElement(tagName);
    if (className) node.className = className;
    return node;
}

function appendText(parent, tagName, className, text) {
    const node = element(tagName, className);
    node.textContent = text;
    parent.appendChild(node);
    return node;
}

/**
 * The page's `localStorage`, or null when the browser refuses it.
 *
 * A browser that blocks site data throws from the property accessor itself,
 * before `getItem`/`setItem` are ever reached, so the read needs its own guard:
 * `mountConfigMenuRail` runs at the top of every config page module, and a throw
 * here would abort the rest of that page's script.
 * @returns {Storage|null}
 */
function pageStorage() {
    try {
        return globalThis.localStorage ?? null;
    } catch {
        return null;
    }
}

function readStored(storage, groupId) {
    try {
        return storage?.getItem(`${GROUP_STORAGE_PREFIX}${groupId}`) ?? null;
    } catch {
        return null;
    }
}

function writeStored(storage, groupId, value) {
    try {
        storage?.setItem(`${GROUP_STORAGE_PREFIX}${groupId}`, value);
    } catch {
        // Storage can be blocked; the toggle still works for this visit.
    }
}

/** Writes one group's expanded state into the toggle, its marker and its list. */
function setGroupExpanded(group, expanded) {
    group.button.setAttribute("aria-expanded", String(expanded));
    group.marker.textContent = expanded ? "−" : "+";
    if (expanded) group.list.removeAttribute("hidden");
    else group.list.setAttribute("hidden", "");
}

function defaultNavigate(href) {
    const target = globalThis.location;
    if (!target) return;
    if (typeof target.assign === "function") target.assign(href);
    else target.href = href;
}

/** Builds the search box, its status line and its result list. */
function buildSearch() {
    const wrapper = element("div", "config-menu-search");
    wrapper.setAttribute("role", "search");

    const label = appendText(wrapper, "label", "visually-hidden", t("common.search.action"));
    label.setAttribute("id", "configMenuSearchLabel");
    label.setAttribute("for", "configMenuSearchInput");

    const input = element("input", "form-control form-control-sm config-menu-search-input");
    input.setAttribute("type", "search");
    input.setAttribute("id", "configMenuSearchInput");
    input.setAttribute("autocomplete", "off");
    input.setAttribute("spellcheck", "false");
    input.setAttribute("placeholder", t("common.search.placeholder"));
    input.setAttribute("aria-labelledby", "configMenuSearchLabel");
    input.setAttribute("role", "combobox");
    input.setAttribute("aria-autocomplete", "list");
    input.setAttribute("aria-expanded", "false");
    input.setAttribute("aria-controls", "configMenuSearchResults");
    wrapper.appendChild(input);

    const status = element("div", "config-menu-search-status");
    status.setAttribute("role", "status");
    status.setAttribute("aria-live", "polite");
    wrapper.appendChild(status);

    const results = element("ul", "config-menu-search-results");
    results.setAttribute("id", "configMenuSearchResults");
    results.setAttribute("role", "listbox");
    results.setAttribute("aria-labelledby", "configMenuSearchLabel");
    results.setAttribute("hidden", "");
    wrapper.appendChild(results);

    const empty = appendText(wrapper, "p", "config-menu-search-empty", t("config.common.menu.search_empty"));
    empty.setAttribute("hidden", "");
    return {wrapper, input, status, results, empty};
}

/** One result row: the matched label, then page and section as context. */
function buildResultRow(result, position, lockedPages) {
    const item = element("li", "config-menu-search-item");
    // The listbox owns its options, so the row wrapper is presentational: the
    // option is the listbox's owned child instead of a listitem's descendant.
    item.setAttribute("role", "none");
    const anchor = element("a", "config-menu-search-result");
    anchor.setAttribute("href", result.href);
    anchor.setAttribute("id", `configMenuSearchResult-${position}`);
    anchor.setAttribute("role", "option");
    anchor.setAttribute("aria-selected", "false");

    appendText(anchor, "span", "config-menu-search-result-label", result.label);
    const badge = element("span", "config-menu-search-badge");
    anchor.appendChild(badge);
    if (result.context) {
        appendText(anchor, "span", "config-menu-search-result-context", result.context);
    }
    item.appendChild(anchor);

    const row = {item, anchor, badge, pageId: result.pageId};
    applyLockBadge(row, lockedPages);
    return row;
}

function applyLockBadge(row, lockedPages) {
    const locked = lockedPages.has(row.pageId);
    row.anchor.classList?.toggle?.("config-menu-search-result-locked", locked);
    row.badge.textContent = "";
    if (!locked) {
        row.anchor.removeAttribute("title");
        return;
    }
    const icon = element("i", LOCK_ICON_CLASS);
    icon.setAttribute("aria-hidden", "true");
    row.badge.appendChild(icon);
    row.anchor.setAttribute("title", t("config.common.menu.view_only"));
}

/**
 * Mounts the rail's contents and every listener it needs.
 *
 * The container is emptied first: rendering replaces the rail, so the previous
 * listeners are gone with it and this is the only place that can re-attach the
 * collapse and search state for the new DOM.
 * @param {HTMLElement} container `#configMenuContainer`.
 * @param {{groups: {id: string, label: string, items: object[]}[],
 *   index?: object, storage?: Storage, localeTag?: string, navigate?: (href: string) => void}} options
 * @returns {{search: object, applySourceState: (state: object) => void,
 *   elements: object, groups: Map<string, object>}}
 */
export function mountConfigMenuRail(container, options) {
    const index = options.index ?? CONFIG_INDEX;
    const storage = options.storage ?? pageStorage();
    const localeTag = options.localeTag ?? locale();
    const navigate = options.navigate ?? defaultNavigate;
    const {groups} = options;

    container.textContent = "";
    const search = buildSearch();
    container.appendChild(search.wrapper);

    const nav = element("nav", "config-menu-groups");
    nav.setAttribute("aria-label", t("config.common.menu.aria"));
    container.appendChild(nav);

    const railLinks = new Map();
    const groupViews = new Map();
    for (const group of groups) {
        const wrapper = element("div", "config-menu-group");
        wrapper.setAttribute("data-group", group.id);

        const toggle = element("button", "config-menu-group-toggle");
        toggle.setAttribute("type", "button");
        toggle.setAttribute("data-group-toggle", group.id);
        toggle.setAttribute("aria-controls", `configMenuGroupList-${group.id}`);
        appendText(toggle, "span", "config-menu-group-label", group.label);
        const marker = appendText(toggle, "span", "config-menu-group-marker", "");
        marker.setAttribute("aria-hidden", "true");
        wrapper.appendChild(toggle);

        const list = element("ul", "config-menu");
        list.setAttribute("id", `configMenuGroupList-${group.id}`);
        for (const item of group.items) {
            const row = element("li", `config-menu-item${item.sub ? " config-menu-item-sub" : ""}`);
            const anchor = element("a", "config-menu-link text-decoration-none");
            anchor.setAttribute("href", item.href);
            anchor.setAttribute("data-menu-id", item.id);
            if (item.active) anchor.classList?.add?.("active");
            const icon = element("i", `fa ${item.icon}`);
            anchor.appendChild(icon);
            appendText(anchor, "span", null, item.text);
            const badge = element("span", "config-menu-badge");
            anchor.appendChild(badge);
            row.appendChild(anchor);
            list.appendChild(row);
            railLinks.set(item.id, {anchor, badge});
        }
        wrapper.appendChild(list);
        nav.appendChild(wrapper);

        // A group is open when it holds the current page, so the operator can see
        // where they are, and otherwise keeps what the last visit left in
        // storage. The helper already resolved each item's `active` flag: reading
        // it here is the one active predicate, and no stored value means expanded.
        const view = {
            button: toggle,
            marker,
            list,
            expanded: group.items.some((item) => item.active) || readStored(storage, group.id) !== GROUP_COLLAPSED,
        };
        groupViews.set(group.id, view);
        setGroupExpanded(view, view.expanded);
        toggle.addEventListener("click", () => {
            view.expanded = !view.expanded;
            setGroupExpanded(view, view.expanded);
            writeStored(storage, group.id, view.expanded ? GROUP_EXPANDED : GROUP_COLLAPSED);
        });
    }

    const state = {locked: new Set(), rows: [], active: -1};

    const updateSelection = () => {
        for (const [position, row] of state.rows.entries()) {
            const selected = position === state.active;
            row.anchor.setAttribute("aria-selected", String(selected));
            if (selected) {
                search.input.setAttribute("aria-activedescendant", row.anchor.getAttribute("id"));
                row.anchor.scrollIntoView?.({block: "nearest"});
            }
        }
        if (state.active < 0) search.input.removeAttribute("aria-activedescendant");
    };

    const clearResults = () => {
        state.rows = [];
        state.active = -1;
        search.results.textContent = "";
        search.results.setAttribute("hidden", "");
        search.empty.setAttribute("hidden", "");
        search.status.textContent = "";
        search.input.setAttribute("aria-expanded", "false");
        search.input.removeAttribute("aria-activedescendant");
    };

    const run = (raw) => {
        const query = String(raw ?? "");
        if (query.trim().length === 0) {
            clearResults();
            return {results: [], total: 0};
        }
        const found = searchConfigIndex(query, {index, locale: localeTag});
        state.rows = [];
        state.active = -1;
        search.results.textContent = "";
        for (const [position, result] of found.results.entries()) {
            const row = buildResultRow(result, position, state.locked);
            state.rows.push(row);
            search.results.appendChild(row.item);
        }
        search.status.textContent = tn("config.common.menu.search_results", found.total);
        // A zero-result query has no listbox to expand: the status line and the
        // empty message are its only output, matching the empty-query path.
        if (found.total === 0) {
            search.results.setAttribute("hidden", "");
            search.input.setAttribute("aria-expanded", "false");
            search.empty.removeAttribute("hidden");
        } else {
            search.results.removeAttribute("hidden");
            search.input.setAttribute("aria-expanded", "true");
            search.empty.setAttribute("hidden", "");
        }
        search.input.removeAttribute("aria-activedescendant");
        return found;
    };

    search.input.addEventListener("input", () => run(search.input.value));
    // translatable: false — "ArrowDown" "ArrowUp" "Enter" "Escape" are keyboard event keys, not copy
    search.input.addEventListener("keydown", (event) => {
        const key = event.key;
        if (key === "ArrowDown" || key === "ArrowUp") {
            if (state.rows.length === 0) return;
            event.preventDefault();
            const step = key === "ArrowDown" ? 1 : -1;
            // No selection yet: Down starts at the first row, Up at the last.
            // Adding `step` to the -1 sentinel would wrap to the second-to-last.
            state.active = state.active < 0
                ? (step === 1 ? 0 : state.rows.length - 1)
                : (state.active + step + state.rows.length) % state.rows.length;
            updateSelection();
            return;
        }
        if (key === "Enter") {
            const row = state.rows[state.active < 0 ? (state.rows.length === 1 ? 0 : -1) : state.active];
            if (!row) return;
            event.preventDefault();
            navigate(row.anchor.getAttribute("href"));
            return;
        }
        if (key === "Escape") {
            event.preventDefault();
            search.input.value = "";
            clearResults();
        }
    });

    const applyLockedPages = (lockedPages) => {
        state.locked = lockedPages instanceof Set ? lockedPages : new Set(lockedPages ?? []);
        for (const row of state.rows) applyLockBadge(row, state.locked);
    };

    const applySourceState = (sourceState) => {
        const viewOnly = sourceState?.viewOnly instanceof Set
            ? sourceState.viewOnly
            : new Set(sourceState?.viewOnly ?? []);
        for (const id of TOPOLOGY_EDITOR_IDS) {
            const link = railLinks.get(id);
            if (!link) continue;
            const locked = viewOnly.has(id);
            link.anchor.classList?.toggle?.("config-menu-link-viewonly", locked);
            link.anchor.setAttribute("title", locked ? t("config.common.menu.view_only") : "");
            link.badge.textContent = "";
            if (locked) {
                const icon = element("i", `${LOCK_ICON_CLASS} ms-1`);
                icon.setAttribute("aria-hidden", "true");
                link.badge.appendChild(icon);
            }
        }
        for (const page of INTEGRATION_PAGES) {
            const link = railLinks.get(page.id);
            if (!link) continue;
            const active = sourceState?.activeIntegration === page.id;
            link.anchor.setAttribute("title", active ? t("config.common.menu.active_source") : "");
            link.badge.textContent = "";
            if (active) {
                const dot = element("i", VENDOR_DOT_CLASS);
                dot.setAttribute("aria-hidden", "true");
                link.badge.appendChild(dot);
            }
        }
        applyLockedPages(sourceState?.viewOnly ?? new Set());
    };

    return {
        elements: {search, nav, groups: groupViews, links: railLinks},
        search: {run, clear: clearResults},
        applySourceState,
    };
}
