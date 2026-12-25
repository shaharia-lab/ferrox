use uuid::Uuid;

use crate::db::error::RepoError;
use crate::db::models::{AuditEvent, FederatedIssuer};

/// The fields an admin can set. `None` leaves a field as it is; a new issuer
/// needs all of them.
#[derive(Debug, Default)]
pub struct FederatedIssuerFields {
    pub name: Option<String>,
    pub issuer: Option<String>,
    pub jwks_uri: Option<String>,
    pub audience: Option<String>,
    pub algorithms: Option<Vec<String>>,
    pub allowed_subjects: Option<Vec<String>>,
    pub client_id: Option<Uuid>,
    pub enabled: Option<bool>,
}

/// Typed repository for the `federated_issuers` table.
///
/// Each change and its audit entry are written in one transaction, so there is
/// never one without the other.
pub struct FederatedIssuerRepository<'a> {
    db: &'a sqlx::PgPool,
}

impl<'a> FederatedIssuerRepository<'a> {
    pub fn new(db: &'a sqlx::PgPool) -> Self {
        Self { db }
    }

    pub async fn create(
        &self,
        fields: &FederatedIssuerFields,
    ) -> Result<FederatedIssuer, RepoError> {
        let query = sqlx::query_as(
            r#"
            INSERT INTO federated_issuers
                (name, issuer, jwks_uri, audience, algorithms, allowed_subjects, client_id, enabled)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            RETURNING *
            "#,
        );
        self.change(
            bind_fields(query, fields),
            &AuditEvent::FederatedIssuerCreated,
        )
        .await
    }

    pub async fn update(
        &self,
        id: Uuid,
        fields: &FederatedIssuerFields,
    ) -> Result<FederatedIssuer, RepoError> {
        let query = sqlx::query_as(
            r#"
            UPDATE federated_issuers
            SET name             = COALESCE($1, name),
                issuer           = COALESCE($2, issuer),
                jwks_uri         = COALESCE($3, jwks_uri),
                audience         = COALESCE($4, audience),
                algorithms       = COALESCE($5, algorithms),
                allowed_subjects = COALESCE($6, allowed_subjects),
                client_id        = COALESCE($7, client_id),
                enabled          = COALESCE($8, enabled),
                updated_at       = now()
            WHERE id = $9
            RETURNING *
            "#,
        );
        self.change(
            bind_fields(query, fields).bind(id),
            &AuditEvent::FederatedIssuerUpdated,
        )
        .await
    }

    /// Delete an issuer. Its client stays as it is.
    pub async fn delete(&self, id: Uuid) -> Result<FederatedIssuer, RepoError> {
        let query =
            sqlx::query_as("DELETE FROM federated_issuers WHERE id = $1 RETURNING *").bind(id);
        self.change(query, &AuditEvent::FederatedIssuerDeleted)
            .await
    }

    pub async fn find_by_id(&self, id: Uuid) -> Result<Option<FederatedIssuer>, RepoError> {
        sqlx::query_as("SELECT * FROM federated_issuers WHERE id = $1")
            .bind(id)
            .fetch_optional(self.db)
            .await
            .map_err(RepoError::Database)
    }

    /// Find the enabled partner whose tokens have this `iss`.
    pub async fn find_enabled(&self, issuer: &str) -> Result<Option<FederatedIssuer>, RepoError> {
        sqlx::query_as("SELECT * FROM federated_issuers WHERE issuer = $1 AND enabled")
            .bind(issuer)
            .fetch_optional(self.db)
            .await
            .map_err(RepoError::Database)
    }

    pub async fn list(&self, limit: i64, offset: i64) -> Result<Vec<FederatedIssuer>, RepoError> {
        sqlx::query_as("SELECT * FROM federated_issuers ORDER BY name LIMIT $1 OFFSET $2")
            .bind(limit)
            .bind(offset)
            .fetch_all(self.db)
            .await
            .map_err(RepoError::Database)
    }

    /// Run a query that changes one issuer and returns it, and record the issuer
    /// in the audit log.
    async fn change(
        &self,
        query: IssuerQuery<'_>,
        event: &AuditEvent,
    ) -> Result<FederatedIssuer, RepoError> {
        let mut tx = self.db.begin().await?;
        let issuer = query
            .fetch_optional(&mut *tx)
            .await
            .map_err(explain)?
            .ok_or_else(|| RepoError::NotFound("federated issuer not found".to_string()))?;
        sqlx::query("INSERT INTO audit_log (client_id, event, metadata) VALUES ($1, $2, $3)")
            .bind(issuer.client_id)
            .bind(event.as_str())
            .bind(serde_json::json!(issuer))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(issuer)
    }
}

type IssuerQuery<'q> =
    sqlx::query::QueryAs<'q, sqlx::Postgres, FederatedIssuer, sqlx::postgres::PgArguments>;

/// Bind the fields as `$1` to `$8`.
fn bind_fields<'q>(query: IssuerQuery<'q>, fields: &'q FederatedIssuerFields) -> IssuerQuery<'q> {
    query
        .bind(&fields.name)
        .bind(&fields.issuer)
        .bind(&fields.jwks_uri)
        .bind(&fields.audience)
        .bind(&fields.algorithms)
        .bind(&fields.allowed_subjects)
        .bind(fields.client_id)
        .bind(fields.enabled)
}

/// Tell apart the constraints that a request can break.
fn explain(e: sqlx::Error) -> RepoError {
    let constraint = e.as_database_error().and_then(|e| e.constraint());
    match constraint {
        Some("federated_issuers_name_key") => {
            RepoError::Conflict("a federated issuer with this name already exists".to_string())
        }
        Some("federated_issuers_issuer_key") => {
            RepoError::Conflict("this issuer is already registered".to_string())
        }
        Some("federated_issuers_client_id_fkey") => {
            RepoError::UnknownClient("client_id does not belong to a client".to_string())
        }
        _ => RepoError::Database(e),
    }
}
