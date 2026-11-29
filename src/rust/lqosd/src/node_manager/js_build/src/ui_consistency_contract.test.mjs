// Page-contract checks for the 74t212 UI consistency pass.
//
// These assert the structural rules the card makes non-negotiable: every
// listed page has the shared page/header classes, every inventory page uses
// the one shared table, no page root re-adds a horizontal Bootstrap container,
// and the shell keeps the only horizontal inset (16px from #wrapper).
import test from "node:test";
import assert from "node:assert/strict";
import {readdirSync, readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import {fileURLToPath} from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const STATIC = resolve(HERE, "../../static2");

const PAGES = [
    "capacities.html",
    "ethernet_caps.html",
    "unknown_ips.html",
    "asn_analysis.html",
    "shaped_devices.html",
    "tree.html",
    "topology_manager.html",
    "site_map.html",
    "flow_map.html",
    "api.html",
    "api_docs.html",
    "help.html",
    "bridge.html",
    "cpu_workers.html",
    "poller.html",
    "topology_probes.html",
    "stormguard_debug.html",
    "chatbot.html",
    "executive_worst_sites.html",
    "executive_oversubscribed_sites.html",
    "executive_sites_due_upgrade.html",
    "executive_circuits_due_upgrade.html",
    "executive_top_asns.html",
    "executive_heatmap_rtt.html",
    "executive_heatmap_retransmit.html",
    "executive_heatmap_download.html",
    "executive_heatmap_upload.html",
    "lts_trial.html",
    "lts_trial_setup.html",
    "lts_trial_success.html",
    "lts_trial_fail.html",
];

function page(name) {
    return readFileSync(resolve(STATIC, name), "utf8");
}

function css() {
    return readFileSync(resolve(STATIC, "node_manager.css"), "utf8");
}

/** The declarations of the rule whose selector list contains `selector`. */
function ruleBody(source, selector) {
    const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const match = new RegExp(`(?:^|\\n)\\s*${escaped}\\s*\\{([^}]*)\\}`).exec(source);
    return match ? match[1] : "";
}

test("every listed page uses the shared page root and header", () => {
    for (const name of PAGES) {
        const html = page(name);
        assert.match(html, /class="lqos-page(?:\s|")/, `${name} is missing .lqos-page`);
        assert.match(html, /class="lqos-page-header(?:\s|")/, `${name} is missing .lqos-page-header`);
    }
});

test("no page root re-adds a Bootstrap horizontal container", () => {
    for (const name of PAGES) {
        const html = page(name).trimStart();
        assert.doesNotMatch(html, /^<div class="container(?:-fluid)?"/, `${name} starts with a container`);
        assert.doesNotMatch(html, /^<div class="row(?:[ "])/, `${name} starts with a row`);
        assert.doesNotMatch(html, /class="container-fluid"/, `${name} still carries container-fluid`);
    }
});

test("inventory pages use the one shared dense table", () => {
    assert.match(page("capacities.html"), /lqos-table[^"]*lqos-table-dense/);
    assert.match(page("asn_analysis.html"), /lqos-table[^"]*lqos-table-dense/);
    assert.match(readFileSync(resolve(HERE, "ethernet_caps.js"), "utf8"), /lqos-table/);
    assert.match(readFileSync(resolve(HERE, "unknown-ips.js"), "utf8"), /lqos-table/);
    assert.match(readFileSync(resolve(HERE, "shaped-devices.js"), "utf8"), /lqos-table/);
});

test("shared toolbar and pagination are used where the page pages or filters", () => {
    assert.match(page("ethernet_caps.html"), /lqos-toolbar/);
    assert.match(page("ethernet_caps.html"), /lqos-pagination/);
    assert.match(page("unknown_ips.html"), /lqos-toolbar/);
    assert.match(page("unknown_ips.html"), /lqos-pagination/);
    assert.match(page("shaped_devices.html"), /lqos-toolbar/);
    assert.match(readFileSync(resolve(HERE, "shaped-devices.js"), "utf8"), /lqos-pagination/);
});

test("the shell owns the horizontal inset and #content adds none", () => {
    const styles = css();
    const wrapper = ruleBody(styles, "#wrapper");
    assert.match(wrapper, /padding:\s*var\(--lqos-shell-gap\)/, "#wrapper must own the 16px inset");
    const content = ruleBody(styles, "#content,\n#content.container-fluid");
    assert.match(content, /width:\s*100%/, "#content must be full width");
    assert.match(content, /padding:\s*0/, "#content must not add horizontal padding");
    assert.match(content, /min-width:\s*0/, "#content must be allowed to shrink");
    assert.match(styles, /\.lqos-page\s*\{[^}]*width:\s*100%/s, ".lqos-page must be full width");
    assert.match(styles, /\.lqos-settings-shell\s*\{/, ".lqos-settings-shell must be defined");
    assert.match(styles, /\.lqos-settings-rail\s*\{/, ".lqos-settings-rail must be defined");
});

test("every listed page header h1 includes a leading icon", () => {
    for (const name of PAGES) {
        const html = page(name);
        assert.match(
            html,
            /<header class="lqos-page-header[\s\S]*?<h1[^>]*>\s*<i class="fa/,
            `${name} header <h1> is missing a leading FontAwesome icon`,
        );
    }
});

test("topology_manager does not carry a redundant hero banner", () => {
    assert.doesNotMatch(page("topology_manager.html"), /lqos-tree-hero/);
});

test("all config pages use the shared settings shell without legacy card wrappers", () => {
    const configPages = readdirSync(STATIC).filter(
        (name) => name.startsWith("config_") && name.endsWith(".html"),
    );
    assert.ok(configPages.length >= 25, "expected all config_*.html pages");
    for (const name of configPages) {
        const html = page(name);
        assert.match(html, /class="lqos-config-page(?:\s|")/, `${name} is missing .lqos-config-page`);
        assert.doesNotMatch(html, /class="card(?:\s|")/, `${name} still contains a legacy .card wrapper`);
    }
});
