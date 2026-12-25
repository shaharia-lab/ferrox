//! How a failed Bedrock call is classified (`sdk_err`), through the real
//! adapter against a mock Bedrock endpoint (`aws.endpoint_url`, static
//! credentials) where the failure can be produced on the wire, and on
//! hand-built SDK errors where it cannot (timeouts, build failures).

use aws_config::identity::IdentityCache;
use aws_credential_types::credential_fn::provide_credentials_fn;
use aws_credential_types::provider::SharedCredentialsProvider;
use aws_sdk_bedrockruntime::config::http::HttpResponse;
use aws_sdk_bedrockruntime::error::{ConnectorError, SdkError};
use aws_sdk_bedrockruntime::operation::converse::ConverseError;
use aws_smithy_types::body::SdkBody;
use futures::StreamExt as _;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

const PROVIDER: &str = "bedrock-test";
/// Must not appear in any error.
const PROMPT: &str = "a private prompt";
const MODEL: &str = "anthropic.claude-3-haiku-20240307-v1:0";

async fn adapter(endpoint: &str) -> BedrockAdapter {
    adapter_with(endpoint, serde_json::json!(null)).await
}

async fn adapter_with(endpoint: &str, timeouts: Value) -> BedrockAdapter {
    let cfg: ProviderConfig = serde_json::from_value(serde_json::json!({
        "name": PROVIDER,
        "type": "bedrock",
        "timeouts": timeouts,
        "aws": {
            "region": "us-east-1",
            "endpoint_url": endpoint,
            "auth": {"access_key_id": "AKIDTEST", "secret_access_key": "secret"},
        },
    }))
    .unwrap();
    BedrockAdapter::new(&cfg, &DefaultsConfig::default())
        .await
        .unwrap()
}

fn request() -> ChatCompletionRequest {
    serde_json::from_value(serde_json::json!({
        "model": "claude",
        "messages": [{"role": "user", "content": PROMPT}],
    }))
    .unwrap()
}

/// A Bedrock (restJson1) error response: the modeled type in
/// `x-amzn-errortype`, its message in the body.
fn bedrock_error(status: u16, error_type: &str, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .insert_header("x-amzn-errortype", error_type)
        .insert_header("x-amzn-requestid", "req-42")
        .insert_header("content-type", "application/json")
        .set_body_json(serde_json::json!({ "message": message }))
}

/// A mock Bedrock that answers every request with `response`, and must be
/// called exactly once: the SDK's own retries are off.
async fn upstream(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex("^/model/.+/converse(-stream)?$"))
        .respond_with(response)
        .expect(1)
        .mount(&server)
        .await;
    server
}

async fn chat_error(server: &MockServer) -> ProxyError {
    adapter(&server.uri())
        .await
        .chat(&request(), MODEL)
        .await
        .expect_err("the mock only answers with errors")
}

async fn stream_error(server: &MockServer) -> ProxyError {
    match adapter(&server.uri())
        .await
        .chat_stream(&request(), MODEL)
        .await
    {
        Ok(_) => panic!("the mock only answers with errors"),
        Err(e) => e,
    }
}

fn assert_provider_error(e: &ProxyError, want_status: u16, want_in_message: &str) {
    match e {
        ProxyError::ProviderError {
            provider,
            status,
            message,
            ..
        } => {
            assert_eq!(provider, PROVIDER);
            assert_eq!(*status, want_status, "{message}");
            assert!(
                message.contains(want_in_message),
                "modeled message lost: {message}"
            );
        }
        other => panic!("expected ProviderError {want_status}, got {other:?}"),
    }
}

#[tokio::test]
async fn service_errors_keep_their_status_and_modeled_message() {
    for (status, error_type, message) in [
        (429, "ThrottlingException", "Too many requests, please wait"),
        (503, "ServiceUnavailableException", "Bedrock is unavailable"),
        (500, "InternalServerException", "Internal failure"),
        (
            403,
            "AccessDeniedException",
            "You don't have access to the model",
        ),
        (
            400,
            "ValidationException",
            "The model returned an invalid input",
        ),
        (404, "ResourceNotFoundException", "Model not found"),
    ] {
        let server = upstream(bedrock_error(status, error_type, message)).await;
        let e = chat_error(&server).await;
        assert_provider_error(&e, status, error_type);
        assert_provider_error(&e, status, message);
        let text = e.to_string();
        assert_eq!(text.matches(message).count(), 1, "{text}");
        assert!(text.ends_with("(request id req-42)"), "{text}");
    }
}

#[tokio::test]
async fn stream_service_errors_before_the_stream_starts_keep_their_status() {
    for (status, error_type, message) in [
        (429, "ThrottlingException", "Too many requests, please wait"),
        (503, "ServiceUnavailableException", "Bedrock is unavailable"),
        (
            400,
            "ValidationException",
            "The model returned an invalid input",
        ),
    ] {
        let server = upstream(bedrock_error(status, error_type, message)).await;
        let e = stream_error(&server).await;
        assert_provider_error(&e, status, message);
    }
}

#[tokio::test]
async fn retry_after_is_kept() {
    let throttled = bedrock_error(429, "ThrottlingException", "slow down");
    let server = upstream(throttled.insert_header("retry-after", "7")).await;
    match chat_error(&server).await {
        ProxyError::ProviderError { retry_after, .. } => {
            assert_eq!(retry_after, Some(Duration::from_secs(7)));
        }
        other => panic!("expected ProviderError, got {other:?}"),
    }
}

#[tokio::test]
async fn unreadable_error_response_keeps_its_status() {
    let server = upstream(ResponseTemplate::new(502).set_body_string("<html>bad gateway")).await;
    match chat_error(&server).await {
        ProxyError::ProviderError {
            provider, status, ..
        } => {
            assert_eq!(provider, PROVIDER);
            assert_eq!(status, 502);
        }
        other => panic!("expected ProviderError 502, got {other:?}"),
    }
}

#[tokio::test]
async fn refused_connection_is_a_retryable_502() {
    // A port nothing listens on: bind, read the port, close.
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let e = adapter(&format!("http://{addr}"))
        .await
        .chat(&request(), MODEL)
        .await
        .expect_err("nothing listens there");
    match e {
        ProxyError::ProviderError {
            provider, status, ..
        } => {
            assert_eq!(provider, PROVIDER);
            assert_eq!(status, 502);
        }
        other => panic!("expected ProviderError 502, got {other:?}"),
    }
}

#[tokio::test]
async fn sdk_retries_are_disabled() {
    let client = adapter("http://127.0.0.1:1").await.client;
    let retry = client
        .config()
        .retry_config()
        .expect("the client carries a retry config");
    assert_eq!(retry.max_attempts(), 1);
}

#[tokio::test]
async fn configured_timeouts_reach_the_client() {
    let timeouts = serde_json::json!({"connect_secs": 3, "ttfb_secs": 7});
    let configured = adapter_with("http://127.0.0.1:1", timeouts).await;
    let default = adapter("http://127.0.0.1:1").await;
    for (adapter, connect, ttfb) in [(configured, 3, 7), (default, 10, 60)] {
        let config = adapter.client.config().timeout_config().unwrap();
        assert_eq!(config.connect_timeout(), Some(Duration::from_secs(connect)));
        assert_eq!(
            config.operation_timeout(),
            Some(Duration::from_secs(ttfb + 3600))
        );
        assert_eq!(adapter.limits.ttfb, Some(Duration::from_secs(ttfb)));
    }
}

#[tokio::test]
async fn a_stream_that_does_not_start_in_time_is_an_upstream_timeout() {
    let server = upstream(ResponseTemplate::new(200).set_delay(Duration::from_secs(30))).await;
    let adapter = adapter_with(&server.uri(), serde_json::json!({"ttfb_secs": 1})).await;
    let started = std::time::Instant::now();
    let e = adapter
        .chat_stream(&request(), MODEL)
        .await
        .err()
        .expect("the endpoint does not answer in time");
    assert!(matches!(e, ProxyError::UpstreamTimeout(_)), "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn a_whole_answer_may_take_longer_than_ttfb() {
    let server = upstream(
        ResponseTemplate::new(200)
            .set_delay(Duration::from_millis(1500))
            .set_body_json(serde_json::json!({
                "output": {"message": {"role": "assistant", "content": [{"text": "hi"}]}},
                "stopReason": "end_turn",
                "usage": {"inputTokens": 1, "outputTokens": 1, "totalTokens": 2},
                "metrics": {"latencyMs": 1}
            })),
    )
    .await;
    adapter_with(&server.uri(), serde_json::json!({"ttfb_secs": 1}))
        .await
        .chat(&request(), MODEL)
        .await
        .expect("a slow answer is not cut off");
}

/// An endpoint that starts an event stream, sends no event, and closes it
/// after `open_for`.
async fn silent_stream(open_for: Duration) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = socket.read(&mut [0; 8192]).await.unwrap();
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/vnd.amazon.eventstream\r\n\
                  connection: close\r\n\r\n",
            )
            .await
            .unwrap();
        tokio::time::sleep(open_for).await;
    });
    endpoint
}

#[tokio::test]
async fn a_started_stream_may_run_longer_than_ttfb() {
    let endpoint = silent_stream(Duration::from_millis(2500)).await;
    let mut stream = adapter_with(&endpoint, serde_json::json!({"ttfb_secs": 1}))
        .await
        .chat_stream(&request(), MODEL)
        .await
        .expect("the stream starts in time");
    let last = stream.next().await.expect("the final chunk");
    assert!(last.is_ok(), "{last:?}");
}

#[tokio::test]
async fn a_stream_that_goes_silent_is_an_upstream_timeout() {
    let endpoint = silent_stream(Duration::from_secs(30)).await;
    let mut stream = adapter_with(&endpoint, serde_json::json!({"idle_secs": 1}))
        .await
        .chat_stream(&request(), MODEL)
        .await
        .expect("the stream starts");
    let first = stream.next().await.expect("the stream yields an item");
    assert!(
        matches!(first, Err(ProxyError::UpstreamTimeout(_))),
        "{first:?}"
    );
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn stream_errors_after_the_stream_started_are_unchanged() {
    // A 200 whose body is not an event stream: the request succeeded, and the
    // failure is read inside the stream, which keeps mapping to `AwsError`.
    let server = upstream(
        ResponseTemplate::new(200)
            .insert_header("content-type", "application/vnd.amazon.eventstream")
            .set_body_bytes(b"not an event stream".to_vec()),
    )
    .await;
    let mut stream = adapter(&server.uri())
        .await
        .chat_stream(&request(), MODEL)
        .await
        .expect("the stream starts");
    let first = stream.next().await.expect("the stream yields an item");
    assert!(matches!(first, Err(ProxyError::AwsError(_))), "{first:?}");
}

// ── Failures that cannot be produced on the wire ────────────────────────────

fn map(e: SdkError<ConverseError>) -> ProxyError {
    sdk_err(PROVIDER, e)
}

/// Neither limit runs on after the stream has started. Nothing is read
/// meanwhile, so `idle_secs` stays out of it.
#[tokio::test]
async fn a_started_stream_may_run_longer_than_both_limits() {
    let endpoint = silent_stream(Duration::from_millis(2500)).await;
    let limits = serde_json::json!({"ttfb_secs": 1, "idle_secs": 1});
    let mut stream = adapter_with(&endpoint, limits)
        .await
        .chat_stream(&request(), MODEL)
        .await
        .expect("the stream starts in time");
    tokio::time::sleep(Duration::from_millis(3000)).await;
    let last = stream.next().await.expect("the final chunk");
    assert!(last.is_ok(), "{last:?}");
}

/// An override without any timeout would turn off the client's own.
#[test]
fn a_ttfb_of_zero_keeps_the_client_timeouts() {
    let limits = |ttfb_secs, idle_secs| {
        StreamLimits::from(&TimeoutsConfig {
            ttfb_secs,
            idle_secs,
            ..TimeoutsConfig::default()
        })
    };
    assert!(start_timeout(limits(0, 0)).is_none());
    assert!(start_timeout(limits(0, 5)).is_none());
    let timeout = start_timeout(limits(7, 5)).unwrap();
    assert_eq!(timeout.read_timeout(), Some(Duration::from_secs(7)));
}

/// An endpoint that starts a response with this status line and never
/// finishes it.
async fn stalled_response(status: &'static str) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = socket.read(&mut [0; 16384]).await.unwrap();
        let head = format!("HTTP/1.1 {status}\r\nretry-after: 7\r\ncontent-length: 100\r\n\r\n{{");
        socket.write_all(head.as_bytes()).await.unwrap();
        std::future::pending::<()>().await;
    });
    endpoint
}

#[tokio::test]
async fn an_error_response_that_stalls_keeps_its_status() {
    let request = request();
    for ttfb_secs in [0, 1] {
        for streaming in [true, false] {
            let limits = serde_json::json!({"ttfb_secs": ttfb_secs, "idle_secs": 1});
            let adapter =
                adapter_with(&stalled_response("503 Service Unavailable").await, limits).await;
            let answer = async {
                match streaming {
                    true => adapter.chat_stream(&request, MODEL).await.err(),
                    false => adapter.chat(&request, MODEL).await.err(),
                }
            };
            let e = tokio::time::timeout(Duration::from_secs(10), answer)
                .await
                .expect("the request ends")
                .unwrap();
            assert!(
                matches!(
                    e,
                    ProxyError::ProviderError {
                        status: 503,
                        retry_after: Some(wait),
                        ..
                    } if wait == Duration::from_secs(7)
                ),
                "ttfb_secs {ttfb_secs}, streaming {streaming}: {e:?}"
            );
        }
    }
}

/// As when it does not stall: not a success, so a bad gateway.
#[tokio::test]
async fn a_redirect_that_stalls_is_a_502() {
    let limits = serde_json::json!({"ttfb_secs": 0, "idle_secs": 1});
    let endpoint = stalled_response("302 Found").await;
    let adapter = adapter_with(&endpoint, limits).await;
    let request = request();
    let answer = adapter.chat(&request, MODEL);
    let e = tokio::time::timeout(Duration::from_secs(10), answer)
        .await
        .expect("the request ends")
        .unwrap_err();
    assert_provider_error(&e, 502, "did not finish");
}

#[test]
fn timeouts_are_upstream_timeouts() {
    assert!(matches!(
        map(SdkError::timeout_error("operation timed out")),
        ProxyError::UpstreamTimeout(_)
    ));
    assert!(matches!(
        map(SdkError::dispatch_failure(ConnectorError::timeout(
            "connect timed out".into()
        ))),
        ProxyError::UpstreamTimeout(_)
    ));
}

#[tokio::test]
async fn a_model_timeout_is_an_upstream_timeout() {
    let response = || bedrock_error(408, "ModelTimeoutException", "too slow");
    for e in [
        chat_error(&upstream(response()).await).await,
        stream_error(&upstream(response()).await).await,
        map(SdkError::response_error(
            "unreadable",
            HttpResponse::new(408.try_into().unwrap(), SdkBody::empty()),
        )),
    ] {
        assert!(matches!(e, ProxyError::UpstreamTimeout(_)), "{e:?}");
    }
}

/// An adapter on `sdk_config`, with nothing from the machine's own AWS setup.
fn adapter_from(sdk_config: &aws_config::SdkConfig) -> BedrockAdapter {
    BedrockAdapter {
        name: PROVIDER.to_string(),
        client: runtime_client(sdk_config, &TimeoutsConfig::default()),
        limits: (&TimeoutsConfig::default()).into(),
    }
}

/// Local mistakes: nothing is sent, so nothing is worth retrying.
#[tokio::test]
async fn an_unusable_endpoint_is_not_retryable_and_does_not_leak_the_request() {
    let keys = aws_credential_types::Credentials::new("a", "s", None, None, "test");
    let no_region = adapter_from(
        &aws_config::SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .credentials_provider(SharedCredentialsProvider::new(keys))
            .build(),
    );
    let bad_url = adapter("not a uri").await;

    for (adapter, reason) in [(no_region, "Missing Region"), (bad_url, "invalid uri")] {
        match adapter.chat(&request(), MODEL).await.unwrap_err() {
            ProxyError::AwsError(message) => {
                assert!(message.contains(reason), "{message}");
                assert!(!message.contains(PROMPT), "{message}");
            }
            other => panic!("{reason}: {other:?}"),
        }
    }
}

/// With `assume_role`, the STS call that loads the credentials fails first.
#[tokio::test]
async fn an_unusable_endpoint_is_recognised_behind_assume_role() {
    let bad_url: AwsConfig = serde_json::from_value(serde_json::json!({
        "region": "us-east-1", "endpoint_url": "not a uri",
        "auth": {"access_key_id": "a", "secret_access_key": "s",
                 "assume_role": {"role_arn": "arn:aws:iam::123456789012:role/private",
                                 "external_id": "private-id"}}
    }))
    .unwrap();
    let bad_url = resolve_sdk_config(Some(&bad_url)).await;

    // Built by hand: without a region, `resolve_sdk_config` asks the machine.
    let keys = aws_credential_types::Credentials::new("a", "s", None, None, "test");
    let mut base = aws_config::SdkConfig::builder()
        .behavior_version(aws_config::BehaviorVersion::latest())
        .credentials_provider(SharedCredentialsProvider::new(keys));
    base.set_time_source(bad_url.time_source());
    let base = base.build();
    let role = aws_config::sts::AssumeRoleProvider::builder("arn:aws:iam::1:role/private")
        .session_name("ferrox")
        .configure(&base)
        .build()
        .await;
    let no_region = base
        .into_builder()
        .credentials_provider(SharedCredentialsProvider::new(role))
        .build();

    for (sdk_config, reason) in [(bad_url, "invalid uri"), (no_region, "Missing Region")] {
        let adapter = adapter_from(&sdk_config);
        match adapter.chat(&request(), MODEL).await.unwrap_err() {
            ProxyError::AwsError(message) => {
                assert!(message.contains(reason), "{message}");
                assert!(!message.contains("private"), "{message}");
            }
            other => panic!("{reason}: {other:?}"),
        }
    }
}

/// The SDK runs one lookup at a time, so most requests here time out waiting
/// for another's. This also pins the error text `is_credentials_error` relies on.
#[tokio::test]
async fn credentials_that_take_too_long_are_unavailable() {
    let adapter = adapter_from(
        &aws_config::SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url("http://127.0.0.1:1")
            .identity_cache(
                IdentityCache::lazy()
                    .load_timeout(std::time::Duration::from_millis(50))
                    .build(),
            )
            .credentials_provider(SharedCredentialsProvider::new(provide_credentials_fn(
                std::future::pending,
            )))
            .build(),
    );
    let request = request();
    let calls = (0..4).map(|_| adapter.chat(&request, MODEL));
    for result in futures::future::join_all(calls).await {
        let e = result.unwrap_err();
        assert!(
            matches!(e, ProxyError::CredentialUnavailable { .. }),
            "{e:?}"
        );
    }
}

#[tokio::test]
async fn credentials_that_cannot_be_loaded_are_unavailable() {
    let expired =
        provide_credentials_fn(|| async { Err(CredentialsError::not_loaded("expired session")) });
    let adapter = adapter_from(
        &aws_config::SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url("http://127.0.0.1:1")
            .credentials_provider(SharedCredentialsProvider::new(expired))
            .build(),
    );
    let e = adapter.chat(&request(), MODEL).await.unwrap_err();
    assert!(
        matches!(&e, ProxyError::CredentialUnavailable { provider, message }
            if provider == PROVIDER && !message.contains("expired session")),
        "{e:?}"
    );
}

/// An IAM denial names the operator's account and role.
#[tokio::test]
async fn aws_identifiers_stay_out_of_client_messages() {
    let denial = "User: arn:aws:sts::123456789012:assumed-role/private-role/ferrox is not \
                  authorized to perform: bedrock:InvokeModel on resource: \
                  arn:aws:bedrock:us-east-1::foundation-model/m because no policy allows it";
    let response = || bedrock_error(403, "AccessDeniedException", denial);
    for e in [
        chat_error(&upstream(response()).await).await,
        stream_error(&upstream(response()).await).await,
    ] {
        assert_provider_error(&e, 403, "is not authorized to perform: bedrock:InvokeModel");
        assert_provider_error(&e, 403, "req-42");
        let text = e.to_string();
        for private in ["arn:", "123456789012", "private-role"] {
            assert!(!text.contains(private), "{private} in {text}");
        }
    }
}

#[test]
fn redaction_removes_only_aws_identifiers() {
    for (text, want) in [
        (
            "Too many requests, wait 30s.",
            "Too many requests, wait 30s.",
        ),
        ("maximum is 200000 tokens", "maximum is 200000 tokens"),
        ("role (arn:aws:iam::1:role/r).", "role ([redacted])."),
        ("see arn:aws-us-gov:iam::1:role/r.", "see [redacted]."),
        (
            "account 123456789012 is not enabled",
            "account [redacted] is not enabled",
        ),
        ("ümlaut learn: 1234567890123", "ümlaut learn: 1234567890123"),
    ] {
        assert_eq!(redact_aws_identifiers(text), want);
    }
}

#[test]
fn failed_dispatch_is_a_retryable_502() {
    for failure in [
        ConnectorError::io("connection reset".into()),
        ConnectorError::other("something unexpected".into(), None),
    ] {
        match map(SdkError::dispatch_failure(failure)) {
            ProxyError::ProviderError {
                status, message, ..
            } => {
                assert_eq!(status, 502);
                assert_eq!(message, "could not connect to Bedrock");
            }
            other => panic!("expected ProviderError 502, got {other:?}"),
        }
    }
}

#[test]
fn build_failures_stay_non_retryable() {
    assert!(matches!(
        map(SdkError::construction_failure("missing model id")),
        ProxyError::AwsError(_)
    ));
    assert!(matches!(
        map(SdkError::dispatch_failure(ConnectorError::user(
            "invalid uri".into()
        ))),
        ProxyError::AwsError(_)
    ));
}

#[test]
fn error_status_falls_back_to_502_for_non_error_statuses() {
    assert_eq!(error_status(200), 502);
    assert_eq!(error_status(302), 502);
    assert_eq!(error_status(429), 429);
    assert_eq!(error_status(503), 503);
}
