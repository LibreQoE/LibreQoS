import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import test from "node:test";
import {fileURLToPath} from "node:url";

import {EN} from "../i18n/test_catalogs.mjs";
import {FakeElement, installFakeDocument} from "../test_support/fake_dom.mjs";

let peerCoordination;

const socket = {
    handlers: new Map(),
    sends: [],
    on(event, handler) {
        if (!this.handlers.has(event)) this.handlers.set(event, new Set());
        this.handlers.get(event).add(handler);
    },
    off(event, handler) {
        this.handlers.get(event)?.delete(handler);
    },
    send(request) {
        this.sends.push(request);
    },
    emit(event, payload = {}) {
        for (const handler of [...(this.handlers.get(event) ?? [])]) {
            handler(payload);
        }
    },
    reset() {
        this.handlers.clear();
        this.sends.length = 0;
    },
};

const PAGE_IDS = [
    "peerCoordinationEnabled",
    "peerCoordinationSharedKey",
    "peerCoordinationSharedKeyStatus",
    "clearPeerCoordinationSharedKey",
    "peerCoordinationPeers",
    "peerCoordinationPort",
    "saveButton",
];

// The page module initializes the rail and requests the config at import, so
// the test gives it the same browser globals and a socket recorder that the
// shipped page sees.
test.before(async () => {
    const document = installFakeDocument();
    document.documentElement = {lang: "en"};
    document.body = new FakeElement("body");
    document.getElementById = () => null;
    globalThis.document = document;
    globalThis.localStorage = {getItem: () => null, setItem: () => {}};
    globalThis.window = {
        LQOS_I18N_EN: EN,
        localStorage: globalThis.localStorage,
        location: {search: "", protocol: "http:", host: "localhost"},
        __lqos_ws_client: socket,
    };
    peerCoordination = await import("./config_peer_coordination.js");
    socket.reset();
});

test.afterEach(() => {
    socket.reset();
});

test.after(() => {
    delete globalThis.window;
    delete globalThis.document;
    delete globalThis.localStorage;
});

function installPage({section, secretState = {}, secretClears = {}} = {}) {
    const document = installFakeDocument();
    document.documentElement = {lang: "en"};
    document.body = new FakeElement("body");
    const elements = {};
    for (const id of PAGE_IDS) {
        elements[id] = new FakeElement("input");
        elements[id].value = "";
        elements[id].checked = false;
    }
    document.getElementById = (id) => elements[id] ?? null;
    globalThis.document = document;
    globalThis.localStorage = {getItem: () => null, setItem: () => {}};
    globalThis.window = {
        LQOS_I18N_EN: EN,
        localStorage: globalThis.localStorage,
        location: {search: "", protocol: "http:", host: "localhost"},
        __lqos_ws_client: socket,
        config: {peer_coordination: {...section}},
        configSecretState: secretState,
        configSecretClears: secretClears,
    };
    return {document, elements, alerts: []};
}

function wirePage(page) {
    peerCoordination.loadUiFromConfig({notify: (message) => page.alerts.push(message)});
}

function finishSave() {
    socket.emit("UpdateConfigResult", {ok: true});
}

test("peer lines are trimmed, canonicalized and blank lines ignored", () => {
    const parsed = peerCoordination.parsePeerList(
        "\n 192.0.2.10 \n\n2001:0DB8:0:0:0:0:0:10\r\n::ffff:192.0.2.11\n",
    );
    assert.deepEqual(parsed, {
        ok: true,
        peers: ["192.0.2.10", "2001:db8::10", "192.0.2.11"],
    });
});

test("IPv4-mapped IPv6 addresses canonicalize to their IPv4 identity", () => {
    assert.deepEqual(peerCoordination.parsePeerList(
        "192.0.2.10\n::ffff:192.0.2.11\n::ffff:c000:020c\n",
    ), {
        ok: true,
        peers: ["192.0.2.10", "192.0.2.11", "192.0.2.12"],
    });
});

test("IPv6 compression follows the longest zero run, with leftmost wins on a tie", () => {
    const parsed = peerCoordination.parsePeerList(
        "2001:db8:0:1:0:0:0:1\n1:0:0:2:0:0:3:4\n::1\n2001:db8::\n",
    );
    assert.deepEqual(parsed, {
        ok: true,
        peers: ["2001:db8:0:1::1", "1::2:0:0:3:4", "::1", "2001:db8::"],
    });
});

test("malformed addresses are rejected with their line number", () => {
    for (const raw of [
        "999.0.2.1",
        "192.0.2",
        "192.0.2.01",
        "192.0.2.1/24",
        "not-an-ip",
        "2001:db8:::1",
        "2001:db8::1::2",
        "2001:db8:0:0:0:0:0:0:1",
        "::ffff:192.0.2.01",
        "::ffff:999.0.2.1",
        "::ffff:192.0.2",
        "::ffff:192.0.2.1.5",
        "2001:db8::010.0.0.1",
    ]) {
        const parsed = peerCoordination.parsePeerList(`192.0.2.10\n${raw}`);
        assert.equal(parsed.ok, false, raw);
        assert.equal(parsed.reason, "invalid", raw);
        assert.equal(parsed.line, 2, raw);
        assert.equal(parsed.value, raw, raw);
    }
});

test("duplicate addresses are rejected across equivalent spellings", () => {
    const parsed = peerCoordination.parsePeerList(
        "192.0.2.10\n2001:db8::1\n2001:0db8:0:0:0:0:0:1\n",
    );
    assert.equal(parsed.ok, false);
    assert.equal(parsed.reason, "duplicate");
    assert.equal(parsed.line, 3);
    assert.equal(parsed.value, "2001:0db8:0:0:0:0:0:1");
});

test("native and IPv4-mapped peers collide as duplicates in both orders", () => {
    for (const [first, second] of [
        ["192.0.2.10", "::ffff:192.0.2.10"],
        ["::ffff:192.0.2.10", "192.0.2.10"],
        ["::ffff:c000:020a", "192.0.2.10"],
        ["192.0.2.10", "::ffff:c000:020a"],
        ["::ffff:192.0.2.10", "::ffff:c000:020a"],
    ]) {
        const parsed = peerCoordination.parsePeerList(`${first}\n${second}`);
        assert.equal(parsed.ok, false, `${first} vs ${second}`);
        assert.equal(parsed.reason, "duplicate", `${first} vs ${second}`);
        assert.equal(parsed.line, 2, `${first} vs ${second}`);
        assert.equal(parsed.value, second, `${first} vs ${second}`);
    }
});

test("the unspecified address is rejected in every spelling", () => {
    for (const raw of [
        "0.0.0.0",
        "::",
        "0:0:0:0:0:0:0:0",
        "::0",
        "::ffff:0.0.0.0",
        "::ffff:0:0",
        "0:0:0:0:0:ffff:0:0",
    ]) {
        const parsed = peerCoordination.parsePeerList(raw);
        assert.equal(parsed.ok, false, raw);
        assert.equal(parsed.reason, "unspecified", raw);
        assert.equal(parsed.line, 1, raw);
        assert.equal(parsed.value, raw, raw);
    }
});

test("port parsing accepts only integers in 1..65535", () => {
    assert.equal(peerCoordination.parsePort("1"), 1);
    assert.equal(peerCoordination.parsePort(" 9736 "), 9736);
    assert.equal(peerCoordination.parsePort("65535"), 65535);
    for (const raw of ["0", "65536", "-1", "", "   ", "9736.5", "1e3", "abc", null, undefined]) {
        assert.equal(peerCoordination.parsePort(raw), null, String(raw));
    }
});

test("an absent section is filled with server defaults and other sections stay untouched", () => {
    const config = {topology: {source: "uisp"}};
    const section = peerCoordination.ensurePeerCoordinationSection(config);
    assert.deepEqual(section, {
        enabled: false,
        shared_key: "",
        peers: [],
        port: 9736,
    });
    assert.equal(config.peer_coordination, section);
    assert.deepEqual(config.topology, {source: "uisp"});
});

test("a partial section keeps stored values and fills missing defaults", () => {
    const config = {
        peer_coordination: {enabled: true, shared_key: "", peers: ["192.0.2.10"]},
    };
    const section = peerCoordination.ensurePeerCoordinationSection(config);
    assert.equal(section.enabled, true);
    assert.deepEqual(section.peers, ["192.0.2.10"]);
    assert.equal(section.shared_key, "");
    assert.equal(section.port, 9736);
});

test("defaults are fresh objects rather than shared mutable state", () => {
    const first = peerCoordination.defaultPeerCoordinationConfig();
    const second = peerCoordination.defaultPeerCoordinationConfig();
    first.peers.push("192.0.2.10");
    first.port = 9740;
    assert.deepEqual(second, {enabled: false, shared_key: "", peers: [], port: 9736});
    assert.deepEqual(peerCoordination.ensurePeerCoordinationSection(null), second);
});

test("updateConfig writes only the peer_coordination section", () => {
    const config = {topology: {source: "uisp"}};
    const result = peerCoordination.updateConfig({
        enabled: true,
        sharedKey: "",
        peerList: {ok: true, peers: ["192.0.2.10"]},
        port: 9740,
    }, config);
    assert.equal(result, config);
    assert.deepEqual(config.topology, {source: "uisp"});
    assert.deepEqual(config.peer_coordination, {
        enabled: true,
        shared_key: "",
        peers: ["192.0.2.10"],
        port: 9740,
    });
});

test("enabled coordination without peers is rejected before saving", () => {
    const page = installPage({
        section: {enabled: true, shared_key: "", peers: [], port: 9736},
        secretState: {peer_coordination: {shared_key: true}},
    });
    wirePage(page);
    page.elements.saveButton.click();
    assert.deepEqual(page.alerts, [EN.messages["config.peer_coordination.validation.peers_required"]]);
    assert.equal(socket.sends.length, 0);
});

test("replacement shared keys are checked by UTF-8 byte length", () => {
    const page = installPage({
        section: {enabled: true, shared_key: "", peers: ["192.0.2.10"], port: 9736},
    });
    wirePage(page);
    const shortKey = "é".repeat(15) + "a";
    assert.equal(new TextEncoder().encode(shortKey).length, 31);
    page.elements.peerCoordinationSharedKey.value = shortKey;
    page.elements.saveButton.click();
    assert.deepEqual(page.alerts, [EN.messages["config.peer_coordination.validation.key_too_short"]]);
    assert.equal(socket.sends.length, 0);

    const boundaryKey = "é".repeat(16);
    assert.equal(new TextEncoder().encode(boundaryKey).length, 32);
    page.elements.peerCoordinationSharedKey.value = boundaryKey;
    page.elements.saveButton.click();
    assert.equal(page.alerts.length, 1);
    assert.equal(socket.sends.length, 1);
    assert.equal(socket.sends[0].UpdateConfig.config.peer_coordination.shared_key, boundaryKey);
    finishSave();
});

test("disabled coordination accepts a blank shared key", () => {
    const page = installPage({
        section: {enabled: false, shared_key: "", peers: [], port: 9736},
    });
    wirePage(page);
    page.elements.saveButton.click();
    assert.deepEqual(page.alerts, []);
    assert.equal(socket.sends.length, 1);
    const sent = socket.sends[0].UpdateConfig;
    assert.equal(sent.config.peer_coordination.enabled, false);
    assert.equal(sent.config.peer_coordination.shared_key, "");
    assert.deepEqual(sent.clear_secrets, {});
    finishSave();
});

test("a blank key preserves the stored key on save", () => {
    const page = installPage({
        section: {enabled: true, shared_key: "", peers: ["192.0.2.10"], port: 9736},
        secretState: {peer_coordination: {shared_key: true}},
    });
    wirePage(page);
    assert.equal(page.elements.peerCoordinationSharedKey.value, "");
    page.elements.saveButton.click();
    assert.deepEqual(page.alerts, []);
    assert.equal(socket.sends.length, 1);
    const sent = socket.sends[0].UpdateConfig;
    assert.equal(sent.config.peer_coordination.shared_key, "");
    assert.deepEqual(sent.clear_secrets, {});
    finishSave();
});

test("explicit clear is rejected while enabled", () => {
    const page = installPage({
        section: {enabled: true, shared_key: "", peers: ["192.0.2.10"], port: 9736},
        secretState: {peer_coordination: {shared_key: true}},
    });
    wirePage(page);
    page.elements.clearPeerCoordinationSharedKey.click();
    assert.deepEqual(globalThis.window.configSecretClears, {peer_coordination: {shared_key: true}});
    page.elements.saveButton.click();
    assert.deepEqual(page.alerts, [EN.messages["config.peer_coordination.validation.key_required"]]);
    assert.equal(socket.sends.length, 0);
});

test("disabled clear sends the clear payload", () => {
    const page = installPage({
        section: {enabled: false, shared_key: "", peers: [], port: 9736},
        secretState: {peer_coordination: {shared_key: true}},
    });
    wirePage(page);
    page.elements.clearPeerCoordinationSharedKey.click();
    page.elements.saveButton.click();
    assert.deepEqual(page.alerts, []);
    assert.equal(socket.sends.length, 1);
    assert.deepEqual(socket.sends[0], {
        UpdateConfig: {
            config: {
                peer_coordination: {
                    enabled: false,
                    shared_key: "",
                    peers: [],
                    port: 9736,
                },
            },
            clear_secrets: {peer_coordination: {shared_key: true}},
        },
    });
    finishSave();
});

test("help copy names the shared member key and excludes this node from peers", async () => {
    const markup = await readFile(
        fileURLToPath(new URL("../../static2/config_peer_coordination.html", import.meta.url)),
        "utf8",
    );
    const catalogs = {};
    for (const tag of ["en", "es", "pt-BR"]) {
        const catalogPath = fileURLToPath(new URL(`../../static2/i18n/${tag}.json`, import.meta.url));
        catalogs[tag] = JSON.parse(await readFile(catalogPath, "utf8")).messages;
    }
    const sharedHelp = catalogs.en["config.peer_coordination.shared_key_help"];
    const peersHelp = catalogs.en["config.peer_coordination.peers_help"];
    assert.match(sharedHelp, /same shared key on every peer and member node/i);
    assert.match(peersHelp, /other member nodes only/i);
    assert.match(peersHelp, /do not include this node/i);
    assert.ok(markup.includes(`data-i18n="config.peer_coordination.shared_key_help">${sharedHelp}</div>`));
    assert.ok(markup.includes(`data-i18n="config.peer_coordination.peers_help">${peersHelp}</div>`));
    for (const tag of ["es", "pt-BR"]) {
        assert.notEqual(catalogs[tag]["config.peer_coordination.shared_key_help"], sharedHelp);
        assert.notEqual(catalogs[tag]["config.peer_coordination.peers_help"], peersHelp);
        assert.match(catalogs[tag]["config.peer_coordination.peers_help"], /(?:miembros|membros)/i);
        assert.match(catalogs[tag]["config.peer_coordination.peers_help"], /(?:este nodo|este nó)/i);
    }
});

test("the page binds markup ids and never repopulates the stored shared key", async () => {
    const source = await readFile(
        fileURLToPath(new URL("./config_peer_coordination.js", import.meta.url)),
        "utf8",
    );
    const markup = await readFile(
        fileURLToPath(new URL("../../static2/config_peer_coordination.html", import.meta.url)),
        "utf8",
    );
    for (const id of [
        "peerCoordinationEnabled",
        "peerCoordinationSharedKey",
        "peerCoordinationSharedKeyStatus",
        "clearPeerCoordinationSharedKey",
        "peerCoordinationPeers",
        "peerCoordinationPort",
        "saveButton",
    ]) {
        assert.match(markup, new RegExp(`id="${id}"`), `${id} must exist in the page markup`);
    }
    assert.match(source, /renderConfigMenu\("peer_coordination"\)/);
    assert.match(
        source,
        /bindSecretField\(\{\s*section: SECTION,\s*field: "shared_key",\s*inputId: "peerCoordinationSharedKey",\s*statusId: "peerCoordinationSharedKeyStatus",\s*clearButtonId: "clearPeerCoordinationSharedKey",\s*\}\)/,
    );
    assert.doesNotMatch(
        source,
        /peerCoordinationSharedKey"\)\.value\s*=/,
        "the stored key is never written back into the password input",
    );
});
