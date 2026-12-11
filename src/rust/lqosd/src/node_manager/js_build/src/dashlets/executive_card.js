// The Executive Summary metric card: an icon, a small label and one value on a
// `executive-card`. `executive_snapshot.js` and the DNS status dashlet both
// render this shape on the same tab, so the frame is built once here instead of
// once per dashlet (`REV-D1`).

/** The house "no value" glyph: absent data, never a measured zero. */
export const NO_VALUE = "—";

/**
 * Build one metric card as DOM, keeping the live value element the caller
 * updates. Without a starting value the card shows the house "no value" glyph
 * until a message arrives.
 *
 * `valueHtml` is the starting value as markup, for a caller that renders a
 * badge instead of plain text (`executive_snapshot.js`): its value has to exist
 * before `col.outerHTML` is taken, so it is passed in here rather than written
 * into a discarded live element.
 *
 * @param {string} label The card's label text (already translated).
 * @param {string} icon The FontAwesome icon name, e.g. `fa-clock`.
 * @param {string} accent The Bootstrap text class for the icon.
 * @param {string|null} valueHtml Starting value markup, or `null` for the glyph.
 * @returns {{col: HTMLElement, valueEl: HTMLElement}}
 */
export function metricCard(label, icon, accent, valueHtml = null) {
    const col = document.createElement("div");
    col.classList.add("col");

    const card = document.createElement("div");
    card.classList.add("executive-card", "h-100");

    const row = document.createElement("div");
    row.classList.add("d-flex", "align-items-center", "gap-3");

    const iconEl = document.createElement("span");
    iconEl.classList.add("exec-icon", accent);
    iconEl.innerHTML = `<i class="fas ${icon}"></i>`;

    const valueEl = document.createElement("div");
    valueEl.classList.add("exec-metric-value", "text-secondary");
    valueEl.textContent = NO_VALUE;
    if (valueHtml !== null) {
        valueEl.innerHTML = valueHtml;
    }

    const body = document.createElement("div");
    const labelEl = document.createElement("div");
    labelEl.classList.add("text-secondary", "small");
    labelEl.textContent = label;
    body.appendChild(labelEl);
    body.appendChild(valueEl);

    row.appendChild(iconEl);
    row.appendChild(body);
    card.appendChild(row);
    col.appendChild(card);

    return {col, valueEl};
}
