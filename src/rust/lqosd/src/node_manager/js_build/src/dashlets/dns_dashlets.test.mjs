// The two DNS dashlets as the dashboard builds them: the real `BaseDashlet`
// frame, the fake DOM as the only substitution. These pin the host wiring the
// pure helpers cannot (`REV-T2`): the resolver table is built once and re-synced
// in place inside its fixed-height scroll box, and the status cards read
// `p50_ms`/`p90_ms`/`samples` straight from the DnsSummary payload.

import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {DnsResolversDash} from "./dns_resolvers_dash.js";
import {DnsStatusDash} from "./dns_status_dash.js";
import {installFakeDocument} from "../../test_support/fake_dom.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const CATALOG_DIR = resolve(HERE, "../../../static2/i18n");
const EN = JSON.parse(readFileSync(resolve(CATALOG_DIR, "en.json"), "utf8"));

globalThis.window = {LQOS_I18N_EN: EN};
globalThis.localStorage = {getItem: () => null, setItem: () => {}};
globalThis.document = {documentElement: {lang: "en"}, cookie: ""};
installFakeDocument();

const TICK_ONE = {
    event: "DnsSummary",
    data: {
        resolvers: [
            {resolver_ip: "1.1.1.1", samples: 4200, median_us: 1500},
            {resolver_ip: "8.8.8.8", samples: 900, median_us: 250},
        ],
    },
};

const TICK_TWO = {
    event: "DnsSummary",
    data: {
        resolvers: [
            {resolver_ip: "9.9.9.9", samples: 12, median_us: 0},
            {resolver_ip: "8.8.8.8", samples: 900, median_us: 250},
        ],
    },
};

test("the resolver dashlet builds its table once and re-syncs it in place", () => {
    const dashlet = new DnsResolversDash(4);
    const container = dashlet.buildContainer();

    assert.equal(dashlet.scroll.style.height, "250px", "the ticks scroll inside the dashlet");
    assert.equal(dashlet.scroll.style.overflow, "auto");
    assert.equal(container.children[container.children.length - 1], dashlet.scroll);
    assert.equal(dashlet.table, null, "no table before the first DnsSummary");

    dashlet.onMessage({event: "Throughput", data: {}});
    assert.equal(dashlet.table, null, "another dashlet's event builds nothing");

    dashlet.onMessage(TICK_ONE);
    const table = dashlet.table;
    assert.ok(table, "the first DnsSummary builds the table");
    assert.equal(dashlet.scroll.children.length, 1);
    assert.equal(dashlet.scroll.children[0], table);

    const body = table.children[1];
    const firstRow = body.children[0];
    assert.equal(body.children.length, 2);
    assert.equal(firstRow.children[0].innerText, "1.1.1.1");
    assert.equal(firstRow.children[2].innerText, "1.5ms");

    dashlet.onMessage(TICK_TWO);
    assert.equal(dashlet.table, table, "the second tick keeps the table node");
    assert.equal(dashlet.scroll.children.length, 1, "a tick never appends a second table");
    assert.equal(dashlet.scroll.children[0], table, "the scroll box keeps its one child");
    assert.equal(table.children[1], body, "the body node survives the tick");
    assert.equal(body.children[0], firstRow, "a row is re-synced, not rebuilt");
    assert.equal(firstRow.children[0].innerText, "9.9.9.9");
    assert.equal(firstRow.children[2].innerText, "0ms", "a zero median is a reading");
    assert.equal(body.children[1].children[0].innerText, "8.8.8.8");

    dashlet.onMessage({event: "DnsSummary", data: {resolvers: []}});
    assert.equal(dashlet.table, table, "an empty poll keeps the table too");
    assert.equal(dashlet.scroll.children.length, 1, "an empty poll adds no second table");
    assert.equal(body.children.length, 1);
    assert.equal(body.children[0].children.length, 1);
    assert.equal(body.children[0].children[0].innerText, "No data");
    assert.equal(body.children[0].children[0].colSpan, 3);
});

test("the status dashlet reads p50, p90 and samples from the summary payload", () => {
    const dashlet = new DnsStatusDash(6);
    dashlet.buildContainer();

    assert.equal(dashlet.medianCard.valueEl.textContent, "—");
    assert.equal(dashlet.p90Card.valueEl.textContent, "—");
    assert.equal(dashlet.samplesCard.valueEl.textContent, "—");

    dashlet.onMessage({event: "Throughput", data: {p50_ms: 5}});
    assert.equal(dashlet.medianCard.valueEl.textContent, "—", "another dashlet's event writes nothing");

    dashlet.onMessage({event: "DnsSummary", data: {p50_ms: 10, p90_ms: 0, samples: 1200}});
    assert.equal(dashlet.medianCard.valueEl.textContent, "10ms");
    assert.equal(dashlet.p90Card.valueEl.textContent, "0ms", "the bucket lower bound of zero is a value");
    assert.equal(dashlet.samplesCard.valueEl.textContent, "1.2K");

    dashlet.onMessage({event: "DnsSummary", data: {}});
    assert.equal(dashlet.medianCard.valueEl.textContent, "—", "a summary without a p50 is absent data");
    assert.equal(dashlet.p90Card.valueEl.textContent, "—");
    assert.equal(dashlet.samplesCard.valueEl.textContent, "0");
});
