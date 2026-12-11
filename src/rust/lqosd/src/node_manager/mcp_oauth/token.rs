//! The token and revocation endpoints.

use std::sync::Arc;

use axum::extract::rejection::FormRejection;
use axum::extract::{Form, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use oauth_as::client::ClientId;
use oauth_as::error::ErrorCode;
use oauth_as::server::TokenRequest;

use super::{MAX_FORM_FIELDS, OAuthError, OAuthState, form_field};

/// `POST /oauth/mcp/token`: the authorization-code redemption, with PKCE.
///
/// The code is single use and the PKCE verifier is mandatory; both are enforced
/// by `oauth-as`, so this handler only assembles the request, bounds it, and
/// decides the RFC 8707 resource. There is no refresh grant: a token's whole life
/// is [`super::ACCESS_TOKEN_TTL`] and then the client authorizes again.
pub(super) async fn token(
    State(state): State<Arc<OAuthState>>,
    form: Result<Form<Vec<(String, String)>>, FormRejection>,
) -> Response {
    let Ok(Form(pairs)) = form else {
        return OAuthError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidRequest,
            "the token request must be an application/x-www-form-urlencoded body",
        )
        .render();
    };
    if pairs.len() > MAX_FORM_FIELDS {
        return invalid_request("the token request has too many parameters");
    }
    // Refresh tokens are off (ServerConfig::issue_refresh_tokens = false), so the
    // grant is answered as one this server does not implement rather than as a
    // malformed code redemption.
    if form_field(&pairs, "grant_type") != Some("authorization_code") {
        return OAuthError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::UnsupportedGrantType,
            "only the authorization_code grant is supported",
        )
        .render();
    }

    let Some(client_id) = form_field(&pairs, "client_id").filter(|id| !id.is_empty()) else {
        return invalid_request("client_id is required");
    };
    let Some(code) = form_field(&pairs, "code").filter(|code| !code.is_empty()) else {
        return invalid_request("code is required");
    };
    if form_field(&pairs, "code_verifier").is_none() {
        return invalid_request("code_verifier is required (PKCE S256)");
    }

    // RFC 8707: the client may name the resource it wants the token for, and this
    // deployment serves exactly one. Naming none defaults to it, which is not a
    // widening: there is nothing else this server would ever mint for.
    let mut resources: Vec<String> = pairs
        .iter()
        .filter(|(key, _)| key == "resource")
        .map(|(_, value)| value.clone())
        .collect();
    if resources.is_empty() {
        resources.push(state.resource.clone());
    }
    if resources.iter().any(|uri| *uri != state.resource) {
        return OAuthError::new(
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidTarget,
            format!(
                "this authorization server only issues tokens for {}",
                state.resource
            ),
        )
        .render();
    }

    state.sweep().await;

    let request = TokenRequest::AuthorizationCode {
        client_id: ClientId::new(client_id),
        // Public client with PKCE: there is no secret, and the crate's `none`
        // authentication method is what the metadata document advertises.
        client_secret: None,
        code: code.to_string(),
        redirect_uri: form_field(&pairs, "redirect_uri").map(str::to_string),
        code_verifier: form_field(&pairs, "code_verifier").map(str::to_string),
    };

    match state.server.token_with_resources(request, &resources).await {
        Ok(response) => no_store(StatusCode::OK, axum::Json(response)),
        Err(error) => OAuthError::from_error_response(&error).render(),
    }
}

/// `POST /oauth/mcp/revoke`: RFC 7009 for the client that holds the token.
///
/// A public client's revocation is authorised by token ownership, not by a
/// secret (RFC 7009 sections 2.1 and 5), and an unknown token is answered 200:
/// the endpoint tells a caller nothing about tokens it does not hold.
pub(super) async fn revoke(
    State(state): State<Arc<OAuthState>>,
    form: Result<Form<Vec<(String, String)>>, FormRejection>,
) -> Response {
    let Ok(Form(pairs)) = form else {
        return invalid_request("the revocation request must be a form body");
    };
    if pairs.len() > MAX_FORM_FIELDS {
        return invalid_request("the revocation request has too many parameters");
    }
    let Some(client_id) = form_field(&pairs, "client_id").filter(|id| !id.is_empty()) else {
        return invalid_request("client_id is required");
    };
    let Some(token) = form_field(&pairs, "token").filter(|token| !token.is_empty()) else {
        return invalid_request("token is required");
    };

    match state
        .server
        .revoke(&ClientId::new(client_id), None, token, None)
        .await
    {
        Ok(()) => (StatusCode::OK, [(header::CACHE_CONTROL, "no-store")]).into_response(),
        Err(error) => OAuthError::from_error_response(&error).render(),
    }
}

/// RFC 6749 section 5.1: token responses must not be cached.
fn no_store<T: IntoResponse>(status: StatusCode, body: T) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], body).into_response()
}

/// A `400 invalid_request` with a description.
fn invalid_request(description: &'static str) -> Response {
    OAuthError::new(
        StatusCode::BAD_REQUEST,
        ErrorCode::InvalidRequest,
        description,
    )
    .render()
}
