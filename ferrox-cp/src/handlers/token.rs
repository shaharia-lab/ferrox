use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tracing::{error, info, warn};
use utoipa::ToSchema;

use crate::crypto::encrypt::decrypt_private_key;
use crate::crypto::jwt::{Actor, JwtSigner};
use crate::db::audit_repo::AuditRepository;
use crate::db::client_repo::ClientRepository;
use crate::db::models::{AuditEvent, Client};
use crate::db::signing_key_repo::SigningKeyRepository;
use crate::error::CpError;
use crate::handlers::token_exchange::{self, Form, OAuthFailure};
use crate::state::CpState;

const API_KEY_PREFIX: &str = "sk-cp-";

/// Largest form to read. A partner's token has a few kilobytes at most.
const MAX_FORM_BYTES: usize = 64 * 1024;

/// A pre-computed bcrypt hash used as a dummy target when no client is found
/// for a given key prefix.  Running bcrypt against it on every miss ensures
/// the response time is indistinguishable from a genuine hash mismatch,
/// preventing timing-based prefix enumeration.
///
/// This is the hash of the string "dummy" with cost 12.
const DUMMY_HASH: &str = "$2b$12$Ei1YpGUfDLEH.8ZhFDcKMucYanSmS6.v.roB0DEjxFKnKhMBVFjFC";

#[derive(Debug, Serialize, ToSchema)]
pub struct TokenResponse {
    /// Signed RS256 JWT, verifiable against `/.well-known/jwks.json`.
    pub access_token: String,
    /// Only for an exchanged partner token.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "urn:ietf:params:oauth:token-type:access_token")]
    pub issued_token_type: Option<&'static str>,
    #[schema(example = "Bearer")]
    pub token_type: &'static str,
    /// Seconds until the token expires.
    pub expires_in: i64,
}

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: &'static str,
    pub message: String,
}

/// `POST /token`
///
/// Issues a short-lived JWT for the gateway, in one of two ways:
///
/// - For a client API key, sent as `Authorization: Bearer sk-cp-<key>`. A
///   `grant_type` is not needed, and can only be `client_credentials`.
/// - For the JWT of a registered partner, sent as a form (RFC 8693). The new token
///   has the limits of the client linked to the partner.
#[utoipa::path(
    post,
    path = "/token",
    tag = "Auth",
    security(("client_key_auth" = []), ()),
    request_body(
        content = TokenExchangeRequest,
        content_type = "application/x-www-form-urlencoded",
        description = "Only to exchange a partner's token. Without a `grant_type`, or with `client_credentials`, the client API key is used."
    ),
    responses(
        (status = 200, description = "Short-lived JWT for the gateway", body = TokenResponse),
        (status = 400, description = "Token exchange refused", body = OAuthError),
        (status = 401, description = "Missing, malformed, invalid or revoked client API key", body = ApiError),
        (status = 413, description = "The form is too large", body = OAuthError),
        (status = 500, description = "Internal failure", body = ApiError),
        (status = 503, description = "No active signing key", body = ApiError),
    )
)]
pub async fn token_handler(
    State(state): State<CpState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let mut response = match read_grant(&headers, body).await {
        Ok(Some(form)) => token_exchange::exchange(&state, &headers, form)
            .await
            .map(Json)
            .into_response(),
        Ok(None) => client_key_token(&state, &headers)
            .await
            .map(Json)
            .into_response(),
        Err(e) => e.into_response(),
    };
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Exchanges a static client API key for a short-lived JWT.
///
/// The key is verified with bcrypt against the stored hash.
async fn client_key_token(
    state: &CpState,
    headers: &HeaderMap,
) -> Result<TokenResponse, (StatusCode, Json<ErrorResponse>)> {
    // ── 1. Extract and validate the Bearer token ────────────────────────────
    let raw_key = extract_bearer_key(headers)?;

    if !raw_key.starts_with(API_KEY_PREFIX) {
        return Err(unauthorized("invalid API key format"));
    }

    // ── 2. Look up client by key prefix (first 8 chars after the sk-cp- prefix)
    let full_key = raw_key; // e.g. "sk-cp-abcd1234restofkey"
    let key_body = &full_key[API_KEY_PREFIX.len()..]; // strip "sk-cp-"
    if key_body.len() < 8 {
        return Err(unauthorized("API key too short"));
    }
    let prefix = &key_body[..8];

    let client_repo = ClientRepository::new(&state.db);
    let maybe_client = match client_repo.find_by_key_prefix(prefix).await {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "database error looking up client by prefix");
            return Err(internal_error());
        }
    };

    // ── 3. Full bcrypt verification ─────────────────────────────────────────
    // Always run bcrypt — even when no client was found — to prevent a timing
    // oracle that would let an attacker enumerate valid key prefixes by
    // measuring whether the response took ~0 ms (miss) or ~100 ms (bcrypt).
    let hash = maybe_client
        .as_ref()
        .map(|c| c.api_key_hash.clone())
        .unwrap_or_else(|| DUMMY_HASH.to_string());
    let key_to_verify = full_key.clone();
    let valid = tokio::task::spawn_blocking(move || {
        bcrypt::verify(key_to_verify.as_bytes(), &hash).unwrap_or(false)
    })
    .await
    .map_err(|_| internal_error())?;

    let client = match maybe_client {
        Some(c) if valid => c,
        _ => {
            warn!("bcrypt verification failed or client not found");
            return Err(unauthorized("invalid API key"));
        }
    };

    // ── 4. Guard against revoked clients ───────────────────────────────────
    if !can_get_tokens(&client) {
        warn!(client = %client.name, "token request for revoked client");
        return Err(unauthorized("client is revoked"));
    }

    // ── 5. Sign the token ───────────────────────────────────────────────────
    issue_token(state, &client, None)
        .await
        .map_err(|e| match e {
            IssueError::NoSigningKey => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: "service_unavailable",
                    message: "no active signing key".to_string(),
                }),
            ),
            IssueError::Internal => internal_error(),
        })
}

/// Why no token was issued. The cause is already in the log.
pub(super) enum IssueError {
    NoSigningKey,
    Internal,
}

/// The partner token that a new token is issued for.
pub(super) struct Exchanged {
    pub act: Actor,
    /// When the partner's token expires, in Unix seconds.
    pub expires_at: i64,
}

pub(super) fn can_get_tokens(client: &Client) -> bool {
    client.active && client.revoked_at.is_none()
}

/// Sign a token for `client` with the newest active key, and record it in the
/// audit log.
pub(super) async fn issue_token(
    state: &CpState,
    client: &Client,
    exchanged: Option<Exchanged>,
) -> Result<TokenResponse, IssueError> {
    let internal = |what: &'static str| {
        move |e: CpError| {
            error!(error = %e, "{what}");
            IssueError::Internal
        }
    };
    let signing_key = match SigningKeyRepository::new(&state.db)
        .get_newest_active()
        .await
    {
        Ok(Some(k)) => k,
        Ok(None) => {
            error!("no active signing key available");
            return Err(IssueError::NoSigningKey);
        }
        Err(e) => {
            error!(error = %e, "failed to load signing key");
            return Err(IssueError::Internal);
        }
    };
    let enc_key = crate::parse_encryption_key(&state.config.cp_encryption_key)
        .map_err(internal("failed to parse encryption key"))?;
    let private_key_der = decrypt_private_key(&signing_key.private_key, &enc_key)
        .map_err(internal("failed to decrypt signing key"))?;
    let signer = JwtSigner::new(
        &signing_key,
        &private_key_der,
        state.config.cp_issuer.clone(),
    )
    .map_err(internal("failed to create JWT signer"))?;

    let not_after = exchanged.as_ref().map_or(i64::MAX, |e| e.expires_at);
    let act = exchanged.map(|e| e.act);
    let signed = signer
        .sign_until(client, not_after, act.clone())
        .map_err(internal("JWT signing failed"))?;

    let mut audit_meta = serde_json::json!({ "jti": signed.jti, "exp": signed.expires_at });
    if let Some(act) = &act {
        audit_meta["issuer"] = act.iss.clone().into();
        audit_meta["subject"] = act.sub.clone().into();
    }
    if let Err(e) = AuditRepository::new(&state.db)
        .record(Some(client.id), &AuditEvent::TokenIssued, Some(&audit_meta))
        .await
    {
        error!(error = %e, "failed to write audit log entry");
        // Without the entry, nobody could tell which partner got this token.
        if act.is_some() {
            return Err(IssueError::Internal);
        }
    }
    info!(client = %client.name, jti = %signed.jti, exchanged = act.is_some(), "token issued");

    Ok(TokenResponse {
        access_token: signed.token,
        issued_token_type: act.is_some().then_some(token_exchange::ACCESS_TOKEN_TYPE),
        token_type: "Bearer",
        expires_in: signed.expires_at - chrono::Utc::now().timestamp(),
    })
}

/// The form of a request that names a `grant_type` other than
/// `client_credentials`. Any other request uses a client API key, and the rest of
/// its body is ignored.
async fn read_grant(headers: &HeaderMap, body: Body) -> Result<Option<Form>, OAuthFailure> {
    let is_form = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| {
            v.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        });
    if !is_form {
        return Ok(None);
    }
    let body = axum::body::to_bytes(body, MAX_FORM_BYTES)
        .await
        .map_err(|_| {
            token_exchange::failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request",
                "The request is too large or was not received completely",
            )
        })?;
    let form: Form = url::form_urlencoded::parse(&body).into_owned().collect();
    // OAuth libraries send `client_credentials` with a client's own key. An empty
    // parameter counts as missing.
    let other_grant = form.iter().any(|(name, value)| {
        name == "grant_type" && !value.is_empty() && value != "client_credentials"
    });
    Ok(other_grant.then_some(form))
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn extract_bearer_key(headers: &HeaderMap) -> Result<String, (StatusCode, Json<ErrorResponse>)> {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| unauthorized("missing Authorization header"))?;

    let token = auth
        .strip_prefix("Bearer ")
        .ok_or_else(|| unauthorized("Authorization header must use Bearer scheme"))?;

    Ok(token.to_string())
}

fn unauthorized(msg: &str) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: "unauthorized",
            message: msg.to_string(),
        }),
    )
}

fn internal_error() -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: "internal_error",
            message: "an unexpected error occurred".to_string(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::Request;
    use axum::routing::post;
    use std::sync::Arc;
    use tower::ServiceExt;

    use crate::config::CpConfig;
    use crate::crypto::encrypt::encrypt_private_key;
    use crate::crypto::keys::generate_keypair;

    fn make_state(pool: sqlx::PgPool) -> CpState {
        CpState::new(
            pool,
            Arc::new(CpConfig {
                database_url: String::new(),
                cp_issuer: "https://ferrox-cp".to_string(),
                cp_encryption_key: hex::encode(crate::crypto::encrypt::test_key()),
                admin_key: "secret".to_string(),
                port: 9090,
            }),
        )
        .unwrap()
    }

    /// Insert an active signing key into the pool with the test encryption key.
    async fn insert_signing_key(pool: &sqlx::PgPool) {
        let kp = generate_keypair().expect("keygen ok");
        let enc_key = crate::crypto::encrypt::test_key();
        let encrypted = encrypt_private_key(&kp.private_key_der, &enc_key);
        sqlx::query("INSERT INTO signing_keys (kid, private_key, public_key) VALUES ($1, $2, $3)")
            .bind(&kp.kid)
            .bind(&encrypted)
            .bind(&kp.public_key_der)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Insert an active client with a known raw key and return the raw key.
    /// `raw_key` must start with "sk-cp-" and have at least 8 chars after the prefix.
    async fn insert_client(pool: &sqlx::PgPool, name: &str, raw_key: &str) -> String {
        let key_body = raw_key
            .strip_prefix(API_KEY_PREFIX)
            .expect("key must start with sk-cp-");
        let prefix = &key_body[..8];
        let hash = bcrypt::hash(raw_key.as_bytes(), bcrypt::DEFAULT_COST).unwrap();
        ClientRepository::new(pool)
            .create(
                name,
                None,
                prefix,
                &hash,
                &["*".to_string()],
                100,
                10,
                900,
                None,
                None,
            )
            .await
            .unwrap();
        raw_key.to_string()
    }

    fn token_request(bearer: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/token")
            .header("Authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap()
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn valid_key_returns_jwt(pool: sqlx::PgPool) {
        insert_signing_key(&pool).await;
        let raw_key = format!("sk-cp-{}rest", "abcd1234");
        insert_client(&pool, "test-client", &raw_key).await;

        let app = Router::new()
            .route("/token", post(token_handler))
            .with_state(make_state(pool));

        let resp = app.oneshot(token_request(&raw_key)).await.unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 4096).await.unwrap())
                .unwrap();
        assert!(body["access_token"].is_string());
        assert_eq!(body["token_type"], "Bearer");
        assert!(body["expires_in"].as_i64().unwrap() > 0);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn wrong_key_returns_401(pool: sqlx::PgPool) {
        insert_signing_key(&pool).await;
        insert_client(&pool, "another-client", "sk-cp-abcd1234correct").await;

        let app = Router::new()
            .route("/token", post(token_handler))
            .with_state(make_state(pool));

        // Same prefix, different suffix — bcrypt check will fail.
        let resp = app
            .oneshot(token_request("sk-cp-abcd1234wrongsuffix"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn missing_auth_header_returns_401(pool: sqlx::PgPool) {
        let app = Router::new()
            .route("/token", post(token_handler))
            .with_state(make_state(pool));

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn wrong_key_format_returns_401(pool: sqlx::PgPool) {
        let app = Router::new()
            .route("/token", post(token_handler))
            .with_state(make_state(pool));

        // Key without sk-cp- prefix.
        let resp = app
            .oneshot(token_request("invalid-key-format"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn revoked_client_returns_401(pool: sqlx::PgPool) {
        insert_signing_key(&pool).await;
        let raw_key = "sk-cp-revk1234secret";
        insert_client(&pool, "revoked-client", raw_key).await;

        // Revoke the client.
        let repo = ClientRepository::new(&pool);
        let clients = repo.list(1, 0).await.unwrap();
        repo.revoke(clients[0].id).await.unwrap();

        let app = Router::new()
            .route("/token", post(token_handler))
            .with_state(make_state(pool));

        let resp = app.oneshot(token_request(raw_key)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn no_signing_key_returns_503(pool: sqlx::PgPool) {
        let raw_key = "sk-cp-nokey12secret";
        insert_client(&pool, "no-key-client", raw_key).await;
        // No signing key inserted.

        let app = Router::new()
            .route("/token", post(token_handler))
            .with_state(make_state(pool));

        let resp = app.oneshot(token_request(raw_key)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn successful_token_writes_audit_log(pool: sqlx::PgPool) {
        insert_signing_key(&pool).await;
        let raw_key = "sk-cp-audt1234secret";
        insert_client(&pool, "audit-client", raw_key).await;

        let app = Router::new()
            .route("/token", post(token_handler))
            .with_state(make_state(pool.clone()));

        let resp = app.oneshot(token_request(raw_key)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Verify audit entry was written.
        let audit_repo = AuditRepository::new(&pool);
        let entries = audit_repo
            .list(crate::db::audit_repo::AuditFilter {
                client_id: None,
                event: Some(AuditEvent::TokenIssued),
                since: None,
                limit: Some(10),
                offset: None,
            })
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event, AuditEvent::TokenIssued);
    }
}
