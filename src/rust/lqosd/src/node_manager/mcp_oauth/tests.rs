//! Unit tests for the pieces of the OAuth surface that can be checked without a
//! listener. The end-to-end flow lives in `run.rs::tests`, where the real router
//! is built.

use super::browser::{
    check_request, consent_form, escape_html, is_return_to_authorize, is_same_origin, login_form,
    normalize_client_id,
};
use super::*;
use axum::http::HeaderMap;

#[test]
fn a_public_url_must_be_an_origin() {
    assert_eq!(
        normalize_public_url("https://qos.example.com"),
        Some("https://qos.example.com".to_string())
    );
    assert_eq!(
        normalize_public_url("  https://qos.example.com/  "),
        Some("https://qos.example.com".to_string())
    );
    assert_eq!(
        normalize_public_url("http://127.0.0.1:9123"),
        Some("http://127.0.0.1:9123".to_string())
    );
    // Scheme and host are case-insensitive; the normalized form is lowercase.
    assert_eq!(
        normalize_public_url("HTTPS://QOS.Example.COM"),
        Some("https://qos.example.com".to_string())
    );
    // A path, query, fragment, userinfo, missing scheme or bad port is refused
    // rather than trimmed: clients compare the issuer for equality.
    for bad in [
        "qos.example.com",
        "https://qos.example.com/oauth",
        "https://qos.example.com?x=1",
        "https://qos.example.com#x",
        "https://user@qos.example.com",
        "ftp://qos.example.com",
        "https://",
        "https://qos.example.com:http",
        "",
    ] {
        assert_eq!(normalize_public_url(bad), None, "{bad} must be refused");
    }
}

#[test]
fn a_redirect_uri_must_be_absolute_and_fragment_free() {
    for good in [
        "http://127.0.0.1:7777/callback",
        "https://client.example.com/oauth/cb",
        "com.example.app:/cb",
    ] {
        assert!(is_valid_redirect_uri(good), "{good} must be accepted");
    }
    for bad in [
        "",
        " /callback",
        "/callback",
        "https://client.example.com/cb#frag",
        "https://client.example.com/cb path",
        "https://",
    ] {
        assert!(!is_valid_redirect_uri(bad), "{bad:?} must be refused");
    }
}

#[test]
fn a_token_subject_round_trips_and_rejects_a_malformed_one() {
    assert_eq!(split_subject("admin|7"), Some(("admin", 7)));
    // A username may contain the separator: the epoch is the last segment.
    assert_eq!(split_subject("ops|night|7"), Some(("ops|night", 7)));
    assert_eq!(token_subject("admin", 7), "admin|7");
    for bad in ["", "admin", "admin|", "|7", "admin|x"] {
        assert_eq!(split_subject(bad), None, "{bad:?} must be refused");
    }
}

#[test]
fn a_return_to_must_be_this_daemons_authorize_path() {
    assert!(is_return_to_authorize("/oauth/mcp/authorize?client_id=a"));
    assert!(is_return_to_authorize("/oauth/mcp/authorize"));
    for bad in [
        "https://evil.example/oauth/mcp/authorize?x=1",
        "//evil.example/oauth/mcp/authorize",
        "/\\evil.example/oauth/mcp/authorize",
        "/oauth/mcp/login",
        "",
    ] {
        assert!(!is_return_to_authorize(bad), "{bad:?} must be refused");
    }
}

#[test]
fn consent_requires_the_configured_origin() {
    let mut headers = HeaderMap::new();
    headers.insert("origin", "https://qos.example.com".parse().expect("header"));
    assert!(is_same_origin(&headers, "https://qos.example.com"));
    // A trailing slash on the header value is tolerated.
    headers.insert(
        "origin",
        "https://qos.example.com/".parse().expect("header"),
    );
    assert!(is_same_origin(&headers, "https://qos.example.com"));

    // A different origin, a null origin, or none at all is refused.
    for bad in [
        "https://evil.example",
        "http://qos.example.com",
        "https://qos.example.com.evil.example",
        "null",
    ] {
        headers.insert("origin", bad.parse().expect("header"));
        assert!(
            !is_same_origin(&headers, "https://qos.example.com"),
            "{bad} must be refused"
        );
    }
    assert!(!is_same_origin(
        &HeaderMap::new(),
        "https://qos.example.com"
    ));

    // `Referer` is the fallback when a client sends no `Origin`, and it must be
    // under the configured origin rather than merely resembling it.
    let mut headers = HeaderMap::new();
    headers.insert(
        "referer",
        "https://qos.example.com/oauth/mcp/authorize?x=1"
            .parse()
            .expect("header"),
    );
    assert!(is_same_origin(&headers, "https://qos.example.com"));
    headers.insert(
        "referer",
        "https://qos.example.com.evil.example/x"
            .parse()
            .expect("header"),
    );
    assert!(!is_same_origin(&headers, "https://qos.example.com"));
}

#[test]
fn interpolated_page_text_is_escaped() {
    assert_eq!(escape_html(r##"<b>&"'"##), "&lt;b&gt;&amp;&quot;&#39;");
    assert_eq!(escape_html("plain"), "plain");
}

async fn response_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the page body reads");
    String::from_utf8(bytes.to_vec()).expect("the page body is UTF-8")
}

/// Both browser pages disclose the suggestion tool: anonymous suggestions go to
/// the Insight team, and account data remains read-only (no writes, no reads by
/// the suggestion tool).
#[test]
fn rendered_login_and_consent_pages_disclose_suggestion_submission() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let login = response_text(login_form(
            "/oauth/mcp/authorize?client_id=hermes",
            None,
            StatusCode::OK,
        ))
        .await;
        for expected in [
            "read this node's current status",
            "anonymous suggestions to the Insight team",
            "cannot change shaping or configuration",
            "no account data",
        ] {
            assert!(
                login.contains(expected),
                "the login form must disclose {expected:?}: {login}"
            );
        }

        let consent = response_text(consent_form(
            "hermes-mcp",
            SCOPE,
            TEST_REDIRECT,
            "csrf-value",
            "pending-value",
        ))
        .await;
        for expected in [
            "anonymous suggestions to the Insight team",
            "read-only access",
            "cannot change shaping or configuration",
            "no account data",
        ] {
            assert!(
                consent.contains(expected),
                "the consent page must disclose {expected:?}: {consent}"
            );
        }
    });
}

#[test]
fn a_form_field_is_the_last_occurrence_and_absence_is_none() {
    let pairs = vec![
        ("csrf".to_string(), "first".to_string()),
        ("other".to_string(), "value".to_string()),
        // A duplicated parameter is legal in a form body; the LAST wins, which is
        // the value a browser would have sent last.
        ("csrf".to_string(), "second".to_string()),
    ];
    assert_eq!(form_field(&pairs, "csrf"), Some("second"));
    assert_eq!(form_field(&pairs, "other"), Some("value"));
    assert_eq!(form_field(&pairs, "missing"), None);
    assert_eq!(form_field(&[], "csrf"), None);
}

#[test]
fn the_metadata_documents_advertise_only_what_is_served() {
    let resource = format!("https://qos.example.com{}", lqos_api::mcp_docs::MCP_MOUNT.as_str());
    let server = authorization_server_metadata("https://qos.example.com", &resource);
    let document: serde_json::Value = serde_json::from_str(&server).expect("valid JSON");
    assert_eq!(document["issuer"], "https://qos.example.com");
    assert_eq!(
        document["authorization_endpoint"],
        "https://qos.example.com/oauth/mcp/authorize"
    );
    assert_eq!(
        document["token_endpoint"],
        "https://qos.example.com/oauth/mcp/token"
    );
    assert_eq!(
        document["revocation_endpoint"],
        "https://qos.example.com/oauth/mcp/revoke"
    );
    assert_eq!(
        document["grant_types_supported"],
        serde_json::json!(["authorization_code"])
    );
    assert_eq!(
        document["code_challenge_methods_supported"],
        serde_json::json!(["S256"])
    );
    assert_eq!(
        document["token_endpoint_auth_methods_supported"],
        serde_json::json!(["none"])
    );
    // Nothing this daemon does not serve may be advertised.
    for absent in [
        "device_authorization_endpoint",
        "registration_endpoint",
        "jwks_uri",
        "pushed_authorization_request_endpoint",
        "introspection_endpoint",
    ] {
        assert!(
            document.get(absent).is_none(),
            "{absent} must not be advertised"
        );
    }
    assert!(
        !document["grant_types_supported"]
            .as_array()
            .expect("array")
            .iter()
            .any(|grant| grant.as_str().is_some_and(|grant| grant.contains("device"))),
        "the device grant must not be advertised"
    );

    let resource_document: serde_json::Value =
        serde_json::from_str(&resource_metadata("https://qos.example.com", &resource))
            .expect("valid JSON");
    assert_eq!(resource_document["resource"], resource);
    assert_eq!(
        resource_document["authorization_servers"],
        serde_json::json!(["https://qos.example.com"])
    );
    assert_eq!(
        resource_document["scopes_supported"],
        serde_json::json!([SCOPE])
    );
    assert_eq!(
        resource_document["bearer_methods_supported"],
        serde_json::json!(["header"])
    );
    // The document is served at the RFC 9728 path for this resource, and that
    // path is the constant the manual and the served OpenAPI description print.
    assert_eq!(
        resource_metadata_path(&resource),
        lqos_api::mcp_docs::protected_resource_metadata_path()
    );
}

// ---------------------------------------------------------------------------
// State-level tests: tokens this deployment could never have minted, injected
// straight into the authorization server's store so the per-request checks are
// exercised against a LIVE, correctly shaped record.
// ---------------------------------------------------------------------------

use std::time::{SystemTime, UNIX_EPOCH};

use oauth_as::token::IssuedToken;

/// The deployment these tests configure, matching the origin/redirect pair the
/// router tests use.
const TEST_ORIGIN: &str = "https://qos.test";
const TEST_REDIRECT: &str = "http://127.0.0.1:7777/callback";

/// The resource identifier this deployment issues tokens for: the test origin
/// plus the mount the daemon actually serves, from
/// [`lqos_api::mcp_docs::MCP_MOUNT`].
static TEST_RESOURCE: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("{TEST_ORIGIN}{}", lqos_api::mcp_docs::MCP_MOUNT.as_str()));

/// An `McpOAuth` built from a real configuration document, exactly as the daemon
/// builds it.
fn configured() -> McpOAuth {
    let raw = format!(
        "{}\n[mcp_oauth]\npublic_url = \"{TEST_ORIGIN}\"\nredirect_uris = [\"{TEST_REDIRECT}\"]\n",
        include_str!("../../../../lqos_config/src/etc/v15/example.toml"),
    );
    let config = lqos_config::Config::load_from_string(&raw).expect("test config loads");
    McpOAuth::from_config(&config)
}

/// The state behind a configured handle.
fn state_of(oauth: &McpOAuth) -> &Arc<OAuthState> {
    oauth
        .inner
        .as_ref()
        .expect("the fixture enables the OAuth surface")
}

/// A temp install pinned as this process's, so the per-request account check
/// reads a test `lqos.conf`/`lqusers.toml` instead of whatever the host has.
///
/// Holds the shared runtime-config lock for its lifetime: `LQOS_CONFIG` and the
/// cached config are process globals every config-reading test mutates.
struct TestInstall {
    _guard: std::sync::MutexGuard<'static, ()>,
    dir: std::path::PathBuf,
    previous: (Option<std::ffi::OsString>, Option<std::ffi::OsString>),
}

impl TestInstall {
    fn new(label: &str) -> Self {
        let guard = crate::test_support::runtime_config_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir =
            std::env::temp_dir().join(format!("lqosd-mcp-oauth-{label}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("state")).expect("create the runtime dir");
        let raw = format!(
            "{}\n[mcp_oauth]\npublic_url = \"{TEST_ORIGIN}\"\nredirect_uris = [\"{TEST_REDIRECT}\"]\n",
            include_str!("../../../../lqos_config/src/etc/v15/example.toml")
                .replacen(
                    "lqos_directory = \"/opt/libreqos/src\"",
                    &format!("lqos_directory = {:?}", dir.to_string_lossy()),
                    1,
                )
                .replacen(
                    "state_directory = \"/opt/libreqos/state\"",
                    &format!(
                        "state_directory = {:?}",
                        dir.join("state").to_string_lossy()
                    ),
                    1,
                ),
        );
        let config_path = dir.join("lqos.conf");
        std::fs::write(&config_path, raw).expect("write the test config");

        let previous = (
            std::env::var_os("LQOS_CONFIG"),
            std::env::var_os("LQOS_DIRECTORY"),
        );
        // SAFETY: the shared runtime-config lock is held for this fixture's whole
        // lifetime, and it is the lock every config-mutating test takes.
        unsafe {
            std::env::set_var("LQOS_CONFIG", &config_path);
            std::env::set_var("LQOS_DIRECTORY", &dir);
        }
        lqos_config::clear_cached_config();
        crate::node_manager::auth::invalidate_auth_cache();
        Self {
            _guard: guard,
            dir,
            previous,
        }
    }

    /// The handle the daemon would build from this install's config file.
    fn oauth(&self) -> McpOAuth {
        let config = lqos_config::load_config().expect("the test config loads");
        McpOAuth::from_config(config.as_ref())
    }

    /// Adds one account through the same store `lqusers` writes, and returns the
    /// auth epoch it is now current at.
    fn add_user(&self, username: &str, role: lqos_config::UserRole) -> u64 {
        let mut users = lqos_config::WebUsers::load_or_create().expect("create the users file");
        users
            .add_or_update_user(username, "correct-horse-battery", role)
            .expect("add the test account");
        crate::node_manager::auth::invalidate_auth_cache();
        users.auth_epoch()
    }
}

impl Drop for TestInstall {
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

/// A live token record, deserialized because `IssuedToken` is `#[non_exhaustive]`
/// and cannot be built by a host. This is exactly the shape an authorization
/// server that trusted a different configuration would issue.
fn injected(
    access_token: &str,
    subject: &str,
    scope: &str,
    resource: &[&str],
    expires_in_secs: i64,
) -> IssuedToken {
    injected_for(
        "some-mcp-client",
        access_token,
        subject,
        scope,
        resource,
        expires_in_secs,
    )
}

/// The same record, naming the client that holds it.
fn injected_for(
    client_id: &str,
    access_token: &str,
    subject: &str,
    scope: &str,
    resource: &[&str],
    expires_in_secs: i64,
) -> IssuedToken {
    injected_at(
        client_id,
        access_token,
        subject,
        scope,
        resource,
        expires_in_secs,
        SystemTime::now(),
    )
}

/// The same record with the instant the grant behind it was authorised chosen by
/// the caller, which is what a revocation barrier compares against.
fn injected_at(
    client_id: &str,
    access_token: &str,
    subject: &str,
    scope: &str,
    resource: &[&str],
    expires_in_secs: i64,
    established: SystemTime,
) -> IssuedToken {
    let issued = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs();
    let established = established
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs();
    let expiry = if expires_in_secs >= 0 {
        issued + expires_in_secs as u64
    } else {
        issued - (-expires_in_secs) as u64
    };
    serde_json::from_value(serde_json::json!({
        "access_token": access_token,
        "client_id": client_id,
        "subject": subject,
        "scope": scope,
        "resource": resource,
        "issued_at": { "secs_since_epoch": issued, "nanos_since_epoch": 0_u32 },
        "grant_established_at": { "secs_since_epoch": established, "nanos_since_epoch": 0_u32 },
        "expires_at": { "secs_since_epoch": expiry, "nanos_since_epoch": 0_u32 },
        "family_id": null,
    }))
    .expect("an issued-token record")
}

async fn put(oauth: &McpOAuth, token: IssuedToken) {
    let outcome = state_of(oauth)
        .server
        .store()
        .put_token(token)
        .await
        .expect("the token is stored");
    assert!(
        outcome.is_applied(),
        "the token record is stored: {outcome:?}"
    );
}

/// A token minted for another deployment's resource is not a credential here,
/// however live and well-formed it is.
#[test]
fn a_token_for_another_resource_is_refused() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        put(
            &oauth,
            injected(
                "foreign-audience",
                "operator|1",
                SCOPE,
                &["https://other.example/api/v3/mcp"],
                600,
            ),
        )
        .await;
        assert!(matches!(
            oauth.verify("foreign-audience").await,
            Err(BearerRejection::Unauthorised)
        ));

        // A token with NO resource at all is equally not a credential for this
        // deployment: the grant named nothing, so it is restricted to nothing.
        put(
            &oauth,
            injected("no-audience", "operator|1", SCOPE, &[], 600),
        )
        .await;
        assert!(matches!(
            oauth.verify("no-audience").await,
            Err(BearerRejection::Unauthorised)
        ));

        // And a token naming this resource and another one is refused too: the
        // grant reaches past this deployment, so this deployment is not the
        // audience it was narrowed to.
        put(
            &oauth,
            injected(
                "two-audiences",
                "operator|1",
                SCOPE,
                &[TEST_RESOURCE.as_str(), "https://other.example/api/v3/mcp"],
                600,
            ),
        )
        .await;
        assert!(matches!(
            oauth.verify("two-audiences").await,
            Err(BearerRejection::Unauthorised)
        ));
    });
}

/// A scope this deployment does not issue is refused as insufficient rather than
/// as unknown, so a client learns to ask for the right one — provided the account
/// the token names still exists.
#[test]
fn a_token_without_the_read_scope_is_refused() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let install = TestInstall::new("scope");
        let epoch = install.add_user("operator", lqos_config::UserRole::ReadOnly);
        let subject = format!("operator|{epoch}");
        let oauth = install.oauth();
        for (name, scope) in [
            ("no-scope", ""),
            ("admin-scope", "libreqos.admin"),
            ("prefix-scope", "libreqos.read.something"),
        ] {
            put(
                &oauth,
                injected(name, &subject, scope, &[TEST_RESOURCE.as_str()], 600),
            )
            .await;
            match oauth.verify(name).await {
                Err(BearerRejection::InsufficientScope) => {}
                _ => panic!("{name} must be refused as insufficient scope"),
            }
        }
    });
}

/// The account check runs before the scope check: a token whose account changed,
/// was deleted or never existed is `401 invalid_token` whatever its scope says,
/// and only a live account can be told its grant is too narrow.
#[test]
fn a_changed_account_is_unauthorised_however_narrow_its_scope() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let install = TestInstall::new("scope-order");
        let epoch = install.add_user("operator", lqos_config::UserRole::ReadOnly);
        let oauth = install.oauth();

        // The epoch moved on (any account edit does that), and the token has no
        // read scope either. The account is the reason it is refused.
        let stale = format!("operator|{}", epoch - 1);
        put(
            &oauth,
            injected("stale-epoch", &stale, "", &[TEST_RESOURCE.as_str()], 600),
        )
        .await;
        assert!(matches!(
            oauth.verify("stale-epoch").await,
            Err(BearerRejection::Unauthorised)
        ));

        // The account was deleted, and the token has no scope either.
        let deleted = format!("gone|{epoch}");
        put(
            &oauth,
            injected("deleted-account", &deleted, "", &[TEST_RESOURCE.as_str()], 600),
        )
        .await;
        assert!(matches!(
            oauth.verify("deleted-account").await,
            Err(BearerRejection::Unauthorised)
        ));

        // And the account that DOES exist is still told about the scope.
        put(
            &oauth,
            injected(
                "live-no-scope",
                &format!("operator|{epoch}"),
                "",
                &[TEST_RESOURCE.as_str()],
                600,
            ),
        )
        .await;
        assert!(matches!(
            oauth.verify("live-no-scope").await,
            Err(BearerRejection::InsufficientScope)
        ));
    });
}

/// A token the store no longer considers live is refused, and an unknown token is
/// refused the same way (the mount must not distinguish them to a caller).
#[test]
fn an_expired_or_unknown_token_is_refused() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        put(
            &oauth,
            injected("expired", "operator|1", SCOPE, &[TEST_RESOURCE.as_str()], -60),
        )
        .await;
        assert!(matches!(
            oauth.verify("expired").await,
            Err(BearerRejection::Unauthorised)
        ));
        assert!(matches!(
            oauth.verify("never-issued").await,
            Err(BearerRejection::Unauthorised)
        ));
    });
}

/// A token record is live but its subject is not the shape this daemon mints, so
/// it names no account: refused, and never treated as a wildcard.
#[test]
fn a_token_whose_subject_names_no_account_is_refused() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        for (name, subject) in [
            ("no-epoch", "operator"),
            ("empty-epoch", "operator|"),
            ("garbage-epoch", "operator|not-a-number"),
            ("no-user", "|3"),
        ] {
            put(
                &oauth,
                injected(name, subject, SCOPE, &[TEST_RESOURCE.as_str()], 600),
            )
            .await;
            assert!(
                matches!(oauth.verify(name).await, Err(BearerRejection::Unauthorised)),
                "{name} must be refused"
            );
        }
    });
}

/// An `McpOAuth` built with no configuration authorises nothing and advertises
/// nothing, which is the shipped default.
#[test]
fn an_unconfigured_surface_has_no_challenge_and_accepts_no_token() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = McpOAuth::disabled();
        assert!(
            oauth.challenge().is_none(),
            "no OAuth surface, no challenge"
        );
        assert!(matches!(
            oauth.verify("anything").await,
            Err(BearerRejection::Unauthorised)
        ));
    });
}

/// A configuration that cannot work disables the surface rather than serving a
/// half-configured authorization server.
#[test]
fn an_unusable_configuration_disables_the_surface() {
    for (label, section) in [
        (
            "no-scheme",
            "public_url = \"qos.test\"\nredirect_uris = [\"https://client.example/cb\"]",
        ),
        (
            "with-path",
            "public_url = \"https://qos.test/oauth\"\nredirect_uris = [\"https://client.example/cb\"]",
        ),
        (
            "no-redirects",
            "public_url = \"https://qos.test\"\nredirect_uris = []",
        ),
        (
            "relative-redirect",
            "public_url = \"https://qos.test\"\nredirect_uris = [\"/callback\"]",
        ),
    ] {
        let raw = format!(
            "{}\n[mcp_oauth]\n{section}\n",
            include_str!("../../../../lqos_config/src/etc/v15/example.toml"),
        );
        let config = lqos_config::Config::load_from_string(&raw).expect("config parses");
        let oauth = McpOAuth::from_config(&config);
        assert!(oauth.inner.is_none(), "{label} must disable the surface");
    }
}

// ---------------------------------------------------------------------------
// Client-registry bounds: the ceiling is a live count, a client an account has
// used is reclaimed only once every grant it could hold has expired, a client no
// account has backed is reclaimable at once, and a new registration is what gets
// refused when nothing is reclaimable.
// ---------------------------------------------------------------------------

/// The epoch every token record in these fixtures names: none of these tests
/// reaches the account check, so the value only has to be well formed.
const FIXTURE_SUBJECT: &str = "operator|1";

/// `MAX_CLIENTS` account-backed live registrations fill the ceiling; the next one
/// is refused with a protocol-level error, and every existing client keeps
/// working.
#[test]
fn the_client_ceiling_refuses_a_new_registration_and_keeps_the_old_ones() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = state_of(&oauth);
        for index in 0..MAX_CLIENTS {
            state
                .ensure_client(&format!("client-{index}"), true)
                .await
                .expect("registers below the ceiling");
        }
        assert_eq!(state.clients.lock().await.len(), MAX_CLIENTS);

        // Every entry was just validated and is backed by an account, so none is
        // reclaimable: the refusal is for the NEW registration only.
        let refusal = state
            .ensure_client("client-over-the-ceiling", true)
            .await
            .expect_err("the ceiling refuses a new registration");
        assert_eq!(refusal.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            refusal.description.contains("all in use"),
            "the refusal says why: {}",
            refusal.description
        );
        assert_eq!(
            state.clients.lock().await.len(),
            MAX_CLIENTS,
            "a refused registration allocates nothing"
        );

        // A client that already holds a registration is re-validated, not counted
        // again, so the ceiling never shuts out an existing flow.
        state
            .ensure_client("client-0", true)
            .await
            .expect("an existing client still validates");
    });
}

/// Reclamation is by idle time for an account-backed client, so an exhausted
/// ceiling recovers on its own once one has been idle past every artifact it could
/// still hold — the case that used to need a restart, proved without sleeping.
#[test]
fn an_idle_client_is_reclaimed_so_the_ceiling_recovers() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = state_of(&oauth);
        for index in 0..MAX_CLIENTS {
            state
                .ensure_client(&format!("client-{index}"), true)
                .await
                .expect("registers below the ceiling");
        }

        // One client goes idle past every grant lifetime it could still hold.
        let backdated = Instant::now()
            .checked_sub(CLIENT_IDLE_TTL + Duration::from_secs(1))
            .expect("the clock allows a backdated instant");
        state
            .clients
            .lock()
            .await
            .get_mut("client-0")
            .expect("the client is registered")
            .last_validated = backdated;

        state
            .ensure_client("client-replacement", true)
            .await
            .expect("the idle client's slot is reclaimed");

        let clients = state.clients.lock().await;
        assert!(!clients.contains_key("client-0"), "the idle client is gone");
        assert!(clients.contains_key("client-replacement"));
        assert_eq!(clients.len(), MAX_CLIENTS);
        drop(clients);
        assert!(
            state
                .server
                .store()
                .get_client(&ClientId::new("client-0"))
                .await
                .expect("the store reads")
                .is_none(),
            "the reclamation deletes the row it reclaims"
        );
    });
}

/// Reclamation never costs a client its live grant: a client that is still in use
/// keeps its registration and its token, and only the idle entries are deleted.
#[test]
fn reclamation_keeps_a_client_that_holds_a_live_token() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = state_of(&oauth);
        for index in 0..MAX_CLIENTS {
            state
                .ensure_client(&format!("client-{index}"), true)
                .await
                .expect("registers below the ceiling");
        }

        // "client-1" holds a live token and was validated a moment ago; every
        // other client has been idle past the window.
        put(
            &oauth,
            injected_for(
                "client-1",
                "live-grant",
                FIXTURE_SUBJECT,
                SCOPE,
                &[TEST_RESOURCE.as_str()],
                600,
            ),
        )
        .await;
        let backdated = Instant::now()
            .checked_sub(CLIENT_IDLE_TTL + Duration::from_secs(1))
            .expect("the clock allows a backdated instant");
        {
            let mut clients = state.clients.lock().await;
            for (client_id, registered) in clients.iter_mut() {
                if client_id != "client-1" {
                    registered.last_validated = backdated;
                }
            }
        }

        state
            .ensure_client("client-replacement", true)
            .await
            .expect("an idle slot is reclaimed instead");

        assert!(
            state.clients.lock().await.contains_key("client-1"),
            "the client that is still in use keeps its registration"
        );
        assert!(
            state
                .server
                .store()
                .get_client(&ClientId::new("client-1"))
                .await
                .expect("the store reads")
                .is_some(),
            "its registration row survives too"
        );
        assert!(
            matches!(state.server.introspect("live-grant").await, Ok(Some(_))),
            "and so does the token it minted"
        );
    });
}

/// A client no account has ever backed holds no grant, so it is the first thing
/// reclaimed: a flood of anonymous identifiers cannot lock a real flow out of the
/// ceiling, which is the failure this bound used to have.
#[test]
fn a_flood_of_anonymous_clients_cannot_lock_out_an_authenticated_flow() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = state_of(&oauth);
        // More anonymous identifiers than the ceiling, each registering on first
        // sight exactly as an unauthenticated authorize request does.
        for index in 0..(MAX_CLIENTS * 2) {
            state
                .ensure_client(&format!("anonymous-{index}"), false)
                .await
                .expect("an anonymous registration never latches the surface off");
            assert!(
                state.clients.lock().await.len() <= MAX_CLIENTS,
                "the registry stays at the ceiling"
            );
        }

        // The signed-in flow still gets a registration, without waiting for
        // anything to expire.
        state
            .ensure_client("hermes-mcp", true)
            .await
            .expect("an authenticated registration makes room");
        let clients = state.clients.lock().await;
        assert!(
            clients
                .get("hermes-mcp")
                .is_some_and(|registered| registered.authenticated),
            "the flow's client is registered and marked as account-backed"
        );
        assert!(clients.len() <= MAX_CLIENTS);
    });
}

/// The ceiling check, the reclamation and the registration are one decision under
/// one lock, so concurrent first-sights cannot slip past the ceiling.
#[test]
fn concurrent_registration_cannot_exceed_the_ceiling() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = Arc::clone(state_of(&oauth));
        let mut handles = Vec::new();
        for index in 0..(MAX_CLIENTS * 2) {
            let state = Arc::clone(&state);
            handles.push(tokio::spawn(async move {
                state
                    .ensure_client(&format!("client-{index}"), true)
                    .await
                    .is_ok()
            }));
        }
        let mut registered = 0;
        for handle in handles {
            if handle.await.expect("the task runs") {
                registered += 1;
            }
        }
        assert_eq!(
            registered, MAX_CLIENTS,
            "exactly the ceiling's worth of registrations succeed"
        );
        assert_eq!(state.clients.lock().await.len(), MAX_CLIENTS);
    });
}

/// The ceiling holding one account-backed client that has gone idle past every
/// grant it could hold and one client no account has backed: the unbacked one is
/// the one reclaimed (it holds nothing), the expired backed one keeps its slot,
/// and the delete leaves no revocation barrier standing past its own
/// `recorded_at`, so the id it named can be registered and granted again at once.
///
/// This is the mixed-case witness for the order `ensure_client` documents and for
/// the window an unbacked reclaim is recorded with: an anonymous request that
/// reaches the ceiling costs the store one already-expired barrier, never a
/// [`CLIENT_IDLE_TTL`] row, and never a live grant.
#[test]
fn an_unbacked_client_is_reclaimed_before_an_expired_account_backed_one() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = state_of(&oauth);
        for index in 0..(MAX_CLIENTS - 1) {
            state
                .ensure_client(&format!("backed-{index}"), true)
                .await
                .expect("registers below the ceiling");
        }
        state
            .ensure_client("unbacked", false)
            .await
            .expect("registers below the ceiling");
        assert_eq!(state.clients.lock().await.len(), MAX_CLIENTS);

        // "backed-0" went idle past every artifact it could still hold, so it is
        // reclaimable; "unbacked" was validated a moment ago and still holds
        // nothing at all. A live grant sits on "backed-1".
        let backdated = Instant::now()
            .checked_sub(CLIENT_IDLE_TTL + Duration::from_secs(1))
            .expect("the clock allows a backdated instant");
        state
            .clients
            .lock()
            .await
            .get_mut("backed-0")
            .expect("the client is registered")
            .last_validated = backdated;
        put(
            &oauth,
            injected_for(
                "backed-1",
                "backed-grant",
                FIXTURE_SUBJECT,
                SCOPE,
                &[TEST_RESOURCE.as_str()],
                600,
            ),
        )
        .await;

        // A grant established before the reclaim is the one case a revocation
        // barrier exists to refuse.
        let established_before_the_reclaim = SystemTime::now()
            .checked_sub(Duration::from_secs(1))
            .expect("the clock allows a backdated instant");

        state
            .ensure_client("replacement", true)
            .await
            .expect("a slot is reclaimed for the new registration");

        let clients = state.clients.lock().await;
        assert!(
            !clients.contains_key("unbacked"),
            "the client no account backed is the one reclaimed, even though it was \
             validated more recently than the expired one"
        );
        assert!(
            clients.contains_key("backed-0"),
            "an account-backed client past its idle window is not preferred over one \
             that holds no grant at all"
        );
        assert!(clients.contains_key("backed-1"));
        assert!(clients.contains_key("replacement"));
        assert_eq!(clients.len(), MAX_CLIENTS);
        drop(clients);

        // The barrier the reclaim recorded refuses a write whose grant predates
        // the delete...
        let before_sweep = state
            .server
            .store()
            .put_token(injected_at(
                "unbacked",
                "grant-established-before-the-reclaim",
                FIXTURE_SUBJECT,
                SCOPE,
                &[TEST_RESOURCE.as_str()],
                600,
                established_before_the_reclaim,
            ))
            .await
            .expect("the store accepts the write");
        assert!(
            !before_sweep.is_applied(),
            "the reclaim's barrier refuses a grant established before the delete"
        );

        // ...and one sweep — what every signed-in authorize and token request runs
        // — retires it: its deadline is its own `recorded_at`, so it cannot
        // outlive the reclaim by a single request. With a full CLIENT_IDLE_TTL
        // window the barrier would still be standing here.
        state
            .server
            .store()
            .sweep_expired(SystemTime::now())
            .await
            .expect("the store sweeps");
        let after_sweep = state
            .server
            .store()
            .put_token(injected_at(
                "unbacked",
                "grant-established-before-the-reclaim",
                FIXTURE_SUBJECT,
                SCOPE,
                &[TEST_RESOURCE.as_str()],
                600,
                established_before_the_reclaim,
            ))
            .await
            .expect("the store accepts the write");
        assert!(
            after_sweep.is_applied(),
            "an unbacked reclaim's barrier is reaped by the next sweep rather than \
             standing for CLIENT_IDLE_TTL"
        );

        // The id it named registers again at once: nothing about the delete
        // outlives it.
        state
            .ensure_client("unbacked", false)
            .await
            .expect("the reclaimed id registers again immediately");
        assert!(state.clients.lock().await.contains_key("unbacked"));

        // And no account-backed grant was touched by any of it.
        assert!(
            matches!(state.server.introspect("backed-grant").await, Ok(Some(_))),
            "a live account-backed grant survives the reclaim"
        );
    });
}

/// The other half of the split revocation window: reclaiming an ACCOUNT-BACKED
/// client records a barrier that stands for [`CLIENT_IDLE_TTL`], so a grant
/// established before the delete is still refused after a sweep.
///
/// The unbacked client's barrier is deliberately reaped by the next sweep (it
/// holds nothing to protect); this one cannot be. Changing the backed arm of
/// [`revocation_window`] to `until = recorded_at` makes the second assertion
/// below fail: the sweep reaps the barrier and the pre-delete write is applied.
///
/// The window's MAGNITUDE is pinned from both edges, each driven through the
/// store's own sweep clock so nothing here sleeps: still refused one second
/// before the barrier's deadline, and applied once the deadline has passed. A
/// window shortened by a second or more fails the first edge, and one lengthened
/// past [`CLIENT_IDLE_TTL`] fails the second; the exact span is asserted in
/// [`a_reclaims_revocation_window_is_the_split_its_doc_states`], which also
/// catches a shortening too small for a sweep to observe.
#[test]
fn a_reclaimed_account_backed_client_refuses_a_pre_delete_grant_past_a_sweep() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = state_of(&oauth);
        for index in 0..MAX_CLIENTS {
            state
                .ensure_client(&format!("backed-{index}"), true)
                .await
                .expect("registers below the ceiling");
        }

        // "backed-0" has been idle past every grant it could still hold, which is
        // the only way an account-backed client is ever reclaimable.
        let backdated = Instant::now()
            .checked_sub(CLIENT_IDLE_TTL + Duration::from_secs(1))
            .expect("the clock allows a backdated instant");
        state
            .clients
            .lock()
            .await
            .get_mut("backed-0")
            .expect("the client is registered")
            .last_validated = backdated;

        // A grant established one second before the reclaim: the write a
        // revocation barrier exists to refuse.
        let established_before_the_reclaim = SystemTime::now()
            .checked_sub(Duration::from_secs(1))
            .expect("the clock allows a backdated instant");

        // The instant the boundary assertions are measured from. Sampled on both
        // sides of the delete so that each bound holds for whatever the reclaim
        // cost: `recorded_at` is at or after the first and at or before the
        // second, whatever the machine was doing in between.
        let before_the_reclaim = SystemTime::now();
        state
            .ensure_client("replacement", true)
            .await
            .expect("the idle client's slot is reclaimed");
        let after_the_reclaim = SystemTime::now();
        let clients = state.clients.lock().await;
        assert!(
            !clients.contains_key("backed-0"),
            "the idle account-backed client is the one reclaimed"
        );
        assert!(clients.contains_key("replacement"));
        assert_eq!(clients.len(), MAX_CLIENTS);
        drop(clients);

        let before_sweep = state
            .server
            .store()
            .put_token(injected_at(
                "backed-0",
                "grant-established-before-a-backed-reclaim",
                FIXTURE_SUBJECT,
                SCOPE,
                &[TEST_RESOURCE.as_str()],
                600,
                established_before_the_reclaim,
            ))
            .await
            .expect("the store accepts the write");
        assert!(
            !before_sweep.is_applied(),
            "the reclaim's barrier refuses a grant established before the delete"
        );

        // The barrier covers CLIENT_IDLE_TTL from the delete, so one sweep does
        // not retire it: an account-backed registration can have left a code or a
        // token in flight that only expires after the idle window. This sweep is
        // one second short of the deadline the barrier was recorded with.
        state
            .server
            .store()
            .sweep_expired(before_the_reclaim + CLIENT_IDLE_TTL - Duration::from_secs(1))
            .await
            .expect("the store sweeps");
        let after_sweep = state
            .server
            .store()
            .put_token(injected_at(
                "backed-0",
                "grant-established-before-a-backed-reclaim",
                FIXTURE_SUBJECT,
                SCOPE,
                &[TEST_RESOURCE.as_str()],
                600,
                established_before_the_reclaim,
            ))
            .await
            .expect("the store accepts the write");
        assert!(
            !after_sweep.is_applied(),
            "an account-backed reclaim's barrier stands for CLIENT_IDLE_TTL, so a \
             sweep does not let a pre-delete grant through"
        );

        // And it is gone once the window has closed: by then every artifact it
        // was standing for has expired on its own, which is what lets a reclaim
        // be bounded at all.
        state
            .server
            .store()
            .sweep_expired(after_the_reclaim + CLIENT_IDLE_TTL)
            .await
            .expect("the store sweeps");
        let past_the_window = state
            .server
            .store()
            .put_token(injected_at(
                "backed-0",
                "grant-established-after-a-backed-reclaim-window",
                FIXTURE_SUBJECT,
                SCOPE,
                &[TEST_RESOURCE.as_str()],
                600,
                established_before_the_reclaim,
            ))
            .await
            .expect("the store accepts the write");
        assert!(
            past_the_window.is_applied(),
            "the barrier is reaped when its window closes, so the store is not left \
             refusing writes for a client that no longer exists"
        );
    });
}

/// The window each reclaim kind records, as arithmetic rather than as behaviour:
/// the account-backed arm spans exactly [`CLIENT_IDLE_TTL`] from the delete, and
/// the unbacked arm ends at it.
///
/// The boundary sweeps in
/// [`a_reclaimed_account_backed_client_refuses_a_pre_delete_grant_past_a_sweep`]
/// observe the same deadline through the store; this is the direct statement of
/// what it must be, and it cannot pass on a coincidence of sweep timing.
#[test]
fn a_reclaims_revocation_window_is_the_split_its_doc_states() {
    let backed = revocation_window(ReclaimKind::BackedAndIdle);
    assert_eq!(
        backed
            .until
            .duration_since(backed.recorded_at)
            .expect("the deadline is after the record"),
        CLIENT_IDLE_TTL,
        "an account-backed reclaim must still cover every grant it could have left \
         in flight"
    );

    let unbacked = revocation_window(ReclaimKind::NeverBacked);
    assert_eq!(
        unbacked.until, unbacked.recorded_at,
        "a client no account has backed holds no grant, so its barrier ends at the \
         delete and the next sweep reclaims it"
    );
}

/// The client idle window must outlive every artifact a client can hold, or a
/// reclaim would evict a grant that is still live.
///
/// Written against the three TTLs rather than the derived constant so that
/// replacing the derivation with a shorter literal fails here: the ceiling tests
/// backdate by the same constant, so they would stay green.
#[test]
fn the_client_idle_window_outlives_every_grant_a_client_could_hold() {
    assert!(
        CLIENT_IDLE_TTL >= PENDING_TTL + AUTHORIZATION_CODE_TTL + ACCESS_TOKEN_TTL,
        "a consent form ({PENDING_TTL:?}) becomes a code ({AUTHORIZATION_CODE_TTL:?}), \
         which becomes a token ({ACCESS_TOKEN_TTL:?}); a client idle for only \
         {CLIENT_IDLE_TTL:?} could still hold a live grant"
    );
}

/// The authorize step validates and registers the identifier the library looks
/// up, so a padded `client_id` cannot register a client no flow can complete.
///
/// `authorize` trims the parameter once, before parsing ([`normalize_client_id`]);
/// the rules then see the trimmed value and registration receives it. `""` is the
/// case that matters: `put_client` accepts it while `delete_client` refuses it, so
/// a blank row would occupy a slot that reclamation could never free. An
/// identifier that still carries whitespace is refused rather than registered,
/// because the library compares client identifiers exactly and would not find it.
#[test]
fn the_validated_client_id_is_the_one_registration_receives() {
    use oauth_as::authorization::AuthorizationRequest;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = state_of(&oauth);
        let pairs = |client_id: &str| {
            vec![
                ("response_type".to_string(), "code".to_string()),
                ("client_id".to_string(), client_id.to_string()),
                ("redirect_uri".to_string(), TEST_REDIRECT.to_string()),
                ("resource".to_string(), TEST_RESOURCE.clone()),
            ]
        };
        fn parse(pairs: &[(String, String)]) -> AuthorizationRequest<'_> {
            AuthorizationRequest::from_pairs(
                pairs
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
        }

        let mut blank = pairs("   ");
        normalize_client_id(&mut blank);
        let blank = parse(&blank);
        let refusal = check_request(&state, &blank)
            .expect_err("a blank client_id is refused before anything is registered");
        assert_eq!(refusal.status, StatusCode::BAD_REQUEST);

        // Padding the endpoint normalizes away is served: the request names the
        // client this deployment registers.
        let mut padded = pairs("  hermes-mcp  ");
        normalize_client_id(&mut padded);
        let padded = parse(&padded);
        let accepted = check_request(&state, &padded).expect("a usable identifier is accepted");
        assert_eq!(
            accepted, "hermes-mcp",
            "registration receives the trimmed identifier the rules accepted"
        );
        assert_eq!(
            padded.client_id.as_deref(),
            Some(accepted),
            "the identifier the library looks up is the one that passed the rules"
        );

        // An identifier that still carries whitespace would register a client the
        // library cannot find, so it is refused before the allocation.
        let unnormalized_pairs = pairs("  hermes-mcp  ");
        let unnormalized = parse(&unnormalized_pairs);
        assert!(
            check_request(&state, &unnormalized).is_err(),
            "an identifier the library would not find is refused, not registered"
        );

        assert!(
            state.clients.lock().await.is_empty(),
            "checking a request allocates nothing"
        );
    });
}

/// An anonymous flood holds ONE revocation barrier at a time rather than one per
/// request it sends.
///
/// Each reclaim records a barrier with `until = recorded_at`, so the next
/// ceiling-reaching request's sweep reaps it. The count below is the store's own
/// report of what a sweep reclaims: with the reclaim path's sweep removed it is
/// the number of surplus requests (8 here), and the store would grow by that much
/// for every batch an unauthenticated caller sends.
#[test]
fn an_anonymous_flood_holds_one_revocation_barrier_at_a_time() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let oauth = configured();
        let state = state_of(&oauth);
        // Eight registrations past the ceiling: each one reclaims an unbacked
        // client, which is the store write an anonymous request can cause.
        for index in 0..(MAX_CLIENTS + 8) {
            state
                .ensure_client(&format!("anonymous-{index}"), false)
                .await
                .expect("an anonymous registration never latches the surface off");
        }

        let reaped = state
            .server
            .store()
            .sweep_expired(SystemTime::now())
            .await
            .expect("the store sweeps");
        assert_eq!(
            reaped, 1,
            "only the last reclaim's barrier is still standing; every earlier one was \
             reaped by the next reclaim's sweep"
        );
    });
}
