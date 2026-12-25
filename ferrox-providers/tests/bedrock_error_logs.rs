//! What a failed Bedrock call may log: AWS's full message, never the request.
//!
//! In a test binary of its own, with a global subscriber, for the reason given
//! in `anthropic_federation_logs.rs`. Keep it the only test here.
#![cfg(feature = "bedrock")]

use std::io::Write;
use std::sync::{Arc, Mutex};

use ferrox_providers::config::DefaultsConfig;
use ferrox_providers::error::ProxyError;
use ferrox_providers::providers::ProviderAdapter;
use ferrox_providers::providers::bedrock::BedrockAdapter;
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const ROLE: &str = "arn:aws:iam::123456789012:role/private-role";

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
    }
}

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The error of one request to `endpoint`. Its prompt holds a 12-digit number,
/// which looks like an AWS account id.
async fn failure(endpoint: &str, assume_role: Value) -> ProxyError {
    let config = serde_json::from_value(json!({
        "name": "bedrock", "type": "bedrock",
        "aws": {"region": "us-east-1", "endpoint_url": endpoint,
                "auth": {"access_key_id": "a", "secret_access_key": "s",
                         "assume_role": assume_role}}
    }))
    .unwrap();
    let request = serde_json::from_value(json!({
        "model": "m",
        "messages": [{"role": "user", "content": "a private prompt, call 491512345678"}]
    }))
    .unwrap();
    BedrockAdapter::new(&config, &DefaultsConfig::default())
        .await
        .unwrap()
        .chat(&request, "model")
        .await
        .unwrap_err()
}

#[tokio::test]
async fn errors_log_the_aws_message_but_never_the_request() {
    let logs = Logs::default();
    let writer = logs.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .init();

    // An IAM denial: the client's message is redacted, the log is not.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-amzn-errortype", "AccessDeniedException")
                .set_body_json(json!({"message": format!("{ROLE} is not authorized")})),
        )
        .mount(&server)
        .await;
    let e = failure(&server.uri(), Value::Null).await;
    assert!(!e.to_string().contains("private-role"), "{e}");
    let logged = logs.take();
    assert!(
        logged.contains(ROLE),
        "the full message is logged: {logged}"
    );

    // The SDK's error for an invalid endpoint quotes the whole request: the
    // prompt, or with `assume_role` the STS call.
    let role = json!({"role_arn": ROLE, "external_id": "private-id"});
    for assume_role in [Value::Null, role] {
        let e = failure("not a uri", assume_role).await;
        assert!(matches!(e, ProxyError::AwsError(_)), "{e:?}");
        let logged = logs.take();
        for text in [&logged, &format!("{e} {e:?}")] {
            for private in ["private", "491512345678", "123456789012"] {
                assert!(!text.contains(private), "{private} in {text}");
            }
        }
    }
}
