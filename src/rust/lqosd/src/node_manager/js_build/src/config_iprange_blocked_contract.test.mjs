import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { fileURLToPath } from "node:url";

// Issue #339 U5: the blocked-prefix editor has no DOM runtime test (the page
// bundle touches `document` at import), so the page↔module contract is pinned
// here: the ids the page module binds must exist in the markup, and the save
// must write the list the operator sees.

const sourceDirectory = new URL(".", import.meta.url);
const pageSourcePath = fileURLToPath(new URL("config_iprange.js", sourceDirectory));
const pageMarkupPath = fileURLToPath(new URL("../../static2/config_iprange.html", sourceDirectory));

test("the blocked-prefix editor binds ids the IP Ranges page defines", async () => {
    const [source, markup] = await Promise.all([
        readFile(pageSourcePath, "utf8"),
        readFile(pageMarkupPath, "utf8"),
    ]);

    assert.match(source, /const BLOCKED_LIST_ID = "blockedPrefixes"/);
    assert.match(source, /const BLOCKED_INPUT_ID = "newBlockedPrefix"/);
    assert.match(markup, /<select class="form-select" id="blockedPrefixes"/);
    assert.match(markup, /id="newBlockedPrefix"/);
    assert.match(markup, /id="addBlockedPrefix"/);
    assert.match(markup, /id="removeBlockedPrefix"/);
});

test("saving writes the visible list, including an empty one", async () => {
    const source = await readFile(pageSourcePath, "utf8");
    const updateConfig = source.slice(source.indexOf("function updateConfig()"));
    const body = updateConfig.slice(0, updateConfig.indexOf("\n}"));

    assert.match(
        body,
        /window\.config\.blocked_prefixes = blockedPrefixEntries\(\)/,
        "an empty list must still be written, or clearing the list would not clear the block table",
    );
});

// Issue #339 repair 5 (review REV-T1): the ids and the save line above prove the
// editor EXISTS; none of them prove the page USES it. These three assertions
// fail if the load wiring or either click binding goes away — the regression
// that ships an editor which renders but cannot add, remove, or load.
test("the load callback wires the editor", async () => {
    const source = await readFile(pageSourcePath, "utf8");
    const load = source.slice(source.indexOf("loadConfig(() =>"));
    assert.ok(load.length > 0, "the page must still register a loadConfig callback");
    // The FIRST statement of the callback: the editor renders from
    // `window.config` and binds its buttons before any other field is touched.
    const callbackBody = load.slice(load.indexOf("{") + 1);
    assert.match(
        callbackBody,
        /^\s*wireBlockedPrefixes\(\);/,
        "wireBlockedPrefixes() must be called from the loadConfig callback, or the editor never loads",
    );
});

test("both editor buttons are bound to their handlers", async () => {
    const source = await readFile(pageSourcePath, "utf8");
    const wiring = source.slice(source.indexOf("function wireBlockedPrefixes()"));
    const body = wiring.slice(0, wiring.indexOf("\n}"));
    assert.match(
        body,
        /document\.getElementById\('addBlockedPrefix'\)\.addEventListener\('click'/,
        "without the add binding the editor cannot add a prefix",
    );
    assert.match(
        body,
        /document\.getElementById\('removeBlockedPrefix'\)\.addEventListener\('click'/,
        "without the remove binding the editor cannot remove a prefix",
    );
});
