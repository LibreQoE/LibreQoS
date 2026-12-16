//! The MCP contract over an ephemeral loopback listener.
//!
//! The client here is the real `rmcp` streamable-HTTP client, so this test pins
//! the wire the daemon serves — the handshake identity, the tool catalogue and
//! the tool answers — rather than the handler functions behind them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use lqos_api::api::{
    ApPollingResponse, ApiState, CpuTopologySection, IdentifyInventory, IdentifySite,
    SystemUsageSnapshot,
};
use lqos_config::{
    CircuitEthernetMetadata, CircuitEthernetMetadataFile, ConfigShapedDevices,
    EthernetCapTargetKind, ShapedDevice,
};
use lqos_mcp::{SuggestionSubmitError, SuggestionSubmitter};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ErrorCode, ErrorData, Tool};
use rmcp::service::ServiceError;
use rmcp::transport::StreamableHttpClientTransport;
use serde_json::{Value, json};
use std::time::Duration;

/// The circuit the fixture ranks, and its display name.
const CIRCUIT_ID: &str = "sentinel-circuit";
const CIRCUIT_NAME: &str = "Sentinel Tower Circuit";

/// The site the fixture ranks, with the stable node id the operator view
/// publishes.
const SITE_ID: &str = "libreqos:sentinel:node:1";
const SITE_NAME: &str = "Sentinel Tower";

/// The query that ranks both, the site first (exact name beats a prefix).
const QUERY: &str = "sentinel tower";

/// The circuit catalog the fixture ranks: one circuit that matches the query
/// and one that does not.
fn circuits() -> Arc<ConfigShapedDevices> {
    let mut catalog = ConfigShapedDevices::default();
    catalog.replace_with_new_data(vec![
        ShapedDevice {
            circuit_id: CIRCUIT_ID.to_string(),
            circuit_name: CIRCUIT_NAME.to_string(),
            ..Default::default()
        },
        ShapedDevice {
            circuit_id: "sentinel-core-1".to_string(),
            circuit_name: "Core Router One".to_string(),
            ..Default::default()
        },
    ]);
    Arc::new(catalog)
}

/// The daemon's inventory, as `lqosd` hands it over: the circuit catalog plus
/// the operator view's sites.
fn populated_inventory() -> Result<IdentifyInventory, String> {
    Ok(IdentifyInventory {
        circuits: circuits(),
        sites: vec![IdentifySite {
            id: SITE_ID.to_string(),
            name: SITE_NAME.to_string(),
        }],
    })
}

/// The reason an unreadable artifact answers, spelled so the assertion cannot
/// pass on another message.
const INVENTORY_FAILURE: &str = "the sentinel operator view is unreadable";

fn unreadable_inventory() -> Result<IdentifyInventory, String> {
    Err(INVENTORY_FAILURE.to_string())
}

/// Serves the MCP mount on an ephemeral loopback port and returns its URL.
async fn spawn_with_submitter(state: Arc<ApiState>, submitter: SuggestionSubmitter) -> String {
    let mount = lqos_api::mcp_docs::MCP_MOUNT.as_str();
    let app = axum::Router::new().nest_service(mount, lqos_mcp::service(state, submitter));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let address = listener.local_addr().expect("the listener has an address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}{mount}")
}

/// Serves the mount with no suggestion callback wired (the missing-callback
/// case a host without one would have).
async fn spawn(state: Arc<ApiState>) -> String {
    spawn_with_submitter(state, lqos_mcp::unavailable_submitter()).await
}

/// The tool answer's JSON: the structured content, or the text block that
/// carries the same document for clients whose schema is not an object.
fn answer_json(result: &CallToolResult) -> Value {
    assert_ne!(
        result.is_error,
        Some(true),
        "a successful call is not an error"
    );
    if let Some(structured) = &result.structured_content {
        return structured.clone();
    }
    let text = result
        .content
        .iter()
        .find_map(|block| block.as_text())
        .expect("the answer carries a text block");
    serde_json::from_str(&text.text).expect("the text block is the JSON payload")
}

/// Serialises the one test that points the process at a temp config. Any
/// future test that reads `lqos_config` must take this lock before it starts.
static CAPS_FIXTURE_LOCK: Mutex<()> = Mutex::new(());

/// The caps fixture's temp tree plus the env lock for its lifetime.
///
/// Dropping it clears the cached config and removes the tree; the lock keeps
/// the process-global `LQOS_CONFIG`/`LQOS_DIRECTORY` mutation to one test.
struct CapsFixture {
    root: std::path::PathBuf,
    _lock: MutexGuard<'static, ()>,
}

impl Drop for CapsFixture {
    fn drop(&mut self) {
        lqos_config::clear_cached_config();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The caps fixture: a temp config plus the advisory file the tool reads.
///
/// `lqos_api`'s caps handler reads the config through `lqos_config`, so this
/// points the process at a temp tree inside the test target directory. The
/// returned guard removes the tree and holds [`CAPS_FIXTURE_LOCK`] until the
/// test ends.
fn write_caps_fixture() -> CapsFixture {
    let lock = CAPS_FIXTURE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("lqos-mcp-caps-{}", std::process::id()));
    let state_dir = root.join("state");
    std::fs::create_dir_all(state_dir.join("topology")).expect("create the caps state dir");
    let example = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../lqos_config/src/etc/v15/example.toml"
    ))
    .expect("read the example config");
    let example = example
        .replace(
            "lqos_directory = \"/opt/libreqos/src\"",
            &format!("lqos_directory = \"{}\"", root.display()),
        )
        .replace(
            "state_directory = \"/opt/libreqos/state\"",
            &format!("state_directory = \"{}\"", state_dir.display()),
        );
    let config_path = root.join("lqos.conf");
    std::fs::write(&config_path, example).expect("write the test config");
    unsafe {
        std::env::set_var("LQOS_CONFIG", &config_path);
        std::env::set_var("LQOS_DIRECTORY", &root);
    }
    lqos_config::clear_cached_config();

    let config = lqos_config::load_config().expect("the test config loads");
    let caps_path = lqos_config::circuit_ethernet_metadata_path(config.as_ref());
    let file = CircuitEthernetMetadataFile {
        circuits: vec![CircuitEthernetMetadata {
            target_kind: EthernetCapTargetKind::Circuit,
            target_id: CIRCUIT_ID.to_string(),
            target_name: CIRCUIT_NAME.to_string(),
            circuit_id: CIRCUIT_ID.to_string(),
            circuit_name: CIRCUIT_NAME.to_string(),
            source: "mcp-client-test".to_string(),
            negotiated_ethernet_mbps: 10,
            requested_download_mbps: 1000.0,
            requested_upload_mbps: 200.0,
            applied_download_mbps: 9.4,
            applied_upload_mbps: 9.4,
            auto_capped: true,
            limiting_device_name: Some("Sentinel radio".to_string()),
            limiting_interface_name: Some("eth9".to_string()),
            ..CircuitEthernetMetadata::default()
        }],
    };
    std::fs::write(
        &caps_path,
        serde_json::to_vec(&file).expect("serialize the advisory"),
    )
    .expect("write the advisory");

    CapsFixture { root, _lock: lock }
}

/// The `arguments` object a `tools/call` carries.
fn arguments(value: Value) -> serde_json::Map<String, Value> {
    value
        .as_object()
        .cloned()
        .expect("tool arguments are a JSON object")
}

/// The `required` list a tool's input schema declares.
fn required(tool: &Tool) -> Vec<String> {
    tool.input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The handshake identity, the tool catalogue and a ranked identify answer.
#[tokio::test]
async fn a_client_initialises_lists_the_tools_and_ranks_identify() {
    let uri = spawn(state_with(populated_inventory)).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");

    // The identity a client sees is the product's, with the pinned wording.
    let peer = client
        .peer_info()
        .expect("the handshake records the server");
    let server_info = peer
        .server_info
        .as_ref()
        .expect("a server always identifies itself");
    assert_eq!(server_info.name, "libreqos");
    assert_eq!(server_info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        peer.instructions.as_deref(),
        Some(lqos_mcp::INSTRUCTIONS),
        "initialize must carry the pinned instructions"
    );

    // Exactly the allowlist, with the identifiers the tools require.
    let mut tools = client
        .list_tools(Default::default())
        .await
        .expect("tools/list succeeds")
        .tools;
    tools.sort_by(|left, right| left.name.cmp(&right.name));
    let names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
    // One list, shared with the generated docs: the catalogue must be exactly
    // the tools the documentation table names (and the server declares).
    let mut expected: Vec<String> = lqos_api::mcp_docs::MCP_TOOL_NAMES
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(
        expected.len(),
        20,
        "the shipped tool table lists twenty tools"
    );
    expected.sort();
    assert_eq!(names, expected);
    // Every measurement tool says, in one line, that it reports current or
    // very-recent data: a client must not mistake this surface for the
    // historical one. The caps list is a configured-capacity inventory and the
    // suggestion tool is a user-directed submission; neither claims
    // currentness.
    for tool in &tools {
        let description = tool
            .description
            .as_deref()
            .unwrap_or_else(|| panic!("{} carries a description", tool.name));
        if !matches!(
            tool.name.as_ref(),
            "libreqos_ethernet_caps" | "libreqos_submit_suggestion"
        ) {
            assert!(
                description.contains("current") || description.contains("recent"),
                "{} must say it reports current or very-recent data: {description}",
                tool.name
            );
        }
        assert!(
            !description.contains('\n'),
            "{} must keep its description to one line: {description}",
            tool.name
        );
    }
    // The suggestion tool is the one non-read-only tool: its annotations say
    // so, and its description states the anonymous, user-directed contract.
    let suggestion_tool = tools
        .iter()
        .find(|tool| tool.name.as_ref() == "libreqos_submit_suggestion")
        .expect("the suggestion tool is served");
    let annotations = suggestion_tool
        .annotations
        .as_ref()
        .expect("the suggestion tool carries annotations");
    assert_eq!(annotations.read_only_hint, Some(false));
    assert_eq!(annotations.destructive_hint, Some(false));
    assert_eq!(annotations.idempotent_hint, Some(false));
    assert_eq!(annotations.open_world_hint, Some(true));
    let suggestion_description = suggestion_tool
        .description
        .as_deref()
        .expect("the suggestion tool carries a description");
    for needle in [
        "anonymous",
        "suggestion",
        "Insight team",
        "account data",
        "secrets",
        "customer data",
    ] {
        assert!(
            suggestion_description.contains(needle),
            "the suggestion description must state {needle:?}: {suggestion_description}"
        );
    }
    let suggestion_properties = suggestion_tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object);
    assert_eq!(
        suggestion_properties
            .map(|properties| properties.keys().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["message"]),
        "the suggestion tool takes exactly one argument, message"
    );
    let message_schema = suggestion_properties
        .and_then(|properties| properties.get("message"))
        .expect("the suggestion argument carries a schema");
    assert_eq!(
        message_schema.get("type").and_then(Value::as_str),
        Some("string"),
        "the suggestion message is a string"
    );
    let message_description = message_schema
        .get("description")
        .and_then(Value::as_str)
        .expect("the suggestion argument carries a description")
        .to_lowercase();
    for needle in ["anonymous", "4096", "secrets"] {
        assert!(
            message_description.contains(needle),
            "the suggestion argument description must state {needle:?}: {message_description}"
        );
    }
    // Required arguments are asserted by NAME, not by index: the catalogue is
    // sorted, so a positional check would renumber on every added tool.
    let required_by_name = |name: &str| -> Vec<String> {
        let tool = tools
            .iter()
            .find(|tool| tool.name.as_ref() == name)
            .unwrap_or_else(|| panic!("{name} is served"));
        required(tool)
    };
    assert_eq!(required_by_name("libreqos_circuit"), ["circuit_id"]);
    assert_eq!(
        required_by_name("libreqos_circuit_activity"),
        ["circuit_id"]
    );
    assert_eq!(
        required_by_name("libreqos_circuit_ancestors"),
        ["circuit_id"]
    );
    assert_eq!(required_by_name("libreqos_circuits_live"), ["ids"]);
    // A tool's required set is a set; the schema's array order is not a
    // contract, so the multi-argument tools compare sorted.
    let required_set = |name: &str| -> Vec<String> {
        let mut names = required_by_name(name);
        names.sort();
        names
    };
    assert_eq!(
        required_set("libreqos_executive_heatmap"),
        ["kind", "metric"]
    );
    assert_eq!(required_by_name("libreqos_executive_leaderboard"), ["kind"]);
    assert_eq!(required_by_name("libreqos_identify"), ["query"]);
    assert_eq!(required_by_name("libreqos_site"), ["node_name"]);
    assert_eq!(required_by_name("libreqos_submit_suggestion"), ["message"]);
    assert_eq!(required_by_name("libreqos_tree_circuits"), ["node_id"]);
    for optional_only in [
        "libreqos_ethernet_caps",
        "libreqos_executive_summary",
        "libreqos_impact",
        "libreqos_network_map",
        "libreqos_network_topology",
        "libreqos_retransmits",
        "libreqos_rtt_histogram",
        "libreqos_status",
        "libreqos_throughput",
        "libreqos_virtual_lanes",
    ] {
        assert!(
            required_by_name(optional_only).is_empty(),
            "{optional_only} takes only optional arguments"
        );
    }

    // The ranked payload: the site's exact name first, then the circuit's
    // prefix, each once, in the API's own wire shape.
    let answer = client
        .call_tool(
            CallToolRequestParams::new("libreqos_identify")
                .with_arguments(arguments(json!({ "query": QUERY }))),
        )
        .await
        .expect("identify answers");
    let candidates = answer_json(&answer);
    let rows = candidates
        .as_array()
        .unwrap_or_else(|| panic!("identify answers a list, got {candidates}"));
    assert_eq!(
        rows.len(),
        2,
        "exactly the two matching candidates: {candidates}"
    );
    assert_eq!(rows[0]["type"], "site");
    assert_eq!(rows[0]["id"], SITE_ID);
    assert_eq!(rows[0]["name"], SITE_NAME);
    assert_eq!(rows[0]["match"], "name");
    assert_eq!(rows[1]["type"], "circuit");
    assert_eq!(rows[1]["id"], CIRCUIT_ID);
    assert_eq!(rows[1]["name"], CIRCUIT_NAME);
    assert_eq!(rows[1]["match"], "name_prefix");
    for row in rows {
        assert!(
            row["hash"].is_i64(),
            "every candidate carries its hash: {row}"
        );
    }

    // A request the API rejects is an MCP invalid-params error, not an answer.
    let error = client
        .call_tool(
            CallToolRequestParams::new("libreqos_identify")
                .with_arguments(arguments(json!({ "query": "   " }))),
        )
        .await
        .expect_err("a blank query must fail the call");
    let ServiceError::McpError(error) = error else {
        panic!("a handler rejection is an MCP error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert!(
        error.message.contains("query must not be empty"),
        "the API's own reason must survive: {}",
        error.message
    );
}

/// The ninth tool: the caps page, its tier filter, and the readable refusal of
/// a tier name that is not one of the three.
#[tokio::test]
async fn the_ethernet_caps_tool_lists_and_filters() {
    let _fixture = write_caps_fixture();
    let uri = spawn(state_with(populated_inventory)).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");

    let answer = client
        .call_tool(
            CallToolRequestParams::new("libreqos_ethernet_caps")
                .with_arguments(arguments(json!({ "tier": "TenM" }))),
        )
        .await
        .expect("ethernet_caps answers");
    let page = answer_json(&answer);
    assert_eq!(page["total_rows"], 1, "{page}");
    assert_eq!(page["query"]["tier"], "TenM", "{page}");
    assert_eq!(page["rows"][0]["target_id"], CIRCUIT_ID, "{page}");
    assert_eq!(page["rows"][0]["badge"]["tier_label"], "10M", "{page}");
    assert_eq!(page["rows"][0]["limiting_interface_name"], "eth9");

    // The handler's own 400 becomes an invalid-params error, not an answer.
    let error = client
        .call_tool(
            CallToolRequestParams::new("libreqos_ethernet_caps")
                .with_arguments(arguments(json!({ "tier": "10m" }))),
        )
        .await
        .expect_err("an unknown tier must fail the call");
    let ServiceError::McpError(error) = error else {
        panic!("a handler rejection is an MCP error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert!(
        error.message.contains("TenM, HundredM or GigPlus"),
        "the API's own reason must survive: {}",
        error.message
    );
}

/// An unreadable inventory is an internal error the client can see, never an
/// empty ranking and never a zero.
#[tokio::test]
async fn an_unreadable_inventory_fails_the_identify_call() {
    let uri = spawn(state_with(unreadable_inventory)).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");

    let error = client
        .call_tool(
            CallToolRequestParams::new("libreqos_identify")
                .with_arguments(arguments(json!({ "query": QUERY }))),
        )
        .await
        .expect_err("an unreadable inventory must fail the call");
    let ServiceError::McpError(error) = error else {
        panic!("a handler failure is an MCP error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
    assert!(
        error.message.contains(INVENTORY_FAILURE),
        "the API's own reason must survive: {}",
        error.message
    );
}

/// The circuit catalog the limit fixtures rank: `LIMIT_CANDIDATES` circuits whose
/// names all carry the same prefix, so one query matches every one of them.
fn many_candidates_inventory() -> Result<IdentifyInventory, String> {
    let devices: Vec<ShapedDevice> = (0..LIMIT_CANDIDATES)
        .map(|index| ShapedDevice {
            circuit_id: format!("limit-circuit-{index:02}"),
            circuit_name: format!("Limit Row {index:02}"),
            ..Default::default()
        })
        .collect();
    let mut catalog = ConfigShapedDevices::default();
    catalog.replace_with_new_data(devices);
    Ok(IdentifyInventory {
        circuits: Arc::new(catalog),
        sites: Vec::new(),
    })
}

/// The query every one of those circuits matches at the name-prefix tier.
const LIMIT_QUERY: &str = "limit row";

/// The candidate count must exceed the endpoint's default limit for the
/// omitted-limit case to prove anything.
const LIMIT_CANDIDATES: usize = 25;

/// The rank of the tool answer, or the MCP error it failed with.
async fn identify_rows(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    arguments: serde_json::Map<String, Value>,
) -> Result<Vec<Value>, ErrorData> {
    match client
        .call_tool(CallToolRequestParams::new("libreqos_identify").with_arguments(arguments))
        .await
    {
        Ok(answer) => Ok(answer_json(&answer)
            .as_array()
            .expect("identify answers a list")
            .clone()),
        Err(ServiceError::McpError(error)) => Err(error),
        Err(other) => panic!("an unexpected transport failure: {other:?}"),
    }
}

/// `limit` is the endpoint's, not a suggestion: the lower bound returns one row,
/// the upper bound is enforced, and leaving it out is the documented default of
/// 20 rather than "everything".
#[tokio::test]
async fn the_identify_limit_is_honoured_and_bounded() {
    let uri = spawn(state_with(many_candidates_inventory)).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");

    // An omitted limit is the API's default of 20, out of 25 matching rows.
    let rows = identify_rows(&client, arguments(json!({ "query": LIMIT_QUERY })))
        .await
        .expect("the call answers");
    assert_eq!(
        rows.len(),
        20,
        "an omitted limit is the documented default, not the whole catalog"
    );

    // The smallest legal limit is honoured exactly.
    let rows = identify_rows(
        &client,
        arguments(json!({ "query": LIMIT_QUERY, "limit": 1 })),
    )
    .await
    .expect("the call answers");
    assert_eq!(rows.len(), 1, "limit=1 returns one candidate");
    assert_eq!(
        rows[0]["name"], "Limit Row 00",
        "best row first: {:?}",
        rows[0]
    );

    // The largest legal limit is honoured too, and cannot exceed the catalog.
    let rows = identify_rows(
        &client,
        arguments(json!({ "query": LIMIT_QUERY, "limit": 50 })),
    )
    .await
    .expect("the call answers");
    assert_eq!(
        rows.len(),
        LIMIT_CANDIDATES,
        "limit=50 returns what matches"
    );

    // One past the upper bound is the API's own rejection, as INVALID_PARAMS.
    let error = identify_rows(
        &client,
        arguments(json!({ "query": LIMIT_QUERY, "limit": 51 })),
    )
    .await
    .expect_err("limit=51 is refused");
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert!(
        error.message.contains("limit must be in 1..=50"),
        "the API's own reason must survive: {}",
        error.message
    );
}

/// A bus-reading tool whose measurement fails is an MCP error, never a success
/// carrying zero or an empty list.
///
/// The tool under test is `libreqos_throughput`, whose handler answers 500 when
/// the bus is unreachable. `libreqos_status` cannot witness this: its documented
/// answer without a bus is a 200 with `ok: false` and null measurements, which is
/// a report, not a fabricated zero.
///
/// The bus is a process-global socket (`/run/lqos/bus`), so on a host running a
/// real `lqosd` the failure path cannot be entered at all. Whichever way it goes,
/// this test must never accept an answer as a pass: a reachable bus is reported
/// as an explicit skip, and with no bus an answer of any kind is a failure.
#[tokio::test]
async fn a_tool_whose_measurement_fails_answers_an_error() {
    let uri = spawn(state_with(populated_inventory)).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");

    let result = client
        .call_tool(CallToolRequestParams::new("libreqos_throughput"))
        .await;

    let answer = match result {
        Err(ServiceError::McpError(error)) => {
            assert_eq!(
                error.code,
                ErrorCode::INTERNAL_ERROR,
                "a failed measurement is an internal error, never a value: {}",
                error.message
            );
            assert!(
                error.message.contains("bus"),
                "the API's own reason must survive: {}",
                error.message
            );
            return;
        }
        Err(other) => panic!("a handler failure is an MCP error, not {other:?}"),
        Ok(answer) => answer,
    };

    // A live bus answered a real measurement, which is the only case this host
    // cannot exercise the failure path in. The answer is still checked for what a
    // real measurement carries — every rate `CurrentThroughput` publishes, down
    // and up — so the success this branch accepts cannot be the empty or
    // zero-shaped answer the test exists to refuse. Then say so out loud: a
    // skipped run must never look like a verified one.
    let throughput = answer_json(&answer);
    for rate in [
        "bits_per_second",
        "packets_per_second",
        "tcp_packets_per_second",
        "udp_packets_per_second",
        "icmp_packets_per_second",
        "shaped_bits_per_second",
    ] {
        let pair = &throughput[rate];
        for direction in ["down", "up"] {
            assert!(
                pair[direction].is_u64(),
                "{rate}.{direction} is the measured value, not an absent one: {throughput}"
            );
        }
    }
    eprintln!(
        "SKIPPED a_tool_whose_measurement_fails_answers_an_error: a live lqosd bus is \
         reachable on this host and answered {throughput}; run the suite on a host without \
         lqosd to exercise the failure path"
    );
}

/// How long a test waits for the mount before calling it a hang.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// The protocol revision a deployed legacy client negotiates.
const LEGACY_VERSION: &str = "2025-06-18";

/// A `POST` to the mount, carrying the headers a streamable-HTTP client sends.
async fn post(
    client: &reqwest::Client,
    url: &str,
    body: &str,
    session: Option<&str>,
) -> reqwest::Response {
    let mut request = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(body.to_string());
    if let Some(session) = session {
        request = request
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", LEGACY_VERSION);
    }
    tokio::time::timeout(ANSWER_TIMEOUT, request.send())
        .await
        .expect("the mount answers before the timeout")
        .expect("the request reaches the mount")
}

/// The JSON-RPC message an SSE answer carries.
async fn sse_payload(response: reqwest::Response) -> Value {
    let body = tokio::time::timeout(ANSWER_TIMEOUT, response.text())
        .await
        .expect("the stream ends")
        .expect("the body reads");
    let data = body
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .find(|data| !data.is_empty())
        .unwrap_or_else(|| panic!("the answer is an SSE message, got: {body}"));
    serde_json::from_str(data.trim())
        .unwrap_or_else(|error| panic!("the SSE data is JSON ({error}): {}", data.trim()))
}

/// A deployed (pre-2026) client keeps working: `initialize` opens a session and
/// the tool answer streams back over it, unbuffered, as SSE.
#[tokio::test]
async fn a_legacy_client_gets_a_session_and_streams_the_answer() {
    let url = spawn(state_with(populated_inventory)).await;
    let http = reqwest::Client::new();

    let handshake = post(
        &http,
        &url,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"legacy","version":"1.0"}}}"#,
        None,
    )
    .await;
    assert_eq!(handshake.status(), 200, "the handshake is accepted");
    assert!(
        handshake
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream")),
        "a legacy handshake answers as an event stream"
    );
    let session = handshake
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .expect("initialize opens a session for a legacy client");
    let greeting = sse_payload(handshake).await;
    assert_eq!(greeting["result"]["serverInfo"]["name"], "libreqos");
    assert_eq!(greeting["result"]["instructions"], lqos_mcp::INSTRUCTIONS);

    let call = post(
        &http,
        &url,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libreqos_identify","arguments":{"query":"sentinel tower"}}}"#,
        Some(&session),
    )
    .await;
    assert_eq!(call.status(), 200, "the session carries the call");
    assert!(
        call.headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream")),
        "a session answer streams"
    );
    let answer = sse_payload(call).await;
    let text = answer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("the answer carries a text block: {answer}"));
    let ranked: Value = serde_json::from_str(text).expect("the text block is the ranked JSON");
    assert_eq!(
        ranked[0]["id"], SITE_ID,
        "the legacy client sees the same ranking: {ranked}"
    );
}

// ---------------------------------------------------------------------------
// The ten coverage tools: fixtures over the same `ApiState` the daemon wires.
// ---------------------------------------------------------------------------

use lqos_api::api::{
    ActivityAsnRow, ActivityFlowRow, ActivityRequest, AttachedPage, AttachedRow, CircuitActivity,
    CircuitActivityQueryEcho, CircuitAncestors, CoverageReaders, DashboardHeader,
    ExecutiveHeatmapPage, ExecutiveHeatmapPageQuery, ExecutiveHeatmapRequest,
    ExecutiveLeaderboardKind, ExecutiveLeaderboardPage, ExecutiveLeaderboardPageQuery,
    ExecutiveLeaderboardRequest, ExecutiveSummary, HeatBlocks, HeatRow, HeatScalarBlocks,
    ImpactKpis, ImpactQueryEcho, ImpactReport, ImpactRequest, ImpactSubscriber, ImpactTin,
    LaneImpact, LaneRow, LaneSection, LiveBatch, LiveCircuitRow, LiveRow, SiteHop, TopologyNode,
    TopologyPage, TopologyPageQuery, TopologyRequest, TreeCircuitsPageQuery, TreeCircuitsRequest,
    TreeLocator, VirtualLanesQueryEcho, VirtualLanesReport, VirtualLanesRequest,
};
use lqos_api::transit_types::{
    DownUpF32Transit, DownUpOptionalU64Transit, DownUpTransit, QooBlocksTransit, QooLatestTransit,
};

/// The circuit every fixture resolves, and the one it does not know.
const COVERAGE_CIRCUIT: &str = "sentinel-circuit";
const UNKNOWN_CIRCUIT: &str = "no-such-circuit";

/// The tree node the tree fixture knows.
const COVERAGE_NODE: &str = "libreqos:sentinel:node:1";

fn fifteen_slots(value: Option<f32>) -> Vec<Option<f32>> {
    vec![value; 15]
}

fn executive_summary_fixture() -> ExecutiveSummary {
    ExecutiveSummary {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        generated_at_unix_ms: Some(1_700_000_000_000),
        header: Some(DashboardHeader {
            circuit_count: 1,
            device_count: 2,
            site_count: 1,
            mapped_ip_count: 3,
            unmapped_ip_count: 0,
            htb_queue_count: 2,
            cake_queue_count: 2,
            fq_codel_queue_count: 0,
            queue_stats_stale: false,
        }),
        global: Some(HeatBlocks {
            unit: "utilization_percent".to_string(),
            download: fifteen_slots(Some(25.0)),
            upload: fifteen_slots(Some(10.0)),
            rtt: fifteen_slots(Some(12.0)),
            rtt_p50_down: fifteen_slots(Some(12.0)),
            rtt_p50_up: fifteen_slots(Some(12.0)),
            rtt_p90_down: fifteen_slots(Some(18.0)),
            rtt_p90_up: fifteen_slots(Some(18.0)),
            retransmit: fifteen_slots(Some(2.0)),
            retransmit_down: fifteen_slots(Some(2.0)),
            retransmit_up: fifteen_slots(Some(2.0)),
        }),
        global_qoo: Some(QooBlocksTransit {
            download_total: fifteen_slots(None),
            upload_total: fifteen_slots(None),
        }),
        top_asns: Some(Vec::new()),
        oversubscribed_sites: Some(Vec::new()),
    }
}

fn executive_heatmap_fixture(request: ExecutiveHeatmapRequest) -> ExecutiveHeatmapPage {
    ExecutiveHeatmapPage {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        generated_at_unix_ms: Some(1_700_000_000_000),
        query: ExecutiveHeatmapPageQuery {
            metric: request.metric,
            kind: request.kind,
            page: request.page,
            page_size: request.page_size,
            search: request.search,
            sort: request.sort,
            descending: request.descending,
        },
        total_rows: Some(1),
        rows: Some(vec![HeatRow {
            row_key: "site:tower-1".to_string(),
            label: "Sentinel Tower".to_string(),
            entity_kind: request.kind,
            circuit_id: None,
            asn: None,
            tree: Some(TreeLocator {
                node_id: Some(COVERAGE_NODE.to_string()),
                node_path: Some(vec!["Root".to_string()]),
                parent_index: Some(0),
            }),
            unit: request.metric.unit_for(request.kind).to_string(),
            scalar: Some(HeatScalarBlocks {
                values: fifteen_slots(Some(25.0)),
            }),
            split: None,
            rtt: None,
        }]),
    }
}

fn executive_leaderboard_fixture(request: ExecutiveLeaderboardRequest) -> ExecutiveLeaderboardPage {
    ExecutiveLeaderboardPage {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        generated_at_unix_ms: Some(1_700_000_000_000),
        query: ExecutiveLeaderboardPageQuery {
            kind: request.kind,
            page: request.page,
            page_size: request.page_size,
            search: request.search,
        },
        total_rows: Some(1),
        rows: Some(vec![lqos_api::api::BoardRow {
            row_key: "site:tower-1".to_string(),
            kind: request.kind,
            site_name: match request.kind {
                ExecutiveLeaderboardKind::TopAsnsByTraffic
                | ExecutiveLeaderboardKind::CircuitsDueUpgrade => None,
                _ => Some("Sentinel Tower".to_string()),
            },
            circuit_id: None,
            circuit_name: None,
            asn: (request.kind == ExecutiveLeaderboardKind::TopAsnsByTraffic).then_some(64_500),
            asn_name: None,
            tree: None,
            median_rtt_ms: Some(12.0),
            cap_down: None,
            cap_up: None,
            sub_down: None,
            sub_up: None,
            ratio_down: None,
            ratio_up: None,
            ratio_max: None,
            avg_down_util: None,
            avg_up_util: None,
            median_retransmit_pct: None,
            total_bytes_15m: None,
        }]),
    }
}

fn topology_fixture(request: TopologyRequest) -> Result<TopologyPage, String> {
    Ok(TopologyPage {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        source: Some("libreqos".to_string()),
        schema_version: Some(3),
        warnings: Vec::new(),
        writable: false,
        query: TopologyPageQuery {
            page: request.page,
            page_size: request.page_size,
        },
        total_rows: Some(1),
        nodes: Some(vec![TopologyNode {
            node_id: COVERAGE_NODE.to_string(),
            node_name: "Sentinel Tower".to_string(),
            current_parent_node_id: Some("site-root".to_string()),
            current_parent_node_name: Some("Root".to_string()),
            current_attachment_id: Some("att-1".to_string()),
            current_attachment_name: Some("Attachment One".to_string()),
            effective_parent_node_id: Some("site-root".to_string()),
            effective_parent_node_name: Some("Root".to_string()),
            preferred_attachment_id: Some("att-1".to_string()),
            preferred_attachment_name: Some("Attachment One".to_string()),
            effective_attachment_id: Some("att-1".to_string()),
            effective_attachment_name: Some("Attachment One".to_string()),
            has_override: false,
            override_parent_node_id: None,
            override_parent_node_name: None,
            override_mode: None,
            override_attachment_preference_ids: Vec::new(),
            override_attachment_preference_names: Vec::new(),
            override_live: false,
            warnings: Vec::new(),
        }]),
    })
}

/// The required topology file cannot be read: the handler must answer 500.
fn broken_topology(_request: TopologyRequest) -> Result<TopologyPage, String> {
    Err("topology_state_unreadable".to_string())
}

fn ancestors_fixture(circuit_id: &str) -> Option<CircuitAncestors> {
    if circuit_id != COVERAGE_CIRCUIT {
        return None;
    }
    Some(CircuitAncestors {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        circuit_id: COVERAGE_CIRCUIT.to_string(),
        parent_node_id: Some("site-child".to_string()),
        effective_rate_mbps: Some(DownUpF32Transit {
            down: 12.5,
            up: 2.5,
        }),
        sites: Some(vec![
            SiteHop {
                node_id: Some("site-child".to_string()),
                name: "Sentinel Child".to_string(),
                tree_index: 1,
                hash: 1,
                lts_site_hash: Some(2),
                synthetic: false,
            },
            SiteHop {
                node_id: None,
                name: "Root".to_string(),
                tree_index: 0,
                hash: 3,
                lts_site_hash: None,
                synthetic: true,
            },
        ]),
    })
}

fn tree_fixture(request: TreeCircuitsRequest) -> Option<AttachedPage> {
    if request.node_id != COVERAGE_NODE {
        return None;
    }
    Some(AttachedPage {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        query: TreeCircuitsPageQuery {
            node_id: request.node_id.clone(),
            page: request.page,
            page_size: request.page_size,
            search: request.search.clone(),
            sort: request.sort,
            descending: request.descending,
        },
        total_rows: Some(1),
        rows: Some(vec![AttachedRow {
            circuit_id: COVERAGE_CIRCUIT.to_string(),
            circuit_name: CIRCUIT_NAME.to_string(),
            parent_node: "Sentinel Tower".to_string(),
            plan_mbps: DownUpF32Transit {
                down: 100.0,
                up: 20.0,
            },
            device_names: vec!["sentinel-device".to_string()],
            device_names_truncated: false,
            ip_addrs: vec!["100.64.0.1".to_string()],
            ip_addrs_truncated: false,
            ethernet_cap_badge: None,
            live: Some(LiveRow::new(
                DownUpTransit { down: 125, up: 62 },
                DownUpOptionalU64Transit {
                    down: Some(2_000_000),
                    up: None,
                },
                QooLatestTransit {
                    down: Some(87.0),
                    up: None,
                },
                DownUpTransit { down: 40, up: 20 },
                DownUpTransit { down: 2, up: 1 },
                Some(2_000_000),
            )),
        }]),
    })
}

fn live_fixture(ids: Vec<String>) -> LiveBatch {
    let mut rows = Vec::new();
    let mut missing_ids = Vec::new();
    for id in &ids {
        if id.starts_with("sentinel") {
            rows.push(LiveCircuitRow {
                circuit_id: id.clone(),
                live: LiveRow::new(
                    DownUpTransit { down: 125, up: 62 },
                    DownUpOptionalU64Transit {
                        down: Some(2_000_000),
                        up: None,
                    },
                    QooLatestTransit {
                        down: Some(87.0),
                        up: None,
                    },
                    DownUpTransit { down: 40, up: 20 },
                    DownUpTransit { down: 2, up: 1 },
                    Some(2_000_000),
                ),
            });
        } else {
            missing_ids.push(id.clone());
        }
    }
    LiveBatch {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        missing_ids: Some(missing_ids),
        rows: Some(rows),
    }
}

fn activity_fixture(circuit_id: &str, request: ActivityRequest) -> Option<CircuitActivity> {
    if circuit_id != COVERAGE_CIRCUIT {
        return None;
    }
    let mut document = CircuitActivity {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        circuit_id: COVERAGE_CIRCUIT.to_string(),
        view: request.view,
        query: CircuitActivityQueryEcho::from(&request),
        total_rows: Some(1),
        total_asns: None,
        rows: None,
        asns: None,
    };
    match request.view {
        lqos_api::api::ActivityView::Flows => {
            document.rows = Some(vec![ActivityFlowRow {
                down_bps: 1_000,
                up_bps: 250,
                bytes_sent_down: 4_096,
                bytes_sent_up: 1_024,
                packets_sent_down: 40,
                packets_sent_up: 10,
                tcp_retransmits_down: 2,
                tcp_retransmits_up: 0,
                retransmit_down_percent: Some(5.0),
                retransmit_up_percent: None,
                rtt_down_nanos: Some(2_000_000),
                rtt_up_nanos: None,
                qoo_down: Some(87.0),
                qoo_up: None,
                protocol_name: "TCP/443".to_string(),
                asn_name: "Example Transit".to_string(),
                asn_country: "United States".to_string(),
                remote_ip: "203.0.113.9".to_string(),
                virtual_lane: false,
            }]);
        }
        lqos_api::api::ActivityView::TopAsns => {
            document.total_asns = Some(1);
            document.asns = Some(vec![ActivityAsnRow {
                asn_name: "Example Transit".to_string(),
                asn_country: "United States".to_string(),
                down_bps: 8_000_000,
                up_bps: 1_000_000,
                subscriber_rtt_nanos: Some(2),
                internet_rtt_nanos: Some(3),
                full_rtt_nanos: Some(5),
                qoo_down: Some(87.0),
                qoo_up: None,
                retransmit_down_percent: Some(12.0),
                retransmit_up_percent: None,
                flow_count: 1,
            }]);
        }
    }
    Some(document)
}

fn virtual_lanes_fixture(request: VirtualLanesRequest) -> VirtualLanesReport {
    let mut report = VirtualLanesReport {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        enabled: Some(true),
        global_default_enabled: Some(false),
        overrides_load_failed: Some(false),
        overrides_opt_in: Some(1),
        overrides_exclude: Some(0),
        tracked_dirs: Some(2),
        monitored_circuits: Some(1),
        shared_node_signals: Some(0),
        flagged_lanes_now: Some(1),
        impact: Some(LaneImpact {
            median_entry_delta_us: 25_000,
            median_current_delta_us: 15_000,
            latency_reduction_pct: Some(40.0),
            unique_circuits_24h: 1,
            episodes_24h: 1,
            preserved_plan_bps: 100_000_000,
            shared_veto_nodes_24h: 0,
            history_uptime_secs: 3_600,
        }),
        query: VirtualLanesQueryEcho::from(&request),
        total_rows: Some(1),
        lanes: None,
        shared_nodes: None,
        overrides: None,
        history: None,
    };
    match request.section {
        LaneSection::ActiveLanes => {
            report.lanes = Some(vec![LaneRow {
                circuit_id: COVERAGE_CIRCUIT.to_string(),
                circuit_name: CIRCUIT_NAME.to_string(),
                parent_node: "Sentinel Tower".to_string(),
                reason: "LocalMultiFlowSiblingFlow".to_string(),
                attention_reason: None,
                active_secs: 42,
                entry_peak_delta_us: 25_000,
                overflow_drops: 0,
                lane: None,
            }]);
        }
        LaneSection::SharedNodes => {
            report.shared_nodes = Some(Vec::new());
        }
        LaneSection::Overrides => {
            report.overrides = Some(vec![lqos_api::api::LaneOverrideRow {
                circuit_id: COVERAGE_CIRCUIT.to_string(),
                enabled: true,
            }]);
        }
    }
    report
}

fn impact_fixture(request: ImpactRequest) -> ImpactReport {
    ImpactReport {
        state: "ok".to_string(),
        unavailable_reasons: Vec::new(),
        observe_mode: Some(false),
        stale: Some(false),
        kpis: Some(ImpactKpis {
            monitored_circuits: 1,
            active_flows: 4,
            throughput_down_bps: 800_000_000,
            throughput_up_bps: 50_000_000,
            fleet_rtt_p50_ms: 12.0,
            fleet_rtt_p90_ms: 18.0,
            dns_p50_ms: 20.0,
            dns_p90_ms: 40.0,
            cake_sojourn_p50_us: 2_500,
            cake_sojourn_p95_us: 9_000,
            voice_sojourn_p95_us: 1_200,
            video_sojourn_p95_us: 4_000,
            voice_video_sojourn_p95_us: 4_000,
            cake_active_circuits_now: 1,
            cake_paced_circuits_24h: 1,
            total_protected_circuits_24h: 1,
            ecn_marks_per_sec: 12,
            codel_drops_per_sec: 1,
            overflow_drops_per_sec: 0,
            ecn_marks_24h: 43_200,
            codel_drops_24h: 3_600,
            overflow_drops_24h: 0,
            zero_loss_ecn_pct_24h: Some(95.0),
            overflow_free_pct_24h: None,
            history_uptime_secs: 3_600,
        }),
        tins: Some(vec![ImpactTin {
            tin_key: "voice".to_string(),
            throughput_bps: 800,
            traffic_share_pct: 5.0,
            sojourn_p50_us: 900,
            sojourn_p95_us: 1_200,
            backlog_bytes: 1_500,
            active_circuits: 1,
        }]),
        qoo: None,
        congestion_attribution: None,
        stormguard: None,
        ethernet_caps: None,
        peak_comparison: None,
        query: ImpactQueryEcho::from(&request),
        total_rows: Some(1),
        subscribers: Some(vec![ImpactSubscriber {
            circuit_id: COVERAGE_CIRCUIT.to_string(),
            circuit_name: CIRCUIT_NAME.to_string(),
            parent_node: "Sentinel Tower".to_string(),
            down_bps: 8_000_000,
            plan_down_bps: 10_000_000,
            sojourn_p99_us: 2_500,
            ecn_marks_per_sec: 3,
            codel_drops_per_sec: 0,
            vl_aqm_marks_per_sec: 0,
            vl_aqm_drops_per_sec: 0,
            vl_active: false,
            vl_delta_saved_us: 0,
            vl_before_delta_us: 0,
            vl_after_delta_us: 0,
            qoo_score: Some(91.0),
            acm_class: "local".to_string(),
            ethernet_capped: false,
        }]),
        history: None,
    }
}

/// Every coverage reader wired to the fixtures above.
fn coverage_fixture() -> CoverageReaders {
    CoverageReaders {
        parent_node_id: Some(|_circuit: &str| Some("site-child".to_string())),
        executive_summary: Some(executive_summary_fixture),
        executive_heatmap: Some(executive_heatmap_fixture),
        executive_leaderboard: Some(executive_leaderboard_fixture),
        network_topology: Some(topology_fixture),
        circuit_ancestors: Some(ancestors_fixture),
        tree_circuits: Some(tree_fixture),
        circuits_live: Some(live_fixture),
        circuit_activity: Some(activity_fixture),
        virtual_lanes: Some(virtual_lanes_fixture),
        impact: Some(impact_fixture),
    }
}

/// A state built from one inventory handle and nothing else the tools under
/// test read: the coverage-aware constructor with no readers wired.
fn state_with(inventory: fn() -> Result<IdentifyInventory, String>) -> Arc<ApiState> {
    state_with_coverage(inventory, CoverageReaders::default())
}

/// Install the process-wide Rustls crypto provider before any HTTPS client is
/// built.
///
/// `cargo test -p lqos_mcp` unifies one provider into its graph and lets reqwest
/// find it, but the CI command (`cargo test --workspace`) unifies both
/// `aws-lc-rs` and `ring`, so reqwest cannot choose and every client build
/// panics with "No provider set". The house helper installs one provider, once
/// per process; a failure is the test's to report rather than a silent retry.
fn install_crypto_provider() {
    lqos_utils::rustls::ensure_rustls_crypto_provider()
        .unwrap_or_else(|error| panic!("the Rustls crypto provider installs: {error}"));
}

/// [`state_with`] plus the coverage readers, so the ten documents under test can
/// answer values instead of "no source".
///
/// Every test reaches the daemon through here, so this is where the crypto
/// provider is installed: before the first client, once per process.
fn state_with_coverage(
    inventory: fn() -> Result<IdentifyInventory, String>,
    coverage: CoverageReaders,
) -> Arc<ApiState> {
    install_crypto_provider();
    static TOPOLOGY: OnceLock<Option<CpuTopologySection>> = OnceLock::new();
    ApiState::new(
        &TOPOLOGY,
        || SystemUsageSnapshot {
            cpu_usage: Vec::new(),
            cpu_ids: Vec::new(),
            num_cpus: 0,
            ram_used: 0,
            total_ram: 0,
        },
        HashMap::new,
        || ApPollingResponse {
            state: "unavailable".to_string(),
            unavailable_reasons: Vec::new(),
            service_state: None,
            interval_s: None,
            failures_before_alert: None,
            last_sweep_at: None,
            devices: None,
            aggregate: None,
        },
        inventory,
        coverage,
    )
}

/// A connected MCP client over a fresh server wired to the given coverage
/// readers, with the populated inventory.
///
/// Each call owns its server and client, so tests stay independent.
async fn coverage_client(
    coverage: CoverageReaders,
) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    let uri = spawn(state_with_coverage(populated_inventory, coverage)).await;
    ().serve(StreamableHttpClientTransport::from_uri(uri))
        .await
        .expect("the MCP handshake succeeds")
}

/// One tool call's JSON answer, with the arguments a client would send.
///
/// Infallible by construction: a call that fails is a bug in the test itself, so
/// it panics with the tool's name rather than returning a value each caller would
/// have to unwrap.
async fn call(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
    arguments_json: Value,
) -> Value {
    let answer = client
        .call_tool(
            CallToolRequestParams::new(name.to_string()).with_arguments(arguments(arguments_json)),
        )
        .await
        .unwrap_or_else(|error| panic!("{name} answers: {error:?}"));
    answer_json(&answer)
}

/// One tool call that must fail, returning the error class.
async fn call_error(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
    arguments_json: Value,
) -> ErrorData {
    let error = client
        .call_tool(
            CallToolRequestParams::new(name.to_string()).with_arguments(arguments(arguments_json)),
        )
        .await
        .expect_err("the call must fail");
    let ServiceError::McpError(error) = error else {
        panic!("a handler rejection is an MCP error, got {error:?}");
    };
    error
}

/// The executive trio answers the daemon's documents through the tool surface.
#[tokio::test]
async fn the_executive_tools_report_the_dashboard() {
    let client = coverage_client(coverage_fixture()).await;

    let summary = call(&client, "libreqos_executive_summary", json!({})).await;
    assert_eq!(summary["state"], "ok");
    assert_eq!(summary["header"]["circuit_count"], 1);
    assert_eq!(summary["global"]["unit"], "utilization_percent");
    assert_eq!(summary["global"]["download"][0], 25.0);
    assert_eq!(
        summary["global_qoo"]["download_total"]
            .as_array()
            .map(Vec::len),
        Some(15),
        "the QoO history is fifteen one-minute slots"
    );

    let heatmap = call(
        &client,
        "libreqos_executive_heatmap",
        json!({ "metric": "download", "kind": "site", "page_size": 900 }),
    )
    .await;
    assert_eq!(heatmap["query"]["metric"], "download");
    assert_eq!(heatmap["query"]["kind"], "site");
    assert_eq!(heatmap["query"]["page_size"], 250, "the handler clamps");
    assert_eq!(heatmap["rows"][0]["unit"], "utilization_percent");

    let leaderboard = call(
        &client,
        "libreqos_executive_leaderboard",
        json!({ "kind": "top_asns_by_traffic" }),
    )
    .await;
    assert_eq!(leaderboard["query"]["kind"], "top_asns_by_traffic");
    assert_eq!(leaderboard["rows"][0]["asn"], 64_500);
}

/// The four network documents answer through the tool surface, and an unknown
/// circuit is the MCP not-found class.
#[tokio::test]
async fn the_network_tools_report_topology_ancestors_tree_and_live() {
    let client = coverage_client(coverage_fixture()).await;

    let topology = call(
        &client,
        "libreqos_network_topology",
        json!({ "page_size": 900 }),
    )
    .await;
    assert_eq!(topology["schema_version"], 3);
    assert_eq!(topology["writable"], false);
    assert_eq!(topology["query"]["page_size"], 250);
    assert_eq!(topology["nodes"][0]["node_id"], COVERAGE_NODE);

    let ancestors = call(
        &client,
        "libreqos_circuit_ancestors",
        json!({ "circuit_id": COVERAGE_CIRCUIT }),
    )
    .await;
    assert_eq!(ancestors["parent_node_id"], "site-child");
    assert_eq!(ancestors["effective_rate_mbps"]["down"], 12.5);
    assert_eq!(ancestors["sites"][0]["tree_index"], 1);
    assert_eq!(ancestors["sites"][1]["synthetic"], true);

    let missing = call_error(
        &client,
        "libreqos_circuit_ancestors",
        json!({ "circuit_id": UNKNOWN_CIRCUIT }),
    )
    .await;
    assert_eq!(missing.code, ErrorCode::RESOURCE_NOT_FOUND);
    assert_eq!(
        missing.data,
        Some(json!({ "status": 404 })),
        "the HTTP status rides along"
    );

    let tree = call(
        &client,
        "libreqos_tree_circuits",
        json!({ "node_id": COVERAGE_NODE }),
    )
    .await;
    assert_eq!(tree["rows"][0]["circuit_id"], COVERAGE_CIRCUIT);
    assert_eq!(tree["rows"][0]["live"]["bytes_per_second"]["down"], 125);
    assert_eq!(tree["rows"][0]["plan_mbps"]["down"], 100.0);

    let unknown_node = call_error(
        &client,
        "libreqos_tree_circuits",
        json!({ "node_id": "no-such-node" }),
    )
    .await;
    assert_eq!(unknown_node.code, ErrorCode::RESOURCE_NOT_FOUND);

    let live = call(
        &client,
        "libreqos_circuits_live",
        json!({ "ids": [COVERAGE_CIRCUIT, "missing-circuit"] }),
    )
    .await;
    assert_eq!(live["rows"][0]["circuit_id"], COVERAGE_CIRCUIT);
    assert_eq!(live["rows"][0]["live"]["bytes_per_second"]["down"], 125);
    assert_eq!(live["missing_ids"], json!(["missing-circuit"]));

    let too_many = call_error(
        &client,
        "libreqos_circuits_live",
        json!({ "ids": (0..=250).map(|index| format!("c{index}")).collect::<Vec<_>>() }),
    )
    .await;
    assert_eq!(too_many.code, ErrorCode::INVALID_PARAMS);
    assert!(
        too_many.message.contains("at most 250"),
        "the handler's own reason must survive: {}",
        too_many.message
    );
}

/// Both activity views answer, and the ASN view refuses a flow-only argument.
#[tokio::test]
async fn the_activity_tool_reports_flows_and_asns() {
    let client = coverage_client(coverage_fixture()).await;

    let flows = call(
        &client,
        "libreqos_circuit_activity",
        json!({ "circuit_id": COVERAGE_CIRCUIT }),
    )
    .await;
    assert_eq!(flows["view"], "flows");
    assert_eq!(flows["rows"][0]["retransmit_down_percent"], 5.0);
    assert!(flows["rows"][0]["retransmit_up_percent"].is_null());

    let asns = call(
        &client,
        "libreqos_circuit_activity",
        json!({ "circuit_id": COVERAGE_CIRCUIT, "view": "top_asns" }),
    )
    .await;
    assert_eq!(asns["total_asns"], 1);
    assert_eq!(asns["asns"][0]["full_rtt_nanos"], 5);

    let refused = call_error(
        &client,
        "libreqos_circuit_activity",
        json!({ "circuit_id": COVERAGE_CIRCUIT, "view": "top_asns", "sort": "rate" }),
    )
    .await;
    assert_eq!(refused.code, ErrorCode::INVALID_PARAMS);
    assert!(
        refused.message.contains("hide_small only"),
        "the API's own reason must survive: {}",
        refused.message
    );
}

/// The fleet pair answers both documents.
#[tokio::test]
async fn the_fleet_tools_report_lanes_and_impact() {
    let client = coverage_client(coverage_fixture()).await;

    let lanes = call(&client, "libreqos_virtual_lanes", json!({})).await;
    assert_eq!(lanes["enabled"], true);
    assert_eq!(lanes["lanes"][0]["entry_peak_delta_us"], 25_000);
    assert_eq!(lanes["impact"]["preserved_plan_bps"], 100_000_000);

    let overrides = call(
        &client,
        "libreqos_virtual_lanes",
        json!({ "section": "overrides" }),
    )
    .await;
    assert_eq!(overrides["overrides"][0]["enabled"], true);
    assert!(overrides["lanes"].is_null());

    let impact = call(&client, "libreqos_impact", json!({ "page_size": 1 })).await;
    assert_eq!(impact["kpis"]["throughput_down_bps"], 800_000_000);
    assert_eq!(impact["tins"][0]["throughput_bps"], 800);
    assert_eq!(impact["subscribers"][0]["circuit_id"], COVERAGE_CIRCUIT);
}

/// Every new tool refuses an argument the API's own allowlist rejects, and the
/// refusal is `invalid_params` with the status attached.
#[tokio::test]
async fn every_new_tool_refuses_a_bad_argument() {
    let client = coverage_client(coverage_fixture()).await;

    for (tool, arguments_json, needle) in [
        (
            "libreqos_executive_heatmap",
            json!({ "metric": "median", "kind": "site" }),
            "metric must be one of download, upload, rtt or retransmit",
        ),
        (
            "libreqos_executive_leaderboard",
            json!({ "kind": "slowest" }),
            "kind must be one of worst_sites_by_rtt",
        ),
        (
            "libreqos_tree_circuits",
            json!({ "node_id": COVERAGE_NODE, "sort": "median" }),
            "sort must be one of circuit_name",
        ),
        (
            "libreqos_circuit_activity",
            json!({ "circuit_id": COVERAGE_CIRCUIT, "view": "sankey" }),
            "view must be one of flows or top_asns",
        ),
        (
            "libreqos_virtual_lanes",
            json!({ "section": "fleet" }),
            "section must be one of active_lanes",
        ),
        (
            "libreqos_impact",
            json!({ "window_mins": 30 }),
            "window_mins must be one of 15, 60 or 1440",
        ),
        (
            "libreqos_circuits_live",
            json!({ "ids": [] }),
            "ids must contain at least one circuit id",
        ),
    ] {
        let refusal = call_error(&client, tool, arguments_json).await;
        assert_eq!(refusal.code, ErrorCode::INVALID_PARAMS, "{tool}");
        assert!(
            refusal.message.contains(needle),
            "{tool}: the API's own reason must survive, got {}",
            refusal.message
        );
        assert_eq!(
            refusal.data,
            Some(json!({ "status": 400 })),
            "{tool} must carry its status"
        );
    }
}

/// A source that has not measured answers `unavailable`, never zeros; and a
/// broken required file is the MCP internal-error class.
#[tokio::test]
async fn the_coverage_tools_report_unavailable_and_failed_sources() {
    // No readers wired at all: every document answers its honest unavailable.
    let uri = spawn(state_with(populated_inventory)).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");

    for tool in [
        "libreqos_executive_summary",
        "libreqos_network_topology",
        "libreqos_virtual_lanes",
        "libreqos_impact",
    ] {
        let answer = call(&client, tool, json!({})).await;
        assert_eq!(answer["state"], "unavailable", "{tool}");
        assert!(
            !answer["unavailable_reasons"]
                .as_array()
                .expect("a list")
                .is_empty(),
            "{tool} must name its reason"
        );
    }

    // A required topology file that cannot be read is a failure, not an empty
    // document.
    let broken = CoverageReaders {
        network_topology: Some(broken_topology),
        ..coverage_fixture()
    };
    let client = coverage_client(broken).await;
    let failure = call_error(&client, "libreqos_network_topology", json!({})).await;
    assert_eq!(failure.code, ErrorCode::INTERNAL_ERROR);
    assert!(
        failure.message.contains("topology_state_unreadable"),
        "{}",
        failure.message
    );
    assert_eq!(failure.data, Some(json!({ "status": 500 })));
}

/// A submitter with a fixed outcome, recording every message it receives.
fn fixed_submitter(
    outcome: Result<i64, SuggestionSubmitError>,
) -> (SuggestionSubmitter, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_for_callback = seen.clone();
    let submitter: SuggestionSubmitter = Arc::new(move |message| {
        seen_for_callback
            .lock()
            .expect("the seen lock is not poisoned")
            .push(message);
        let outcome = outcome;
        Box::pin(async move { outcome })
    });
    (submitter, seen)
}

/// The suggestion tool trims the message, hands it to the daemon callback and
/// returns the callback's id in the shared `{"id": integer}` shape.
#[tokio::test]
async fn the_submit_suggestion_tool_trims_and_returns_the_created_id() {
    let (submitter, seen) = fixed_submitter(Ok(9876));
    let uri = spawn_with_submitter(state_with(populated_inventory), submitter).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");

    let answer = call(
        &client,
        "libreqos_submit_suggestion",
        json!({ "message": "  hello world  " }),
    )
    .await;
    assert_eq!(answer, json!({ "id": 9876 }));
    assert_eq!(
        *seen.lock().expect("the seen lock is not poisoned"),
        vec!["hello world".to_string()],
        "the callback receives the trimmed message"
    );
}

/// Invalid messages fail locally as `invalid_params` and never reach the
/// daemon callback: blank, NUL-bearing and over 4096 UTF-8 bytes are refused.
#[tokio::test]
async fn the_submit_suggestion_tool_rejects_invalid_messages_locally() {
    let (submitter, seen) = fixed_submitter(Ok(1));
    let uri = spawn_with_submitter(state_with(populated_inventory), submitter).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");

    let too_long = "x".repeat(4097);
    for (message, needle) in [
        (json!("   \n"), "must not be empty"),
        (json!("hello\u{0000}world"), "NUL"),
        (json!(too_long), "4096"),
    ] {
        let error = call_error(
            &client,
            "libreqos_submit_suggestion",
            json!({ "message": message }),
        )
        .await;
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS, "{message}");
        assert!(
            error.message.contains(needle),
            "the local validation reason must name {needle:?}: {}",
            error.message
        );
    }
    assert!(
        seen.lock()
            .expect("the seen lock is not poisoned")
            .is_empty(),
        "invalid messages must not reach the daemon callback"
    );
}

/// Drives one suggestion failure variant through the mounted MCP transport and
/// returns the client-visible error for the given message.
async fn suggestion_failure(outcome: SuggestionSubmitError, message: &str) -> ErrorData {
    let (submitter, _) = fixed_submitter(Err(outcome));
    let uri = spawn_with_submitter(state_with(populated_inventory), submitter).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");
    call_error(
        &client,
        "libreqos_submit_suggestion",
        json!({ "message": message }),
    )
    .await
}

/// Rate limiting and unavailability are distinct sanitized MCP errors; a
/// server-side rejection is `invalid_params`, and a decoy secret in the message
/// never reaches the error message or data.
#[tokio::test]
async fn the_submit_suggestion_tool_distinguishes_failures() {
    const DECOY: &str = "supersecret-token";
    let limited = suggestion_failure(SuggestionSubmitError::RateLimited, DECOY).await;
    assert_eq!(limited.code, ErrorCode::INTERNAL_ERROR);
    assert_eq!(limited.data, Some(json!({ "reason": "rate_limited" })));
    assert!(limited.message.contains("limiting"));

    let unavailable = suggestion_failure(SuggestionSubmitError::Unavailable, DECOY).await;
    assert_eq!(unavailable.code, ErrorCode::INTERNAL_ERROR);
    assert_eq!(unavailable.data, Some(json!({ "reason": "unavailable" })));
    assert_ne!(limited.message, unavailable.message);

    let rejected = suggestion_failure(SuggestionSubmitError::Rejected, DECOY).await;
    assert_eq!(rejected.code, ErrorCode::INVALID_PARAMS);

    for error in [&limited, &unavailable, &rejected] {
        let serialized = serde_json::to_string(error).expect("the error serializes");
        let serialized_data =
            serde_json::to_string(&error.data).expect("the error data serializes");
        assert!(!error.message.contains(DECOY));
        assert!(!serialized.contains(DECOY));
        assert!(!serialized_data.contains(DECOY));
        assert!(!format!("{error:?}").contains(DECOY));
    }
}

/// A node with no suggestion callback wired answers a sanitized unavailable
/// error instead of failing to serve the tool.
#[tokio::test]
async fn a_node_without_a_suggestion_callback_answers_unavailable() {
    let uri = spawn(state_with(populated_inventory)).await;
    let client =
        ().serve(StreamableHttpClientTransport::from_uri(uri))
            .await
            .expect("the MCP handshake succeeds");
    let error = call_error(
        &client,
        "libreqos_submit_suggestion",
        json!({ "message": "hello" }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
    assert_eq!(error.data, Some(json!({ "reason": "unavailable" })));
}
