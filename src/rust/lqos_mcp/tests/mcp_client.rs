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

/// A state built from one inventory handle and nothing else the tools under
/// test read.
fn state_with(inventory: fn() -> Result<IdentifyInventory, String>) -> Arc<ApiState> {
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
    )
}

/// Serves the MCP mount on an ephemeral loopback port and returns its URL.
async fn spawn(state: Arc<ApiState>) -> String {
    let mount = lqos_api::mcp_docs::MCP_MOUNT.as_str();
    let app = axum::Router::new().nest_service(mount, lqos_mcp::service(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let address = listener.local_addr().expect("the listener has an address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}{mount}")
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
    assert_eq!(expected.len(), 9, "the shipped tool table lists nine tools");
    expected.sort();
    assert_eq!(names, expected);
    // Every tool says, in one line, that it reports current or very-recent data:
    // a client must not mistake this surface for the historical one.
    for tool in &tools {
        let description = tool
            .description
            .as_deref()
            .unwrap_or_else(|| panic!("{} carries a description", tool.name));
        // The caps list is a configured-capacity inventory, not a measurement:
        // its pinned one-line description claims nothing about currentness.
        if tool.name.as_ref() != "libreqos_ethernet_caps" {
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
    assert_eq!(required(&tools[2]), ["query"]);
    assert_eq!(required(&tools[0]), ["circuit_id"]);
    assert_eq!(required(&tools[6]), ["node_name"]);
    assert!(
        required(&tools[1]).is_empty(),
        "ethernet_caps takes only optional filters"
    );
    assert!(
        required(&tools[8]).is_empty(),
        "throughput takes no arguments"
    );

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
    let client = ().serve(StreamableHttpClientTransport::from_uri(uri))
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
