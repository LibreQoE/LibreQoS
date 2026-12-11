import assert from "node:assert/strict";
import test from "node:test";

import { addBlockedPrefix, removeBlockedPrefixes } from "./blocked_prefixes.mjs";

test("an added prefix is trimmed, appended and kept in operator order", () => {
    const first = addBlockedPrefix([], "  203.0.113.0/24 ");
    assert.equal(first.added, true);
    assert.deepEqual(first.entries, ["203.0.113.0/24"]);

    const second = addBlockedPrefix(first.entries, "2001:db8::/32");
    assert.equal(second.added, true);
    assert.deepEqual(second.entries, ["203.0.113.0/24", "2001:db8::/32"]);
});

test("empty input adds nothing and is not reported as a duplicate", () => {
    const entries = ["203.0.113.0/24"];
    for (const raw of ["", "   ", null, undefined]) {
        const result = addBlockedPrefix(entries, raw);
        assert.equal(result.added, false, `${JSON.stringify(raw)} must not add an entry`);
        assert.equal(result.duplicate, false);
        assert.deepEqual(result.entries, entries, "the list is returned unchanged");
    }
});

test("the same spelling is refused as a duplicate and the list is unchanged", () => {
    const entries = ["203.0.113.0/24"];
    const result = addBlockedPrefix(entries, " 203.0.113.0/24 ");
    assert.equal(result.added, false);
    assert.equal(result.duplicate, true);
    assert.deepEqual(result.entries, entries);
});

test("a different spelling of one prefix is kept for the server to dedupe", () => {
    // The save dedupes on the PARSED prefix and keeps the first spelling; the
    // page must not guess that rule, so both spellings stay until the save.
    const result = addBlockedPrefix(["2001:0DB8::/32"], "2001:db8::/32");
    assert.equal(result.added, true);
    assert.deepEqual(result.entries, ["2001:0DB8::/32", "2001:db8::/32"]);
});

test("only the selected entries are removed and the rest keep their order", () => {
    const entries = ["203.0.113.0/24", "198.51.100.0/24", "2001:db8::/32"];
    assert.deepEqual(removeBlockedPrefixes(entries, ["198.51.100.0/24"]), [
        "203.0.113.0/24",
        "2001:db8::/32",
    ]);
    assert.deepEqual(removeBlockedPrefixes(entries, ["203.0.113.0/24", "2001:db8::/32"]), [
        "198.51.100.0/24",
    ]);
    assert.deepEqual(removeBlockedPrefixes(entries, []), entries);
});

test("a selection that is no longer in the list removes nothing", () => {
    const entries = ["203.0.113.0/24", "198.51.100.0/24"];
    assert.deepEqual(removeBlockedPrefixes(entries, ["192.0.2.0/24"]), entries);
});
