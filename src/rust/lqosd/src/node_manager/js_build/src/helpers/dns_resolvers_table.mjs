// The resolver rows shared by the circuit page's DNS tab and the dashboard's
// DNS Resolvers dashlet: one answering resolver per row, initially ordered as
// the server sent them (samples descending) and sortable client-side on all
// three columns (Resolver, Samples, Median).
//
// The payload ticks at 1 Hz inside a fixed-height scroll box, so the table is
// built once and its rows are re-synced in place: replacing the table each tick
// would reset the scroll position and drop a selection. `dnsResolverRows` and
// `sortDnsResolvers` are the pure row model; `buildDnsResolversTable` and
// `updateDnsResolversTable` are the DOM half.

import {simpleRow} from "./table_cells.mjs";
import {scaleNumber} from "../lq_js_common/helpers/scaling.js";
import {formatMicros} from "./dns_values.mjs";
import {ariaSortFor, compareValues} from "../ui/sort.mjs";
import {t} from "../i18n/index.js";

const NO_DATA_COLSPAN = 3;
const SORT_ARROW_IDLE = "↕";
const SORT_ARROW_ASC = "▲";
const SORT_ARROW_DESC = "▼";

const COLUMNS = [
    {key: "resolver_ip", defaultDirection: "asc", label: () => t("common.table.resolver")},
    {key: "samples", defaultDirection: "desc", label: () => t("common.table.samples")},
    {key: "median_us", defaultDirection: "desc", label: () => t("common.table.median_ms")},
];

const tableStateByEl = new WeakMap();

function parseIpv4(raw) {
    const parts = raw.split(".");
    if (parts.length !== 4) {
        return null;
    }
    let value = 0n;
    for (const part of parts) {
        if (!/^\d{1,3}$/.test(part)) {
            return null;
        }
        const octet = Number(part);
        if (octet < 0 || octet > 255) {
            return null;
        }
        value = (value << 8n) | BigInt(octet);
    }
    return value;
}

function parseIpv6(raw) {
    if (!raw.includes(":")) {
        return null;
    }
    const zoneIndex = raw.indexOf("%");
    const addr = zoneIndex >= 0 ? raw.slice(0, zoneIndex) : raw;
    const halves = addr.split("::");
    if (halves.length > 2) {
        return null;
    }
    const expandGroup = (segment) => {
        if (segment === "") {
            return [];
        }
        const tokens = segment.split(":");
        const out = [];
        for (let i = 0; i < tokens.length; i++) {
            const token = tokens[i];
            if (token.includes(".") && i === tokens.length - 1) {
                const v4 = parseIpv4(token);
                if (v4 === null) {
                    return null;
                }
                out.push(Number((v4 >> 16n) & 0xffffn));
                out.push(Number(v4 & 0xffffn));
                continue;
            }
            if (!/^[0-9a-fA-F]{1,4}$/.test(token)) {
                return null;
            }
            out.push(parseInt(token, 16));
        }
        return out;
    };

    const head = expandGroup(halves[0]);
    if (head === null) {
        return null;
    }
    let groups;
    if (halves.length === 1) {
        if (head.length !== 8) {
            return null;
        }
        groups = head;
    } else {
        const tail = expandGroup(halves[1]);
        if (tail === null || head.length + tail.length > 8) {
            return null;
        }
        const missing = 8 - head.length - tail.length;
        groups = [...head, ...new Array(missing).fill(0), ...tail];
    }

    let value = 0n;
    for (const group of groups) {
        value = (value << 16n) | BigInt(group);
    }
    return value;
}

function parseIpKey(ip) {
    const raw = String(ip ?? "").trim();
    if (!raw) {
        return null;
    }
    const v4 = parseIpv4(raw);
    if (v4 !== null) {
        return {family: 4, value: v4};
    }
    const v6 = parseIpv6(raw);
    if (v6 !== null) {
        return {family: 6, value: v6};
    }
    return null;
}

/** Numeric IP comparator (IPv4 before IPv6, fallback to natural string compare). */
export function compareResolverIp(left, right) {
    const leftIp = parseIpKey(left);
    const rightIp = parseIpKey(right);
    if (leftIp && rightIp) {
        if (leftIp.family !== rightIp.family) {
            return leftIp.family - rightIp.family;
        }
        if (leftIp.value === rightIp.value) {
            return 0;
        }
        return leftIp.value < rightIp.value ? -1 : 1;
    }
    if (leftIp) return -1;
    if (rightIp) return 1;
    return compareValues(left, right);
}

/**
 * Return a copy of `resolvers` sorted by one of `"resolver_ip"`, `"samples"`,
 * or `"median_us"`. When `sortKey` is null/empty, preserves the server order.
 */
export function sortDnsResolvers(resolvers, sortKey = null, sortDirection = "asc") {
    const rows = Array.isArray(resolvers) ? [...resolvers] : [];
    if (!sortKey) {
        return rows;
    }
    const sign = sortDirection === "desc" ? -1 : 1;
    rows.sort((left, right) => {
        let compared = 0;
        if (sortKey === "resolver_ip") {
            compared = compareResolverIp(left?.resolver_ip, right?.resolver_ip);
        } else if (sortKey === "samples") {
            compared = compareValues(Number(left?.samples ?? 0), Number(right?.samples ?? 0));
        } else if (sortKey === "median_us") {
            compared = compareValues(Number(left?.median_us ?? 0), Number(right?.median_us ?? 0));
        }
        if (compared !== 0) {
            return compared * sign;
        }
        return compareResolverIp(left?.resolver_ip, right?.resolver_ip);
    });
    return rows;
}

/**
 * The rows to draw for a resolver payload: one per resolver, or a single
 * empty-state row when the circuit/poll has none.
 *
 * Text-free by contract: the empty-state row carries no cells and no label, so
 * the model never reads a catalog; the DOM half below does the one `t()` lookup
 * when it builds the no-data cell.
 *
 * @param {Array<{resolver_ip: string, samples: number, median_us: number}>} resolvers
 * @param {{key?: string | null, direction?: "asc" | "desc"} | null} [sort]
 * @returns {Array<{empty: boolean, cells: string[]}>}
 */
export function dnsResolverRows(resolvers, sort = null) {
    const rows = sort?.key
        ? sortDnsResolvers(resolvers, sort.key, sort.direction)
        : (Array.isArray(resolvers) ? resolvers : []);
    if (rows.length === 0) {
        return [{empty: true, cells: []}];
    }
    return rows.map((resolver) => ({
        empty: false,
        cells: [
            String(resolver?.resolver_ip ?? ""),
            String(scaleNumber(resolver?.samples ?? 0)),
            String(formatMicros(resolver?.median_us)),
        ],
    }));
}

function buildRow(model) {
    const row = document.createElement("tr");
    row.classList.add("small");
    if (model.empty) {
        const cell = document.createElement("td");
        cell.colSpan = NO_DATA_COLSPAN;
        cell.classList.add("text-center", "text-muted", "small");
        cell.innerText = t("common.state.no_data");
        row.appendChild(cell);
    } else {
        row.appendChild(simpleRow(model.cells[0], true));
        row.appendChild(simpleRow(model.cells[1]));
        row.appendChild(simpleRow(model.cells[2]));
    }
    return row;
}

/** Same shape means the row can be synced; a different one is rebuilt. */
function rowMatches(row, model) {
    return (row.children.length === 1) === model.empty;
}

function syncRow(row, model) {
    for (let index = 0; index < model.cells.length; index++) {
        const cell = row.children[index];
        // Only write changed cells: an untouched cell keeps its text selection.
        if (cell.innerText !== model.cells[index]) {
            cell.innerText = model.cells[index];
        }
    }
}

function syncHeaderIndicators(state) {
    for (const header of state.headers) {
        const aria = ariaSortFor(state.sortKey, state.sortDirection, header.key);
        if (aria) {
            header.th.setAttribute("aria-sort", aria);
            header.arrow.textContent = aria === "descending" ? SORT_ARROW_DESC : SORT_ARROW_ASC;
        } else {
            if (typeof header.th.removeAttribute === "function") {
                header.th.removeAttribute("aria-sort");
            }
            header.arrow.textContent = SORT_ARROW_IDLE;
        }
    }
}

function renderBody(table, resolvers, sort) {
    const tbody = table.querySelector("tbody");
    if (!tbody) {
        return;
    }
    const models = dnsResolverRows(resolvers, sort);
    for (let index = 0; index < models.length; index++) {
        const model = models[index];
        let row = tbody.children[index];
        if (!row) {
            tbody.appendChild(buildRow(model));
            continue;
        }
        if (rowMatches(row, model)) {
            syncRow(row, model);
            continue;
        }
        tbody.replaceChild(buildRow(model), row);
    }
    while (tbody.children.length > models.length) {
        // `children` is element-only, so remove the last ELEMENT: a trailing
        // text/comment node would leave `lastChild` non-null and this loop
        // would never advance.
        tbody.removeChild(tbody.lastElementChild);
    }
}

function buildSortableHeader(column, table, state) {
    const th = document.createElement("th");
    th.classList.add("text-center");
    th.setAttribute("scope", "col");

    const button = document.createElement("button");
    button.type = "button";
    button.classList.add("lqos-sort-button");

    const label = document.createElement("span");
    label.textContent = column.label();
    button.appendChild(label);

    const arrow = document.createElement("span");
    arrow.classList.add("lqos-sort-arrow");
    arrow.setAttribute("aria-hidden", "true");
    arrow.textContent = SORT_ARROW_IDLE;
    button.appendChild(arrow);

    button.addEventListener("click", () => {
        if (state.sortKey === column.key) {
            state.sortDirection = state.sortDirection === "asc" ? "desc" : "asc";
        } else {
            state.sortKey = column.key;
            state.sortDirection = column.defaultDirection;
        }
        syncHeaderIndicators(state);
        renderBody(table, state.latestResolvers, {
            key: state.sortKey,
            direction: state.sortDirection,
        });
    });

    th.appendChild(button);
    state.headers.push({key: column.key, th, button, label, arrow});
    return th;
}

/**
 * Build the resolver table for a host surface. `tableClasses` are the host's
 * own table classes; the sortable header and empty state are shared.
 */
export function buildDnsResolversTable(resolvers, tableClasses = []) {
    const table = document.createElement("table");
    table.classList.add(...tableClasses);

    const state = {
        sortKey: null,
        sortDirection: "asc",
        headers: [],
        latestResolvers: [],
    };
    tableStateByEl.set(table, state);

    const thead = document.createElement("thead");
    thead.classList.add("small");
    for (const column of COLUMNS) {
        thead.appendChild(buildSortableHeader(column, table, state));
    }
    table.appendChild(thead);

    const tbody = document.createElement("tbody");
    table.appendChild(tbody);
    updateDnsResolversTable(table, resolvers);
    return table;
}

/** Re-sync an existing resolver table with a new payload, in place. */
export function updateDnsResolversTable(table, resolvers) {
    const state = tableStateByEl.get(table);
    if (state) {
        state.latestResolvers = Array.isArray(resolvers) ? [...resolvers] : [];
        const sort = state.sortKey
            ? {key: state.sortKey, direction: state.sortDirection}
            : null;
        renderBody(table, state.latestResolvers, sort);
        return;
    }
    renderBody(table, resolvers, null);
}
