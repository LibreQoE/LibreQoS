import {fillTopologyLockBanner, renderConfigMenu} from "./config/config_helper";
import {t} from "./i18n/index.js";

// lqos-74t.207.5 (C4): the libreqos_network.json editor. The file is the source
// of truth; the server validates it with the ingest reader, refuses a stale
// revision (409) and applies it. Editing is live only when the topology source
// is "LibreQoS network" (then the ShapedDevices/network.json editors are locked).

// translatable: false — "vxlan+ip", "vxlan+vlan", "vxlan", "vlan", "mpls" and "ip" are format tokens
const MODES = ["vxlan+ip", "ip", "vxlan", "vxlan+vlan", "vlan", "mpls"];
const EMPTY_DOC = {schema_version: 2, match: {mode: "vxlan+ip"}, topology: [], circuits: []};
const API = "/local-api/libreqos-network";

let doc = structuredClone(EMPTY_DOC);
let revision = null;
let editable = false;
let editingIndex = null;

function escapeHtml(value) {
    return String(value ?? "")
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;")
        .replace(/'/g, "&#039;");
}

function banner(kind, text) {
    const el = document.getElementById("lqnBanner");
    if (!el) return;
    el.innerHTML = text ? `<div class="alert alert-${kind} py-2">${escapeHtml(text)}</div>` : "";
}

function mode() {
    return doc?.match?.mode || "ip";
}

function sites() {
    return Array.isArray(doc.topology) ? doc.topology : [];
}

function circuits() {
    return Array.isArray(doc.circuits) ? doc.circuits : [];
}

function matchSummary(match) {
    const m = match || {};
    const parts = [];
    if (m.vni !== undefined) parts.push(t("config.libreqos_network.vni_value", {vni: m.vni}));
    if (m.vlan !== undefined) parts.push(t("config.libreqos_network.vlan_value", {vlan: m.vlan}));
    if (m.label !== undefined) parts.push(t("config.libreqos_network.label_value", {label: m.label}));
    (m.prefixes || []).forEach((prefix) => parts.push(`<code>${escapeHtml(prefix)}</code>`));
    return parts.join(" ");
}

function render() {
    const modeSelect = document.getElementById("lqnMode");
    if (modeSelect) {
        modeSelect.innerHTML = MODES.map((m) => `<option value="${m}"${m === mode() ? " selected" : ""}>${m}</option>`).join("");
        modeSelect.disabled = !editable;
    }
    const query = (document.getElementById("lqnSearch")?.value || "").trim().toLowerCase();
    const siteName = (id) => sites().find((s) => s.id === id)?.name || id;
    const rows = circuits()
        .map((circuit, index) => ({circuit, index}))
        .filter(({circuit}) => !query || JSON.stringify(circuit).toLowerCase().includes(query));
    const body = document.getElementById("lqnCircuits");
    if (body) {
        body.innerHTML = rows.length === 0
            ? `<tr><td colspan="6" class="text-secondary">${escapeHtml(t("config.libreqos_network.no_circuits"))}</td></tr>`
            : rows.map(({circuit, index}) => {
                const plan = circuit.plan || {};
                const actions = editable
                    ? `<button type="button" class="btn btn-sm btn-link lqn-edit" data-index="${index}">${escapeHtml(t("config.libreqos_network.edit"))}</button>
                       <button type="button" class="btn btn-sm btn-link text-danger lqn-delete" data-index="${index}">${escapeHtml(t("config.libreqos_network.delete"))}</button>`
                    : "";
                return `<tr>
                    <td><code>${escapeHtml(circuit.id)}</code></td>
                    <td>${escapeHtml(circuit.display_name || "")}</td>
                    <td>${escapeHtml(siteName(circuit.parent))}</td>
                    <td>${escapeHtml(t("config.libreqos_network.plan_value", {down: plan.ceil_down_mbps ?? "?", up: plan.ceil_up_mbps ?? "?"}))}</td>
                    <td>${matchSummary(circuit.match)}</td>
                    <td class="text-end">${actions}</td>
                </tr>`;
            }).join("");
    }
    const siteBody = document.getElementById("lqnSites");
    if (siteBody) {
        siteBody.innerHTML = sites().map((site, index) => {
            const count = circuits().filter((c) => c.parent === site.id).length;
            const remove = editable && count === 0
                ? `<button type="button" class="btn btn-sm btn-link text-danger lqn-delete-site" data-index="${index}">${escapeHtml(t("config.libreqos_network.delete"))}</button>`
                : "";
            return `<tr><td><code>${escapeHtml(site.id)}</code></td><td>${escapeHtml(site.name)}</td><td>${count}</td><td class="text-end">${remove}</td></tr>`;
        }).join("");
    }
    const raw = document.getElementById("lqnRaw");
    if (raw && document.activeElement !== raw) raw.value = JSON.stringify(doc, null, 2);
    ["lqnSave", "lqnAddCircuit", "lqnAddSite", "lqnApplyRaw"].forEach((id) => {
        const el = document.getElementById(id);
        if (el) el.disabled = !editable;
    });
    if (raw) raw.readOnly = !editable;
    body?.querySelectorAll(".lqn-edit").forEach((b) => b.addEventListener("click", () => openForm(Number(b.dataset.index))));
    body?.querySelectorAll(".lqn-delete").forEach((b) => b.addEventListener("click", () => {
        if (!confirm(t("config.libreqos_network.confirm_delete"))) return;
        doc.circuits.splice(Number(b.dataset.index), 1);
        render();
    }));
    siteBody?.querySelectorAll(".lqn-delete-site").forEach((b) => b.addEventListener("click", () => {
        doc.topology.splice(Number(b.dataset.index), 1);
        render();
    }));
}

function field(id, label, value, type = "text") {
    return `<div class="col-md-3"><label class="form-label small mb-0" for="${id}">${escapeHtml(label)}</label>
        <input class="form-control form-control-sm" id="${id}" type="${type}" value="${escapeHtml(value ?? "")}"></div>`;
}

function openForm(index) {
    editingIndex = index;
    const circuit = index === null ? {plan: {}, match: {}} : circuits()[index];
    const plan = circuit.plan || {};
    const match = circuit.match || {};
    const m = mode();
    const siteOptions = sites().map((s) => `<option value="${escapeHtml(s.id)}"${s.id === circuit.parent ? " selected" : ""}>${escapeHtml(s.name)}</option>`).join("");
    const form = document.getElementById("lqnCircuitForm");
    if (!form) return;
    form.innerHTML = `<div class="row g-2">
        ${field("lqnFId", t("config.libreqos_network.col_id"), circuit.id)}
        ${field("lqnFName", t("config.libreqos_network.col_name"), circuit.display_name)}
        <div class="col-md-3"><label class="form-label small mb-0" for="lqnFParent">${escapeHtml(t("config.libreqos_network.col_site"))}</label>
            <select class="form-select form-select-sm" id="lqnFParent">${siteOptions}</select></div>
        <div class="col-md-3"></div>
        ${field("lqnFCd", t("config.libreqos_network.commit_down"), plan.commit_down_mbps, "number")}
        ${field("lqnFCu", t("config.libreqos_network.commit_up"), plan.commit_up_mbps, "number")}
        ${field("lqnFMd", t("config.libreqos_network.ceil_down"), plan.ceil_down_mbps, "number")}
        ${field("lqnFMu", t("config.libreqos_network.ceil_up"), plan.ceil_up_mbps, "number")}
        ${m.startsWith("vxlan") ? field("lqnFVni", t("config.libreqos_network.vni"), match.vni, "number") : ""}
        ${m === "vxlan+vlan" || m === "vlan" ? field("lqnFVlan", t("config.libreqos_network.vlan"), match.vlan, "number") : ""}
        ${m === "mpls" ? field("lqnFLabel", t("config.libreqos_network.label"), match.label, "number") : ""}
        ${m === "ip" || m === "vxlan+ip" ? `<div class="col-md-6"><label class="form-label small mb-0" for="lqnFPrefixes">${escapeHtml(t("config.libreqos_network.prefixes"))}</label>
            <input class="form-control form-control-sm" id="lqnFPrefixes" value="${escapeHtml((match.prefixes || []).join(", "))}"></div>` : ""}
    </div>
    <div class="mt-2 d-flex gap-2">
        <button type="button" class="btn btn-sm btn-primary" id="lqnFOk">${escapeHtml(t("config.libreqos_network.form_apply"))}</button>
        <button type="button" class="btn btn-sm btn-outline-secondary" id="lqnFCancel">${escapeHtml(t("config.libreqos_network.form_cancel"))}</button>
    </div>`;
    form.classList.remove("d-none");
    document.getElementById("lqnFCancel")?.addEventListener("click", () => form.classList.add("d-none"));
    document.getElementById("lqnFOk")?.addEventListener("click", () => {
        const value = (id) => document.getElementById(id)?.value?.trim() ?? "";
        const number = (id) => (value(id) === "" ? undefined : Number(value(id)));
        const next = {
            ...(editingIndex === null ? {} : circuits()[editingIndex]),
            id: value("lqnFId"),
            parent: value("lqnFParent"),
            plan: {
                commit_down_mbps: number("lqnFCd") ?? 0,
                commit_up_mbps: number("lqnFCu") ?? 0,
                ceil_down_mbps: number("lqnFMd") ?? 0,
                ceil_up_mbps: number("lqnFMu") ?? 0,
            },
            match: {},
        };
        const name = value("lqnFName");
        if (name) next.display_name = name; else delete next.display_name;
        if (number("lqnFVni") !== undefined) next.match.vni = number("lqnFVni");
        if (number("lqnFVlan") !== undefined) next.match.vlan = number("lqnFVlan");
        if (number("lqnFLabel") !== undefined) next.match.label = number("lqnFLabel");
        const prefixes = value("lqnFPrefixes").split(/[\s,]+/).filter(Boolean);
        if (prefixes.length) next.match.prefixes = prefixes;
        if (!Array.isArray(doc.circuits)) doc.circuits = [];
        if (editingIndex === null) doc.circuits.push(next); else doc.circuits[editingIndex] = next;
        form.classList.add("d-none");
        render();
    });
}

function showStatus(status) {
    if (!status) return;
    if (status.state === "rejected" && status.last_reject_reason) {
        banner("danger", t("config.libreqos_network.status_rejected", {reason: status.last_reject_reason}));
    } else if (status.state === "accepted") {
        banner("success", t("config.libreqos_network.status_accepted"));
    }
}

function load() {
    fetch(API, {credentials: "same-origin"})
        .then((r) => (r.ok ? r.json() : Promise.reject(new Error(String(r.status)))))
        .then((view) => {
            revision = view.revision ?? null;
            editable = !!view.editable;
            try {
                doc = view.content ? JSON.parse(view.content) : structuredClone(EMPTY_DOC);
            } catch (_) {
                doc = structuredClone(EMPTY_DOC);
                banner("warning", t("config.libreqos_network.unparseable"));
            }
            render();
            if (view.lock_reason) {
                banner("info", view.lock_reason);
                // translatable: false — "#lqnBanner .alert" is a DOM selector, not a label
                const alertEl = document.querySelector("#lqnBanner .alert");
                fillTopologyLockBanner(alertEl, view.lock_reason, [{
                    href: "config_integration.html",
                    text: t("config.common.topology_source.change_source"),
                }]);
            } else {
                showStatus(view.status);
            }
        })
        .catch(() => banner("danger", t("config.libreqos_network.load_failed")));
}

function save() {
    const button = document.getElementById("lqnSave");
    if (button) button.disabled = true;
    fetch(API, {
        method: "POST",
        credentials: "same-origin",
        headers: {"Content-Type": "application/json"},
        body: JSON.stringify({content: JSON.stringify(doc, null, 2), base_revision: revision}),
    })
        .then(async (r) => ({status: r.status, body: await r.json().catch(() => ({}))}))
        .then(({status, body}) => {
            if (status === 200) {
                revision = body.revision ?? revision;
                banner(body.ok ? "success" : "danger", body.message || "");
            } else {
                const where = body.error_path ? `${body.error_path}: ` : "";
                banner(status === 409 ? "warning" : "danger", `${where}${body.message || status}`);
            }
        })
        .catch(() => banner("danger", t("config.libreqos_network.save_failed")))
        .finally(() => {
            if (button) button.disabled = !editable;
        });
}

renderConfigMenu("libreqos_network");
document.getElementById("lqnReload")?.addEventListener("click", load);
document.getElementById("lqnSave")?.addEventListener("click", save);
document.getElementById("lqnSearch")?.addEventListener("input", render);
document.getElementById("lqnMode")?.addEventListener("change", (event) => {
    doc.match = {...(doc.match || {}), mode: event.target.value};
    render();
});
document.getElementById("lqnAddCircuit")?.addEventListener("click", () => openForm(null));
document.getElementById("lqnAddSite")?.addEventListener("click", () => {
    const id = document.getElementById("lqnSiteId")?.value?.trim();
    const name = document.getElementById("lqnSiteName")?.value?.trim() || id;
    if (!id) return;
    if (!Array.isArray(doc.topology)) doc.topology = [];
    // translatable: false — "site" is the format's node-type token
    doc.topology.push({id, type: "site", name});
    render();
});
document.getElementById("lqnApplyRaw")?.addEventListener("click", () => {
    try {
        doc = JSON.parse(document.getElementById("lqnRaw")?.value || "{}");
        render();
        banner("info", t("config.libreqos_network.raw_applied"));
    } catch (error) {
        banner("danger", t("config.libreqos_network.raw_invalid", {detail: error.message}));
    }
});
load();
