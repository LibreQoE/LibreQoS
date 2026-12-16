// The config page inventory: every destination the settings rail can reach,
// with its id and href, and the integration product names.
//
// This module imports nothing on purpose. `js_build/config_index.mjs` reads it
// under Node to pair every `static2/config_*.html` page with its rail entry —
// importing `config_helper.js` there would drag in the websocket client and the
// DOM. The rail keeps its own grouping, order, icons and label keys in
// `config_helper.js` (`page_translations_contract.test.mjs` pins those 20 label
// keys there); this list is the one source for *which pages exist*, so a page
// cannot appear in the rail and be missing from the search index, or the reverse.

// Product names stay literal in every locale (see the i18n glossary). The rail
// renders them as children only on an integration page, but the search index
// documents all of them, so they belong to the inventory.
export const INTEGRATION_PAGES = [
    { href: "config_uisp.html", text: "UISP", id: "uisp" },
    { href: "config_splynx.html", text: "Splynx", id: "splynx" },
    { href: "config_visp.html", text: "VISP", id: "visp" },
    { href: "config_netzur.html", text: "Netzur", id: "netzur" },
    { href: "config_ispbox.html", text: "ISPBox", id: "ispbox" },
    { href: "config_powercode.html", text: "Powercode", id: "powercode" },
    { href: "config_sonar.html", text: "Sonar", id: "sonar" },
    { href: "config_wispgate.html", text: "WispGate", id: "wispgate" },
];

// The settings pages proper, in rail order.
const CONFIG_PAGES = [
    { id: "general", href: "config_general.html" },
    { id: "users", href: "config_users.html" },
    { id: "ssl", href: "config_ssl.html" },
    { id: "maintenance", href: "config_maintenance.html" },
    { id: "lts", href: "config_lts.html" },
    { id: "interface", href: "config_interface.html" },
    { id: "dataplane", href: "config_dataplane.html" },
    { id: "iprange", href: "config_iprange.html" },
    { id: "integration", href: "config_integration.html" },
    { id: "libreqos_network", href: "config_libreqos_network.html" },
    { id: "network", href: "config_network.html" },
    { id: "devices", href: "config_devices.html" },
    { id: "dynamic_circuits", href: "config_dynamic_circuits.html" },
    { id: "radius_accounting", href: "config_radius_accounting.html" },
    { id: "integrations", href: "config_integrations.html" },
    { id: "queues", href: "config_queues.html" },
    { id: "tuning", href: "config_tuning.html" },
    { id: "stormguard", href: "config_stormguard.html" },
    { id: "rtt", href: "config_rtt.html" },
    { id: "flows", href: "config_flows.html" },
    { id: "peer_coordination", href: "config_peer_coordination.html" },
];

const PAGES_BY_ID = new Map([...CONFIG_PAGES, ...INTEGRATION_PAGES].map((page) => [page.id, page]));

/**
 * Every config page the rail can reach, vendor pages included.
 * @returns {{id: string, href: string}[]}
 */
export function configMenuPageList() {
    return [...CONFIG_PAGES, ...INTEGRATION_PAGES].map((page) => ({ id: page.id, href: page.href }));
}

/**
 * The href for one rail destination. A page id the inventory does not know is a
 * coding error in the menu, so it fails at render instead of producing a link
 * to nowhere.
 * @param {string} id
 * @returns {string}
 */
export function configMenuPageHref(id) {
    const page = PAGES_BY_ID.get(id);
    if (!page) throw new Error(`config page "${id}" is not in config_menu_data.mjs`);
    return page.href;
}

export function configMenuIntegrationPages() {
    return INTEGRATION_PAGES.map((page) => ({ ...page }));
}

/**
 * The five rail groups and their items, without any translated text.
 *
 * The rail adds its label keys in `config_helper.js` (where the i18n contract
 * pins them) and every item points at the shared page inventory, so the href and
 * the page set cannot drift between the menu and the search index. Vendor
 * children are only part of the structure on an integration page, as before.
 * @param {string} currentPage
 * @returns {{id: string, items: {id: string, href: string, icon: string, text?: string,
 *   sub?: boolean}[]}[]}
 */
export function configMenuStructure(currentPage) {
    const inIntegrations = currentPage === "integrations"
        || INTEGRATION_PAGES.some((page) => page.id === currentPage);
    const integrationItems = [
        {
            id: "integrations",
            href: configMenuPageHref("integrations"),
            icon: "fa-plug",
        },
    ];
    if (inIntegrations) {
        for (const page of INTEGRATION_PAGES) {
            integrationItems.push({ ...page, icon: "fa-link", sub: true });
        }
    }
    const item = (id, icon) => ({ id, href: configMenuPageHref(id), icon });
    return [
        {
            id: "system",
            items: [
                item("general", "fa-server"),
                item("users", "fa-users"),
                item("ssl", "fa-lock"),
                item("maintenance", "fa-clock"),
                item("lts", "fa-chart-line"),
            ],
        },
        {
            id: "network",
            items: [
                item("interface", "fa-link"),
                item("dataplane", "fa-gauge-high"),
                item("iprange", "fa-address-card"),
            ],
        },
        {
            id: "subscribers",
            items: [
                item("integration", "fa-shuffle"),
                item("libreqos_network", "fa-sitemap"),
                item("network", "fa-map"),
                item("devices", "fa-table"),
                item("dynamic_circuits", "fa-layer-group"),
                item("radius_accounting", "fa-satellite-dish"),
            ],
        },
        {
            id: "integrations",
            items: integrationItems,
        },
        {
            id: "shaping",
            items: [
                item("queues", "fa-bars-staggered"),
                item("tuning", "fa-sliders"),
                // StormGuard is a product name, not catalog text.
                { ...item("stormguard", "fa-bolt"), text: "StormGuard" },
                item("rtt", "fa-stopwatch"),
                item("flows", "fa-diagram-next"),
                item("peer_coordination", "fa-network-wired"),
            ],
        },
    ];
}
