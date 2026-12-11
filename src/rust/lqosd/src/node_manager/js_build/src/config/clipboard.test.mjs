// The shared clipboard primitive behind both the API-key dialog and the
// Hardware ID row. The caller supplies its own wording, so these tests use
// sentinel messages to prove the primitive never substitutes its own text.

import assert from "node:assert/strict";
import test from "node:test";
import {copyReadonlyValue} from "./clipboard.mjs";

const MESSAGES = {emptyMessage: "EMPTY", manualMessage: "MANUAL"};

test("a secure context copies the trimmed value through the clipboard", async () => {
    let copied = null;
    const input = {value: " 0123456789abcdef ", type: "text", focus() {}, select() {}};

    await copyReadonlyValue(
        input,
        MESSAGES,
        {writeText(value) { copied = value; }},
        {activeElement: null, execCommand() { return false; }},
        true,
    );

    assert.equal(copied, "0123456789abcdef");
    assert.equal(input.type, "text", "the secure path never changes the field type");
});

test("a direct-HTTP context falls back to selection and restores focus and type", async () => {
    let selected = false;
    let focusRestored = false;
    const input = {value: "token", type: "password", focus() {}, select() { selected = true; }};

    await copyReadonlyValue(
        input,
        MESSAGES,
        undefined,
        {activeElement: {focus() { focusRestored = true; }}, execCommand() { return true; }},
        false,
    );

    assert.equal(selected, true);
    assert.equal(focusRestored, true);
    assert.equal(input.type, "password", "the fallback must restore the original type");
});

test("an empty value reports the caller's empty message", async () => {
    await assert.rejects(
        copyReadonlyValue({value: "   "}, MESSAGES, undefined, undefined, true),
        {message: "EMPTY"},
    );
});

test("a failed fallback reports the caller's manual message and still restores type", async () => {
    const input = {value: "token", type: "password", focus() {}, select() {}};

    await assert.rejects(
        copyReadonlyValue(input, MESSAGES, undefined, {activeElement: null, execCommand() { return false; }}, false),
        {message: "MANUAL"},
    );
    assert.equal(input.type, "password");
});
