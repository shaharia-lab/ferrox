use chrono::{DateTime, Utc};
use ferrox_budget::current_period;
use uuid::Uuid;

use crate::db::error::RepoError;
use crate::db::models::Client;

/// Typed repository for the `clients` table.
pub struct ClientRepository<'a> {
    db: &'a sqlx::PgPool,
}

impl<'a> ClientRepository<'a> {
    pub fn new(db: &'a sqlx::PgPool) -> Self {
        Self { db }
    }

    /// Insert a new client and return the persisted row.
    ///
    /// `key_prefix` must be the first 8 characters of the raw API key.
    /// `api_key_hash` must be the bcrypt hash of the full raw API key.
    /// The caller is responsible for generating both before calling this method.
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        name: &str,
        description: Option<&str>,
        key_prefix: &str,
        api_key_hash: &str,
        allowed_models: &[String],
        rpm: i32,
        burst: i32,
        token_ttl_seconds: i32,
        token_budget: Option<i64>,
        budget_period: Option<&str>,
    ) -> Result<Client, RepoError> {
        let client = sqlx::query_as::<_, Client>(
            r#"
            INSERT INTO clients
                (name, description, key_prefix, api_key_hash, allowed_models, rpm, burst,
                 token_ttl_seconds, token_budget, budget_period, budget_reset_at,
                 budget_anchor_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
                    CASE WHEN $9 IS NOT NULL THEN date_trunc('second', now()) END,
                    CASE WHEN $9 IS NOT NULL THEN date_trunc('second', now()) END)
            RETURNING
                id, name, description, key_prefix, api_key_hash,
                allowed_models, rpm, burst, token_ttl_seconds,
                active, created_at, revoked_at,
                token_budget, budget_period, budget_reset_at, budget_anchor_at,
                budget_revoked_at
            "#,
        )
        .bind(name)
        .bind(description)
        .bind(key_prefix)
        .bind(api_key_hash)
        .bind(allowed_models)
        .bind(rpm)
        .bind(burst)
        .bind(token_ttl_seconds)
        .bind(token_budget)
        .bind(budget_period)
        .fetch_one(self.db)
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                RepoError::Conflict(format!("client name '{}' already exists", name))
            } else {
                RepoError::Database(e)
            }
        })?;

        Ok(client)
    }

    /// Fetch a client by its primary key.
    pub async fn find_by_id(&self, id: Uuid) -> Result<Option<Client>, RepoError> {
        sqlx::query_as::<_, Client>(
            r#"
            SELECT id, name, description, key_prefix, api_key_hash,
                   allowed_models, rpm, burst, token_ttl_seconds,
                   active, created_at, revoked_at,
                token_budget, budget_period, budget_reset_at, budget_anchor_at,
                budget_revoked_at
            FROM clients
            WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(self.db)
        .await
        .map_err(RepoError::Database)
    }

    /// Return the first active client whose `key_prefix` matches exactly.
    ///
    /// The prefix is the first 8 characters of the raw API key as stored at
    /// creation time.  Because the prefix is plaintext and indexed, this is a
    /// fast O(log n) lookup.  The caller **must** perform a full bcrypt
    /// comparison against `client.api_key_hash` before trusting the result.
    pub async fn find_by_key_prefix(&self, prefix: &str) -> Result<Option<Client>, RepoError> {
        sqlx::query_as::<_, Client>(
            r#"
            SELECT id, name, description, key_prefix, api_key_hash,
                   allowed_models, rpm, burst, token_ttl_seconds,
                   active, created_at, revoked_at,
                token_budget, budget_period, budget_reset_at, budget_anchor_at,
                budget_revoked_at
            FROM clients
            WHERE active = true
              AND key_prefix = $1
            LIMIT 1
            "#,
        )
        .bind(prefix)
        .fetch_optional(self.db)
        .await
        .map_err(RepoError::Database)
    }

    /// Return a page of clients ordered by creation time (ascending).
    pub async fn list(&self, limit: i64, offset: i64) -> Result<Vec<Client>, RepoError> {
        sqlx::query_as::<_, Client>(
            r#"
            SELECT id, name, description, key_prefix, api_key_hash,
                   allowed_models, rpm, burst, token_ttl_seconds,
                   active, created_at, revoked_at,
                token_budget, budget_period, budget_reset_at, budget_anchor_at,
                budget_revoked_at
            FROM clients
            ORDER BY created_at ASC
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(self.db)
        .await
        .map_err(RepoError::Database)
    }

    /// Soft-delete a client by setting `active = false` and stamping `revoked_at`.
    ///
    /// This also works on a client that the budget checker has revoked: it then
    /// no longer becomes active again by itself.
    pub async fn revoke(&self, id: Uuid) -> Result<(), RepoError> {
        let rows = sqlx::query(
            r#"
            UPDATE clients
            SET active = false, revoked_at = now(), budget_revoked_at = NULL
            WHERE id = $1 AND (active = true OR budget_revoked_at = revoked_at)
            "#,
        )
        .bind(id)
        .execute(self.db)
        .await
        .map_err(RepoError::Database)?
        .rows_affected();

        if rows == 0 {
            Err(RepoError::NotFound(format!("client {}", id)))
        } else {
            Ok(())
        }
    }

    /// Revoke an active client until it is within its budget again. Returns
    /// whether it was active.
    pub async fn revoke_for_budget(&self, id: Uuid) -> Result<bool, RepoError> {
        let result = sqlx::query(
            r#"
            UPDATE clients
            SET active = false, revoked_at = now(), budget_revoked_at = now()
            WHERE id = $1 AND active = true
            "#,
        )
        .bind(id)
        .execute(self.db)
        .await
        .map_err(RepoError::Database)?;

        Ok(result.rows_affected() > 0)
    }

    /// Re-activate the clients that were revoked for their budget and are within
    /// it again: a new period has started, or the budget was raised or removed.
    /// Returns their ids.
    pub async fn reactivate_within_budget(&self) -> Result<Vec<Uuid>, RepoError> {
        sqlx::query_scalar(
            r#"
            UPDATE clients c
            SET active = true, revoked_at = NULL, budget_revoked_at = NULL
            WHERE c.active = false
              AND c.budget_revoked_at = c.revoked_at
              AND (
                  c.token_budget IS NULL
                  OR c.token_budget > (
                      SELECT COALESCE(SUM(u.total_tokens::bigint), 0)
                      FROM usage_log u
                      WHERE u.client_id = c.id AND u.created_at >= c.budget_reset_at
                  )
              )
            RETURNING c.id
            "#,
        )
        .fetch_all(self.db)
        .await
        .map_err(RepoError::Database)
    }

    /// Count clients with `active = true`.
    pub async fn count_active(&self) -> Result<i64, RepoError> {
        let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM clients WHERE active = true")
            .fetch_one(self.db)
            .await
            .map_err(RepoError::Database)?;

        Ok(row.0)
    }

    /// Update budget settings for a client.
    ///
    /// A new budget, or one with another period, starts now. Changing only the
    /// amount does not start a new period.
    pub async fn update_budget(
        &self,
        id: Uuid,
        token_budget: Option<i64>,
        budget_period: Option<&str>,
    ) -> Result<Client, RepoError> {
        let client = sqlx::query_as::<_, Client>(
            r#"
            UPDATE clients
            SET token_budget = $2,
                budget_period = $3,
                budget_reset_at = CASE
                    WHEN $2 IS NULL THEN NULL
                    WHEN budget_anchor_at IS NULL OR budget_period IS DISTINCT FROM $3
                        THEN date_trunc('second', now())
                    ELSE budget_reset_at
                END,
                budget_anchor_at = CASE
                    WHEN $2 IS NULL THEN NULL
                    WHEN budget_anchor_at IS NULL OR budget_period IS DISTINCT FROM $3
                        THEN date_trunc('second', now())
                    ELSE budget_anchor_at
                END
            WHERE id = $1
            RETURNING id, name, description, key_prefix, api_key_hash,
                      allowed_models, rpm, burst, token_ttl_seconds,
                      active, created_at, revoked_at,
                      token_budget, budget_period, budget_reset_at, budget_anchor_at,
                budget_revoked_at
            "#,
        )
        .bind(id)
        .bind(token_budget)
        .bind(budget_period)
        .fetch_optional(self.db)
        .await
        .map_err(RepoError::Database)?
        .ok_or_else(|| RepoError::NotFound(format!("client {}", id)))?;

        Ok(client)
    }

    /// Re-activate a previously revoked client and reset its budget period.
    pub async fn reactivate(&self, id: Uuid) -> Result<(), RepoError> {
        let rows = sqlx::query(
            r#"
            UPDATE clients
            SET active = true, revoked_at = NULL, budget_revoked_at = NULL,
                budget_reset_at = date_trunc('second', now()),
                budget_anchor_at = date_trunc('second', now())
            WHERE id = $1 AND active = false
            "#,
        )
        .bind(id)
        .execute(self.db)
        .await
        .map_err(RepoError::Database)?
        .rows_affected();

        if rows == 0 {
            Err(RepoError::NotFound(format!(
                "client {} not found or already active",
                id
            )))
        } else {
            Ok(())
        }
    }

    /// Find active clients that have a token budget and have exceeded it
    /// based on usage since `budget_reset_at`.
    pub async fn find_over_budget(&self) -> Result<Vec<OverBudgetClient>, RepoError> {
        let rows = sqlx::query_as::<_, OverBudgetClient>(
            r#"
            SELECT c.id, c.name, c.token_budget, COALESCE(SUM(u.total_tokens::bigint), 0)::bigint AS tokens_used
            FROM clients c
            LEFT JOIN usage_log u ON u.client_id = c.id AND u.created_at >= c.budget_reset_at
            WHERE c.active = true
              AND c.token_budget IS NOT NULL
              AND c.budget_reset_at IS NOT NULL
            GROUP BY c.id, c.name, c.token_budget
            HAVING COALESCE(SUM(u.total_tokens::bigint), 0) >= c.token_budget
            "#,
        )
        .fetch_all(self.db)
        .await
        .map_err(RepoError::Database)?;

        Ok(rows)
    }

    /// Move `budget_reset_at` to the start of the current period for clients
    /// whose period has ended by `now`, if they are active or revoked for their
    /// budget. Returns how many there were.
    pub async fn reset_expired_budgets(&self, now: DateTime<Utc>) -> Result<u64, RepoError> {
        // A control plane from before `budget_anchor_at` leaves it empty.
        let clients: Vec<(Uuid, String, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
            r#"
            SELECT id, budget_period, budget_reset_at,
                   COALESCE(budget_anchor_at, date_trunc('second', budget_reset_at))
            FROM clients
            WHERE (active = true OR budget_revoked_at = revoked_at)
              AND token_budget IS NOT NULL
              AND budget_reset_at IS NOT NULL
              AND budget_period IS NOT NULL
            "#,
        )
        .fetch_all(self.db)
        .await
        .map_err(RepoError::Database)?;

        let mut updated = 0;
        for (id, period, reset_at, anchor) in clients {
            let Some((start, _)) = current_period(anchor, &period, now) else {
                continue;
            };
            if start == reset_at {
                continue;
            }
            // Not if the budget has been changed or restarted meanwhile.
            updated += sqlx::query(
                r#"
                UPDATE clients
                SET budget_reset_at = $2, budget_anchor_at = $3
                WHERE id = $1 AND budget_reset_at = $4 AND budget_period = $5
                "#,
            )
            .bind(id)
            .bind(start)
            .bind(anchor)
            .bind(reset_at)
            .bind(period)
            .execute(self.db)
            .await
            .map_err(RepoError::Database)?
            .rows_affected();
        }
        Ok(updated)
    }
}

/// Result of the over-budget query.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OverBudgetClient {
    pub id: Uuid,
    pub name: String,
    pub token_budget: Option<i64>,
    pub tokens_used: i64,
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    if let sqlx::Error::Database(db_err) = e {
        return db_err.code().as_deref() == Some("23505");
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn create_and_find_by_id(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let client = repo
            .create(
                "acme",
                Some("ACME Corp"),
                "sk_test",
                "hash_placeholder",
                &["gpt-4".to_string()],
                100,
                10,
                600,
                None,
                None,
            )
            .await
            .expect("create should succeed");

        assert_eq!(client.name, "acme");
        assert_eq!(client.description.as_deref(), Some("ACME Corp"));
        assert_eq!(client.key_prefix, "sk_test");
        assert!(client.active);
        assert!(client.revoked_at.is_none());

        let found = repo.find_by_id(client.id).await.expect("query ok");
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "acme");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn create_stores_allowed_models(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let models = vec!["gpt-4".to_string(), "claude-3".to_string()];
        let client = repo
            .create(
                "m-test", None, "pfx12345", "h", &models, 10, 5, 300, None, None,
            )
            .await
            .unwrap();
        assert_eq!(client.allowed_models, models);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn create_duplicate_name_returns_conflict(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        repo.create(
            "dup",
            None,
            "pfx00001",
            "h1",
            &["*".to_string()],
            10,
            5,
            300,
            None,
            None,
        )
        .await
        .expect("first insert ok");
        let err = repo
            .create(
                "dup",
                None,
                "pfx00002",
                "h2",
                &["*".to_string()],
                10,
                5,
                300,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, RepoError::Conflict(_)));
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn find_by_id_returns_none_for_unknown(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let result = repo.find_by_id(Uuid::new_v4()).await.expect("query ok");
        assert!(result.is_none());
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn find_by_key_prefix_returns_active_client(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        repo.create(
            "pfx-test",
            None,
            "abcd1234",
            "bcrypt_hash_placeholder",
            &["*".to_string()],
            10,
            5,
            300,
            None,
            None,
        )
        .await
        .unwrap();

        // Exact prefix match returns the client.
        let found = repo.find_by_key_prefix("abcd1234").await.expect("query ok");
        assert!(found.is_some());
        assert_eq!(found.unwrap().key_prefix, "abcd1234");

        // Wrong prefix returns nothing.
        let not_found = repo.find_by_key_prefix("xxxxxxxx").await.expect("query ok");
        assert!(not_found.is_none());
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn find_by_key_prefix_excludes_revoked_clients(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let client = repo
            .create(
                "revoked-pfx",
                None,
                "rev12345",
                "h",
                &["*".to_string()],
                10,
                5,
                300,
                None,
                None,
            )
            .await
            .unwrap();

        repo.revoke(client.id).await.unwrap();

        // Prefix of a revoked client must not be returned.
        let result = repo.find_by_key_prefix("rev12345").await.expect("query ok");
        assert!(result.is_none());
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn list_returns_all_clients(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        for i in 0..3_u32 {
            repo.create(
                &format!("client-{}", i),
                None,
                &format!("pfx0000{}", i),
                &format!("hash-{}", i),
                &["*".to_string()],
                10,
                5,
                300,
                None,
                None,
            )
            .await
            .unwrap();
        }
        let clients = repo.list(10, 0).await.expect("list ok");
        assert_eq!(clients.len(), 3);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn list_respects_limit_and_offset(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        for i in 0..5_u32 {
            repo.create(
                &format!("c-{}", i),
                None,
                &format!("pfx0000{}", i),
                &format!("h-{}", i),
                &["*".to_string()],
                10,
                5,
                300,
                None,
                None,
            )
            .await
            .unwrap();
        }
        let page1 = repo.list(2, 0).await.expect("page 1 ok");
        let page2 = repo.list(2, 2).await.expect("page 2 ok");
        assert_eq!(page1.len(), 2);
        assert_eq!(page2.len(), 2);
        assert_ne!(page1[0].id, page2[0].id);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn revoke_sets_inactive_and_stamps_revoked_at(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let client = repo
            .create(
                "to-revoke",
                None,
                "rev00001",
                "h",
                &["*".to_string()],
                10,
                5,
                300,
                None,
                None,
            )
            .await
            .unwrap();

        repo.revoke(client.id).await.expect("revoke ok");

        let updated = repo.find_by_id(client.id).await.unwrap().unwrap();
        assert!(!updated.active);
        assert!(updated.revoked_at.is_some());
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn revoke_unknown_id_returns_not_found(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let err = repo.revoke(Uuid::new_v4()).await.unwrap_err();
        assert!(matches!(err, RepoError::NotFound(_)));
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn count_active_tracks_creates_and_revocations(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        assert_eq!(repo.count_active().await.unwrap(), 0);

        let a = repo
            .create(
                "a",
                None,
                "pfx_a_01",
                "h",
                &["*".to_string()],
                10,
                5,
                300,
                None,
                None,
            )
            .await
            .unwrap();
        repo.create(
            "b",
            None,
            "pfx_b_01",
            "h2",
            &["*".to_string()],
            10,
            5,
            300,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(repo.count_active().await.unwrap(), 2);
        repo.revoke(a.id).await.unwrap();
        assert_eq!(repo.count_active().await.unwrap(), 1);
    }

    async fn budget_client(repo: &ClientRepository<'_>, period: &str) -> Client {
        let models = ["*".to_string()];
        repo.create(
            "budget",
            None,
            "pfx_budg",
            "hash",
            &models,
            10,
            5,
            900,
            Some(1000),
            Some(period),
        )
        .await
        .unwrap()
    }

    /// Pretend that the client's budget started at `start`.
    async fn start_budget_at(pool: &sqlx::PgPool, start: DateTime<Utc>) {
        sqlx::query("UPDATE clients SET budget_anchor_at = $1, budget_reset_at = $1")
            .bind(start)
            .execute(pool)
            .await
            .unwrap();
    }

    fn at(time: &str) -> DateTime<Utc> {
        time.parse().unwrap()
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn periods_are_counted_from_the_anchor(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let id = budget_client(&repo, "monthly").await.id;
        let anchor = at("2025-01-31T06:00:00Z");
        start_budget_at(&pool, anchor).await;
        for (now, updated, start) in [
            ("2025-02-28T05:59:59Z", 0, "2025-01-31T06:00:00Z"),
            ("2025-02-28T06:00:00Z", 1, "2025-02-28T06:00:00Z"),
            ("2025-03-30T06:00:00Z", 0, "2025-02-28T06:00:00Z"),
            // Back to the 31st, and over several periods at once.
            ("2025-08-01T00:00:00Z", 1, "2025-07-31T06:00:00Z"),
        ] {
            assert_eq!(repo.reset_expired_budgets(at(now)).await.unwrap(), updated);
            let client = repo.find_by_id(id).await.unwrap().unwrap();
            assert_eq!(client.budget_reset_at, Some(at(start)), "{now}");
            assert_eq!(client.budget_anchor_at, Some(anchor), "{now}");
        }
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn only_a_new_budget_or_period_starts_a_new_period(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let created = budget_client(&repo, "daily").await;
        let id = created.id;
        assert!(created.budget_anchor_at.is_some());
        assert_eq!(created.budget_anchor_at, created.budget_reset_at);

        let old = at("2025-01-31T06:00:00Z");
        start_budget_at(&pool, old).await;
        let client = repo
            .update_budget(id, Some(5), Some("daily"))
            .await
            .unwrap();
        assert_eq!(client.budget_anchor_at, Some(old));
        assert_eq!(client.budget_reset_at, Some(old));

        let restarted = |client: &Client| {
            assert!(client.budget_anchor_at.unwrap() > old);
            assert_eq!(client.budget_anchor_at, client.budget_reset_at);
        };
        restarted(
            &repo
                .update_budget(id, Some(5), Some("monthly"))
                .await
                .unwrap(),
        );

        start_budget_at(&pool, old).await;
        let client = repo.update_budget(id, None, None).await.unwrap();
        assert_eq!(
            (client.budget_anchor_at, client.budget_reset_at),
            (None, None)
        );
        restarted(
            &repo
                .update_budget(id, Some(5), Some("daily"))
                .await
                .unwrap(),
        );

        start_budget_at(&pool, old).await;
        repo.revoke(id).await.unwrap();
        repo.reactivate(id).await.unwrap();
        restarted(&repo.find_by_id(id).await.unwrap().unwrap());
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_missing_anchor_is_filled_in(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let id = budget_client(&repo, "daily").await.id;
        // As written by a control plane from before the column existed.
        let start = at("2025-03-01T00:00:00.5Z");
        sqlx::query("UPDATE clients SET budget_anchor_at = NULL, budget_reset_at = $1")
            .bind(start)
            .execute(&pool)
            .await
            .unwrap();
        repo.reset_expired_budgets(at("2025-03-01T12:00:00Z"))
            .await
            .unwrap();
        let client = repo.find_by_id(id).await.unwrap().unwrap();
        assert_eq!(client.budget_anchor_at, Some(at("2025-03-01T00:00:00Z")));
        assert_eq!(client.budget_reset_at, client.budget_anchor_at);
    }

    #[sqlx::test(migrations = false)]
    async fn the_migration_keeps_the_period_of_existing_budgets(pool: sqlx::PgPool) {
        const ANCHOR_MIGRATION: i64 = 20240006000000;
        for migration in crate::MIGRATOR.iter() {
            if migration.version == ANCHOR_MIGRATION {
                sqlx::query(
                    "INSERT INTO clients (name, key_prefix, api_key_hash, allowed_models, \
                     token_budget, budget_period, budget_reset_at) VALUES \
                     ('budget', 'pfx1', 'hash', '{*}', 5, 'daily', '2025-03-01T00:00:00.5Z'), \
                     ('no budget', 'pfx2', 'hash', '{*}', NULL, NULL, NULL)",
                )
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::raw_sql(sqlx::AssertSqlSafe(migration.sql.as_str()))
                .execute(&pool)
                .await
                .unwrap();
        }
        type Row = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);
        let rows: Vec<Row> =
            sqlx::query_as("SELECT budget_reset_at, budget_anchor_at FROM clients ORDER BY name")
                .fetch_all(&pool)
                .await
                .unwrap();
        let start = Some(at("2025-03-01T00:00:00Z"));
        assert_eq!(rows, [(start, start), (None, None)]);
    }

    /// Record `tokens` used by the client at `time`.
    async fn use_tokens(pool: &sqlx::PgPool, id: Uuid, tokens: i32, time: &str) {
        sqlx::query(
            "INSERT INTO usage_log (client_id, request_id, model, provider, prompt_tokens, \
             completion_tokens, total_tokens, created_at) VALUES ($1, 'r', 'm', 'p', $2, 0, $2, $3)",
        )
        .bind(id)
        .bind(tokens)
        .bind(at(time))
        .execute(pool)
        .await
        .unwrap();
    }

    /// A client with a daily budget of 1000 from 1 March, used up and revoked.
    async fn over_budget_client(pool: &sqlx::PgPool) -> Uuid {
        let repo = ClientRepository::new(pool);
        let id = budget_client(&repo, "daily").await.id;
        start_budget_at(pool, at("2025-03-01T00:00:00Z")).await;
        use_tokens(pool, id, 1000, "2025-03-01T10:00:00Z").await;
        assert_eq!(repo.find_over_budget().await.unwrap().len(), 1);
        assert!(repo.revoke_for_budget(id).await.unwrap());
        id
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_client_over_budget_returns_in_the_next_period(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let id = over_budget_client(&pool).await;
        assert!(!repo.revoke_for_budget(id).await.unwrap(), "already done");
        assert!(
            repo.find_by_id(id)
                .await
                .unwrap()
                .unwrap()
                .is_revoked_for_budget()
        );

        let end = at("2025-03-01T23:59:59Z");
        assert_eq!(repo.reset_expired_budgets(end).await.unwrap(), 0);
        assert!(repo.reactivate_within_budget().await.unwrap().is_empty());

        let next = at("2025-03-02T00:00:00Z");
        assert_eq!(repo.reset_expired_budgets(next).await.unwrap(), 1);
        assert_eq!(repo.reactivate_within_budget().await.unwrap(), [id]);
        let client = repo.find_by_id(id).await.unwrap().unwrap();
        assert!(client.active && client.revoked_at.is_none());
        assert!(!client.is_revoked_for_budget());
        // The anchor stays, so the gateway counts the same periods.
        assert_eq!(client.budget_anchor_at, Some(at("2025-03-01T00:00:00Z")));
        assert_eq!(client.budget_reset_at, Some(next));
        assert!(repo.find_over_budget().await.unwrap().is_empty());
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_raised_or_removed_budget_ends_the_revocation(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let id = over_budget_client(&pool).await;
        for (budget, period, back) in [
            (Some(1000), Some("daily"), false),
            (Some(1001), Some("daily"), true),
            (None, None, true),
        ] {
            repo.update_budget(id, budget, period).await.unwrap();
            let reactivated = repo.reactivate_within_budget().await.unwrap();
            assert_eq!(!reactivated.is_empty(), back, "{budget:?}");
            if back {
                assert!(repo.revoke_for_budget(id).await.unwrap());
            }
        }
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_client_revoked_by_an_admin_stays_revoked(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let id = over_budget_client(&pool).await;
        // An admin revokes it too.
        repo.revoke(id).await.unwrap();
        assert!(repo.revoke(id).await.is_err(), "already done");
        repo.update_budget(id, None, None).await.unwrap();
        assert!(repo.reactivate_within_budget().await.unwrap().is_empty());

        // The same with an older control plane, which leaves `budget_revoked_at`.
        repo.reactivate(id).await.unwrap();
        assert!(repo.revoke_for_budget(id).await.unwrap());
        sqlx::query("UPDATE clients SET revoked_at = revoked_at + INTERVAL '1 second'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(repo.reactivate_within_budget().await.unwrap().is_empty());
        assert!(
            !repo
                .find_by_id(id)
                .await
                .unwrap()
                .unwrap()
                .is_revoked_for_budget()
        );
    }
}
