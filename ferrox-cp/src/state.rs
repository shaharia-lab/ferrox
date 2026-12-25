use std::sync::Arc;
use std::time::Duration;

use ferrox_jwks::JwksCache;

use crate::config::CpConfig;

/// How long the public keys of partner issuers are used before they are fetched
/// again.
const PARTNER_KEYS_TTL: Duration = Duration::from_secs(300);

/// Shared state injected into every control-plane request handler.
#[derive(Clone)]
pub struct CpState {
    /// PostgreSQL connection pool.
    pub db: sqlx::PgPool,
    /// Control-plane configuration.
    pub config: Arc<CpConfig>,
    /// The public keys of partner issuers.
    pub partner_keys: Arc<JwksCache>,
}

impl CpState {
    pub fn new(db: sqlx::PgPool, config: Arc<CpConfig>) -> anyhow::Result<Self> {
        Ok(Self {
            db,
            config,
            partner_keys: Arc::new(JwksCache::new(PARTNER_KEYS_TTL)?),
        })
    }
}
