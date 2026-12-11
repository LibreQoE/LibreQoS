// Shared clipboard primitive: copying a read-only field's trimmed value, with
// the caller supplying its own empty/fallback wording. It has no feature import
// of its own, so the API-key dialog and the Hardware ID row can both use it
// without one feature depending on the other.

/**
 * Copies a read-only field's trimmed value, choosing messages per caller.
 *
 * The failure text names the caller's own control: the local API dialog has a
 * reveal action, the Hardware ID row has none, so a shared sentence would give
 * one of them instructions it cannot follow.
 *
 * @param {{value: string}} input The field to copy.
 * @param {{emptyMessage: string, manualMessage: string}} messages
 * @param {Clipboard} [clipboard]
 * @param {Document} [documentApi]
 * @param {boolean} [secureContext]
 */
export async function copyReadonlyValue(
    input,
    messages,
    clipboard = globalThis.navigator?.clipboard,
    documentApi = globalThis.document,
    secureContext = globalThis.isSecureContext,
) {
    const token = input.value.trim();
    if (!token) throw new Error(messages.emptyMessage);
    if (secureContext && clipboard?.writeText) {
        await clipboard.writeText(token);
        return;
    }
    const originalType = input.type;
    const previousFocus = documentApi?.activeElement;
    input.type = "text";
    let copied = false;
    try {
        input.focus();
        input.select();
        copied = documentApi?.execCommand?.("copy") === true;
    } finally {
        input.type = originalType;
        previousFocus?.focus?.();
    }
    if (!copied) throw new Error(messages.manualMessage);
}
