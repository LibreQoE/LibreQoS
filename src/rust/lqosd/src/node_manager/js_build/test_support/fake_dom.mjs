// A minimal DOM for the Node tests that exercise a SHIPPED builder
// (`helpers/dns_resolvers_table.mjs`, `dashlets/executive_card.js`,
// `dashlets/dns_*.js`) or construct a dashlet on top of `BaseDashlet`, plus the
// settings rail's mount and search controllers.
//
// Like `i18n/test_catalogs.mjs`, this support module sits outside `src/` so the
// test runner (`find src -name '*.test.mjs'`) never treats it as a test and the
// i18n extractor never counts it as a screen. It implements only the surface
// those builders use: creation, class lists, child order, inline style, the
// text a browser would render, and the two replacement calls the dashlets make.
// `innerHTML` is a plain property because the header cells and the tooltip
// button set it. `childNodes` also keeps non-element children (a browser keeps
// whitespace text between table rows), so `lastChild` and `lastElementChild`
// can differ; `children` stays element-only like the real one.
//
// Insertion has a browser's move semantics: `appendChild`, `insertBefore` and
// `replaceChild` take a node out of its previous parent, and every child knows
// its `parentElement`. The settings-page shell re-parents the rail container
// from `.lqos-config-page`, which is the case that needs it.

export class FakeClassList {
    constructor(values = []) {
        this.values = [...values];
    }

    add(...names) {
        for (const name of names) {
            if (!this.values.includes(name)) {
                this.values.push(name);
            }
        }
    }

    toggle(name, force) {
        const has = this.values.includes(name);
        const wanted = force === undefined ? !has : !!force;
        if (wanted && !has) {
            this.values.push(name);
        }
        if (!wanted && has) {
            this.values.splice(this.values.indexOf(name), 1);
        }
        return wanted;
    }

    contains(name) {
        return this.values.includes(name);
    }

    remove(...names) {
        for (const name of names) {
            const index = this.values.indexOf(name);
            if (index >= 0) {
                this.values.splice(index, 1);
            }
        }
    }
}

/**
 * A non-element child, held in `childNodes` but never in `children`: the
 * resolver-table test appends one whitespace text node exactly as a browser
 * keeps between table rows. `lastChild` can be one; `lastElementChild` cannot.
 */
export class FakeTextNode {
    constructor(text) {
        this.textContent = String(text);
    }
}

function isElement(node) {
    return !(node instanceof FakeTextNode);
}

/**
 * Detaches a node from the parent that holds it, as a browser does before it
 * inserts the node somewhere else.
 */
function detach(node) {
    if (node?.parentElement) {
        node.parentElement.removeChild(node);
    }
}

export class FakeElement {
    constructor(tagName) {
        this.tagName = String(tagName).toUpperCase();
        this.children = [];
        this.childNodes = [];
        this.classList = new FakeClassList();
        this.attributes = {};
        this.listeners = {};
        this.style = {};
        this.colSpan = 1;
        this.innerHTML = "";
        this.listeners = new Map();
        this.parentElement = null;
        this._text = "";
    }

    get className() {
        return this.attributes.class ?? "";
    }

    set className(value) {
        this.attributes.class = String(value);
        this.classList = new FakeClassList(String(value).split(/\s+/).filter(Boolean));
    }

    appendChild(child) {
        // A browser moves a node that already has a parent; the settings shell
        // does exactly that when it re-parents the rail container.
        detach(child);
        child.parentElement = this;
        this.childNodes.push(child);
        if (isElement(child)) {
            this.children.push(child);
        }
        return child;
    }

    insertBefore(node, reference) {
        if (!this.childNodes.includes(reference)) {
            return this.appendChild(node);
        }
        detach(node);
        node.parentElement = this;
        this.childNodes.splice(this.childNodes.indexOf(reference), 0, node);
        if (isElement(node)) {
            const index = this.children.indexOf(reference);
            this.children.splice(index < 0 ? this.children.length : index, 0, node);
        }
        return node;
    }

    replaceChildren(...nodes) {
        for (const child of this.childNodes) {
            if (child.parentElement === this) {
                child.parentElement = null;
            }
        }
        this.childNodes = [];
        this.children = [];
        for (const node of nodes) {
            node.parentElement = this;
            this.childNodes.push(node);
            if (isElement(node)) {
                this.children.push(node);
            }
        }
    }

    removeChild(child) {
        const node = this.childNodes.indexOf(child);
        if (node >= 0) {
            this.childNodes.splice(node, 1);
        }
        const index = this.children.indexOf(child);
        if (index >= 0) {
            this.children.splice(index, 1);
        }
        if (child.parentElement === this) {
            child.parentElement = null;
        }
        return child;
    }

    replaceChild(next, previous) {
        detach(next);
        next.parentElement = this;
        const node = this.childNodes.indexOf(previous);
        if (node >= 0) {
            this.childNodes.splice(node, 1, next);
        }
        const index = this.children.indexOf(previous);
        if (index >= 0) {
            if (isElement(next)) {
                this.children[index] = next;
            } else {
                this.children.splice(index, 1);
            }
        }
        if (previous.parentElement === this) {
            previous.parentElement = null;
        }
        return previous;
    }

    get lastChild() {
        return this.childNodes.length > 0 ? this.childNodes[this.childNodes.length - 1] : null;
    }

    get lastElementChild() {
        return this.children.length > 0 ? this.children[this.children.length - 1] : null;
    }

    set innerText(value) {
        this._text = String(value);
    }

    get innerText() {
        return this._text;
    }

    /**
     * A browser's `textContent` is the text of the children once there are any,
     * and setting it replaces those children.
     */
    set textContent(value) {
        this._text = String(value);
        this.childNodes = [];
        this.children = [];
    }

    get textContent() {
        return this.children.length > 0
            ? this.children.map((child) => child.textContent).join("")
            : this._text;
    }

    get firstChild() {
        return this.childNodes.length > 0 ? this.childNodes[0] : null;
    }

    setAttribute(name, value) {
        this.attributes[name] = String(value);
        if (name === "class") {
            this.classList = new FakeClassList(String(value).split(/\s+/).filter(Boolean));
        }
    }

    getAttribute(name) {
        return this.attributes[name] ?? null;
    }

    hasAttribute(name) {
        return name in this.attributes;
    }

    removeAttribute(name) {
        delete this.attributes[name];
    }

    addEventListener(type, handler) {
        if (!this.listeners.has(type)) {
            this.listeners.set(type, []);
        }
        this.listeners.get(type).push(handler);
    }

    /** Runs the handlers registered for `type`, as a browser event would. */
    dispatch(type, event = {}) {
        for (const handler of this.listeners.get(type) ?? []) {
            handler({preventDefault() {}, ...event});
        }
    }

    removeAttribute(name) {
        delete this.attributes[name];
    }

    addEventListener(type, handler) {
        if (!this.listeners[type]) {
            this.listeners[type] = [];
        }
        this.listeners[type].push(handler);
    }

    click() {
        for (const handler of this.listeners.click ?? []) {
            handler({target: this, currentTarget: this});
        }
    }

    querySelector(selector) {
        // The two tests using this fake look up the table body only; any other
        // selector returns null, so a shipped code path that asks for something
        // else fails loudly instead of silently passing.
        if (selector !== "tbody") {
            return null;
        }
        return this.children.find((child) => child.tagName === "TBODY") ?? null;
    }
}

/** Install a fake `document`; returns it so a test can assert on it if needed. */
export function installFakeDocument() {
    globalThis.document = {
        createElement: (tagName) => new FakeElement(tagName),
    };
    return globalThis.document;
}
