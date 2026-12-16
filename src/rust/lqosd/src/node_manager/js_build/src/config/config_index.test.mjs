// Contract tests for the generated settings search index.
//
// The real tree is the primary fixture: every `static2/config_*.html` page must
// appear once, the vendor pages included even though the rail only renders them
// on an integration page, and every fragment must name an id its page really
// has. The temporary fixtures cover what the real pages do not contain (plural
// labels, attribute-only sites, comments, a missing translation, prose that must
// stay out of the index) and the staleness rules `--check` enforces.

import assert from "node:assert/strict";
import {execFileSync} from "node:child_process";
import {mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync} from "node:fs";
import {tmpdir} from "node:os";
import {dirname, join, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {buildConfigIndex, checkConfigIndex, serializeConfigIndex} from "../../config_index.mjs";
import {scanCode} from "../../i18n/candidates.mjs";
import {CONFIG_INDEX} from "./config_index.generated.mjs";
import {configMenuPageList} from "./config_menu_data.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const NODE_MANAGER_DIR = resolve(HERE, "../../..");
const STATIC_DIR = resolve(NODE_MANAGER_DIR, "static2");
const CATALOG_DIR = resolve(STATIC_DIR, "i18n");
const GENERATOR = resolve(NODE_MANAGER_DIR, "js_build/config_index.mjs");
const GENERATED_PATH = resolve(HERE, "config_index.generated.mjs");

const roots = [];

test.after(() => {
    for (const root of roots) rmSync(root, {recursive: true, force: true});
});

function temporaryTree() {
    const root = mkdtempSync(join(tmpdir(), "lqos-config-index-"));
    roots.push(root);
    return root;
}

/** A node_manager-shaped fixture: `static2/config_*.html` plus its catalogs. */
function fixture({pages, messages}) {
    const root = temporaryTree();
    const staticDir = join(root, "static2");
    const catalogDir = join(staticDir, "i18n");
    mkdirSync(catalogDir, {recursive: true});
    for (const page of pages) {
        writeFileSync(join(staticDir, page.href), page.html, "utf8");
    }
    writeFileSync(
        join(catalogDir, "locales.json"),
        JSON.stringify([
            {tag: "en", name: "English", dir: "ltr"},
            {tag: "es", name: "Español", dir: "ltr"},
            {tag: "pt-BR", name: "Português (Brasil)", dir: "ltr"},
        ]),
        "utf8",
    );
    for (const [tag, entries] of Object.entries(messages)) {
        writeFileSync(join(catalogDir, `${tag}.json`), JSON.stringify({locale: tag, dir: "ltr", messages: entries}), "utf8");
    }
    return {root, staticDir, catalogDir};
}

const RICH_MESSAGES = {
    "fixture.rich.title": "Rich Page",
    "fixture.rich.section": "Section One",
    "fixture.rich.nested": "Nested Section",
    "fixture.rich.label": "Alpha Label",
    "fixture.rich.placeholder": "Type a value",
    "fixture.rich.after": "After the Void",
    "fixture.rich.label_help": "Explains the label, and is not a destination",
    "fixture.rich.prose_section": "Only Explanations",
    "fixture.rich.prose_only_help": "The only text this section carries",
    "fixture.es_missing": "Only English",
    "plural.key": {one: "{count} row", other: "{count} rows"},
};

const RICH_HTML = `<div class="lqos-config-page">
    <section class="lqos-config-panel">
        <h5 class="lqos-config-panel-title" data-i18n="fixture.rich.title">Rich Page</h5>
        <!-- <label data-i18n="fixture.rich.label">Commented out, never a site</label> -->
        <script>const markup = '<div data-i18n="fixture.rich.label"></div>';</script>
        <div class="lqos-config-section">
            <h6 class="lqos-config-section-title" data-i18n="fixture.rich.section">Section One</h6>
            <label for="alphaInput" data-i18n="fixture.rich.label">Alpha Label</label>
            <div class="form-text" data-i18n="fixture.rich.label_help">Explains the label</div>
            <input id="alphaInput" type="text" data-i18n-placeholder="fixture.rich.placeholder">
            <label for="ghostTarget" data-i18n="fixture.rich.after">After the Void</label>
        </div>
        <div class="lqos-config-section">
            <h6 class="lqos-config-section-title" data-i18n="fixture.rich.nested">Nested Section</h6>
            <label for="alphaInput" data-i18n="plural.key">1 row</label>
            <label for="alphaInput" data-i18n="fixture.es_missing">Only English</label>
        </div>
        <div class="lqos-config-section">
            <h6 class="lqos-config-section-title" data-i18n="fixture.rich.prose_section">Only Explanations</h6>
            <div class="form-text" data-i18n="fixture.rich.prose_only_help">The only text this section carries</div>
        </div>
    </section>
</div>`;

const PLAIN_HTML = `<div class="lqos-config-page">
    <section class="lqos-config-panel">
        <h5 class="lqos-config-panel-title" data-i18n="fixture.plain.title">Plain Page</h5>
        <label data-i18n="fixture.plain.label">Plain Label</label>
    </section>
</div>`;

const FIXTURE_PAGES = [
    {id: "rich", href: "config_rich.html", group: "system", sub: false},
    {id: "plain", href: "config_plain.html", group: "system", sub: false},
];

function fixtureMessages() {
    return {
        en: {...RICH_MESSAGES, "fixture.plain.title": "Plain Page", "fixture.plain.label": "Plain Label"},
        es: {
            "fixture.rich.title": "Página rica",
            "fixture.rich.section": "Sección uno",
            "fixture.rich.nested": "Sección anidada",
            "fixture.rich.label": "Etiqueta alfa",
            // "fixture.rich.placeholder" is deliberately absent: the label falls back to English.
            "fixture.rich.after": "Tras el hueco",
            "fixture.rich.label_help": "Explica la etiqueta y no es un destino",
            "fixture.rich.prose_section": "Solo explicaciones",
            "fixture.rich.prose_only_help": "El único texto de esta sección",
            "plural.key": {one: "{count} fila", other: "{count} filas"},
            "fixture.plain.title": "Página simple",
            "fixture.plain.label": "Etiqueta simple",
        },
        "pt-BR": {
            "fixture.rich.title": "Página rica",
            "fixture.rich.section": "Seção um",
            "fixture.rich.nested": "Seção aninhada",
            "fixture.rich.label": "Rótulo alfa",
            "fixture.rich.placeholder": "Digite um valor",
            "fixture.rich.after": "Depois do vazio",
            "fixture.rich.label_help": "Explica o rótulo e não é um destino",
            "fixture.rich.prose_section": "Apenas explicações",
            "fixture.rich.prose_only_help": "O único texto desta seção",
            "plural.key": {one: "{count} linha", other: "{count} linhas"},
            "fixture.es_missing": "Apenas inglês",
            "fixture.plain.title": "Página simples",
            "fixture.plain.label": "Rótulo simples",
        },
    };
}

function buildFixture(messages = fixtureMessages()) {
    const tree = fixture({
        pages: [{href: "config_rich.html", html: RICH_HTML}, {href: "config_plain.html", html: PLAIN_HTML}],
        messages,
    });
    return {...tree, index: buildConfigIndex({...tree, pages: FIXTURE_PAGES})};
}

const entryOf = (index, key) => index.entries.filter((entry) => entry.key === key);

// ── the real tree ──────────────────────────────────────────────────────────

test("every config page is in the index, vendor pages included", () => {
    const pages = configMenuPageList((key) => key);
    assert.equal(pages.length, 29, "the rail structure lists all 29 config pages");
    assert.deepEqual(Object.keys(CONFIG_INDEX.pages).sort(), pages.map((page) => page.id).sort());

    const files = readdirSync(STATIC_DIR)
        .filter((name) => /^config_.*\.html$/.test(name))
        .sort();
    assert.deepEqual(
        Object.values(CONFIG_INDEX.pages).map((page) => page.href).sort(),
        files,
        "the index covers exactly the pages static2 ships, including the vendor pages",
    );

    for (const vendor of ["uisp", "splynx", "visp", "netzur", "ispbox", "powercode", "sonar", "wispgate"]) {
        assert.ok(
            CONFIG_INDEX.entries.some((entry) => entry.page === vendor),
            `${vendor} must be searchable even though the rail hides it off the integration pages`,
        );
    }
    // The index holds names, not prose: page titles, section titles and field
    // labels. The floor moves with the pages; the classification is asserted below.
    assert.ok(CONFIG_INDEX.entries.length >= 450, `expected the label set, found ${CONFIG_INDEX.entries.length}`);
});

test("the documented examples resolve to page, section and label", () => {
    // "listen" must land on General Settings ▸ Node and WebUI ▸ Web Server Listen
    // Address with a fragment, which is the reason the index exists.
    const [listen] = CONFIG_INDEX.entries.filter((entry) => entry.key === "config.general.node.listen");
    assert.equal(listen.page, "general");
    assert.equal(listen.section, "config.general.node.title");
    assert.equal(listen.scope, "field");
    assert.equal(listen.target, "webserverListen");
    assert.deepEqual(listen.labels.en, ["Web Server Listen Address"]);
    assert.match(listen.labels.es[0], /escucha/);
    assert.match(listen.labels["pt-BR"][0], /escuta/);
    assert.equal(CONFIG_INDEX.pages.general.title.en, "General Settings");
    assert.deepEqual(CONFIG_INDEX.sections["config.general.node.title"], {
        en: "Node and WebUI",
        es: "Nodo e interfaz web",
        "pt-BR": "Nó e interface web",
    });
});

test("the index holds labels, not prose", () => {
    const prose = /[._](?:subtitle|help|hint|note|warning|description)$/;
    const offenders = CONFIG_INDEX.entries.filter((entry) => prose.test(entry.key));
    assert.deepEqual(offenders.map((entry) => entry.key), [], "help prose must stay out of the index");

    // The label the prose explains is still a destination. The page table is
    // untouched by the filter, and a section heading is kept only where a
    // surviving field row can show it as context.
    assert.ok(CONFIG_INDEX.entries.some((entry) => entry.key === "config.general.node.listen"));
    assert.ok(!CONFIG_INDEX.entries.some((entry) => entry.key === "config.general.node.listen_help"));
    assert.ok(Object.keys(CONFIG_INDEX.pages).length >= 29);
    assert.ok(Object.keys(CONFIG_INDEX.sections).length >= 50);
    assert.ok(CONFIG_INDEX.sections["config.general.node.title"]);
});

test("every section heading in the dictionary is one a field row points at", () => {
    const referenced = new Set(
        CONFIG_INDEX.entries
            .filter((entry) => entry.scope === "field" && entry.section)
            .map((entry) => entry.section),
    );
    assert.deepEqual(
        Object.keys(CONFIG_INDEX.sections).sort(),
        [...referenced].sort(),
        "a heading no field row references cannot supply rendered context",
    );
});

test("an occurrence appears once per page, section and key", () => {
    const seen = new Set();
    for (const entry of CONFIG_INDEX.entries) {
        const identity = `${entry.page}|${entry.section ?? ""}|${entry.key}`;
        assert.ok(!seen.has(identity), `duplicate index entry for ${identity}`);
        seen.add(identity);
    }
});

test("every entry carries text in every served locale", () => {
    for (const entry of CONFIG_INDEX.entries) {
        for (const locale of CONFIG_INDEX.locales) {
            const labels = entry.labels[locale];
            assert.ok(Array.isArray(labels) && labels.length > 0, `${entry.key} has no ${locale} label`);
            for (const label of labels) {
                assert.equal(typeof label, "string");
                assert.ok(label.trim().length > 0, `${entry.key} has a blank ${locale} label`);
                assert.doesNotMatch(label, /<[a-z/]/i, `${entry.key} kept markup in its ${locale} label`);
            }
        }
    }
});

test("a fragment is only kept when its page really has that id", () => {
    const sources = new Map(
        Object.values(CONFIG_INDEX.pages).map((page) => [page.href, readFileSync(join(STATIC_DIR, page.href), "utf8")]),
    );
    let fragments = 0;
    for (const entry of CONFIG_INDEX.entries) {
        if (!entry.target) continue;
        fragments += 1;
        const source = sources.get(CONFIG_INDEX.pages[entry.page].href);
        assert.match(source, new RegExp(`id="${entry.target}"`), `${entry.key} points at #${entry.target}, which its page does not define`);
    }
    assert.ok(fragments > 250, `expected most field labels to carry a fragment, found ${fragments}`);
});

test("the checked-in artefact is exactly a fresh build and free of timestamps", () => {
    const first = serializeConfigIndex(buildConfigIndex());
    const second = serializeConfigIndex(buildConfigIndex());
    assert.equal(first, second, "generation must be deterministic");
    assert.equal(readFileSync(GENERATED_PATH, "utf8"), first, "the checked-in index is stale; run node js_build/config_index.mjs");
    assert.doesNotMatch(first, /\b20\d\d-\d\d-\d\d[ T]/, "the artefact must not embed a build timestamp");
});

test("the artefact is data, so the i18n candidate scan sees no untranslated copy", () => {
    const source = readFileSync(GENERATED_PATH, "utf8");
    assert.match(source, /export const CONFIG_INDEX = JSON\.parse\("/);
    assert.deepEqual(scanCode(source).candidates, [], "catalog text must not read as copy written in this file");
    const payload = source.slice(source.indexOf("JSON.parse(") + "JSON.parse(".length);
    assert.doesNotThrow(() => JSON.parse(JSON.parse(payload.slice(0, payload.lastIndexOf(")")))));
});

test("a page has exactly one page-scope row, and it carries the page title", () => {
    const pageRows = new Map();
    for (const entry of CONFIG_INDEX.entries) {
        if (entry.scope !== "page") continue;
        pageRows.set(entry.page, [...(pageRows.get(entry.page) ?? []), entry]);
    }
    assert.deepEqual([...pageRows.keys()].sort(), Object.keys(CONFIG_INDEX.pages).sort());
    for (const [pageId, rows] of pageRows) {
        assert.equal(rows.length, 1, `${pageId} has ${rows.length} page-scope rows`);
        const title = CONFIG_INDEX.pages[pageId].title;
        for (const [locale, label] of Object.entries(title)) {
            assert.deepEqual(rows[0].labels[locale], [label], `${pageId}'s page row is not its title in ${locale}`);
        }
    }
});

test("the generator's --check passes on the committed tree", () => {
    const output = execFileSync(process.execPath, [GENERATOR, "--check"], {encoding: "utf8"});
    assert.match(output, /matches the pages and catalogs/);
});

test("the build contract counts a stale index as a build error", () => {
    // Source-level, like the no-network scan: a commented-out or `|| true`ed
    // block must fail here even though the script still exits 0.
    const contract = readFileSync(resolve(NODE_MANAGER_DIR, "js_build/test-build-contract.sh"), "utf8");
    const code = contract
        .split("\n")
        .filter((line) => !line.trimStart().startsWith("#"))
        .join("\n");
    assert.match(
        code,
        /if\b[^\n]*!\s*node\s+"\$\{SCRIPT_DIR\}\/config_index\.mjs"\s+--check\s*;\s*then\s*\n\s*errors=\$\(\(errors \+ 1\)\)/,
        "test-build-contract.sh must run config_index.mjs --check and count it in errors",
    );
});

// ── fixtures: structure the real pages do not exercise ─────────────────────

test("sections, attributes, voids, comments and scripts are read the way the browser sees them", () => {
    const {index} = buildFixture();
    const [label] = entryOf(index, "fixture.rich.label");
    assert.equal(label.page, "rich");
    assert.equal(label.section, "fixture.rich.section");
    assert.equal(label.target, "alphaInput");
    assert.equal(label.scope, "field");

    // The placeholder is a site in its own right, and its own id is the target.
    const [placeholder] = entryOf(index, "fixture.rich.placeholder");
    assert.equal(placeholder.section, "fixture.rich.section");
    assert.equal(placeholder.target, "alphaInput");

    // The void <input> must not stay on the stack: the next label still belongs
    // to the same section, and its `for` names an id the page does not have, so
    // the generator drops the fragment instead of inventing one.
    const [after] = entryOf(index, "fixture.rich.after");
    assert.equal(after.section, "fixture.rich.section");
    assert.equal(after.target, null);

    // A commented-out or script-embedded key is not a site.
    assert.equal(entryOf(index, "fixture.rich.label").length, 1);

    // The nested section takes over for the entries inside it.
    const [nested] = entryOf(index, "plural.key");
    assert.equal(nested.section, "fixture.rich.nested");

    // Headings name the place they introduce, not a field inside it.
    const [title] = entryOf(index, "fixture.rich.title");
    assert.equal(title.scope, "page");
    assert.equal(title.section, null);
    const [sectionHeading] = entryOf(index, "fixture.rich.section");
    assert.equal(sectionHeading.scope, "section");
    assert.equal(sectionHeading.section, null);
});

test("help prose is not a row, and its section is not materialized", () => {
    const {index} = buildFixture();
    assert.deepEqual(entryOf(index, "fixture.rich.label_help"), [], "a help sentence is not a destination");
    assert.ok(entryOf(index, "fixture.rich.label").length === 1, "the label beside it stays");
    // A section whose only site was prose is not in the dictionary: no field row
    // points at it, so it could never appear as a result's context. Its heading
    // is still its own row, which takes the page as context instead.
    assert.equal(index.sections["fixture.rich.prose_section"], undefined);
    assert.deepEqual(index.sections["fixture.rich.section"], {
        en: "Section One",
        es: "Sección uno",
        "pt-BR": "Seção um",
    });
    assert.deepEqual(entryOf(index, "fixture.rich.prose_only_help"), []);
    const [heading] = entryOf(index, "fixture.rich.prose_section");
    assert.equal(heading.scope, "section");
});

test("plural variants are all searchable and a missing translation falls back to English", () => {
    const {index} = buildFixture();
    const [plural] = entryOf(index, "plural.key");
    assert.deepEqual(plural.labels.en, ["{count} row", "{count} rows"]);
    assert.deepEqual(plural.labels["pt-BR"], ["{count} linha", "{count} linhas"]);

    const [placeholder] = entryOf(index, "fixture.rich.placeholder");
    assert.deepEqual(placeholder.labels.es, ["Type a value"], "an untranslated label stays findable in English");
    const [onlyEnglish] = entryOf(index, "fixture.es_missing");
    assert.deepEqual(onlyEnglish.labels.es, ["Only English"]);
});

test("the page set is asserted in both directions, and malformed input fails loudly", () => {
    const missing = fixture({
        pages: [{href: "config_rich.html", html: RICH_HTML}],
        messages: fixtureMessages(),
    });
    assert.throws(
        () => buildConfigIndex({...missing, pages: [...FIXTURE_PAGES]}),
        /config_plain\.html is in the rail structure but static2 has no such page/,
    );
    const extra = fixture({
        pages: [
            {href: "config_rich.html", html: RICH_HTML},
            {href: "config_plain.html", html: PLAIN_HTML},
            {href: "config_extra.html", html: PLAIN_HTML},
        ],
        messages: fixtureMessages(),
    });
    assert.throws(
        () => buildConfigIndex({...extra, pages: FIXTURE_PAGES}),
        /config_extra\.html is not in the config rail structure/,
    );
    // A page without a panel title cannot be named, and a key en.json lacks is
    // a schema error rather than a blank result row.
    const untitled = fixture({
        pages: [{href: "config_rich.html", html: `<label data-i18n="fixture.rich.label">x</label>`}],
        messages: fixtureMessages(),
    });
    assert.throws(
        () => buildConfigIndex({...untitled, pages: [FIXTURE_PAGES[0]]}),
        /has no lqos-config-panel-title/,
    );
    const unknown = fixture({
        pages: [{
            href: "config_rich.html",
            html: RICH_HTML.replace('for="alphaInput" data-i18n="fixture.rich.label"', 'for="alphaInput" data-i18n="fixture.not.in.catalog"'),
        }],
        messages: fixtureMessages(),
    });
    assert.throws(
        () => buildConfigIndex({...unknown, pages: [FIXTURE_PAGES[0]]}),
        /uses a data-i18n key that en\.json does not define/,
    );
});

// ── fixtures: --check ──────────────────────────────────────────────────────

test("--check reports a missing, stale or corrupt artefact and never writes", () => {
    const built = buildFixture();
    const options = {staticDir: built.staticDir, catalogDir: built.catalogDir, pages: FIXTURE_PAGES};
    const outputPath = join(built.root, "config_index.generated.mjs");

    assert.deepEqual(checkConfigIndex({...options, outputPath}), {
        ok: false,
        reason: `${outputPath} is missing: run node js_build/config_index.mjs`,
    });

    writeFileSync(outputPath, serializeConfigIndex(built.index), "utf8");
    assert.deepEqual(checkConfigIndex({...options, outputPath}), {ok: true});

    // A changed page must be caught without regenerating, and the check must
    // leave both the artefact and its inputs untouched. The inline English is
    // not the index's source, so the mutation moves a `for` target: the label's
    // fragment disappears with the id it named.
    const pagePath = join(built.staticDir, "config_rich.html");
    const pageBefore = readFileSync(pagePath, "utf8");
    writeFileSync(pagePath, pageBefore.replace('for="alphaInput" data-i18n="fixture.rich.label"', 'for="ghostTarget" data-i18n="fixture.rich.label"'), "utf8");
    const artefactBefore = readFileSync(outputPath, "utf8");
    assert.equal(checkConfigIndex({...options, outputPath}).ok, false);
    assert.equal(readFileSync(outputPath, "utf8"), artefactBefore, "--check must never write the artefact");
    assert.match(checkConfigIndex({...options, outputPath}).reason, /is stale/);
    writeFileSync(pagePath, pageBefore, "utf8");

    // A changed translation is a changed index too.
    const catalogPath = join(built.catalogDir, "es.json");
    const catalogBefore = readFileSync(catalogPath, "utf8");
    writeFileSync(catalogPath, catalogBefore.replace("Etiqueta alfa", "Etiqueta beta"), "utf8");
    assert.equal(checkConfigIndex({...options, outputPath}).ok, false);
    writeFileSync(catalogPath, catalogBefore, "utf8");

    // An artefact that is not the generated payload is reported as invalid, not
    // as a mystery diff.
    writeFileSync(outputPath, "export const CONFIG_INDEX = 42;\n", "utf8");
    assert.match(checkConfigIndex({...options, outputPath}).reason, /does not parse as the generated CONFIG_INDEX payload/);
});
