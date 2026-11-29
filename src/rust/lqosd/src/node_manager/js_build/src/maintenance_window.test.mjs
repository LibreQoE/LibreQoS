import assert from "node:assert/strict";
import test from "node:test";

import {
    crossesMidnight,
    minutesInZone,
    parseHhmm,
    timeZoneOptions,
    windowOpenAt,
} from "./config/maintenance_window.mjs";

test("HH:MM parses like the server and rejects malformed times", () => {
    assert.equal(parseHhmm("03:00"), 180);
    assert.equal(parseHhmm("23:59"), 23 * 60 + 59);
    assert.equal(parseHhmm("24:00"), null);
    assert.equal(parseHhmm("3:00"), null);
    assert.equal(parseHhmm("03:60"), null);
    assert.equal(parseHhmm(""), null);
});

test("the window is open inside [start, end) and wraps past midnight", () => {
    assert.equal(windowOpenAt(180, 240, 180), true);
    assert.equal(windowOpenAt(180, 240, 239), true);
    assert.equal(windowOpenAt(180, 240, 240), false);
    assert.equal(windowOpenAt(23 * 60, 60, 23 * 60 + 30), true);
    assert.equal(windowOpenAt(23 * 60, 60, 30), true);
    assert.equal(windowOpenAt(23 * 60, 60, 120), false);
    assert.equal(crossesMidnight(23 * 60, 60), true);
    assert.equal(crossesMidnight(180, 240), false);
    // A zero-length window defers nothing on the server.
    assert.equal(windowOpenAt(180, 180, 600), true);
    assert.equal(crossesMidnight(180, 180), false);
});

test("zone minutes come from the named zone and an unknown zone is null", () => {
    const noonUtc = new Date(Date.UTC(2026, 0, 15, 12, 0));
    assert.equal(minutesInZone(noonUtc, "UTC"), 12 * 60);
    assert.equal(minutesInZone(noonUtc, "Not/AZone"), null);
});

test("a stored zone is kept in the options even when the browser lacks it", () => {
    const options = timeZoneOptions("Custom/Zone");
    assert.equal(options[0], "Custom/Zone");
});
