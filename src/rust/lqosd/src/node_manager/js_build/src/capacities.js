// translatable: false — "?node_id=" "link:" "Accept" "Enter" "Escape" "Error" — URL query/ID prefixes, an HTTP header name, keyboard keys, and the websocket error event, not labels
import {t} from "./i18n/index.js";
import {loadConfig as loadAppConfig, saveConfig} from "./config/config_helper.js";
import {get_ws_client} from "./pubsub/ws";

const state = {
    data: null,
    selected: null,
    search: "",
    source: "all",
    status: "all",
    attention: "all",
    expanded: new Set(),
    loaded: false,
};

let appConfig = null;
const overrideCache = new Map();
const overrideLoading = new Set();
let topologyState = null;
let topologyLoading = false;
let topologyById = new Map();

let byId = new Map();
let children = new Map();
let roots = [];

const KIND_ORDER = {link: 0, site: 1, backhaul: 2, ap: 3, olt: 4, other: 5, group: 6};

function $(id) {
    return document.getElementById(id);
}

function esc(value) {
    return String(value ?? "").replace(/[&<>"']/g, (ch) => ({
        "&": "&amp;",
        "<": "&lt;",
        ">": "&gt;",
        '"': "&quot;",
        "'": "&#39;",
    }[ch]));
}

function fmt(value) {
    if (value === null || value === undefined || !Number.isFinite(Number(value))) return "—";
    const n = Number(value);
    if (n >= 10_000) return `${(n / 1000).toFixed(0)}G`;
    if (n >= 1000) return `${(n / 1000).toFixed(1)}G`;
    return `${Math.round(n)}M`;
}

function fmtPair(down, up) {
    const d = fmt(down);
    const u = fmt(up);
    if (d === "—" && u === "—") return "—";
    return `${d} / ${u}`;
}

function hasRate(node) {
    return node.effective_download_mbps != null || node.effective_upload_mbps != null;
}

function sourceText(token) {
    switch (token) {
        case "operator_override": return t("capacities.source.operator_override");
        case "integration_rate": return t("capacities.source.integration_rate");
        case "integration_default": return t("capacities.source.integration_default");
        case "poller": return t("capacities.source.poller");
        case "attachment": return t("capacities.source.attachment");
        case "inherited": return t("capacities.source.inherited");
        case "dynamic": return t("capacities.source.dynamic");
        case "static": return t("capacities.source.static");
        case "manual": return t("capacities.source.manual");
        default: return t("capacities.source.unknown");
    }
}

function statusText(token) {
    switch (token) {
        case "ok": return t("capacities.status.ok");
        case "down": return t("capacities.status.down");
        case "not_polled": return t("capacities.status.not_polled");
        case "capped": return t("capacities.status.capped");
        case "below_plan": return t("capacities.status.below_plan");
        case "probe_unavailable": return t("capacities.status.probe_unavailable");
        case "unconfirmed": return t("capacities.status.unconfirmed");
        case "observing": return t("capacities.status.observing");
        case "unattached": return t("capacities.status.unattached");
        case "group": return t("capacities.status.group");
        default: return t("capacities.status.unknown");
    }
}

function statusIcon(token) {
    switch (token) {
        case "ok": return "✓";
        case "down": return "✕";
        case "not_polled": return "–";
        case "capped": return "!";
        case "below_plan": return "!";
        case "probe_unavailable": return "!";
        case "unconfirmed": return "!";
        case "observing": return "…";
        case "unattached": return "○";
        case "group": return "▣";
        default: return "?";
    }
}

function kindText(kind) {
    switch (kind) {
        case "site": return t("capacities.kind.site");
        case "ap": return t("capacities.kind.ap");
        case "olt": return t("capacities.kind.olt");
        case "backhaul": return t("capacities.kind.backhaul");
        case "link": return t("capacities.kind.link");
        case "group": return t("capacities.kind.group");
        default: return t("capacities.kind.other");
    }
}

function reasonText(token) {
    switch (token) {
        case "integration_capacity": return t("poller.reason.integration_capacity");
        case "no_management_ip": return t("poller.reason.no_management_ip");
        case "unsupported_model": return t("poller.reason.unsupported_model");
        case "snmpv3_unsupported": return t("poller.reason.snmpv3_unsupported");
        case "polling_off": return t("capacities.reason.polling_off");
        default: return t("poller.reason.unknown", {reason: token || ""});
    }
}

function pollingModeText(token) {
    switch (token) {
        case "off": return t("capacities.mode.off");
        case "monitor": return t("capacities.mode.monitor");
        case "use_poller": return t("capacities.mode.use_poller");
        default: return t("capacities.mode.auto");
    }
}

function attentionText(key) {
    switch (key) {
        case "attention": return t("capacities.attention.attention");
        case "caps": return t("capacities.attention.caps");
        case "measured": return t("capacities.attention.measured");
        case "defaults": return t("capacities.attention.defaults");
        case "polling": return t("capacities.attention.polling");
        case "links": return t("capacities.attention.links");
        case "unattached": return t("capacities.attention.unattached");
        case "nosource": return t("capacities.attention.nosource");
        default: return key;
    }
}

function sourceCell(token) {
    return `<div class="cap-src"><span class="lqos-source-dot ${esc(token)}"></span><span>${esc(sourceText(token))}</span></div>`;
}

function statusCell(node) {
    return `<span class="lqos-status-text ${esc(node.status)}"><i>${statusIcon(node.status)}</i> ${esc(statusText(node.status))}</span>`;
}

function index(data) {
    byId = new Map();
    children = new Map();
    roots = [];
    for (const node of data.nodes || []) byId.set(node.node_id, node);
    for (const node of data.nodes || []) {
        const parent = node.parent_node_id;
        if (parent && byId.has(parent)) {
            if (!children.has(parent)) children.set(parent, []);
            children.get(parent).push(node.node_id);
        } else {
            roots.push(node.node_id);
        }
    }
    const sortIds = (a, b) => {
        const na = byId.get(a);
        const nb = byId.get(b);
        const ka = KIND_ORDER[na?.node_kind] ?? 9;
        const kb = KIND_ORDER[nb?.node_kind] ?? 9;
        if (ka !== kb) return ka - kb;
        if (na?.node_kind === "link" && nb?.node_kind === "link") {
            const sa = na?.link?.effective_selected ? 0 : 1;
            const sb = nb?.link?.effective_selected ? 0 : 1;
            if (sa !== sb) return sa - sb;
        }
        return String(na?.node_name || "").localeCompare(String(nb?.node_name || ""));
    };
    roots.sort(sortIds);
    for (const [parent, ids] of children) {
        ids.sort(sortIds);
        children.set(parent, ids);
    }
}

function pathOf(nodeId) {
    const names = [];
    let current = byId.get(nodeId);
    const seen = new Set();
    while (current && !seen.has(current.node_id)) {
        seen.add(current.node_id);
        names.unshift(current.node_name);
        current = current.parent_node_id ? byId.get(current.parent_node_id) : null;
    }
    return names.join(" / ");
}

function matches(node) {
    if (state.source !== "all" && node.source !== state.source) return false;
    if (state.status !== "all" && node.status !== state.status) return false;
    if (state.attention !== "all") {
        const flags = node.attention || [];
        if (state.attention === "attention") {
            if (flags.length === 0) return false;
        } else if (!flags.includes(state.attention)) {
            return false;
        }
    }
    if (state.search) {
        const attNames = nodeAttachments(node).map((a) => a?.name || "").join(" ");
        const hay = `${node.node_name} ${node.model || ""} ${node.mgmt_ip || ""} ${node.node_id} ${pathOf(node.node_id)} ${attNames}`.toLowerCase();
        if (!hay.includes(state.search.toLowerCase())) return false;
    }
    return true;
}

function nodeAttachments(node) {
    if (!node?.attachments) return [];
    if (Array.isArray(node.attachments)) return node.attachments;
    const list = [];
    if (node.attachments.selected) list.push(node.attachments.selected);
    if (Array.isArray(node.attachments.alternatives)) list.push(...node.attachments.alternatives);
    return list;
}

function visibleSet() {
    const filtering = state.search || state.source !== "all" || state.status !== "all" || state.attention !== "all";
    if (!filtering) return null;
    const visible = new Set();
    for (const node of byId.values()) {
        if (!matches(node)) continue;
        visible.add(node.node_id);
        let parent = node.parent_node_id;
        while (parent && byId.has(parent)) {
            visible.add(parent);
            parent = byId.get(parent).parent_node_id;
        }
    }
    return visible;
}

function rowHtml(nodeId, depth, visible, filtering) {
    const node = byId.get(nodeId);
    if (!node) return "";
    const kids = children.get(nodeId) || [];
    const expanded = filtering ? true : state.expanded.has(nodeId);
    const chev = kids.length
        ? `<button type="button" class="cap-chev" data-toggle="${esc(nodeId)}">${expanded ? "▾" : "▸"}</button>`
        : `<span class="cap-chev leaf">·</span>`;
    const classes = [
        "cap-row",
        node.parent_node_id ? "" : "parent",
        node.node_kind === "link" ? "is-link" : "",
        node.node_kind === "other" ? "is-infra" : "",
        node.node_kind === "group" ? "is-group" : "",
        nodeId === state.selected ? "selected" : "",
        filtering && !matches(node) ? "context" : "",
    ].filter(Boolean).join(" ");
    const circuits = node.node_kind === "link" || node.node_kind === "group"
        ? "—"
        : String(node.circuit_count ?? 0);
    let html = `<tr class="${classes}" data-node="${esc(nodeId)}" tabindex="0">
      <td class="cap-nodecell-cell"><div class="cap-nodecell" style="padding-left:${6 + depth * 14}px">${chev}
        <span class="cap-kind ${esc(node.node_kind)}">${esc(kindText(node.node_kind))}</span>
        <span class="cap-name">${esc(node.node_name)}${node.model ? `<span class="cap-model">${esc(node.model)}</span>` : ""}</span>
      </div></td>
      <td class="cap-num${hasRate(node) ? "" : " dash"}">${esc(fmtPair(node.effective_download_mbps, node.effective_upload_mbps))}</td>
      <td class="cap-num${node.configured_download_mbps == null && node.configured_upload_mbps == null ? " dash" : ""}">${esc(fmtPair(node.configured_download_mbps, node.configured_upload_mbps))}</td>
      <td class="cap-num${node.measured_download_mbps == null && node.measured_upload_mbps == null ? " dash" : ""}">${esc(fmtPair(node.measured_download_mbps, node.measured_upload_mbps))}</td>
      <td>${sourceCell(node.source)}</td>
      <td>${statusCell(node)}</td>
      <td class="cap-num${circuits === "—" ? " dash" : ""}">${circuits}</td>
    </tr>`;
    if (kids.length && expanded) {
        for (const kid of kids) {
            if (visible && !visible.has(kid)) continue;
            html += rowHtml(kid, depth + 1, visible, filtering);
        }
    }
    return html;
}

function renderRows() {
    const visible = visibleSet();
    const filtering = Boolean(visible);
    if (visible && state.selected && !visible.has(state.selected)) {
        const first = [...byId.keys()].find((id) => visible.has(id) && matches(byId.get(id)));
        if (first) state.selected = first;
    }
    const html = roots.filter((id) => !visible || visible.has(id)).map((id) => rowHtml(id, 0, visible, filtering)).join("");
    $("capRows").innerHTML = html;
    if (state.selected) {
        const selectedRow = $("capRows").querySelector(`[data-node="${CSS.escape(state.selected)}"]`);
        if (selectedRow) selectedRow.setAttribute("aria-selected", String(true));
    }
    $("capEmpty").hidden = !(state.data?.available && (state.data.nodes || []).length === 0);
    renderInspector();
}

function parentPathOf(nodeId) {
    const node = byId.get(nodeId);
    if (!node?.parent_node_id) return "";
    return pathOf(node.parent_node_id);
}

function attachmentHtml(attachment, selected) {
    if (!attachment) return "";
    const rate = fmtPair(attachment.download_mbps ?? attachment.capacity_mbps, attachment.upload_mbps ?? attachment.capacity_mbps);
    const cap = attachment.transport_cap_mbps != null ? `${t("capacities.chain.transport_cap")} ${fmt(attachment.transport_cap_mbps)}` : "";
    const metaParts = [
        rate,
        sourceText(attachment.rate_source),
        cap,
        statusText(attachment.health),
    ].filter(Boolean);
    return `<div class="cap-attach${selected ? " selected" : ""}">
      <div class="cap-attach-head">
        <span class="an">${esc(attachment.name)}</span>
        ${selected
            ? `<span class="cap-badge-active">${esc(t("capacities.inspector.selected"))}</span>`
            : `<button type="button" class="cap-textbtn" data-attachment-select="${esc(attachment.attachment_id)}">${esc(t("capacities.inspector.select"))}</button>`}
      </div>
      <div class="am">${esc(metaParts.join(" · "))}</div>
    </div>`;
}

function identityRow(key, value, mono = false) {
    if (value === null || value === undefined || value === "") return "";
    return `<span class="k">${esc(key)}</span><span class="v${mono ? " cap-mono" : ""}">${esc(value)}</span>`;
}

function renderInspector() {
    const node = state.selected ? byId.get(state.selected) : null;
    const box = $("capInspector");
    if (!node) {
        box.innerHTML = "";
        return;
    }
    const isLink = node.node_kind === "link";
    const isGroup = node.node_kind === "group";
    const selectedAttachment = node.attachments?.selected || null;
    const linkAttachmentId = isLink ? attachmentIdFromLinkNode(node) : null;
    const canSelectBackupLink = isLink && linkAttachmentId && node.link && !node.link.effective_selected;
    const crumb = parentPathOf(node.node_id);
    const subDetail = isLink && node.link
        ? `<span class="cap-role">${esc(node.link.role.replaceAll("_", " "))}</span>`
        : (node.model ? esc(node.model) : "");

    let html = `<div class="cap-insp-head">
      ${crumb ? `<div class="cap-crumb">${esc(crumb)}</div>` : ""}
      <div class="cap-insp-title-row">
        <div class="cap-insp-title">${esc(node.node_name)}</div>
        <div class="cap-insp-status">${statusCell(node)}</div>
      </div>
      <div class="cap-insp-sub-row">
        <div class="cap-insp-sub">
          <span class="cap-kind ${esc(node.node_kind)}">${esc(kindText(node.node_kind))}</span>${subDetail ? `<span>${subDetail}</span>` : ""}${isLink && node.link?.effective_selected ? `<span class="cap-badge-active">${esc(t("capacities.inspector.selected"))}</span>` : ""}
        </div>
        ${canSelectBackupLink ? `<button type="button" class="cap-btn primary" data-attachment-select="${esc(linkAttachmentId)}">${esc(t("capacities.inspector.select"))}</button>` : ""}
      </div>
    </div>`;

    const effectivePair = fmtPair(node.effective_download_mbps, node.effective_upload_mbps);
    const configuredPair = fmtPair(node.configured_download_mbps, node.configured_upload_mbps);
    const hasMeasured = node.measured_download_mbps != null || node.measured_upload_mbps != null;
    const capMbps = isLink
        ? node.link?.transport_cap_mbps
        : selectedAttachment?.transport_cap_mbps;
    const rateMeta = [];
    if ((node.configured_download_mbps != null || node.configured_upload_mbps != null) && configuredPair !== effectivePair) {
        rateMeta.push(`<span>${esc(t("capacities.inspector.configured"))} <b>${esc(configuredPair)}</b></span>`);
    }
    if (hasMeasured) {
        rateMeta.push(`<span>${esc(t("capacities.inspector.measured"))} <b>${esc(fmtPair(node.measured_download_mbps, node.measured_upload_mbps))}</b></span>`);
    }
    if (capMbps != null) {
        rateMeta.push(`<span>${esc(t("capacities.chain.transport_cap"))} <b>${esc(fmt(capMbps))}</b></span>`);
    }

    html += `<div class="cap-insp-rate">
      <div class="cap-rate-hero">
        <div>
          <div class="cap-rate-label">${esc(t("capacities.inspector.effective"))}</div>
          <div class="cap-rate-value${hasRate(node) ? "" : " dash"}">${esc(effectivePair)}</div>
        </div>
        <div class="cap-rate-source">${sourceCell(node.source)}</div>
      </div>
      ${rateMeta.length ? `<div class="cap-rate-meta">${rateMeta.join("")}</div>` : ""}
    </div>`;

    const attachments = node.attachments;
    if (attachments && (attachments.selected || (attachments.alternatives || []).length > 0)) {
        html += `<div class="cap-insp-section"><h4>${esc(t("capacities.inspector.attachments"))}</h4>`;
        html += attachmentHtml(attachments.selected, true);
        for (const alternative of attachments.alternatives || []) {
            html += attachmentHtml(alternative, false);
        }
        html += `</div>`;
    }

    const detailRows = [];
    if (isLink && node.link) {
        detailRows.push(identityRow(t("capacities.inspector.child"), node.link.child_name));
        detailRows.push(identityRow(t("capacities.inspector.peer"), node.link.peer_name));
        if (node.link.transport_cap_mbps != null) {
            detailRows.push(identityRow(t("capacities.chain.transport_cap"), fmt(node.link.transport_cap_mbps)));
        }
        detailRows.push(identityRow(t("capacities.inspector.mgmt_ip"), node.mgmt_ip, true));
        detailRows.push(identityRow(t("capacities.inspector.adapter"), node.adapter_id, true));
    } else {
        detailRows.push(identityRow(t("capacities.inspector.manufacturer"), node.manufacturer));
        detailRows.push(identityRow(t("capacities.inspector.model"), node.model));
        detailRows.push(identityRow(t("capacities.inspector.mgmt_ip"), node.mgmt_ip, true));
        detailRows.push(identityRow(t("capacities.inspector.adapter"), node.adapter_id, true));
        detailRows.push(identityRow(t("capacities.inspector.family"), node.family_hint));
        if ((node.circuit_count ?? 0) > 0) detailRows.push(identityRow(t("capacities.inspector.circuits"), node.circuit_count));
        if ((node.child_count ?? 0) > 0) detailRows.push(identityRow(t("capacities.inspector.children"), node.child_count));
    }
    if (node.not_polled_reason) {
        detailRows.push(identityRow(t("capacities.status.not_polled"), reasonText(node.not_polled_reason)));
    }
    const cleanDetails = detailRows.filter(Boolean);
    if (cleanDetails.length > 0) {
        html += `<div class="cap-insp-section"><h4>${esc(t("capacities.inspector.identity"))}</h4><div class="cap-kv">${cleanDetails.join("")}</div></div>`;
    }

    if ((node.attention || []).includes("unattached") || node.status === "unattached") {
        html += `<div class="cap-insp-section"><div class="cap-callout">${esc(t("capacities.inspector.unattached"))}</div></div>`;
    }

    if (isLink) {
        html += renderLinkOverrideSection(node);
    } else if (!isGroup) {
        if (["ap", "olt", "backhaul", "other"].includes(node.node_kind)) {
            html += renderPollingModeSection(node);
        }
        html += renderOverrideSection(node);
    }

    const treeNode = isLink ? node.parent_node_id : (isGroup ? null : node.node_id);
    const attachNode = isLink ? node.parent_node_id : node.node_id;
    html += `<div class="cap-insp-actions">
      ${treeNode ? `<a class="cap-btn" href="tree.html?nodeId=${encodeURIComponent(treeNode)}">${esc(t("capacities.action.open_tree"))}</a>` : ""}
      <a class="cap-btn" href="topology_manager.html${attachNode ? `?node_id=${encodeURIComponent(attachNode)}` : ""}">${esc(t("capacities.action.open_topology"))}</a>
      ${(node.attention || []).includes("unattached") ? `<a class="cap-btn primary" href="topology_manager.html${attachNode ? `?node_id=${encodeURIComponent(attachNode)}` : ""}">${esc(t("capacities.action.attach"))}</a>` : ""}
    </div>`;
    box.innerHTML = html;
    $("capPollingMode")?.addEventListener("change", (event) => setPollingMode(event.target.value));
    $("capOverrideSave")?.addEventListener("click", saveOverride);
    $("capOverrideReset")?.addEventListener("click", clearOverride);
    $("capLinkOverrideSave")?.addEventListener("click", saveLinkOverride);
    $("capLinkOverrideReset")?.addEventListener("click", clearLinkOverride);
    if (isLink) ensureTopologyState();
    else if (!isGroup) ensureOverride(node);
}

function indexTopologyState(data) {
    topologyState = data || null;
    topologyById = new Map();
    for (const entry of data?.nodes || []) {
        topologyById.set(entry.node_id, entry);
    }
}

function ensureTopologyState() {
    if (topologyState !== null || topologyLoading) return Promise.resolve(topologyState);
    topologyLoading = true;
    return sendWsRequest("GetTopologyManagerState", {GetTopologyManagerState: {}}).then((msg) => {
        indexTopologyState(msg?.data || {writable: false, nodes: []});
        topologyLoading = false;
        renderInspector();
        return topologyState;
    }).catch(() => {
        indexTopologyState({writable: false, nodes: []});
        topologyLoading = false;
        renderInspector();
        return topologyState;
    });
}

function attachmentIdFromLinkNode(node) {
    if (!node || node.node_kind !== "link" || !node.parent_node_id) return null;
    const prefix = "link:" + node.parent_node_id + ":";
    if (String(node.node_id || "").startsWith(prefix)) {
        return String(node.node_id).slice(prefix.length) || null;
    }
    return null;
}

function findTopologyAttachment(childNodeId, attachmentId) {
    const meta = childNodeId ? topologyById.get(childNodeId) : null;
    if (!meta || !attachmentId) return null;
    for (const parent of meta.allowed_parents || []) {
        for (const option of parent.attachment_options || []) {
            if (option.attachment_id === attachmentId) {
                return {meta, parent, option};
            }
        }
    }
    return null;
}

function renderLinkOverrideSection(node) {
    const attachmentId = attachmentIdFromLinkNode(node);
    let body;
    if (topologyState === null) {
        body = `<div class="hint">${esc(t("capacities.override.loading"))}</div>`;
    } else {
        const match = findTopologyAttachment(node.parent_node_id, attachmentId);
        if (!topologyState.writable || !match || !match.option.can_override_rate) {
            body = `<div class="hint">${esc(match?.option?.rate_override_disabled_reason || t("capacities.override.read_only"))}</div>`;
        } else {
            const down = match.option.download_bandwidth_mbps ?? node.configured_download_mbps ?? "";
            const up = match.option.upload_bandwidth_mbps ?? node.configured_upload_mbps ?? "";
            body = `<div class="cap-override-grid">
                <label class="hint">${esc(t("capacities.override.download"))}<input id="capLinkOverrideDown" type="number" min="1" step="1" value="${esc(down)}"></label>
                <label class="hint">${esc(t("capacities.override.upload"))}<input id="capLinkOverrideUp" type="number" min="1" step="1" value="${esc(up)}"></label>
              </div>
              <div class="cap-mode-row">
                <button type="button" class="cap-btn" id="capLinkOverrideSave">${esc(t("capacities.override.save"))}</button>
                <button type="button" class="cap-btn" id="capLinkOverrideReset"${match.option.has_rate_override ? "" : " disabled"}>${esc(t("capacities.override.reset"))}</button>
              </div>
              <div class="hint" style="margin-top:6px">${esc(t("capacities.override.help"))}</div>`;
        }
    }
    return `<div class="cap-insp-section"><h4>${esc(t("capacities.override.title"))}</h4>${body}</div>`;
}

async function saveLinkOverride() {
    const node = state.selected ? byId.get(state.selected) : null;
    if (!node || node.node_kind !== "link") return;
    const attachmentId = attachmentIdFromLinkNode(node);
    const match = findTopologyAttachment(node.parent_node_id, attachmentId);
    if (!match) return;
    const down = Number.parseInt(String($("capLinkOverrideDown")?.value ?? ""), 10);
    const up = Number.parseInt(String($("capLinkOverrideUp")?.value ?? ""), 10);
    if (!Number.isFinite(down) || down <= 0 || !Number.isFinite(up) || up <= 0) {
        toast(t("capacities.override.invalid"));
        return;
    }
    try {
        const msg = await sendWsRequest("SetTopologyManagerAttachmentRateOverrideResult", {
            SetTopologyManagerAttachmentRateOverride: {
                update: {
                    child_node_id: match.meta.node_id,
                    parent_node_id: match.parent.parent_node_id,
                    attachment_id: match.option.attachment_id,
                    download_bandwidth_mbps: down,
                    upload_bandwidth_mbps: up,
                },
            },
        });
        if (msg?.data) indexTopologyState(msg.data);
        toast(t("capacities.override.saved"));
        setTimeout(load, 500);
    } catch (err) {
        toast(err?.message || t("capacities.override.save_failed"));
    }
}

async function clearLinkOverride() {
    const node = state.selected ? byId.get(state.selected) : null;
    if (!node || node.node_kind !== "link") return;
    const attachmentId = attachmentIdFromLinkNode(node);
    const match = findTopologyAttachment(node.parent_node_id, attachmentId);
    if (!match) return;
    try {
        const msg = await sendWsRequest("ClearTopologyManagerAttachmentRateOverrideResult", {
            ClearTopologyManagerAttachmentRateOverride: {
                clear: {
                    child_node_id: match.meta.node_id,
                    parent_node_id: match.parent.parent_node_id,
                    attachment_id: match.option.attachment_id,
                },
            },
        });
        if (msg?.data) indexTopologyState(msg.data);
        toast(t("capacities.override.cleared"));
        setTimeout(load, 500);
    } catch (err) {
        toast(err?.message || t("capacities.override.clear_failed"));
    }
}

function renderPollingModeSection(node) {
    const current = node.polling_mode || "auto";
    const options = ["auto", "off", "monitor", "use_poller"].map((mode) =>
        `<option value="${mode}"${mode === current ? " selected" : ""}>${esc(pollingModeText(mode))}</option>`,
    ).join("");
    return `<div class="cap-insp-section"><h4>${esc(t("capacities.mode.title"))}</h4>
      <div class="cap-mode-row">
        <select id="capPollingMode">${options}</select>
      </div>
      <div class="hint" style="margin-top:6px">${esc(t("capacities.mode.help"))}</div>
    </div>`;
}

function renderOverrideSection(node) {
    const data = overrideCache.get(node.node_id);
    let body;
    if (data === undefined) {
        body = `<div class="hint">${esc(t("capacities.override.loading"))}</div>`;
    } else if (!data || data.can_edit === false) {
        body = `<div class="hint">${esc(data?.disabled_reason || t("capacities.override.read_only"))}</div>`;
    } else {
        const down = data.override_download_bandwidth_mbps ?? "";
        const up = data.override_upload_bandwidth_mbps ?? "";
        body = `<div class="cap-override-grid">
            <label class="hint">${esc(t("capacities.override.download"))}<input id="capOverrideDown" type="number" min="0" step="0.1" value="${esc(down)}"></label>
            <label class="hint">${esc(t("capacities.override.upload"))}<input id="capOverrideUp" type="number" min="0" step="0.1" value="${esc(up)}"></label>
          </div>
          <div class="cap-mode-row">
            <button type="button" class="cap-btn" id="capOverrideSave">${esc(t("capacities.override.save"))}</button>
            <button type="button" class="cap-btn" id="capOverrideReset"${data.has_override ? "" : " disabled"}>${esc(t("capacities.override.reset"))}</button>
          </div>
          <div class="hint" style="margin-top:6px">${esc(t("capacities.override.help"))}</div>`;
    }
    return `<div class="cap-insp-section"><h4>${esc(t("capacities.override.title"))}</h4>${body}</div>`;
}

function ensureOverride(node) {
    if (!node || node.node_kind === "link" || node.node_kind === "group") return;
    if (overrideCache.has(node.node_id) || overrideLoading.has(node.node_id)) return;
    overrideLoading.add(node.node_id);
    sendWsRequest("GetNodeRateOverride", {
        GetNodeRateOverride: {query: {node_id: node.node_id, node_name: node.node_name}},
    }).then((msg) => {
        overrideCache.set(node.node_id, msg?.data || {can_edit: false});
        overrideLoading.delete(node.node_id);
        if (state.selected === node.node_id) renderInspector();
    }).catch(() => {
        overrideCache.set(node.node_id, {can_edit: false, disabled_reason: t("capacities.override.load_failed")});
        overrideLoading.delete(node.node_id);
        if (state.selected === node.node_id) renderInspector();
    });
}

function ensureAppConfig() {
    if (appConfig) return Promise.resolve(appConfig);
    return new Promise((resolve, reject) => {
        loadAppConfig(() => {
            appConfig = window.config;
            resolve(appConfig);
        }, reject);
    });
}

async function setPollingMode(mode) {
    const node = state.selected ? byId.get(state.selected) : null;
    if (!node) return;
    try {
        const cfg = await ensureAppConfig();
        cfg.ap_polling = cfg.ap_polling || {};
        cfg.ap_polling.device_polling_mode = cfg.ap_polling.device_polling_mode || {};
        if (mode === "auto") delete cfg.ap_polling.device_polling_mode[node.node_id];
        else cfg.ap_polling.device_polling_mode[node.node_id] = mode;
        saveConfig(() => {
            toast(t("capacities.mode.saved"));
            setTimeout(load, 1200);
        }, (err) => toast(err?.message || t("capacities.mode.save_failed")));
    } catch (_) {
        toast(t("capacities.mode.save_failed"));
    }
}

async function saveOverride() {
    const node = state.selected ? byId.get(state.selected) : null;
    if (!node) return;
    const downRaw = $("capOverrideDown")?.value ?? "";
    const upRaw = $("capOverrideUp")?.value ?? "";
    const down = downRaw === "" ? null : Number.parseFloat(downRaw);
    const up = upRaw === "" ? null : Number.parseFloat(upRaw);
    if ((down !== null && (!Number.isFinite(down) || down < 0))
        || (up !== null && (!Number.isFinite(up) || up < 0))
        || (down === null && up === null)) {
        toast(t("capacities.override.invalid"));
        return;
    }
    try {
        const msg = await sendWsRequest("SetNodeRateOverrideResult", {
            SetNodeRateOverride: {update: {
                node_id: node.node_id,
                node_name: node.node_name,
                download_bandwidth_mbps: down,
                upload_bandwidth_mbps: up,
            }},
        });
        if (!msg?.ok) {
            toast(msg?.message || t("capacities.override.save_failed"));
            return;
        }
        overrideCache.set(node.node_id, msg.data || {});
        toast(t("capacities.override.saved"));
        setTimeout(load, 900);
    } catch (err) {
        toast(err?.message || t("capacities.override.save_failed"));
    }
}

async function clearOverride() {
    const node = state.selected ? byId.get(state.selected) : null;
    if (!node) return;
    try {
        const msg = await sendWsRequest("ClearNodeRateOverrideResult", {
            ClearNodeRateOverride: {query: {node_id: node.node_id, node_name: node.node_name}},
        });
        if (!msg?.ok) {
            toast(msg?.message || t("capacities.override.clear_failed"));
            return;
        }
        overrideCache.set(node.node_id, msg.data || {});
        toast(t("capacities.override.cleared"));
        setTimeout(load, 900);
    } catch (err) {
        toast(err?.message || t("capacities.override.clear_failed"));
    }
}

function sendWsRequest(responseEvent, request) {
    const ws = get_ws_client();
    return new Promise((resolve, reject) => {
        let done = false;
        const responseHandler = (msg) => {
            if (done) return;
            done = true;
            ws.off(responseEvent, responseHandler);
            ws.off("Error", errorHandler);
            resolve(msg);
        };
        const errorHandler = (msg) => {
            if (done) return;
            done = true;
            ws.off(responseEvent, responseHandler);
            ws.off("Error", errorHandler);
            reject(msg);
        };
        ws.on(responseEvent, responseHandler);
        ws.on("Error", errorHandler);
        ws.send(request);
    });
}

function toast(message) {
    const box = $("capToast");
    if (!box) return;
    box.textContent = message;
    box.classList.add("show");
    clearTimeout(window.__capToast);
    window.__capToast = setTimeout(() => box.classList.remove("show"), 2600);
}

function setOptions() {
    const source = $("capSource");
    const status = $("capStatus");
    const attention = $("capAttention");
    source.innerHTML = "";
    status.innerHTML = "";
    attention.innerHTML = "";
    source.add(new Option(t("capacities.filter.source_all"), "all"));
    const tokens = new Set([...byId.values()].map((node) => node.source));
    for (const token of [...tokens].sort()) source.add(new Option(sourceText(token), token));
    status.add(new Option(t("capacities.filter.status_all"), "all"));
    const statuses = new Set([...byId.values()].map((node) => node.status));
    for (const token of [...statuses].sort()) status.add(new Option(statusText(token), token));
    attention.add(new Option(t("capacities.filter.show_all"), "all"));
    const counts = {attention: 0, caps: 0, measured: 0, defaults: 0, polling: 0, links: 0, unattached: 0, nosource: 0};
    for (const node of byId.values()) {
        const flags = node.attention || [];
        if (flags.length > 0) counts.attention += 1;
        for (const flag of flags) if (flag in counts) counts[flag] += 1;
    }
    for (const key of ["attention", "caps", "measured", "defaults", "polling", "links", "unattached", "nosource"]) {
        attention.add(new Option(`${attentionText(key)} (${counts[key]})`, key));
    }
    source.value = [...source.options].some((option) => option.value === state.source) ? state.source : "all";
    status.value = [...status.options].some((option) => option.value === state.status) ? state.status : "all";
    attention.value = [...attention.options].some((option) => option.value === state.attention) ? state.attention : "all";
}

function renderSummary() {
    const data = state.data;
    const summary = data?.summary || {};
    $("capStatAttention").textContent = summary.attention ?? 0;
    $("capStatSites").textContent = summary.sites ?? 0;
    $("capStatNodes").textContent = summary.nodes ?? 0;
    $("capStatLinks").textContent = summary.links ?? 0;
    const polled = summary.pollable > 0 ? `${Math.round((summary.polled / summary.pollable) * 100)}%` : "—";
    $("capStatPolled").textContent = polled;
    $("capStatCircuits").textContent = summary.circuits ?? 0;
    const now = Math.floor(Date.now() / 1000);
    const parts = [];
    if (data?.last_sweep_at) parts.push(t("capacities.time.ago", {count: Math.max(0, Math.floor((now - data.last_sweep_at) / 60))}));
    if (data?.next_sweep_at) parts.push(t("capacities.time.next", {count: Math.max(0, Math.ceil((data.next_sweep_at - now) / 60))}));
    $("capSweep").textContent = parts.join(" · ");
}

function render() {
    if (!state.data) return;
    renderSummary();
    setOptions();
    renderRows();
}

async function load() {
    try {
        const response = await fetch("/local-api/capacities", {
            method: "GET",
            headers: {"Accept": "application/json"},
            credentials: "same-origin",
        });
        if (!response.ok) {
            state.data = {available: false, unavailable_reason: "request_failed", nodes: []};
        } else {
            state.data = await response.json();
        }
    } catch {
        state.data = {available: false, unavailable_reason: "request_failed", nodes: []};
    }
    const unavailable = $("capUnavailable");
    if (!state.data.available) {
        unavailable.style.display = "block";
        unavailable.textContent = t("capacities.unavailable", {reason: state.data.unavailable_reason || "unknown"});
    } else {
        unavailable.style.display = "none";
    }
    index(state.data);
    let shouldScrollToSelection = false;
    if (!state.loaded) {
        state.loaded = true;
        state.expanded = new Set([...byId.keys()].filter((id) => (children.get(id) || []).length > 0));
        const params = new URLSearchParams(window.location.search);
        const paramNodeId = params.get("node_id");
        const paramAttachmentId = params.get("attachment_id");
        const paramQuery = (params.get("q") || "").trim();
        let matched = null;
        if (paramAttachmentId) {
            matched = byId.get(paramAttachmentId)
                || [...byId.values()].find((node) =>
                    node.node_kind === "link" && node.node_id.endsWith(`:${paramAttachmentId}`)
                )
                || [...byId.values()].find((node) =>
                    nodeAttachments(node).some((att) => att?.attachment_id === paramAttachmentId)
                )
                || null;
        }
        if (!matched && paramNodeId && byId.has(paramNodeId)) {
            matched = byId.get(paramNodeId);
        }
        if (!matched && paramQuery) {
            const needle = paramQuery.toLowerCase();
            matched = [...byId.values()].find((node) => (node.node_name || "").toLowerCase() === needle)
                || [...byId.values()].find((node) =>
                    nodeAttachments(node).some((att) => (att?.name || "").toLowerCase() === needle)
                )
                || [...byId.values()].find((node) => (node.node_name || "").toLowerCase().includes(needle))
                || null;
            if (!matched) {
                state.search = paramQuery;
                const searchInput = $("capSearch");
                if (searchInput) searchInput.value = paramQuery;
            }
        }
        if (matched) {
            let parent = matched.parent_node_id;
            while (parent && byId.has(parent)) {
                state.expanded.add(parent);
                parent = byId.get(parent).parent_node_id;
            }
            state.selected = matched.node_id;
            shouldScrollToSelection = true;
        } else {
            const firstSite = roots.find((id) => byId.get(id)?.node_kind === "site");
            state.selected = firstSite || roots[0] || null;
        }
    }
    if (!state.selected || !byId.has(state.selected)) {
        const firstSite = roots.find((id) => byId.get(id)?.node_kind === "site");
        state.selected = firstSite || roots[0] || null;
    }
    render();
    if (shouldScrollToSelection && state.selected) {
        const selectedRow = document.querySelector(`[data-node="${CSS.escape(state.selected)}"]`);
        if (selectedRow && typeof selectedRow.scrollIntoView === "function") {
            selectedRow.scrollIntoView({block: "nearest"});
        }
    }
}

function rowClick(event) {
    const toggle = event.target.closest("[data-toggle]");
    if (toggle) {
        event.stopPropagation();
        const id = toggle.getAttribute("data-toggle");
        if (state.expanded.has(id)) state.expanded.delete(id);
        else state.expanded.add(id);
        renderRows();
        return;
    }
    const row = event.target.closest("[data-node]");
    if (row) {
        state.selected = row.getAttribute("data-node");
        renderRows();
    }
}

async function selectAttachment(event) {
    const link = event.target.closest("[data-attachment-select]");
    if (!link) return;
    event.preventDefault();
    event.stopPropagation();
    const attachmentId = link.getAttribute("data-attachment-select");
    const node = state.selected ? byId.get(state.selected) : null;
    const childNodeId = node?.node_kind === "link" ? node.parent_node_id : state.selected;
    if (!childNodeId || !attachmentId) return;
    await ensureTopologyState();
    const match = findTopologyAttachment(childNodeId, attachmentId);
    if (!topologyState?.writable || !match?.meta?.can_move) {
        toast(t("capacities.override.read_only"));
        return;
    }
    const explicitIds = (match.parent.attachment_options || [])
        .map((option) => option.attachment_id)
        .filter((id) => id && id !== "auto" && id !== attachmentId);
    const existingOrder = (match.meta.override_attachment_preference_ids || [])
        .filter((id) => explicitIds.includes(id));
    const remaining = explicitIds.filter((id) => !existingOrder.includes(id));
    const rankedIds = [attachmentId, ...existingOrder, ...remaining];
    try {
        const msg = await sendWsRequest("SetTopologyManagerOverrideResult", {
            SetTopologyManagerOverride: {
                update: {
                    child_node_id: match.meta.node_id,
                    parent_node_id: match.parent.parent_node_id,
                    mode: "preferred_order",
                    attachment_preference_ids: rankedIds,
                },
            },
        });
        if (msg?.data) indexTopologyState(msg.data);
        toast(t("topology_manager.flash.override_saved"));
        setTimeout(load, 500);
    } catch (err) {
        toast(err?.message || t("topology_manager.error.override_save"));
    }
}

function openHow() {
    $("capHowList").innerHTML = [
        [t("capacities.how.operator"), t("capacities.how.operator_text")],
        [t("capacities.how.integration"), t("capacities.how.integration_text")],
        [t("capacities.how.default"), t("capacities.how.default_text")],
        [t("capacities.how.poller"), t("capacities.how.poller_text")],
        [t("capacities.how.attachment"), t("capacities.how.attachment_text")],
        [t("capacities.how.transport"), t("capacities.how.transport_text")],
        [t("capacities.how.unattached"), t("capacities.how.unattached_text")],
    ].map(([key, value]) => `<span class="k">${esc(key)}</span><span class="v">${esc(value)}</span>`).join("");
    $("capModal").classList.add("open");
}

function closeHow() {
    $("capModal").classList.remove("open");
}

$("capRows").addEventListener("click", rowClick);
$("capRows").addEventListener("keydown", (event) => {
    if (event.key !== "Enter") return;
    if (event.target.closest("[data-toggle]")) return;
    const row = event.target.closest("[data-node]");
    if (!row) return;
    event.preventDefault();
    state.selected = row.getAttribute("data-node");
    renderRows();
});
$("capInspector").addEventListener("click", selectAttachment);
$("capSearch").addEventListener("input", (event) => {
    state.search = event.target.value.trim();
    renderRows();
});
$("capSource").addEventListener("change", (event) => {
    state.source = event.target.value;
    renderRows();
});
$("capStatus").addEventListener("change", (event) => {
    state.status = event.target.value;
    renderRows();
});
$("capAttention").addEventListener("change", (event) => {
    state.attention = event.target.value;
    renderRows();
});
$("capExpand").addEventListener("click", () => {
    state.expanded = new Set([...byId.keys()].filter((id) => (children.get(id) || []).length > 0));
    renderRows();
});
$("capCollapse").addEventListener("click", () => {
    state.expanded.clear();
    renderRows();
});
$("capRefresh").addEventListener("click", load);
$("capHow").addEventListener("click", openHow);
$("capModalClose").addEventListener("click", closeHow);
document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") closeHow();
});

load();
