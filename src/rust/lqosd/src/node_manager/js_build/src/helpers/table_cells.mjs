// The two table cells every first-party table shares.
//
// They live in a `.mjs` so a Node test can load a table builder that needs
// them: `helpers/builders.js` imports its siblings extensionlessly, which
// Node's ESM resolver cannot load (`helpers/last_seen.mjs` and
// `safe_dom.mjs` set the same precedent). `builders.js` re-exports both, so
// callers keep importing from one place.

export function theading(text, colspan=0, tooltip="", id="") {
    let th = document.createElement("th");
    th.classList.add("text-center");
    if (id !== "") th.id = id;
    if (colspan > 0) th.colSpan = colspan;

    if (tooltip !== "") {
        th.setAttribute("data-bs-toggle", "tooltip");
        th.setAttribute("data-bs-placement", "top");
        th.setAttribute("data-bs-html", "true");
        th.setAttribute("title", tooltip);
        th.innerHTML = text + " <i class='fas fa-info-circle'></i>";
    } else {
        th.innerHTML = text;
    }

    return th;
}

export function simpleRow(text, redact=false) {
    let td = document.createElement("td");
    if (redact) {
        td.classList.add("redactable");
    }
    td.innerText = text;
    return td;
}
