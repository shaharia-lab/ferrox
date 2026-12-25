use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use utoipa::ToSchema;
use uuid::Uuid;

/// A single per-request token usage record reported by the gateway.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct UsageRecord {
    pub id: i64,
    pub client_id: Uuid,
    pub request_id: String,
    pub model: String,
    pub provider: String,
    pub prompt_tokens: i32,
    pub completion_tokens: i32,
    pub total_tokens: i32,
    /// Prompt-cache counters. `NULL` on rows written before cache accounting
    /// existed — distinct from a recorded `0` (provider reported no cache use).
    pub cache_read_tokens: Option<i32>,
    pub cache_write_tokens: Option<i32>,
    pub latency_ms: Option<i32>,
    pub created_at: DateTime<Utc>,
    /// The routing decision of a request to a classified model alias: the
    /// alias the client asked for (`model` is the one that served it), why it
    /// was routed there, and what the classifier reported. `NULL` on a
    /// statically routed request — and, for the last three, when the
    /// classifier gave no answer.
    pub requested_model: Option<String>,
    pub routing_reason: Option<String>,
    pub classifier_confidence: Option<f64>,
    pub classifier_latency_ms: Option<i32>,
    pub classifier_input_tokens: Option<i32>,
    pub classifier_model: Option<String>,
}

/// Aggregated token usage for a client over a time period.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UsageSummary {
    pub total_prompt_tokens: i64,
    pub total_completion_tokens: i64,
    pub total_tokens: i64,
    pub request_count: i64,
}

/// A tenant / API client registered in the control plane.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Client {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    /// First 8 characters of the raw API key, stored in plain text.
    /// Used as a fast lookup discriminator before the full bcrypt comparison.
    pub key_prefix: String,
    /// bcrypt hash of the full raw API key.
    pub api_key_hash: String,
    /// Model aliases this client is permitted to call.  `["*"]` means all.
    pub allowed_models: Vec<String>,
    pub rpm: i32,
    pub burst: i32,
    pub token_ttl_seconds: i32,
    pub active: bool,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    /// Maximum tokens allowed per budget period.  `None` means unlimited.
    pub token_budget: Option<i64>,
    /// Budget period: "daily", "monthly", or `None` (unlimited).
    pub budget_period: Option<String>,
    /// Start of the current budget period.  Reset by the budget checker.
    pub budget_reset_at: Option<DateTime<Utc>>,
    /// Start of the first budget period, which the others are counted from.
    pub budget_anchor_at: Option<DateTime<Utc>>,
    /// Equal to `revoked_at` if the budget checker revoked the client.
    pub budget_revoked_at: Option<DateTime<Utc>>,
}

impl Client {
    /// Whether the client is revoked only until it is within its budget again.
    pub fn is_revoked_for_budget(&self) -> bool {
        !self.active && self.revoked_at.is_some() && self.budget_revoked_at == self.revoked_at
    }
}

/// A partner whose own JWTs can be exchanged for a Ferrox token.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ToSchema)]
pub struct FederatedIssuer {
    pub id: Uuid,
    /// Label for people.
    pub name: String,
    /// The `iss` of the partner's tokens, matched exactly.
    pub issuer: String,
    /// Where the partner publishes its public keys.
    pub jwks_uri: String,
    /// The `aud` that the partner's tokens must have.
    pub audience: String,
    /// Signature algorithms accepted from the partner.
    pub algorithms: Vec<String>,
    /// The `sub` values that may exchange a token: exact values, or a prefix that
    /// ends in `*`. `*` alone allows every subject of the issuer.
    pub allowed_subjects: Vec<String>,
    /// The client whose limits and budget apply.
    pub client_id: Uuid,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An RSA signing keypair used to issue JWTs.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SigningKey {
    /// UUID used as the JWT `kid` header.
    pub kid: String,
    /// Always `"RS256"` in the current implementation.
    pub algorithm: String,
    /// AES-256-GCM encrypted private key bytes.
    pub private_key: Vec<u8>,
    /// DER-encoded public key bytes.
    pub public_key: Vec<u8>,
    pub active: bool,
    pub created_at: DateTime<Utc>,
    pub retired_at: Option<DateTime<Utc>>,
}

/// A single entry in the immutable audit log.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow, ToSchema)]
pub struct AuditEntry {
    pub id: i64,
    pub client_id: Option<Uuid>,
    /// Event type: `token_issued`, `client_created`, `client_revoked`,
    /// `client_reactivated`, `key_rotated`, `budget_exceeded`,
    /// `federated_issuer_created`, `federated_issuer_updated`,
    /// `federated_issuer_deleted`, or any other recorded string.
    #[schema(value_type = String, example = "token_issued")]
    pub event: AuditEvent,
    /// Free-form, event-specific JSON details.
    #[schema(value_type = Option<Object>)]
    pub metadata: Option<JsonValue>,
    pub created_at: DateTime<Utc>,
}

/// Well-known audit event types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditEvent {
    TokenIssued,
    ClientCreated,
    ClientRevoked,
    ClientReactivated,
    KeyRotated,
    BudgetExceeded,
    FederatedIssuerCreated,
    FederatedIssuerUpdated,
    FederatedIssuerDeleted,
    #[serde(untagged)]
    Other(String),
}

impl AuditEvent {
    pub fn as_str(&self) -> &str {
        match self {
            Self::TokenIssued => "token_issued",
            Self::ClientCreated => "client_created",
            Self::ClientRevoked => "client_revoked",
            Self::ClientReactivated => "client_reactivated",
            Self::KeyRotated => "key_rotated",
            Self::BudgetExceeded => "budget_exceeded",
            Self::FederatedIssuerCreated => "federated_issuer_created",
            Self::FederatedIssuerUpdated => "federated_issuer_updated",
            Self::FederatedIssuerDeleted => "federated_issuer_deleted",
            Self::Other(s) => s.as_str(),
        }
    }
}

impl<'r> sqlx::Decode<'r, sqlx::Postgres> for AuditEvent {
    fn decode(
        value: sqlx::postgres::PgValueRef<'r>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let s: &str = sqlx::Decode::<sqlx::Postgres>::decode(value)?;
        Ok(match s {
            "token_issued" => Self::TokenIssued,
            "client_created" => Self::ClientCreated,
            "client_revoked" => Self::ClientRevoked,
            "client_reactivated" => Self::ClientReactivated,
            "key_rotated" => Self::KeyRotated,
            "budget_exceeded" => Self::BudgetExceeded,
            "federated_issuer_created" => Self::FederatedIssuerCreated,
            "federated_issuer_updated" => Self::FederatedIssuerUpdated,
            "federated_issuer_deleted" => Self::FederatedIssuerDeleted,
            other => Self::Other(other.to_string()),
        })
    }
}

impl sqlx::Type<sqlx::Postgres> for AuditEvent {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        <String as sqlx::Type<sqlx::Postgres>>::type_info()
    }
}

impl sqlx::Encode<'_, sqlx::Postgres> for AuditEvent {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> Result<sqlx::encode::IsNull, Box<dyn std::error::Error + Send + Sync>> {
        sqlx::Encode::<sqlx::Postgres>::encode_by_ref(&self.as_str().to_string(), buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_event_as_str_roundtrip() {
        assert_eq!(AuditEvent::TokenIssued.as_str(), "token_issued");
        assert_eq!(AuditEvent::ClientCreated.as_str(), "client_created");
        assert_eq!(AuditEvent::ClientRevoked.as_str(), "client_revoked");
        assert_eq!(AuditEvent::KeyRotated.as_str(), "key_rotated");
        assert_eq!(AuditEvent::Other("custom".into()).as_str(), "custom");
    }

    #[test]
    fn audit_event_serde_roundtrip() {
        for event in [
            AuditEvent::TokenIssued,
            AuditEvent::ClientCreated,
            AuditEvent::ClientRevoked,
            AuditEvent::ClientReactivated,
            AuditEvent::KeyRotated,
            AuditEvent::Other("foo_bar".into()),
        ] {
            let json = serde_json::to_string(&event).unwrap();
            let back: AuditEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(event, back);
        }
    }
}
