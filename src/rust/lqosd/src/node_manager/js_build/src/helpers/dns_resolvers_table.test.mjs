// The shared resolver table: the row model, the empty state, and the in-place
// re-sync the 1 Hz dashlet/circuit tab depends on. The fake DOM is the support
// module (`test_support/fake_dom.mjs`), so this exercises the SHIPPED builder
// rather than a copy of it.

import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {
    buildDnsResolversTable,
    compareResolverIp,
    dnsResolverRows,
    sortDnsResolvers,
    updateDnsResolversTable,
} from "./dns_resolvers_table.mjs";
import {FakeTextNode, installFakeDocument} from "../../test_support/fake_dom.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const CATALOG_DIR = resolve(HERE, "../../../static2/i18n");
const EN = JSON.parse(readFileSync(resolve(CATALOG_DIR, "en.json"), "utf8"));

globalThis.window = {LQOS_I18N_EN: EN};
globalThis.localStorage = {getItem: () => null, setItem: () => {}};
globalThis.document = {documentElement: {lang: "en"}, cookie: ""};
installFakeDocument();

const RESOLVERS = [
    {resolver_ip: "1.1.1.1", samples: 4200, median_us: 1500},
    {resolver_ip: "8.8.8.8", samples: 900, median_us: 250},
];

test("one row per resolver, ordered as sent, with samples and median", () => {
    assert.deepEqual(dnsResolverRows(RESOLVERS).map((row) => row.cells), [
        ["1.1.1.1", "4.2K", "1.5ms"],
        ["8.8.8.8", "900", "250µs"],
    ]);
    assert.ok(dnsResolverRows(RESOLVERS).every((row) => row.empty === false));
});

test("an empty or absent resolver list is one empty-state row, never a zeroed row", () => {
    // The model carries no text: the no-data label is the DOM half's lookup
    // (`buildRow`), so this row model never reads a catalog (REV-D5).
    assert.deepEqual(dnsResolverRows([]), [{empty: true, cells: []}]);
    assert.deepEqual(dnsResolverRows(undefined), [{empty: true, cells: []}]);
});

test("the built table carries the shared header and one body row per resolver", () => {
    const table = buildDnsResolversTable(RESOLVERS, ["lqos-table", "small"]);
    assert.equal(table.tagName, "TABLE");
    assert.ok(table.classList.contains("lqos-table"));
    assert.ok(table.classList.contains("small"));

    const [thead, tbody] = table.children;
    assert.equal(thead.children.length, 3);
    assert.deepEqual(
        thead.children.map((cell) => cell.children[0].children[0].textContent),
        ["Resolver", "Samples", "Median (ms)"],
    );
    assert.ok(thead.children.every((cell) => cell.children[0].tagName === "BUTTON"));
    assert.ok(thead.children.every((cell) => cell.children[0].classList.contains("lqos-sort-button")));
    assert.ok(thead.children.every((cell) => cell.getAttribute("aria-sort") === undefined));
    assert.equal(tbody.children.length, 2);

    const [first, second] = tbody.children;
    assert.equal(first.children.length, 3);
    assert.equal(first.children[0].innerText, "1.1.1.1");
    assert.ok(first.children[0].classList.contains("redactable"));
    assert.equal(first.children[1].innerText, "4.2K");
    assert.equal(first.children[2].innerText, "1.5ms");
    assert.equal(second.children[0].innerText, "8.8.8.8");
});

test("an empty payload renders exactly one no-data cell spanning the table", () => {
    const table = buildDnsResolversTable([], []);
    const tbody = table.children[1];
    assert.equal(tbody.children.length, 1);
    const row = tbody.children[0];
    assert.equal(row.children.length, 1);
    const cell = row.children[0];
    assert.equal(cell.colSpan, 3);
    assert.equal(cell.innerText, "No data");
    assert.ok(cell.classList.contains("text-center"));
    assert.ok(cell.classList.contains("text-muted"));
});

test("a tick re-syncs rows in place instead of rebuilding the table", () => {
    const table = buildDnsResolversTable(RESOLVERS, []);
    const tbody = table.children[1];
    const firstRow = tbody.children[0];
    const secondRow = tbody.children[1];

    updateDnsResolversTable(table, [
        {resolver_ip: "9.9.9.9", samples: 12, median_us: 0},
        {resolver_ip: "8.8.8.8", samples: 900, median_us: 250},
    ]);

    assert.equal(table.children[1], tbody, "the body element is the same node");
    assert.equal(tbody.children[0], firstRow, "the row element is reused");
    assert.equal(tbody.children[1], secondRow);
    assert.equal(firstRow.children[0].innerText, "9.9.9.9");
    assert.equal(firstRow.children[1].innerText, "12");
    assert.equal(firstRow.children[2].innerText, "0ms", "a zero median is a value");
    assert.equal(secondRow.children[0].innerText, "8.8.8.8");
});

test("growing, shrinking and emptying the payload keeps the row set exact", () => {
    const table = buildDnsResolversTable(RESOLVERS, []);
    const tbody = table.children[1];

    updateDnsResolversTable(table, [
        {resolver_ip: "1.1.1.1", samples: 1, median_us: 1200},
        {resolver_ip: "8.8.8.8", samples: 2, median_us: 1300},
        {resolver_ip: "9.9.9.9", samples: 3, median_us: 1400},
    ]);
    assert.equal(tbody.children.length, 3);
    assert.equal(tbody.children[2].children[0].innerText, "9.9.9.9");

    // A browser keeps a whitespace text node between rows, so `lastChild` here
    // is a text node while `children`/`lastElementChild` still see three rows.
    // The trim must take the last ELEMENT: the `lastChild` form would delete
    // this node instead of a row.
    const trailingText = new FakeTextNode(" ");
    tbody.appendChild(trailingText);
    assert.equal(tbody.children.length, 3, "a text node is not an element child");
    assert.equal(tbody.lastChild, trailingText);

    updateDnsResolversTable(table, [RESOLVERS[0]]);
    assert.equal(tbody.children.length, 1);
    assert.equal(tbody.lastChild, trailingText, "the trim removed rows, not the text node");

    // The empty state has a different shape, so that row is rebuilt; the table
    // and body stay the same nodes.
    updateDnsResolversTable(table, []);
    assert.equal(table.children[1], tbody);
    assert.equal(tbody.children.length, 1);
    assert.equal(tbody.children[0].children.length, 1);
    assert.equal(tbody.children[0].children[0].innerText, "No data");
    assert.equal(tbody.children[0].children[0].colSpan, 3);

    updateDnsResolversTable(table, RESOLVERS);
    assert.equal(tbody.children.length, 2);
    assert.equal(tbody.children[0].children.length, 3);
    assert.equal(tbody.children[1].children[0].innerText, "8.8.8.8");
});

test("IP comparator orders IPv4 and IPv6 numerically with IPv4 before IPv6", () => {
    const ips = ["199.185.174.9", "2001:4860:4860::8888", "8.8.8.8", "114.114.114.114", "1.1.1.1", "2606:4700:4700::1111"];
    ips.sort(compareResolverIp);
    assert.deepEqual(ips, [
        "1.1.1.1",
        "8.8.8.8",
        "114.114.114.114",
        "199.185.174.9",
        "2001:4860:4860::8888",
        "2606:4700:4700::1111",
    ]);
});

test("sortDnsResolvers sorts raw samples and median_us numerically with IP tie-breaker", () => {
    const payload = [
        {resolver_ip: "199.185.174.9", samples: 8, median_us: 591},
        {resolver_ip: "8.8.4.4", samples: 8, median_us: 2530},
        {resolver_ip: "114.114.114.114", samples: 2, median_us: 40930},
        {resolver_ip: "1.1.1.1", samples: 6, median_us: 3130},
        {resolver_ip: "199.185.175.9", samples: 8, median_us: 479},
    ];

    assert.deepEqual(
        sortDnsResolvers(payload, "resolver_ip", "asc").map((r) => r.resolver_ip),
        ["1.1.1.1", "8.8.4.4", "114.114.114.114", "199.185.174.9", "199.185.175.9"],
    );
    assert.deepEqual(
        sortDnsResolvers(payload, "samples", "desc").map((r) => r.resolver_ip),
        ["8.8.4.4", "199.185.174.9", "199.185.175.9", "1.1.1.1", "114.114.114.114"],
    );
    assert.deepEqual(
        sortDnsResolvers(payload, "median_us", "asc").map((r) => r.resolver_ip),
        ["199.185.175.9", "199.185.174.9", "8.8.4.4", "1.1.1.1", "114.114.114.114"],
    );
    assert.deepEqual(
        sortDnsResolvers(payload, "median_us", "desc").map((r) => r.resolver_ip),
        ["114.114.114.114", "1.1.1.1", "8.8.4.4", "199.185.174.9", "199.185.175.9"],
    );
});

test("clicking column headers sorts in place, toggles direction, and persists across 1 Hz ticks", () => {
    const payload = [
        {resolver_ip: "8.8.8.8", samples: 8, median_us: 1690},
        {resolver_ip: "199.185.175.9", samples: 8, median_us: 479},
        {resolver_ip: "114.114.114.114", samples: 2, median_us: 40930},
        {resolver_ip: "1.1.1.1", samples: 6, median_us: 3130},
    ];
    const table = buildDnsResolversTable(payload, ["lqos-table", "lqos-table-tight"]);
    const [thead, tbody] = table.children;
    const [resolverTh, samplesTh, medianTh] = thead.children;
    const [resolverBtn, samplesBtn, medianBtn] = thead.children.map((th) => th.children[0]);
    const firstRow = tbody.children[0];

    // Click Resolver -> asc (IPv4 numeric)
    resolverBtn.click();
    assert.equal(resolverTh.getAttribute("aria-sort"), "ascending");
    assert.equal(samplesTh.getAttribute("aria-sort"), undefined);
    assert.equal(tbody.children[0], firstRow, "sorting re-syncs rows in place");
    assert.deepEqual(
        tbody.children.map((row) => row.children[0].innerText),
        ["1.1.1.1", "8.8.8.8", "114.114.114.114", "199.185.175.9"],
    );

    // Click Resolver again -> desc
    resolverBtn.click();
    assert.equal(resolverTh.getAttribute("aria-sort"), "descending");
    assert.deepEqual(
        tbody.children.map((row) => row.children[0].innerText),
        ["199.185.175.9", "114.114.114.114", "8.8.8.8", "1.1.1.1"],
    );

    // Click Median -> desc first (slowest first), then toggle to asc (fastest first)
    medianBtn.click();
    assert.equal(resolverTh.getAttribute("aria-sort"), undefined);
    assert.equal(medianTh.getAttribute("aria-sort"), "descending");
    assert.deepEqual(
        tbody.children.map((row) => row.children[0].innerText),
        ["114.114.114.114", "1.1.1.1", "8.8.8.8", "199.185.175.9"],
    );

    medianBtn.click();
    assert.equal(medianTh.getAttribute("aria-sort"), "ascending");
    assert.deepEqual(
        tbody.children.map((row) => row.children[0].innerText),
        ["199.185.175.9", "8.8.8.8", "1.1.1.1", "114.114.114.114"],
    );

    // Subsequent 1 Hz update keeps the active median ascending sort
    updateDnsResolversTable(table, [
        {resolver_ip: "9.9.9.9", samples: 50, median_us: 100},
        {resolver_ip: "1.1.1.1", samples: 6, median_us: 3130},
        {resolver_ip: "8.8.8.8", samples: 8, median_us: 1690},
    ]);
    assert.deepEqual(
        tbody.children.map((row) => row.children[0].innerText),
        ["9.9.9.9", "8.8.8.8", "1.1.1.1"],
    );

    // Click Samples -> desc first, then asc
    samplesBtn.click();
    assert.equal(samplesTh.getAttribute("aria-sort"), "descending");
    assert.deepEqual(
        tbody.children.map((row) => row.children[0].innerText),
        ["9.9.9.9", "8.8.8.8", "1.1.1.1"],
    );
    samplesBtn.click();
    assert.equal(samplesTh.getAttribute("aria-sort"), "ascending");
    assert.deepEqual(
        tbody.children.map((row) => row.children[0].innerText),
        ["1.1.1.1", "8.8.8.8", "9.9.9.9"],
    );
});
