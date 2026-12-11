#!/usr/bin/env node
// Builds the settings search index from the pages and the locale catalogs.
//
// The index is derived, never hand-written: every `static2/config_*.html` page
// is paired with its rail entry (from `config_menu_data.mjs`), and every
// `data-i18n*` occurrence on it becomes one entry carrying the page, its
// section, the catalog key and the label in all served locales. `--check`
// regenerates the bytes in memory and fails when the checked-in artefact
// differs, which is how the build contract keeps a page edit from silently
// shipping a stale search; it never writes, so a stale commit stays visible.
//
// Ordering and content are deterministic (sorted pages, document order within a
// page, no timestamps), so a regeneration is a pure function of the inputs.
//
// Scope: the index holds names, not prose. Page titles, section titles and field
// labels are entries; a help sentence, subtitle, hint, note, warning or
// description is not, because a result row that quotes a paragraph is not a
// destination the operator can recognise. The last segment of the key decides
// (see PROSE_SUFFIXES), so `…listen` is a label and `…listen_help` is prose. The
// filter is applied to field sites, and the section dictionary is filled from
// the field rows that survive it: a heading is stored only where a result can
// show it.
//
// Label keys are injected: the index generator reads the structure with an
// identity translator, because it must not translate through a browser catalog.

import {existsSync, readFileSync, readdirSync, writeFileSync} from "node:fs";
import {dirname, join, resolve} from "node:path";
import {fileURLToPath} from "node:url";

import {configMenuPageList} from "./src/config/config_menu_data.mjs";
import {FALLBACK_LOCALE} from "./src/i18n/locale.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const NODE_MANAGER_DIR = resolve(HERE, "..");
const STATIC_DIR = resolve(NODE_MANAGER_DIR, "static2");
const CATALOG_DIR = resolve(STATIC_DIR, "i18n");
const OUTPUT_PATH = resolve(HERE, "src/config/config_index.generated.mjs");

const PAGE_NAME = /^config_[A-Za-z0-9_]+\.html$/;
// A key whose last segment (`.`- or `_`-separated) is one of these names prose,
// not a label: "…/listen_help" and "…/capacity.subtitle" are explanations a
// result row cannot usefully stand for. Keep this list and the generated file's
// header in step; restoring prose to the index is a scope change, not a fix.
const PROSE_SUFFIXES = ["subtitle", "help", "hint", "note", "warning", "description"];
// The same bounded tag reader the i18n candidate scan uses: a quoted `>` stays
// inside the tag, and a `>` inside text never opens one.
const START_OR_END_TAG = /<(\/?)([a-zA-Z][\w:-]*)((?:"[^"]*"|'[^']*'|[^>"'])*)>/g;
const ATTRIBUTE = /([:\w-]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;
const TRANSLATABLE_ATTRIBUTES = ["data-i18n-title", "data-i18n-placeholder", "data-i18n-aria-label", "data-i18n-alt"];
const VOID_ELEMENTS = new Set([
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta",
    "param", "source", "track", "wbr",
]);
// The page and section headings that give a field its context. They are the
// classes `static2/*.html` already uses; the generator invents no marker.
const PANEL_CLASS = "lqos-config-panel";
const SECTION_CLASS = "lqos-config-section";
const PANEL_TITLE_CLASS = "lqos-config-panel-title";
const SECTION_TITLE_CLASS = "lqos-config-section-title";
// translatable: false — build-time diagnostics, never rendered in the UI
const DIAGNOSTIC = {
    noTitle: "has no lqos-config-panel-title, so the page cannot be named",
    noSites: "has no data-i18n attribute, so the search could never reach it",
    unknownPage: "is not in the config rail structure (config_menu_data.mjs)",
    missingPageFile: "is in the rail structure but static2 has no such page",
    unknownKey: "uses a data-i18n key that en.json does not define",
    emptyLabels: "resolves to no text in en.json",
    missingCatalog: "is listed by locales.json but the catalog file is missing",
    stale: "is stale: run node js_build/config_index.mjs",
    missingOutput: "is missing: run node js_build/config_index.mjs",
    invalidPayload: "does not parse as the generated CONFIG_INDEX payload",
};

/** The parsed payload of a generated artefact, or null when it is not one. */
function parseArtefact(text) {
    const match = /JSON\.parse\(("(?:[^"\\]|\\.)*")\)/.exec(text);
    if (!match) return null;
    try {
        return JSON.parse(JSON.parse(match[1]));
    } catch {
        return null;
    }
}

// ── catalog text ───────────────────────────────────────────────────────────

const ENTITIES = new Map([
    ["&amp;", "&"], ["&lt;", "<"], ["&gt;", ">"], ["&quot;", '"'],
    ["&#39;", "'"], ["&apos;", "'"], ["&nbsp;", " "],
]);

/** Catalog markup and entities as the plain text a result row shows. */
function plainText(raw) {
    let text = String(raw ?? "").replace(/<[^>]*>/g, " ");
    for (const [entity, character] of ENTITIES) text = text.split(entity).join(character);
    text = text.replace(/&#(\d+);/g, (whole, code) => String.fromCodePoint(Number(code)));
    text = text.replace(/&#x([0-9a-f]+);/gi, (whole, code) => String.fromCodePoint(parseInt(code, 16)));
    return text.replace(/\s+/g, " ").trim();
}

/**
 * Every text a message renders: one string, or one per plural variant. The
 * order is the catalog's, so the first variant is the one a result row shows.
 * @returns {string[]|null} Null when the catalog does not define the key.
 */
function messageVariants(messages, key) {
    if (!Object.prototype.hasOwnProperty.call(messages, key)) return null;
    const raw = messages[key];
    if (typeof raw === "string") {
        const text = plainText(raw);
        return text ? [text] : [];
    }
    if (raw && typeof raw === "object" && !Array.isArray(raw)) {
        return Object.values(raw)
            .filter((variant) => typeof variant === "string")
            .map(plainText)
            .filter((text) => text.length > 0);
    }
    return null;
}

/**
 * True when the key names prose rather than a field label. The last segment is
 * split on both `.` and `_`, so `…listen_help`, `…help` and `…note` all count.
 */
function isProseKey(key) {
    const last = String(key).split(/[._]/).at(-1);
    return PROSE_SUFFIXES.includes(last);
}

function loadCatalogs(catalogDir, locales) {
    const catalogs = new Map();
    for (const locale of locales) {
        const path = join(catalogDir, `${locale}.json`);
        if (!existsSync(path)) {
            throw new Error(`${path} ${DIAGNOSTIC.missingCatalog}`);
        }
        const parsed = JSON.parse(readFileSync(path, "utf8"));
        const messages = parsed && typeof parsed.messages === "object" ? parsed.messages : {};
        catalogs.set(locale, messages);
    }
    return catalogs;
}

/**
 * One message key resolved for every served locale, falling back to the
 * fallback catalog when a translation is missing (a partial locale is a
 * legitimate state; a missing English key is not).
 */
function labelsByLocale(key, catalogs, where) {
    const labels = {};
    const fallback = messageVariants(catalogs.get(FALLBACK_LOCALE), key);
    if (fallback === null) throw new Error(`${where} ${DIAGNOSTIC.unknownKey}: ${key}`);
    if (fallback.length === 0) throw new Error(`${where} ${DIAGNOSTIC.emptyLabels}: ${key}`);
    for (const [locale, messages] of catalogs) {
        const variants = messageVariants(messages, key);
        if (variants === null || variants.length === 0) {
            labels[locale] = [...fallback];
            continue;
        }
        labels[locale] = variants;
    }
    return labels;
}

/** The single string a page or section heading shows in each locale. */
function headingByLocale(key, catalogs, where) {
    const labels = labelsByLocale(key, catalogs, where);
    const headings = {};
    for (const [locale, variants] of Object.entries(labels)) headings[locale] = variants[0];
    return headings;
}

// ── page scanning ──────────────────────────────────────────────────────────

function parseAttributes(source) {
    const attributes = new Map();
    for (const match of source.matchAll(ATTRIBUTE)) {
        const name = match[1].toLowerCase();
        if (!attributes.has(name)) attributes.set(name, match[2] ?? match[3] ?? match[4] ?? "");
    }
    return attributes;
}

function hasClass(attributes, name) {
    const value = attributes.get("class");
    return typeof value === "string" && value.split(/\s+/).includes(name);
}

/** Comments, scripts and styles blanked, so their text cannot become a site. */
function visibleSource(source) {
    return source
        .replace(/<!--[\s\S]*?-->/g, (whole) => " ".repeat(whole.length))
        .replace(/<script\b[\s\S]*?<\/script\s*>/gi, (whole) => " ".repeat(whole.length))
        .replace(/<style\b[\s\S]*?<\/style\s*>/gi, (whole) => " ".repeat(whole.length));
}

/**
 * The translatable sites of one page, with the section they sit under.
 *
 * A section is the nearest `lqos-config-section` heading in scope; a page with
 * section headings that are not wrapped in one (the Dataplane page) attributes
 * them through the enclosing panel, which is why the panel records the last
 * heading it saw. Sites are deduplicated on (section, key): three identical
 * "Add" buttons are one destination, and the first target id stands for them.
 * @returns {{titleKey: string, sites: {key: string, section: string|null, target: string|null, scope: string}[]}}
 */
function scanPage(source, page) {
    const body = visibleSource(source);
    const stack = [];
    const ids = new Set();
    const sites = [];
    const seen = new Set();
    let titleKey = null;

    const scopeOf = (attributes) => {
        if (hasClass(attributes, PANEL_CLASS)) return {kind: "panel", titleKey: null, sectionKey: null};
        if (hasClass(attributes, SECTION_CLASS)) return {kind: "section", titleKey: null};
        return null;
    };
    const nearestScope = (kind) => {
        for (let index = stack.length - 1; index >= 0; index -= 1) {
            const scope = stack[index].scope;
            if (scope && scope.kind === kind) return scope;
        }
        return null;
    };
    const nearestId = () => {
        for (let index = stack.length - 1; index >= 0; index -= 1) {
            if (stack[index].attributes.has("id")) return stack[index].attributes.get("id");
        }
        return null;
    };
    const sectionFor = () => {
        const section = nearestScope("section");
        if (section && section.titleKey) return section.titleKey;
        const panel = nearestScope("panel");
        return panel && panel.sectionKey ? panel.sectionKey : null;
    };

    for (const match of body.matchAll(START_OR_END_TAG)) {
        const [, closing, rawName, rawAttributes] = match;
        const name = rawName.toLowerCase();
        if (closing === "/") {
            const open = stack.map((element) => element.name).lastIndexOf(name);
            if (open !== -1) stack.length = open;
            continue;
        }
        const attributes = parseAttributes(rawAttributes);
        if (attributes.has("id")) ids.add(attributes.get("id"));

        const scope = scopeOf(attributes);
        const isPanelTitle = hasClass(attributes, PANEL_TITLE_CLASS);
        const isSectionTitle = hasClass(attributes, SECTION_TITLE_CLASS);
        if (isPanelTitle) {
            const key = attributes.get("data-i18n");
            if (key) {
                const panel = nearestScope("panel");
                if (panel && !panel.titleKey) panel.titleKey = key;
                if (titleKey === null) titleKey = key;
            }
        }
        if (isSectionTitle) {
            const key = attributes.get("data-i18n");
            if (key) {
                const section = nearestScope("section");
                if (section) section.titleKey = key;
                const panel = nearestScope("panel");
                if (panel) panel.sectionKey = key;
            }
        }

        // A page or section heading names the place it introduces, not a field
        // inside it: its own result carries no section of its own. Only the
        // page's own title is a `page` row; a later panel heading introduces a
        // section of that page, so its result still shows the page as context.
        const isPageTitle = isPanelTitle && titleKey !== null && attributes.get("data-i18n") === titleKey;
        const scope_ = isPageTitle ? "page" : (isPanelTitle || isSectionTitle ? "section" : "field");
        const section = scope_ === "field" ? sectionFor() : null;
        const forId = attributes.get("for");
        const ownId = attributes.get("id");
        const target = forId || ownId || nearestId() || null;

        const keys = [];
        if (attributes.has("data-i18n")) keys.push(attributes.get("data-i18n"));
        for (const attribute of TRANSLATABLE_ATTRIBUTES) {
            if (attributes.has(attribute)) keys.push(attributes.get(attribute));
        }
        for (const key of keys) {
            const dedupe = `${section || ""}|${key}`;
            if (seen.has(dedupe)) continue;
            seen.add(dedupe);
            sites.push({key, section, target, scope: scope_});
        }

        if (!VOID_ELEMENTS.has(name) && !/\/\s*$/.test(rawAttributes)) {
            stack.push({name, attributes, scope});
        }
    }

    if (titleKey === null) {
        throw new Error(`${page.file} ${DIAGNOSTIC.noTitle}`);
    }
    if (sites.length === 0) {
        throw new Error(`${page.file} ${DIAGNOSTIC.noSites}`);
    }
    // A fragment is only kept when it names an id this page really has: the
    // generator proves the target instead of guessing at one, and a page edit
    // that drops an input silently drops its fragment rather than creating a
    // dead link.
    for (const site of sites) {
        if (site.target && !ids.has(site.target)) site.target = null;
    }
    return {titleKey, sites};
}

// ── index assembly ─────────────────────────────────────────────────────────

function readLocales(catalogDir) {
    const path = join(catalogDir, "locales.json");
    const parsed = JSON.parse(readFileSync(path, "utf8"));
    if (!Array.isArray(parsed) || parsed.length === 0) {
        throw new Error(`${path} must list at least one locale`);
    }
    return parsed.map((entry) => entry.tag);
}

/**
 * Builds the index in memory. Pure: the same inputs produce the same bytes.
 * @param {{staticDir?: string, catalogDir?: string, pages?: object[]}} [options]
 *   Directories and rail page list, for tests; the real defaults are the tree
 *   this script ships in.
 * @returns {object}
 */
export function buildConfigIndex(options = {}) {
    const staticDir = options.staticDir ?? STATIC_DIR;
    const catalogDir = options.catalogDir ?? CATALOG_DIR;
    const locales = readLocales(catalogDir);
    const catalogs = loadCatalogs(catalogDir, locales);
    const pages = options.pages ?? configMenuPageList();

    const pageFiles = readdirSync(staticDir, {withFileTypes: true})
        .filter((entry) => entry.isFile() && PAGE_NAME.test(entry.name))
        .map((entry) => entry.name)
        .sort();
    const byHref = new Map(pages.map((page) => [page.href, page]));
    for (const file of pageFiles) {
        if (!byHref.has(file)) throw new Error(`static2/${file} ${DIAGNOSTIC.unknownPage}`);
    }
    const fileSet = new Set(pageFiles);
    for (const page of pages) {
        if (!fileSet.has(page.href)) throw new Error(`${page.href} ${DIAGNOSTIC.missingPageFile}`);
    }

    const pageTable = {};
    const sectionTable = {};
    const entries = [];
    for (const file of pageFiles) {
        const page = byHref.get(file);
        const source = readFileSync(join(staticDir, file), "utf8");
        const where = `static2/${file}`;
        const {titleKey, sites} = scanPage(source, {file});
        pageTable[page.id] = {
            href: file,
            title: headingByLocale(titleKey, catalogs, where),
        };
        const pageEntries = [];
        for (const site of sites) {
            if (site.scope === "field" && isProseKey(site.key)) continue;
            pageEntries.push({
                page: page.id,
                section: site.section,
                scope: site.scope,
                key: site.key,
                target: site.target,
                labels: labelsByLocale(site.key, catalogs, where),
            });
        }
        // The section table is filled from the rows that survive, so a heading
        // materializes only where a field result can show it as context: a
        // section that carried nothing but prose cannot supply a rendered
        // context, and storing it would be generated data nothing reads.
        for (const entry of pageEntries) {
            if (entry.scope !== "field" || !entry.section || sectionTable[entry.section]) continue;
            sectionTable[entry.section] = headingByLocale(entry.section, catalogs, where);
        }
        entries.push(...pageEntries);
    }

    return {
        locales,
        pages: pageTable,
        sections: sectionTable,
        entries,
    };
}

const HEADER = `// Generated by js_build/config_index.mjs from static2/config_*.html and the
// locale catalogs. Do not edit by hand: run \`node js_build/config_index.mjs\`.
// \`--check\` fails while this file is stale, and js_build/test-build-contract.sh
// runs it on every build.
//
// Scope: names, not prose. Page titles, section titles and field labels are
// entries; a key whose last segment is subtitle/help/hint/note/warning/
// description is an explanation and is deliberately absent. Do not "restore"
// that prose: a result row quoting a paragraph is not a destination, and the
// generator's header states the same rule.
//
// The payload is one JSON literal because every string in it is catalog text
// that is already translated: as a single parsed payload the i18n candidate
// scan does not mistake generated data for copy written in this file, and the
// i18n extractor is the gate that keeps that distinction honest.
`;

/**
 * The artefact's exact bytes. Deterministic: no timestamps, sorted pages and
 * document order within a page.
 * @param {object} index
 * @returns {string}
 */
export function serializeConfigIndex(index) {
    return `${HEADER}\nexport const CONFIG_INDEX = JSON.parse(${JSON.stringify(JSON.stringify(index))});\n`;
}

/**
 * Compares the checked-in artefact with a fresh build.
 * @param {{outputPath?: string, staticDir?: string, catalogDir?: string}} [options]
 * @returns {{ok: boolean, reason?: string}}
 */
export function checkConfigIndex(options = {}) {
    const outputPath = options.outputPath ?? OUTPUT_PATH;
    let expected;
    try {
        expected = serializeConfigIndex(buildConfigIndex(options));
    } catch (error) {
        return {ok: false, reason: error.message};
    }
    if (!existsSync(outputPath)) {
        return {ok: false, reason: `${outputPath} ${DIAGNOSTIC.missingOutput}`};
    }
    const actual = readFileSync(outputPath, "utf8");
    if (actual === expected) return {ok: true};
    if (parseArtefact(actual) === null) {
        return {ok: false, reason: `${outputPath} ${DIAGNOSTIC.invalidPayload}`};
    }
    return {ok: false, reason: `${outputPath} ${DIAGNOSTIC.stale}`};
}

function main(argv) {
    const check = argv.includes("--check");
    const unknown = argv.filter((argument) => argument !== "--check");
    if (unknown.length > 0) {
        console.error(`[config-index] unknown argument: ${unknown.join(" ")}`);
        return 2;
    }
    if (check) {
        const result = checkConfigIndex();
        if (!result.ok) {
            console.error(`[config-index] ${result.reason}`);
            return 1;
        }
        console.log("[config-index] the checked-in index matches the pages and catalogs.");
        return 0;
    }
    const index = buildConfigIndex();
    writeFileSync(OUTPUT_PATH, serializeConfigIndex(index), "utf8");
    console.log(
        `[config-index] wrote ${index.entries.length} entr(ies) for ${Object.keys(index.pages).length} page(s)` +
        ` in ${index.locales.join(", ")}`,
    );
    return 0;
}if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
    process.exitCode = main(process.argv.slice(2));
}
