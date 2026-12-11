// Pure list operations behind the blocked-prefix editor on the IP Ranges page
// (issue #339 U5). No DOM, no catalog: the page owns the markup and the
// messages, the server owns the CIDR rules (`parse_blocked_prefix`), and this
// module only decides membership and order, so both are testable under node.

/**
 * Append `raw` to `entries` when it is new.
 *
 * Surrounding whitespace comes off here so a pasted entry is not stored padded.
 * Empty input adds nothing, and a repeat of an entry already in the list (same
 * spelling) is refused so the page can say why nothing happened. Two SPELLINGS
 * of one prefix are the server's business: a save dedupes on the parsed prefix
 * and keeps the first spelling, exactly as a config load does.
 *
 * @returns {{entries: string[], added: boolean, duplicate: boolean}}
 */
export function addBlockedPrefix(entries, raw) {
    const entry = String(raw ?? "").trim();
    if (entry.length === 0) {
        return { entries, added: false, duplicate: false };
    }
    if (entries.includes(entry)) {
        return { entries, added: false, duplicate: true };
    }
    return { entries: [...entries, entry], added: true, duplicate: false };
}

/**
 * Remove `selectedEntries` from `entries`, keeping the rest in operator order.
 * Membership is by value, so a selection that is no longer in the list removes
 * nothing and can never take a neighbour with it.
 *
 * @returns {string[]}
 */
export function removeBlockedPrefixes(entries, selectedEntries) {
    const drop = new Set(selectedEntries);
    return entries.filter((entry) => !drop.has(entry));
}
