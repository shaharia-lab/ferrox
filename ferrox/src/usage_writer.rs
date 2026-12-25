use std::time::Duration;

use tokio::sync::mpsc;
use uuid::Uuid;

use crate::telemetry::metrics::USAGE_RECORDS_SKIPPED_TOTAL;

/// A single usage record to be persisted.
#[derive(Debug, Clone)]
pub struct UsageEvent {
    pub client_id: Option<Uuid>,
    pub request_id: String,
    pub model: String,
    pub provider: String,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// Prompt-cache counters. Zero means "provider reported none"; the column is
    /// still written, so a `NULL` in `usage_log` means "gateway predates this
    /// feature" and is distinguishable from a recorded zero.
    pub cache_read_tokens: u32,
    pub cache_write_tokens: u32,
    pub latency_ms: Option<u64>,
    /// The routing decision of a request to a classified alias: the alias the
    /// client asked for (`model` is the one that served it), why it was
    /// routed there, and what the classifier reported. All `None` for a
    /// statically routed alias, written as `NULL`.
    pub requested_model: Option<String>,
    pub routing_reason: Option<&'static str>,
    pub classifier_confidence: Option<f64>,
    pub classifier_latency_ms: Option<u64>,
    pub classifier_input_tokens: Option<u32>,
    pub classifier_model: Option<String>,
}

/// Handle for sending usage events from request handlers.
///
/// Cheap to clone — each handler gets its own sender.
#[derive(Clone)]
pub struct UsageWriter {
    tx: mpsc::Sender<UsageEvent>,
}

impl UsageWriter {
    /// Record a usage event.  Non-blocking — drops the event if the buffer is full.
    pub fn record(&self, event: UsageEvent) {
        if self.tx.try_send(event).is_err() {
            tracing::warn!("usage writer buffer full, dropping event");
        }
    }

    /// A writer whose events land on the returned receiver, for tests.
    #[cfg(test)]
    pub(crate) fn channel(capacity: usize) -> (Self, mpsc::Receiver<UsageEvent>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Self { tx }, rx)
    }
}

/// A no-op writer that silently discards all events.
/// Used when no `usage_database_url` is configured.
pub fn noop_writer() -> UsageWriter {
    let (tx, mut rx) = mpsc::channel(1);
    // Spawn a tiny drainer so the channel doesn't back-pressure.
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    UsageWriter { tx }
}

/// Spawn the background flush task and return a `UsageWriter` handle.
///
/// The task collects events into a buffer and flushes to Postgres every
/// `flush_interval` or when the buffer reaches `batch_size`, whichever
/// comes first.
pub fn spawn_writer(
    pool: sqlx::PgPool,
    batch_size: usize,
    flush_interval: Duration,
    buffer_capacity: usize,
) -> UsageWriter {
    let (tx, rx) = mpsc::channel(buffer_capacity);

    tokio::spawn(flush_loop(pool, rx, batch_size, flush_interval));

    UsageWriter { tx }
}

async fn flush_loop(
    pool: sqlx::PgPool,
    mut rx: mpsc::Receiver<UsageEvent>,
    batch_size: usize,
    flush_interval: Duration,
) {
    let mut buffer: Vec<UsageEvent> = Vec::with_capacity(batch_size);
    let mut interval = tokio::time::interval(flush_interval);
    interval.tick().await; // skip the immediate first tick

    loop {
        tokio::select! {
            event = rx.recv() => {
                match event {
                    Some(e) => {
                        buffer.push(e);
                        if buffer.len() >= batch_size {
                            flush(&pool, &mut buffer).await;
                        }
                    }
                    None => {
                        // Channel closed — flush remaining and exit.
                        if !buffer.is_empty() {
                            flush(&pool, &mut buffer).await;
                        }
                        tracing::info!("usage writer shutting down");
                        return;
                    }
                }
            }
            _ = interval.tick() => {
                if !buffer.is_empty() {
                    flush(&pool, &mut buffer).await;
                }
            }
        }
    }
}

async fn flush(pool: &sqlx::PgPool, buffer: &mut Vec<UsageEvent>) {
    let events: Vec<UsageEvent> = std::mem::take(buffer);
    let count = events.len();

    // Filter out events without a client_id (e.g., unauthenticated requests).
    let valid: Vec<&UsageEvent> = events.iter().filter(|e| e.client_id.is_some()).collect();
    if valid.is_empty() {
        return;
    }

    let client_ids: Vec<Uuid> = valid.iter().map(|e| e.client_id.unwrap()).collect();
    let request_ids: Vec<&str> = valid.iter().map(|e| e.request_id.as_str()).collect();
    let models: Vec<&str> = valid.iter().map(|e| e.model.as_str()).collect();
    let providers: Vec<&str> = valid.iter().map(|e| e.provider.as_str()).collect();
    let prompt_tokens: Vec<i32> = valid.iter().map(|e| e.prompt_tokens as i32).collect();
    let completion_tokens: Vec<i32> = valid.iter().map(|e| e.completion_tokens as i32).collect();
    let total_tokens: Vec<i32> = valid
        .iter()
        .map(|e| (e.prompt_tokens + e.completion_tokens) as i32)
        .collect();
    let cache_read_tokens: Vec<i32> = valid.iter().map(|e| e.cache_read_tokens as i32).collect();
    let cache_write_tokens: Vec<i32> = valid.iter().map(|e| e.cache_write_tokens as i32).collect();
    let latency_ms: Vec<Option<i32>> = valid
        .iter()
        .map(|e| e.latency_ms.map(|l| l as i32))
        .collect();
    let requested_models: Vec<Option<&str>> =
        valid.iter().map(|e| e.requested_model.as_deref()).collect();
    let routing_reasons: Vec<Option<&str>> = valid.iter().map(|e| e.routing_reason).collect();
    let classifier_confidences: Vec<Option<f64>> =
        valid.iter().map(|e| e.classifier_confidence).collect();
    let classifier_latency_ms: Vec<Option<i32>> = valid
        .iter()
        .map(|e| e.classifier_latency_ms.map(|l| l as i32))
        .collect();
    let classifier_input_tokens: Vec<Option<i32>> = valid
        .iter()
        .map(|e| e.classifier_input_tokens.map(|t| t as i32))
        .collect();
    let classifier_models: Vec<Option<&str>> = valid
        .iter()
        .map(|e| e.classifier_model.as_deref())
        .collect();

    // The client id comes from the token, and an issuer can send one that does not
    // exist. Without the join, one such row would make the whole batch fail.
    let result = sqlx::query(
        r#"
        INSERT INTO usage_log
            (client_id, request_id, model, provider, prompt_tokens, completion_tokens, total_tokens,
             cache_read_tokens, cache_write_tokens, latency_ms,
             requested_model, routing_reason, classifier_confidence, classifier_latency_ms,
             classifier_input_tokens, classifier_model)
        SELECT u.* FROM UNNEST(
            $1::uuid[], $2::text[], $3::text[], $4::text[],
            $5::int[], $6::int[], $7::int[], $8::int[], $9::int[], $10::int[],
            $11::text[], $12::text[], $13::float8[], $14::int[], $15::int[], $16::text[]
        ) AS u (client_id)
        JOIN clients ON clients.id = u.client_id
        "#,
    )
    .bind(&client_ids)
    .bind(&request_ids)
    .bind(&models)
    .bind(&providers)
    .bind(&prompt_tokens)
    .bind(&completion_tokens)
    .bind(&total_tokens)
    .bind(&cache_read_tokens)
    .bind(&cache_write_tokens)
    .bind(&latency_ms)
    .bind(&requested_models)
    .bind(&routing_reasons)
    .bind(&classifier_confidences)
    .bind(&classifier_latency_ms)
    .bind(&classifier_input_tokens)
    .bind(&classifier_models)
    .execute(pool)
    .await;

    match result {
        Ok(done) => {
            let saved = done.rows_affected();
            let skipped = (valid.len() as u64).saturating_sub(saved);
            if skipped > 0 {
                USAGE_RECORDS_SKIPPED_TOTAL.inc_by(skipped);
                tracing::warn!(
                    skipped,
                    "usage records skipped: the control plane has no client with their client_id"
                );
            }
            tracing::debug!(count = saved, "flushed usage records to database");
        }
        Err(e) => {
            tracing::error!(error = %e, count = count, "failed to flush usage records");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(client_id: Option<Uuid>, request_id: &str) -> UsageEvent {
        UsageEvent {
            client_id,
            request_id: request_id.to_string(),
            model: "gpt-4".to_string(),
            provider: "openai".to_string(),
            prompt_tokens: 100,
            completion_tokens: 50,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            latency_ms: Some(200),
            requested_model: None,
            routing_reason: None,
            classifier_confidence: None,
            classifier_latency_ms: None,
            classifier_input_tokens: None,
            classifier_model: None,
        }
    }

    #[tokio::test]
    async fn noop_writer_does_not_panic() {
        let writer = noop_writer();
        writer.record(event(Some(Uuid::new_v4()), "test"));
        // Give the drainer a moment to consume.
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    #[sqlx::test(migrations = "../ferrox-cp/migrations")]
    #[ignore = "needs PostgreSQL"]
    #[tracing_test::traced_test]
    async fn an_unknown_client_does_not_lose_the_records_of_others(pool: sqlx::PgPool) {
        let mut known = Vec::new();
        for name in ["a", "b"] {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO clients (name, key_prefix, api_key_hash) \
                 VALUES ($1, 'pfx', 'hash') RETURNING id",
            )
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap();
            known.push(id);
        }
        let (a, b) = (Some(known[0]), Some(known[1]));
        let unknown = || Some(Uuid::new_v4());
        let skipped_before = USAGE_RECORDS_SKIPPED_TOTAL.get();

        let mut only_known = vec![event(a, "1")];
        flush(&pool, &mut only_known).await;
        assert_eq!(USAGE_RECORDS_SKIPPED_TOTAL.get(), skipped_before);
        assert!(!logs_contain("usage records skipped"));

        let mut mixed = vec![
            event(a, "2"),
            event(unknown(), "3"),
            event(None, "4"),
            event(b, "5"),
            event(unknown(), "6"),
        ];
        flush(&pool, &mut mixed).await;
        assert_eq!(USAGE_RECORDS_SKIPPED_TOTAL.get(), skipped_before + 2);
        logs_assert(|lines| {
            let logged: Vec<_> = lines
                .iter()
                .filter(|l| l.contains("usage records skipped"))
                .collect();
            let ok = logged.len() == 1 && logged[0].contains("skipped=2");
            ok.then_some(()).ok_or_else(|| format!("{logged:?}"))
        });

        let rows: Vec<(String, Uuid, i32, i32)> = sqlx::query_as(
            "SELECT request_id, client_id, total_tokens, latency_ms FROM usage_log \
             ORDER BY request_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let row = |id: &str, client| (id.to_string(), client, 150, 200);
        assert_eq!(
            rows,
            [row("1", known[0]), row("2", known[0]), row("5", known[1])]
        );
    }
}
