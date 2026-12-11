//! Read-only MCP (Model Context Protocol) surface for a LibreQoS node.
//!
//! This crate is a library, not a service. `lqosd` builds one streamable-HTTP
//! service with [`service`] and mounts it at
//! [`lqos_api::mcp_docs::MCP_MOUNT`] on the node manager's existing listener:
//! no new port, no new binary, no new unit, and
//! no second sampler or catalog. The daemon's single `Arc<ApiState>` is the
//! only input, and every tool calls the matching `lqos_api` handler in process.
//!
//! The tools report what the node measures now and in the very recent past.
//! Anything historical belongs to Insight, and a measurement the node cannot
//! produce is an error — never a zero.
//!
//! Authentication is the host's: `lqosd` guards the mount with a local API key
//! or, when `[mcp_oauth]` is configured, an OAuth access token bound to one of
//! its web accounts, on every request. This crate carries no credential logic.

mod server;

use std::sync::Arc;

use lqos_api::api::ApiState;
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;

pub use server::{INSTRUCTIONS, LibreQosServer, SERVER_NAME};

/// Largest request body one MCP POST may carry.
///
/// Tool arguments are a query string and two identifiers, so a megabyte is
/// generous; the cap keeps a malformed or hostile client from turning a cold
/// path into an allocation.
const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

/// Builds the streamable-HTTP MCP service the daemon mounts.
///
/// Sessions are in process ([`LocalSessionManager`]): a restart ends them and
/// the client re-initializes, which is the honest behaviour for a node-local
/// read-only surface. Legacy session mode keeps today's clients interoperable;
/// `json_response` covers the newer stateless request path, whose spec allows a
/// plain JSON reply (the session path streams SSE, as its spec requires, and the
/// axum mount passes those streams through unbuffered).
///
/// The `Host` allowlist is disabled on purpose. The daemon's listener is bound
/// by the operator (`webserver_listen`, LAN addresses, or loopback behind the
/// TLS proxy), so a fixed loopback list would refuse every real deployment; the
/// same listener already serves `/api/v3` with no such list, and every MCP
/// request must present a credential regardless.
pub fn service(state: Arc<ApiState>) -> StreamableHttpService<LibreQosServer, LocalSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(true)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_REQUEST_BODY_BYTES)
        .disable_allowed_hosts();
    StreamableHttpService::new(
        move || Ok(LibreQosServer::new(state.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}
