//! The browser half of the MCP authorization server: the login step and the
//! consent step.
//!
//! The flow is three requests a human sees and one that a redirect makes:
//!
//! 1. `GET /oauth/mcp/authorize?...` validates the request (client and redirect
//!    URI first, per RFC 6749 section 4.1.2.1) and then renders either the login
//!    form (no session) or the consent form. The consent form's single-use record
//!    lives in this daemon, so nothing about what was shown travels back through
//!    the browser.
//! 2. `POST /oauth/mcp/login` verifies the password through
//!    [`super::super::auth::check_web_credentials`] — the same function, rate
//!    limiter and all, that `/doLogin` uses — mints the same session cookie, and
//!    sends the browser back to the identical authorize URL.
//! 3. `POST /oauth/mcp/consent` checks same-origin, spends the pending record,
//!    compares the CSRF value, re-validates the stored request and issues the
//!    code, which the browser carries to the client's redirect URI.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{ConnectInfo, Form, OriginalUri, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use oauth_as::authorization::{
    AuthorizationError, AuthorizationRequest, ValidatedAuthorizationRequest,
};
use oauth_as::error::ErrorCode;
use oauth_as::server::UserApproval;
use rand::RngCore;

use super::super::auth::{self, CredentialCheck};
use super::{
    MAX_CLIENT_ID_LEN, MAX_FORM_FIELDS, MAX_PENDING, MAX_QUERY_BYTES, MOUNT, OAuthError,
    OAuthState, PENDING_TTL, Pending, constant_time_eq, form_field, token_subject,
};

/// The authorize endpoint's path, which every login form's `return_to` must name.
const AUTHORIZE_PATH: &str = "/oauth/mcp/authorize";

/// Validates an authorization request and renders the next step for the user.
///
/// Nothing here decides whether access is granted: this endpoint only proves the
/// request is one this deployment will answer and puts a form in front of a
/// human. The code is minted in [`consent`].
pub(super) async fn authorize(
    State(state): State<Arc<OAuthState>>,
    jar: CookieJar,
    OriginalUri(uri): OriginalUri,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Response {
    let Ok(Query(mut pairs)) = query else {
        return request_error("the authorization request could not be parsed");
    };
    if uri.query().map(str::len).unwrap_or_default() > MAX_QUERY_BYTES
        || pairs.len() > MAX_FORM_FIELDS
    {
        return request_error("the authorization request is too large");
    }

    // Normalized once, before the request is parsed: `validate` registers what
    // `check_request` accepted, and the library looks the client up by the value
    // the request carries. Without this the two can differ for a padded
    // identifier, and the request is refused after a registration it can never use.
    normalize_client_id(&mut pairs);
    let request = authorization_request(&pairs);
    let client_id = match check_request(&state, &request) {
        Ok(client_id) => client_id,
        Err(error) => return error.render(),
    };

    // The session is read before validation so the registration records whether an
    // account backs it: a client registered by this request alone holds no grant
    // and is reclaimable, one backed by an account is not.
    let identity = auth::session_identity(&jar).await;
    let validated = match validate(&state, &request, client_id, identity.is_some()).await {
        Ok(validated) => validated,
        Err(response) => return response,
    };

    let Some(identity) = identity else {
        // No session: ask who they are, and come back to this exact request. The
        // validation above is what lets a request this deployment will never
        // answer come back as the library's own refusal rather than a form.
        return login_form(&return_to(&uri), None, StatusCode::OK);
    };

    // The pending record is minted only now, once a session exists and the
    // request has been validated, so the store cannot be grown anonymously.
    state.sweep().await;
    let Some((pending_id, csrf)) = new_pending(&state, pairs, &identity.username) else {
        return OAuthError::unavailable(
            "too many authorization requests are open; finish or abandon one and retry",
        )
        .render();
    };

    consent_form(
        validated.client_id.as_str(),
        &validated.scope.to_string(),
        &validated.redirect_uri,
        &csrf,
        &pending_id,
    )
}

/// A pending record's identifier and CSRF value, both fresh CSPRNG bytes.
///
/// `None` when [`MAX_PENDING`] forms are already open: this daemon holds a
/// bounded number of them rather than evicting one a user may be looking at.
fn new_pending(
    state: &Arc<OAuthState>,
    pairs: Vec<(String, String)>,
    username: &str,
) -> Option<(String, String)> {
    // The caller has just swept, so this only has to bound what it inserts.
    let mut store = state.pending.lock();
    let now = Instant::now();
    if store.len() >= MAX_PENDING {
        return None;
    }
    let pending_id = random_token();
    let csrf = random_token();
    store.insert(
        pending_id.clone(),
        Pending {
            pairs,
            csrf: csrf.clone(),
            username: username.to_string(),
            created: now,
        },
    );
    Some((pending_id, csrf))
}

/// A 256-bit random identifier, hex encoded.
fn random_token() -> String {
    let mut bytes = [0_u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Trims the `client_id` parameter in place.
///
/// `AuthorizationRequest::from_pairs` does not trim, while [`validate`] both
/// registers the identifier [`check_request`] accepted and has the library look
/// the client up by the value the request carries. Normalizing the parameter once,
/// before the request is parsed, makes those the same string: a padded identifier
/// names the client this deployment registered instead of failing to be found
/// after the allocation. Only a padded value allocates here, and a value that
/// trims to nothing is refused by [`check_request`] before anything is registered.
pub(super) fn normalize_client_id(pairs: &mut [(String, String)]) {
    let Some((_, value)) = pairs.iter_mut().find(|(key, _)| key == "client_id") else {
        return;
    };
    if value.trim().len() != value.len() {
        *value = value.trim().to_string();
    }
}

/// The parsed authorization request, borrowing the parameters it arrived in.
fn authorization_request(pairs: &[(String, String)]) -> AuthorizationRequest<'_> {
    AuthorizationRequest::from_pairs(
        pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    )
}

/// The checks an authorization request must pass before anything is allocated.
///
/// Client and redirect URI first, and DIRECTLY (never by redirecting), which is
/// the order RFC 6749 section 4.1.2.1 mandates: until both are validated there is
/// no address this daemon may safely send anything to. Both are answered from
/// configuration, so an unknown redirect URI costs no record; the client
/// identifier itself is registered by [`validate`], so an unauthenticated caller
/// can hold up to [`MAX_CLIENTS`](super::MAX_CLIENTS) reclaimable registrations —
/// clients no account backs, which hold no grant — and nothing else. `Err` is the
/// refusal to render; `Ok` is the client identifier that passed, for
/// [`validate`], so registration cannot be reached with an identifier these rules
/// refused.
pub(super) fn check_request<'a>(
    state: &Arc<OAuthState>,
    request: &'a AuthorizationRequest<'_>,
) -> Result<&'a str, OAuthError> {
    // Called on the request `authorize` parsed, whose `client_id` it normalized
    // once. The whitespace clause is what keeps that the only normalization
    // point: an identifier the library could not look up (it compares exactly) is
    // refused here, before anything is registered, rather than after.
    let client_id = match request.client_id.as_deref() {
        Some(id) if !id.is_empty() && id.len() <= MAX_CLIENT_ID_LEN && id.trim() == id => id,
        _ => {
            return Err(invalid_request(
                "client_id is missing or not a usable identifier",
            ));
        }
    };
    match request.redirect_uri.as_deref() {
        Some(uri) if state.redirect_uris.iter().any(|allowed| allowed == uri) => {}
        _ => {
            return Err(invalid_request(
                "redirect_uri is missing or not one this deployment allows",
            ));
        }
    }
    // RFC 8707 section 2: the resource the token will be for. It is REQUIRED here
    // because a code that names no resource can never be redeemed for this
    // deployment's: the token endpoint may narrow what the authorization request
    // obtained and must never widen it, so omitting the parameter would only
    // produce an authorization that cannot be used. MCP clients read the value
    // from the resource-metadata document.
    if request.resource.is_empty() {
        return Err(OAuthError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidTarget,
            format!(
                "resource is required: name this deployment's MCP resource ({})",
                state.resource
            ),
        ));
    }
    Ok(client_id)
}

/// Registers the request's client and has the library validate the request.
///
/// `client_id` is what [`check_request`] accepted for this same request, so the
/// acceptlist and identifier rules have already been applied: registration is the
/// only step here that allocates.
///
/// `authenticated` says whether this validation came from a signed-in session.
/// It decides nothing about the answer here — it decides what the client's record
/// is worth later, because a client no account has ever backed can be reclaimed
/// the moment its slot is needed, and one an account has used can only be
/// reclaimed once every grant it could hold has expired.
async fn validate(
    state: &Arc<OAuthState>,
    request: &AuthorizationRequest<'_>,
    client_id: &str,
    authenticated: bool,
) -> Result<ValidatedAuthorizationRequest, Response> {
    state
        .ensure_client(client_id, authenticated)
        .await
        .map_err(OAuthError::render)?;

    state
        .server
        .validate_authorization_request(request)
        .await
        .map_err(refusal)
}

/// Renders the library's own refusal: a redirect to the now-validated client, or
/// a direct JSON error when the request never got that far.
fn refusal(error: AuthorizationError) -> Response {
    match error {
        AuthorizationError::Direct(response) => OAuthError::from_error_response(&response).render(),
        AuthorizationError::Redirect(redirect) => {
            Redirect::to(&redirect.location()).into_response()
        }
    }
}

/// A malformed request, answered the way every other endpoint answers one.
fn request_error(description: &'static str) -> Response {
    invalid_request(description).render()
}

/// The same refusal as a value, for a caller that decides how to answer it.
fn invalid_request(description: &'static str) -> OAuthError {
    OAuthError::new(
        StatusCode::BAD_REQUEST,
        ErrorCode::InvalidRequest,
        description,
    )
}

/// The authorize URL a login form posts back, taken from the request itself.
fn return_to(uri: &axum::http::Uri) -> String {
    let query = uri.query().unwrap_or_default();
    if query.is_empty() {
        AUTHORIZE_PATH.to_string()
    } else {
        format!("{AUTHORIZE_PATH}?{query}")
    }
}

/// Whether a `return_to` is this daemon's own authorize URL and nothing else.
///
/// Origin-relative only: an absolute URL here would make the login form an open
/// redirector. `//host` and `/\host` are refused because WHATWG URL parsing reads
/// both as an authority, and a check that only knows about `/` stops the spelling
/// an attacker would not use.
pub(super) fn is_return_to_authorize(return_to: &str) -> bool {
    if return_to.len() > MAX_QUERY_BYTES + AUTHORIZE_PATH.len() + 1 {
        return false;
    }
    if return_to.contains('\\') || return_to.contains('\r') || return_to.contains('\n') {
        return false;
    }
    return_to == AUTHORIZE_PATH || return_to.starts_with(&format!("{AUTHORIZE_PATH}?"))
}

/// `GET /oauth/mcp/login`: the login form, carrying the authorize URL to resume.
pub(super) async fn login_page(
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Response {
    let Ok(Query(pairs)) = query else {
        return html_page(
            StatusCode::BAD_REQUEST,
            "Sign-in failed",
            NOT_AUTHORIZE_START,
        );
    };
    let return_to = form_field(&pairs, "return_to").unwrap_or_default();
    if !is_return_to_authorize(return_to) {
        return html_page(
            StatusCode::BAD_REQUEST,
            "Sign-in failed",
            NOT_AUTHORIZE_START,
        );
    }
    login_form(return_to, None, StatusCode::OK)
}

/// `POST /oauth/mcp/login`: the OAuth login step.
///
/// The password is verified by the same function `/doLogin` calls, so the rate
/// limiter, the legacy-hash upgrade and the "no such user" answer are identical
/// on both surfaces by construction rather than by review. Nothing about the
/// attempt is logged beyond what that function already logs, and the password is
/// never stored, echoed or formatted.
pub(super) async fn login(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    form: Result<Form<Vec<(String, String)>>, FormRejection>,
) -> Response {
    let Ok(Form(pairs)) = form else {
        return html_page(
            StatusCode::BAD_REQUEST,
            "Sign-in failed",
            "<p>Send the form this page serves.</p>",
        );
    };
    if pairs.len() > MAX_FORM_FIELDS {
        return html_page(
            StatusCode::BAD_REQUEST,
            "Sign-in failed",
            "<p>That form has too many fields.</p>",
        );
    }
    let return_to = form_field(&pairs, "return_to").unwrap_or_default();
    if !is_return_to_authorize(return_to) {
        return html_page(
            StatusCode::BAD_REQUEST,
            "Sign-in failed",
            NOT_AUTHORIZE_START,
        );
    }

    let user = match auth::check_web_credentials(
        peer.ip(),
        form_field(&pairs, "username").unwrap_or_default(),
        form_field(&pairs, "password").unwrap_or_default(),
    ) {
        CredentialCheck::Authenticated(user) => user,
        CredentialCheck::Invalid => {
            return login_form(
                return_to,
                Some("Invalid username or password."),
                StatusCode::UNAUTHORIZED,
            );
        }
        CredentialCheck::RateLimited => {
            return html_page(
                StatusCode::TOO_MANY_REQUESTS,
                "Sign-in blocked",
                "<p>Too many failed attempts. Wait a minute and try again.</p>",
            );
        }
        CredentialCheck::FirstRunRequired => {
            return html_page(
                StatusCode::CONFLICT,
                "No accounts",
                "<p>No web accounts are configured yet. Create one with \
                 <code>lqusers</code> and try again.</p>",
            );
        }
        CredentialCheck::AuthCorrupt => {
            return html_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Sign-in failed",
                "<p>The auth file is corrupt and must be repaired.</p>",
            );
        }
    };

    auth::invalidate_auth_cache();
    let Ok(cookie) = auth::session_cookie_for(&user) else {
        return html_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Sign-in failed",
            "<p>The session could not be created.</p>",
        );
    };
    (CookieJar::new().add(cookie), Redirect::to(return_to)).into_response()
}

/// `POST /oauth/mcp/consent`: the user's decision about one shown request.
pub(super) async fn consent(
    State(state): State<Arc<OAuthState>>,
    jar: CookieJar,
    headers: HeaderMap,
    form: Result<Form<Vec<(String, String)>>, FormRejection>,
) -> Response {
    // Same-origin first: it costs a conforming browser nothing and stops a
    // cross-site form post before any state is touched.
    if !is_same_origin(&headers, &state.public_url) {
        return html_page(
            StatusCode::FORBIDDEN,
            "Not allowed",
            "<p>This form must be submitted from the LibreQoS that served it.</p>",
        );
    }
    let Ok(Form(pairs)) = form else {
        return html_page(
            StatusCode::BAD_REQUEST,
            "Not allowed",
            "<p>Send the form this page serves.</p>",
        );
    };
    if pairs.len() > MAX_FORM_FIELDS {
        return html_page(
            StatusCode::BAD_REQUEST,
            "Not allowed",
            "<p>That form has too many fields.</p>",
        );
    }
    let Some(pending_id) = form_field(&pairs, "pending_id") else {
        return expired();
    };

    // SPENT here, before anything is decided: a second submission of the same
    // form finds nothing, so a replayed consent cannot mint a second code.
    let Some(pending) = state.pending.lock().remove(pending_id) else {
        return expired();
    };
    if pending.created.elapsed() >= PENDING_TTL {
        return expired();
    }
    // The form is bound to the account it was shown to: a different session
    // cannot spend it.
    let Some(identity) = auth::session_identity(&jar).await else {
        return html_page(
            StatusCode::FORBIDDEN,
            "Sign-in required",
            "<p>Your session ended. Start again from your MCP client.</p>",
        );
    };
    if identity.username != pending.username {
        return html_page(
            StatusCode::FORBIDDEN,
            "Sign-in required",
            "<p>This form belongs to another account. Start again from your MCP client.</p>",
        );
    }
    if !constant_time_eq(
        form_field(&pairs, "csrf").unwrap_or_default().as_bytes(),
        pending.csrf.as_bytes(),
    ) {
        return expired();
    }

    // The request is re-validated rather than trusted: the record holds what the
    // client sent, and what the client sent is never authoritative. The client is
    // already registered for the account that consented, so this only re-checks
    // the request against it and restarts its idle clock.
    let request = authorization_request(&pending.pairs);
    let client_id = match check_request(&state, &request) {
        Ok(client_id) => client_id,
        Err(error) => return error.render(),
    };
    let validated = match validate(&state, &request, client_id, true).await {
        Ok(validated) => validated,
        Err(response) => return response,
    };

    if form_field(&pairs, "action") != Some("allow") {
        return Redirect::to(&validated.denied().location()).into_response();
    }

    let subject = token_subject(&identity.username, identity.auth_epoch);
    match state
        .server
        .issue_authorization_code(UserApproval::granted(&validated, subject))
        .await
    {
        Ok(response) => Redirect::to(&response.location(&validated.redirect_uri)).into_response(),
        Err(error) => refusal(error),
    }
}

/// Whether a form submission came from this deployment's own origin.
///
/// `Origin` is what a browser sends on a form POST; `Referer` is the fallback for
/// a client that omits it. Both absent is a refusal: this is a browser flow, and
/// a request that cannot state its origin is not one this endpoint can attribute.
/// The value compared against is the operator-configured origin, never the
/// request's `Host`.
pub(super) fn is_same_origin(headers: &HeaderMap, public_url: &str) -> bool {
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        return origin
            .trim_end_matches('/')
            .eq_ignore_ascii_case(public_url);
    }
    if let Some(referer) = headers
        .get(header::REFERER)
        .and_then(|value| value.to_str().ok())
    {
        let referer = referer.to_ascii_lowercase();
        return referer == public_url || referer.starts_with(&format!("{public_url}/"));
    }
    false
}

/// The one expired-form answer, from either the missing or the stale case.
fn expired() -> Response {
    html_page(StatusCode::GONE, "Expired", EXPIRED_MESSAGE)
}

/// The login form, optionally carrying a failure message.
pub(super) fn login_form(return_to: &str, failure: Option<&str>, status: StatusCode) -> Response {
    let failure_html = failure
        .map(|message| format!("<p class=\"error\">{}</p>", escape_html(message)))
        .unwrap_or_default();
    let body = format!(
        "<h1>LibreQoS MCP sign-in</h1>\
         <p>Sign in with your LibreQoS web account to authorize this MCP client. \
         It will be able to read this node's current status and very recent measurements, \
         and to submit anonymous suggestions to the Insight team when you direct it. \
         It cannot change shaping or configuration, and suggestions read or write no \
         account data.</p>\
         {failure_html}\
         <form method=\"post\" action=\"{MOUNT}/login\">\
         <input type=\"hidden\" name=\"return_to\" value=\"{return_to}\">\
         <p><label>Username <input type=\"text\" name=\"username\" autocomplete=\"username\" \
         required autofocus></label></p>\
         <p><label>Password <input type=\"password\" name=\"password\" \
         autocomplete=\"current-password\" required></label></p>\
         <p><button type=\"submit\">Sign in</button></p>\
         </form>",
        return_to = escape_html(return_to),
    );
    html_page(status, "LibreQoS MCP sign-in", &body)
}

/// The consent screen: what is being asked, by whom, and two equal buttons.
pub(super) fn consent_form(
    client_id: &str,
    scope: &str,
    redirect_uri: &str,
    csrf: &str,
    pending_id: &str,
) -> Response {
    let body = format!(
        "<h1>Authorize MCP access</h1>\
         <p>The application <strong>{client}</strong> is asking to read this LibreQoS node's \
         current status and very recent measurements, and to submit anonymous suggestions to the \
         Insight team when you direct it.</p>\
         <p>It will be allowed to:</p><ul><li><code>{scope}</code> — read-only access to this \
         node's measurements, plus submitting an anonymous suggestion; it cannot change shaping \
         or configuration, and suggestions read or write no account data</li></ul>\
         <p>It will return to <code>{redirect}</code>.</p>\
         <form method=\"post\" action=\"{MOUNT}/consent\">\
         <input type=\"hidden\" name=\"pending_id\" value=\"{pending}\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <p><button type=\"submit\" name=\"action\" value=\"allow\">Allow</button>\
         <button type=\"submit\" name=\"action\" value=\"deny\">Deny</button></p>\
         </form>",
        client = escape_html(client_id),
        scope = escape_html(scope),
        redirect = escape_html(redirect_uri),
        csrf = escape_html(csrf),
        pending = escape_html(pending_id),
    );
    html_page(StatusCode::OK, "Authorize MCP access", &body)
}

/// One HTML response, with the headers a credential-handling page needs: nothing
/// cached, nothing framed (a clickjacked consent screen is an approval nobody
/// read) and no scripts at all.
fn html_page(status: StatusCode, title: &str, body: &str) -> Response {
    let document = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{}</title></head><body>{body}</body></html>",
        escape_html(title),
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; form-action 'self'; frame-ancestors 'none'",
            ),
        ],
        document,
    )
        .into_response()
}

const EXPIRED_MESSAGE: &str = "<p>This form has expired. Start again from your MCP client.</p>";

const NOT_AUTHORIZE_START: &str = "<p>Start again from your MCP client: this page only continues \
     an authorization request this LibreQoS began.</p>";

/// Escapes text interpolated into one of the pages above.
pub(super) fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}
