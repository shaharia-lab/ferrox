use std::time::Duration;

use tracing::{error, info, warn};

use crate::db::audit_repo::AuditRepository;
use crate::db::client_repo::ClientRepository;
use crate::db::models::AuditEvent;

/// Spawn the periodic budget enforcement background task.
///
/// Every `interval`, the task:
/// 1. Resets budget periods that have expired (daily/monthly rollover)
/// 2. Re-activates clients that it revoked and that are within their budget again
/// 3. Finds active clients whose token usage exceeds their budget
/// 4. Revokes those clients and writes `BudgetExceeded` audit entries
pub fn spawn_budget_checker(db: sqlx::PgPool, interval: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.tick().await; // skip the immediate first tick
        loop {
            ticker.tick().await;
            if let Err(e) = run_budget_check(&db).await {
                error!(error = %e, "budget checker failed");
            }
        }
    });
}

async fn run_budget_check(db: &sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let client_repo = ClientRepository::new(db);
    let audit_repo = AuditRepository::new(db);

    // Step 1: Reset expired budget periods (daily/monthly rollover).
    // On the database's clock, which also sets the anchors. With their own clocks,
    // an instance that is behind could undo a reset by another one.
    let now = sqlx::query_scalar("SELECT now()").fetch_one(db).await?;
    match client_repo.reset_expired_budgets(now).await {
        Ok(0) => {}
        Ok(n) => info!(count = n, "budget checker: reset expired budget periods"),
        Err(e) => warn!(error = %e, "budget checker: failed to reset budget periods"),
    }

    // Step 2: Bring back clients that are within their budget again.
    for id in client_repo.reactivate_within_budget().await? {
        info!(client_id = %id, "budget checker: reactivated client");
        let meta = serde_json::json!({ "reason": "within token budget again" });
        if let Err(e) = audit_repo
            .record(Some(id), &AuditEvent::ClientReactivated, Some(&meta))
            .await
        {
            error!(
                client_id = %id,
                error = %e,
                "budget checker: failed to write audit entry"
            );
        }
    }

    // Step 3: Find and revoke over-budget clients.
    let over_budget = client_repo.find_over_budget().await?;

    for client in &over_budget {
        info!(
            client = %client.name,
            client_id = %client.id,
            budget = ?client.token_budget,
            used = client.tokens_used,
            "budget checker: revoking over-budget client"
        );

        match client_repo.revoke_for_budget(client.id).await {
            Ok(true) => {}
            // Someone else has just revoked it.
            Ok(false) => continue,
            Err(e) => {
                error!(
                    client_id = %client.id,
                    error = %e,
                    "budget checker: failed to revoke client"
                );
                continue;
            }
        }

        let meta = serde_json::json!({
            "token_budget": client.token_budget,
            "tokens_used": client.tokens_used,
            "reason": "token budget exceeded"
        });
        if let Err(e) = audit_repo
            .record(Some(client.id), &AuditEvent::BudgetExceeded, Some(&meta))
            .await
        {
            error!(
                client_id = %client.id,
                error = %e,
                "budget checker: failed to write audit entry"
            );
        }
    }

    if !over_budget.is_empty() {
        info!(
            count = over_budget.len(),
            "budget checker: revoked over-budget clients"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_client_is_revoked_and_brought_back(pool: sqlx::PgPool) {
        let repo = ClientRepository::new(&pool);
        let models = ["*".to_string()];
        let id = repo
            .create(
                "c",
                None,
                "pfx",
                "hash",
                &models,
                10,
                5,
                900,
                Some(1000),
                Some("daily"),
            )
            .await
            .unwrap()
            .id;
        sqlx::query(
            "INSERT INTO usage_log (client_id, request_id, model, provider, prompt_tokens, \
             completion_tokens, total_tokens) VALUES ($1, 'r', 'm', 'p', 1500, 0, 1500)",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        // Twice each: the second check has nothing left to do.
        for (budget, active) in [(1000, false), (1000, false), (2000, true), (2000, true)] {
            repo.update_budget(id, Some(budget), Some("daily"))
                .await
                .unwrap();
            run_budget_check(&pool).await.unwrap();
            let client = repo.find_by_id(id).await.unwrap().unwrap();
            assert_eq!(client.active, active, "budget {budget}");
        }
        let events: Vec<String> =
            sqlx::query_scalar("SELECT event FROM audit_log WHERE client_id = $1 ORDER BY id")
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(events, ["budget_exceeded", "client_reactivated"]);
    }
}
