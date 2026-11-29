import test from "node:test";
import assert from "node:assert/strict";

import {compareValues, nextSortDirection, sortRows, ariaSortFor} from "./sort.mjs";
import {clampPage, pageCount, pageSlice, pageWindow} from "./pagination.mjs";
import {formatCount, formatOrDash, rowKey} from "./format.mjs";

test("compareValues sorts numerically when both cells are numeric", () => {
    assert.ok(compareValues(2, 10) < 0);
    assert.ok(compareValues("100", "20") > 0);
    assert.equal(compareValues(5, 5), 0);
});

test("compareValues keeps numeric runs in text in numeric order", () => {
    assert.ok(compareValues("AP 2", "AP 10") < 0);
    assert.ok(compareValues("ap 10", "AP 11") < 0);
});

test("compareValues always puts empty values last", () => {
    assert.ok(compareValues(null, 1) > 0);
    assert.ok(compareValues("", 1) > 0);
    assert.ok(compareValues(1, undefined) < 0);
    assert.equal(compareValues(null, ""), 0);
});

test("sortRows is a stable copy and honours direction", () => {
    const rows = [{n: 2}, {n: 1}, {n: 2}];
    const ascending = sortRows(rows, "n", "asc");
    assert.deepEqual(ascending.map((row) => row.n), [1, 2, 2]);
    assert.deepEqual(rows.map((row) => row.n), [2, 1, 2], "input is untouched");
    const descending = sortRows(rows, "n", "desc");
    assert.deepEqual(descending.map((row) => row.n), [2, 2, 1]);
});

test("sortRows accepts an accessor", () => {
    const rows = [{v: "b"}, {v: "a"}];
    assert.deepEqual(sortRows(rows, null, "asc", (row) => row.v), [{v: "a"}, {v: "b"}]);
});

test("nextSortDirection toggles the active column and starts others ascending", () => {
    assert.equal(nextSortDirection("asc", "name", "name"), "desc");
    assert.equal(nextSortDirection("desc", "name", "name"), "asc");
    assert.equal(nextSortDirection("desc", "name", "traffic"), "asc");
    assert.equal(ariaSortFor("name", "desc", "name"), "descending");
    assert.equal(ariaSortFor("name", "desc", "traffic"), null);
});

test("pageCount never reports zero pages", () => {
    assert.equal(pageCount(0, 50), 1);
    assert.equal(pageCount(50, 50), 1);
    assert.equal(pageCount(51, 50), 2);
    assert.equal(pageCount(100, 0), 100);
});

test("pageWindow reports a 1-based inclusive range", () => {
    assert.deepEqual(pageWindow(120, 50, 0), {
        page: 0, pages: 3, pageSize: 50, start: 1, end: 50, total: 120,
    });
    assert.deepEqual(pageWindow(120, 50, 2), {
        page: 2, pages: 3, pageSize: 50, start: 101, end: 120, total: 120,
    });
});

test("pageWindow clamps an out-of-range page and handles empty tables", () => {
    assert.equal(pageWindow(120, 50, 99).page, 2);
    assert.equal(pageWindow(120, 50, -4).page, 0);
    assert.deepEqual(pageWindow(0, 50, 0), {
        page: 0, pages: 1, pageSize: 50, start: 0, end: 0, total: 0,
    });
    assert.equal(clampPage(7, 10, 50), 0);
});

test("pageSlice returns the window rows", () => {
    const rows = Array.from({length: 7}, (_value, index) => index);
    assert.deepEqual(pageSlice(rows, 3, 1).rows, [3, 4, 5]);
    assert.deepEqual(pageSlice(rows, 3, 9).rows, [6]);
    assert.deepEqual(pageSlice([], 3, 0).rows, []);
});

test("format helpers render counts, dashes and row keys", () => {
    assert.equal(formatCount(1234), "1,234");
    assert.equal(formatCount("nope"), "0");
    assert.equal(formatOrDash(null), "—");
    assert.equal(formatOrDash(0), "0");
    assert.equal(rowKey({node_id: "n1"}), "n1");
    assert.equal(rowKey({circuit_id: "c1"}), "c1");
    assert.equal(rowKey(null), "");
});
