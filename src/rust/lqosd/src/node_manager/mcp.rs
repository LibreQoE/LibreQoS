//! The MCP mount at `/api/v3/mcp`.
//!
//! The MCP server is a library (`lqos_mcp`), mounted here beside the protected
//! `/api/v3` nest on the node manager's existing listener; its own crate docs
//! cover the transport and the single [`ApiState`] it reads. This module owns
//! the daemon's suggestion callback: the tool validates the message, and this
//! side posts it to Insight's public suggestion endpoint with a separate,
//! credential-free HTTP client.
//!
//! Every request — `POST`, `GET` and `DELETE`, not just `initialize` — must
//! present ONE of two credentials: a local API key as `x-bearer` (the field
//! `/api/v3` has always used) or as `Authorization: Bearer` (what MCP clients send
//! by default), or an OAuth access token minted by the embedded authorization
//! server in [`super::mcp_oauth`] for a web account. The key is checked first
//! because it needs no I/O; a token is introspected in process and re-checked
//! against the live account on every request. A web-UI `User-Token` cookie
//! authorises the HTML pages, never this mount, exactly as on `/api/v3`.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use lqos_api::api::ApiState;
use lqos_api::mcp_docs::MCP_MOUNT;
use lqos_mcp::{SuggestionSubmitError, SuggestionSubmitter};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::local_api::api_key_auth;
use super::local_api::lts::normalize_insight_base_url;
use super::mcp_oauth::{BearerRejection, McpOAuth};

/// The `Authorization` scheme that carries a local API key or an access token.
const BEARER_SCHEME: &str = "Bearer";

/// The visible system label every suggestion carries.
const SUGGESTION_SYSTEM: &str = "LibreQoS";

/// The Insight public endpoint's path, appended to the normalized Insight base.
const SUGGESTION_PATH: &str = "public/agent-suggestions";

/// Total timeout for one suggestion submission. The tool is user-directed, so a
/// slow endpoint answers an error rather than holding the MCP call open.
const SUGGESTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest success body read from the suggestion endpoint.
const MAX_SUGGESTION_RESPONSE_BYTES: usize = 8 * 1024;

/// The JSON body posted to the suggestion endpoint.
#[derive(Debug, Serialize)]
struct AgentSuggestionRequest<'a> {
    system: &'static str,
    message: &'a str,
}

/// The success body: the created suggestion's numeric id.
#[derive(Debug, Deserialize)]
struct AgentSuggestionCreated {
    id: i64,
}

/// The MCP mount: the server on its own route, behind the credential boundary.
///
/// The path is [`MCP_MOUNT`], the same constant the served OpenAPI description
/// and the manual page print, so the documentation cannot name a path this
/// router does not serve.
pub(crate) fn router(state: Arc<ApiState>, oauth: McpOAuth) -> Router {
    // `any` because the transport answers POST (messages), GET (the server's
    // stream) and DELETE (ending a session) itself. The layer wraps only this
    // route and never touches the body, so a streamed answer is passed through
    // unbuffered.
    Router::new()
        .route(
            MCP_MOUNT.as_str(),
            axum::routing::any_service(lqos_mcp::service(state, suggestion_submitter())),
        )
        .layer(axum::middleware::from_fn_with_state(
            oauth,
            require_credential,
        ))
}

/// The daemon's suggestion callback: posts the tool's validated message to the
/// configured Insight base and maps the answer into the MCP error contract.
pub(crate) fn suggestion_submitter() -> SuggestionSubmitter {
    Arc::new(|message: String| Box::pin(submit_suggestion(message)))
}

/// The validated endpoint URL for a configured `long_term_stats.lts_url`.
///
/// Reuses the shared Insight-base normalization, then rejects a base carrying
/// credentials (userinfo), a query or a fragment: this outbound request goes to
/// a public endpoint and must never send or forward such configuration.
fn suggestion_url(lts_url: Option<&str>) -> Option<String> {
    let endpoint = format!("{}{}", normalize_insight_base_url(lts_url), SUGGESTION_PATH);
    let parsed = reqwest::Url::parse(&endpoint).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(endpoint)
}

/// A dedicated client for suggestion submission.
///
/// Deliberately separate from `local_api::lts::insight_http_client`: this one
/// keeps normal TLS certificate verification (that client accepts invalid
/// certificates for the licence/signup paths), refuses redirects, explicitly
/// disables reqwest's default protocol-NACK retries, and bounds the whole
/// request to [`SUGGESTION_TIMEOUT`]. It sets no authentication, cookie or
/// node-identity header.
fn suggestion_http_client() -> Option<reqwest::Client> {
    if let Err(err) = lqos_utils::rustls::ensure_rustls_crypto_provider() {
        warn!("Unable to install the Rustls crypto provider for suggestion submission: {err}");
        return None;
    }
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(SUGGESTION_TIMEOUT)
        .retry(reqwest::retry::never())
        .build()
        .map_err(|err| {
            warn!("Unable to build the suggestion HTTP client: {err}");
            err
        })
        .ok()
}

/// Reads at most [`MAX_SUGGESTION_RESPONSE_BYTES`] and decodes the created id.
async fn read_created_id(mut response: reqwest::Response) -> Result<i64, SuggestionSubmitError> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_SUGGESTION_RESPONSE_BYTES as u64)
    {
        return Err(SuggestionSubmitError::Unavailable);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| SuggestionSubmitError::Unavailable)?
    {
        if body.len().saturating_add(chunk.len()) > MAX_SUGGESTION_RESPONSE_BYTES {
            return Err(SuggestionSubmitError::Unavailable);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<AgentSuggestionCreated>(&body)
        .map(|created| created.id)
        .map_err(|_| SuggestionSubmitError::Unavailable)
}

/// Posts one validated suggestion to `{normalized Insight base}/public/agent-suggestions`.
///
/// Side effects: performs one outbound HTTP request using the configuration
/// loaded through `lqos_config::load_config`. The tool's 4096-byte message bound
/// keeps the JSON body under the endpoint's 32768-byte body cap. Response bodies
/// are never logged or returned; errors carry only the sanitized variant.
pub(crate) async fn submit_suggestion(message: String) -> Result<i64, SuggestionSubmitError> {
    let config = lqos_config::load_config().map_err(|err| {
        warn!("Unable to load configuration for suggestion submission: {err}");
        SuggestionSubmitError::Unavailable
    })?;
    let Some(url) = suggestion_url(config.long_term_stats.lts_url.as_deref()) else {
        warn!(
            "Suggestion submission refused: the configured Insight base URL must not contain credentials, a query, or a fragment"
        );
        return Err(SuggestionSubmitError::Unavailable);
    };
    let client = suggestion_http_client().ok_or(SuggestionSubmitError::Unavailable)?;

    let response = client
        .post(&url)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(&AgentSuggestionRequest {
            system: SUGGESTION_SYSTEM,
            message: &message,
        })
        .send()
        .await
        .map_err(|err| {
            warn!("Suggestion submission to {url} failed: {err}");
            SuggestionSubmitError::Unavailable
        })?;

    match response.status() {
        StatusCode::CREATED => read_created_id(response).await,
        StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE => {
            Err(SuggestionSubmitError::Rejected)
        }
        StatusCode::TOO_MANY_REQUESTS => Err(SuggestionSubmitError::RateLimited),
        _ => Err(SuggestionSubmitError::Unavailable),
    }
}

/// The key a request presents, if any: `x-bearer` first, then `Bearer`.
fn presented_token(request: &Request) -> Option<&str> {
    if let Some(bearer) = request
        .headers()
        .get("x-bearer")
        .and_then(|value| value.to_str().ok())
    {
        return Some(bearer);
    }
    let (scheme, token) = request
        .headers()
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .trim()
        .split_once(' ')?;
    scheme
        .eq_ignore_ascii_case(BEARER_SCHEME)
        .then(|| token.trim())
}

/// The status and RFC 6750 error a rejected credential answers with.
///
/// A token that is missing, unknown, expired, revoked, addressed elsewhere, or
/// whose account has changed is `401 invalid_token`; a live token for this
/// deployment that lacks the read scope is `403 insufficient_scope`, which tells
/// a client to ask for a narrower grant rather than to authorize again.
fn rejection_status(rejection: Option<BearerRejection>) -> (StatusCode, &'static str) {
    match rejection {
        Some(BearerRejection::InsufficientScope) => (StatusCode::FORBIDDEN, "insufficient_scope"),
        Some(BearerRejection::Unauthorised) => (StatusCode::UNAUTHORIZED, "invalid_token"),
        // No credential at all. RFC 6750 section 3 has no error code for that, so
        // the body names what would have been accepted instead.
        None => (StatusCode::UNAUTHORIZED, "unauthorized"),
    }
}

/// The rejection an MCP client sees: JSON, naming the credentials this deployment
/// actually accepts, and carrying the RFC 9728 challenge when the OAuth surface is
/// configured.
fn refused(oauth: &McpOAuth, rejection: Option<BearerRejection>) -> Response {
    let (status, error) = rejection_status(rejection);
    let challenge = oauth.challenge();
    let description = if challenge.is_some() {
        "this endpoint accepts a local API key (x-bearer or Authorization: Bearer) \
         or an OAuth access token"
    } else {
        "missing or invalid local API key (x-bearer or Authorization: Bearer)"
    };
    let mut response = (
        status,
        axum::Json(serde_json::json!({
            "error": error,
            "error_description": description,
        })),
    )
        .into_response();
    if let Some(challenge) = challenge {
        response.headers_mut().insert(WWW_AUTHENTICATE, challenge);
    }
    response
}

/// Guards every MCP request with the local API key or an OAuth access token.
async fn require_credential(
    State(oauth): State<McpOAuth>,
    request: Request,
    next: Next,
) -> Response {
    let Some(token) = presented_token(&request) else {
        return refused(&oauth, None);
    };
    // The key first: it is a digest comparison against configuration, while a
    // token has to be looked up in the authorization server's store.
    if api_key_auth::verify(token).is_ok() {
        return next.run(request).await;
    }
    match oauth.verify(token).await {
        Ok(()) => next.run(request).await,
        Err(rejection) => refused(&oauth, Some(rejection)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::request::Builder;
    use axum::routing::{get, post};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tower::ServiceExt;

    /// An `initialize` request the mount answers once authorized.
    const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"host-router-test","version":"1.0"}}}"#;

    fn example_config(dir: &Path) -> String {
        include_str!("../../../lqos_config/src/etc/v15/example.toml").replacen(
            "lqos_directory = \"/opt/libreqos/src\"",
            &format!("lqos_directory = {:?}", dir.to_string_lossy()),
            1,
        )
    }

    /// One temp runtime directory plus the `lqos.conf` the mount reads, held
    /// under the shared runtime-config test lock: `load_config` is a process
    /// global, and a half-written config would be visible to another test.
    struct TempLqosConfig {
        _guard: std::sync::MutexGuard<'static, ()>,
        dir: PathBuf,
        previous: (Option<std::ffi::OsString>, Option<std::ffi::OsString>),
    }

    impl TempLqosConfig {
        fn new(label: &str, key_sha256: &str) -> Self {
            let guard = crate::test_support::runtime_config_test_lock()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir =
                std::env::temp_dir().join(format!("lqosd-mcp-{label}-{}", std::process::id()));
            std::fs::create_dir_all(dir.join("state")).expect("create the runtime dir");
            let config = example_config(&dir).replacen(
                "bearer_token = \"\"",
                &format!(
                    "bearer_token = \"\"\n\n[[local_api.keys]]\nid = \"{}\"\nname = \"{}\"\ntoken_sha256 = \"{key_sha256}\"\ncreated_at_unix = 1",
                    uuid::Uuid::nil(),
                    "mcp-test"
                ),
                1,
            );
            let config_path = dir.join("lqos.conf");
            std::fs::write(&config_path, config).expect("write the test config");

            let previous = (
                std::env::var_os("LQOS_CONFIG"),
                std::env::var_os("LQOS_DIRECTORY"),
            );
            // SAFETY: the shared runtime-config lock is held for this fixture's
            // whole lifetime, and it is the lock every config-writing test takes.
            unsafe {
                std::env::set_var("LQOS_CONFIG", &config_path);
                std::env::set_var("LQOS_DIRECTORY", &dir);
            }
            lqos_config::clear_cached_config();
            Self {
                _guard: guard,
                dir,
                previous,
            }
        }

        /// Points the loaded configuration at a test Insight base URL.
        fn set_lts_url(&self, lts_url: &str) {
            let path = self.dir.join("lqos.conf");
            let raw = std::fs::read_to_string(&path).expect("read the test config");
            let mut updated = raw
                .lines()
                .filter(|line| !line.trim_start().starts_with("lts_url ="))
                .collect::<Vec<_>>()
                .join("\n");
            let marker = "[long_term_stats]\ngather_stats = true";
            assert!(
                updated.contains(marker),
                "the example config carries the long_term_stats section"
            );
            updated = updated.replacen(marker, &format!("{marker}\nlts_url = {lts_url:?}"), 1);
            if raw.ends_with('\n') {
                updated.push('\n');
            }
            std::fs::write(&path, updated).expect("write the test config with lts_url");
            lqos_config::clear_cached_config();
        }
    }

    impl Drop for TempLqosConfig {
        fn drop(&mut self) {
            match &self.previous.0 {
                Some(value) => unsafe { std::env::set_var("LQOS_CONFIG", value) },
                None => unsafe { std::env::remove_var("LQOS_CONFIG") },
            }
            match &self.previous.1 {
                Some(value) => unsafe { std::env::set_var("LQOS_DIRECTORY", value) },
                None => unsafe { std::env::remove_var("LQOS_DIRECTORY") },
            }
            lqos_config::clear_cached_config();
            crate::node_manager::auth::invalidate_auth_cache();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A state the mount needs and these requests never read.
    fn unused_state() -> Arc<ApiState> {
        static TOPOLOGY: OnceLock<Option<lqos_api::api::CpuTopologySection>> = OnceLock::new();
        ApiState::new(
            &TOPOLOGY,
            || lqos_api::api::SystemUsageSnapshot {
                cpu_usage: Vec::new(),
                cpu_ids: Vec::new(),
                num_cpus: 0,
                ram_used: 0,
                total_ram: 0,
            },
            HashMap::new,
            || lqos_api::api::ApPollingResponse {
                state: "unavailable".to_string(),
                unavailable_reasons: Vec::new(),
                service_state: None,
                interval_s: None,
                failures_before_alert: None,
                last_sweep_at: None,
                devices: None,
                aggregate: None,
            },
            || {
                Ok(lqos_api::api::IdentifyInventory {
                    circuits: Arc::new(lqos_config::ConfigShapedDevices::default()),
                    sites: Vec::new(),
                })
            },
            Default::default(),
        )
    }

    /// The production shape in miniature: the login route, the key-only
    /// `/api/v3` nest, and the MCP mount merged beside it, with the OAuth
    /// surface built from the given section.
    fn test_app_with(oauth: McpOAuth) -> Router {
        let state = unused_state();
        Router::new()
            .route("/doLogin", post(crate::node_manager::auth::try_login))
            .route("/health", get(|| async { "OK" }))
            .nest(
                lqos_api::web::API_MOUNT_PREFIX,
                lqos_api::api_routes(state.clone())
                    .layer(axum::middleware::from_fn(api_key_auth::require_api_key)),
            )
            .merge(router(state, oauth))
    }

    /// The mount with the OAuth surface disabled, which is the shipped default.
    fn test_app() -> Router {
        test_app_with(McpOAuth::disabled())
    }

    /// One request round trip, returning the status and the `set-cookie` lines.
    async fn send(app: Router, builder: Builder, body: &'static str) -> (StatusCode, Vec<String>) {
        let request = builder
            .body(Body::from(body))
            .expect("a well-formed request");
        let response = app.oneshot(request).await.expect("the mount answers");
        let status = response.status();
        let cookies = response
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_string)
            .collect();
        (status, cookies)
    }

    /// One request round trip, returning the status, headers and body text.
    async fn send_with_body(
        app: Router,
        builder: Builder,
        body: &'static str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let request = builder
            .body(Body::from(body))
            .expect("a well-formed request");
        let response = app.oneshot(request).await.expect("the mount answers");
        let status = response.status();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("the response body reads");
        let body = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
        (status, headers, body)
    }

    /// The JSON-RPC message an MCP response carries: the `data:` line when the
    /// answer streams over SSE, or the plain JSON body otherwise.
    fn mcp_payload(body: &str) -> serde_json::Value {
        let data = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .find(|line| !line.is_empty());
        serde_json::from_str(data.unwrap_or(body.trim())).expect("the MCP answer is JSON")
    }

    /// An `initialize` POST, the first call any MCP client makes.
    ///
    /// The `Host` header is the listener's: the transport refuses a request that
    /// names no authority, and `oneshot` (unlike hyper) derives none from a path.
    fn initialize() -> Builder {
        axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri(MCP_MOUNT.as_str())
            .header("host", "lqosd.test:9123")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
    }

    /// The `x-bearer` path, the `Authorization: Bearer` path, and every
    /// credential that must NOT open the mount.
    #[tokio::test]
    async fn every_mcp_request_needs_the_local_api_key() {
        let key = "lqos_mcp_host_router_key";
        let digest = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(key.as_bytes())
        );
        let _config = TempLqosConfig::new("auth", &digest);
        let app = test_app();

        // No credential at all, on every method the transport answers: the
        // boundary is on the mount, not on the handshake or on one verb.
        for method in [
            axum::http::Method::POST,
            axum::http::Method::GET,
            axum::http::Method::DELETE,
        ] {
            let (status, _) =
                send(app.clone(), initialize().method(method.clone()), INITIALIZE).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "an anonymous {method} is refused"
            );
        }

        // A key that is not configured.
        let (status, _) = send(
            app.clone(),
            initialize().header("x-bearer", "lqos_not_a_key"),
            INITIALIZE,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "an unknown key is refused"
        );

        // The historical header.
        let (status, _) = send(
            app.clone(),
            initialize().header("x-bearer", key),
            INITIALIZE,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "x-bearer authorises the mount");

        // The header MCP clients send.
        let (status, _) = send(
            app.clone(),
            initialize().header(AUTHORIZATION, format!("Bearer {key}")),
            INITIALIZE,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "Authorization: Bearer authorises the mount"
        );
    }

    /// A signed-in web session is not an API credential: the cookie that opens
    /// the HTML pages leaves the mount closed.
    #[tokio::test]
    async fn a_web_session_cookie_never_authorises_the_mount() {
        let key = "lqos_mcp_cookie_key";
        let digest = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(key.as_bytes())
        );
        let _config = TempLqosConfig::new("cookie", &digest);

        let mut users = lqos_config::WebUsers::load_or_create().expect("create the users file");
        users
            .add_or_update_user("admin", "secret", lqos_config::UserRole::Admin)
            .expect("add the test admin");
        crate::node_manager::auth::invalidate_auth_cache();

        let app = test_app();
        let (status, cookies) = send(
            app.clone(),
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/doLogin")
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    41000,
                )))),
            r#"{"username":"admin","password":"secret"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the admin session signs in");
        let session = cookies
            .iter()
            .find(|cookie| cookie.starts_with("User-Token="))
            .and_then(|cookie| cookie.split(';').next())
            .map(str::to_string)
            .expect("the login response carries the session cookie");

        // The same cookie on the API nest: no access, so it is a session the
        // key boundary genuinely ignores rather than a malformed value.
        let (status, _) = send(
            app.clone(),
            axum::http::Request::builder()
                .uri("/api/v3/health")
                .header("cookie", &session),
            "",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the cookie does not open /api/v3 either"
        );

        // And on the mount: refused, JSON, never 200.
        let (status, _) = send(
            app.clone(),
            initialize().header("cookie", &session),
            INITIALIZE,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a signed-in web session must not authorise MCP"
        );
    }

    /// The two answers a rejected credential gets: a token this deployment does
    /// not accept is `401 invalid_token`, and a live token without the read scope
    /// is `403 insufficient_scope` rather than a second 401, so a client knows to
    /// narrow its request instead of authorizing again.
    #[test]
    fn a_rejected_credential_maps_to_the_rfc_6750_answer() {
        assert_eq!(
            rejection_status(None),
            (StatusCode::UNAUTHORIZED, "unauthorized")
        );
        assert_eq!(
            rejection_status(Some(BearerRejection::Unauthorised)),
            (StatusCode::UNAUTHORIZED, "invalid_token")
        );
        assert_eq!(
            rejection_status(Some(BearerRejection::InsufficientScope)),
            (StatusCode::FORBIDDEN, "insufficient_scope")
        );
    }

    /// The mount is a sibling: `/api/v3` keeps its own boundary and its own
    /// answers, and the node manager's public routes are untouched.
    #[tokio::test]
    async fn the_api_nest_and_the_public_routes_keep_their_behaviour() {
        let key = "lqos_mcp_sibling_key";
        let digest = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(key.as_bytes())
        );
        let _config = TempLqosConfig::new("sibling", &digest);
        let app = test_app();

        // `/identify` needs no bus, so its 200/401 proves the boundary rather
        // than a missing daemon.
        let (status, _) = send(
            app.clone(),
            axum::http::Request::builder().uri("/api/v3/identify?query=sentinel"),
            "",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the API nest still requires its key"
        );

        let (status, _) = send(
            app.clone(),
            axum::http::Request::builder()
                .uri("/api/v3/identify?query=sentinel")
                .header("x-bearer", key),
            "",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "an authorized API request is unchanged by the neighbour"
        );

        let (status, _) = send(
            app.clone(),
            axum::http::Request::builder().uri("/health"),
            "",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the node manager's public health route is untouched"
        );

        // An MCP-shaped path one segment deeper is not a second mount: it is
        // the API nest's own answer, behind the API key.
        let (status, _) = send(
            app,
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri(format!("{}/extra", MCP_MOUNT.as_str()))
                .header("content-type", "application/json"),
            "{}",
        )
        .await;
        assert!(
            status == StatusCode::UNAUTHORIZED || status == StatusCode::NOT_FOUND,
            "a deeper path must not fall through to the MCP transport, got {status}"
        );
    }

    /// One suggestion request as the mock Insight endpoint received it.
    #[derive(Debug)]
    struct CapturedSuggestionRequest {
        method: axum::http::Method,
        path: String,
        headers: axum::http::HeaderMap,
        body: Vec<u8>,
    }

    #[derive(Clone)]
    enum MockSuggestionReply {
        Json(StatusCode, String),
        Redirect(String),
        /// A streamed response: no Content-Length, chunks emitted in order.
        Streamed(Vec<Vec<u8>>),
    }

    #[derive(Clone)]
    struct MockSuggestionState {
        captured: Arc<parking_lot::Mutex<Vec<CapturedSuggestionRequest>>>,
        redirected: Arc<parking_lot::Mutex<usize>>,
        reply: MockSuggestionReply,
    }

    struct MockSuggestionServer {
        base_url: String,
        captured: Arc<parking_lot::Mutex<Vec<CapturedSuggestionRequest>>>,
        redirected: Arc<parking_lot::Mutex<usize>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockSuggestionServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn mock_suggestion(
        State(state): State<MockSuggestionState>,
        request: Request,
    ) -> Response {
        let method = request.method().clone();
        let path = request.uri().path().to_string();
        let headers = request.headers().clone();
        let body = axum::body::to_bytes(request.into_body(), 64 * 1024)
            .await
            .map(|bytes| bytes.to_vec())
            .unwrap_or_default();
        state.captured.lock().push(CapturedSuggestionRequest {
            method,
            path,
            headers,
            body,
        });
        match &state.reply {
            MockSuggestionReply::Json(status, body) => (
                *status,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                body.clone(),
            )
                .into_response(),
            MockSuggestionReply::Redirect(location) => (
                StatusCode::SEE_OTHER,
                [(axum::http::header::LOCATION, location.as_str())],
                "",
            )
                .into_response(),
            MockSuggestionReply::Streamed(chunks) => {
                let chunks = chunks.clone().into_iter().map(Ok::<_, std::io::Error>);
                axum::http::Response::builder()
                    .status(StatusCode::CREATED)
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from_stream(futures_util::stream::iter(chunks)))
                    .expect("the streamed mock response builds")
            }
        }
    }

    async fn mock_redirect(State(state): State<MockSuggestionState>) -> Response {
        *state.redirected.lock() += 1;
        (
            StatusCode::CREATED,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            r#"{"id":1}"#,
        )
            .into_response()
    }

    /// Serves the suggestion endpoint (and a redirect target) on an ephemeral
    /// loopback port.
    async fn spawn_suggestion_server(reply: MockSuggestionReply) -> MockSuggestionServer {
        let captured = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let redirected = Arc::new(parking_lot::Mutex::new(0));
        let state = MockSuggestionState {
            captured: captured.clone(),
            redirected: redirected.clone(),
            reply,
        };
        let app = Router::new()
            .route("/public/agent-suggestions", post(mock_suggestion))
            .route("/redirected", axum::routing::any(mock_redirect))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral loopback port");
        let address = listener.local_addr().expect("the listener has an address");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockSuggestionServer {
            base_url: format!("http://{address}"),
            captured,
            redirected,
            task,
        }
    }

    fn unused_key_digest() -> String {
        format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(b"unused-test-key")
        )
    }

    /// A valid created-suggestion JSON body of exactly `len` bytes.
    fn padded_created_body(len: usize) -> String {
        let prefix = r#"{"id": 4321, "padding": ""#;
        let suffix = r#""}"#;
        assert!(
            len >= prefix.len() + suffix.len(),
            "the padded body must fit the JSON envelope"
        );
        format!(
            "{prefix}{}{suffix}",
            "x".repeat(len - prefix.len() - suffix.len())
        )
    }

    /// The endpoint URL reuses the shared Insight-base normalization for valid
    /// overrides and rejects credential-bearing, query or fragment bases.
    #[test]
    fn suggestion_url_reuses_the_insight_base_normalization() {
        assert_eq!(
            suggestion_url(None).as_deref(),
            Some("https://insight.libreqos.com/public/agent-suggestions")
        );
        assert_eq!(
            suggestion_url(Some("insight.example.com/signup-api/")).as_deref(),
            Some("https://insight.example.com/public/agent-suggestions")
        );
        assert_eq!(
            suggestion_url(Some("http://127.0.0.1:9000/signup-api")).as_deref(),
            Some("http://127.0.0.1:9000/public/agent-suggestions")
        );
        for unsafe_base in [
            "https://user:secret@insight.example.com",
            "https://user@insight.example.com",
            "https://insight.example.com?token=secret",
            "https://insight.example.com#secret",
        ] {
            assert_eq!(
                suggestion_url(Some(unsafe_base)),
                None,
                "suggestion endpoint must reject {unsafe_base}"
            );
        }
    }

    /// A suggestion is posted once to the normalized endpoint, carries the
    /// shared JSON body and no credential, cookie or node-identity header, and
    /// returns the created id.
    #[tokio::test]
    async fn suggestion_submission_posts_to_the_normalized_endpoint_without_credentials() {
        let config = TempLqosConfig::new("suggest-ok", &unused_key_digest());
        let server = spawn_suggestion_server(MockSuggestionReply::Json(
            StatusCode::CREATED,
            r#"{"id": 4242}"#.to_string(),
        ))
        .await;
        config.set_lts_url(&format!("{}/signup-api/", server.base_url));

        let id = submit_suggestion("hello from a test".to_string())
            .await
            .expect("the suggestion is accepted");
        assert_eq!(id, 4242);

        let captured = server.captured.lock();
        assert_eq!(captured.len(), 1, "one request reaches the endpoint");
        let request = &captured[0];
        assert_eq!(request.method, axum::http::Method::POST);
        assert_eq!(request.path, "/public/agent-suggestions");
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("JSON body");
        assert_eq!(
            body,
            serde_json::json!({ "system": "LibreQoS", "message": "hello from a test" })
        );
        assert_eq!(
            request
                .headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        for forbidden in [
            "authorization",
            "cookie",
            "x-bearer",
            "x-license-key",
            "x-node-id",
        ] {
            assert!(
                !request.headers.contains_key(forbidden),
                "a suggestion request must not send {forbidden}"
            );
        }
        for name in request.headers.keys() {
            let name = name.as_str().to_ascii_lowercase();
            assert!(
                !name.contains("auth") && !name.contains("token") && !name.contains("key"),
                "a suggestion request must not carry credential-like header {name}"
            );
        }
    }

    /// The endpoint's error statuses become the daemon callback's sanitized
    /// variants; 429 is distinguishable from other failures, and an unreadable
    /// success body is unavailable.
    #[tokio::test]
    async fn suggestion_submission_maps_failures_and_bounds_the_response() {
        let config = TempLqosConfig::new("suggest-errors", &unused_key_digest());
        for (status, expected) in [
            (
                StatusCode::TOO_MANY_REQUESTS,
                SuggestionSubmitError::RateLimited,
            ),
            (StatusCode::BAD_REQUEST, SuggestionSubmitError::Rejected),
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                SuggestionSubmitError::Rejected,
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                SuggestionSubmitError::Unavailable,
            ),
            (StatusCode::OK, SuggestionSubmitError::Unavailable),
        ] {
            let server = spawn_suggestion_server(MockSuggestionReply::Json(
                status,
                r#"{"id": 1, "detail": "supersecret-token"}"#.to_string(),
            ))
            .await;
            config.set_lts_url(&server.base_url);
            assert_eq!(
                submit_suggestion("hello".to_string()).await,
                Err(expected),
                "status {status}"
            );
            assert_eq!(server.captured.lock().len(), 1);
        }

        let malformed = spawn_suggestion_server(MockSuggestionReply::Json(
            StatusCode::CREATED,
            "not json".to_string(),
        ))
        .await;
        config.set_lts_url(&malformed.base_url);
        assert_eq!(
            submit_suggestion("hello".to_string()).await,
            Err(SuggestionSubmitError::Unavailable)
        );
    }

    /// A configured Insight base carrying credentials, a query or a fragment is
    /// rejected before any HTTP request is sent.
    #[tokio::test]
    async fn suggestion_submission_rejects_unsafe_base_overrides_without_a_request() {
        let config = TempLqosConfig::new("suggest-unsafe-url", &unused_key_digest());
        let server = spawn_suggestion_server(MockSuggestionReply::Json(
            StatusCode::CREATED,
            r#"{"id": 1}"#.to_string(),
        ))
        .await;
        let authority = server
            .base_url
            .strip_prefix("http://")
            .expect("the mock server advertises its loopback authority");
        for unsafe_base in [
            format!("http://user:secret@{authority}"),
            format!("http://user@{authority}"),
            format!("{}?token=secret", server.base_url),
            format!("{}#secret", server.base_url),
        ] {
            config.set_lts_url(&unsafe_base);
            assert_eq!(
                submit_suggestion("hello".to_string()).await,
                Err(SuggestionSubmitError::Unavailable),
                "base {unsafe_base} must be refused"
            );
        }
        assert!(
            server.captured.lock().is_empty(),
            "no request may be sent for a rejected base URL"
        );
    }

    /// The response cap is exactly 8192 bytes: a valid receipt padded to that
    /// length is accepted, and one byte more is unavailable.
    #[tokio::test]
    async fn suggestion_submission_accepts_the_response_cap_and_rejects_one_byte_more() {
        assert_eq!(MAX_SUGGESTION_RESPONSE_BYTES, 8192);
        let config = TempLqosConfig::new("suggest-cap", &unused_key_digest());

        let exact = spawn_suggestion_server(MockSuggestionReply::Json(
            StatusCode::CREATED,
            padded_created_body(8192),
        ))
        .await;
        config.set_lts_url(&exact.base_url);
        assert_eq!(
            submit_suggestion("hello".to_string()).await,
            Ok(4321),
            "a valid body of exactly the 8192-byte cap is accepted"
        );

        let over = spawn_suggestion_server(MockSuggestionReply::Json(
            StatusCode::CREATED,
            padded_created_body(8193),
        ))
        .await;
        config.set_lts_url(&over.base_url);
        assert_eq!(
            submit_suggestion("hello".to_string()).await,
            Err(SuggestionSubmitError::Unavailable),
            "a valid body one byte past the 8192-byte cap is unavailable"
        );
    }

    /// A small streamed success with no Content-Length is accepted and returns
    /// the created id from one captured request.
    #[tokio::test]
    async fn suggestion_submission_accepts_a_chunked_streamed_success() {
        let config = TempLqosConfig::new("suggest-streamed-ok", &unused_key_digest());
        let server = spawn_suggestion_server(MockSuggestionReply::Streamed(vec![
            br#"{"id": 77}"#.to_vec(),
        ]))
        .await;
        config.set_lts_url(&server.base_url);

        assert_eq!(
            submit_suggestion("hello".to_string()).await,
            Ok(77),
            "a streamed success body inside the cap returns its id"
        );
        assert_eq!(server.captured.lock().len(), 1);
    }

    /// A streamed success has no Content-Length, so only the in-loop cumulative
    /// cap stops the body: valid receipt JSON padded past 8 KiB across chunks
    /// must still be unavailable.
    #[tokio::test]
    async fn suggestion_submission_bounds_a_streamed_success_body_without_content_length() {
        let config = TempLqosConfig::new("suggest-streamed", &unused_key_digest());
        let mut chunks = vec![br#"{"id": 77}"#.to_vec()];
        let mut remaining = MAX_SUGGESTION_RESPONSE_BYTES + 1024 - chunks[0].len();
        while remaining > 0 {
            let size = remaining.min(2048);
            chunks.push(vec![b' '; size]);
            remaining -= size;
        }
        let server = spawn_suggestion_server(MockSuggestionReply::Streamed(chunks)).await;
        config.set_lts_url(&server.base_url);

        assert_eq!(
            submit_suggestion("hello".to_string()).await,
            Err(SuggestionSubmitError::Unavailable),
            "a streamed success body past 8 KiB is unavailable despite a valid \
             receipt prefix and no Content-Length"
        );
        assert_eq!(server.captured.lock().len(), 1);
    }

    /// Redirects are not followed and therefore never become a second request.
    #[tokio::test]
    async fn suggestion_submission_does_not_follow_redirects() {
        let config = TempLqosConfig::new("suggest-redirect", &unused_key_digest());
        let server =
            spawn_suggestion_server(MockSuggestionReply::Redirect("/redirected".to_string())).await;
        config.set_lts_url(&server.base_url);
        assert_eq!(
            submit_suggestion("hello".to_string()).await,
            Err(SuggestionSubmitError::Unavailable)
        );
        assert_eq!(server.captured.lock().len(), 1);
        assert_eq!(*server.redirected.lock(), 0);
    }

    /// Test-only DER fixture: a CA and a leaf certificate for
    /// `127.0.0.1`/`localhost` plus the leaf key, base64-encoded so the test
    /// needs no PEM parser or runtime `openssl`. The keys protect nothing outside
    /// this test process.
    const TEST_TLS_CA_DER_BASE64: &str = "\
MIIBpTCCAUugAwIBAgIUScYLLRIVTh9aYjfXbmxfELLYtq8wCgYIKoZIzj0EAwIwHzEdMBsGA1UE\
AwwUTGlicmVRb1MgTUNQIFRlc3QgQ0EwIBcNMjUwMTAxMDAwMDAwWhgPMjEyNjEyMzEyMzU5NTla\
MB8xHTAbBgNVBAMMFExpYnJlUW9TIE1DUCBUZXN0IENBMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcD\
QgAEIbF0etDD6oJmELmzcEV7DYVOqj9aQz2tKJrOqsKxeOpiZiZ+Kp/xlIEq9zaKPTfUNmYB16a+\
edpYvUtIG2B35KNjMGEwHQYDVR0OBBYEFKzWCpuo9b6B2Ek4oagyQv+SZBBLMB8GA1UdIwQYMBaA\
FKzWCpuo9b6B2Ek4oagyQv+SZBBLMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMAoG\
CCqGSM49BAMCA0gAMEUCIQCNGh8Id4FkfOoShFybgmMtxEyVMHSq4NzQWb8zn9dEggIgS6wGzyy2\
46pqUnGv4QmVpiPRh0XQJZje7FiIqCAcor8=";
    const TEST_TLS_CERT_DER_BASE64: &str = "\
MIIBvjCCAWSgAwIBAgIIHworPE1eb3AwCgYIKoZIzj0EAwIwHzEdMBsGA1UEAwwUTGlicmVRb1Mg\
TUNQIFRlc3QgQ0EwIBcNMjUwMTAxMDAwMDAwWhgPMjEyNjEyMzEyMzU5NTlaMBQxEjAQBgNVBAMM\
CTEyNy4wLjAuMTBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABBhbyqaAJvkVdPEOzWIH7v9C5yeo\
3o7Ckts/fVHUkR1J8Bst00Jgt6d9L4FMYPFmxeZj2hjRuyItQkLuhvJ4wRajgZIwgY8wDAYDVR0T\
AQH/BAIwADAOBgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0RBBMwEYcE\
fwAAAYIJbG9jYWxob3N0MB0GA1UdDgQWBBSSzlwQuSzdokmPwkrbSz4s/qrAfDAfBgNVHSMEGDAW\
gBSs1gqbqPW+gdhJOKGoMkL/kmQQSzAKBggqhkjOPQQDAgNIADBFAiEAgnTMHbSoWYV72+EHdZwn\
ffOERHeKdXKfdqupIqpsLxgCIE5Y3SfDrpOdc91yk40Oi+hl4A9mitF4GqgGUUzEKFd1";
    const TEST_TLS_KEY_DER_BASE64: &str = "\
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgGAeU3eUQaHxA2K9E0ZNoxK6kVHyB\
VGLi+67yRIeaVYGhRANCAAQYW8qmgCb5FXTxDs1iB+7/QucnqN6OwpLbP31R1JEdSfAbLdNCYLen\
fS+BTGDxZsXmY9oY0bsiLUJC7obyeMEW";

    fn fixture_ca_der() -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(TEST_TLS_CA_DER_BASE64)
            .expect("the fixture CA certificate decodes")
    }

    fn fixture_cert_der() -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(TEST_TLS_CERT_DER_BASE64)
            .expect("the fixture certificate decodes")
    }

    fn fixture_key_der() -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(TEST_TLS_KEY_DER_BASE64)
            .expect("the fixture key decodes")
    }

    /// Test-only client: trusts the fixture CA as an extra root. It never
    /// disables certificate verification; production's
    /// [`suggestion_http_client`] has no such root.
    fn trusting_fixture_client() -> reqwest::Client {
        lqos_utils::rustls::ensure_rustls_crypto_provider()
            .expect("the Rustls crypto provider installs");
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(SUGGESTION_TIMEOUT)
            .add_root_certificate(
                reqwest::Certificate::from_der(&fixture_ca_der())
                    .expect("the fixture CA certificate parses as a root"),
            )
            .build()
            .expect("the trusting fixture client builds")
    }

    /// A blocking, self-signed HTTPS suggestion server that answers one valid
    /// `201 {"id":13}` per request.
    struct SelfSignedSuggestionServer {
        base_url: String,
        connections: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for SelfSignedSuggestionServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn spawn_self_signed_suggestion_server() -> SelfSignedSuggestionServer {
        lqos_utils::rustls::ensure_rustls_crypto_provider()
            .expect("the Rustls crypto provider installs");
        let cert = rustls::pki_types::CertificateDer::from(fixture_cert_der());
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(fixture_key_der()),
        );
        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .expect("the fixture certificate and key build a TLS server");
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let config = Arc::new(config);

        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral loopback port");
        let address = listener.local_addr().expect("the listener has an address");
        listener
            .set_nonblocking(true)
            .expect("the fixture listener is non-blocking");
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_connections = Arc::clone(&connections);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if thread_stop.load(Ordering::SeqCst) {
                            break;
                        }
                        thread_connections.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let _ = serve_self_signed_suggestion(stream, Arc::clone(&config));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        SelfSignedSuggestionServer {
            base_url: format!("https://{address}"),
            connections,
            stop,
            thread: Some(thread),
        }
    }

    fn serve_self_signed_suggestion(
        stream: std::net::TcpStream,
        config: Arc<rustls::ServerConfig>,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let connection = rustls::ServerConnection::new(config)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let mut tls = rustls::StreamOwned::new(connection, stream);
        read_http_request(&mut tls)?;
        tls.write_all(
            b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\n\
              Content-Length: 10\r\nConnection: close\r\n\r\n{\"id\": 13}",
        )?;
        tls.flush()
    }

    /// Reads one HTTP/1.1 request (headers and Content-Length body).
    fn read_http_request<R: std::io::Read>(reader: &mut R) -> std::io::Result<Vec<u8>> {
        let mut request = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = reader.read(&mut chunk)?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed before a complete HTTP request arrived",
                ));
            }
            request.extend_from_slice(&chunk[..read]);
            let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let head = String::from_utf8_lossy(&request[..header_end]);
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if !name.eq_ignore_ascii_case("content-length") {
                        return None;
                    }
                    value.trim().parse::<usize>().ok()
                })
                .unwrap_or(0);
            if request.len() >= header_end + 4 + content_length {
                return Ok(request);
            }
        }
    }

    /// A self-signed HTTPS endpoint with a valid 201 is refused by the production
    /// client: TLS certificate verification stays on and the failure is sanitized.
    #[tokio::test]
    async fn suggestion_submission_rejects_an_untrusted_self_signed_tls_endpoint() {
        let config = TempLqosConfig::new("suggest-tls", &unused_key_digest());
        let server = spawn_self_signed_suggestion_server();
        config.set_lts_url(&server.base_url);
        let endpoint = format!("{}/public/agent-suggestions", server.base_url);

        let control = trusting_fixture_client();
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            control
                .post(&endpoint)
                .json(&serde_json::json!({ "system": "LibreQoS", "message": "hello" }))
                .send(),
        )
        .await
        .expect("the trusted control answers inside the watchdog")
        .expect("the fixture HTTPS endpoint accepts the trusted control client");
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: serde_json::Value = response
            .json()
            .await
            .expect("the fixture endpoint returns JSON");
        assert_eq!(
            created["id"], 13,
            "the fixture endpoint is a live HTTPS suggestion server"
        );

        let before = server.connections.load(Ordering::SeqCst);
        assert_eq!(
            submit_suggestion("hello".to_string()).await,
            Err(SuggestionSubmitError::Unavailable)
        );
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            before + 1,
            "the production client makes one TLS attempt and does not retry"
        );
    }

    /// A refused loopback connection maps to the same sanitized unavailable
    /// variant, immediately rather than after the request timeout.
    #[tokio::test]
    async fn suggestion_submission_maps_a_refused_connection_to_unavailable() {
        let config = TempLqosConfig::new("suggest-refused", &unused_key_digest());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral loopback port");
        let address = listener.local_addr().expect("the listener has an address");
        drop(listener);
        config.set_lts_url(&format!("http://{address}"));

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            submit_suggestion("hello".to_string()),
        )
        .await
        .expect("a refused connection fails before the request timeout");
        let elapsed = started.elapsed();
        assert_eq!(result, Err(SuggestionSubmitError::Unavailable));
        assert!(
            elapsed < Duration::from_secs(2),
            "a connect error is not retried or left to time out: {elapsed:?}"
        );
    }

    /// An endpoint that accepts the connection and never responds times out once,
    /// maps to the sanitized unavailable variant, and is not retried.
    struct StalledSuggestionServer {
        base_url: String,
        connections: Arc<AtomicUsize>,
        sockets: Arc<parking_lot::Mutex<Vec<tokio::net::TcpStream>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for StalledSuggestionServer {
        fn drop(&mut self) {
            self.task.abort();
            self.sockets.lock().clear();
        }
    }

    async fn spawn_stalled_suggestion_server() -> StalledSuggestionServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral loopback port");
        let address = listener.local_addr().expect("the listener has an address");
        let connections = Arc::new(AtomicUsize::new(0));
        let sockets = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let task_connections = Arc::clone(&connections);
        let task_sockets = Arc::clone(&sockets);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                task_connections.fetch_add(1, Ordering::SeqCst);
                task_sockets.lock().push(stream);
            }
        });
        StalledSuggestionServer {
            base_url: format!("http://{address}"),
            connections,
            sockets,
            task,
        }
    }

    #[tokio::test]
    async fn suggestion_submission_times_out_a_stalled_endpoint_without_retry() {
        assert_eq!(SUGGESTION_TIMEOUT, Duration::from_secs(5));
        let config = TempLqosConfig::new("suggest-stalled", &unused_key_digest());
        let server = spawn_stalled_suggestion_server().await;
        config.set_lts_url(&server.base_url);

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            submit_suggestion("hello".to_string()),
        )
        .await
        .expect("the production timeout fires inside the outer watchdog");
        let elapsed = started.elapsed();
        assert_eq!(result, Err(SuggestionSubmitError::Unavailable));
        assert!(
            elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(8),
            "the request waits for the production timeout once, not less or longer: {elapsed:?}"
        );
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            1,
            "a stalled request is not retried"
        );
    }

    /// A node without a readable configuration reports unavailability rather
    /// than failing to serve the tool.
    #[tokio::test]
    async fn suggestion_submission_reports_unavailable_without_a_config() {
        let config = TempLqosConfig::new("suggest-missing", &unused_key_digest());
        std::fs::remove_file(config.dir.join("lqos.conf")).expect("remove the test config");
        lqos_config::clear_cached_config();
        assert_eq!(
            submit_suggestion("hello".to_string()).await,
            Err(SuggestionSubmitError::Unavailable)
        );
    }

    /// The credential boundary still covers the suggestion tool: an anonymous
    /// `tools/call` is refused before the MCP transport sees it.
    #[tokio::test]
    async fn the_suggestion_tool_still_requires_a_credential() {
        let key = "lqos_mcp_suggestion_key";
        let digest = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(key.as_bytes())
        );
        let _config = TempLqosConfig::new("suggestion-credential", &digest);
        let app = test_app();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"libreqos_submit_suggestion","arguments":{"message":"hello"}}}"#;
        let (status, _) = send(app, initialize(), body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// The mounted suggestion tool wires the daemon's real callback: an
    /// authenticated `tools/call` through the production router posts once to
    /// the configured Insight endpoint and returns the created id.
    #[tokio::test]
    async fn the_mounted_suggestion_tool_posts_through_the_daemons_callback() {
        let key = "lqos_mcp_suggestion_mount_key";
        let digest = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(key.as_bytes())
        );
        let config = TempLqosConfig::new("suggestion-mount", &digest);
        let server = spawn_suggestion_server(MockSuggestionReply::Json(
            StatusCode::CREATED,
            r#"{"id": 4242}"#.to_string(),
        ))
        .await;
        config.set_lts_url(&server.base_url);
        let app = test_app();

        let (status, headers, body) = send_with_body(
            app.clone(),
            initialize().header("x-bearer", key),
            INITIALIZE,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the handshake is accepted");
        let session = headers
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .expect("initialize opens a session");
        let greeting = mcp_payload(&body);
        assert!(
            greeting.get("error").is_none(),
            "the handshake succeeds: {greeting}"
        );

        let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libreqos_submit_suggestion","arguments":{"message":"  hello from the mount  "}}}"#;
        let (status, _, body) = send_with_body(
            app,
            initialize()
                .header("x-bearer", key)
                .header("mcp-session-id", &session)
                .header("mcp-protocol-version", "2025-06-18"),
            call,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the tool call is answered");
        let answer = mcp_payload(&body);
        assert!(
            answer.get("error").is_none(),
            "the tool call succeeds: {answer}"
        );
        let result = &answer["result"];
        assert_ne!(
            result["isError"],
            serde_json::Value::Bool(true),
            "the tool answer is not an error: {answer}"
        );
        let created = result.get("structuredContent").cloned().unwrap_or_else(|| {
            let text = result["content"]
                .as_array()
                .and_then(|blocks| blocks.iter().find_map(|block| block["text"].as_str()))
                .expect("the answer carries a text block");
            serde_json::from_str(text).expect("the text block is the JSON payload")
        });
        assert_eq!(created, serde_json::json!({ "id": 4242 }));

        let captured = server.captured.lock();
        assert_eq!(captured.len(), 1, "exactly one POST reaches the endpoint");
        assert_eq!(captured[0].method, axum::http::Method::POST);
        assert_eq!(captured[0].path, "/public/agent-suggestions");
        let posted: serde_json::Value =
            serde_json::from_slice(&captured[0].body).expect("JSON body");
        assert_eq!(
            posted,
            serde_json::json!({ "system": "LibreQoS", "message": "hello from the mount" })
        );
    }
}
