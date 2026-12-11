// `REV-T3`: a dashlet tag is a string literal repeated in three places — the
// menu, the dashboard default layout and the widget factory — with nothing
// comparing them. `widgetFactory` returns null for an unknown tag and
// `#filterWidgetList` silently skips the build, so a typo renders an empty tab
// while every other gate stays green. This asserts the three sets agree.

import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {dirname, resolve} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const DASHLET_INDEX = resolve(HERE, "dashlet_index.js");
const DASHBOARD = resolve(HERE, "../index.js");

function tagSet(source) {
    return new Set([...source.matchAll(/tag:\s*"([^"]+)"/g)].map((match) => match[1]));
}

test("every menu and default-layout tag resolves to a widget factory case", () => {
    const index = readFileSync(DASHLET_INDEX, "utf8");
    const factorySource = index.slice(index.indexOf("export function widgetFactory"));
    const factoryTags = new Set(
        [...factorySource.matchAll(/case\s+"([^"]+)"\s*:/g)].map((match) => match[1]),
    );
    const menuTags = tagSet(index.slice(index.indexOf("export const DashletMenu")));
    const layoutTags = tagSet(readFileSync(DASHBOARD, "utf8"));

    assert.ok(menuTags.size > 0, "the dashlet menu must list widgets");
    assert.ok(layoutTags.size > 0, "the default layout must list widgets");

    for (const tag of menuTags) {
        assert.ok(factoryTags.has(tag), `menu tag "${tag}" has no widgetFactory case`);
    }
    for (const tag of layoutTags) {
        assert.ok(factoryTags.has(tag), `defaultLayout tag "${tag}" has no widgetFactory case`);
    }
});

test("every widget factory case is reachable from the menu", () => {
    const index = readFileSync(DASHLET_INDEX, "utf8");
    const factorySource = index.slice(index.indexOf("export function widgetFactory"));
    const factoryTags = new Set(
        [...factorySource.matchAll(/case\s+"([^"]+)"\s*:/g)].map((match) => match[1]),
    );
    const menuTags = tagSet(index.slice(index.indexOf("export const DashletMenu")));

    for (const tag of factoryTags) {
        assert.ok(menuTags.has(tag), `factory case "${tag}" has no menu row`);
    }
    assert.equal(
        factoryTags.size,
        menuTags.size,
        "the menu and the factory must name the same widgets",
    );
});
