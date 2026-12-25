use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use tracing::{error, info};
use utoipa::ToSchema;
use uuid::Uuid;

use super::clients::{MAX_LIMIT, PaginationParams, api_error};
use crate::db::error::RepoError;
use crate::db::federated_issuer_repo::{FederatedIssuerFields, FederatedIssuerRepository};
use crate::db::models::FederatedIssuer;
use crate::state::CpState;

/// The asymmetric algorithms. With a shared-secret one, such as `HS256`, a public
/// key would be enough to sign a token.
const ALGORITHMS: [&str; 9] = [
    "RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "EdDSA",
];

type ApiResult<T> = Result<T, (StatusCode, Json<serde_json::Value>)>;

// ── Request types ────────────────────────────────────────────────────────────

/// Unknown fields are refused in both requests: a misspelled `enabled` would
/// otherwise leave a partner enabled without an error.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateFederatedIssuerRequest {
    /// Unique label for people.
    #[schema(min_length = 1)]
    pub name: String,
    /// The `iss` of the partner's tokens, matched exactly. Unique.
    #[schema(min_length = 1, example = "https://partner.example.com")]
    pub issuer: String,
    /// Where the partner publishes its public keys. Must be `https`, except for
    /// localhost.
    #[schema(example = "https://partner.example.com/.well-known/jwks.json")]
    pub jwks_uri: String,
    /// The `aud` that the partner's tokens must have.
    #[schema(min_length = 1)]
    pub audience: String,
    /// Accepted signature algorithms: `RS256`, `RS384`, `RS512`, `PS256`, `PS384`,
    /// `PS512`, `ES256`, `ES384` or `EdDSA`.
    #[schema(min_items = 1)]
    pub algorithms: Vec<String>,
    /// The `sub` values that may exchange a token: exact values, or a prefix that
    /// ends in `*`. `*` alone allows every subject of the issuer.
    #[schema(min_items = 1)]
    pub allowed_subjects: Vec<String>,
    /// The client whose limits and budget apply.
    pub client_id: Uuid,
    /// Whether tokens can be exchanged.
    #[serde(default = "enabled")]
    #[schema(default = true)]
    pub enabled: bool,
}

fn enabled() -> bool {
    true
}

/// Fields that are missing or `null` stay as they are.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateFederatedIssuerRequest {
    #[schema(min_length = 1)]
    pub name: Option<String>,
    #[schema(min_length = 1)]
    pub issuer: Option<String>,
    pub jwks_uri: Option<String>,
    #[schema(min_length = 1)]
    pub audience: Option<String>,
    #[schema(min_items = 1)]
    pub algorithms: Option<Vec<String>>,
    /// Replaces the whole list.
    #[schema(min_items = 1)]
    pub allowed_subjects: Option<Vec<String>>,
    pub client_id: Option<Uuid>,
    pub enabled: Option<bool>,
}

impl From<CreateFederatedIssuerRequest> for FederatedIssuerFields {
    fn from(req: CreateFederatedIssuerRequest) -> Self {
        Self {
            name: Some(req.name),
            issuer: Some(req.issuer),
            jwks_uri: Some(req.jwks_uri),
            audience: Some(req.audience),
            algorithms: Some(req.algorithms),
            allowed_subjects: Some(req.allowed_subjects),
            client_id: Some(req.client_id),
            enabled: Some(req.enabled),
        }
    }
}

impl From<UpdateFederatedIssuerRequest> for FederatedIssuerFields {
    fn from(req: UpdateFederatedIssuerRequest) -> Self {
        Self {
            name: req.name,
            issuer: req.issuer,
            jwks_uri: req.jwks_uri,
            audience: req.audience,
            algorithms: req.algorithms,
            allowed_subjects: req.allowed_subjects,
            client_id: req.client_id,
            enabled: req.enabled,
        }
    }
}

// ── Validation ───────────────────────────────────────────────────────────────

/// Check the fields that are set.
fn validate(fields: &FederatedIssuerFields, own_issuer: &str) -> Result<(), String> {
    for (field, value) in [
        ("name", &fields.name),
        ("issuer", &fields.issuer),
        ("jwks_uri", &fields.jwks_uri),
        ("audience", &fields.audience),
    ] {
        if let Some(value) = value {
            validate_text(field, value)?;
        }
    }
    if fields.issuer.as_deref() == Some(own_issuer) {
        return Err("issuer must not be the control plane's own issuer".to_string());
    }
    if let Some(uri) = &fields.jwks_uri {
        validate_jwks_uri(uri)?;
    }
    if let Some(algorithms) = &fields.algorithms {
        validate_algorithms(algorithms)?;
    }
    if let Some(subjects) = &fields.allowed_subjects {
        validate_subjects(subjects)?;
    }
    Ok(())
}

/// These values are compared exactly, so a stray space would never match.
fn validate_text(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.trim() != value {
        return Err(format!(
            "{field} must not be empty, or start or end with a space"
        ));
    }
    Ok(())
}

fn validate_jwks_uri(uri: &str) -> Result<(), String> {
    let url = url::Url::parse(uri).map_err(|_| "jwks_uri must be a full URL".to_string())?;
    let local = match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => {}
        "http" if local => {}
        _ => return Err("jwks_uri must be https, except for localhost".to_string()),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("jwks_uri must not contain a user name or password".to_string());
    }
    Ok(())
}

fn validate_algorithms(algorithms: &[String]) -> Result<(), String> {
    if algorithms.is_empty() {
        return Err("algorithms must contain at least one entry".to_string());
    }
    if algorithms.iter().any(|a| !ALGORITHMS.contains(&a.as_str())) {
        return Err(format!(
            "algorithms can only contain {}",
            ALGORITHMS.join(", ")
        ));
    }
    Ok(())
}

fn validate_subjects(subjects: &[String]) -> Result<(), String> {
    if subjects.is_empty() {
        return Err(
            "allowed_subjects must contain at least one entry; use \"*\" to allow every subject"
                .to_string(),
        );
    }
    for subject in subjects {
        validate_text("an entry in allowed_subjects", subject)?;
        // Elsewhere, a star would look like a wildcard but not be one.
        if subject.find('*').is_some_and(|i| i != subject.len() - 1) {
            return Err("an entry in allowed_subjects can have a * only at its end".to_string());
        }
    }
    Ok(())
}

fn validated(
    fields: impl Into<FederatedIssuerFields>,
    state: &CpState,
) -> ApiResult<FederatedIssuerFields> {
    let fields = fields.into();
    validate(&fields, &state.config.cp_issuer)
        .map_err(|msg| api_error(StatusCode::UNPROCESSABLE_ENTITY, &msg))?;
    Ok(fields)
}

fn repo_error(e: RepoError) -> (StatusCode, Json<serde_json::Value>) {
    match e {
        RepoError::NotFound(_) => api_error(StatusCode::NOT_FOUND, "federated issuer not found"),
        RepoError::Conflict(msg) => api_error(StatusCode::CONFLICT, &msg),
        RepoError::UnknownClient(msg) => api_error(StatusCode::UNPROCESSABLE_ENTITY, &msg),
        RepoError::Database(e) => {
            error!(error = %e, "db error on federated issuers");
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

// ── Handlers ─────────────────────────────────────────────────────────────────

/// `POST /api/federated-issuers`
///
/// Register a partner whose tokens can be exchanged for a Ferrox token.
#[utoipa::path(
    post,
    path = "/api/federated-issuers",
    tag = "Federated issuers",
    security(("admin_auth" = [])),
    request_body = CreateFederatedIssuerRequest,
    responses(
        (status = 201, description = "Partner registered", body = FederatedIssuer),
        (status = 400, description = "Malformed JSON body", body = String, content_type = "text/plain"),
        (status = 401, description = "Missing or invalid admin key", body = ApiError),
        (status = 409, description = "The name or issuer is already registered", body = ApiError),
        (status = 415, description = "Missing or non-JSON `Content-Type`", body = String, content_type = "text/plain"),
        (status = 422, description = "Request failed validation or the client does not exist (JSON), or the body has a missing, unknown or wrongly typed field (plain text)", content(("application/json" = ApiError), ("text/plain" = String))),
        (status = 500, description = "Database failure", body = ApiError),
    )
)]
pub async fn create_federated_issuer(
    State(state): State<CpState>,
    Json(req): Json<CreateFederatedIssuerRequest>,
) -> ApiResult<(StatusCode, Json<FederatedIssuer>)> {
    let fields = validated(req, &state)?;
    let issuer = FederatedIssuerRepository::new(&state.db)
        .create(&fields)
        .await
        .map_err(repo_error)?;
    info!(id = %issuer.id, issuer = %issuer.issuer, "federated issuer created");
    Ok((StatusCode::CREATED, Json(issuer)))
}

/// `GET /api/federated-issuers`
///
/// List the registered partners by name.
#[utoipa::path(
    get,
    path = "/api/federated-issuers",
    tag = "Federated issuers",
    security(("admin_auth" = [])),
    params(PaginationParams),
    responses(
        (status = 200, description = "Registered partners", body = Vec<FederatedIssuer>),
        (status = 400, description = "Malformed query string", body = String, content_type = "text/plain"),
        (status = 401, description = "Missing or invalid admin key", body = ApiError),
        (status = 500, description = "Database failure", body = ApiError),
    )
)]
pub async fn list_federated_issuers(
    State(state): State<CpState>,
    Query(params): Query<PaginationParams>,
) -> ApiResult<Json<Vec<FederatedIssuer>>> {
    FederatedIssuerRepository::new(&state.db)
        .list(params.limit.min(MAX_LIMIT), params.offset)
        .await
        .map(Json)
        .map_err(repo_error)
}

/// `GET /api/federated-issuers/:id`
///
/// Get one partner.
#[utoipa::path(
    get,
    path = "/api/federated-issuers/{id}",
    tag = "Federated issuers",
    security(("admin_auth" = [])),
    params(("id" = Uuid, Path, description = "Federated issuer id")),
    responses(
        (status = 200, description = "The partner", body = FederatedIssuer),
        (status = 400, description = "Malformed id", body = String, content_type = "text/plain"),
        (status = 401, description = "Missing or invalid admin key", body = ApiError),
        (status = 404, description = "Partner not found", body = ApiError),
        (status = 500, description = "Database failure", body = ApiError),
    )
)]
pub async fn get_federated_issuer(
    State(state): State<CpState>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<FederatedIssuer>> {
    let found = FederatedIssuerRepository::new(&state.db)
        .find_by_id(id)
        .await
        .map_err(repo_error)?;
    found
        .map(Json)
        .ok_or_else(|| repo_error(RepoError::NotFound(String::new())))
}

/// `PATCH /api/federated-issuers/:id`
///
/// Change a partner, or enable or disable it. Tokens that were already issued stay
/// valid until they expire.
#[utoipa::path(
    patch,
    path = "/api/federated-issuers/{id}",
    tag = "Federated issuers",
    security(("admin_auth" = [])),
    params(("id" = Uuid, Path, description = "Federated issuer id")),
    request_body = UpdateFederatedIssuerRequest,
    responses(
        (status = 200, description = "The updated partner", body = FederatedIssuer),
        (status = 400, description = "Malformed id or JSON body", body = String, content_type = "text/plain"),
        (status = 401, description = "Missing or invalid admin key", body = ApiError),
        (status = 404, description = "Partner not found", body = ApiError),
        (status = 409, description = "The name or issuer is already registered", body = ApiError),
        (status = 415, description = "Missing or non-JSON `Content-Type`", body = String, content_type = "text/plain"),
        (status = 422, description = "Request failed validation or the client does not exist (JSON), or the body has an unknown or wrongly typed field (plain text)", content(("application/json" = ApiError), ("text/plain" = String))),
        (status = 500, description = "Database failure", body = ApiError),
    )
)]
pub async fn update_federated_issuer(
    State(state): State<CpState>,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateFederatedIssuerRequest>,
) -> ApiResult<Json<FederatedIssuer>> {
    let fields = validated(req, &state)?;
    let issuer = FederatedIssuerRepository::new(&state.db)
        .update(id, &fields)
        .await
        .map_err(repo_error)?;
    info!(id = %id, enabled = issuer.enabled, "federated issuer updated");
    Ok(Json(issuer))
}

/// `DELETE /api/federated-issuers/:id`
///
/// Delete a partner. Its client is not changed, and tokens that were already issued
/// stay valid until they expire.
#[utoipa::path(
    delete,
    path = "/api/federated-issuers/{id}",
    tag = "Federated issuers",
    security(("admin_auth" = [])),
    params(("id" = Uuid, Path, description = "Federated issuer id")),
    responses(
        (status = 204, description = "Partner deleted"),
        (status = 400, description = "Malformed id", body = String, content_type = "text/plain"),
        (status = 401, description = "Missing or invalid admin key", body = ApiError),
        (status = 404, description = "Partner not found", body = ApiError),
        (status = 500, description = "Database failure", body = ApiError),
    )
)]
pub async fn delete_federated_issuer(
    State(state): State<CpState>,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let issuer = FederatedIssuerRepository::new(&state.db)
        .delete(id)
        .await
        .map_err(repo_error)?;
    info!(id = %id, issuer = %issuer.issuer, "federated issuer deleted");
    Ok(StatusCode::NO_CONTENT)
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::config::CpConfig;
    use crate::db::client_repo::ClientRepository;

    const ADMIN_KEY: &str = "test-admin-key-for-federated-issuers";
    const PATH: &str = "/api/federated-issuers";

    /// The real router over a test database, with one client.
    struct Cp {
        app: axum::Router,
        pool: sqlx::PgPool,
        client_id: Uuid,
    }

    impl Cp {
        async fn new(pool: sqlx::PgPool) -> Self {
            let state = CpState {
                db: pool.clone(),
                config: Arc::new(CpConfig {
                    database_url: String::new(),
                    cp_issuer: "https://ferrox-cp".to_string(),
                    cp_encryption_key: "0".repeat(64),
                    admin_key: ADMIN_KEY.to_string(),
                    port: 9090,
                }),
            };
            let models = ["*".to_string()];
            let client_id = ClientRepository::new(&pool)
                .create("c", None, "pfx", "hash", &models, 10, 5, 900, None, None)
                .await
                .unwrap()
                .id;
            Self {
                app: crate::build_router(state),
                pool,
                client_id,
            }
        }

        async fn send(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("Authorization", format!("Bearer {ADMIN_KEY}"))
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = self.app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let text = || Value::String(String::from_utf8_lossy(&body).into_owned());
            (
                status,
                serde_json::from_slice(&body).unwrap_or_else(|_| text()),
            )
        }

        /// A valid request to create a partner.
        fn partner(&self) -> Value {
            json!({
                "name": "Partner",
                "issuer": "https://partner.example.com",
                "jwks_uri": "https://partner.example.com/jwks.json",
                "audience": "ferrox",
                "algorithms": ["RS256", "ES256"],
                "allowed_subjects": ["service-a", "team:ferrox:*"],
                "client_id": self.client_id,
            })
        }

        async fn create(&self) -> Value {
            let (status, body) = self.send("POST", PATH, self.partner()).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            body
        }

        async fn events(&self) -> Vec<(String, Option<Uuid>, Value)> {
            sqlx::query_as("SELECT event, client_id, metadata FROM audit_log ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .unwrap()
        }
    }

    /// `base` with the fields of `changes` replaced.
    fn with(mut base: Value, changes: Value) -> Value {
        let changes = changes.as_object().unwrap().clone();
        base.as_object_mut().unwrap().extend(changes);
        base
    }

    fn time(value: &Value) -> chrono::DateTime<chrono::Utc> {
        value.as_str().unwrap().parse().unwrap()
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_partner_is_created_listed_and_read(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let created = cp.create().await;
        for (field, value) in cp.partner().as_object().unwrap() {
            assert_eq!(&created[field], value, "{field}");
        }
        assert_eq!(created["enabled"], true, "the default");

        let other = json!({"name": "Another", "issuer": "https://b.example.com", "enabled": false});
        let (_, other) = cp.send("POST", PATH, with(cp.partner(), other)).await;
        assert_eq!(other["enabled"], false);

        let (status, list) = cp.send("GET", PATH, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list, json!([other, created]), "sorted by name");
        let page = format!("{PATH}?limit=1&offset=1");
        assert_eq!(cp.send("GET", &page, Value::Null).await.1, json!([created]));

        let path = format!("{PATH}/{}", created["id"].as_str().unwrap());
        assert_eq!(
            cp.send("GET", &path, Value::Null).await,
            (StatusCode::OK, created)
        );
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn an_update_changes_only_the_given_fields(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let created = cp.create().await;
        let path = format!("{PATH}/{}", created["id"].as_str().unwrap());

        let mut expected = created;
        for change in [
            json!({"enabled": false}),
            json!({"enabled": true}),
            json!({"allowed_subjects": ["*"], "algorithms": ["EdDSA"]}),
            json!({"name": "New", "issuer": "https://new.example.com"}),
            json!({"jwks_uri": "http://localhost:8080/jwks", "audience": "new"}),
            json!({"name": null}),
        ] {
            let (status, mut body) = cp.send("PATCH", &path, change.clone()).await;
            assert_eq!(status, StatusCode::OK, "{change}: {body}");
            // `null` leaves a field as it is.
            if change != json!({"name": null}) {
                expected = with(expected, change.clone());
            }
            assert!(time(&body["updated_at"]) > time(&expected["updated_at"]));
            body["updated_at"] = expected["updated_at"].clone();
            assert_eq!(body, expected, "{change}");
        }
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn deleting_a_partner_leaves_its_client(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let path = format!("{PATH}/{}", cp.create().await["id"].as_str().unwrap());
        let client = format!("/api/clients/{}", cp.client_id);
        let before = cp.send("GET", &client, Value::Null).await;

        let (status, _) = cp.send("DELETE", &path, Value::Null).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(cp.send("GET", &client, Value::Null).await, before);
        for method in ["GET", "PATCH", "DELETE"] {
            let (status, body) = cp.send(method, &path, json!({})).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
            assert_eq!(body["message"], "federated issuer not found");
        }
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn every_change_is_in_the_audit_log(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let created = cp.create().await;
        let path = format!("{PATH}/{}", created["id"].as_str().unwrap());
        let (_, updated) = cp.send("PATCH", &path, json!({"enabled": false})).await;
        cp.send("DELETE", &path, Value::Null).await;
        // None of these changes anything.
        cp.send("DELETE", &path, Value::Null).await;
        cp.send("POST", PATH, with(cp.partner(), json!({"algorithms": []})))
            .await;

        let client = Some(cp.client_id);
        assert_eq!(
            cp.events().await,
            [
                ("federated_issuer_created".to_string(), client, created),
                (
                    "federated_issuer_updated".to_string(),
                    client,
                    updated.clone()
                ),
                ("federated_issuer_deleted".to_string(), client, updated),
            ]
        );
        let (_, found) = cp
            .send(
                "GET",
                "/api/audit?event=federated_issuer_updated",
                Value::Null,
            )
            .await;
        assert_eq!(found.as_array().unwrap().len(), 1);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn invalid_requests_are_refused_with_the_reason(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        let path = format!("{PATH}/{}", cp.create().await["id"].as_str().unwrap());
        let second = json!({"name": "Second", "issuer": "https://second.example.com"});
        for (change, reason) in [
            (json!({"name": " "}), "name must not be empty"),
            (json!({"audience": "ferrox "}), "audience must not"),
            (
                json!({"issuer": "https://ferrox-cp"}),
                "control plane's own issuer",
            ),
            (json!({"jwks_uri": "partner/jwks"}), "full URL"),
            (
                json!({"jwks_uri": "http://partner.example.com/jwks"}),
                "must be https",
            ),
            (
                json!({"jwks_uri": "http://localhost.example.com/"}),
                "must be https",
            ),
            (json!({"jwks_uri": "file:///etc/keys"}), "must be https"),
            (
                json!({"jwks_uri": "https://u:p@example.com/"}),
                "user name or password",
            ),
            (json!({"algorithms": []}), "at least one entry"),
            (
                json!({"algorithms": ["RS256", "HS256"]}),
                "can only contain RS256",
            ),
            (json!({"algorithms": ["none"]}), "can only contain RS256"),
            (json!({"allowed_subjects": []}), "use \"*\""),
            (json!({"allowed_subjects": [""]}), "must not be empty"),
            (json!({"allowed_subjects": ["a*b"]}), "only at its end"),
            (json!({"allowed_subjects": ["**"]}), "only at its end"),
            (json!({"client_id": Uuid::new_v4()}), "belong to a client"),
            (json!({"enable": false}), "unknown field"),
        ] {
            let create = with(with(cp.partner(), second.clone()), change.clone());
            for (method, path, body) in [("POST", PATH, create), ("PATCH", &path, change.clone())] {
                let (status, body) = cp.send(method, path, body).await;
                assert_eq!(
                    status,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{method} {change}"
                );
                let text = body["message"].as_str().or(body.as_str()).unwrap();
                assert!(text.contains(reason), "{method} {change}: {text}");
            }
        }
        assert_eq!(cp.events().await.len(), 1, "nothing was changed");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn names_and_issuers_are_unique(pool: sqlx::PgPool) {
        let cp = Cp::new(pool).await;
        cp.create().await;
        let second = json!({"name": "Second", "issuer": "https://second.example.com"});
        let (_, second) = cp.send("POST", PATH, with(cp.partner(), second)).await;
        let path = format!("{PATH}/{}", second["id"].as_str().unwrap());
        for (field, reason) in [("name", "this name"), ("issuer", "issuer is already")] {
            let taken = json!({field: cp.partner()[field]});
            let unused = json!({"name": "Third", "issuer": "https://third.example.com"});
            let create = with(with(cp.partner(), unused), taken.clone());
            for (method, path, body) in [("POST", PATH, create), ("PATCH", &path, taken)] {
                let (status, body) = cp.send(method, path, body).await;
                assert_eq!(status, StatusCode::CONFLICT, "{method} {field}");
                assert!(body["message"].as_str().unwrap().contains(reason));
            }
        }
    }

    #[test]
    fn local_and_https_key_urls_are_allowed() {
        for uri in [
            "https://partner.example.com/jwks",
            "http://localhost:8080/jwks",
            "http://127.0.0.1/jwks",
            "http://[::1]:8080/jwks",
        ] {
            assert_eq!(validate_jwks_uri(uri), Ok(()), "{uri}");
        }
    }
}
