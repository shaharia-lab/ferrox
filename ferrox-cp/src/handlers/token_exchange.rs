//! Exchanges the JWT of a registered partner for a Ferrox token (RFC 8693).

use std::str::FromStr;

use axum::Json;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, Validation};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};
use utoipa::ToSchema;

use crate::crypto::jwt::Actor;
use crate::db::client_repo::ClientRepository;
use crate::db::error::RepoError;
use crate::db::federated_issuer_repo::FederatedIssuerRepository;
use crate::db::models::{Client, FederatedIssuer};
use crate::handlers::token::{Exchanged, IssueError, TokenResponse, can_get_tokens, issue_token};
use crate::state::CpState;

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const JWT_TYPE: &str = "urn:ietf:params:oauth:token-type:jwt";
pub(super) const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";

/// Parameters with a meaning that is not supported. Ignoring them would give the
/// caller something else than it asked for. Unknown ones are ignored, as RFC 6749
/// asks.
const UNSUPPORTED: [&str; 7] = [
    "actor_token",
    "actor_token_type",
    "audience",
    "resource",
    "scope",
    "client_secret",
    "client_assertion",
];

/// The decoded parameters of a form, in their order.
pub(super) type Form = Vec<(String, String)>;

/// The form of a token exchange.
// For the OpenAPI schema only; the form is read by `parameter`.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct TokenExchangeRequest {
    #[schema(example = "urn:ietf:params:oauth:grant-type:token-exchange")]
    grant_type: String,
    /// The partner's JWT.
    subject_token: String,
    #[schema(example = "urn:ietf:params:oauth:token-type:jwt")]
    subject_token_type: String,
    /// Only `urn:ietf:params:oauth:token-type:access_token`, the default.
    requested_token_type: Option<String>,
}

/// An error in the format of RFC 6749.
#[derive(Debug, Serialize, ToSchema)]
pub struct OAuthError {
    #[schema(example = "invalid_request")]
    pub error: &'static str,
    pub error_description: &'static str,
}

pub(super) type OAuthFailure = (StatusCode, Json<OAuthError>);

pub(super) fn failure(
    status: StatusCode,
    error: &'static str,
    error_description: &'static str,
) -> OAuthFailure {
    let error = OAuthError {
        error,
        error_description,
    };
    (status, Json(error))
}

fn invalid_request(description: &'static str) -> OAuthFailure {
    failure(StatusCode::BAD_REQUEST, "invalid_request", description)
}

fn internal_error() -> OAuthFailure {
    failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "An unexpected error occurred",
    )
}

/// Why a partner's token is refused. Only for the log: the caller always gets the
/// same answer, so that it can't find out which issuers and subjects exist.
#[derive(Debug, thiserror::Error)]
enum Refusal {
    #[error("not a JWT with an issuer")]
    Malformed,
    #[error("the token has a critical header, and none is supported")]
    CriticalHeader,
    #[error("no enabled partner has the issuer {0:?}")]
    UnknownIssuer(String),
    #[error("the partner has no key for this token, or its algorithm is not allowed")]
    NoKey,
    #[error("{0}")]
    Invalid(#[from] jsonwebtoken::errors::Error),
    #[error("the token has expired")]
    Expired,
    #[error("the subject {0:?} is not allowed")]
    Subject(String),
    #[error("the client {0:?} is not active")]
    InactiveClient(String),
    #[error(transparent)]
    Database(#[from] RepoError),
}

#[derive(Deserialize)]
struct PartnerClaims {
    sub: String,
    /// A number that can have a fraction (RFC 7519, section 2).
    exp: f64,
}

/// Issue a token for the client that is linked to the partner whose token is in
/// the `form`.
pub(super) async fn exchange(
    state: &CpState,
    headers: &HeaderMap,
    form: Form,
) -> Result<TokenResponse, OAuthFailure> {
    let subject_token = subject_token(headers, &form)?;
    let (client, exchanged) = verify(state, subject_token).await.map_err(|refusal| {
        if let Refusal::Database(e) = refusal {
            error!(error = %e, "database error during a token exchange");
            return internal_error();
        }
        warn!(reason = %refusal, "token exchange refused");
        invalid_request("The subject token was not accepted")
    })?;
    issue_token(state, &client, Some(exchanged))
        .await
        .map_err(|e| match e {
            IssueError::NoSigningKey => failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "No active signing key",
            ),
            IssueError::Internal => internal_error(),
        })
}

/// Check the parameters and return the partner's token.
fn subject_token<'a>(headers: &HeaderMap, form: &'a Form) -> Result<&'a str, OAuthFailure> {
    if parameter(form, "grant_type")? != Some(GRANT_TYPE) {
        return Err(failure(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "grant_type can only be client_credentials or urn:ietf:params:oauth:grant-type:token-exchange",
        ));
    }
    if headers.contains_key(AUTHORIZATION) {
        return Err(invalid_request(
            "A token exchange does not support an Authorization header",
        ));
    }
    for name in UNSUPPORTED {
        if parameter(form, name)?.is_some() {
            return Err(invalid_request(
                "A token exchange does not support actor_token, audience, resource, scope or client credentials",
            ));
        }
    }
    if parameter(form, "requested_token_type")?.is_some_and(|t| t != ACCESS_TOKEN_TYPE) {
        return Err(invalid_request(
            "requested_token_type can only be urn:ietf:params:oauth:token-type:access_token",
        ));
    }
    if parameter(form, "subject_token_type")? != Some(JWT_TYPE) {
        return Err(invalid_request(
            "subject_token_type must be urn:ietf:params:oauth:token-type:jwt",
        ));
    }
    parameter(form, "subject_token")?.ok_or(invalid_request("subject_token is missing"))
}

/// The value of a parameter. An empty one counts as missing, and a repeated one is
/// an error (RFC 6749, section 3.2).
fn parameter<'a>(form: &'a Form, name: &str) -> Result<Option<&'a str>, OAuthFailure> {
    let mut values = form.iter().filter(|(n, _)| n == name).map(|(_, v)| v);
    let value = values.next().filter(|v| !v.is_empty());
    if values.next().is_some() {
        return Err(invalid_request("A parameter is given more than once"));
    }
    Ok(value.map(String::as_str))
}

/// Verify a partner's token and find the client it stands for.
async fn verify(state: &CpState, token: &str) -> Result<(Client, Exchanged), Refusal> {
    let header = jsonwebtoken::decode_header(token).map_err(|_| Refusal::Malformed)?;
    if header.crit.is_some() {
        return Err(Refusal::CriticalHeader);
    }
    let issuer = unverified_issuer(token).ok_or(Refusal::Malformed)?;
    let partner = FederatedIssuerRepository::new(&state.db)
        .find_enabled(&issuer)
        .await?
        .ok_or_else(|| Refusal::UnknownIssuer(issuer.chars().take(200).collect()))?;

    let allowed: Vec<Algorithm> = partner
        .algorithms
        .iter()
        .filter_map(|name| Algorithm::from_str(name).ok())
        .collect();
    let (key, algorithm) = state
        .partner_keys
        .decoding_key(&partner.jwks_uri, Some(&allowed), &header)
        .await
        .ok_or(Refusal::NoKey)?;
    let claims =
        jsonwebtoken::decode::<PartnerClaims>(token, &key, &validation(&partner, algorithm))?
            .claims;

    // The library allows a clock difference here too, but the new token must not
    // outlive this one.
    let expires_at = claims.exp as i64;
    if expires_at <= chrono::Utc::now().timestamp() {
        return Err(Refusal::Expired);
    }
    if !subject_allowed(&partner.allowed_subjects, &claims.sub) {
        return Err(Refusal::Subject(claims.sub));
    }
    let client = ClientRepository::new(&state.db)
        .find_by_id(partner.client_id)
        .await?
        .filter(can_get_tokens)
        .ok_or_else(|| Refusal::InactiveClient(partner.client_id.to_string()))?;
    let act = Actor {
        iss: partner.issuer,
        sub: claims.sub,
    };
    Ok((client, Exchanged { act, expires_at }))
}

/// What the library checks besides the signature. It allows a clock difference of
/// one minute.
fn validation(partner: &FederatedIssuer, algorithm: Algorithm) -> Validation {
    let mut validation = Validation::new(algorithm);
    validation.set_issuer(&[&partner.issuer]);
    validation.set_audience(&[&partner.audience]);
    validation.validate_nbf = true;
    // Without this, a token without an `aud` passes.
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    validation
}

/// Read the `iss` claim before the signature is verified, to find out which
/// partner's keys to verify it with.
fn unverified_issuer(token: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Issuer {
        iss: String,
    }
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    serde_json::from_slice::<Issuer>(&payload)
        .ok()
        .map(|claims| claims.iss)
}

/// Whether a subject is in the list, which has exact values and prefixes that end
/// in `*`.
fn subject_allowed(allowed: &[String], subject: &str) -> bool {
    allowed.iter().any(|entry| match entry.strip_suffix('*') {
        Some(prefix) => subject.starts_with(prefix),
        None => entry == subject,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use chrono::Utc;
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::config::CpConfig;
    use crate::crypto::encrypt::test_key;
    use crate::crypto::jwks::public_key_to_jwk;
    use crate::crypto::keys::{GeneratedKeypair, generate_keypair};
    use crate::db::federated_issuer_repo::FederatedIssuerFields;

    const ISSUER: &str = "https://partner.example.com";
    const JWKS_URI: &str = "https://partner.example.com/jwks.json";

    /// The real router over a test database, with a client and its partner.
    struct Cp {
        state: CpState,
        /// Of the partner.
        keys: GeneratedKeypair,
        client_id: Uuid,
        partner_id: Uuid,
    }

    impl Cp {
        async fn new(pool: sqlx::PgPool) -> Self {
            let config = CpConfig {
                database_url: String::new(),
                cp_issuer: "https://ferrox-cp".to_string(),
                cp_encryption_key: hex::encode(test_key()),
                admin_key: "secret".to_string(),
                port: 9090,
            };
            let state = CpState::new(pool, Arc::new(config)).unwrap();
            crate::seed_signing_key(&state.db, &test_key())
                .await
                .unwrap();

            let keys = generate_keypair().unwrap();
            let jwk = public_key_to_jwk("partner-key", &keys.public_key_der).unwrap();
            let jwks = serde_json::from_value(json!({"keys": [jwk]})).unwrap();
            state.partner_keys.seed(JWKS_URI, jwks);

            let models = ["fast".to_string()];
            let client_id = ClientRepository::new(&state.db)
                .create("team", None, "pfx", "hash", &models, 10, 5, 900, None, None)
                .await
                .unwrap()
                .id;
            let fields = FederatedIssuerFields {
                name: Some("Partner".to_string()),
                issuer: Some(ISSUER.to_string()),
                jwks_uri: Some(JWKS_URI.to_string()),
                audience: Some("ferrox".to_string()),
                algorithms: Some(vec!["RS256".to_string()]),
                allowed_subjects: Some(vec!["service-a".to_string(), "team:x:*".to_string()]),
                client_id: Some(client_id),
                enabled: Some(true),
            };
            let partner_id = FederatedIssuerRepository::new(&state.db)
                .create(&fields)
                .await
                .unwrap()
                .id;
            Self {
                state,
                keys,
                client_id,
                partner_id,
            }
        }

        async fn update_partner(&self, fields: FederatedIssuerFields) {
            FederatedIssuerRepository::new(&self.state.db)
                .update(self.partner_id, &fields)
                .await
                .unwrap();
        }

        fn sign(&self, claims: &Value) -> String {
            sign(&self.keys, &header(), claims)
        }

        async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
            let app = crate::build_router(self.state.clone());
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.headers()["cache-control"], "no-store");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        }

        async fn exchange(&self, token: &str) -> (StatusCode, Value) {
            self.send(request(&parameters(token))).await
        }

        /// The events of issued tokens.
        async fn issued(&self) -> Vec<(Option<Uuid>, Value)> {
            sqlx::query_as(
                "SELECT client_id, metadata FROM audit_log WHERE event = 'token_issued' ORDER BY id",
            )
            .fetch_all(&self.state.db)
            .await
            .unwrap()
        }

        async fn assert_refused(&self, token: &str, case: &str) {
            let (status, body) = self.exchange(token).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {body}");
            let same_for_all = json!({
                "error": "invalid_request",
                "error_description": "The subject token was not accepted",
            });
            assert_eq!(body, same_for_all, "{case}");
            assert!(self.issued().await.is_empty(), "{case}");
        }
    }

    fn header() -> Header {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("partner-key".to_string());
        header
    }

    fn sign(keys: &GeneratedKeypair, header: &Header, claims: &Value) -> String {
        let key = EncodingKey::from_rsa_der(&keys.private_key_der);
        jsonwebtoken::encode(header, claims, &key).unwrap()
    }

    /// The claims of a valid partner token, with those in `changes` replaced, or
    /// removed if they are null.
    fn claims(changes: Value) -> Value {
        let mut claims = json!({
            "iss": ISSUER,
            "aud": "ferrox",
            "sub": "service-a",
            "exp": Utc::now().timestamp() + 300,
        });
        let object = claims.as_object_mut().unwrap();
        object.extend(changes.as_object().unwrap().clone());
        object.retain(|_, value| !value.is_null());
        claims
    }

    fn parameters(token: &str) -> Vec<(&str, &str)> {
        vec![
            ("grant_type", GRANT_TYPE),
            ("subject_token", token),
            ("subject_token_type", JWT_TYPE),
        ]
    }

    fn request(parameters: &[(&str, &str)]) -> Request<Body> {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(parameters)
            .finish();
        Request::builder()
            .method("POST")
            .uri("/token")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap()
    }

    /// The claims of a token, without a check of its signature.
    fn payload(token: &str) -> Value {
        let payload = token.split('.').nth(1).unwrap();
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_partner_token_gives_a_token_of_the_linked_client(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let partner = claims(json!({"aud": ["other", "ferrox"], "nbf": Utc::now().timestamp()}));
        let (status, body) = cp.exchange(&cp.sign(&partner)).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["issued_token_type"], ACCESS_TOKEN_TYPE);
        assert_eq!(body["token_type"], "Bearer");
        let token = payload(body["access_token"].as_str().unwrap());
        assert_eq!(token["iss"], "https://ferrox-cp");
        assert_eq!(token["sub"], "team");
        assert_eq!(token["act"], json!({"iss": ISSUER, "sub": "service-a"}));
        assert_eq!(
            token["ferrox"],
            json!({
                "tenant_id": "team",
                "client_id": cp.client_id,
                "allowed_models": ["fast"],
                "rate_limit": {"requests_per_minute": 10, "burst": 5},
            })
        );
        let audit = json!({
            "jti": token["jti"],
            "exp": token["exp"],
            "issuer": ISSUER,
            "subject": "service-a",
        });
        assert_eq!(cp.issued().await, [(Some(cp.client_id), audit)]);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn the_new_token_expires_with_the_earlier_of_both(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let now = Utc::now().timestamp();
        // The client's tokens last 900 seconds.
        for (partner_exp, latest) in [
            (json!(now + 300), now + 300),
            (json!(now as f64 + 300.9), now + 300),
            (json!(now + 90_000), now + 960),
        ] {
            let token = cp.sign(&claims(json!({"exp": partner_exp})));
            let (status, body) = cp.exchange(&token).await;
            assert_eq!(status, StatusCode::OK, "{partner_exp}: {body}");
            let exp = payload(body["access_token"].as_str().unwrap())["exp"]
                .as_i64()
                .unwrap();
            assert!((latest - 60..=latest).contains(&exp), "{partner_exp}");
            assert!(exp as f64 <= partner_exp.as_f64().unwrap());
        }
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn tokens_with_wrong_claims_are_refused(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let now = Utc::now().timestamp();
        for changes in [
            json!({"iss": "https://unknown.example.com"}),
            json!({"iss": null}),
            json!({"aud": "other"}),
            json!({"aud": []}),
            json!({"aud": null}),
            json!({"exp": now - 3600}),
            // Within the clock difference that the library allows.
            json!({"exp": now - 5}),
            json!({"exp": null}),
            json!({"exp": "tomorrow"}),
            json!({"nbf": now + 3600}),
            json!({"nbf": "tomorrow"}),
            json!({"sub": "service-b"}),
            json!({"sub": "service-a2"}),
            json!({"sub": "team:x"}),
            json!({"sub": null}),
        ] {
            let token = cp.sign(&claims(changes.clone()));
            cp.assert_refused(&token, &changes.to_string()).await;
        }
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn tokens_with_a_wrong_signature_are_refused(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let claims = claims(json!({}));

        let other_keys = generate_keypair().unwrap();
        let forged = sign(&other_keys, &header(), &claims);
        cp.assert_refused(&forged, "another key").await;

        let mut hs256 = header();
        hs256.alg = Algorithm::HS256;
        let public_key = EncodingKey::from_secret(&cp.keys.public_key_der);
        let forged = jsonwebtoken::encode(&hs256, &claims, &public_key).unwrap();
        cp.assert_refused(&forged, "the public key as a secret")
            .await;

        let valid = cp.sign(&claims);
        let (unsigned, _) = valid.rsplit_once('.').unwrap();
        cp.assert_refused(&format!("{unsigned}."), "no signature")
            .await;

        let mut critical = header();
        critical.crit = Some(vec!["b64".to_string()]);
        let token = sign(&cp.keys, &critical, &claims);
        cp.assert_refused(&token, "a critical header").await;

        cp.assert_refused("not-a-jwt", "not a JWT").await;
        cp.assert_refused("a.b.c", "not base64").await;

        cp.update_partner(FederatedIssuerFields {
            algorithms: Some(vec!["ES256".to_string()]),
            ..Default::default()
        })
        .await;
        cp.assert_refused(&valid, "an algorithm that is not allowed")
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_disabled_partner_or_revoked_client_gets_no_token(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let token = cp.sign(&claims(json!({})));
        let enabled = |enabled| FederatedIssuerFields {
            enabled: Some(enabled),
            ..Default::default()
        };
        cp.update_partner(enabled(false)).await;
        cp.assert_refused(&token, "disabled").await;

        cp.update_partner(enabled(true)).await;
        let clients = ClientRepository::new(&cp.state.db);
        clients.revoke(cp.client_id).await.unwrap();
        cp.assert_refused(&token, "revoked").await;

        clients.reactivate(cp.client_id).await.unwrap();
        assert_eq!(cp.exchange(&token).await.0, StatusCode::OK);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn wrong_parameters_are_refused(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let token = cp.sign(&claims(json!({})));
        let valid = parameters(&token);
        let with = |name, value| [valid.clone(), vec![(name, value)]].concat();
        let without = |name| {
            let mut rest = valid.clone();
            rest.retain(|(n, _)| *n != name);
            rest
        };
        let replaced = |name, value| [without(name), vec![(name, value)]].concat();
        for (parameters, error, description) in [
            (
                replaced("grant_type", "password"),
                "unsupported_grant_type",
                "grant_type can only",
            ),
            (
                with("grant_type", "client_credentials"),
                "invalid_request",
                "more than once",
            ),
            (
                without("subject_token"),
                "invalid_request",
                "subject_token is missing",
            ),
            (
                replaced("subject_token", ""),
                "invalid_request",
                "subject_token is missing",
            ),
            (
                without("subject_token_type"),
                "invalid_request",
                "subject_token_type must",
            ),
            (
                replaced("subject_token_type", ACCESS_TOKEN_TYPE),
                "invalid_request",
                "subject_token_type must",
            ),
            (
                with("requested_token_type", JWT_TYPE),
                "invalid_request",
                "requested_token_type can",
            ),
            (
                with("subject_token", "x"),
                "invalid_request",
                "more than once",
            ),
            (
                with("actor_token", "x"),
                "invalid_request",
                "does not support actor_token",
            ),
            (
                with("scope", "x"),
                "invalid_request",
                "does not support actor_token",
            ),
        ] {
            let (status, body) = cp.send(request(&parameters)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{description}");
            assert_eq!(body["error"], error);
            let text = body["error_description"].as_str().unwrap();
            assert!(text.contains(description), "{text}");
        }

        let mut authorized = request(&valid);
        let key = "Bearer sk-cp-abcd1234".parse().unwrap();
        authorized.headers_mut().insert(AUTHORIZATION, key);
        assert_eq!(cp.send(authorized).await.0, StatusCode::BAD_REQUEST);

        let large = "x".repeat(70_000);
        let (status, _) = cp.send(request(&with("other", &large))).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(cp.issued().await.is_empty());

        // The default, an empty value and an unknown parameter are fine.
        for (name, value) in [
            ("requested_token_type", ACCESS_TOKEN_TYPE),
            ("scope", ""),
            ("other", "x"),
        ] {
            assert_eq!(cp.send(request(&with(name, value))).await.0, StatusCode::OK);
        }
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn other_requests_use_the_client_key(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let key = "sk-cp-abcd1234secret";
        let hash = bcrypt::hash(key, 4).unwrap();
        let models = ["*".to_string()];
        ClientRepository::new(&cp.state.db)
            .create("c", None, "abcd1234", &hash, &models, 1, 1, 60, None, None)
            .await
            .unwrap();

        for form in [
            vec![],
            vec![("other", "x")],
            vec![("grant_type", "")],
            vec![("grant_type", "client_credentials"), ("scope", "x")],
        ] {
            let mut request = request(&form);
            assert_eq!(
                cp.send(self::request(&form)).await.0,
                StatusCode::UNAUTHORIZED
            );
            let value = format!("Bearer {key}").parse().unwrap();
            request.headers_mut().insert(AUTHORIZATION, value);
            let (status, body) = cp.send(request).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(body.get("issued_token_type").is_none());
            assert!(
                payload(body["access_token"].as_str().unwrap())
                    .get("act")
                    .is_none()
            );
        }
    }

    #[test]
    fn a_star_allows_a_prefix() {
        for (entry, subject, allowed) in [
            ("a", "a", true),
            ("a", "ab", false),
            ("a:*", "a:b", true),
            ("a:*", "a", false),
            ("*", "anyone", true),
        ] {
            assert_eq!(
                subject_allowed(&[entry.to_string()], subject),
                allowed,
                "{entry} {subject}"
            );
        }
    }
}
