//! The read-only MCP mount at `/api/v3/mcp`.
//!
//! The MCP server is a library (`lqos_mcp`), mounted here beside the protected
//! `/api/v3` nest on the node manager's existing listener; its own crate docs
//! cover the transport and the single [`ApiState`] it reads.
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

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use lqos_api::api::ApiState;
use lqos_api::mcp_docs::MCP_MOUNT;

use super::local_api::api_key_auth;
use super::mcp_oauth::{BearerRejection, McpOAuth};

/// The `Authorization` scheme that carries a local API key or an access token.
const BEARER_SCHEME: &str = "Bearer";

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
            axum::routing::any_service(lqos_mcp::service(state)),
        )
        .layer(axum::middleware::from_fn_with_state(
            oauth,
            require_credential,
        ))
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
}
