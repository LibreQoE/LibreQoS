//! The MCP server: its identity, its read-only tool set, and the error mapping
//! that keeps a failed measurement out of a tool answer.
//!
//! Every tool is a thin adapter over the `lqos_api` handler that answers the
//! matching `/api/v3` route, run in this process against the same [`ApiState`]:
//! no HTTP loopback, no second client, no internal bypass key.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json as ApiJson;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use lqos_api::api::{ApiState, EthernetCapsQuery, IdentifyQuery};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json as ToolJson, Parameters};
use rmcp::model::{ErrorData, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `serverInfo.name` a client sees.
pub const SERVER_NAME: &str = "libreqos";

/// The `initialize` instructions: what this server is for, and what it is not.
///
/// Defined once in [`lqos_api::mcp_docs`] so the served API documentation
/// quotes exactly what this server sends. Pinned verbatim by a test: the wording
/// is part of the product surface, so a later edit has to change the test too.
pub use lqos_api::mcp_docs::MCP_INSTRUCTIONS as INSTRUCTIONS;

/// The read-only MCP server: the daemon's API state plus the tool router.
///
/// One instance serves one session; the state is shared, so every session reads
/// the same daemon-owned inputs.
#[derive(Clone)]
pub struct LibreQosServer {
    state: Arc<ApiState>,
    tool_router: ToolRouter<Self>,
}

/// The `libreqos_identify` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct IdentifyArgs {
    /// A circuit id, a site id or name, or an IP address to rank.
    query: String,
    /// Maximum candidates to return, 1..=50. Defaults to 20.
    limit: Option<u32>,
}

/// The `libreqos_ethernet_caps` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct EthernetCapsArgs {
    /// Zero-based page index. Defaults to 0.
    page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    page_size: Option<usize>,
    /// Case-insensitive text matched against target id/name, parent node, tier
    /// label, limiting device and interface.
    search: Option<String>,
    /// Tier filter: `TenM`, `HundredM` or `GigPlus`. Omit for every tier.
    tier: Option<String>,
}

/// The `libreqos_circuit` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct CircuitArgs {
    /// The circuit id to report.
    circuit_id: String,
}

/// The `libreqos_site` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct SiteArgs {
    /// The site or node name to report.
    node_name: String,
}

/// Maps an API `(status, message)` answer to the MCP error class a client can
/// act on: a missing resource, a bad request, or a real failure.
fn api_error(status: StatusCode, message: String) -> ErrorData {
    let data = Some(serde_json::json!({ "status": status.as_u16() }));
    if status == StatusCode::NOT_FOUND {
        ErrorData::resource_not_found(message, data)
    } else if status.is_client_error() {
        ErrorData::invalid_params(message, data)
    } else {
        ErrorData::internal_error(message, data)
    }
}

/// Encodes the handler's own JSON, so the tool answer is the v3 contract itself
/// rather than a second copy of its types.
fn encoded<T: Serialize>(body: T) -> Result<ToolJson<Value>, ErrorData> {
    serde_json::to_value(body).map(ToolJson).map_err(|err| {
        ErrorData::internal_error(format!("the API answer could not be encoded: {err}"), None)
    })
}

/// Turns a handler answer into the tool's JSON, or into an MCP error.
fn answered<T: Serialize>(
    result: Result<(StatusCode, ApiJson<T>), (StatusCode, String)>,
) -> Result<ToolJson<Value>, ErrorData> {
    match result {
        Ok((_status, ApiJson(body))) => encoded(body),
        Err((status, message)) => Err(api_error(status, message)),
    }
}

/// The same, for a handler that only ever answers `Json`.
fn answered_ok<T: Serialize>(
    result: Result<ApiJson<T>, (StatusCode, String)>,
) -> Result<ToolJson<Value>, ErrorData> {
    answered(result.map(|json| (StatusCode::OK, json)))
}

/// The `GET /identify` query extractor, built from typed tool arguments.
///
/// The handler keeps its parameter fields private, so the tool goes through the
/// same extractor the HTTP route uses: the arguments are encoded exactly as a
/// caller would send them, which keeps one ranking contract for both surfaces.
fn identify_query(args: &IdentifyArgs) -> Result<Query<IdentifyQuery>, ErrorData> {
    let mut query = String::from("query=");
    query.push_str(&utf8_percent_encode(&args.query, NON_ALPHANUMERIC).to_string());
    if let Some(limit) = args.limit {
        query.push_str(&format!("&limit={limit}"));
    }
    let uri: axum::http::Uri = format!("/identify?{query}").parse().map_err(|err| {
        ErrorData::invalid_params(
            format!("the query is not a valid request target: {err}"),
            None,
        )
    })?;
    Query::try_from_uri(&uri).map_err(|err| {
        ErrorData::invalid_params(format!("the query parameters are invalid: {err}"), None)
    })
}

#[tool_router]
impl LibreQosServer {
    /// Builds the server over the daemon's published state.
    pub fn new(state: Arc<ApiState>) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        name = "libreqos_identify",
        description = "Resolve a circuit id, a site id or name, or an IP address to ranked candidates from the current catalog, best first."
    )]
    async fn identify(
        &self,
        Parameters(args): Parameters<IdentifyArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        let query = identify_query(&args)?;
        answered_ok(lqos_api::identify(State(self.state.clone()), query).await)
    }

    #[tool(
        name = "libreqos_status",
        description = "Report the node's current health, throughput, system and active-user snapshot."
    )]
    async fn status(&self) -> Result<ToolJson<Value>, ErrorData> {
        answered(
            lqos_api::status_snapshot(
                State(self.state.clone()),
                Query(HashMap::<String, String>::new()),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_throughput",
        description = "Report the node's current throughput: bits and packets per second, down and up."
    )]
    async fn throughput(&self) -> Result<ToolJson<Value>, ErrorData> {
        answered(lqos_api::current_throughput().await)
    }

    #[tool(
        name = "libreqos_circuit",
        description = "Report current metrics for one circuit by circuit id."
    )]
    async fn circuit(
        &self,
        Parameters(args): Parameters<CircuitArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered(lqos_api::get_circuit_stats_by_id(Path(args.circuit_id)).await)
    }

    #[tool(
        name = "libreqos_site",
        description = "Report the current network-map entries for one site or node by name."
    )]
    async fn site(
        &self,
        Parameters(args): Parameters<SiteArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered(lqos_api::get_network_node_by_name(Path(args.node_name)).await)
    }

    #[tool(
        name = "libreqos_network_map",
        description = "Report the full current network map: the topology with its live rates."
    )]
    async fn network_map(&self) -> Result<ToolJson<Value>, ErrorData> {
        answered(lqos_api::get_full_network_map().await)
    }

    #[tool(
        name = "libreqos_rtt_histogram",
        description = "Report the RTT histogram of very recent circuit measurements."
    )]
    async fn rtt_histogram(&self) -> Result<ToolJson<Value>, ErrorData> {
        answered(lqos_api::rtt_histogram().await)
    }

    #[tool(
        name = "libreqos_retransmits",
        description = "Report the current aggregate TCP retransmit summary and packet counts."
    )]
    async fn retransmits(&self) -> Result<ToolJson<Value>, ErrorData> {
        answered(lqos_api::retransmit_summary().await)
    }

    #[tool(
        name = "libreqos_ethernet_caps",
        description = "List the circuits and topology nodes whose negotiated Ethernet speed caps their shaped rate, with the limiting device and interface."
    )]
    async fn ethernet_caps(
        &self,
        Parameters(args): Parameters<EthernetCapsArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        // The handler owns the tier parsing and the 400 it answers; the tool
        // passes the arguments through unchanged so both surfaces agree.
        answered_ok(
            lqos_api::ethernet_caps(Query(EthernetCapsQuery {
                page: args.page,
                page_size: args.page_size,
                search: args.search,
                tier: args.tier,
            }))
            .await,
        )
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for LibreQosServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The instructions verbatim. A wording change is a product change: update
    /// this literal and [`INSTRUCTIONS`] together.
    ///
    /// Their delivery to a client — the name, the version and these instructions
    /// on the wire, and the exact tool allowlist — is pinned by
    /// `tests/mcp_client.rs` against a real handshake, so only the wording itself
    /// is left to check here.
    const PINNED_INSTRUCTIONS: &str = "LibreQoS reports network performance now and in the very recent past. These tools are read-only. Use identify to resolve ambiguous circuit or site names, and ask the user when multiple candidates remain. Long-term trends and historical analysis belong to Insight. Missing or unavailable measurements do not mean zero.";

    /// The instructions are the pinned string, exactly.
    #[test]
    fn instructions_are_the_pinned_string() {
        assert_eq!(INSTRUCTIONS, PINNED_INSTRUCTIONS);
    }

    /// A failed request becomes the MCP error class a client can act on, and a
    /// failed measurement is never answered as a value.
    #[test]
    fn a_missing_resource_a_bad_request_and_a_failure_map_to_three_errors() {
        let missing = api_error(StatusCode::NOT_FOUND, "no such circuit".to_string());
        assert_eq!(missing.code, rmcp::model::ErrorCode::RESOURCE_NOT_FOUND);
        assert_eq!(missing.message, "no such circuit");

        let rejected = api_error(
            StatusCode::BAD_REQUEST,
            "limit must be in 1..=50".to_string(),
        );
        assert_eq!(rejected.code, rmcp::model::ErrorCode::INVALID_PARAMS);

        let failed = api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to connect to bus".to_string(),
        );
        assert_eq!(failed.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        assert_eq!(
            failed.data,
            Some(serde_json::json!({ "status": 500 })),
            "the API status rides along so a caller can tell the failure apart"
        );
    }
}
