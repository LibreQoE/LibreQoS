// Pure helpers for the Maintenance Window settings page. The DOM wiring is in
// `config_maintenance.js`; these run under `node --test`.

/**
 * Minutes after midnight for an "HH:MM" string, or null when malformed.
 * Mirrors the server's `parse_local_hhmm` (00:00..23:59).
 * @param {string} value
 * @returns {number|null}
 */
export function parseHhmm(value) {
    const match = /^(\d{2}):(\d{2})$/.exec(String(value ?? "").trim());
    if (!match) return null;
    const hours = Number(match[1]);
    const minutes = Number(match[2]);
    if (hours > 23 || minutes > 59) return null;
    return hours * 60 + minutes;
}

/**
 * Whether `now` (minutes after midnight) falls inside [start, end). An end
 * before the start means the window crosses midnight. A zero-length window
 * (start == end) holds nothing on the server, so it reads as always open.
 * @param {number} start
 * @param {number} end
 * @param {number} now
 * @returns {boolean}
 */
export function windowOpenAt(start, end, now) {
    if (start === end) return true;
    if (end > start) return now >= start && now < end;
    return now >= start || now < end;
}

/** True when the window crosses midnight (end before start). */
export function crossesMidnight(start, end) {
    return end < start;
}

/**
 * Minutes after midnight of `date` in the IANA zone `timeZone`, or null when
 * the zone is unknown to this browser.
 * @param {Date} date
 * @param {string} timeZone
 * @returns {number|null}
 */
export function minutesInZone(date, timeZone) {
    try {
        const parts = new Intl.DateTimeFormat("en-US", {
            timeZone,
            hour: "2-digit",
            minute: "2-digit",
            hourCycle: "h23",
        }).formatToParts(date);
        const hour = Number(parts.find((part) => part.type === "hour")?.value);
        const minute = Number(parts.find((part) => part.type === "minute")?.value);
        if (!Number.isFinite(hour) || !Number.isFinite(minute)) return null;
        return (hour % 24) * 60 + minute;
    } catch {
        return null;
    }
}

/**
 * The IANA zones this browser knows, with `current` kept even when the browser
 * does not list it (so a stored value is never silently dropped).
 * @param {string} current
 * @returns {string[]}
 */
export function timeZoneOptions(current) {
    let zones = [];
    try {
        zones = typeof Intl.supportedValuesOf === "function" ? Intl.supportedValuesOf("timeZone") : [];
    } catch {
        zones = [];
    }
    const list = [...zones];
    if (current && !list.includes(current)) list.unshift(current);
    return list;
}
