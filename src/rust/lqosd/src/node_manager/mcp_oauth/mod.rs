//! OAuth 2.1 authorization for the MCP mount at `/api/v3/mcp`.
//!
//! The MCP mount accepts either the local API key (unchanged) or an access token
//! minted here. The token is a short-lived opaque bearer credential bound to one
//! existing web-UI account: its subject carries the username and the account's
//! auth epoch at issuance, and every MCP request re-checks both, so deleting a
//! user or changing any account revokes that user's live tokens on their next
//! use.
//!
//! # What this is
//!
//! An authorization server embedded in the daemon (`oauth-as`, `MemoryStorage`),
//! serving the authorization-code grant with MANDATORY PKCE (S256) only. Refresh
//! tokens, dynamic client registration, client credentials, the device grant and
//! CIMD are all off: `ServerConfig` is built with the defaults for every one of
//! them and the crate's optional HTTP surface is not compiled in, so the
//! device/registration routes it would serve do not exist here.
//!
//! Tokens live in process memory, so a daemon restart ends every session and a
//! client authorizes again. That is the documented cost of not adding a
//! database, and it is also what makes revocation by restart honest.
//!
//! # The five endpoints and two documents
//!
//! - `GET  /.well-known/oauth-authorization-server` (RFC 8414, hand-written so
//!   it advertises only what this daemon serves)
//! - `GET  <the RFC 9728 path for the MCP resource>`
//!   ([`lqos_api::mcp_docs::protected_resource_metadata_path`], built from the
//!   mount constant; the bare well-known path is an alias, since MCP clients
//!   differ on which they try first)
//! - `GET  /oauth/mcp/authorize` — validates the request and renders either the
//!   login form or the consent form
//! - `POST /oauth/mcp/login` — the OAuth login step, using the SAME password
//!   check and session cookie as `/doLogin`
//! - `POST /oauth/mcp/consent` — same-origin, CSRF-guarded, single-use
//! - `POST /oauth/mcp/token` — PKCE verification and single-use code redemption
//! - `POST /oauth/mcp/revoke` — RFC 7009 for the client that holds the token
//!
//! These routes are merged OUTSIDE the node manager's cookie `auth_layer`: they
//! are a protocol surface for MCP clients, not HTML pages, and none of them
//! redirects to the login page. The cookie is never a credential for the MCP
//! mount itself — it only decides which account the browser flow is acting for.
//!
//! # What an unauthenticated caller may leave behind
//!
//! Starting the flow needs no credential, so the endpoints are reachable by
//! anyone who can reach the listener. Everything such a request can allocate is
//! capped and reclaimed:
//!
//! - a client registration, at most [`MAX_CLIENTS`] live
//!   ([`OAuthState::ensure_client`]), reclaimed as soon as the ceiling is
//!   reached: a client no account has ever backed holds no grant by
//!   construction, so it goes before any account-backed client and its
//!   revocation barrier is recorded with an already-passed deadline
//!   ([`OAuthState::reclaim_client`]).
//! - the revocation barrier that reclaim records: one per reclaim, and
//!   `ensure_client` sweeps before it reclaims, so an anonymous flood holds at
//!   most one at a time instead of one per request. That bound assumes the store
//!   answers both calls: a sweep that fails while deletes succeed leaves one
//!   barrier per reclaim standing until a later sweep succeeds. The signed-in
//!   authorize and token paths sweep too.
//! - a consent form: NONE. A form is minted only for a signed-in session, so
//!   [`MAX_PENDING`] bounds an operator's tabs, never anonymous requests.
//! - an authorization code, an access token or a pending login: NONE. Each needs
//!   a session or a code a session minted.
//!
//! The store still keeps every artifact it has minted until something sweeps it,
//! so these sweeps are what hold it proportional to live clients rather than to
//! requests received.
//!
//! # Origin
//!
//! The issuer, the resource identifier and the browser-origin check all come
//! from `[mcp_oauth] public_url` in `/etc/lqos.conf`. Nothing is derived from a
//! request's `Host`, so a forged host header cannot change who is trusted. With
//! no `[mcp_oauth]` section the whole surface is absent (404) and the local API
//! key remains the only MCP credential.

mod browser;
mod token;

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use lqos_config::Config;
use oauth_as::client::{Client, ClientAuth, ClientId};
use oauth_as::error::{ErrorCode, ErrorResponse};
use oauth_as::grant::GrantType;
use oauth_as::resource_metadata::{ProtectedResourceConfig, ProtectedResourceMetadata};
use oauth_as::scope::ScopeSet;
use oauth_as::server::{AuthorizationServer, ServerConfig};
use oauth_as::{MemoryStorage, Storage};
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tracing::error;

use super::auth;
use super::constant_time::constant_time_eq;

/// The only scope this authorization server issues, and the only one the MCP
/// mount accepts.
///
/// Both web roles (ReadOnly and Admin) may hold it: it grants the eight read
/// tools and nothing else, so it is not a role escalation.
pub(crate) const SCOPE: &str = "libreqos.read";

/// The mount path of the authorization-server endpoints.
const MOUNT: &str = "/oauth/mcp";

/// RFC 8414 document path. The issuer is an origin with no path, so the bare
/// form is the one RFC 8414 section 3.1 specifies.
const AUTHORIZATION_SERVER_METADATA_PATH: &str = "/.well-known/oauth-authorization-server";

/// Access-token lifetime. Short, because the token is a bearer credential in a
/// store nothing persists; a client that needs longer authorizes again.
const ACCESS_TOKEN_TTL: Duration = Duration::from_secs(15 * 60);

/// Authorization-code lifetime: two minutes is ample for one redirect hop.
const AUTHORIZATION_CODE_TTL: Duration = Duration::from_secs(120);

/// How long a rendered consent form stays valid.
const PENDING_TTL: Duration = Duration::from_secs(10 * 60);

/// Live consent forms one daemon will hold at once. A form is only minted for an
/// already-authenticated session, so this bounds a logged-in operator's tabs, not
/// an anonymous flood.
const MAX_PENDING: usize = 128;

/// Distinct client identifiers one daemon will hold a registration for at once.
///
/// A client identifier is unauthenticated text (RFC 6749 section 2.2), so the
/// registry is bounded. The bound is a LIVE count rather than a lifetime total,
/// so an unauthenticated caller cannot switch the surface off: reaching it
/// reclaims a slot instead of refusing every later client (see
/// [`OAuthState::ensure_client`]), and every registration such a caller creates
/// is unbacked, hence reclaimable at once.
///
/// A caller who DOES hold a web account can hold this many registrations fresh
/// indefinitely — one authorize GET per identifier, each answered with a consent
/// form, resets its idle clock without minting anything — and a new identifier
/// then answers 503 until one goes idle for [`CLIENT_IDLE_TTL`]. Existing
/// clients, their tokens and the local API key keep working, so that is a
/// bounded degradation, accepted for this release, not an outage: it takes an
/// authenticated account, and deleting or changing that account (or restarting
/// the daemon) clears it.
pub(crate) const MAX_CLIENTS: usize = 64;

/// How long a client an account has used may go unvalidated before it is
/// reclaimable.
///
/// Every artifact this daemon can hold for such a client expires inside this
/// window: a consent form ([`PENDING_TTL`]) is spent for an authorization code
/// ([`AUTHORIZATION_CODE_TTL`]), which is redeemed for an access token
/// ([`ACCESS_TOKEN_TTL`]). Reclaiming a client idle for longer than the sum
/// therefore never deletes one whose last grant could still be live.
const CLIENT_IDLE_TTL: Duration = Duration::from_secs(
    PENDING_TTL.as_secs() + AUTHORIZATION_CODE_TTL.as_secs() + ACCESS_TOKEN_TTL.as_secs(),
);

/// Median length bound on a client identifier: RFC 6749 section 2.2 makes it
/// opaque, so only the printable-ASCII rule and this bound are enforced.
const MAX_CLIENT_ID_LEN: usize = 128;

/// Largest authorize query accepted, and largest form body. Both are forms of a
/// handful of short parameters.
const MAX_QUERY_BYTES: usize = 2048;
const MAX_FORM_BYTES: usize = 8 * 1024;

/// Largest number of parameters accepted from any query or form body.
const MAX_FORM_FIELDS: usize = 32;

/// The MCP mount's answer to a rejected token.
pub(crate) enum BearerRejection {
    /// No credential, or one this deployment does not know: 401 `invalid_token`.
    Unauthorised,
    /// A valid token that does not carry [`SCOPE`]: 403 `insufficient_scope`.
    InsufficientScope,
}

/// Why an OAuth request was refused, in the one shape every endpoint renders.
#[derive(Debug)]
struct OAuthError {
    status: StatusCode,
    error: ErrorCode,
    description: String,
}

impl OAuthError {
    fn new(status: StatusCode, error: ErrorCode, description: impl Into<String>) -> Self {
        Self {
            status,
            error,
            description: description.into(),
        }
    }

    /// A refusal RFC 6749 section 5.2 defines for the token endpoint.
    fn from_error_response(response: &ErrorResponse) -> Self {
        Self {
            status: StatusCode::from_u16(response.http_status()).unwrap_or(StatusCode::BAD_REQUEST),
            error: response.error,
            description: response
                .error_description
                .as_deref()
                .unwrap_or_default()
                .to_string(),
        }
    }

    /// A protocol level refusal that is not the client's fault.
    fn unavailable(description: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::TemporarilyUnavailable,
            description,
        )
    }

    fn render(self) -> Response {
        let body = serde_json::json!({
            "error": self.error.as_str(),
            "error_description": self.description,
        });
        (
            self.status,
            [(header::CACHE_CONTROL, "no-store")],
            axum::Json(body),
        )
            .into_response()
    }
}

/// One consent form awaiting a submission.
struct Pending {
    /// The authorize request that was shown, as it arrived. Re-validated when the
    /// form is submitted rather than trusted.
    pairs: Vec<(String, String)>,
    /// The token the form must present. Single use, like the form itself.
    csrf: String,
    /// The account the form is being shown to, so a different session cannot
    /// spend it.
    username: String,
    /// When the form was rendered.
    created: std::time::Instant,
}

/// What one registered client is worth to this daemon.
struct RegisteredClient {
    /// When the authorization server last validated a request for it.
    last_validated: Instant,
    /// Whether a signed-in account has ever validated it. A client no account
    /// has backed holds no grant — a code or token is only minted from a
    /// consent, which requires a session — so it is reclaimable as soon as its
    /// slot is needed. One an account has used is reclaimable only once every
    /// grant it could hold has expired.
    authenticated: bool,
}

/// Why a client may be reclaimed, which decides the revocation window its
/// delete is recorded with ([`revocation_window`]).
///
/// Named rather than a positional `bool` because the two kinds produce opposite
/// windows, and a mislabelled entry would record the weaker one for a client
/// that could have left a grant in flight.
enum ReclaimKind {
    /// No account has ever backed the client, so it holds no grant at all.
    NeverBacked,
    /// An account backed it, and it has been idle for at least
    /// [`CLIENT_IDLE_TTL`], so any grant it holds has expired.
    BackedAndIdle,
}

/// One reclaimable client and why it may go.
struct Reclaim {
    /// The identifier to delete from the store and the bookkeeping.
    client_id: String,
    /// Why it may go, which decides the revocation window its delete carries.
    kind: ReclaimKind,
}

/// The clients that may be reclaimed, in the order they may go.
///
/// The clients no account has ever backed go first, because they hold no grant at
/// all: a code or token is only minted from a consent, and a consent needs a
/// session. Then an account-backed client, and only once every grant it could
/// hold has expired ([`CLIENT_IDLE_TTL`]). Within each group the least recently
/// validated goes first, so the choice does not depend on the map's iteration
/// order.
///
/// Each entry names which group produced it, which is what decides the revocation
/// window the delete is recorded with ([`OAuthState::reclaim_client`]).
fn reclaimable_clients(
    clients: &std::collections::HashMap<String, RegisteredClient>,
    now: Instant,
) -> Vec<Reclaim> {
    let mut unbacked: Vec<(&Instant, &String)> = clients
        .iter()
        .filter(|(_, registered)| !registered.authenticated)
        .map(|(client_id, registered)| (&registered.last_validated, client_id))
        .collect();
    unbacked.sort();

    let mut expired: Vec<(&Instant, &String)> = clients
        .iter()
        .filter(|(_, registered)| {
            registered.authenticated
                && now.duration_since(registered.last_validated) >= CLIENT_IDLE_TTL
        })
        .map(|(client_id, registered)| (&registered.last_validated, client_id))
        .collect();
    expired.sort();

    unbacked
        .into_iter()
        .map(|(_, client_id)| Reclaim {
            client_id: client_id.clone(),
            kind: ReclaimKind::NeverBacked,
        })
        .chain(expired.into_iter().map(|(_, client_id)| Reclaim {
            client_id: client_id.clone(),
            kind: ReclaimKind::BackedAndIdle,
        }))
        .collect()
}

/// The state behind the OAuth surface, built once when the router is built.
struct OAuthState {
    /// The operator-declared origin, normalized: scheme, host, optional port.
    public_url: String,
    /// The RFC 8707 resource identifier tokens are minted for and checked against.
    resource: String,
    /// The redirect URIs an authorization request may name, matched exactly.
    redirect_uris: Vec<String>,
    server: AuthorizationServer<MemoryStorage>,
    pending: Mutex<std::collections::HashMap<String, Pending>>,
    /// The registered client identifiers and what each is worth, which is what
    /// [`MAX_CLIENTS`] counts and [`CLIENT_IDLE_TTL`] reclaims.
    ///
    /// Async because the register/validate/reclaim decision awaits the store
    /// while it holds this; the map and the store's client rows are only ever
    /// changed under it, so they cannot disagree.
    clients: AsyncMutex<std::collections::HashMap<String, RegisteredClient>>,
    /// The RFC 8414 document, serialized once.
    authorization_server_metadata: String,
    /// The RFC 9728 document, serialized once.
    resource_metadata: String,
    /// The `WWW-Authenticate` value the MCP mount sends with every 401.
    challenge: HeaderValue,
}

/// The OAuth surface of the MCP mount: shared state, or nothing when the
/// operator has not configured it.
///
/// Cloning is what the router and the MCP middleware both do; the state itself
/// is behind one [`Arc`].
#[derive(Clone)]
pub(crate) struct McpOAuth {
    inner: Option<Arc<OAuthState>>,
}

impl McpOAuth {
    /// A handle with no OAuth surface: the MCP mount accepts only a local API key.
    pub(crate) fn disabled() -> Self {
        Self { inner: None }
    }

    /// Builds the surface from configuration. An absent `[mcp_oauth]` section, an
    /// unusable `public_url` or an empty/ill-formed redirect allowlist disables it
    /// (and says so once, at startup) rather than serving a half-configured
    /// authorization server.
    pub(crate) fn from_config(config: &Config) -> Self {
        let Some(section) = config.mcp_oauth.as_ref() else {
            return Self::disabled();
        };
        let Some(public_url) = normalize_public_url(&section.public_url) else {
            error!(
                "[mcp_oauth] public_url {:?} is not an origin such as https://qos.example.com; \
                 the MCP OAuth surface is disabled",
                section.public_url
            );
            return Self::disabled();
        };
        if section.redirect_uris.is_empty() {
            error!(
                "[mcp_oauth] redirect_uris is empty, so no client could complete a flow; \
                 the MCP OAuth surface is disabled"
            );
            return Self::disabled();
        }
        if let Some(bad) = section
            .redirect_uris
            .iter()
            .find(|uri| !is_valid_redirect_uri(uri))
        {
            error!(
                "[mcp_oauth] redirect_uris entry {bad:?} is not an absolute URI without a \
                 fragment; the MCP OAuth surface is disabled"
            );
            return Self::disabled();
        }

        let resource = format!("{public_url}{}", lqos_api::mcp_docs::MCP_MOUNT.as_str());
        let server = build_server(&public_url, &resource);
        let authorization_server_metadata = authorization_server_metadata(&public_url, &resource);
        let resource_metadata = resource_metadata(&public_url, &resource);
        let resource_metadata_path = lqos_api::mcp_docs::protected_resource_metadata_path();
        let challenge = match HeaderValue::from_str(&format!(
            "Bearer resource_metadata=\"{public_url}{resource_metadata_path}\""
        )) {
            Ok(challenge) => challenge,
            Err(_) => return Self::disabled(),
        };

        Self {
            inner: Some(Arc::new(OAuthState {
                public_url,
                resource,
                redirect_uris: section.redirect_uris.clone(),
                server,
                pending: Mutex::new(std::collections::HashMap::new()),
                clients: AsyncMutex::new(std::collections::HashMap::new()),
                authorization_server_metadata,
                resource_metadata,
                challenge,
            })),
        }
    }

    /// The OAuth routes, or an empty router when the surface is disabled (so
    /// every one of these paths answers the node manager's 404).
    pub(crate) fn router(&self) -> Router {
        let Some(state) = self.inner.clone() else {
            return Router::new();
        };
        let resource_metadata_path = lqos_api::mcp_docs::protected_resource_metadata_path();
        Router::new()
            .route(AUTHORIZATION_SERVER_METADATA_PATH, get(as_metadata))
            .route(&resource_metadata_path, get(prm_metadata))
            .route(
                lqos_api::mcp_docs::PROTECTED_RESOURCE_METADATA_PREFIX,
                get(prm_metadata),
            )
            .route("/oauth/mcp/authorize", get(browser::authorize))
            .route(
                "/oauth/mcp/login",
                get(browser::login_page).post(browser::login),
            )
            .route("/oauth/mcp/consent", post(browser::consent))
            .route("/oauth/mcp/token", post(token::token))
            .route("/oauth/mcp/revoke", post(token::revoke))
            .layer(DefaultBodyLimit::max(MAX_FORM_BYTES))
            .with_state(state)
    }

    /// The `WWW-Authenticate` value the MCP mount sends with a 401.
    ///
    /// `None` when the OAuth surface is disabled: there is no resource-metadata
    /// URL to name and no authorization server to point a client at, so the
    /// mount's key-only answer stands.
    pub(crate) fn challenge(&self) -> Option<HeaderValue> {
        self.inner.as_ref().map(|state| state.challenge.clone())
    }

    /// Whether an access token authenticates a read on this deployment.
    ///
    /// The whole of the per-request binding is here: the token must be live, the
    /// account it names must still exist, and the auth epoch must still be the
    /// one the token was minted under. Those checks run before the scope check,
    /// so a changed or deleted account is `401 invalid_token` whatever the
    /// token's scope says; only an account that still exists can be told its
    /// grant is too narrow (`403 insufficient_scope`).
    pub(crate) async fn verify(&self, token: &str) -> Result<(), BearerRejection> {
        let Some(state) = self.inner.as_ref() else {
            return Err(BearerRejection::Unauthorised);
        };
        let Ok(Some(issued)) = state.server.introspect(token).await else {
            return Err(BearerRejection::Unauthorised);
        };
        // A token minted for another resource is not a credential here, however
        // valid it is at the server that issued it.
        if issued.resource.len() != 1 || issued.resource[0] != state.resource {
            return Err(BearerRejection::Unauthorised);
        }
        let Some((username, epoch)) = issued.subject.as_deref().and_then(split_subject) else {
            return Err(BearerRejection::Unauthorised);
        };
        match auth::account_role_at_epoch(username, epoch) {
            // Both roles may read: the scope is the tool allowlist, not a role.
            Some(_role) => {}
            None => return Err(BearerRejection::Unauthorised),
        }
        if !issued.scope.contains(SCOPE) {
            return Err(BearerRejection::InsufficientScope);
        }
        Ok(())
    }

    /// How many client identifiers are registered right now.
    ///
    /// Test-only: the router tests assert that an unauthenticated flood of
    /// identifiers leaves the registry at the ceiling and the surface working.
    #[cfg(test)]
    pub(crate) async fn registered_client_count(&self) -> usize {
        match self.inner.as_ref() {
            Some(state) => state.clients.lock().await.len(),
            None => 0,
        }
    }

    /// Whether `client_id` holds an account-backed registration, or `None` when it
    /// holds none.
    ///
    /// Test-only, for the router tests: they assert that an anonymous flood leaves
    /// the signed-in flow's own client registered as account-backed.
    #[cfg(test)]
    pub(crate) async fn registered_client_is_authenticated(&self, client_id: &str) -> Option<bool> {
        match self.inner.as_ref() {
            Some(state) => state
                .clients
                .lock()
                .await
                .get(client_id)
                .map(|registered| registered.authenticated),
            None => None,
        }
    }
}

/// Splits a token subject into the account it names and the auth epoch it was
/// minted under.
///
/// The subject is `"{username}|{epoch}"`: the epoch is appended last and is
/// decimal, so splitting at the LAST separator is unambiguous whatever the
/// username contains.
fn split_subject(subject: &str) -> Option<(&str, u64)> {
    let (username, epoch) = subject.rsplit_once('|')?;
    if username.is_empty() {
        return None;
    }
    Some((username, epoch.parse().ok()?))
}

/// The subject string a token carries for `username` at `epoch`.
fn token_subject(username: &str, epoch: u64) -> String {
    format!("{username}|{epoch}")
}

impl OAuthState {
    /// Reclaims expired authorization codes, tokens, revocation barriers and
    /// pending forms.
    ///
    /// Nothing in `oauth-as` runs on a timer and this daemon starts no watcher
    /// for it, so the sweep happens on the OAuth request path instead: the
    /// signed-in authorize step, the token endpoint, and every ceiling reclaim
    /// ([`Self::ensure_client`], which is the anonymous path's one store write).
    /// Every artifact this deployment mints expires on read, so an unswept store
    /// is bounded by use rather than by an attacker: the only allocations an
    /// unauthenticated request can cause are a client registration, capped by
    /// [`MAX_CLIENTS`] and reclaimable, and the revocation barrier that reclaim
    /// records, whose deadline has already passed and which is reaped here.
    async fn sweep(&self) {
        if let Err(e) = self.server.store().sweep_expired(SystemTime::now()).await {
            error!("Unable to sweep expired OAuth state: {e}");
        }
        let now = std::time::Instant::now();
        self.pending
            .lock()
            .retain(|_, pending| now.duration_since(pending.created) < PENDING_TTL);
    }

    /// The registered client for `client_id`, registering it on first sight.
    ///
    /// A client identifier is not a credential here: PKCE is mandatory, so the
    /// only thing naming a client buys is the redirect allowlist and the scope
    /// set, both of which come from this daemon's configuration. The browser
    /// endpoints answer those two for free before they reach this, so only a
    /// request this deployment will consider gets registered.
    ///
    /// The ceiling is a live count, and reaching it reclaims a slot rather than
    /// closing the surface. One held lock makes the check, the reclamation and
    /// the registration one decision, so concurrent first-sights cannot both pass
    /// the same check. [`reclaimable_clients`] decides what may go and in what
    /// order: never a client whose last grant could still be live, and never an
    /// account-backed client while an unbacked one is available.
    ///
    /// Only when every slot is held by an account-backed client in current use is
    /// the NEW registration refused, and existing clients keep working. A client
    /// leaves the bookkeeping only after the store confirms the delete.
    async fn ensure_client(
        self: &Arc<Self>,
        client_id: &str,
        authenticated: bool,
    ) -> Result<ClientId, OAuthError> {
        let id = ClientId::new(client_id);
        let now = Instant::now();
        let mut clients = self.clients.lock().await;
        if let Some(registered) = clients.get_mut(client_id) {
            // An authorize or consent revalidation: the client is in use, so its
            // idle clock restarts, and a session backing it makes it durable.
            registered.last_validated = now;
            registered.authenticated |= authenticated;
            return Ok(id);
        }
        if clients.len() >= MAX_CLIENTS {
            // A reclaim of an unbacked client is recorded with a barrier whose
            // deadline has already passed, so sweeping here reaps the barrier the
            // previous reclaim left behind: an anonymous flood holds at most one
            // of them at a time rather than one per request it sends. The bound
            // assumes the sweep succeeds; a failing one defers that reap to the
            // next sweep while the reclaims it precedes still record theirs.
            self.sweep().await;
            for reclaim in reclaimable_clients(&clients, now) {
                self.reclaim_client(reclaim, &mut clients).await;
                if clients.len() < MAX_CLIENTS {
                    break;
                }
            }
            if clients.len() >= MAX_CLIENTS {
                return Err(OAuthError::unavailable(format!(
                    "the {MAX_CLIENTS} authorized MCP clients are all in use; \
                     retry once an idle one has expired"
                )));
            }
        }
        let scope = ScopeSet::parse(SCOPE).map_err(|_| OAuthError::unavailable("bad scope"))?;
        let client = Client {
            client_id: id.clone(),
            auth: ClientAuth::Public,
            grant_types: vec![GrantType::AuthorizationCode],
            redirect_uris: self.redirect_uris.clone(),
            allowed_scopes: scope.clone(),
            default_scopes: scope,
            name: None,
            registration: None,
        };
        if let Err(e) = self.server.register_client(client).await {
            error!("Unable to register an OAuth client {client_id:?}: {e}");
            return Err(OAuthError::unavailable(
                "the client could not be registered",
            ));
        }
        clients.insert(
            client_id.to_string(),
            RegisteredClient {
                last_validated: now,
                authenticated,
            },
        );
        Ok(id)
    }

    /// Deletes one client's registration, then its bookkeeping.
    ///
    /// The bookkeeping is what makes the ceiling count live clients, so it may
    /// only be dropped once the store has confirmed the row is gone: a failed
    /// delete leaves a client this map must keep counting.
    ///
    /// `reclaim.kind` decides the revocation window the delete is recorded with;
    /// see [`revocation_window`].
    async fn reclaim_client(
        &self,
        reclaim: Reclaim,
        clients: &mut std::collections::HashMap<String, RegisteredClient>,
    ) {
        let Reclaim { client_id, kind } = reclaim;
        match self
            .server
            .store()
            .delete_client(&ClientId::new(&client_id), revocation_window(kind))
            .await
        {
            Ok(_) => {
                clients.remove(&client_id);
            }
            Err(e) => {
                error!("Unable to reclaim the idle OAuth client {client_id:?}: {e}");
            }
        }
    }
}

/// The window a reclaim's revocation barrier covers.
///
/// An account-backed client is reclaimed only past [`CLIENT_IDLE_TTL`], by which
/// point every code and token it could have minted has expired, so its barrier
/// covers that same span again: a grant established at or before the delete is
/// refused until nothing in flight can still hold a pre-revocation record.
///
/// A client no account has backed holds no grant by construction, so its barrier
/// is recorded with `until = recorded_at`: a deadline already reached, which the
/// next sweep reaps. It still refuses a write established before the delete,
/// which is the only thing a barrier is for, but it cannot stand past the
/// reclaim — one anonymous request cannot cost the store a 27-minute row.
fn revocation_window(kind: ReclaimKind) -> oauth_as::RevocationWindow {
    let now = SystemTime::now();
    oauth_as::RevocationWindow {
        recorded_at: now,
        until: match kind {
            ReclaimKind::BackedAndIdle => now + CLIENT_IDLE_TTL,
            ReclaimKind::NeverBacked => now,
        },
    }
}

/// The authorization server, configured for exactly the flow this daemon serves:
/// the optional mechanisms the module overview lists stay off.
fn build_server(public_url: &str, resource: &str) -> AuthorizationServer<MemoryStorage> {
    let mut config = ServerConfig::new(public_url, format!("{public_url}{MOUNT}/authorize"));
    config.authorization_endpoint = Some(format!("{public_url}{MOUNT}/authorize"));
    config.token_endpoint = Some(format!("{public_url}{MOUNT}/token"));
    config.revocation_endpoint = Some(format!("{public_url}{MOUNT}/revoke"));
    // No RFC 7662 endpoint is served: this daemon is the only resource server,
    // and it introspects in process.
    config.introspection_endpoint = None;
    config.access_token_ttl = ACCESS_TOKEN_TTL;
    config.authorization_code_ttl = AUTHORIZATION_CODE_TTL;
    // OAuth 2.1 for a read-only surface: no refresh chain to steal, so a client
    // authorizes again when its 15-minute token expires.
    config.issue_refresh_tokens = false;
    config.scopes_supported = Some(vec![SCOPE.to_string()]);
    // RFC 8707: the ONLY resource this server will mint for, so a token cannot
    // be minted for, or replayed against, anything else.
    config.allowed_resources = Some(vec![Box::<str>::from(resource)].into_boxed_slice());
    config.protected_resources = Some(vec![resource.to_string()]);
    AuthorizationServer::new(config, MemoryStorage::new())
}

/// The RFC 8414 document, written out rather than derived from `ServerConfig`.
///
/// `AuthorizationServerMetadata::from_config` would also advertise
/// `device_authorization_endpoint` and the device grant, because those are
/// always compiled into `oauth-as`; this daemon serves neither, and an advertised
/// endpoint that 404s is exactly what RFC 8414 section 2 forbids. So the document
/// lists what is reachable here and nothing else.
fn authorization_server_metadata(public_url: &str, resource: &str) -> String {
    serde_json::json!({
        "issuer": public_url,
        "authorization_endpoint": format!("{public_url}{MOUNT}/authorize"),
        "token_endpoint": format!("{public_url}{MOUNT}/token"),
        "revocation_endpoint": format!("{public_url}{MOUNT}/revoke"),
        "scopes_supported": [SCOPE],
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code"],
        // A public client with PKCE has no secret, which RFC 6749 section 2.3
        // spells `none`.
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        // RFC 9207: every authorization response names its issuer.
        "authorization_response_iss_parameter_supported": true,
        // RFC 9728 section 2: the resource half of the same binding.
        "protected_resources": [resource],
    })
    .to_string()
}

/// The RFC 9728 document for the MCP resource.
fn resource_metadata(public_url: &str, resource: &str) -> String {
    let mut config = ProtectedResourceConfig::new(resource, public_url);
    config.scopes_supported = Some(vec![SCOPE.to_string()]);
    config.resource_name = Some("LibreQoS MCP".to_string());
    let document = ProtectedResourceMetadata::from_config(&config);
    serde_json::to_string(&document).unwrap_or_else(|_| "{}".to_string())
}

/// The RFC 9728 path for this deployment's resource, used by the tests that
/// assert the challenge names it.
#[cfg(test)]
fn resource_metadata_path(resource: &str) -> String {
    oauth_as::resource_metadata::well_known_path(resource)
}

/// Normalizes `[mcp_oauth] public_url` to an origin, or `None` when it is not
/// one.
///
/// An origin and nothing else: a scheme (`http` or `https`), a host, and an
/// optional port. A path, query, fragment or userinfo is refused rather than
/// trimmed, because the issuer identifier is compared for equality by clients
/// and a silently rewritten value is a deployment that cannot interoperate.
fn normalize_public_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let (scheme, authority) = trimmed.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('@')
    {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        // An IPv6 literal without a port has more than one `:`; only read the
        // suffix as a port when what follows it is all digits.
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => {
            (host, Some(port))
        }
        Some(_) if authority.starts_with('[') && authority.ends_with(']') => (authority, None),
        Some(_) => return None,
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    match port {
        Some(port) => Some(format!("{scheme}://{}:{port}", host.to_ascii_lowercase())),
        None => Some(format!("{scheme}://{}", host.to_ascii_lowercase())),
    }
}

/// Whether a configured redirect URI can be registered and matched exactly.
///
/// The two rules that matter: an absolute URI (a scheme and an authority, so an
/// exact string comparison means something) and no fragment (RFC 6749 section
/// 3.1.2 forbids one, and a browser drops it before the redirect anyway, so a
/// configured value carrying one could never match).
fn is_valid_redirect_uri(uri: &str) -> bool {
    let uri = uri.trim();
    if uri.is_empty() || uri != uri.trim() || uri.contains('#') {
        return false;
    }
    if !uri.chars().all(|c| c.is_ascii_graphic()) {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once("://") else {
        // A custom-scheme redirect (`com.example.app:/cb`) has no authority.
        return matches!(uri.split_once(':'), Some((scheme, rest)) if !scheme.is_empty() && !rest.is_empty());
    };
    !scheme.is_empty() && !rest.is_empty()
}

/// The last value of a repeated form field.
///
/// Every form this surface parses is `application/x-www-form-urlencoded`, where a
/// duplicated parameter is legal and the LAST occurrence is the value a browser
/// would have sent. Login, consent, token and revoke all share this one spelling
/// so that rule cannot drift between them.
fn form_field<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The RFC 8414 document.
async fn as_metadata(State(state): State<Arc<OAuthState>>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        state.authorization_server_metadata.clone(),
    )
        .into_response()
}

/// The RFC 9728 document, at both the path-carrying and the bare path.
async fn prm_metadata(State(state): State<Arc<OAuthState>>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        state.resource_metadata.clone(),
    )
        .into_response()
}

#[cfg(test)]
mod tests;
