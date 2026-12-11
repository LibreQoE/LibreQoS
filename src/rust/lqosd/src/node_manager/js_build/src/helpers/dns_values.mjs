// The DNS readings and render decisions the dashboard and the circuit page
// share, as pure functions: how a latency becomes the operator's text, when the
// circuit header shows its advisory, and whether the circuit tab is still
// waiting for its first sample. Both hosts render the same values, so the
// honesty rules live here once (the pattern of `circuit_rate_display.mjs`).

import {scaleNanos, toNumber, trimTrailingZeros} from "../lq_js_common/helpers/scaling.js";
import {t} from "../i18n/index.js";

/** The house "no value" glyph; never the same rendering as a measured zero. */
const NO_VALUE = "—";

const NANOS_PER_MILLI = 1_000_000;
const MICROS_PER_MILLI = 1_000;

/**
 * A latency in milliseconds as the operator sees it.
 *
 * `p50_ms` is the exact upper-median and `p90_ms` is a histogram bucket LOWER
 * bound (10 ms bins), so both are honest millisecond readings. A measured zero
 * IS a value: `scaleNanos(0)` renders "-", so zero takes the catalog's zero
 * reading instead of collapsing into the absent-data glyph. The catalog value
 * is `0ms` — the same no-space frame the scaled branches emit — so a zero
 * reading and a non-zero one share one convention rather than two.
 */
export function formatMillis(millis) {
    const value = Number(millis);
    if (millis === null || millis === undefined || !Number.isFinite(value)) {
        return NO_VALUE;
    }
    if (value === 0) {
        return t("common.value.zero_ms");
    }
    if (value >= 1) {
        return `${trimTrailingZeros(value.toFixed(2))}ms`;
    }
    // The wire carries integer nanoseconds, so the sub-millisecond conversion
    // rounds to that integer: 0.000249 ms reads "249ns", not the float-noise
    // "249.00000000000003ns".
    return scaleNanos(Math.round(value * NANOS_PER_MILLI));
}

/** A resolver's median latency, in the resolver row's microseconds. */
export function formatMicros(micros) {
    const value = Number(micros);
    if (micros === null || micros === undefined || !Number.isFinite(value)) {
        return NO_VALUE;
    }
    return formatMillis(value / MICROS_PER_MILLI);
}

/**
 * The circuit header's DNS advisory, from the CircuitWatcher `dns` field or the
 * CircuitById `dns_advisory`.
 *
 * Visible only when the payload carries a pooled median: no samples means the
 * row stays hidden and empty (the server's "never a zeroed latency row" rule),
 * matching the kernel-mode case where the field is `None`. The text goes
 * through `formatMillis`, the same rule the KPI cards use, so the header and
 * the cards read one frame even at unit boundaries (`scaleNanos(1_000_000)`
 * says `1000µs` where `formatMillis(1)` says `1ms`).
 */
export function dnsAdvisoryFor(dns) {
    const medianNanos = toNumber(dns?.p50_nanos, 0);
    if (medianNanos <= 0) {
        return {visible: false, text: ""};
    }
    return {visible: true, text: formatMillis(medianNanos / NANOS_PER_MILLI)};
}

/**
 * What the circuit DNS tab renders for a summary's `dns` field.
 *
 * `waiting` keeps the pane's loading block and the chart's spinner: the circuit
 * summary arrives before the first DNS sample, and claiming "No data" on that
 * tick is indistinguishable from a broken feed. `empty` is the honest state
 * once a DNS payload has been seen and then stopped.
 */
export function dnsTabRenderState(dns, payloadSeen) {
    if (dns === null || dns === undefined) {
        return payloadSeen ? "empty" : "waiting";
    }
    return "ready";
}
