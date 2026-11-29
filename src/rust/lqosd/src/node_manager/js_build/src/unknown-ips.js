import {clearDiv, formatLastSeen, simpleRow} from "./helpers/builders";
import {t} from "./i18n/index.js";
import {scaleNumber} from "./lq_js_common/helpers/scaling";
import {get_ws_client} from "./pubsub/ws";
import {pageSlice} from "./ui/pagination.mjs";
import {ariaSortFor, nextSortDirection, sortRows} from "./ui/sort.mjs";

const wsClient = get_ws_client();
let rows = [];
let pageSize = 100;
let page = 0;
let sortKey = null;
let sortDirection = "asc";
const listenOnce = (eventName, handler) => {
   const wrapped = (msg) => {
      wsClient.off(eventName, wrapped);
      handler(msg);
   };
   wsClient.on(eventName, wrapped);
};

function downloadCsv() {
   listenOnce("UnknownIpsCsv", (msg) => {
      const csv = msg && msg.csv ? msg.csv : "";
      if (!csv) {
         // translatable: false — "Empty unknown IP CSV payload" is a developer console warning, never rendered
         console.warn("Empty unknown IP CSV payload");
         return;
      }
      // translatable: false — "text/csv;charset=utf-8" is the blob's MIME type, not UI text
      const blob = new Blob([csv], { type: "text/csv;charset=utf-8" });
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = "unknown_ips.csv";
      document.body.appendChild(link);
      link.click();
      link.remove();
      URL.revokeObjectURL(url);
   });
   wsClient.send({ UnknownIpsCsv: {} });
}

function columnValues(row) {
   return {
      ip: row.ip,
      last_seen: row.last_seen_nanos,
      down: row.total_bytes?.down,
      up: row.total_bytes?.up,
   };
}

function sortedRows() {
   if (!sortKey) return rows;
   return sortRows(rows, sortKey, sortDirection, (row) => columnValues(row)[sortKey]);
}

function headerCell(label, key, options = {}) {
   const th = document.createElement("th");
   th.scope = "col";
   if (options.rowSpan) th.rowSpan = options.rowSpan;
   if (options.colSpan) th.colSpan = options.colSpan;
   if (options.textCenter) th.classList.add("text-center");
   if (!key) {
      th.textContent = label;
      return th;
   }
   const button = document.createElement("button");
   button.type = "button";
   button.className = "lqos-sort-button";
   button.textContent = label;
   const arrow = document.createElement("span");
   arrow.className = "lqos-sort-arrow";
   arrow.setAttribute("aria-hidden", "true");
   arrow.textContent = "↕";
   button.appendChild(document.createTextNode(" "));
   button.appendChild(arrow);
   button.addEventListener("click", () => {
      sortDirection = nextSortDirection(sortDirection, sortKey, key);
      sortKey = key;
      page = 0;
      render();
   });
   const aria = ariaSortFor(sortKey, sortDirection, key);
   if (aria) th.setAttribute("aria-sort", aria);
   th.appendChild(button);
   return th;
}

function render() {
   const target = document.getElementById("unknown");
   if (!target) return;
   clearDiv(target);

   const pager = document.getElementById("unknownPager");
   const prev = document.getElementById("unknownPrev");
   const next = document.getElementById("unknownNext");

   const view = pageSlice(sortedRows(), pageSize, page);
   page = view.page;

   if (rows.length === 0) {
      const p = document.createElement("p");
      p.classList.add("text-muted");
      p.textContent = t("unknown_ips.empty");
      target.appendChild(p);
   } else {
      const tableWrap = document.createElement("div");
      tableWrap.classList.add("lqos-table-wrap");
      const table = document.createElement("table");
      table.classList.add("lqos-table", "lqos-table-dense");

      const colgroup = document.createElement("colgroup");
      ["38%", "22%", "20%", "20%"].forEach((width) => {
         const col = document.createElement("col");
         col.style.width = width;
         colgroup.appendChild(col);
      });
      table.appendChild(colgroup);

      const thead = document.createElement("thead");
      const headRow = document.createElement("tr");
      headRow.appendChild(headerCell(t("unknown_ips.ip_address"), "ip", {rowSpan: 2}));
      headRow.appendChild(headerCell(t("common.table.last_seen"), "last_seen", {rowSpan: 2}));
      headRow.appendChild(headerCell(t("unknown_ips.total_bytes"), null, {colSpan: 2, textCenter: true}));
      thead.appendChild(headRow);
      const byteRow = document.createElement("tr");
      byteRow.appendChild(headerCell(t("common.table.download"), "down"));
      byteRow.appendChild(headerCell(t("common.table.upload"), "up"));
      thead.appendChild(byteRow);
      table.appendChild(thead);

      const tbody = document.createElement("tbody");
      view.rows.forEach((row) => {
         const tr = document.createElement("tr");
         tr.appendChild(simpleRow(row.ip, true));
         tr.appendChild(simpleRow(formatLastSeen(row.last_seen_nanos)));
         tr.appendChild(simpleRow(scaleNumber(row.total_bytes.down)));
         tr.appendChild(simpleRow(scaleNumber(row.total_bytes.up)));
         tbody.appendChild(tr);
      });
      table.appendChild(tbody);
      tableWrap.appendChild(table);
      target.appendChild(tableWrap);
   }

   if (pager) {
      pager.textContent = rows.length === 0
         ? t("common.page.position", {page: 1, pages: 1})
         : t("common.table.showing_page", {
            start: view.start,
            end: view.end,
            total: view.total,
            page: view.page + 1,
            pages: view.pages,
         });
   }
   if (prev) prev.disabled = view.page <= 0;
   if (next) next.disabled = view.page >= view.pages - 1;
}

function loadUnknownIps() {
   listenOnce("UnknownIps", (msg) => {
      rows = msg && Array.isArray(msg.data) ? msg.data : [];
      page = 0;
      render();
   });
   wsClient.send({ UnknownIps: {} });
}

let button = document.getElementById("btnCsv");
if (button) {
   button.onclick = () => {
      downloadCsv();
   };
}

let clearButton = document.getElementById("btnClear");
if (clearButton) {
   clearButton.onclick = () => {
      listenOnce("UnknownIpsCleared", () => {
         loadUnknownIps();
      });
      wsClient.send({ UnknownIpsClear: {} });
   };
}

const pageSizeSelect = document.getElementById("unknownPageSize");
if (pageSizeSelect) {
   pageSizeSelect.value = String(pageSize);
   pageSizeSelect.addEventListener("change", () => {
      const nextSize = parseInt(pageSizeSelect.value, 10);
      pageSize = Number.isFinite(nextSize) && nextSize > 0 ? nextSize : 100;
      page = 0;
      render();
   });
}

document.getElementById("unknownPrev")?.addEventListener("click", () => {
   page = Math.max(0, page - 1);
   render();
});
document.getElementById("unknownNext")?.addEventListener("click", () => {
   page += 1;
   render();
});

loadUnknownIps();
