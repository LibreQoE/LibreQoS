// High-water-mark column width stabilizer for live-updating tables.
//
// Many LibreQoS tables refresh their DOM every 1s with live metrics (throughput,
// RTT, retransmits, drops). Under `table-layout: auto`, changing digit/unit
// widths causes every column to shift left and right on each tick.
//
// This helper observes `.lqos-table` and `.dash-table` elements and records the
// maximum rendered width seen for each column (keyed by stable host container +
// header signature so tables replaced wholesale on each tick still keep their
// high-water widths). Applying `min-width` before paint prevents columns from
// shrinking back down while still allowing them to grow if a wider value
// arrives. High-water marks reset on window resize.

const TABLE_SELECTOR = "table.lqos-table, table.dash-table";
const STABILIZED_ATTR = "data-lqos-col-stabilized";

function hostKeyFor(table) {
    let el = table.parentElement;
    let depth = 0;
    while (el && el !== document.body && depth < 6) {
        if (el.id) {
            return `#${el.id}`;
        }
        el = el.parentElement;
        depth += 1;
    }
    return "body";
}

function headerSignatureFor(table) {
    const thead = table.tHead;
    if (!thead || !thead.rows || thead.rows.length === 0) return null;
    const cells = Array.from(thead.rows[0].cells || []);
    if (cells.length < 2) return null;
    return cells
        .map((cell) => `${cell.colSpan || 1}:${(cell.textContent || "").trim()}`)
        .join("|");
}

function totalHeaderCols(table) {
    const thead = table.tHead;
    if (!thead || !thead.rows || thead.rows.length === 0) return 0;
    return Array.from(thead.rows[0].cells || []).reduce(
        (sum, cell) => sum + (cell.colSpan || 1),
        0
    );
}

function firstFullBodyRow(table, expectedCols) {
    const bodies = table.tBodies;
    if (!bodies || bodies.length === 0) return null;
    for (let b = 0; b < bodies.length; b += 1) {
        const rows = bodies[b].rows;
        for (let r = 0; r < rows.length; r += 1) {
            const row = rows[r];
            if (!row.cells || row.cells.length !== expectedCols) continue;
            let hasColSpan = false;
            for (let c = 0; c < row.cells.length; c += 1) {
                if ((row.cells[c].colSpan || 1) > 1) {
                    hasColSpan = true;
                    break;
                }
            }
            if (!hasColSpan) return row;
        }
    }
    return null;
}

export function initLiveTableStabilizer() {
    if (typeof window === "undefined" || typeof document === "undefined") return;
    if (typeof MutationObserver === "undefined") return;

    const highWater = new Map();
    let isApplying = false;

    function stabilizeTable(table) {
        if (!table || !table.isConnected) return;
        if (table.offsetWidth === 0) return;
        const computed = window.getComputedStyle(table);
        if (computed && computed.tableLayout === "fixed") return;

        const sig = headerSignatureFor(table);
        if (!sig) return;
        const expectedCols = totalHeaderCols(table);
        if (expectedCols < 2) return;

        const key = `${hostKeyFor(table)}::${sig}`;
        let state = highWater.get(key);
        if (!state || state.expectedCols !== expectedCols) {
            state = {
                expectedCols,
                thWidths: [],
                tdWidths: new Array(expectedCols).fill(0),
            };
            highWater.set(key, state);
        }

        const headerCells = Array.from(table.tHead.rows[0].cells || []);
        const bodyRow = firstFullBodyRow(table, expectedCols);

        isApplying = true;
        try {
            // Leave column 0 (primary name/label column) flexible so it can absorb
            // a one-time peak in a metric column without triggering horizontal
            // overflow; lock columns 1..N-1 at their high-water widths so metrics
            // never shrink back down and cause 1s jostling.

            // 1. Apply any previously recorded high-water widths BEFORE measuring
 // so newly replaced tables never the implementer narrower on a 1s tick.
            headerCells.forEach((th, idx) => {
                if (idx === 0) return;
                const prev = state.thWidths[idx] || 0;
                if (prev > 0) {
                    th.style.minWidth = `${prev}px`;
                    th.setAttribute(STABILIZED_ATTR, "1");
                }
            });
            if (bodyRow) {
                for (let i = 1; i < expectedCols; i += 1) {
                    const prev = state.tdWidths[i] || 0;
                    if (prev > 0) {
                        bodyRow.cells[i].style.minWidth = `${prev}px`;
                        bodyRow.cells[i].setAttribute(STABILIZED_ATTR, "1");
                    }
                }
            }

            // 2. Measure current rendered widths and raise the high-water mark
            //    only when a metric column legitimately needs more room.
            headerCells.forEach((th, idx) => {
                if (idx === 0) return;
                const w = Math.ceil(th.getBoundingClientRect().width);
                if (w > (state.thWidths[idx] || 0)) {
                    state.thWidths[idx] = w;
                    th.style.minWidth = `${w}px`;
                    th.setAttribute(STABILIZED_ATTR, "1");
                }
            });
            if (bodyRow) {
                for (let i = 1; i < expectedCols; i += 1) {
                    const cell = bodyRow.cells[i];
                    const w = Math.ceil(cell.getBoundingClientRect().width);
                    if (w > (state.tdWidths[i] || 0)) {
                        state.tdWidths[i] = w;
                        cell.style.minWidth = `${w}px`;
                        cell.setAttribute(STABILIZED_ATTR, "1");
                    }
                }
            }
        } finally {
            isApplying = false;
        }
    }

    function stabilizeInRoot(root) {
        if (!root) return;
        if (root.matches && root.matches(TABLE_SELECTOR)) {
            stabilizeTable(root);
        }
        if (root.querySelectorAll) {
            root.querySelectorAll(TABLE_SELECTOR).forEach(stabilizeTable);
        }
    }

    const observer = new MutationObserver((mutations) => {
        if (isApplying) return;
        const dirtyTables = new Set();
        for (let i = 0; i < mutations.length; i += 1) {
            const m = mutations[i];
            const target = m.target;
            if (target && target.nodeType === 1) {
                const closestTable = target.closest && target.closest(TABLE_SELECTOR);
                if (closestTable) {
                    dirtyTables.add(closestTable);
                } else if (m.addedNodes && m.addedNodes.length > 0) {
                    for (let j = 0; j < m.addedNodes.length; j += 1) {
                        const node = m.addedNodes[j];
                        if (node.nodeType !== 1) continue;
                        if (node.matches && node.matches(TABLE_SELECTOR)) {
                            dirtyTables.add(node);
                        } else if (node.querySelectorAll) {
                            node.querySelectorAll(TABLE_SELECTOR).forEach((t) => dirtyTables.add(t));
                        }
                    }
                }
            } else if (target && target.parentElement) {
                const closestTable = target.parentElement.closest && target.parentElement.closest(TABLE_SELECTOR);
                if (closestTable) dirtyTables.add(closestTable);
            }
        }
        dirtyTables.forEach(stabilizeTable);
    });

    const contentRoot = document.getElementById("content") || document.body;
    observer.observe(contentRoot, {
        childList: true,
        subtree: true,
        characterData: true,
    });

    // Initial pass for any tables already present at boot.
    stabilizeInRoot(contentRoot);

    // Reset high-water marks on viewport resize so responsive layouts can shrink.
    let resizeTimer = null;
    window.addEventListener("resize", () => {
        if (resizeTimer) clearTimeout(resizeTimer);
        resizeTimer = setTimeout(() => {
            highWater.clear();
            isApplying = true;
            try {
                document.querySelectorAll(`[${STABILIZED_ATTR}="1"]`).forEach((cell) => {
                    cell.style.minWidth = "";
                    cell.removeAttribute(STABILIZED_ATTR);
                });
            } finally {
                isApplying = false;
            }
            stabilizeInRoot(contentRoot);
        }, 150);
    });
}
