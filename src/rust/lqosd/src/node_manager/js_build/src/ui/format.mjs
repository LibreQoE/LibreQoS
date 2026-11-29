// Small display formatters shared by the inventory tables (74t212).
//
// These intentionally avoid locale-sensitive currency/latency formatting: the
// i18n layer owns translated prose, and the existing scaling helpers own
// throughput units. What is here is the plain number/identity formatting the
// tables repeat.

/** Group digits for counts and bytes-per-row columns ("1,234"). */
export function formatCount(value) {
    const numeric = Number(value);
    if (!Number.isFinite(numeric)) return "0";
    return Math.trunc(numeric).toLocaleString("en-US");
}

/** Render a missing value as the table's em dash. */
export function formatOrDash(value, dash = "—") {
    if (value === null || value === undefined || value === "") return dash;
    return String(value);
}

/** A stable key for a row, tolerating both `id` and `node_id` shapes. */
export function rowKey(row) {
    if (!row || typeof row !== "object") return "";
    return String(row.id ?? row.node_id ?? row.circuit_id ?? row.ip ?? "");
}
