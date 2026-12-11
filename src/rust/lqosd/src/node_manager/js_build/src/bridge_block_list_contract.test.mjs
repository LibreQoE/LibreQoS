import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { fileURLToPath } from "node:url";

// Issue #339 U4 / repair 5 (review REV-T1): the bridge page's block-list panel
// has no DOM runtime test (the bundle touches `document` at import), and the
// i18n contract only pins that the catalog KEYS appear somewhere. Neither would
// notice the panel going dark: deleting `renderBlockList(health?.report)` leaves
// every declared check green while the page shows a mode note and four zeros
// forever. This file pins the WIRING — the call that feeds the panel, the ids it
// writes, and the markup those ids must exist in.

const sourceDirectory = new URL(".", import.meta.url);
const bundlePath = fileURLToPath(new URL("bridge.js", sourceDirectory));
const markupPath = fileURLToPath(new URL("../../static2/bridge.html", sourceDirectory));

test("the health render feeds the block-list panel", async () => {
    const bundle = await readFile(bundlePath, "utf8");
    const renderHealth = bundle.slice(bundle.indexOf("function renderHealth(health)"));
    assert.ok(renderHealth.length > 0, "the bundle still renders health");
    const body = renderHealth.slice(0, renderHealth.indexOf("\n}"));

    assert.match(
        body,
        /renderBlockList\(health\?\.report\);/,
        "renderHealth must feed renderBlockList from the report, or the panel never fills",
    );
});

test("the panel writes every id the bridge page defines", async () => {
    const [bundle, markup] = await Promise.all([
        readFile(bundlePath, "utf8"),
        readFile(markupPath, "utf8"),
    ]);
    const renderBlockList = bundle.slice(bundle.indexOf("function renderBlockList(report)"));
    assert.ok(renderBlockList.length > 0, "the block-list render still exists");
    const body = renderBlockList.slice(0, renderBlockList.indexOf("\n}"));

    for (const id of [
        "bridgePageBlockDownloadPackets",
        "bridgePageBlockDownloadBytes",
        "bridgePageBlockUploadPackets",
        "bridgePageBlockUploadBytes",
        "bridgePageBlockNote",
    ]) {
        assert.match(
            body,
            new RegExp(`setText\\("${id}"`),
            `renderBlockList must write ${id}`,
        );
        assert.match(
            markup,
            new RegExp(`id="${id}"`),
            `bridge.html must define ${id}`,
        );
    }

    // Both counter postures are named on the page — an "observe" bridge that
    // renders the enforce sentence would present a shadow count as a drop.
    assert.match(body, /case "enforce":/);
    assert.match(body, /case "observe":/);
    assert.match(body, /t\("bridge\.page\.block_mode_observe"\)/);
    assert.match(body, /t\("bridge\.page\.block_mode_enforce"\)/);
});
