use crate::lts2_sys::control_channel::ControlChannelCommand;
use crate::node_manager::local_api::api_key_auth;
use crate::node_manager::local_api::local_api;
use crate::node_manager::security_headers::apply_api_docs_security_headers;
use crate::node_manager::shaper_queries_actor::{ShaperQueryCommand, shaper_queries_actor};
use crate::node_manager::{
    auth,
    static_pages::{asset_fallback, static_routes, vendor_service},
    ws::websocket_router,
};
use crate::system_stats::SystemStats;
use anyhow::{Result, bail};
use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use lqos_bus::BusRequest;
use lqos_config::load_config;
use lqos_probe::ProbeClient;
use std::path::Path;
use tokio::net::TcpListener;
use tokio::sync::mpsc::Sender;
use tower_http::services::ServeFile;
use tracing::warn;

/// The WebUI listen address when `webserver_listen` is absent or blank.
///
/// beta20.8 (driver ruling 2026-11-14): this is the **direct plaintext WebUI
/// listener**, restored to all interfaces so an existing beta9 install with no
/// `webserver_listen` keeps working after upgrade (the pre-Nov-11 upgrade
/// behaviour). The exposure is driver-accepted ("installers know not to use
/// publicly routed IPs"); the auth/setup gates are unchanged.
///
/// IPv6 narrowing (recorded): the pre-Nov-11 default was the dual-stack
/// `:::9123`; `0.0.0.0:9123` is **IPv4-only**. An IPv6-only host must set
/// `webserver_listen = "[::]:9123"` (or `[::1]:9123` for loopback). This is
/// NOT byte-identical to the old default.
///
/// The TLS-terminating Caddy proxy is separate and always loopback
/// (`lqos_setup::ssl::{RUNTIME_SECURE_LISTEN,
/// WEB_UPSTREAM}` = `127.0.0.1:9123`), so an SSL-enabled install does not
/// expose this listener.
pub(crate) const DEFAULT_WEBSERVER_LISTEN: &str = "0.0.0.0:9123";

/// Resolve the listener: the operator's configured bind, or the default.
/// An empty/blank value is treated as unset. An explicit value wins verbatim
/// (loopback `127.0.0.1:9123` and IPv6 `[::]:9123` included).
fn resolved_webserver_listen(configured: Option<&str>) -> String {
    configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_WEBSERVER_LISTEN.to_string())
}

/// True when `webserver_listen` is absent/blank (the default bind applies).
fn webserver_listen_is_default(configured: Option<&str>) -> bool {
    configured
        .map(str::trim)
        .map(|value| value.is_empty())
        .unwrap_or(true)
}

/// Launches the Axum webserver to take over node manager duties.
/// This is designed to be run as an independent Tokio future,
/// with tokio::spawn unless you want it to block execution.
pub async fn spawn_webserver(
    bus_tx: Sender<(tokio::sync::oneshot::Sender<lqos_bus::BusReply>, BusRequest)>,
    system_usage_tx: crossbeam_channel::Sender<tokio::sync::oneshot::Sender<SystemStats>>,
    control_tx: tokio::sync::mpsc::Sender<ControlChannelCommand>,
    probe_client: ProbeClient,
) -> Result<()> {
    // Check that static content is available and set up the path.
    // 3b (rev 857): the webserver serves the RUNTIME directory
    // `<lqos_directory>/bin/static2` — NOT the source `node_manager/static2`.
    // A code change to the JS/HTML must be built (`js_build/esbuild.sh`) and
    // COPIED into the served directory at the binary swap, or the old bundles
    // are served regardless of the tree.
    let config = load_config()?;
    let static_path = Path::new(&config.lqos_directory)
        .join("bin")
        .join("static2");

    if !static_path.exists() {
        bail!("Static path not found for webserver (bin/static2/");
    }

    // Security card 1ad21622a §3.1: mint the one-time setup code at
    // startup/reset ONLY while unconfigured (never on the request path).
    super::auth::ensure_first_run_setup_code();

    // Listen for net connections. Unset => loopback (the bind is the network
    // control; never a wildcard default).
    let listen_address = resolved_webserver_listen(config.webserver_listen.as_deref());
    let listener = TcpListener::bind(&listen_address).await?;

    // Setup shaper queries
    let shaper_tx = shaper_queries_actor(control_tx.clone()).await;

    // The embedded v2 API (/api/v3) and the MCP mount: same listener. The API
    // state is the daemon's own handles — neither mount starts a sampler,
    // watcher or topology detector of its own.
    //
    // The MCP authorization server is built from `[mcp_oauth]`. An absent section
    // mounts no OAuth routes at all and leaves the MCP mount key-only. Its tokens
    // live in process memory, which is also why a restart requires a client to
    // authorize again.
    let mcp = McpMount {
        api_state: api_state(),
        oauth: crate::node_manager::mcp_oauth::McpOAuth::from_config(config.as_ref()),
    };

    // Construct the router from parts
    let router = build_router(
        &static_path,
        bus_tx,
        system_usage_tx,
        control_tx,
        probe_client,
        shaper_tx,
        mcp,
    )?;

    // Name the bound address AND its source: an operator upgrading from beta9
    // must be able to see the restored wildcard default in the startup log.
    let listen_source = if webserver_listen_is_default(config.webserver_listen.as_deref()) {
        "default: webserver_listen absent/blank"
    } else {
        "configured via webserver_listen"
    };
    warn!("Webserver listening on: [{listen_address}] ({listen_source})");
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// The two handles the API and MCP surfaces are mounted with.
///
/// They travel together because they are one wiring decision: the MCP tools read
/// the same [`lqos_api::api::ApiState`] the `/api/v3` routes do, and the MCP
/// mount's bearer check is the OAuth authorization server built alongside it.
struct McpMount {
    api_state: std::sync::Arc<lqos_api::api::ApiState>,
    oauth: crate::node_manager::mcp_oauth::McpOAuth,
}

/// The mount's state, built from the daemon's own inputs.
///
/// The API crate keeps router construction side-effect free and owns no
/// process-wide input. The daemon already has all five: the shaping-CPU
/// topology (detected once in `main`), the 1 Hz system-stats sampler (started
/// in `main`), the shaped-devices catalog the circuit directory comes from, the
/// AP-polling snapshot the Poller page reads, and the inventory `/identify`
/// ranks. This is the single place they are handed over, so the wiring is
/// testable as a unit instead of five lines a reader has to trust.
fn api_state() -> std::sync::Arc<lqos_api::api::ApiState> {
    lqos_api::api::ApiState::new(
        crate::node_manager::local_api::cpu_workers::topology_cell(),
        system_usage_snapshot,
        circuit_name_directory,
        crate::node_manager::local_api::ap_polling::snapshot_section,
        identify_inventory,
        crate::node_manager::local_api::coverage::coverage_readers(),
    )
}

/// The daemon's 1 Hz CPU/RAM sampler, in the mount's snapshot shape.
fn system_usage_snapshot() -> lqos_api::api::SystemUsageSnapshot {
    use std::sync::atomic::Ordering;

    let cpu = crate::system_stats::cpu_usage_snapshot();
    lqos_api::api::SystemUsageSnapshot {
        cpu_usage: cpu.cpu_usage,
        cpu_ids: cpu.cpu_ids,
        num_cpus: cpu.num_cpus,
        ram_used: crate::system_stats::RAM_USED.load(Ordering::Relaxed),
        total_ram: crate::system_stats::TOTAL_RAM.load(Ordering::Relaxed),
    }
}

/// `circuit_id -> circuit_name`, from the same catalog the daemon shapes from.
fn circuit_name_directory() -> std::collections::HashMap<String, String> {
    use std::collections::HashMap;

    let catalog = lqos_network_devices::shaped_devices_catalog();
    let mut names: HashMap<String, String> = HashMap::new();
    for device in catalog.iter_devices() {
        names
            .entry(device.circuit_id.clone())
            .or_insert_with(|| device.circuit_name.clone());
    }
    names
}

/// The two artifacts `/identify` searches: the shaped-device catalog the
/// dataplane shapes from, and the logical sites and APs of the operator view.
///
/// Both are read from what the daemon already publishes, so the mount ranks the
/// operator's own catalog instead of building a second one. A boot that has
/// published neither answers an honest empty inventory — an empty catalog and no
/// sites — while an unreadable operator view is an error the caller reports,
/// never a fabricated empty answer.
fn identify_inventory() -> Result<lqos_api::api::IdentifyInventory, String> {
    let config = lqos_config::load_config()
        .map_err(|err| format!("unable to load /etc/lqos.conf: {err}"))?;
    let view = lqos_config::TopologyOperatorViewFile::load(config.as_ref())
        .map_err(|err| format!("unable to load the topology operator view: {err}"))?;

    let sites = view
        .nodes
        .iter()
        .filter(|node| is_searchable_site(node))
        .map(|node| lqos_api::api::IdentifySite {
            id: node.id.trim().to_string(),
            name: node.name.trim().to_string(),
        })
        .collect();

    Ok(lqos_api::api::IdentifyInventory {
        circuits: lqos_network_devices::shaped_devices_snapshot(),
        sites,
    })
}

/// Whether an operator-view node is a site or AP a search may return.
///
/// The synthetic root is the dataplane's implicit node, not something an
/// operator names, so it is never a candidate. A circuit node is already in the
/// inventory through the shaped-device catalog, and a node without a display
/// name has nothing for the name tiers to match — so the site list is exactly
/// the logical sites and APs, and no entry is invented from a node index.
fn is_searchable_site(node: &lqos_config::OperatorViewNode) -> bool {
    let is_site_or_ap = node.node_type.trim().eq_ignore_ascii_case("site")
        || node.node_type.trim().eq_ignore_ascii_case("ap");
    is_site_or_ap && !is_synthetic_root(node) && !node.name.trim().is_empty()
}

/// The dataplane's implicit root node, under either spelling the store uses.
///
/// The store names it `Root` and ids it `root`; an ASCII-case-insensitive check
/// against the shared id constant covers both, and neither spelling is a site an
/// operator could have named.
fn is_synthetic_root(node: &lqos_config::OperatorViewNode) -> bool {
    let root_like = |value: &str| {
        value
            .trim()
            .eq_ignore_ascii_case(lqos_dataplane_types::DATA_PLANE_ROOT_NODE_ID)
    };
    root_like(&node.id) || root_like(&node.name)
}

/// Builds the complete node manager router from the static asset root and the
/// daemon-side channels the handlers use.
///
/// Fails when the static asset tree is incomplete. Panics while registering a
/// route whose path syntax is invalid, which is why the router is constructed
/// as one unit before the listener starts serving.
///
/// `/api/v3` is the v2 `lqos_api` surface mounted on this same router, outside
/// the node manager's cookie `auth_layer`: it is key-only (`x-bearer`) and its
/// unknown paths answer JSON, never the static fallback's HTML. The API's own
/// documentation is merged beside that mount, so it answers without a key.
fn build_router(
    static_path: &Path,
    bus_tx: Sender<(tokio::sync::oneshot::Sender<lqos_bus::BusReply>, BusRequest)>,
    system_usage_tx: crossbeam_channel::Sender<tokio::sync::oneshot::Sender<SystemStats>>,
    control_tx: tokio::sync::mpsc::Sender<ControlChannelCommand>,
    probe_client: ProbeClient,
    shaper_tx: Sender<ShaperQueryCommand>,
    mcp: McpMount,
) -> Result<Router> {
    Ok(Router::new()
        .route("/", get(redirect_to_index))
        .route("/login.html", get(auth::login_page))
        .route("/first-run.html", get(auth::first_run_page))
        .route("/doLogin", post(auth::try_login))
        .route("/doLogout", post(auth::logout))
        .route("/firstLogin", post(auth::first_user))
        .route("/health", get(health_check))
        .route("/template.html", get(not_found))
        .route("/configuration.html", get(redirect_configuration_page))
        // Backwards compatible aliases for historical misspellings.
        .route_service(
            "/config_spylnx.js",
            ServeFile::new(static_path.join("config_splynx.js")),
        )
        .route_service(
            "/config_spylnx.js.map",
            ServeFile::new(static_path.join("config_splynx.js.map")),
        )
        .nest(
            "/websocket/",
            websocket_router(
                bus_tx.clone(),
                system_usage_tx.clone(),
                control_tx.clone(),
                probe_client.clone(),
                shaper_tx.clone(),
            ),
        )
        .nest_service("/vendor", vendor_service(static_path)?) // Serve /vendor as purely static
        .merge(static_routes(static_path)?)
        .nest("/local-api", local_api(shaper_tx))
        .nest(
            lqos_api::web::API_MOUNT_PREFIX,
            // `.layer`, not `.route_layer`: the mount's own JSON-404 fallback and
            // its method-not-allowed responses must sit INSIDE the auth boundary,
            // so an unauthenticated caller cannot enumerate registered paths.
            lqos_api::api_routes(mcp.api_state.clone())
                .layer(axum::middleware::from_fn(api_key_auth::require_api_key)),
        )
        // The MCP server rides the SAME listener, as a sibling of that nest: one
        // route, no second port or process, and its own credential boundary
        // because the nest above applies to the API's paths only. The same
        // handle carries the OAuth authorization server, so the mount accepts an
        // access token as well as a key.
        .merge(crate::node_manager::mcp::router(
            mcp.api_state,
            mcp.oauth.clone(),
        ))
        // The authorization-server routes the OAuth handle owns: discovery
        // documents plus /oauth/mcp/*. Merged BESIDE the cookie `auth_layer`
        // (which is attached to the local-api nest and the static routes, not to
        // this router), so a protocol client never receives an HTML login page,
        // and the login step is the daemon's own form. When `[mcp_oauth]` is
        // absent this is an empty router: those paths answer the 404 fallback.
        .merge(mcp.oauth.router())
        // The API's documentation is public. Merged BESIDE the nest, never
        // nested inside it, so `/docs` and the spec answer without a key while
        // every data route keeps the boundary above.
        .merge(
            lqos_api::web::docs_router()
                .layer(axum::middleware::from_fn(apply_api_docs_security_headers)),
        )
        // Assets only: `*.html` never falls through to an unauthenticated
        // ServeDir (card 94b00da77 §3.7, invariant 8).
        .fallback_service(asset_fallback(static_path)))
}

/// Provides a redirect service that sends visitors
/// to the index.html page.
async fn redirect_to_index() -> Redirect {
    Redirect::permanent("/index.html")
}

async fn redirect_configuration_page() -> Redirect {
    Redirect::permanent("/config_devices.html")
}

/// Provides a simple OK status
async fn health_check() -> (StatusCode, &'static str) {
    (StatusCode::OK, "OK")
}

async fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// beta20.8 upgrade regression (driver ruling 2026-11-14): an absent or
    /// blank `webserver_listen` binds all IPv4 interfaces again, so a beta9
    /// install with no `webserver_listen` stays reachable after upgrade.
    /// An explicit value wins verbatim, including loopback and IPv6.
    #[test]
    fn unset_webserver_listen_defaults_to_all_ipv4_interfaces() {
        assert_eq!(resolved_webserver_listen(None), "0.0.0.0:9123");
        assert_eq!(resolved_webserver_listen(Some("")), "0.0.0.0:9123");
        assert_eq!(resolved_webserver_listen(Some("   ")), "0.0.0.0:9123");
        // Explicit values win verbatim.
        assert_eq!(
            resolved_webserver_listen(Some("203.0.113.5:9123")),
            "203.0.113.5:9123"
        );
        assert_eq!(
            resolved_webserver_listen(Some("127.0.0.1:9123")),
            "127.0.0.1:9123"
        );
        assert_eq!(resolved_webserver_listen(Some("[::]:9123")), "[::]:9123");
        assert_eq!(resolved_webserver_listen(Some("[::1]:9123")), "[::1]:9123");
        assert_eq!(DEFAULT_WEBSERVER_LISTEN, "0.0.0.0:9123");
        // Source detection for the startup log.
        assert!(webserver_listen_is_default(None));
        assert!(webserver_listen_is_default(Some("")));
        assert!(webserver_listen_is_default(Some("  ")));
        assert!(!webserver_listen_is_default(Some("127.0.0.1:9123")));
    }

    /// The resolved default really is a wildcard bind: bind its HOST on an
    /// ephemeral port (9123 may be in use on a bench box) and assert the
    /// kernel reports an unspecified local address.
    #[test]
    fn resolved_default_binds_the_wildcard_address() {
        let resolved = resolved_webserver_listen(None);
        let host = resolved.rsplit_once(':').expect("host:port").0;
        let listener =
            std::net::TcpListener::bind(format!("{host}:0")).expect("bind the default host");
        assert!(
            listener.local_addr().expect("local addr").ip().is_unspecified(),
            "the default host must bind all IPv4 interfaces"
        );
    }

    /// The help text the operator reads must name the restored default (the
    /// stale side was the code, not the UI).
    #[test]
    fn ui_help_text_names_the_restored_default() {
        for (name, doc) in [
            ("config_general.html", include_str!("static2/config_general.html")),
            ("i18n/en.json", include_str!("static2/i18n/en.json")),
            ("i18n/es.json", include_str!("static2/i18n/es.json")),
            ("i18n/pt-BR.json", include_str!("static2/i18n/pt-BR.json")),
        ] {
            assert!(
                doc.contains("0.0.0.0:9123"),
                "{name} must name the restored default 0.0.0.0:9123"
            );
        }
    }

    #[test]
    fn node_manager_router_sources_do_not_enable_cors_layer() {
        let sources = [
            include_str!("run.rs"),
            include_str!("local_api.rs"),
            include_str!("ws.rs"),
        ];
        for source in sources {
            assert!(!source.contains(concat!("Cors", "Layer")));
            assert!(!source.contains(concat!("tower_http::", "cors")));
        }
    }

    /// An operator-view node, with only the fields the `/identify` filter reads.
    fn view_node(id: &str, name: &str, node_type: &str) -> lqos_config::OperatorViewNode {
        lqos_config::OperatorViewNode {
            id: id.to_string(),
            name: name.to_string(),
            parent_id: None,
            node_type: node_type.to_string(),
            download_mbps: None,
            upload_mbps: None,
            commit_download_mbps: None,
            commit_upload_mbps: None,
            devices: Vec::new(),
            latitude: None,
            longitude: None,
            tunnel_identity: None,
            rate_source: lqos_config::OperatorRateSource::Base,
        }
    }

    /// The `/identify` site list is exactly the operator view's sites and APs:
    /// no circuit node (it rides the catalog), no synthetic root, no nameless
    /// node, and nothing invented from a node index.
    #[test]
    fn identify_sites_are_sites_and_aps_only() {
        for node_type in ["site", "ap", "AP"] {
            assert!(
                is_searchable_site(&view_node("node:1", "Tower A", node_type)),
                "{node_type} is a searchable site"
            );
        }
        for node_type in ["circuit", "Circuit", ""] {
            assert!(
                !is_searchable_site(&view_node("node:2", "Circuit Row", node_type)),
                "{node_type:?} is not a site"
            );
        }
        for (id, name) in [("root", "Unused"), ("node:3", "Root"), ("ROOT", "Unused")] {
            assert!(
                !is_searchable_site(&view_node(id, name, "site")),
                "{id}/{name} is the synthetic root, not a site"
            );
        }
        assert!(
            !is_searchable_site(&view_node("node:4", "  ", "site")),
            "a node without a display name has nothing to match"
        );
    }

    /// The daemon must be able to build the complete node manager router.
    ///
    /// axum panics while registering a route whose path syntax is invalid, so a
    /// successful build is the guard for every route string in the tree:
    /// `/health`, `/websocket/ws`, `/local-api/pcapDump/{id}`, the templated
    /// pages such as `/index.html`, and the mounted `/api/v3` surface. The
    /// in-tree `static2` tree is the fixture, so the check does not depend on an
    /// installed LibreQoS.
    #[tokio::test]
    async fn node_manager_router_builds_with_the_full_route_tree() {
        let _router = test_router();
    }

    /// The sentinel CPU list: 4242% is not a possible measurement, so an answer
    /// carrying it can only have come from the injected handle.
    const SENTINEL_CPU_USAGE: [u32; 2] = [4242, 4243];

    /// The sentinel AP-polling reason: no real reason has this spelling, so an
    /// answer carrying it can only have come from the injected handle.
    const SENTINEL_AP_POLLING_REASON: &str = "test_stub_ap_polling";

    fn sentinel_ap_polling() -> lqos_api::api::ApPollingResponse {
        lqos_api::api::ApPollingResponse {
            state: "unavailable".to_string(),
            unavailable_reasons: vec![SENTINEL_AP_POLLING_REASON.to_string()],
            service_state: None,
            interval_s: None,
            failures_before_alert: None,
            last_sweep_at: None,
            devices: None,
            aggregate: None,
        }
    }

    fn sentinel_system_usage() -> lqos_api::api::SystemUsageSnapshot {
        lqos_api::api::SystemUsageSnapshot {
            cpu_usage: SENTINEL_CPU_USAGE.to_vec(),
            cpu_ids: vec![0, 1],
            num_cpus: SENTINEL_CPU_USAGE.len(),
            ram_used: 424_242,
            total_ram: 999_999,
        }
    }

    /// The sentinel `/identify` site: no real operator view carries this spelling,
    /// so an answer containing it can only have come from the injected handle.
    const SENTINEL_IDENTIFY_SITE: &str = "test_stub_identify_site";

    /// The sentinel inventory: one circuit and one site, both sentinel-spelled.
    fn sentinel_identify_inventory() -> Result<lqos_api::api::IdentifyInventory, String> {
        let mut circuits = lqos_config::ConfigShapedDevices::default();
        circuits.replace_with_new_data(vec![lqos_config::ShapedDevice {
            circuit_id: "test_stub_circuit".to_string(),
            circuit_name: "Sentinel Circuit".to_string(),
            ..Default::default()
        }]);
        Ok(lqos_api::api::IdentifyInventory {
            circuits: std::sync::Arc::new(circuits),
            sites: vec![lqos_api::api::IdentifySite {
                id: SENTINEL_IDENTIFY_SITE.to_string(),
                name: "Sentinel Identify Site".to_string(),
            }],
        })
    }

    /// Every system reading the mount serves comes from the injected handle.
    ///
    /// The sentinel values are impossible measurements, so this FAILS for any
    /// mount that samples the machine itself: it would answer the host's real
    /// CPU percentages, not 4242%. That is the provenance claim the previous
    /// version of this test could not make — comparing a live host sample with
    /// another live host sample agrees no matter which code produced it.
    ///
    /// It runs on a wide stack because `/identify` offloads its inventory load to
    /// the blocking pool, and the debug build polls that handler future through
    /// axum's nested router on this thread, which does not fit the harness's
    /// default stack.
    #[test]
    fn api_v3_serves_the_injected_daemon_snapshot() {
        on_wide_stack(|| block_on(snapshot_sentinels_are_served()));
    }

    /// The sentinel assertions themselves, on the wide-stack thread's runtime.
    async fn snapshot_sentinels_are_served() {
        let config = ApiKeyConfig::new("api-v3-sentinel");
        let router = test_router_with(lqos_api::api::ApiState::new(
            crate::node_manager::local_api::cpu_workers::topology_cell(),
            sentinel_system_usage,
            circuit_name_directory,
            sentinel_ap_polling,
            sentinel_identify_inventory,
            Default::default(),
        ));

        let (status, json) =
            json_get(router.clone(), "/api/v3/cpu_usage", Some(config.api_key())).await;
        assert_eq!(status, StatusCode::OK, "cpu_usage: {json}");
        assert_eq!(
            json,
            serde_json::json!(SENTINEL_CPU_USAGE),
            "the mount must serve the injected CPU sample"
        );

        let (status, json) =
            json_get(router.clone(), "/api/v3/ram_usage", Some(config.api_key())).await;
        assert_eq!(status, StatusCode::OK, "ram_usage: {json}");
        assert_eq!(
            json["used"], 424_242,
            "the mount must serve the injected RAM sample"
        );
        assert_eq!(json["total"], 999_999);

        let (status, json) = json_get(
            router.clone(),
            "/api/v3/system_stats_health",
            Some(config.api_key()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "system_stats_health: {json}");
        assert_eq!(json["num_cpus"], 2);
        assert_eq!(json["ram_used"], 424_242);

        // The CPU & Workers section reads the same injected handle.
        let (status, json) =
            json_get(router.clone(), "/api/v3/cpu_workers", Some(config.api_key())).await;
        assert_eq!(status, StatusCode::OK, "cpu_workers: {json}");
        let percents: Vec<u32> = json["cpu_usage"]["per_cpu"]
            .as_array()
            .expect("cpu_workers must carry per-CPU rows")
            .iter()
            .map(|row| row["percent"].as_u64().expect("percent") as u32)
            .collect();
        assert_eq!(
            percents,
            SENTINEL_CPU_USAGE.to_vec(),
            "cpu_workers must read the injected sample, got {}",
            json["cpu_usage"]
        );

        // The AP-polling route reads the injected handle, not the daemon's
        // poller store (which this test does not start).
        let (status, json) =
            json_get(router.clone(), "/api/v3/ap_polling", Some(config.api_key())).await;
        assert_eq!(status, StatusCode::OK, "ap_polling: {json}");
        assert_eq!(
            json["unavailable_reasons"][0], SENTINEL_AP_POLLING_REASON,
            "the mount must serve the injected AP-polling handle"
        );

        // `/identify` ranks the injected inventory, not the daemon's catalog and
        // operator view.
        let (status, json) = json_get(
            router,
            "/api/v3/identify?query=sentinel",
            Some(config.api_key()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "identify: {json}");
        assert_eq!(
            json[0]["id"], "test_stub_circuit",
            "the mount must rank the injected circuit"
        );
        assert_eq!(
            json[1]["id"], SENTINEL_IDENTIFY_SITE,
            "the mount must rank the injected site"
        );
    }

    /// `/cpu_workers` topology IS the daemon's cell, not merely "some detection".
    ///
    /// The assertion is IDENTITY: the JSON the mount serves must equal the section
    /// stored in `topology_cell()`. That is what a returned-to-sender detection
    /// cannot pass — an API-side `OnceLock` of its own (the wiring this unit
    /// removed) would leave the daemon's cell unread, so the mount would answer
    /// `topology_pending` while the cell holds a detected section, and the two
    /// would differ. `init_topology` is idempotent (`OnceLock::set` keeps the
    /// first value), so re-running this test is harmless; no other test that reads
    /// the cell runs concurrently with a different expectation, so `#[serial]` is
    /// not needed (and `serial_test` is not a dependency of this crate).
    #[tokio::test]
    async fn api_v3_reads_the_daemons_topology_snapshot() {
        let config = ApiKeyConfig::new("api-v3-topology");
        let cell = crate::node_manager::local_api::cpu_workers::topology_cell();

        // The daemon's startup detection (the `main` call).
        crate::node_manager::local_api::cpu_workers::init_topology(&lqos_config::Config::default());

        let detected = cell
            .get()
            .cloned()
            .flatten()
            .expect("init_topology must fill the daemon's cell");
        assert!(detected.available, "the detection itself must be available");

        let (status, json) =
            json_get(test_router(), "/api/v3/cpu_workers", Some(config.api_key())).await;
        assert_eq!(status, StatusCode::OK, "cpu_workers: {json}");
        assert_eq!(
            json["cpu_topology"],
            serde_json::to_value(&detected).expect("the section serialises"),
            "the mount must serve the daemon's own cell"
        );
        assert!(
            json["cpu_topology"]["shaping"].is_array(),
            "the detected shaping-CPU list must come through: {}",
            json["cpu_topology"]
        );
    }

    /// An empty cell is reported as `topology_pending`, never as a guess.
    ///
    /// A separate cell stands in for "detection has not run": the process-global
    /// one is set by the test above and `OnceLock` cannot be reset, so the
    /// baseline is proven on a fresh cell instead of by test ordering.
    #[tokio::test]
    async fn an_uninitialised_topology_cell_reports_topology_pending() {
        static EMPTY_CELL: std::sync::OnceLock<Option<lqos_api::api::CpuTopologySection>> =
            std::sync::OnceLock::new();
        let config = ApiKeyConfig::new("api-v3-topology-pending");

        let section = lqos_api::api::ApiState::new(
            &EMPTY_CELL,
            sentinel_system_usage,
            circuit_name_directory,
            sentinel_ap_polling,
            sentinel_identify_inventory,
            Default::default(),
        )
        .cpu_topology();
        assert!(!section.available);
        assert_eq!(section.reason.as_deref(), Some("topology_pending"));

        // The mounted surface says the same thing for that state.
        let router = test_router_with(lqos_api::api::ApiState::new(
            &EMPTY_CELL,
            sentinel_system_usage,
            circuit_name_directory,
            sentinel_ap_polling,
            sentinel_identify_inventory,
            Default::default(),
        ));
        let (status, json) = json_get(router, "/api/v3/cpu_workers", Some(config.api_key())).await;
        assert_eq!(status, StatusCode::OK, "cpu_workers: {json}");
        assert_eq!(json["cpu_topology"]["available"], false);
        assert_eq!(json["cpu_topology"]["reason"], "topology_pending");
    }

    /// The daemon adapter forwards the live sampler, not a constant.
    ///
    /// The processor count is the machine's, so it cannot be faked; waiting for
    /// the first tick and matching it pins the wiring end to end.
    #[tokio::test]
    async fn api_v3_system_sample_is_the_daemons_live_sampler() {
        let _usage_tx = crate::system_stats::start_system_stats()
            .expect("the daemon's system-stats sampler must start");
        let daemon = wait_for_sampler().await;

        let reported = api_state().system_stats();
        assert_eq!(
            reported.num_cpus, daemon.num_cpus,
            "the mount's handle must read the daemon's sampler"
        );
        assert_eq!(reported.cpu_usage, daemon.cpu_usage);
        assert_eq!(reported.cpu_ids, daemon.cpu_ids);
    }

    /// `/api/v3/ap_polling` serves the daemon's own builder, so the Poller page
    /// and the key-only API cannot disagree.
    ///
    /// The mount's handle is `ap_polling::snapshot_section`, the same function
    /// `/local-api/ap-polling` serialises. Both are read here against one seeded
    /// sweep, so a rewire of `api_state()` to any divergent source changes one
    /// side of the comparison and fails.
    #[test]
    fn api_v3_ap_polling_is_the_daemons_own_builder() {
        // The store is process-global; the state tests that mutate it hold the
        // same lock.
        let _store_guard = crate::ap_polling_state::test_lock();
        crate::ap_polling_state::init(&lqos_config::Config {
            ap_polling: lqos_config::ApPollingConfig {
                enabled: true,
                interval_s: 300,
                failures_before_alert: 3,
                ..Default::default()
            },
            ..Default::default()
        });
        crate::ap_polling_state::mark_running();
        crate::ap_polling_state::apply_sweep(&[], 300, 3);

        let mount = api_state().ap_polling();
        let local_surface = crate::node_manager::local_api::ap_polling::snapshot_section();
        let mount = serde_json::to_value(mount).expect("the mount's section serialises");
        let local_surface =
            serde_json::to_value(local_surface).expect("the local-api section serialises");
        assert_eq!(
            mount, local_surface,
            "api_state() must wire the same AP-polling builder as /local-api/ap-polling"
        );
        // The comparison is not vacuous: the seeded sweep is a real document.
        assert_eq!(mount["state"], "ok");
        assert_eq!(mount["devices"], serde_json::json!([]));
        assert_eq!(mount["aggregate"]["devices_total"], 0);
    }

    /// Waits for the daemon's sampler to produce its first tick, then returns the
    /// snapshot the mount should be answering from.
    async fn wait_for_sampler() -> crate::system_stats::CpuUsageSnapshot {
        for _ in 0..300 {
            let snapshot = crate::system_stats::cpu_usage_snapshot();
            if snapshot.num_cpus > 0 {
                return snapshot;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the daemon's system-stats sampler never produced a tick");
    }

    /// A `GET` that parses the JSON body, for the endpoints whose answer shape
    /// is part of the contract.
    async fn json_get(
        router: Router,
        path: &str,
        bearer: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let (status, _, body) = request_with_headers(router, path, bearer).await;
        let json = serde_json::from_str(&body).unwrap_or_else(|error| {
            panic!("{path} must answer JSON ({error}): {body}");
        });
        (status, json)
    }

    /// The local-api routes dispatch, not just register.
    ///
    /// `/local-api/pcapDump/{id}` survived the axum 0.8 path-syntax change
    /// (`:id` → `{id}`). A session cannot be minted from here
    /// (`build_session_cookie`/`session_key` are private to `auth.rs`), so the
    /// proof is split in two:
    /// * through the REAL node-manager router, `/local-api/pcapDump/3` reaches
    ///   the auth layer and gets its redirect. That answer is decisive: the
    ///   local-api router applies `auth_layer` with `route_layer`, which does not
    ///   wrap the nested fallback, so the static fallback can only serve a file
    ///   or answer 404 — it cannot redirect, and only a matched route can;
    /// * on an axum router carrying the same handler under the same `{id}` path
    ///   form, a non-numeric id is rejected by `Path<usize>` decoding (400) and
    ///   a numeric id reaches the handler (404: no capture for that id). That is
    ///   the decoding a session would have let the real router exercise.
    ///
    /// The unrouted-sibling contrast (`/local-api/no-such-route/3` → static 404)
    /// is deliberately not asserted here: the node-manager fallback is a
    /// `ServeDir`, whose debug-build future overflows the 2 MiB test-thread stack
    /// on a miss (the same request answers 404 under `RUST_MIN_STACK=32M`). That
    /// is a harness limitation, not routing behaviour, and the `route_layer`
    /// argument above already excludes the fallback as the source of the
    /// redirect.
    #[tokio::test]
    async fn local_api_pcap_dump_route_dispatches_after_the_axum_0_8_path_change() {
        let router = test_router();

        let (status, headers, _) =
            request_with_headers(router, "/local-api/pcapDump/3", None).await;
        assert!(
            status.is_redirection(),
            "the auth layer must intercept the pcap route, got {status}"
        );
        let location = headers
            .get("location")
            .and_then(|value| value.to_str().ok());
        assert!(
            matches!(location, Some("/first-run.html") | Some("/login.html")),
            "the pcap route must reach the auth layer's redirect, got {location:?}"
        );

        let bare = Router::new().route(
            "/local-api/pcapDump/{id}",
            get(crate::node_manager::local_api::packet_analysis::pcap_dump),
        );
        let (status, _, _) =
            request_with_headers(bare.clone(), "/local-api/pcapDump/not-a-number", None).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a non-numeric id must fail Path<usize> decoding"
        );

        let (status, _, _) =
            request_with_headers(bare, "/local-api/pcapDump/18446744073709551615", None).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a numeric id must decode and reach the handler"
        );
    }

    /// `/api/v3` is key-only BEFORE routing.
    ///
    /// The mount uses `.layer`, so the API's own JSON-404 fallback and its
    /// method-not-allowed responses sit inside the auth middleware: without a
    /// key, a registered path, an unknown path and a wrong method are
    /// indistinguishable — all three are the same JSON 401. With a key they
    /// separate into 500 (handler, no bus) / JSON 404 / 405.
    ///
    /// The shared runtime-config lock is held for the whole test: the verifier
    /// decides against the CURRENT config snapshot, so a test that rewrites the
    /// config in parallel would otherwise be able to turn these 401s into
    /// something else.
    #[tokio::test]
    async fn api_v3_mount_is_key_only_before_routing() {
        let _config_guard = config_test_lock();
        let router = test_router();

        // Registered path, no key.
        let (status, body) = request(router.clone(), "/api/v3/health", None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "API routes must be key-only"
        );
        assert!(
            body.contains("x-bearer"),
            "the 401 body must be the API's JSON error, got: {body}"
        );

        // Unknown path, no key: same answer, so paths cannot be enumerated.
        let (status, body) = request(router.clone(), "/api/v3/no-such-endpoint", None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "an unknown API path must not be distinguishable without a key"
        );
        assert!(
            body.contains("x-bearer"),
            "the unknown-path 401 body must be JSON, got: {body}"
        );

        // Wrong method on a registered path, no key: still the auth boundary.
        let (status, _) = post(router.clone(), "/api/v3/health", None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a wrong method must not be distinguishable without a key"
        );

        // A cookie session (the admin UI's authority) must not open the API.
        let (status, _) = request_with_cookie(router.clone(), "/api/v3/health").await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "cookie sessions must not authorise /api/v3"
        );

        // The node manager's own surface is unchanged by the mount.
        let (status, body) = request(router, "/health", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "OK");
    }

    /// The API documents itself outside the key boundary.
    ///
    /// The spec and the Swagger UI are merged BESIDE the authenticated
    /// `/api/v3` nest, so both answer without a key while `/api/v3/health` still
    /// refuses. The docs surface is mounted outside `template.rs`, so it stamps
    /// the node-manager CSP itself — with `frame-ancestors 'self'`, because
    /// `api_docs.html` frames it.
    ///
    /// The slashless UI path is the crate's redirect to `/docs/`: the vendored
    /// page loads its assets with relative URLs, so a document served at
    /// `/docs` itself would resolve them against `/api/v3/` and render empty.
    #[tokio::test]
    async fn api_v3_docs_are_public_and_carry_the_csp() {
        let router = test_router();
        let expected_csp =
            crate::node_manager::security_headers::api_docs_content_security_policy();

        // The spec, without a key.
        let (status, headers, body) =
            request_with_headers(router.clone(), "/api/v3/openapi.json", None).await;
        assert_eq!(status, StatusCode::OK, "the spec must be public");
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|value| value.to_str().ok()),
            Some(expected_csp.as_str()),
            "the spec must carry the node-manager CSP"
        );
        let document: serde_json::Value =
            serde_json::from_str(&body).expect("the served spec must be JSON");
        assert_eq!(
            document["servers"][0]["url"],
            lqos_api::web::API_MOUNT_PREFIX,
            "the served spec must advertise the mount it is served from"
        );

        // The UI: redirect, then the page and one of its vendored assets.
        let (status, headers, _) = request_with_headers(router.clone(), "/api/v3/docs", None).await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "the slashless docs path is the crate's redirect to the UI mount"
        );
        assert_eq!(
            headers
                .get("location")
                .and_then(|value| value.to_str().ok()),
            Some("/api/v3/docs/")
        );

        let (status, headers, body) =
            request_with_headers(router.clone(), "/api/v3/docs/", None).await;
        assert_eq!(status, StatusCode::OK, "the UI must be public");
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|value| value.to_str().ok()),
            Some(expected_csp.as_str()),
            "the UI must carry the node-manager CSP"
        );
        assert!(
            body.contains("swagger-ui"),
            "the mounted page must be the Swagger UI, got: {body}"
        );

        let (status, _, _) =
            request_with_headers(router.clone(), "/api/v3/docs/swagger-ui.css", None).await;
        assert_eq!(status, StatusCode::OK, "the UI's vendored assets must load");

        // The data surface keeps its boundary.
        let (status, _, _) = request_with_headers(router, "/api/v3/health", None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "documentation is public; data is not"
        );
    }

    /// A configured key must pass the auth boundary, and a revoke must land on
    /// the next request.
    ///
    /// The keyed legs assert EXACT statuses, so the positive leg can fail. Which
    /// status `/api/v3/health` answers depends on the host: it asks the bus, and
    /// this test asserts the branch the host is actually in. The bus is probed
    /// first — a reachable bus means the handler runs to completion (200), no
    /// bus means the handler's own 500 with its bus-failure text (not 401, which
    /// would mean the key was rejected).
    #[tokio::test]
    async fn api_v3_accepts_a_configured_key_and_revokes_immediately() {
        let config = ApiKeyConfig::new("api-v3-key");
        let router = test_router();

        let (status, _) = request(router.clone(), "/api/v3/health", Some("lqos_api_wrong")).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "an unknown key must be rejected"
        );

        // Keyed, registered path: the handler runs, against whatever bus this
        // host has. The probe's client is dropped before the request so the two
        // never share a connection.
        let bus_reachable = lqos_bus::LibreqosBusClient::new().await.is_ok();
        let (status, body) =
            request(router.clone(), "/api/v3/health", Some(config.api_key())).await;
        if bus_reachable {
            assert_eq!(
                status,
                StatusCode::OK,
                "a configured key must reach the handler; this host has a bus, so it must answer 200, got: {body}"
            );
        } else {
            assert_eq!(
                status,
                StatusCode::INTERNAL_SERVER_ERROR,
                "a configured key must reach the handler; no bus => 500, got: {body}"
            );
            assert!(
                body.contains("Failed to connect to bus"),
                "the 500 must be the handler's bus-failure body, got: {body}"
            );
        }

        // Keyed, unknown path: now the mount's JSON 404 answers.
        let (status, body) = request(
            router.clone(),
            "/api/v3/no-such-endpoint",
            Some(config.api_key()),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(
            body.contains("unknown API path"),
            "unknown API paths must be JSON, not the static HTML fallback: {body}"
        );

        // Keyed, wrong method: axum's method-not-allowed answer (405), not a
        // 404 and not the auth boundary.
        let (status, _) = post(router.clone(), "/api/v3/health", Some(config.api_key())).await;
        assert_eq!(
            status,
            StatusCode::METHOD_NOT_ALLOWED,
            "a wrong method on a registered path must be 405 once authenticated"
        );

        config.revoke_all();
        let (status, _) = request(router, "/api/v3/health", Some(config.api_key())).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a revoke must take effect on the next request"
        );
    }

    /// Retired paths are gone from the mount, and the boundary still holds.
    ///
    /// This is the campaign's subtraction guard: every route an earlier unit
    /// deleted (the Insight `/lts` surface, the bakery/byte-counter arms, the
    /// chatbot and support-ticket write paths, the raw-queue snapshot, the v2
    /// site-speed writes) must answer nothing. Without a key the mount cannot be
    /// enumerated: all of them are the same JSON 401. With a key they are the
    /// mount's JSON 404 — not a handler's error page, not the static fallback.
    #[tokio::test]
    async fn retired_api_v3_paths_are_json_404_with_a_key_and_401_without() {
        let config = ApiKeyConfig::new("api-v3-retired-paths");
        let router = test_router();

        let retired = [
            "/api/v3/lts/status",
            "/api/v3/chatbot/message",
            "/api/v3/support_ticket",
            "/api/v3/bakery_status",
            "/api/v3/bakery_stats",
            "/api/v3/byte_counters",
            "/api/v3/mapped_ips",
            "/api/v3/clear_hot_cache",
            "/api/v3/raw_queue_data/circuit-1",
            "/api/v3/network_json/set_site_speed",
            "/api/v3/network_json/set_site_speed_batch",
        ];

        for path in retired {
            let (status, body) = request(router.clone(), path, None).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{path} must stay behind the key boundary"
            );
            assert!(
                body.contains("x-bearer"),
                "{path} must answer the API's JSON 401, got: {body}"
            );

            let (status, body) = request(router.clone(), path, Some(config.api_key())).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{path} is retired and must not route, got: {body}"
            );
            assert!(
                body.contains("unknown API path"),
                "{path} must be the mount's JSON 404, not a handler's answer: {body}"
            );
        }
    }

    /// The verifier fails CLOSED when the config cannot be read.
    ///
    /// `require_api_key` decides against the current config snapshot; if that
    /// snapshot cannot be loaded, the only safe answer is the JSON 401 — never a
    /// pass-through, never a panic. The key here is one no snapshot would accept,
    /// so a permissive fallback would be visible as a non-401 answer.
    #[tokio::test]
    async fn api_v3_verifier_fails_closed_without_a_readable_config() {
        let _missing = UnreadableConfig::new("fail-closed");
        let router = test_router();

        let (status, body) = request(
            router,
            "/api/v3/health",
            Some("lqos_api_key_that_no_snapshot_accepts"),
        )
        .await;

        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "an unreadable config must not open the API"
        );
        assert!(
            body.contains("x-bearer"),
            "the refusal must be the API's JSON 401, got: {body}"
        );
    }

    /// The shared runtime-config lock, for tests that depend on (or rewrite) the
    /// config snapshot. Poisoning is recovered: the fixtures restore what they
    /// change, so one failing test must not cascade into every later one.
    fn config_test_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::test_support::runtime_config_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Points `LQOS_CONFIG` at a path that does not exist, under the shared
    /// runtime-config lock, and restores the previous value on drop.
    struct UnreadableConfig {
        _guard: std::sync::MutexGuard<'static, ()>,
        previous: Option<std::ffi::OsString>,
    }

    impl UnreadableConfig {
        fn new(label: &str) -> Self {
            let guard = config_test_lock();
            let missing = std::env::temp_dir()
                .join(format!("lqosd-{label}-{}", std::process::id()))
                .join("missing.conf");
            let previous = std::env::var_os("LQOS_CONFIG");
            unsafe { std::env::set_var("LQOS_CONFIG", &missing) };
            lqos_config::clear_cached_config();
            Self {
                _guard: guard,
                previous,
            }
        }
    }

    impl Drop for UnreadableConfig {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe { std::env::set_var("LQOS_CONFIG", value) },
                None => unsafe { std::env::remove_var("LQOS_CONFIG") },
            }
            lqos_config::clear_cached_config();
        }
    }

    /// The shipped example config with both directory keys pointed at `dir`, so a
    /// fixture writes only the section it is about.
    fn example_config(dir: &Path) -> String {
        include_str!("../../../lqos_config/src/etc/v15/example.toml")
            .replacen(
                "lqos_directory = \"/opt/libreqos/src\"",
                &format!("lqos_directory = {:?}", dir.to_string_lossy()),
                1,
            )
            .replacen(
                "state_directory = \"/opt/libreqos/state\"",
                &format!(
                    "state_directory = {:?}",
                    dir.join("state").to_string_lossy()
                ),
                1,
            )
    }

    /// The example config with one named `[local_api]` key spliced in: the
    /// shared seam every fixture that needs a key uses, so none of them can
    /// drift from the config shape the key manager writes.
    fn example_config_with_key(dir: &Path, key: &lqos_config::LocalApiKeyConfig) -> String {
        example_config(dir).replacen(
            "bearer_token = \"\"",
            &format!(
                "bearer_token = \"\"\n\n[[local_api.keys]]\nid = \"{}\"\nname = \"{}\"\ntoken_sha256 = \"{}\"\ncreated_at_unix = {}",
                key.id, key.name, key.token_sha256, key.created_at_unix,
            ),
            1,
        )
    }

    /// One temp runtime directory plus the `lqos.conf` the daemon reads, held
    /// under the shared runtime-config test lock so parallel tests never see a
    /// half-written config.
    ///
    /// `configure` receives the temp directory (already carrying `state/`) and
    /// returns the raw config text; it may also seed the served static tree. For
    /// its lifetime `LQOS_CONFIG` and `LQOS_DIRECTORY` point at the temp tree and
    /// the config cache is dropped on the way in and on the way out: both are
    /// process globals every `load_config()` caller shares.
    struct TempLqosConfig {
        _guard: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
        config_path: std::path::PathBuf,
        old_lqos_config: Option<std::ffi::OsString>,
        old_lqos_directory: Option<std::ffi::OsString>,
    }

    impl TempLqosConfig {
        fn new(label: &str, configure: impl FnOnce(&Path) -> String) -> Self {
            let guard = config_test_lock();
            let dir = std::env::temp_dir().join(format!("lqosd-{label}-{}", std::process::id()));
            std::fs::create_dir_all(dir.join("state")).expect("create runtime dir");
            let config_path = dir.join("lqos.conf");
            std::fs::write(&config_path, configure(&dir)).expect("write test config");

            let old_lqos_config = std::env::var_os("LQOS_CONFIG");
            let old_lqos_directory = std::env::var_os("LQOS_DIRECTORY");
            unsafe {
                std::env::set_var("LQOS_CONFIG", &config_path);
                std::env::set_var("LQOS_DIRECTORY", &dir);
            }
            lqos_config::clear_cached_config();
            Self {
                _guard: guard,
                dir,
                config_path,
                old_lqos_config,
                old_lqos_directory,
            }
        }

        fn config_path(&self) -> &Path {
            &self.config_path
        }
    }

    impl Drop for TempLqosConfig {
        fn drop(&mut self) {
            match &self.old_lqos_config {
                Some(value) => unsafe { std::env::set_var("LQOS_CONFIG", value) },
                None => unsafe { std::env::remove_var("LQOS_CONFIG") },
            }
            match &self.old_lqos_directory {
                Some(value) => unsafe { std::env::set_var("LQOS_DIRECTORY", value) },
                None => unsafe { std::env::remove_var("LQOS_DIRECTORY") },
            }
            lqos_config::clear_cached_config();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A temp `lqos.conf` carrying one `[local_api]` key.
    struct ApiKeyConfig {
        temp: TempLqosConfig,
        api_key: String,
    }

    impl ApiKeyConfig {
        fn new(label: &str) -> Self {
            // Mint the record through the SAME seam the key manager uses, so the
            // fixture cannot drift from the real digest.
            let (record, creation) = crate::node_manager::local_api::local_api_keys::build_key(
                &lqos_config::Config::default(),
                "ext",
                uuid::Uuid::nil(),
                &[7_u8; crate::node_manager::local_api::local_api_keys::KEY_RANDOM_BYTES],
                1,
            )
            .expect("mint a test API key");
            let api_key = creation.api_key;

            let temp = TempLqosConfig::new(label, |dir| example_config_with_key(dir, &record));
            Self { temp, api_key }
        }

        fn api_key(&self) -> &str {
            &self.api_key
        }

        /// Drops every key from the config file and invalidates the snapshot, the
        /// way `update_config` publishes a revoke.
        fn revoke_all(&self) {
            let raw = std::fs::read_to_string(self.temp.config_path()).expect("read test config");
            let start = raw.find("[[local_api.keys]]").expect("key block");
            let end = raw.find("[ip_ranges]").expect("section after local_api");
            let revoked = format!("{}{}", &raw[..start], &raw[end..]);
            std::fs::write(self.temp.config_path(), revoked).expect("write revoked config");
            lqos_config::clear_cached_config();
        }
    }

    fn test_router() -> Router {
        test_router_with(api_state())
    }

    fn test_router_with(api_state: std::sync::Arc<lqos_api::api::ApiState>) -> Router {
        test_router_with_oauth(
            api_state,
            crate::node_manager::mcp_oauth::McpOAuth::disabled(),
        )
    }

    fn test_router_with_oauth(
        api_state: std::sync::Arc<lqos_api::api::ApiState>,
        oauth: crate::node_manager::mcp_oauth::McpOAuth,
    ) -> Router {
        let static_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/node_manager/static2");
        test_router_with_oauth_at(&static_path, api_state, oauth)
    }

    /// [`test_router_with_oauth`] over an explicit static tree.
    ///
    /// The dev server points the same real router at the built `bin/static2`
    /// tree (the one carrying the page JS bundles), falling back to the in-tree
    /// source tree only when that build output is absent.
    fn test_router_with_oauth_at(
        static_path: &Path,
        api_state: std::sync::Arc<lqos_api::api::ApiState>,
        oauth: crate::node_manager::mcp_oauth::McpOAuth,
    ) -> Router {
        let (bus_tx, _bus_rx) = tokio::sync::mpsc::channel(8);
        let (system_usage_tx, _system_usage_rx) = crossbeam_channel::bounded(8);
        let (control_tx, _control_rx) = tokio::sync::mpsc::channel(8);
        let (shaper_tx, _shaper_rx) = tokio::sync::mpsc::channel(8);
        let probe_client =
            lqos_probe::ProbeManager::spawn(lqos_probe::ProbeManagerConfig::default());

        build_router(
            static_path,
            bus_tx,
            system_usage_tx,
            control_tx,
            probe_client,
            shaper_tx,
            McpMount { api_state, oauth },
        )
        .expect("node manager router should build from the served static2 tree")
    }

    async fn request(router: Router, path: &str, bearer: Option<&str>) -> (StatusCode, String) {
        let (status, _, body) = request_with_headers(router, path, bearer).await;
        (status, body)
    }

    /// Sends a `GET`, keeping the response headers for the assertions that need
    /// them (the docs CSP and its redirect target).
    async fn request_with_headers(
        router: Router,
        path: &str,
        bearer: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut builder = axum::http::Request::builder().uri(path);
        if let Some(bearer) = bearer {
            builder = builder.header("x-bearer", bearer);
        }
        send(router, builder, &[]).await
    }

    async fn post(router: Router, path: &str, bearer: Option<&str>) -> (StatusCode, String) {
        let mut builder = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri(path);
        if let Some(bearer) = bearer {
            builder = builder.header("x-bearer", bearer);
        }
        let (status, _, body) = send(router, builder, &[]).await;
        (status, body)
    }

    async fn request_with_cookie(router: Router, path: &str) -> (StatusCode, String) {
        let builder = axum::http::Request::builder()
            .uri(path)
            .header("cookie", "User-Token=admin-session");
        let (status, _, body) = send(router, builder, &[]).await;
        (status, body)
    }

    /// A request with no body: [`send_body`] with its headers applied.
    ///
    /// `headers` are extra field lines (including repeated names such as two
    /// `accept-language` lines): a request builder cannot carry them all through
    /// the callers that vary exactly one header.
    async fn send(
        router: Router,
        mut builder: axum::http::request::Builder,
        headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        send_body(router, builder, String::new()).await
    }

    /// Temp config plus the served static tree the node manager's own template
    /// path reads (`<lqos_directory>/bin/static2`). The shell and the two
    /// standalone pages are copied from the in-tree `static2`, so the render
    /// runs against the real placeholders.
    struct UiLocaleFixture {
        /// Held for its `Drop`: restoring the environment and deleting the temp
        /// tree is the fixture's whole remaining job.
        _temp: TempLqosConfig,
    }

    impl UiLocaleFixture {
        /// `config_language` writes `ui_language` at the top of the config;
        /// `with_user` creates the first admin so authenticated pages answer
        /// `200`.
        fn new(label: &str, config_language: Option<&str>, with_user: bool) -> Self {
            let label = format!("ui-locale-{label}");
            let temp = TempLqosConfig::new(&label, |dir| {
                let static_dir = dir.join("bin/static2");
                std::fs::create_dir_all(&static_dir).expect("create static dir");
                let source_static =
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/node_manager/static2");
                for page in ["template.html", "login.html", "first-run.html"] {
                    std::fs::copy(source_static.join(page), static_dir.join(page))
                        .unwrap_or_else(|e| panic!("copy {page}: {e}"));
                }
                let raw = example_config(dir);
                match config_language {
                    Some(tag) => format!("ui_language = {tag:?}\n{raw}"),
                    None => raw,
                }
            });
            crate::node_manager::auth::invalidate_auth_cache();

            if with_user {
                let mut users =
                    lqos_config::WebUsers::load_or_create().expect("create the users file");
                users
                    .add_or_update_user("admin", "secret", lqos_config::UserRole::Admin)
                    .expect("add the test admin");
                crate::node_manager::auth::invalidate_auth_cache();
            }

            Self { _temp: temp }
        }
    }

    impl Drop for UiLocaleFixture {
        fn drop(&mut self) {
            // The fields restore the environment after this runs, so drop the
            // cached auth snapshot while it still describes this fixture.
            crate::node_manager::auth::invalidate_auth_cache();
        }
    }

    /// Logs in through the router and returns the `User-Token` cookie pair.
    async fn login_cookie(router: &Router) -> String {
        use tower::ServiceExt;

        let response = router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/doLogin")
                    .header("content-type", "application/json")
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 1],
                        40000,
                    ))))
                    .body(axum::body::Body::from(
                        r#"{"username":"admin","password":"secret"}"#,
                    ))
                    .expect("login request"),
            )
            .await
            .expect("login answers");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the test admin must be able to log in"
        );
        response
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .expect("login sets a session cookie")
            .to_str()
            .expect("session cookie is ASCII")
            .split(';')
            .next()
            .expect("cookie pair")
            .to_string()
    }

    /// A `GET` for `path` carrying `cookies` as one `Cookie` field line.
    fn page_request(path: &str, cookies: &[&str]) -> axum::http::request::Builder {
        let builder = axum::http::Request::builder().uri(path);
        if cookies.is_empty() {
            builder
        } else {
            builder.header("cookie", cookies.join("; "))
        }
    }

    /// One templated request nests deep enough that a debug build overflows the
    /// default 2 MiB test stack, so these tests run on a thread with room (the
    /// daemon sets its own stack size for the same reason).
    fn on_wide_stack(body: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(body)
            .expect("spawn the wide-stack test thread")
            .join()
            .expect("the wide-stack test thread panicked");
    }

    fn block_on(future: impl std::future::Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build the test runtime")
            .block_on(future);
    }

    /// The three substitutions the operator-facing contract names: the
    /// `Content-Language` header, the `lang`/`dir` attributes and the catalog
    /// script tags, with no template token left behind. `dir` is the direction
    /// the served locale's catalog record declares.
    fn assert_locale_render(lang: &str, dir: &str, headers: &axum::http::HeaderMap, body: &str) {
        assert_eq!(
            headers
                .get(axum::http::header::CONTENT_LANGUAGE)
                .and_then(|value| value.to_str().ok()),
            Some(lang),
            "Content-Language must name the resolved locale"
        );
        assert!(
            body.contains(&format!(r#"<html lang="{lang}" dir="{dir}""#)),
            "the page must carry lang/dir: {body:.200}"
        );
        // The English catalog always loads: the runtime reads its fallback
        // strings from it, so a page that loaded only the served catalog would
        // render untranslated keys as their key names. The shared helper owns
        // what counts as a catalog; every page's generated locale list is
        // asserted in `template.rs`.
        let scripts = crate::node_manager::template::catalog_scripts(body);
        if lang == "en" {
            assert_eq!(scripts, ["en.js"], "English is its own fallback");
        } else {
            assert_eq!(
                scripts,
                ["en.js", format!("{lang}.js").as_str()],
                "one fallback catalog, then the served one"
            );
        }
        assert!(
            !body.contains("%%"),
            "no template token may survive: {body:.200}"
        );
    }

    /// A negotiated page may not be stored or replayed by a shared cache.
    fn assert_not_cacheable(headers: &axum::http::HeaderMap) {
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store"),
            "a negotiated page must not be stored"
        );
        let vary = headers
            .get(axum::http::header::VARY)
            .and_then(|value| value.to_str().ok())
            .expect("a negotiated page must name its Vary fields")
            .to_ascii_lowercase();
        for field in ["cookie", "accept-language"] {
            assert!(vary.contains(field), "Vary must name {field}: {vary}");
        }
    }

    #[test]
    fn templated_page_resolves_the_cookie_then_accept_language() {
        on_wide_stack(|| {
            block_on(async {
                let _fixture = UiLocaleFixture::new("cookie", None, true);
                let router = test_router();
                let session = login_cookie(&router).await;

                let (status, headers, body) = send(
                    router.clone(),
                    page_request("/help.html", &[session.as_str(), "lqos_lang=es"]),
                    &[],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);
                // The shell is composed per request (role, status, locale); it
                // carries no `Vary` because `no-store` already keeps every cache
                // out of it.
                assert_eq!(
                    headers
                        .get(axum::http::header::CACHE_CONTROL)
                        .and_then(|value| value.to_str().ok()),
                    Some("no-store"),
                    "a composed page must not be stored"
                );

                let (status, headers, body) = send(
                    router.clone(),
                    page_request("/help.html", &[session.as_str()]),
                    &[],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("en", "ltr", &headers, &body);

                let (status, headers, body) = send(
                    router,
                    page_request("/help.html", &[session.as_str()]),
                    &[("accept-language", "es-MX,es;q=0.9,en;q=0.8")],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);
            })
        });
    }

    #[test]
    fn config_language_is_the_node_default_and_the_cookie_wins() {
        on_wide_stack(|| {
            block_on(async {
                let _fixture = UiLocaleFixture::new("config", Some("es"), true);
                let router = test_router();
                let session = login_cookie(&router).await;

                let (status, headers, body) = send(
                    router.clone(),
                    page_request("/help.html", &[session.as_str()]),
                    &[],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);

                let (status, headers, body) = send(
                    router,
                    page_request("/help.html", &[session.as_str(), "lqos_lang=en"]),
                    &[],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("en", "ltr", &headers, &body);
            })
        });
    }

    #[test]
    fn unknown_config_language_counts_as_absent() {
        on_wide_stack(|| {
            block_on(async {
                let _fixture = UiLocaleFixture::new("config-unknown", Some("de"), true);
                let router = test_router();
                let session = login_cookie(&router).await;

                let (status, headers, body) = send(
                    router,
                    page_request("/help.html", &[session.as_str()]),
                    &[("accept-language", "es;q=0.9")],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);
            })
        });
    }

    /// A sender may split `Accept-Language` across field lines; both lines are
    /// one list, so the second must still be read.
    #[test]
    fn split_accept_language_field_lines_are_joined() {
        on_wide_stack(|| {
            block_on(async {
                let _fixture = UiLocaleFixture::new("split", None, true);
                let router = test_router();
                let session = login_cookie(&router).await;

                let (status, headers, body) = send(
                    router,
                    page_request("/help.html", &[session.as_str()]),
                    &[("accept-language", "de"), ("accept-language", "es")],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);
            })
        });
    }

    #[test]
    fn standalone_first_run_page_carries_the_locale_substitutions() {
        on_wide_stack(|| {
            block_on(async {
                let _fixture = UiLocaleFixture::new("standalone", None, false);
                let router = test_router();

                let (status, headers, body) = send(
                    router.clone(),
                    page_request("/first-run.html", &[]),
                    &[("accept-language", "es-MX,es;q=0.9")],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);
                assert_not_cacheable(&headers);

                // The control this page carries writes `lqos_lang`; the reload
                // that follows is a fresh request, so the server has to resolve
                // that cookie into the same language.
                let (status, headers, body) = send(
                    router,
                    page_request("/first-run.html", &["lqos_lang=es"]),
                    &[],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);
            })
        });
    }

    /// The page every unauthenticated operator sees gets the same substitutions,
    /// negotiated from the same headers: the fixture has users, but no session.
    #[test]
    fn standalone_login_page_carries_the_locale_substitutions() {
        on_wide_stack(|| {
            block_on(async {
                let _fixture = UiLocaleFixture::new("login", None, true);
                let router = test_router();

                let (status, headers, body) = send(
                    router.clone(),
                    page_request("/login.html", &[]),
                    &[("accept-language", "es-MX,es;q=0.9")],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);
                assert_not_cacheable(&headers);

                // Same round trip as the first-run page: the control's cookie,
                // not the browser's headers, decides the composing language.
                let (status, headers, body) = send(
                    router,
                    page_request("/login.html", &["lqos_lang=es"]),
                    &[],
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_locale_render("es", "ltr", &headers, &body);
            })
        });
    }
    // ---------------------------------------------------------------------
    // MCP OAuth (step C): the browser flow, the token plane, and the mount.
    // ---------------------------------------------------------------------

    /// The origin the fixtures declare. Deliberately not a listener address: the
    /// issuer, the resource identifier and the consent form's origin check all
    /// come from configuration, so a forged `Host` can never decide who is
    /// trusted.
    const OAUTH_ORIGIN: &str = "https://qos.test";
    /// The one redirect URI the fixtures allow.
    const OAUTH_REDIRECT: &str = "https://client.example/cb";
    /// The account, password and predicate the fixtures create. ReadOnly is the
    /// interesting role: the lowest privilege available must still read.
    const OAUTH_USER: &str = "operator";
    const OAUTH_PASSWORD: &str = "correct-horse-battery";
    /// The PKCE verifier the flow uses (RFC 7636 section 4.1 legal characters).
    const PKCE_VERIFIER: &str = "abcdefghijklmnopqrstuvwxyz0123456789-._~ABCDEF";
    /// The client identifier the flow uses: any non-empty string, per the
    /// configured deployment.
    const OAUTH_CLIENT: &str = "hermes-mcp";

    fn percent_encode(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        for byte in value.as_bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    out.push(*byte as char);
                }
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out
    }

    fn form_body(pairs: &[(&str, &str)]) -> String {
        pairs
            .iter()
            .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
            .collect::<Vec<_>>()
            .join("&")
    }

    fn pkce_challenge(verifier: &str) -> String {
        use base64::Engine;
        let digest = <sha2::Sha256 as sha2::Digest>::digest(verifier.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
    }

    /// The `value` of `name` in a rendered form, exactly as a browser would read
    /// it: the five entities the pages escape are decoded back.
    fn hidden(html: &str, name: &str) -> String {
        let needle = format!("name=\"{name}\" value=\"");
        let start = html
            .find(&needle)
            .unwrap_or_else(|| panic!("the page carries {name}: {html}"))
            + needle.len();
        let rest = &html[start..];
        let end = rest.find('"').expect("the attribute is terminated");
        rest[..end]
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
    }

    /// The `code` parameter of a client redirect.
    fn code_of(location: &str) -> String {
        let query = location
            .split_once('?')
            .map(|(_, query)| query)
            .unwrap_or_else(|| panic!("the redirect carries a query: {location}"));
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("code="))
            .unwrap_or_else(|| panic!("the redirect carries a code: {location}"))
            .to_string()
    }

    /// One temp `lqos.conf` carrying an API key, `[mcp_oauth]` and one web
    /// account.
    struct OAuthFixture {
        temp: TempLqosConfig,
        api_key: String,
        origin: String,
    }

    impl OAuthFixture {
        fn new(label: &str, origin: &str) -> Self {
            let (record, creation) = crate::node_manager::local_api::local_api_keys::build_key(
                &lqos_config::Config::default(),
                "ext",
                uuid::Uuid::nil(),
                &[7_u8; crate::node_manager::local_api::local_api_keys::KEY_RANDOM_BYTES],
                1,
            )
            .expect("mint a test API key");
            let api_key = creation.api_key;
            let oauth_section = format!(
                "\n[mcp_oauth]\npublic_url = \"{origin}\"\nredirect_uris = [\"{OAUTH_REDIRECT}\"]\n"
            );
            let temp = TempLqosConfig::new(label, |dir| {
                let with_key = example_config_with_key(dir, &record);
                format!("{with_key}{oauth_section}")
            });

            let mut users = lqos_config::WebUsers::load_or_create().expect("create the users file");
            users
                .add_or_update_user(OAUTH_USER, OAUTH_PASSWORD, lqos_config::UserRole::ReadOnly)
                .expect("add the test account");
            crate::node_manager::auth::invalidate_auth_cache();

            Self {
                temp,
                api_key,
                origin: origin.to_string(),
            }
        }

        fn oauth(&self) -> crate::node_manager::mcp_oauth::McpOAuth {
            let config = load_config().expect("the test config loads");
            crate::node_manager::mcp_oauth::McpOAuth::from_config(config.as_ref())
        }

        fn app(&self) -> Router {
            test_router_with_oauth(sentinel_api_state(), self.oauth())
        }

        fn resource(&self) -> String {
            format!("{}{}", self.origin, lqos_api::mcp_docs::MCP_MOUNT.as_str())
        }

        /// The authorize request, with any parameter overridden or added.
        fn authorize_url(&self, overrides: &[(&str, &str)]) -> String {
            let challenge = pkce_challenge(PKCE_VERIFIER);
            let prototype = [
                ("response_type", "code"),
                ("client_id", OAUTH_CLIENT),
                ("redirect_uri", OAUTH_REDIRECT),
                ("state", "state-1234"),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("scope", "libreqos.read"),
            ];
            let resource = self.resource();
            let mut params: Vec<(String, String)> = prototype
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect();
            params.push(("resource".to_string(), resource));
            for (key, value) in overrides {
                match params.iter_mut().find(|(existing, _)| existing == key) {
                    Some(slot) => slot.1 = value.to_string(),
                    None => params.push((key.to_string(), value.to_string())),
                }
            }
            let query = params
                .iter()
                .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
                .collect::<Vec<_>>()
                .join("&");
            format!("/oauth/mcp/authorize?{query}")
        }
    }

    /// The daemon's own answer shape for the flow: a state whose tools need no
    /// running dataplane.
    fn sentinel_api_state() -> std::sync::Arc<lqos_api::api::ApiState> {
        lqos_api::api::ApiState::new(
            crate::node_manager::local_api::cpu_workers::topology_cell(),
            sentinel_system_usage,
            circuit_name_directory,
            sentinel_ap_polling,
            sentinel_identify_inventory,
            Default::default(),
        )
    }

    /// One request, with or without a body, returning the status, the headers and
    /// the body: the single place a test request is executed.
    async fn send_body(
        router: Router,
        builder: axum::http::request::Builder,
        body: String,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        use tower::ServiceExt;

        // Generous on purpose: the served spec is ~400 KB and the vendored
        // Swagger UI bundle ~1.4 MB, so a tight cap would fail on the docs
        // surface rather than on a wrong answer.
        const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

        let response = router
            .oneshot(
                builder
                    .body(axum::body::Body::from(body))
                    .expect("well-formed request"),
            )
            .await
            .expect("the router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), MAX_BODY_BYTES)
            .await
            .expect("body");
        (status, headers, String::from_utf8_lossy(&body).to_string())
    }

    /// A `GET`, optionally carrying one session cookie.
    async fn get_page(
        app: Router,
        path: &str,
        cookie: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut builder = axum::http::Request::builder().uri(path);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        send_body(app, builder, String::new()).await
    }

    /// A `POST` of an urlencoded form, with the listener address a browser would
    /// have come from.
    async fn post_form(
        app: Router,
        path: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut builder = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri(path)
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                41000,
            ))));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        send_body(app, builder, body).await
    }

    /// Signs in through the OAuth login step and returns the session cookie.
    async fn oauth_sign_in(app: Router, return_to: &str) -> String {
        let body = form_body(&[
            ("username", OAUTH_USER),
            ("password", OAUTH_PASSWORD),
            ("return_to", return_to),
        ]);
        let (status, headers, page) = post_form(app, "/oauth/mcp/login", &[], body).await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "the OAuth login redirects back to the request: {page}"
        );
        assert_eq!(
            headers
                .get("location")
                .and_then(|value| value.to_str().ok()),
            Some(return_to),
            "the login resumes the identical authorization request"
        );
        let cookie = headers
            .get(axum::http::header::SET_COOKIE)
            .expect("the login sets a session cookie")
            .to_str()
            .expect("the cookie is ASCII")
            .split(';')
            .next()
            .expect("cookie pair")
            .to_string();
        assert!(
            cookie.starts_with("User-Token="),
            "the OAuth login issues the same session cookie as /doLogin: {cookie}"
        );
        cookie
    }

    /// `GET /oauth/mcp/authorize` with a session, returning the consent page.
    async fn consent_page(app: Router, authorize_url: &str, cookie: &str) -> (String, String) {
        let (status, _, page) = get_page(app, authorize_url, Some(cookie)).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the authorize endpoint renders consent: {page}"
        );
        (hidden(&page, "pending_id"), hidden(&page, "csrf"))
    }

    /// The whole browser flow, returning the client redirect's `Location`.
    ///
    /// `client` is the identifier the consent page must show: the trimmed
    /// spelling of whatever `authorize_url` carries, which is the value the
    /// deployment registered.
    async fn authorization_redirect(app: Router, authorize_url: &str, client: &str) -> String {
        // 1. No session: the login form, carrying the request to resume.
        let (status, _, page) = get_page(app.clone(), authorize_url, None).await;
        assert_eq!(status, StatusCode::OK, "the login form is rendered: {page}");
        assert!(
            page.contains("name=\"password\""),
            "the first step asks for a password: {page}"
        );
        assert_eq!(
            hidden(&page, "return_to"),
            authorize_url,
            "the form resumes the identical request"
        );

        let cookie = oauth_sign_in(app.clone(), &hidden(&page, "return_to")).await;

        // 2. With a session: the consent form.
        let (pending, csrf) = consent_page(app.clone(), authorize_url, &cookie).await;
        let (_, _, page) = get_page(app.clone(), authorize_url, Some(&cookie)).await;
        assert!(
            page.contains("libreqos.read") && page.contains(client),
            "the consent page names the client and the scope: {page}"
        );

        // 3. Consent, from this deployment's own origin.
        let body = form_body(&[
            ("pending_id", pending.as_str()),
            ("csrf", csrf.as_str()),
            ("action", "allow"),
        ]);
        let (status, headers, page) = post_form(
            app,
            "/oauth/mcp/consent",
            &[("origin", OAUTH_ORIGIN), ("cookie", cookie.as_str())],
            body,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "consent redirects to the client: {page}"
        );
        headers
            .get("location")
            .and_then(|value| value.to_str().ok())
            .expect("the redirect carries the code")
            .to_string()
    }

    /// Redeems a code at the token endpoint.
    async fn exchange_code(
        app: Router,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
        resource: &str,
    ) -> (StatusCode, serde_json::Value) {
        let body = form_body(&[
            ("grant_type", "authorization_code"),
            ("client_id", OAUTH_CLIENT),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
            ("resource", resource),
        ]);
        let (status, _, body) = post_form(app, "/oauth/mcp/token", &[], body).await;
        let json =
            serde_json::from_str(&body).unwrap_or_else(|_| serde_json::json!({ "raw": body }));
        (status, json)
    }

    /// The JSON-RPC message an SSE answer carries.
    async fn sse_payload(response: reqwest::Response) -> serde_json::Value {
        let body = tokio::time::timeout(std::time::Duration::from_secs(15), response.text())
            .await
            .expect("the stream ends")
            .expect("the body reads");
        let data = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .find(|data| !data.is_empty())
            .unwrap_or_else(|| panic!("the answer is an SSE message, got: {body}"));
        serde_json::from_str(data)
            .unwrap_or_else(|error| panic!("the SSE data is JSON ({error}): {data}"))
    }

    /// The MCP `initialize` request the transport answers once authorized.
    const MCP_INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"oauth-flow-test","version":"1.0"}}}"#;

    /// The MCP tool call the flow makes once its token is accepted.
    const MCP_TOOLS_CALL: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libreqos_identify","arguments":{"query":"sentinel"}}}"#;

    /// A `POST` to the MCP mount carrying `authorization`, if any.
    fn mcp_request(authorization: Option<&str>) -> axum::http::request::Builder {
        let builder = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri(lqos_api::mcp_docs::MCP_MOUNT.as_str())
            .header("host", "lqosd.test:9123")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18");
        match authorization {
            Some(value) => builder.header("authorization", value),
            None => builder,
        }
    }

    /// Step C's primary acceptance: authorize, sign in, consent, redeem the code
    /// with PKCE, and call a tool with the resulting token — all of it over a real
    /// loopback listener and the daemon's real `build_router()`.
    #[test]
    fn the_oauth_flow_authorizes_a_tool_call_over_a_real_listener() {
        on_wide_stack(|| {
            block_on(async {
                // Bind first: the configured origin must be the address the client
                // actually reaches, because nothing here would derive it from a
                // request's `Host`.
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind a port");
                let address = listener.local_addr().expect("the listener has an address");
                let origin = format!("http://{address}");
                let fixture = OAuthFixture::new("oauth-e2e", &origin);
                let router = test_router_with_oauth(sentinel_api_state(), fixture.oauth());
                tokio::spawn(async move {
                    let _ = axum::serve(
                        listener,
                        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                    )
                    .await;
                });

                // The daemon installs the process-wide rustls provider in
                // `main`; a test binary has to do it before reqwest builds a
                // client (the request itself is plain HTTP).
                lqos_utils::rustls::ensure_rustls_crypto_provider()
                    .expect("install the rustls provider");
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .expect("an HTTP client");
                let url = |path: &str| format!("{origin}{path}");

                // Discovery: both documents answer, unauthenticated.
                let response = client
                    .get(url("/.well-known/oauth-authorization-server"))
                    .send()
                    .await
                    .expect("the metadata document answers");
                assert_eq!(response.status(), StatusCode::OK);
                let metadata: serde_json::Value =
                    response.json().await.expect("the document is JSON");
                assert_eq!(metadata["issuer"], origin);
                assert_eq!(
                    metadata["authorization_endpoint"],
                    format!("{origin}/oauth/mcp/authorize")
                );

                let response = client
                    .get(url(&lqos_api::mcp_docs::protected_resource_metadata_path()))
                    .send()
                    .await
                    .expect("the resource document answers");
                assert_eq!(response.status(), StatusCode::OK);
                let resource: serde_json::Value =
                    response.json().await.expect("the document is JSON");
                assert_eq!(resource["resource"], fixture.resource());

                // 1. The authorize request, without a session.
                let authorize_url = fixture.authorize_url(&[]);
                let response = client
                    .get(url(&authorize_url))
                    .send()
                    .await
                    .expect("the authorize endpoint answers");
                assert_eq!(response.status(), StatusCode::OK);
                let page = response.text().await.expect("the form is text");
                let return_to = hidden(&page, "return_to");

                // 2. The OAuth login step.
                let response = client
                    .post(url("/oauth/mcp/login"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(form_body(&[
                        ("username", OAUTH_USER),
                        ("password", OAUTH_PASSWORD),
                        ("return_to", return_to.as_str()),
                    ]))
                    .send()
                    .await
                    .expect("the login step answers");
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                let cookie = response
                    .headers()
                    .get("set-cookie")
                    .expect("the login sets a cookie")
                    .to_str()
                    .expect("ASCII")
                    .split(';')
                    .next()
                    .expect("pair")
                    .to_string();

                // 3. Consent.
                let response = client
                    .get(url(&authorize_url))
                    .header("cookie", &cookie)
                    .send()
                    .await
                    .expect("the consent form answers");
                assert_eq!(response.status(), StatusCode::OK);
                let page = response.text().await.expect("the form is text");
                let body = form_body(&[
                    ("pending_id", hidden(&page, "pending_id").as_str()),
                    ("csrf", hidden(&page, "csrf").as_str()),
                    ("action", "allow"),
                ]);
                let response = client
                    .post(url("/oauth/mcp/consent"))
                    .header("origin", origin.as_str())
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(body)
                    .send()
                    .await
                    .expect("consent answers");
                let consent_status = response.status();
                let consent_headers = response.headers().clone();
                if consent_status != StatusCode::SEE_OTHER {
                    let body = response.text().await.unwrap_or_default();
                    panic!("consent answered {consent_status}: {body}");
                }
                let location = consent_headers
                    .get("location")
                    .expect("the redirect carries the code")
                    .to_str()
                    .expect("ASCII")
                    .to_string();
                assert!(
                    location.starts_with(OAUTH_REDIRECT),
                    "the code goes to the registered redirect: {location}"
                );

                // 4. The token endpoint.
                let response = client
                    .post(url("/oauth/mcp/token"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(form_body(&[
                        ("grant_type", "authorization_code"),
                        ("client_id", OAUTH_CLIENT),
                        ("code", code_of(&location).as_str()),
                        ("redirect_uri", OAUTH_REDIRECT),
                        ("code_verifier", PKCE_VERIFIER),
                        ("resource", fixture.resource().as_str()),
                    ]))
                    .send()
                    .await
                    .expect("the token endpoint answers");
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response
                        .headers()
                        .get("cache-control")
                        .and_then(|value| value.to_str().ok()),
                    Some("no-store"),
                    "RFC 6749 section 5.1: a token response is never cached"
                );
                let token: serde_json::Value = response.json().await.expect("a token response");
                let access_token = token["access_token"]
                    .as_str()
                    .expect("the response carries an access token")
                    .to_string();
                assert_eq!(token["token_type"], "Bearer");
                assert_eq!(token["expires_in"], 900);
                assert!(
                    token.get("refresh_token").is_none(),
                    "refresh tokens are off: {token}"
                );

                // 5. The MCP handshake and a tool call, with that token and no
                // key. This is the legacy session path, which streams the answer
                // as SSE (the revision it serves requires it).
                let response = client
                    .post(url(lqos_api::mcp_docs::MCP_MOUNT.as_str()))
                    .header("authorization", format!("Bearer {access_token}"))
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(MCP_INITIALIZE)
                    .send()
                    .await
                    .expect("initialize answers");
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "the token opens a session"
                );
                let session = response
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
                    .expect("initialize opens a session");
                let greeting = sse_payload(response).await;
                assert_eq!(greeting["result"]["serverInfo"]["name"], "libreqos");

                let response = client
                    .post(url(lqos_api::mcp_docs::MCP_MOUNT.as_str()))
                    .header("authorization", format!("Bearer {access_token}"))
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("mcp-session-id", &session)
                    .body(MCP_TOOLS_CALL)
                    .send()
                    .await
                    .expect("tools/call answers");
                assert_eq!(response.status(), StatusCode::OK);
                let answer = sse_payload(response).await;
                assert!(
                    answer.get("error").is_none(),
                    "the tool call succeeds: {answer}"
                );
                let text = answer["result"].to_string();
                assert!(
                    text.contains(SENTINEL_IDENTIFY_SITE) || text.contains("test_stub_circuit"),
                    "the tool answered from the daemon's own inventory: {answer}"
                );

                // And the same session is refused once the token is revoked: the
                // boundary runs on every request, not only on the handshake.
                let body = form_body(&[
                    ("client_id", OAUTH_CLIENT),
                    ("token", access_token.as_str()),
                ]);
                let response = client
                    .post(url("/oauth/mcp/revoke"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(body)
                    .send()
                    .await
                    .expect("revocation answers");
                assert_eq!(response.status(), StatusCode::OK);
                let response = client
                    .post(url(lqos_api::mcp_docs::MCP_MOUNT.as_str()))
                    .header("authorization", format!("Bearer {access_token}"))
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("mcp-session-id", &session)
                    .body(MCP_TOOLS_CALL)
                    .send()
                    .await
                    .expect("the mount answers");
                assert_eq!(
                    response.status(),
                    StatusCode::UNAUTHORIZED,
                    "a revoked token closes the session it opened"
                );
            })
        });
    }

    /// Redemption is bound to the redirect URI the authorization request used, and
    /// an Admin account gains nothing the read scope did not already give: both
    /// roles reach the same tools.
    #[test]
    fn redemption_is_bound_to_its_redirect_uri_and_admin_reads_the_same_scope() {
        on_wide_stack(|| {
            block_on(async {
                let fixture = OAuthFixture::new("oauth-redirect-binding", OAUTH_ORIGIN);
                let app = fixture.app();
                let resource = fixture.resource();
                let authorize_url = fixture.authorize_url(&[]);

                // An admin, promoted before the flow so the session carries the new
                // epoch.
                let mut users =
                    lqos_config::WebUsers::load_or_create().expect("the users file is readable");
                users
                    .add_or_update_user(OAUTH_USER, OAUTH_PASSWORD, lqos_config::UserRole::Admin)
                    .expect("promote the account");
                crate::node_manager::auth::invalidate_auth_cache();

                let location =
                    authorization_redirect(app.clone(), &authorize_url, OAUTH_CLIENT).await;
                let code = code_of(&location);

                // A different redirect URI cannot redeem the code it was issued for,
                // even one this deployment would have accepted on its own.
                let (status, json) = exchange_code(
                    app.clone(),
                    &code,
                    PKCE_VERIFIER,
                    "https://client.example/other",
                    &resource,
                )
                .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
                assert_eq!(json["error"], "invalid_grant");

                // The code survives that refusal: only a correct redemption takes it.
                let (status, json) =
                    exchange_code(app.clone(), &code, PKCE_VERIFIER, OAUTH_REDIRECT, &resource)
                        .await;
                assert_eq!(status, StatusCode::OK, "{json}");
                let token = json["access_token"]
                    .as_str()
                    .expect("an access token")
                    .to_string();

                let (status, _, body) = send_body(
                    app.clone(),
                    mcp_request(Some(&format!("Bearer {token}"))),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "an admin account reads through the same scope: {body}"
                );
            })
        });
    }

    /// Without `[mcp_oauth]` the authorization-server paths 404 and the key still
    /// works, so an operator who never configures OAuth loses nothing.
    #[test]
    fn oauth_is_absent_when_unconfigured() {
        on_wide_stack(|| {
            block_on(async {
                let config = ApiKeyConfig::new("oauth-disabled");
                let router = test_router();

                for path in [
                    "/.well-known/oauth-authorization-server".to_string(),
                    lqos_api::mcp_docs::PROTECTED_RESOURCE_METADATA_PREFIX.to_string(),
                    lqos_api::mcp_docs::protected_resource_metadata_path(),
                    "/oauth/mcp/authorize?response_type=code&client_id=x".to_string(),
                    "/oauth/mcp/token".to_string(),
                ] {
                    let (status, _, _) = send(
                        router.clone(),
                        axum::http::Request::builder().uri(&path),
                        &[],
                    )
                    .await;
                    assert_eq!(status, StatusCode::NOT_FOUND, "{path} must be absent");
                }

                // The mount is unchanged: key in, 200; no key, 401 and the key-only
                // body (there is no authorization server to name in a challenge).
                let (status, _, body) = send_body(
                    router.clone(),
                    mcp_request(Some(&format!("Bearer {}", config.api_key()))),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "the key still authorizes: {body}");

                let (status, headers, body) =
                    send_body(router, mcp_request(None), MCP_INITIALIZE.to_string()).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert!(
                    headers.get("www-authenticate").is_none(),
                    "an unconfigured deployment names no authorization server"
                );
                assert!(
                    !body.contains("<html"),
                    "the refusal is JSON, never the login page: {body}"
                );
            })
        });
    }

    /// Every refusal the token plane can produce, and the mount's own answer to a
    /// token that carries the wrong scope.
    #[test]
    fn the_token_plane_refuses_a_replayed_code_a_wrong_verifier_and_a_bad_redirect() {
        on_wide_stack(|| {
            block_on(async {
                let fixture = OAuthFixture::new("oauth-token-plane", OAUTH_ORIGIN);
                let app = fixture.app();
                let resource = fixture.resource();

                // A client this deployment has never seen cannot redeem anything:
                // the token endpoint answers `invalid_client`, which is also the
                // answer a wrong registration would get.
                let (status, json) = exchange_code(
                    app.clone(),
                    "not-a-code",
                    PKCE_VERIFIER,
                    OAUTH_REDIRECT,
                    &resource,
                )
                .await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
                assert_eq!(json["error"], "invalid_client");

                // Once the client is registered by an authorization request, a code
                // that was never issued is `invalid_grant` instead.
                let authorize_url = fixture.authorize_url(&[]);
                let (status, _, _) = get_page(app.clone(), &authorize_url, None).await;
                assert_eq!(status, StatusCode::OK);
                let (status, json) = exchange_code(
                    app.clone(),
                    "not-a-code",
                    PKCE_VERIFIER,
                    OAUTH_REDIRECT,
                    &resource,
                )
                .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
                assert_eq!(json["error"], "invalid_grant");

                // A refresh grant is answered as unimplemented rather than as a
                // malformed code redemption: refresh tokens are off.
                let body = form_body(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", OAUTH_CLIENT),
                    ("refresh_token", "whatever"),
                ]);
                let (status, _, body) = post_form(app.clone(), "/oauth/mcp/token", &[], body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert!(
                    body.contains("unsupported_grant_type"),
                    "refresh is refused as unimplemented: {body}"
                );

                // The resource this deployment does not serve is `invalid_target`.
                let body = form_body(&[
                    ("grant_type", "authorization_code"),
                    ("client_id", OAUTH_CLIENT),
                    ("code", "not-a-code"),
                    ("code_verifier", PKCE_VERIFIER),
                    ("resource", "https://elsewhere.example/api"),
                ]);
                let (status, _, body) = post_form(app.clone(), "/oauth/mcp/token", &[], body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert!(
                    body.contains("invalid_target"),
                    "a foreign resource is refused: {body}"
                );
                drop(fixture);
            })
        });
    }

    /// The browser flow's own refusals: a foreign origin, a wrong CSRF value, a
    /// replayed consent form, a redirect outside the allowlist, and a scope the
    /// deployment does not issue.
    #[test]
    fn the_consent_step_refuses_a_foreign_origin_a_replay_and_a_bad_request() {
        on_wide_stack(|| {
            block_on(async {
                let fixture = OAuthFixture::new("oauth-consent", OAUTH_ORIGIN);
                let app = fixture.app();
                let authorize_url = fixture.authorize_url(&[]);

                // A redirect URI outside the allowlist is refused directly: never a
                // redirect to a URI this deployment has not been told about.
                let bad_redirect =
                    fixture.authorize_url(&[("redirect_uri", "https://evil.example/cb")]);
                let (status, headers, body) = get_page(app.clone(), &bad_redirect, None).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
                assert!(
                    headers.get("location").is_none(),
                    "an unvalidated redirect_uri is never redirected to"
                );
                assert!(!body.contains("<html"), "the refusal is JSON: {body}");

                // A scope the deployment does not issue is refused at the
                // authorization endpoint (RFC 6749 section 4.1.2.1 allows a
                // redirect here, since client and redirect URI are valid).
                let bad_scope = fixture.authorize_url(&[("scope", "libreqos.admin")]);
                let (status, _, _) = get_page(app.clone(), &bad_scope, None).await;
                assert_eq!(
                    status,
                    StatusCode::SEE_OTHER,
                    "an invalid scope is reported to the client"
                );

                // A request that names no resource is refused at the first step:
                // a code granted for nothing can never be redeemed for this
                // deployment's MCP resource, and the token endpoint may not widen
                // a grant.
                let no_resource = format!(
                    "/oauth/mcp/authorize?response_type=code&client_id={OAUTH_CLIENT}\
                     &redirect_uri={}&state=xyz&code_challenge={}&code_challenge_method=S256\
                     &scope=libreqos.read",
                    percent_encode(OAUTH_REDIRECT),
                    pkce_challenge(PKCE_VERIFIER),
                );
                let (status, _, body) = get_page(app.clone(), &no_resource, None).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
                assert!(body.contains("invalid_target"), "{body}");

                // A resource this deployment does not serve is refused too. Here
                // the request has already named a valid client and redirect, so
                // RFC 6749 section 4.1.2.1 requires the error to travel back to
                // that redirect rather than to the page.
                let foreign = fixture.authorize_url(&[("resource", "https://other.example/api")]);
                let (status, headers, body) = get_page(app.clone(), &foreign, None).await;
                assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
                let location = headers
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                    .expect("the refusal names its destination");
                assert!(location.starts_with(OAUTH_REDIRECT), "{location}");
                assert!(location.contains("error=invalid_target"), "{location}");

                // PKCE is mandatory: no challenge, no authorization.
                let no_pkce = fixture.authorize_url(&[("code_challenge", "")]);
                let (status, _, _) = get_page(app.clone(), &no_pkce, None).await;
                assert!(
                    status == StatusCode::BAD_REQUEST || status == StatusCode::SEE_OTHER,
                    "a request without PKCE is refused, got {status}"
                );

                // A real consent form, then its refusals.
                let (status, _, page) = get_page(app.clone(), &authorize_url, None).await;
                assert_eq!(status, StatusCode::OK);
                let cookie = oauth_sign_in(app.clone(), &hidden(&page, "return_to")).await;
                let (pending, csrf) = consent_page(app.clone(), &authorize_url, &cookie).await;

                // A foreign origin: refused before the pending record is spent.
                let body = form_body(&[
                    ("pending_id", pending.as_str()),
                    ("csrf", csrf.as_str()),
                    ("action", "allow"),
                ]);
                let (status, _, _) = post_form(
                    app.clone(),
                    "/oauth/mcp/consent",
                    &[
                        ("origin", "https://evil.example"),
                        ("cookie", cookie.as_str()),
                    ],
                    body.clone(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "a cross-site consent post is refused"
                );

                // A wrong CSRF value spends the form and mints nothing.
                let wrong = form_body(&[
                    ("pending_id", pending.as_str()),
                    ("csrf", "not-the-token"),
                    ("action", "allow"),
                ]);
                let (status, headers, _) = post_form(
                    app.clone(),
                    "/oauth/mcp/consent",
                    &[("origin", OAUTH_ORIGIN), ("cookie", cookie.as_str())],
                    wrong,
                )
                .await;
                assert_eq!(status, StatusCode::GONE);
                assert!(headers.get("location").is_none(), "nothing is minted");

                // The form is now spent: the same (valid) submission is refused.
                let (status, headers, _) = post_form(
                    app.clone(),
                    "/oauth/mcp/consent",
                    &[("origin", OAUTH_ORIGIN), ("cookie", cookie.as_str())],
                    body,
                )
                .await;
                assert_eq!(status, StatusCode::GONE, "a consent form is single use");
                assert!(headers.get("location").is_none(), "a replay mints nothing");
            })
        });
    }

    /// The full flow driven to a live token, then each way a live token stops
    /// being one: reuse of its code, a wrong verifier, revocation, an account
    /// change, and the deletion of the account.
    #[test]
    fn a_live_token_stops_working_when_its_code_is_reused_or_its_account_changes() {
        on_wide_stack(|| {
            block_on(async {
                let fixture = OAuthFixture::new("oauth-token-lifecycle", OAUTH_ORIGIN);
                let app = fixture.app();
                let resource = fixture.resource();
                let authorize_url = fixture.authorize_url(&[]);

                let location =
                    authorization_redirect(app.clone(), &authorize_url, OAUTH_CLIENT).await;
                let code = code_of(&location);

                // A wrong verifier cannot redeem the code, and does not consume it
                // (the PKCE check fails before the record is taken).
                let (status, json) = exchange_code(
                    app.clone(),
                    &code,
                    "wrong-verifier-entirely-0123456789abcdef",
                    OAUTH_REDIRECT,
                    &resource,
                )
                .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
                assert_eq!(json["error"], "invalid_grant");

                // The right verifier mints the token.
                let (status, json) =
                    exchange_code(app.clone(), &code, PKCE_VERIFIER, OAUTH_REDIRECT, &resource)
                        .await;
                assert_eq!(status, StatusCode::OK, "{json}");
                let token = json["access_token"]
                    .as_str()
                    .expect("an access token")
                    .to_string();

                // The token works on the mount.
                let (status, _, body) = send_body(
                    app.clone(),
                    mcp_request(Some(&format!("Bearer {token}"))),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "the minted token authorizes the mount: {body}"
                );

                // The code is single use, and a replayed code is treated as
                // evidence of compromise: the family it minted is revoked, so the
                // live token dies with it (OAuth 2.1 draft section 6.1).
                let (status, json) =
                    exchange_code(app.clone(), &code, PKCE_VERIFIER, OAUTH_REDIRECT, &resource)
                        .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
                assert_eq!(json["error"], "invalid_grant");
                let (status, _, _) = send_body(
                    app.clone(),
                    mcp_request(Some(&format!("Bearer {token}"))),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "a code replay revokes the token that code minted"
                );

                // A fresh flow, then revocation ends that token too.
                let location =
                    authorization_redirect(app.clone(), &authorize_url, OAUTH_CLIENT).await;
                let (status, json) = exchange_code(
                    app.clone(),
                    &code_of(&location),
                    PKCE_VERIFIER,
                    OAUTH_REDIRECT,
                    &resource,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{json}");
                let token = json["access_token"]
                    .as_str()
                    .expect("an access token")
                    .to_string();
                let (status, _, _) = send_body(
                    app.clone(),
                    mcp_request(Some(&format!("Bearer {token}"))),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "the second token authorizes the mount"
                );

                // Revocation ends it.
                let body = form_body(&[("client_id", OAUTH_CLIENT), ("token", token.as_str())]);
                let (status, _, _) = post_form(app.clone(), "/oauth/mcp/revoke", &[], body).await;
                assert_eq!(status, StatusCode::OK);
                let (status, headers, _) = send_body(
                    app.clone(),
                    mcp_request(Some(&format!("Bearer {token}"))),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "a revoked token is refused"
                );
                assert!(
                    headers.get("www-authenticate").is_some(),
                    "the refusal carries the challenge"
                );

                // A second flow, then an account change: the auth epoch moves, so
                // the live token is refused even though nothing revoked it.
                let location =
                    authorization_redirect(app.clone(), &authorize_url, OAUTH_CLIENT).await;
                let (status, json) = exchange_code(
                    app.clone(),
                    &code_of(&location),
                    PKCE_VERIFIER,
                    OAUTH_REDIRECT,
                    &resource,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{json}");
                let second = json["access_token"]
                    .as_str()
                    .expect("an access token")
                    .to_string();

                let mut users =
                    lqos_config::WebUsers::load_or_create().expect("the users file is readable");
                users
                    .add_or_update_user(
                        OAUTH_USER,
                        "a-different-password",
                        lqos_config::UserRole::ReadOnly,
                    )
                    .expect("change the account");
                crate::node_manager::auth::invalidate_auth_cache();

                let (status, _, _) = send_body(
                    app.clone(),
                    mcp_request(Some(&format!("Bearer {second}"))),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "an account change invalidates tokens minted before it"
                );

                // Deleting the account does the same, and a fresh token cannot even
                // be minted for it.
                let mut users =
                    lqos_config::WebUsers::load_or_create().expect("the users file is readable");
                users.remove_user(OAUTH_USER).expect("remove the account");
                crate::node_manager::auth::invalidate_auth_cache();
                let (status, _, _) = send_body(
                    app.clone(),
                    mcp_request(Some(&format!("Bearer {second}"))),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "a deleted account has no tokens"
                );
                let drop_fixture = fixture;
                drop(drop_fixture);
            })
        });
    }

    /// The mount's refusals: no credential, a cookie alone, a key, and the
    /// challenge a client is told to follow.
    #[test]
    fn the_mcp_mount_offers_the_oauth_challenge_and_still_accepts_a_key() {
        on_wide_stack(|| {
            block_on(async {
                let fixture = OAuthFixture::new("oauth-mount", OAUTH_ORIGIN);
                let app = fixture.app();

                // No credential: 401, JSON, and the RFC 9728 challenge.
                let (status, headers, body) =
                    send_body(app.clone(), mcp_request(None), MCP_INITIALIZE.to_string()).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                let challenge = headers
                    .get("www-authenticate")
                    .and_then(|value| value.to_str().ok())
                    .expect("the mount names its resource metadata");
                // The literal, not the production derivation: this header is the
                // URL an RFC 9728 client follows, so rebuilding it from the same
                // helper the server uses would move both sides of the assertion
                // together if that derivation were wrong.
                assert_eq!(
                    challenge,
                    "Bearer resource_metadata=\"https://qos.test/.well-known/oauth-protected-resource/api/v3/mcp\"",
                    "the served challenge is the documented metadata URL"
                );
                assert!(!body.contains("<html"), "the refusal is JSON: {body}");

                // A junk bearer is not a key and not a token.
                let (status, headers, _) = send_body(
                    app.clone(),
                    mcp_request(Some("Bearer not-a-credential")),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert!(headers.get("www-authenticate").is_some());

                // The key still works, through both header spellings.
                let bearer = format!("Bearer {}", fixture.api_key);
                let (status, _, _) = send_body(
                    app.clone(),
                    mcp_request(Some(&bearer)),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "Authorization: Bearer with a key");
                let (status, _, _) = send_body(
                    app.clone(),
                    mcp_request(None).header("x-bearer", fixture.api_key.clone()),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "x-bearer with a key");

                // A signed-in web session is still not an MCP credential.
                let (status, _, page) =
                    get_page(app.clone(), &fixture.authorize_url(&[]), None).await;
                assert_eq!(status, StatusCode::OK);
                let cookie = oauth_sign_in(app.clone(), &hidden(&page, "return_to")).await;
                let (status, _, _) = send_body(
                    app,
                    mcp_request(None).header("cookie", cookie),
                    MCP_INITIALIZE.to_string(),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "the session cookie alone never authorizes the mount"
                );
            })
        });
    }

    /// The OAuth routes answer outside the cookie `auth_layer`, so a protocol
    /// client never receives the node manager's HTML login page or a redirect to
    /// it, and the token endpoint answers JSON for every failure.
    #[test]
    fn the_oauth_routes_never_redirect_to_the_html_login() {
        on_wide_stack(|| {
            block_on(async {
                let fixture = OAuthFixture::new("oauth-no-html", OAUTH_ORIGIN);
                let app = fixture.app();

                // An unauthenticated request for a form: a 302 to /login.html would
                // mean the cookie layer caught a protocol route.
                let (status, headers, body) =
                    post_form(app.clone(), "/oauth/mcp/token", &[], String::new()).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
                assert!(
                    !headers
                        .get("location")
                        .and_then(|value| value.to_str().ok())
                        .is_some_and(|location| location.contains("login")),
                    "the token endpoint must not redirect to a login page"
                );
                assert!(
                    body.starts_with('{'),
                    "the token endpoint answers JSON: {body}"
                );

                // A GET on the token endpoint is a method error, not a redirect.
                let (status, headers, _) = get_page(app.clone(), "/oauth/mcp/token", None).await;
                assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
                assert!(headers.get("location").is_none());

                // The discovery documents are public and answer without a session.
                let (status, _, body) =
                    get_page(app, "/.well-known/oauth-authorization-server", None).await;
                assert_eq!(status, StatusCode::OK);
                assert!(body.contains("\"issuer\""));
            })
        });
    }

    // ---------------------------------------------------------------------
    // `/identify` inventory assembly (REV-T1): the loader the endpoint and the
    // MCP tool both read, driven through the real `lqos.conf` and the real
    // operator-view artifact rather than an injected callback.
    // ---------------------------------------------------------------------

    /// The daemon's own assembly returns exactly the operator view's sites and
    /// APs: the synthetic root, a circuit node and a nameless node are all dropped,
    /// and the ids and names come through trimmed.
    #[test]
    fn the_identify_inventory_is_the_operator_views_sites_and_aps() {
        let temp = TempLqosConfig::new("identify-inventory", example_config);
        let config = lqos_config::load_config().expect("the test config loads");
        let view = lqos_config::TopologyOperatorViewFile {
            schema_version: 1,
            source_generation: "identify-test".to_string(),
            nodes: vec![
                view_node("root", "Root", "site"),
                view_node("libreqos:test:node:site", "  Test Tower  ", "site"),
                view_node("libreqos:test:node:ap", "Test Tower AP", "ap"),
                view_node("libreqos:test:node:circuit", "Test Circuit", "circuit"),
                view_node("libreqos:test:node:nameless", "   ", "site"),
            ],
            ambiguous_base_names: Default::default(),
        };
        view.save(config.as_ref()).expect("save the operator view");

        let inventory = identify_inventory().expect("the inventory assembles");
        let sites: Vec<(String, String)> = inventory
            .sites
            .iter()
            .map(|site| (site.id.clone(), site.name.clone()))
            .collect();
        assert_eq!(
            sites,
            vec![
                (
                    "libreqos:test:node:site".to_string(),
                    "Test Tower".to_string()
                ),
                (
                    "libreqos:test:node:ap".to_string(),
                    "Test Tower AP".to_string()
                ),
            ],
            "exactly the site and the AP, with the root, the circuit and the \
             nameless node filtered out"
        );
        drop(temp);
    }

    /// An unreadable operator view is an error the caller reports, never an empty
    /// inventory that reads as "no such site".
    #[test]
    fn an_unreadable_operator_view_is_an_error_not_an_empty_inventory() {
        let temp = TempLqosConfig::new("identify-bad-view", example_config);
        let config = lqos_config::load_config().expect("the test config loads");
        let path = lqos_config::topology_operator_view_path(config.as_ref());
        std::fs::create_dir_all(path.parent().expect("the view has a parent"))
            .expect("create the topology state directory");
        std::fs::write(&path, "{ not json }").expect("write a malformed operator view");

        let Err(failure) = identify_inventory() else {
            panic!("a malformed view must fail, not answer an empty inventory");
        };
        assert!(
            failure.contains("operator view"),
            "the failure names the artifact: {failure}"
        );
        drop(temp);
    }

    /// An unreadable `/etc/lqos.conf` is equally an error: nothing can be assembled
    /// from a configuration this daemon cannot read.
    #[test]
    fn an_unreadable_config_is_an_error_not_an_empty_inventory() {
        let temp = TempLqosConfig::new("identify-bad-config", |_| {
            "this is not a lqos.conf {\n".to_string()
        });
        let Err(failure) = identify_inventory() else {
            panic!("a malformed config must fail, not answer an empty inventory");
        };
        assert!(
            failure.contains("lqos.conf"),
            "the failure names the config: {failure}"
        );
        drop(temp);
    }

    /// Anonymous authorize requests cannot exhaust the client ceiling, so
    /// spreading them over new identifiers cannot switch the OAuth surface off:
    /// the flow that follows the flood still completes.
    #[test]
    fn anonymous_authorize_requests_do_not_consume_the_client_budget() {
        on_wide_stack(|| {
            block_on(async {
                let fixture = OAuthFixture::new("oauth-anon-budget", OAUTH_ORIGIN);
                // The one handle the router uses, so the count below is the real
                // registry's.
                let oauth = fixture.oauth();
                let app = test_router_with_oauth(sentinel_api_state(), oauth.clone());

                // More distinct client identifiers than the ceiling allows, each
                // without a session: every one is answered the login form, and the
                // registry never grows past the ceiling.
                for index in 0..(65_u32) {
                    let authorize_url = fixture
                        .authorize_url(&[("client_id", &format!("anonymous-client-{index}"))]);
                    let (status, _, page) = get_page(app.clone(), &authorize_url, None).await;
                    assert_eq!(
                        status,
                        StatusCode::OK,
                        "an anonymous request is answered the login form: {page}"
                    );
                    assert!(
                        page.contains("name=\"password\""),
                        "the first step asks for a password: {page}"
                    );
                }
                // Every one of those identifiers registered, and the ones past the
                // ceiling displaced the unbacked entries before them: the count is
                // exactly the ceiling, not "at most" it (`<=` could never fail).
                assert_eq!(
                    oauth.registered_client_count().await,
                    crate::node_manager::mcp_oauth::MAX_CLIENTS,
                    "an anonymous flood fills the ceiling and stays there"
                );

                // The signed-in flow still completes, and its own client is
                // registered as account-backed — which is what stops the next
                // reclaim from taking it.
                let location =
                    authorization_redirect(app.clone(), &fixture.authorize_url(&[]), OAUTH_CLIENT)
                        .await;
                assert_eq!(
                    oauth.registered_client_count().await,
                    crate::node_manager::mcp_oauth::MAX_CLIENTS,
                    "the signed-in flow fits inside the ceiling by reclaiming an entry"
                );
                assert_eq!(
                    oauth.registered_client_is_authenticated(OAUTH_CLIENT).await,
                    Some(true),
                    "the signed-in flow's client is registered and marked account-backed"
                );
                let (status, json) = exchange_code(
                    app.clone(),
                    &code_of(&location),
                    PKCE_VERIFIER,
                    OAUTH_REDIRECT,
                    &fixture.resource(),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{json}");
                assert!(json["access_token"].is_string(), "{json}");
                drop(fixture);
            })
        });
    }

    /// A padded `client_id` is normalized once, so the identifier this deployment
    /// registers is the identifier the library looks the request up by — on both
    /// halves of the flow.
    ///
    /// Without that normalization `authorize` accepts the trimmed identifier and
    /// the library then looks up the untrimmed one, answering `invalid_request`
    /// only after the registration exists: an anonymous caller could leave
    /// registrations for identifiers no flow can complete.
    ///
    /// The signed-in half is the one that mints a grant: the consent step
    /// re-validates the PARAMETERS IT STORED, so a flow that stored the request as
    /// it arrived would answer `invalid_request` there, after the user approved.
    /// Driving the padded request through sign-in and consent is what pins the
    /// stored copy, not just the value the first step registered.
    #[test]
    fn a_padded_client_id_names_the_client_this_deployment_registers() {
        on_wide_stack(|| {
            block_on(async {
                let fixture = OAuthFixture::new("oauth-padded-client", OAUTH_ORIGIN);
                let oauth = fixture.oauth();
                let app = test_router_with_oauth(sentinel_api_state(), oauth.clone());

                let padded = fixture.authorize_url(&[("client_id", "  padded-client  ")]);
                let (status, _, page) = get_page(app.clone(), &padded, None).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "an anonymous request is answered the login form rather than \
                     refused as a client it never registered: {page}"
                );
                assert!(page.contains("name=\"password\""), "{page}");
                assert_eq!(
                    oauth
                        .registered_client_is_authenticated("padded-client")
                        .await,
                    Some(false),
                    "the trimmed identifier is what registered"
                );
                assert_eq!(
                    oauth
                        .registered_client_is_authenticated("  padded-client  ")
                        .await,
                    None,
                    "the untrimmed spelling never names a client"
                );

                // The same padded request, carried through sign-in and consent:
                // the stored parameters re-validate, so the approved request mints
                // a code instead of answering `invalid_request`.
                let location = authorization_redirect(app.clone(), &padded, "padded-client").await;
                assert!(
                    location.starts_with(OAUTH_REDIRECT),
                    "consent returns the code to the client: {location}"
                );
                assert_eq!(
                    oauth
                        .registered_client_is_authenticated("padded-client")
                        .await,
                    Some(true),
                    "the signed-in flow registered the trimmed identifier as account-backed"
                );
                assert!(
                    oauth
                        .registered_client_is_authenticated("  padded-client  ")
                        .await
                        .is_none(),
                    "the untrimmed spelling still names no client"
                );
                drop(fixture);
            })
        });
    }

    // ---------------------------------------------------------------------
    // The manual dev server behind `scripts/dev_mcp_ui.sh`.
    // ---------------------------------------------------------------------

    /// The loopback port the dev server binds when `LQOS_DEV_PORT` is unset.
    const DEV_SERVER_PORT: u16 = 9123;

    /// The dev server's demo account. Fixed because it exists only in the temp
    /// tree, and only while the server runs.
    const DEV_SERVER_USER: &str = "demo";
    const DEV_SERVER_PASSWORD: &str = "demo-password";

    /// The one OAuth redirect the dev server allowlists, so the browser flow
    /// has a client it can complete against.
    const DEV_SERVER_OAUTH_REDIRECT: &str = "http://127.0.0.1:7777/callback";

    /// The MCP `initialize` body the banner prints as a copy-paste curl.
    const DEV_MCP_INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"libreqos-dev","version":"1"}}}"#;

    /// The dev server's `/identify` inventory: three circuits (two with real
    /// IPv4 prefixes the exact-IP tier resolves), two sites and an AP. Every
    /// name and id is distinct, so both `/api/v3/identify` and the
    /// `libreqos_identify` MCP tool return a ranked list instead of one
    /// sentinel row.
    fn dev_server_identify_inventory() -> Result<lqos_api::api::IdentifyInventory, String> {
        use std::net::Ipv4Addr;

        let device = |circuit_id: &str, circuit_name: &str, ipv4: &[(&str, u32)]| {
            lqos_config::ShapedDevice {
                circuit_id: circuit_id.to_string(),
                circuit_name: circuit_name.to_string(),
                ipv4: ipv4
                    .iter()
                    .map(|(ip, prefix)| {
                        (
                            ip.parse::<Ipv4Addr>().expect("the sample IPv4 parses"),
                            *prefix,
                        )
                    })
                    .collect(),
                ..lqos_config::ShapedDevice::default()
            }
        };
        let mut circuits = lqos_config::ConfigShapedDevices::default();
        circuits.replace_with_new_data(vec![
            device("circ-north-ridge", "North Ridge Tower", &[("10.0.0.0", 24)]),
            device(
                "circ-north-retail",
                "North Ridge Retail",
                &[("10.0.1.0", 24)],
            ),
            device("circ-southgate", "Southgate Exchange", &[]),
        ]);
        Ok(lqos_api::api::IdentifyInventory {
            circuits: std::sync::Arc::new(circuits),
            sites: [
                ("libreqos:dev-server:node:11", "North Ridge"),
                ("libreqos:dev-server:node:12", "Southgate"),
                ("libreqos:dev-server:node:21", "North Ridge Rooftop AP"),
            ]
            .into_iter()
            .map(|(id, name)| lqos_api::api::IdentifySite {
                id: id.to_string(),
                name: name.to_string(),
            })
            .collect(),
        })
    }

    /// The dev server's sample Ethernet-cap advisories: a 10M circuit, a 100M
    /// circuit and a 100M topology node, over ids and names the sample inventory
    /// already carries. The UI's caps page, `/api/v3/ethernet_caps` and the MCP
    /// tool all read this one file.
    fn dev_server_ethernet_caps() -> lqos_config::CircuitEthernetMetadataFile {
        use lqos_config::{CircuitEthernetMetadata, CircuitEthernetMetadataFile, EthernetCapTargetKind};

        let circuit = |circuit_id: &str,
                       circuit_name: &str,
                       device_id: &str,
                       limiting_device: &str,
                       limiting_interface: &str,
                       negotiated_mbps: u64,
                       applied_mbps: f32| {
            CircuitEthernetMetadata {
                target_kind: EthernetCapTargetKind::Circuit,
                target_id: circuit_id.to_string(),
                target_name: circuit_name.to_string(),
                circuit_id: circuit_id.to_string(),
                circuit_name: circuit_name.to_string(),
                device_ids: vec![device_id.to_string()],
                source: "dev-server".to_string(),
                negotiated_ethernet_mbps: negotiated_mbps,
                requested_download_mbps: 1000.0,
                requested_upload_mbps: 1000.0,
                applied_download_mbps: applied_mbps,
                applied_upload_mbps: applied_mbps,
                auto_capped: true,
                limiting_device_name: Some(limiting_device.to_string()),
                limiting_interface_name: Some(limiting_interface.to_string()),
                ..CircuitEthernetMetadata::default()
            }
        };

        CircuitEthernetMetadataFile {
            circuits: vec![
                circuit(
                    "circ-north-ridge",
                    "North Ridge Tower",
                    "dev-north-ridge",
                    "North Ridge Tower radio",
                    "eth3",
                    10,
                    9.4,
                ),
                circuit(
                    "circ-north-retail",
                    "North Ridge Retail",
                    "dev-north-retail",
                    "North Ridge Retail switch",
                    "eth5",
                    100,
                    94.0,
                ),
                CircuitEthernetMetadata {
                    target_kind: EthernetCapTargetKind::Node,
                    target_id: "libreqos:dev-server:node:21".to_string(),
                    target_name: "North Ridge Rooftop AP".to_string(),
                    circuit_id: "libreqos:dev-server:node:21".to_string(),
                    circuit_name: "North Ridge Rooftop AP".to_string(),
                    source: "dev-server".to_string(),
                    negotiated_ethernet_mbps: 100,
                    requested_download_mbps: 900.0,
                    requested_upload_mbps: 900.0,
                    applied_download_mbps: 94.0,
                    applied_upload_mbps: 94.0,
                    auto_capped: true,
                    limiting_device_name: Some("North Ridge Rooftop radio".to_string()),
                    limiting_interface_name: Some("eth1".to_string()),
                    ..CircuitEthernetMetadata::default()
                },
            ],
        }
    }

    /// The dev server's mount state: the daemon's real handles for CPU topology,
    /// system usage and circuit names, the honest "no poller" AP snapshot, and
    /// the sample inventory above.
    fn dev_server_api_state() -> std::sync::Arc<lqos_api::api::ApiState> {
        lqos_api::api::ApiState::new(
            crate::node_manager::local_api::cpu_workers::topology_cell(),
            system_usage_snapshot,
            circuit_name_directory,
            sentinel_ap_polling,
            dev_server_identify_inventory,
            Default::default(),
        )
    }

    /// One temp runtime for the dev server: the `lqos.conf` with an API key and
    /// `[mcp_oauth]`, the pages the standalone route reads, the topology files
    /// that clear the onboarding gate, and the demo admin account.
    ///
    /// [`TempLqosConfig`] is what keeps all of it inside the temp tree: it owns
    /// `LQOS_CONFIG`/`LQOS_DIRECTORY`, clears the config cache, and removes the
    /// tree on drop.
    struct DevServerFixture {
        /// Held for its `Drop`; the server never gets that far, but a bind
        /// failure does.
        _temp: TempLqosConfig,
        api_key: String,
        state_dir: std::path::PathBuf,
    }

    impl DevServerFixture {
        /// `static_root` is the tree the router serves; the three pages the
        /// standalone routes read are copied from it into the runtime layout, so
        /// the shell and the login page always come from the same build.
        fn new(origin: &str, static_root: &Path) -> Self {
            let (record, creation) = crate::node_manager::local_api::local_api_keys::build_key(
                &lqos_config::Config::default(),
                "dev-server",
                uuid::Uuid::nil(),
                &[7_u8; crate::node_manager::local_api::local_api_keys::KEY_RANDOM_BYTES],
                1,
            )
            .expect("mint the dev server API key");
            let api_key = creation.api_key;
            let oauth_section = format!(
                "\n[mcp_oauth]\npublic_url = \"{origin}\"\nredirect_uris = [\"{DEV_SERVER_OAUTH_REDIRECT}\"]\n"
            );

            let temp = TempLqosConfig::new("dev-server", |dir| {
                // The standalone pages and the shell template are read from the
                // runtime layout, while every other asset is served from
                // `static_root`.
                let static_dir = dir.join("bin/static2");
                std::fs::create_dir_all(&static_dir).expect("create the served static dir");
                for page in ["template.html", "login.html", "first-run.html"] {
                    std::fs::copy(static_root.join(page), static_dir.join(page))
                        .unwrap_or_else(|error| panic!("copy {page} into the served tree: {error}"));
                }

                // Presence is the whole onboarding check: with both files
                // present, the authenticated landing page answers instead of
                // redirecting to /setup_runtime.html.
                std::fs::write(dir.join("network.json"), "{}\n").expect("seed network.json");
                std::fs::write(
                    dir.join("ShapedDevices.csv"),
                    "Circuit ID,Circuit Name,Parent Node,Interface,IPv4,IPv6,Download Min Mbps,Upload Min Mbps,Download Max Mbps,Upload Max Mbps,Comment\n",
                )
                .expect("seed ShapedDevices.csv");

                let keyed = example_config_with_key(dir, &record);
                format!("{keyed}{oauth_section}")
            });

            // The sample advisories live where the import writes them, inside
            // the temp tree, so the caps page, the API and the MCP tool read one
            // file.
            let config = load_config().expect("the dev server config loads");
            let caps_path = lqos_config::circuit_ethernet_metadata_path(config.as_ref());
            if let Some(parent) = caps_path.parent() {
                std::fs::create_dir_all(parent).expect("create the caps state dir");
            }
            std::fs::write(
                &caps_path,
                serde_json::to_vec_pretty(&dev_server_ethernet_caps())
                    .expect("serialize the sample Ethernet advisories"),
            )
            .expect("write the sample Ethernet advisories");

            let mut users = lqos_config::WebUsers::load_or_create().expect("create the users file");
            users
                .add_or_update_user(
                    DEV_SERVER_USER,
                    DEV_SERVER_PASSWORD,
                    lqos_config::UserRole::Admin,
                )
                .expect("add the demo admin account");
            crate::node_manager::auth::invalidate_auth_cache();

            Self {
                state_dir: temp.dir.clone(),
                _temp: temp,
                api_key,
            }
        }

        fn oauth(&self) -> crate::node_manager::mcp_oauth::McpOAuth {
            let config = load_config().expect("the dev server config loads");
            crate::node_manager::mcp_oauth::McpOAuth::from_config(config.as_ref())
        }
    }

    /// The loopback port the server binds: `LQOS_DEV_PORT`, or
    /// [`DEV_SERVER_PORT`]. Refuses a value that cannot be a port instead of
    /// silently falling back to the default.
    fn dev_server_port() -> u16 {
        let port = match std::env::var("LQOS_DEV_PORT") {
            Ok(raw) => raw.trim().parse::<u16>().unwrap_or_else(|_| {
                panic!("LQOS_DEV_PORT={raw:?} is not a TCP port; use a value in 1-65535")
            }),
            Err(std::env::VarError::NotPresent) => DEV_SERVER_PORT,
            Err(error) => panic!("LQOS_DEV_PORT is not readable: {error}"),
        };
        if port == 0 {
            panic!("LQOS_DEV_PORT=0 would bind an unpredictable port; name the port explicitly");
        }
        port
    }

    /// The static tree the dev server serves: the built copy when it exists,
    /// because that is the one carrying the page JS bundles; otherwise the
    /// in-tree source tree, which renders the shells without widgets.
    ///
    /// Returns the tree and whether the bundles were found.
    fn dev_server_static_root() -> (std::path::PathBuf, bool) {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let built = manifest.join("../../bin/static2");
        if built.join("index.js").is_file() {
            // Canonical so the banner names the tree without `../..`.
            return (built.canonicalize().unwrap_or(built), true);
        }
        (manifest.join("src/node_manager/static2"), false)
    }

    /// The banner the operator reads: every URL, both credentials, one
    /// copy-paste MCP handshake, the served static tree, and what this host
    /// cannot show without the daemon's bus.
    fn print_dev_server_banner(
        origin: &str,
        api_key: &str,
        state_dir: &Path,
        static_root: &Path,
        bundles_present: bool,
    ) {
        use std::io::Write;

        let initialize = DEV_MCP_INITIALIZE;
        let pad = "  ";
        let mcp_mount = lqos_api::mcp_docs::MCP_MOUNT.as_str();
        let resource_metadata = lqos_api::mcp_docs::protected_resource_metadata_path();
        let root_note = if bundles_present {
            "built tree: page JS bundles present"
        } else {
            "in-tree source: NO page JS bundles, so the shells render without widgets; \
             build them with src/src/rust/lqosd/copy_files.sh"
        };
        let banner = format!(
            "LibreQoS dev server: the real node manager router, loopback only\n\
             ===================================================================\n\
             UI landing        {origin}/index.html\n\
             UI login          {origin}/login.html\n\
             Login             {DEV_SERVER_USER} / {DEV_SERVER_PASSWORD}   (Admin, temp lqusers.toml)\n\
             Static root       {} ({root_note})\n\
             API key           {api_key}\n\
             API health        {origin}/api/v3/health   (bus-backed; 500 here, see below)\n\
             UI health         {origin}/health          (the node manager's own 200 OK)\n\
             API docs          {origin}/api/v3/docs      (303 to /api/v3/docs/, which is 200)\n\
             MCP mount         {origin}{mcp_mount}\n\
             \n\
             {pad} initialize (paste; the answer's mcp-session-id header is required by the rest):\n\
             {pad}   curl -sS -D - -X POST {origin}{mcp_mount} \\\n\
             {pad}     -H 'x-bearer: {api_key}' -H 'content-type: application/json' \\\n\
             {pad}     -H 'accept: application/json, text/event-stream' \\\n\
             {pad}     -d '{initialize}'\n\
             {pad} tools/list and tools/call: the same request body with method changed, plus\n\
             {pad} the mcp-session-id header initialize answers with.\n\
             \n\
             OAuth discovery   {origin}/.well-known/oauth-authorization-server\n\
             OAuth resource    {origin}{resource_metadata}\n\
             OAuth redirect    {DEV_SERVER_OAUTH_REDIRECT}   (the only allowlisted redirect)\n\
             \n\
             Sample identify   {origin}/api/v3/identify?query=north     (circuits and sites)\n\
             {pad}                 {origin}/api/v3/identify?query=10.0.0.42 (circuit by IPv4)\n\
             Sample catalog    circuits circ-north-ridge, circ-north-retail, circ-southgate;\n\
             {pad}                 sites North Ridge, Southgate; AP North Ridge Rooftop AP\n\
             Sample caps       {origin}/api/v3/ethernet_caps (10M + 100M circuits, one 100M AP)\n\
             \n\
             Works without a bus: the shell and navigation, login, the pages that read\n\
             config or files, API docs, /identify, MCP, and the API's non-metric routes.\n\
             Metric widgets (throughput, CPU, trees, flows) need the daemon's bus, so they\n\
             stay empty or say \"unavailable\" instead of showing invented numbers.\n\
             /api/v3/health pings /run/lqos/bus, which does not exist on a development host,\n\
             so it answers 500 \"Failed to connect to bus\" — that is the real handler; the\n\
             node manager's own /health answers 200.\n\
             \n\
             State             {} (temp directory; delete it after the server stops)\n\
             Ctrl-C stops the server.\n",
            static_root.display(),
            state_dir.display(),
        );
        print!("{banner}");
        std::io::stdout()
            .flush()
            .expect("flush the banner to the terminal");
    }

    /// Binds loopback, prints the banner and serves until the process is killed.
    fn run_dev_server() {
        let port = dev_server_port();
        let origin = format!("http://127.0.0.1:{port}");
        let bind_address = format!("127.0.0.1:{port}");
        let (static_root, bundles_present) = dev_server_static_root();
        let fixture = DevServerFixture::new(&origin, &static_root);
        // The daemon's own 1 Hz sampler, so the metric pages show this host
        // instead of zeros. Held for the life of the server.
        let _usage_tx = crate::system_stats::start_system_stats()
            .expect("start the daemon's 1 Hz system-stats sampler");
        let api_key = fixture.api_key.clone();

        block_on(async move {
            let listener = TcpListener::bind(&bind_address).await.unwrap_or_else(|error| {
                panic!(
                    "cannot bind {bind_address} ({error}); if the port is held by another \
                     process, choose a free one with LQOS_DEV_PORT"
                )
            });
            // Built inside the runtime: the probe manager the router spawns
            // needs a Tokio reactor, exactly as the fixture's own callers build
            // it inside one.
            let router = test_router_with_oauth_at(
                &static_root,
                dev_server_api_state(),
                fixture.oauth(),
            );
            print_dev_server_banner(
                &origin,
                &api_key,
                &fixture.state_dir,
                &static_root,
                bundles_present,
            );
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .expect("the dev server serves until the process is killed");
        });
    }

    /// The manual dev server behind `scripts/dev_mcp_ui.sh`: the REAL node
    /// manager router on a loopback port, with a temp config, a demo admin, an
    /// API key, MCP OAuth and a sample `/identify` inventory, serving until the
    /// process is killed.
    ///
    /// Ignored because it never returns: it is a development tool, not a test.
    /// `LQOS_DEV_PORT` selects the port (default 9123).
    #[test]
    #[ignore = "starts a server that runs until Ctrl-C; use scripts/dev_mcp_ui.sh"]
    fn serve_mcp_and_ui() {
        on_wide_stack(run_dev_server);
    }
}
