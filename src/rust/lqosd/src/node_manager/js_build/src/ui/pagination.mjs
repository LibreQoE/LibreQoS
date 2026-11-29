// Pure pagination math shared by the inventory tables (74t212).
//
// The server pages Ethernet Caps and Shaped Devices; Unknown IPs and the ASN
// leaderboard page/filter client-side. Keeping the window arithmetic here means
// every page reports the same "Showing X–Y of Z" numbers, including the empty
// and out-of-range cases that are easy to get wrong per page.

export function pageCount(totalRows, pageSize) {
    const total = Math.max(0, Number(totalRows) || 0);
    const size = Math.max(1, Math.floor(Number(pageSize) || 1));
    return Math.max(1, Math.ceil(total / size));
}

export function clampPage(page, totalRows, pageSize) {
    const pages = pageCount(totalRows, pageSize);
    const numeric = Number.isFinite(Number(page)) ? Math.floor(Number(page)) : 0;
    return Math.min(Math.max(0, numeric), pages - 1);
}

/**
 * The visible window for one page.
 *
 * `start`/`end` are 1-based and inclusive; both are 0 when there are no rows
 * (so callers render "0–0 of 0" rather than inventing a first row).
 */
export function pageWindow(totalRows, pageSize, page) {
    const total = Math.max(0, Number(totalRows) || 0);
    const size = Math.max(1, Math.floor(Number(pageSize) || 1));
    const pages = pageCount(total, size);
    const current = clampPage(page, total, size);
    if (total === 0) {
        return {page: 0, pages, pageSize: size, start: 0, end: 0, total};
    }
    const start = current * size + 1;
    const end = Math.min(total, (current + 1) * size);
    return {page: current, pages, pageSize: size, start, end, total};
}

/** Slice one page out of an already sorted array (client-side pages). */
export function pageSlice(rows, pageSize, page) {
    const list = Array.isArray(rows) ? rows : [];
    const window = pageWindow(list.length, pageSize, page);
    if (list.length === 0) {
        return {rows: [], ...window};
    }
    const size = window.pageSize;
    const startIndex = window.page * size;
    return {rows: list.slice(startIndex, startIndex + size), ...window};
}
