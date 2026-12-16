//! The MCP server: its identity, its tool set, and the error mapping that keeps
//! a failed measurement out of a tool answer.
//!
//! Every measurement tool is a thin adapter over the `lqos_api` handler that
//! answers the matching `/api/v3` route, run in this process against the same
//! [`ApiState`]: no HTTP loopback, no second client, no internal bypass key.
//! `libreqos_submit_suggestion` is the one exception: it hands the validated
//! message to a daemon-supplied callback, so this crate carries no HTTP client,
//! URL configuration or credential.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Json as ApiJson;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use lqos_api::api::{
    ApiState, CircuitActivityQuery, CircuitsLiveQuery, EthernetCapsQuery, ExecutiveHeatmapQuery,
    ExecutiveLeaderboardQuery, IdentifyQuery, ImpactQuery, TopologyQuery, TreeCircuitsQuery,
    VirtualLanesQuery,
};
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

/// The future one suggestion submission returns.
pub type SuggestionFuture =
    Pin<Box<dyn Future<Output = Result<i64, SuggestionSubmitError>> + Send>>;

/// The daemon-owned callback that posts one already-validated suggestion to
/// Insight and returns the created suggestion's numeric id.
pub type SuggestionSubmitter = Arc<dyn Fn(String) -> SuggestionFuture + Send + Sync>;

/// Why a validated suggestion could not be submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionSubmitError {
    /// The service rejected the message as invalid or too large (HTTP 400/413).
    Rejected,
    /// The service is rate limiting submissions (HTTP 429).
    RateLimited,
    /// The service is unavailable, answered an unexpected status, or returned
    /// an unusable body.
    Unavailable,
}

/// A submitter for a node with no suggestion endpoint wired: the tool answers
/// `Unavailable` instead of failing to build the server.
pub fn unavailable_submitter() -> SuggestionSubmitter {
    Arc::new(|_| Box::pin(async { Err(SuggestionSubmitError::Unavailable) }))
}

/// The MCP server: the daemon's API state, the suggestion callback and the
/// tool router.
///
/// One instance serves one session; the state is shared, so every session reads
/// the same daemon-owned inputs.
#[derive(Clone)]
pub struct LibreQosServer {
    state: Arc<ApiState>,
    suggestion_submitter: SuggestionSubmitter,
    tool_router: ToolRouter<Self>,
}

/// The `libreqos_submit_suggestion` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct SubmitSuggestionArgs {
    /// Anonymous suggestion or feedback message for the Insight team. Leading
    /// and trailing whitespace is trimmed; 1..=4096 UTF-8 bytes after trimming;
    /// must not contain NUL. The user should direct what it says: never include
    /// secrets, credentials or customer data.
    message: String,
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

/// The `libreqos_executive_heatmap` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct ExecutiveHeatmapArgs {
    /// Metric to read: `download`, `upload`, `rtt` or `retransmit`. Required.
    metric: String,
    /// Entity kind to read: `site`, `circuit` or `asn`. Required.
    kind: String,
    /// Zero-based page index. Defaults to 0.
    page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    page_size: Option<usize>,
    /// Case-insensitive text matched against the row label, circuit id and ASN.
    search: Option<String>,
    /// Order: `latest_value` (default), `label` or `sample_count`.
    sort: Option<String>,
    /// Whether the order runs from largest/last to smallest/first. Defaults to
    /// true.
    descending: Option<bool>,
}

/// The `libreqos_executive_leaderboard` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct ExecutiveLeaderboardArgs {
    /// View to read: `worst_sites_by_rtt`, `oversubscribed_sites`,
    /// `sites_due_upgrade`, `circuits_due_upgrade` or `top_asns_by_traffic`.
    /// Required.
    kind: String,
    /// Zero-based page index. Defaults to 0.
    page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    page_size: Option<usize>,
    /// Case-insensitive text matched against the row's site, circuit or ASN
    /// fields.
    search: Option<String>,
}

/// The `libreqos_network_topology` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct NetworkTopologyArgs {
    /// Zero-based page index. Defaults to 0.
    page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    page_size: Option<usize>,
}

/// The `libreqos_circuit_ancestors` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct CircuitAncestorsArgs {
    /// The circuit id to resolve.
    circuit_id: String,
}

/// The `libreqos_tree_circuits` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct TreeCircuitsArgs {
    /// The selected tree node's stable id. Required.
    node_id: String,
    /// Zero-based page index. Defaults to 0.
    page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    page_size: Option<usize>,
    /// Case-insensitive text matched against the line's searchable fields.
    search: Option<String>,
    /// Order: `circuit_name` (default), `last_seen`, `throughput_down` or
    /// `throughput_up`.
    sort: Option<String>,
    /// Whether the order runs from largest/last to smallest/first. Defaults to
    /// true.
    descending: Option<bool>,
}

/// The `libreqos_circuits_live` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct CircuitsLiveArgs {
    /// Circuit ids to report, in the order the answer should keep. At most 250.
    ids: Vec<String>,
}

/// The `libreqos_circuit_activity` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct CircuitActivityArgs {
    /// The circuit id to report.
    circuit_id: String,
    /// View to serve: `flows` (default) or `top_asns`.
    view: Option<String>,
    /// Hide flows below the daemon's small-flow threshold. Defaults to false.
    hide_small: Option<bool>,
    /// Flow-table order: `rate` (default), `protocol`, `bytes`, `packets`,
    /// `retransmits`, `rtt`, `qoo`, `asn`, `country` or `ip`.
    sort: Option<String>,
    /// Whether the flow table runs from largest to smallest. Defaults to true.
    descending: Option<bool>,
    /// Zero-based page index. Defaults to 0.
    page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    page_size: Option<usize>,
}

/// The `libreqos_virtual_lanes` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct VirtualLanesArgs {
    /// Section to serve: `active_lanes` (default), `shared_nodes` or
    /// `overrides`.
    section: Option<String>,
    /// Zero-based page index. Defaults to 0.
    page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    page_size: Option<usize>,
    /// History window in minutes: `15`, `60` or `1440`. Omit for no history.
    window_mins: Option<u32>,
}

/// The `libreqos_impact` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
struct ImpactArgs {
    /// Zero-based page index for the subscriber table. Defaults to 0.
    page: Option<usize>,
    /// Rows per page, clamped to 1..=250. Defaults to 100.
    page_size: Option<usize>,
    /// History window in minutes: `15`, `60` or `1440`. Omit for no history.
    window_mins: Option<u32>,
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

/// The largest suggestion message accepted, after trimming, in UTF-8 bytes.
const MAX_SUGGESTION_MESSAGE_BYTES: usize = 4096;

/// Trims and validates one suggestion message before it reaches the daemon
/// callback, so an empty, oversized or NUL-bearing message never leaves the
/// node.
fn validate_suggestion_message(message: &str) -> Result<String, ErrorData> {
    let trimmed = message.trim();
    if trimmed.contains('\0') {
        return Err(ErrorData::invalid_params(
            "message must not contain NUL characters",
            None,
        ));
    }
    if trimmed.is_empty() {
        return Err(ErrorData::invalid_params("message must not be empty", None));
    }
    if trimmed.len() > MAX_SUGGESTION_MESSAGE_BYTES {
        return Err(ErrorData::invalid_params(
            format!("message must be at most {MAX_SUGGESTION_MESSAGE_BYTES} UTF-8 bytes"),
            None,
        ));
    }
    Ok(trimmed.to_string())
}

/// Maps a submission failure to a sanitized MCP error. No response body from
/// the remote service is carried in the message or the data.
fn suggestion_error(error: SuggestionSubmitError) -> ErrorData {
    match error {
        SuggestionSubmitError::Rejected => {
            ErrorData::invalid_params("the suggestion was rejected by the service", None)
        }
        SuggestionSubmitError::RateLimited => ErrorData::internal_error(
            "the suggestion service is rate limiting requests; try again later",
            Some(serde_json::json!({ "reason": "rate_limited" })),
        ),
        SuggestionSubmitError::Unavailable => ErrorData::internal_error(
            "the suggestion service is unavailable; try again later",
            Some(serde_json::json!({ "reason": "unavailable" })),
        ),
    }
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
    /// Builds the server over the daemon's published state and the daemon's
    /// suggestion callback.
    pub fn new(state: Arc<ApiState>, suggestion_submitter: SuggestionSubmitter) -> Self {
        Self {
            state,
            suggestion_submitter,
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
        answered(
            lqos_api::get_circuit_stats_by_id(Path(args.circuit_id), State(self.state.clone()))
                .await,
        )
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

    #[tool(
        name = "libreqos_executive_summary",
        description = "Report the executive dashboard: catalog counts, the current global heatmap and QoO history, top ASNs and oversubscribed sites."
    )]
    async fn executive_summary(&self) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(lqos_api::executive_summary(State(self.state.clone())).await)
    }

    #[tool(
        name = "libreqos_executive_heatmap",
        description = "Report one page of per-entity executive history for one metric and one entity kind over the recent fifteen one-minute slots."
    )]
    async fn executive_heatmap(
        &self,
        Parameters(args): Parameters<ExecutiveHeatmapArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(
            lqos_api::executive_heatmap(
                State(self.state.clone()),
                Query(ExecutiveHeatmapQuery {
                    metric: Some(args.metric),
                    kind: Some(args.kind),
                    page: args.page,
                    page_size: args.page_size,
                    search: args.search,
                    sort: args.sort,
                    descending: args.descending,
                }),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_executive_leaderboard",
        description = "Report one page of one current executive ranking: worst sites by RTT, oversubscribed sites, sites or circuits due upgrade, or top ASNs by traffic."
    )]
    async fn executive_leaderboard(
        &self,
        Parameters(args): Parameters<ExecutiveLeaderboardArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(
            lqos_api::executive_leaderboard(
                State(self.state.clone()),
                Query(ExecutiveLeaderboardQuery {
                    kind: Some(args.kind),
                    page: args.page,
                    page_size: args.page_size,
                    search: args.search,
                }),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_network_topology",
        description = "Report the current resolved topology: each node's current and effective parents, its attachments and its saved operator override."
    )]
    async fn network_topology(
        &self,
        Parameters(args): Parameters<NetworkTopologyArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(
            lqos_api::network_topology(
                State(self.state.clone()),
                Query(TopologyQuery {
                    page: args.page,
                    page_size: args.page_size,
                }),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_circuit_ancestors",
        description = "Report one circuit's current effective parent chain, from its parent up to the synthetic root, with each site's stable id and join hashes."
    )]
    async fn circuit_ancestors(
        &self,
        Parameters(args): Parameters<CircuitAncestorsArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(
            lqos_api::circuit_ancestors(Path(args.circuit_id), State(self.state.clone())).await,
        )
    }

    #[tool(
        name = "libreqos_tree_circuits",
        description = "List the circuits attached to one tree node, with their current live rates, plans and Ethernet-cap badges."
    )]
    async fn tree_circuits(
        &self,
        Parameters(args): Parameters<TreeCircuitsArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(
            lqos_api::tree_circuits(
                State(self.state.clone()),
                Query(TreeCircuitsQuery {
                    node_id: Some(args.node_id),
                    page: args.page,
                    page_size: args.page_size,
                    search: args.search,
                    sort: args.sort,
                    descending: args.descending,
                }),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_circuits_live",
        description = "Report current live metrics for a batch of up to 250 circuit ids, in the order given, naming any id the live map did not carry."
    )]
    async fn circuits_live(
        &self,
        Parameters(args): Parameters<CircuitsLiveArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        // The handler owns the batch validation (blank ids, the 250 cap,
        // deduplication) and the 400 it answers; the tool hands it the array.
        let encoded = serde_json::to_string(&args.ids).map_err(|err| {
            ErrorData::invalid_params(format!("ids must be a JSON array of strings: {err}"), None)
        })?;
        answered_ok(
            lqos_api::circuits_live(
                State(self.state.clone()),
                Query(CircuitsLiveQuery { ids: Some(encoded) }),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_circuit_activity",
        description = "Report one circuit's current live flows or its top ASNs, with retransmit percentages, RTT and QoO."
    )]
    async fn circuit_activity(
        &self,
        Parameters(args): Parameters<CircuitActivityArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(
            lqos_api::circuit_activity(
                Path(args.circuit_id),
                State(self.state.clone()),
                Query(CircuitActivityQuery {
                    view: args.view,
                    hide_small: args.hide_small,
                    sort: args.sort,
                    descending: args.descending,
                    page: args.page,
                    page_size: args.page_size,
                }),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_virtual_lanes",
        description = "Report the current ACM virtual-lane fleet: one section of active lanes, shared nodes or overrides, plus the rolling impact counters."
    )]
    async fn virtual_lanes(
        &self,
        Parameters(args): Parameters<VirtualLanesArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(
            lqos_api::virtual_lanes(
                State(self.state.clone()),
                Query(VirtualLanesQuery {
                    section: args.section,
                    page: args.page,
                    page_size: args.page_size,
                    window_mins: args.window_mins,
                }),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_impact",
        description = "Report the current fleet Shaping Impact: KPIs, CAKE tins, QoO distribution, congestion attribution and the ranked protected subscribers."
    )]
    async fn impact(
        &self,
        Parameters(args): Parameters<ImpactArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        answered_ok(
            lqos_api::impact(
                State(self.state.clone()),
                Query(ImpactQuery {
                    page: args.page,
                    page_size: args.page_size,
                    window_mins: args.window_mins,
                }),
            )
            .await,
        )
    }

    #[tool(
        name = "libreqos_submit_suggestion",
        description = "Send an anonymous suggestion or feedback message to the Insight team; no account data is read or written. Use only when the user asks; do not include secrets or customer data.",
        annotations(
            title = "Submit a LibreQoS suggestion",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn submit_suggestion(
        &self,
        Parameters(args): Parameters<SubmitSuggestionArgs>,
    ) -> Result<ToolJson<Value>, ErrorData> {
        let message = validate_suggestion_message(&args.message)?;
        let id = (self.suggestion_submitter)(message)
            .await
            .map_err(suggestion_error)?;
        encoded(serde_json::json!({ "id": id }))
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
    const PINNED_INSTRUCTIONS: &str = "LibreQoS reports network performance now and in the very recent past. Its measurement tools are read-only; libreqos_submit_suggestion sends a user-directed anonymous suggestion to the Insight team and reads or writes no account data. Use identify to resolve ambiguous circuit or site names, and ask the user when multiple candidates remain. Long-term trends and historical analysis belong to Insight. Missing or unavailable measurements do not mean zero.";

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

    /// The suggestion message is trimmed, must be nonblank and NUL-free, and is
    /// bounded in UTF-8 bytes rather than characters.
    #[test]
    fn a_suggestion_message_is_trimmed_and_bounded() {
        assert_eq!(
            validate_suggestion_message("  hello world \n").expect("plain message"),
            "hello world"
        );
        let too_many_ascii = "x".repeat(MAX_SUGGESTION_MESSAGE_BYTES + 1);
        let too_many_multibyte = "é".repeat(2049);
        for (message, needle) in [
            ("   \n\t", "must not be empty"),
            ("hello\0world", "NUL"),
            (too_many_ascii.as_str(), "4096"),
            (too_many_multibyte.as_str(), "4096"),
        ] {
            let error = validate_suggestion_message(message).expect_err("invalid message");
            assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(
                error.message.contains(needle),
                "the validation reason must name {needle:?}: {}",
                error.message
            );
        }
        let boundary = "é".repeat(2048);
        assert_eq!(boundary.len(), MAX_SUGGESTION_MESSAGE_BYTES);
        assert_eq!(
            validate_suggestion_message(&boundary).expect("the byte limit is inclusive"),
            boundary
        );
    }

    /// A submission failure is a sanitized MCP error, and rate limiting is
    /// distinguishable from unavailability.
    #[test]
    fn a_suggestion_failure_is_sanitized_and_rate_limiting_is_distinct() {
        let limited = suggestion_error(SuggestionSubmitError::RateLimited);
        assert_eq!(limited.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        assert_eq!(
            limited.data,
            Some(serde_json::json!({ "reason": "rate_limited" }))
        );
        let unavailable = suggestion_error(SuggestionSubmitError::Unavailable);
        assert_eq!(unavailable.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        assert_eq!(
            unavailable.data,
            Some(serde_json::json!({ "reason": "unavailable" }))
        );
        assert_ne!(limited.message, unavailable.message);
        let rejected = suggestion_error(SuggestionSubmitError::Rejected);
        assert_eq!(rejected.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }
}
