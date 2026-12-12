//! Workload Identity Federation for the Anthropic adapter: exchanges an OIDC
//! identity token, read from a file, for a short-lived Claude API token.
//!
//! An identity token can normally be exchanged only once, which shapes most of
//! this module: the file is reread for every exchange, a token Anthropic has
//! already answered for is never sent again, and an exchange runs in its own
//! task so that a client disconnecting cannot throw its result away.
//!
//! Neither token is ever logged or put in an error: nothing holding one
//! implements `Debug`, and a token endpoint's response body is never reported.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwapOption;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use reqwest::Client;
use reqwest::header::HeaderValue;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use tokio::task::AbortHandle;

use crate::config::FederationConfig;
use crate::error::ProxyError;
use crate::providers::CredentialStats;

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);
/// A token this close to expiry is not used, so it cannot expire on its way to
/// the API. Tokens living under two minutes get a proportionally smaller margin.
const EXPIRY_MARGIN: Duration = Duration::from_secs(30);
/// Pause between early renewal attempts while the current token still works.
const EARLY_RENEWAL_PAUSE: Duration = Duration::from_secs(5);
/// The longest lifetime a federation rule can grant.
const MAX_LIFETIME_SECS: u64 = 24 * 60 * 60;

/// A Claude API token. Deliberately not `Debug`.
pub(super) struct AccessToken {
    /// `Bearer <token>`, marked sensitive.
    authorization: HeaderValue,
    usable_until: Instant,
    renew_from: Instant,
}

impl AccessToken {
    pub(super) fn authorization(&self) -> HeaderValue {
        self.authorization.clone()
    }
}

/// How an exchange attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Success,
    Denied,
    Unreachable,
    InvalidResponse,
    FileError,
    NoUnusedToken,
    Interrupted,
}

impl Outcome {
    const ALL: [Self; 7] = [
        Self::Success,
        Self::Denied,
        Self::Unreachable,
        Self::InvalidResponse,
        Self::FileError,
        Self::NoUnusedToken,
        Self::Interrupted,
    ];

    /// The `result` metric label.
    fn label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Denied => "denied",
            Self::Unreachable => "unreachable",
            Self::InvalidResponse => "invalid_response",
            Self::FileError => "file_error",
            Self::NoUnusedToken => "no_unused_token",
            Self::Interrupted => "interrupted",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Success => "token exchange succeeded",
            Self::Denied => "the token endpoint denied the identity token",
            Self::Unreachable => "the token endpoint could not be reached",
            Self::InvalidResponse => "the token endpoint returned an unusable response",
            Self::FileError => "the identity token file could not be read",
            Self::NoUnusedToken => "the identity token file holds no unused token yet",
            Self::Interrupted => "the token exchange was interrupted",
        }
    }
}

type ExchangeResult = Result<Arc<AccessToken>, Outcome>;
type Exchange = Shared<BoxFuture<'static, ExchangeResult>>;

pub(super) struct FederatedCredential {
    provider: String,
    config: FederationConfig,
    token_url: String,
    client: Client,
    /// Read on every request, so it is lock-free.
    current: ArcSwapOption<AccessToken>,
    /// The latest exchange, which every request needing a token joins while it
    /// runs. Only locked when a token has to be renewed, and never across an
    /// await.
    latest: Mutex<Option<(AbortHandle, Exchange)>>,
    /// The last identity token Anthropic answered for, which must not be sent
    /// again. Only the exchange task touches it.
    spent: Mutex<Option<String>>,
    started: Instant,
    /// Milliseconds after `started` before which no early renewal is attempted.
    next_early_renewal: AtomicU64,
    results: [AtomicU64; Outcome::ALL.len()],
    /// Unix time the current token expires at; 0 before the first exchange.
    expires_at: AtomicU64,
}

#[derive(Serialize)]
struct ExchangeRequest<'a> {
    grant_type: &'static str,
    assertion: &'a str,
    federation_rule_id: &'a str,
    organization_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_account_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct ExchangeResponse {
    access_token: String,
    expires_in: u64,
}

impl FederatedCredential {
    pub(super) fn new(
        provider: &str,
        config: &FederationConfig,
        base_url: &str,
        connect_timeout: Duration,
    ) -> Result<Arc<Self>, anyhow::Error> {
        for (field, value) in [
            ("identity_token_file", Some(&config.identity_token_file)),
            ("federation_rule_id", Some(&config.federation_rule_id)),
            ("organization_id", Some(&config.organization_id)),
            ("service_account_id", config.service_account_id.as_ref()),
            ("workspace_id", config.workspace_id.as_ref()),
        ] {
            if value.is_some_and(|v| v.trim().is_empty()) {
                anyhow::bail!("Anthropic provider '{provider}': federation.{field} is empty");
            }
        }

        // The identity token goes in the request body, which a 307 or 308
        // would replay to whatever host the redirect names.
        let client = Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(EXCHANGE_TIMEOUT)
            .redirect(Policy::none())
            .build()?;

        Ok(Arc::new(Self {
            provider: provider.to_string(),
            config: config.clone(),
            token_url: format!("{base_url}/v1/oauth/token"),
            client,
            current: ArcSwapOption::empty(),
            latest: Mutex::new(None),
            spent: Mutex::new(None),
            started: Instant::now(),
            next_early_renewal: AtomicU64::new(0),
            results: Default::default(),
            expires_at: AtomicU64::new(0),
        }))
    }

    /// A token to send with a request. Waits for an exchange only when there
    /// is no usable token; one that is merely getting old is renewed in the
    /// background while requests keep using it.
    pub(super) async fn token(self: &Arc<Self>) -> Result<Arc<AccessToken>, ProxyError> {
        let now = Instant::now();
        if let Some(token) = self.usable(now) {
            if now >= token.renew_from && self.claim_early_renewal(now) {
                // Dropping the handle does not stop the exchange.
                drop(self.exchange(Some(&token)));
            }
            return Ok(token);
        }
        self.exchange(None)
            .await
            .map_err(|outcome| self.unavailable(outcome.message()))
    }

    /// A different token, after the API answered 401 to `rejected`. Requests
    /// rejected on the same token share one renewal, however late their 401
    /// arrives. The rejected token stays cached: if the 401 was a one-off, the
    /// next request can still use it.
    pub(super) async fn replace(
        self: &Arc<Self>,
        rejected: &Arc<AccessToken>,
    ) -> Result<Arc<AccessToken>, ProxyError> {
        self.exchange(Some(rejected)).await.map_err(|outcome| {
            self.unavailable(&format!(
                "the API rejected the access token, and it could not be replaced: {}",
                outcome.message()
            ))
        })
    }

    pub(super) fn unavailable(&self, message: &str) -> ProxyError {
        ProxyError::CredentialUnavailable {
            provider: self.provider.clone(),
            message: message.to_string(),
        }
    }

    pub(super) fn stats(&self) -> CredentialStats {
        let expires_at = self.expires_at.load(Ordering::Relaxed);
        CredentialStats {
            exchanges: Outcome::ALL
                .iter()
                .map(|o| (o.label(), self.results[*o as usize].load(Ordering::Relaxed)))
                .collect(),
            expires_at: (expires_at > 0).then_some(expires_at),
        }
    }

    fn usable(&self, now: Instant) -> Option<Arc<AccessToken>> {
        self.current
            .load_full()
            .filter(|token| now < token.usable_until)
    }

    /// Whether this caller is the one to start the next early renewal.
    fn claim_early_renewal(&self, now: Instant) -> bool {
        let now = millis(now.duration_since(self.started));
        let next = self.next_early_renewal.load(Ordering::Relaxed);
        now >= next
            && self
                .next_early_renewal
                .compare_exchange(
                    next,
                    now.saturating_add(millis(EARLY_RENEWAL_PAUSE)),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
    }

    /// Join the exchange in progress, or start one. Resolves at once when
    /// another request has already replaced `stale`.
    fn exchange(self: &Arc<Self>, stale: Option<&Arc<AccessToken>>) -> Exchange {
        let mut latest = lock(&self.latest);
        if let Some((task, exchange)) = latest.as_ref()
            && !task.is_finished()
        {
            return exchange.clone();
        }
        // Checked after that: an exchange publishes its token before it ends.
        if let Some(token) = self.usable(Instant::now())
            && !stale.is_some_and(|stale| Arc::ptr_eq(stale, &token))
        {
            return futures::future::ready(Ok(token)).boxed().shared();
        }

        let this = Arc::clone(self);
        // Outside the task, so that one dropped before it runs is counted too.
        let mut count = CountOnDrop {
            credential: Arc::clone(self),
            outcome: Outcome::Interrupted,
        };
        let task = tokio::spawn(async move {
            let result = this.run_exchange().await;
            count.ended(result.as_ref().err().copied().unwrap_or(Outcome::Success));
            result
        });
        let handle = task.abort_handle();
        let exchange = task
            .map(|joined| joined.unwrap_or(Err(Outcome::Interrupted)))
            .boxed()
            .shared();
        *latest = Some((handle, exchange.clone()));
        exchange
    }

    async fn run_exchange(&self) -> ExchangeResult {
        let identity_token = match tokio::fs::read_to_string(&self.config.identity_token_file).await
        {
            Ok(contents) if !contents.trim().is_empty() => contents.trim().to_string(),
            Ok(_) => {
                tracing::warn!(provider = %self.provider, "Identity token file is empty");
                return Err(Outcome::FileError);
            }
            Err(e) => {
                tracing::warn!(
                    provider = %self.provider,
                    error = %e,
                    "Could not read the identity token file"
                );
                return Err(Outcome::FileError);
            }
        };
        if lock(&self.spent).as_deref() == Some(identity_token.as_str()) {
            tracing::debug!(
                provider = %self.provider,
                "Identity token was already used; waiting for the file to be rotated"
            );
            return Err(Outcome::NoUnusedToken);
        }

        let response = self
            .client
            .post(&self.token_url)
            .json(&ExchangeRequest {
                grant_type: GRANT_TYPE,
                assertion: &identity_token,
                federation_rule_id: &self.config.federation_rule_id,
                organization_id: &self.config.organization_id,
                service_account_id: self.config.service_account_id.as_deref(),
                workspace_id: self.config.workspace_id.as_deref(),
            })
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(provider = %self.provider, error = %e, "Token exchange failed");
                Outcome::Unreachable
            })?;

        let status = response.status();
        // Anthropic did not evaluate the identity token, so it is still good.
        if status.is_server_error() || matches!(status.as_u16(), 408 | 429) {
            self.warn_refused(&response);
            return Err(Outcome::Unreachable);
        }
        *lock(&self.spent) = Some(identity_token);
        if !status.is_success() {
            self.warn_refused(&response);
            return Err(Outcome::Denied);
        }

        let token = response
            .json::<ExchangeResponse>()
            .await
            .ok()
            .and_then(|r| self.publish(&r));
        token.ok_or_else(|| {
            tracing::warn!(
                provider = %self.provider,
                "Token endpoint returned an unusable response"
            );
            Outcome::InvalidResponse
        })
    }

    /// Cache a newly issued token, or `None` when the response is unusable.
    fn publish(&self, response: &ExchangeResponse) -> Option<Arc<AccessToken>> {
        if response.access_token.is_empty() || response.expires_in == 0 {
            return None;
        }
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {}", response.access_token)).ok()?;
        authorization.set_sensitive(true);

        let lifetime = Duration::from_secs(response.expires_in.min(MAX_LIFETIME_SECS));
        let now = Instant::now();
        let token = Arc::new(AccessToken {
            authorization,
            usable_until: now + lifetime - EXPIRY_MARGIN.min(lifetime / 4),
            renew_from: now + lifetime / 2,
        });
        self.current.store(Some(Arc::clone(&token)));

        let unix_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        self.expires_at
            .store((unix_now + lifetime).as_secs(), Ordering::Relaxed);
        tracing::info!(
            provider = %self.provider,
            expires_in_secs = lifetime.as_secs(),
            "Obtained a federated access token"
        );
        Some(token)
    }

    /// The API answered 401 to a token this credential issued.
    pub(super) fn warn_rejected(&self, response: &reqwest::Response) {
        tracing::warn!(
            provider = %self.provider,
            status = response.status().as_u16(),
            request_id = request_id(response),
            "The API rejected a federated access token"
        );
    }

    /// Anthropic's denials are opaque by design; the request id is what finds
    /// the reason in the Claude Console. The body is never read or logged.
    fn warn_refused(&self, response: &reqwest::Response) {
        tracing::warn!(
            provider = %self.provider,
            status = response.status().as_u16(),
            request_id = request_id(response),
            "Token endpoint refused the exchange"
        );
    }
}

fn request_id(response: &reqwest::Response) -> &str {
    response
        .headers()
        .get("request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

/// Counts an exchange when it ends, including one cut short by a panic or a
/// shutdown.
struct CountOnDrop {
    credential: Arc<FederatedCredential>,
    outcome: Outcome,
}

impl CountOnDrop {
    /// A method, so that the exchange task captures the whole guard. Setting
    /// the field there would capture a copy of just that field.
    fn ended(&mut self, outcome: Outcome) {
        self.outcome = outcome;
    }
}

impl Drop for CountOnDrop {
    fn drop(&mut self) {
        self.credential.results[self.outcome as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// The guarded values are replaced whole, so a panic cannot leave them
/// half-written and a poisoned lock is safe to use.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

// Driven through the real adapter against a mock of both endpoints, because
// what matters is which requests reach Anthropic and with which token.
#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::config::{DefaultsConfig, ProviderConfig};
    use crate::providers::ProviderAdapter;
    use crate::providers::anthropic::AnthropicAdapter;
    use crate::types::ChatCompletionRequest;

    struct TokenFile(PathBuf);

    impl TokenFile {
        fn new(token: &str) -> Self {
            let file = Self(std::env::temp_dir().join(format!("ferrox-{}", uuid::Uuid::new_v4())));
            file.rotate(token);
            file
        }

        fn rotate(&self, token: &str) {
            std::fs::write(&self.0, format!("{token}\n")).unwrap();
        }
    }

    impl Drop for TokenFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn provider_config(base_url: &str, extra: Value) -> ProviderConfig {
        let mut cfg = json!({"name": "claude", "type": "anthropic", "base_url": base_url});
        cfg.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(cfg).unwrap()
    }

    fn federation(file: &TokenFile) -> Value {
        json!({"federation": {
            "identity_token_file": file.0.to_str().unwrap(),
            "federation_rule_id": "fdrl_1",
            "organization_id": "org-1",
            "workspace_id": "wrkspc_1",
        }})
    }

    fn adapter(server: &MockServer, file: &TokenFile) -> Arc<AnthropicAdapter> {
        let cfg = provider_config(&server.uri(), federation(file));
        Arc::new(AnthropicAdapter::new(&cfg, &DefaultsConfig::default()).unwrap())
    }

    fn request() -> ChatCompletionRequest {
        serde_json::from_value(json!({
            "model": "m", "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap()
    }

    async fn chat(adapter: &AnthropicAdapter) -> Result<(), ProxyError> {
        adapter.chat(&request(), "claude-x").await.map(|_| ())
    }

    fn assert_unavailable(result: Result<(), ProxyError>) -> String {
        match result {
            Err(e @ ProxyError::CredentialUnavailable { .. }) => e.to_string(),
            other => panic!("expected CredentialUnavailable, got {other:?}"),
        }
    }

    /// Issues `access-for-<identity token>`.
    async fn mount_exchange(server: &MockServer, expires_in: u64, delay: Duration) {
        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .respond_with(move |req: &Request| {
                let body: Value = req.body_json().unwrap();
                ResponseTemplate::new(200)
                    .set_delay(delay)
                    .set_body_json(json!({
                        "access_token": format!("access-for-{}", body["assertion"].as_str().unwrap()),
                        "token_type": "Bearer",
                        "expires_in": expires_in,
                        "scope": "workspace:developer",
                        // Undocumented fields the live endpoint also returns.
                        "next_challenge": "",
                        "next_challenge_expires_in": 0,
                    }))
            })
            .mount(server)
            .await;
    }

    async fn mount_exchange_status(server: &MockServer, status: u16) {
        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("request-id", "req_42")
                    // A hostile endpoint echoing the token back.
                    .set_body_string("denied identity-1"),
            )
            .mount(server)
            .await;
    }

    async fn mount_messages(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg", "model": "m", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "hello"}],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            })))
            .mount(server)
            .await;
    }

    async fn mount_rejection_of(server: &MockServer, token: &str) {
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", bearer(token).as_str()))
            .respond_with(ResponseTemplate::new(401).insert_header("request-id", "req_rejected"))
            .with_priority(1)
            .mount(server)
            .await;
    }

    fn bearer(token: &str) -> String {
        format!("Bearer {token}")
    }

    async fn requests_to(server: &MockServer, endpoint: &str) -> Vec<Request> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.url.path() == endpoint)
            .collect()
    }

    /// The identity tokens sent to the token endpoint, in order.
    async fn exchanged(server: &MockServer) -> Vec<String> {
        requests_to(server, "/v1/oauth/token")
            .await
            .iter()
            .map(|r| {
                let body: Value = r.body_json().unwrap();
                body["assertion"].as_str().unwrap().to_string()
            })
            .collect()
    }

    /// The bearer values sent to the Messages API, in order.
    async fn bearers(server: &MockServer) -> Vec<String> {
        requests_to(server, "/v1/messages")
            .await
            .iter()
            .map(|r| r.headers["authorization"].to_str().unwrap().to_string())
            .collect()
    }

    fn count(adapter: &AnthropicAdapter, result: &str) -> u64 {
        let stats = adapter.credential_stats().unwrap();
        stats
            .exchanges
            .iter()
            .find(|(label, _)| *label == result)
            .unwrap()
            .1
    }

    async fn eventually(mut done: impl AsyncFnMut() -> bool) {
        for _ in 0..200 {
            if done().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not met in time");
    }

    #[tokio::test]
    async fn exchanges_the_identity_token_once_and_sends_the_access_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .and(body_partial_json(json!({
                "grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer",
                "assertion": "identity-1",
                "federation_rule_id": "fdrl_1",
                "organization_id": "org-1",
                "workspace_id": "wrkspc_1",
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": "access", "expires_in": 600})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_messages(&server).await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);
        assert_eq!(adapter.credential_stats().unwrap().expires_at, None);

        chat(&adapter).await.unwrap();
        assert!(adapter.chat_stream(&request(), "claude-x").await.is_ok());
        let req = request();
        assert!(adapter.anthropic_messages(&req, "claude-x").await.is_ok());
        let stream = adapter.anthropic_messages_stream(&req, "claude-x").await;
        assert!(stream.is_ok());

        assert_eq!(bearers(&server).await, vec![bearer("access"); 4]);
        for r in requests_to(&server, "/v1/messages").await {
            assert!(!r.headers.contains_key("x-api-key"));
        }
        // An unset optional field is left out, not sent as null.
        let body: Value = requests_to(&server, "/v1/oauth/token").await[0]
            .body_json()
            .unwrap();
        assert!(body.get("service_account_id").is_none());
        assert_eq!(count(&adapter, "success"), 1);
        assert!(adapter.credential_stats().unwrap().expires_at.is_some());
    }

    #[tokio::test]
    async fn a_static_key_is_sent_as_before() {
        let server = MockServer::start().await;
        mount_messages(&server).await;
        let cfg = provider_config(&server.uri(), json!({"api_key": "sk-1"}));
        let adapter = AnthropicAdapter::new(&cfg, &DefaultsConfig::default()).unwrap();

        chat(&adapter).await.unwrap();

        let sent = &requests_to(&server, "/v1/messages").await[0];
        assert_eq!(sent.headers["x-api-key"], "sk-1");
        assert!(!sent.headers.contains_key("authorization"));
        assert!(adapter.credential_stats().is_none());
    }

    #[tokio::test]
    async fn a_static_keys_401_is_still_the_upstreams_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
            .expect(1)
            .mount(&server)
            .await;
        let cfg = provider_config(&server.uri(), json!({"api_key": "sk-1"}));
        let adapter = AnthropicAdapter::new(&cfg, &DefaultsConfig::default()).unwrap();

        assert!(matches!(
            chat(&adapter).await,
            Err(ProxyError::ProviderError { status: 401, .. })
        ));
    }

    #[test]
    fn exactly_one_credential_is_required() {
        let file = TokenFile::new("identity-1");
        let build = |extra: Value| {
            AnthropicAdapter::new(
                &provider_config("http://unused", extra),
                &DefaultsConfig::default(),
            )
            .err()
            .map(|e| e.to_string())
        };

        let mut both = federation(&file);
        both["api_key"] = json!("k");
        assert!(build(both).unwrap().contains("use exactly one"));
        assert!(build(json!({})).unwrap().contains("requires api_key or"));
        let mut empty = federation(&file);
        empty["federation"]["organization_id"] = json!("");
        assert!(
            build(empty)
                .unwrap()
                .contains("federation.organization_id is empty")
        );
        assert_eq!(build(federation(&file)), None);
        assert_eq!(build(json!({"api_key": "k"})), None);
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_exchange() {
        let server = MockServer::start().await;
        mount_exchange(&server, 600, Duration::from_millis(50)).await;
        mount_messages(&server).await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);

        let results = futures::future::join_all((0..20).map(|_| chat(&adapter))).await;

        assert!(results.iter().all(Result::is_ok));
        assert_eq!(exchanged(&server).await, ["identity-1"]);
    }

    #[tokio::test]
    async fn renews_early_in_the_background_with_the_rotated_token() {
        let server = MockServer::start().await;
        // Old enough to renew after 4s, usable until 6s.
        mount_exchange(&server, 8, Duration::ZERO).await;
        mount_messages(&server).await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);
        chat(&adapter).await.unwrap();

        file.rotate("identity-2");
        tokio::time::sleep(Duration::from_millis(4100)).await;
        chat(&adapter).await.unwrap();
        eventually(async || count(&adapter, "success") == 2).await;
        chat(&adapter).await.unwrap();

        assert_eq!(exchanged(&server).await, ["identity-1", "identity-2"]);
        assert_eq!(
            bearers(&server).await,
            [
                bearer("access-for-identity-1"),
                bearer("access-for-identity-1"),
                bearer("access-for-identity-2")
            ],
            "the request that starts a renewal does not wait for it"
        );
    }

    #[tokio::test]
    async fn a_failed_early_renewal_keeps_the_token_until_it_expires() {
        let server = MockServer::start().await;
        mount_exchange(&server, 8, Duration::ZERO).await;
        mount_messages(&server).await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);
        chat(&adapter).await.unwrap();

        // The file is not rotated, so there is nothing to renew with.
        tokio::time::sleep(Duration::from_millis(4100)).await;
        chat(&adapter).await.unwrap();
        eventually(async || count(&adapter, "no_unused_token") == 1).await;
        chat(&adapter).await.unwrap();
        assert_eq!(
            count(&adapter, "no_unused_token"),
            1,
            "early renewals are spaced out"
        );

        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert_unavailable(chat(&adapter).await);
        assert_eq!(exchanged(&server).await, ["identity-1"], "never resent");

        file.rotate("identity-2");
        chat(&adapter).await.unwrap();
    }

    #[tokio::test]
    async fn a_denied_identity_token_is_not_sent_again() {
        let server = MockServer::start().await;
        mount_exchange_status(&server, 401).await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);

        assert_unavailable(chat(&adapter).await);
        assert_unavailable(chat(&adapter).await);

        assert_eq!(exchanged(&server).await, ["identity-1"]);
        assert_eq!(count(&adapter, "denied"), 1);
        assert_eq!(count(&adapter, "no_unused_token"), 1);
        assert!(requests_to(&server, "/v1/messages").await.is_empty());
    }

    #[tokio::test]
    async fn an_outage_leaves_the_identity_token_usable() {
        for status in [429, 503] {
            let server = MockServer::start().await;
            mount_exchange_status(&server, status).await;
            let file = TokenFile::new("identity-1");
            let adapter = adapter(&server, &file);
            assert_unavailable(chat(&adapter).await);
            assert_eq!(count(&adapter, "unreachable"), 1);

            server.reset().await;
            mount_exchange(&server, 600, Duration::ZERO).await;
            mount_messages(&server).await;
            chat(&adapter).await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_unreachable_endpoint_or_missing_file_is_unavailable() {
        let file = TokenFile::new("identity-1");
        let cfg = provider_config("http://127.0.0.1:1", federation(&file));
        let adapter = AnthropicAdapter::new(&cfg, &DefaultsConfig::default()).unwrap();
        assert_unavailable(chat(&adapter).await);
        assert_eq!(count(&adapter, "unreachable"), 1);

        std::fs::remove_file(&file.0).unwrap();
        assert_unavailable(chat(&adapter).await);
        assert_eq!(count(&adapter, "file_error"), 1);
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let server = MockServer::start().await;
        let elsewhere = MockServer::start().await;
        Mock::given(path("/v1/oauth/token"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/steal", elsewhere.uri())),
            )
            .mount(&server)
            .await;
        let file = TokenFile::new("identity-1");

        assert_unavailable(chat(&adapter(&server, &file)).await);
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_upstream_401_renews_and_retries_once() {
        let server = MockServer::start().await;
        mount_exchange(&server, 600, Duration::ZERO).await;
        mount_messages(&server).await;
        mount_rejection_of(&server, "access-for-identity-1").await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);

        // Only the spent identity token is there, so there is no second try.
        let error = assert_unavailable(chat(&adapter).await);
        assert!(error.contains("rejected the access token"), "{error}");
        assert_eq!(bearers(&server).await.len(), 1);

        file.rotate("identity-2");
        chat(&adapter).await.unwrap();
        assert_eq!(
            bearers(&server).await[1..],
            [
                bearer("access-for-identity-1"),
                bearer("access-for-identity-2")
            ]
        );
    }

    #[tokio::test]
    async fn requests_rejected_on_the_same_token_share_one_renewal() {
        let server = MockServer::start().await;
        mount_exchange(&server, 600, Duration::ZERO).await;
        mount_messages(&server).await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);
        chat(&adapter).await.unwrap();

        // Both requests carry the first token; the second one's 401 arrives
        // long after the first has renewed.
        let rejections = std::sync::atomic::AtomicU64::new(0);
        Mock::given(path("/v1/messages"))
            .and(header(
                "authorization",
                bearer("access-for-identity-1").as_str(),
            ))
            .respond_with(move |_: &Request| {
                let nth = rejections.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(401).set_delay(Duration::from_millis(300 * nth))
            })
            .with_priority(1)
            .mount(&server)
            .await;
        file.rotate("identity-2");

        let (first, second) = futures::join!(chat(&adapter), chat(&adapter));

        first.unwrap();
        second.unwrap();
        assert_eq!(exchanged(&server).await, ["identity-1", "identity-2"]);
        assert_eq!(count(&adapter, "no_unused_token"), 0);
    }

    #[tokio::test]
    async fn a_second_401_is_not_retried_or_passed_on() {
        let server = MockServer::start().await;
        mount_exchange(&server, 600, Duration::ZERO).await;
        mount_messages(&server).await;
        mount_rejection_of(&server, "access-for-identity-1").await;
        mount_rejection_of(&server, "access-for-identity-2").await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);
        assert_unavailable(chat(&adapter).await);

        file.rotate("identity-2");
        assert_unavailable(chat(&adapter).await);

        assert_eq!(bearers(&server).await.len(), 3);
        assert_eq!(exchanged(&server).await, ["identity-1", "identity-2"]);
    }

    #[tokio::test]
    async fn a_disconnecting_client_does_not_waste_the_exchange() {
        let server = MockServer::start().await;
        mount_exchange(&server, 600, Duration::from_millis(100)).await;
        mount_messages(&server).await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);

        let cancelled = tokio::time::timeout(Duration::from_millis(30), chat(&adapter)).await;
        assert!(cancelled.is_err(), "dropped while the exchange was running");

        chat(&adapter).await.unwrap();
        assert_eq!(exchanged(&server).await, ["identity-1"]);
    }

    #[test]
    fn an_exchange_cut_short_is_counted_and_can_be_followed_by_another() {
        let file = TokenFile::new("identity-1");
        let cfg = provider_config("http://unused", federation(&file));
        let credential = FederatedCredential::new(
            "claude",
            cfg.federation.as_ref().unwrap(),
            "http://127.0.0.1:1",
            Duration::from_secs(1),
        )
        .unwrap();

        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        // Dropping the runtime drops the exchange before it has finished.
        let first = runtime();
        let running = {
            let _context = first.enter();
            credential.exchange(None)
        };
        drop(first);
        let second = runtime();
        assert_eq!(second.block_on(running).err(), Some(Outcome::Interrupted));
        assert!(
            credential.stats().exchanges.contains(&("interrupted", 1)),
            "{:?}",
            credential.stats()
        );

        let retried = second.block_on(async { credential.exchange(None).await });
        assert_eq!(retried.err(), Some(Outcome::Unreachable));
    }

    /// Collects everything logged on this thread, at every level.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn tokens_never_reach_logs_or_errors() {
        let logs = Logs::default();
        let writer = logs.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(move || writer.clone())
                .finish(),
        );
        let server = MockServer::start().await;
        mount_exchange_status(&server, 401).await;
        let file = TokenFile::new("identity-1");
        let adapter = adapter(&server, &file);
        let error = assert_unavailable(chat(&adapter).await);

        server.reset().await;
        mount_exchange(&server, 600, Duration::ZERO).await;
        mount_rejection_of(&server, "access-for-identity-2").await;
        file.rotate("identity-2");
        let rejected = assert_unavailable(chat(&adapter).await);

        let logged = String::from_utf8(lock(&logs.0).clone()).unwrap();
        // The mock server logs the requests it receives; only this crate and
        // its HTTP client are under test.
        let logged: Vec<&str> = logged.lines().filter(|l| !l.contains("wiremock")).collect();
        let logged = logged.join("\n");
        assert!(logged.contains("req_42"), "the refused exchange is logged");
        assert!(logged.contains("req_rejected"), "the API's 401 is logged");
        for text in [&logged, &error, &rejected] {
            assert!(!text.contains("identity-"), "{text}");
            assert!(!text.contains("access-for"), "{text}");
        }
    }
}
