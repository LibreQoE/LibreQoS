// Pure sort helpers for the sortable table headers (74t212).
//
// Tables that sort client-side need three decisions to agree: null/undefined
// placement, numeric vs. textual comparison, and what a second click on the
// active header means. They live here so the pages do not each invent them.

/**
 * Compare two cell values. Empty values always sort last, numbers compare
 * numerically, and strings compare case-insensitively with numeric runs kept
 * in numeric order ("AP 2" before "AP 10").
 */
export function compareValues(left, right) {
    const leftEmpty = left === null || left === undefined || left === "";
    const rightEmpty = right === null || right === undefined || right === "";
    if (leftEmpty && rightEmpty) return 0;
    if (leftEmpty) return 1;
    if (rightEmpty) return -1;

    const leftNumber = typeof left === "number" ? left : Number(left);
    const rightNumber = typeof right === "number" ? right : Number(right);
    const bothNumeric = Number.isFinite(leftNumber) && Number.isFinite(rightNumber)
        && typeof left !== "boolean" && typeof right !== "boolean";
    if (bothNumeric) {
        return leftNumber === rightNumber ? 0 : (leftNumber < rightNumber ? -1 : 1);
    }

    return String(left).localeCompare(String(right), undefined, {
        numeric: true,
        sensitivity: "base",
    });
}

/**
 * A stable copy of `rows`, ordered by one column.
 *
 * `direction` is "asc" or "desc"; anything else is treated as ascending.
 * `accessor` defaults to reading the key directly.
 */
export function sortRows(rows, key, direction = "asc", accessor = null) {
    const list = Array.isArray(rows) ? [...rows] : [];
    const read = typeof accessor === "function"
        ? accessor
        : (row) => (row && typeof row === "object" ? row[key] : row);
    const sign = direction === "desc" ? -1 : 1;
    list.sort((left, right) => {
        const compared = compareValues(read(left), read(right));
        if (compared !== 0) return compared * sign;
        return 0;
    });
    return list;
}

/**
 * The direction a header click should apply next.
 *
 * A different column starts ascending; the active column toggles.
 */
export function nextSortDirection(current, activeKey, clickedKey) {
    if (activeKey !== clickedKey) return "asc";
    return current === "asc" ? "desc" : "asc";
}

/** The `aria-sort` token for a header, or null when it is not active. */
export function ariaSortFor(activeKey, direction, columnKey) {
    if (activeKey !== columnKey) return null;
    return direction === "desc" ? "descending" : "ascending";
}
