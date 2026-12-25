//! The `ttfb_secs` and `idle_secs` limits of a streaming request, shared by
//! every adapter.

use std::future::Future;
use std::time::Duration;

#[cfg(any(feature = "anthropic", feature = "gemini", feature = "openai"))]
use futures::{Stream, StreamExt};

use crate::config::TimeoutsConfig;
use crate::error::ProxyError;

/// How long a streaming upstream may stay silent. `None` is no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamLimits {
    /// Until the response starts.
    pub ttfb: Option<Duration>,
    /// Between two pieces of a response that has started.
    pub idle: Option<Duration>,
}

impl From<&TimeoutsConfig> for StreamLimits {
    /// A configured `0` turns the limit off.
    fn from(timeouts: &TimeoutsConfig) -> Self {
        let limit = |secs| (secs > 0).then(|| Duration::from_secs(secs));
        Self {
            ttfb: limit(timeouts.ttfb_secs),
            idle: limit(timeouts.idle_secs),
        }
    }
}

/// `request`, or an [`ProxyError::UpstreamTimeout`] when it takes longer than
/// `ttfb`. It fails over like any other timeout.
#[cfg(any(feature = "anthropic", feature = "gemini", feature = "openai"))]
pub(super) async fn start_within<T, E: Into<ProxyError>>(
    ttfb: Option<Duration>,
    request: impl Future<Output = Result<T, E>>,
) -> Result<T, ProxyError> {
    match ttfb {
        None => request.await.map_err(Into::into),
        Some(limit) => match tokio::time::timeout(limit, request).await {
            Ok(result) => result.map_err(Into::into),
            Err(_) => Err(ProxyError::UpstreamTimeout(format!(
                "the provider did not start its response within {}s",
                limit.as_secs()
            ))),
        },
    }
}

/// The output of `next`, or an [`ProxyError::UpstreamTimeout`] when a started
/// stream stays silent for longer than `idle`.
pub(super) async fn next_within<T>(
    idle: Option<Duration>,
    next: impl Future<Output = T>,
) -> Result<T, ProxyError> {
    match idle {
        None => Ok(next.await),
        Some(limit) => tokio::time::timeout(limit, next).await.map_err(|_| {
            ProxyError::UpstreamTimeout(format!(
                "the provider sent nothing for {}s",
                limit.as_secs()
            ))
        }),
    }
}

/// `stream`, ended by an error once it stays silent for longer than `idle`.
/// Only time spent waiting for the upstream counts, not a slow client.
#[cfg(any(feature = "anthropic", feature = "gemini", feature = "openai"))]
pub(super) fn limit_idle<T>(
    stream: impl Stream<Item = Result<T, ProxyError>>,
    idle: Option<Duration>,
) -> impl Stream<Item = Result<T, ProxyError>> {
    async_stream::stream! {
        futures::pin_mut!(stream);
        loop {
            match next_within(idle, stream.next()).await {
                Ok(Some(item)) => yield item,
                Ok(None) => return,
                Err(e) => {
                    yield Err(e);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_turns_a_limit_off() {
        let limits = |ttfb_secs, idle_secs| {
            StreamLimits::from(&TimeoutsConfig {
                ttfb_secs,
                idle_secs,
                ..TimeoutsConfig::default()
            })
        };
        assert_eq!(
            limits(0, 0),
            StreamLimits {
                ttfb: None,
                idle: None
            }
        );
        assert_eq!(
            limits(7, 9),
            StreamLimits {
                ttfb: Some(Duration::from_secs(7)),
                idle: Some(Duration::from_secs(9))
            }
        );
    }

    /// Limits through the real adapters, against a socket whose timing the
    /// test controls.
    #[cfg(all(feature = "anthropic", feature = "gemini", feature = "openai"))]
    mod adapters {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        use super::*;
        use crate::config::{DefaultsConfig, ProviderConfig};
        use crate::providers::{
            ProviderAdapter, anthropic::AnthropicAdapter, gemini::GeminiAdapter,
            openai::OpenAIAdapter,
        };
        use crate::types::ChatCompletionRequest;

        const HEAD: &str =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";

        /// An upstream that sends each piece after its delay in milliseconds,
        /// then stays silent with the connection open.
        async fn upstream(pieces: Vec<(u64, &'static str)>) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = socket.read(&mut [0; 16384]).await.unwrap();
                for (delay, piece) in pieces {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    if socket.write_all(piece.as_bytes()).await.is_err() {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            });
            url
        }

        /// One adapter per HTTP provider type, each on its own upstream.
        async fn adapters(
            pieces: Vec<(u64, &'static str)>,
        ) -> Vec<(&'static str, Box<dyn ProviderAdapter>)> {
            let defaults = DefaultsConfig::default();
            let mut adapters: Vec<(&'static str, Box<dyn ProviderAdapter>)> = Vec::new();
            for kind in ["anthropic", "gemini", "openai"] {
                let cfg: ProviderConfig = serde_json::from_value(serde_json::json!({
                    "name": kind, "type": kind, "api_key": "k",
                    "base_url": upstream(pieces.clone()).await,
                    "timeouts": {"ttfb_secs": 1, "idle_secs": 1}
                }))
                .unwrap();
                adapters.push((
                    kind,
                    match kind {
                        "anthropic" => Box::new(AnthropicAdapter::new(&cfg, &defaults).unwrap()),
                        "gemini" => Box::new(GeminiAdapter::new(&cfg, &defaults).unwrap()),
                        _ => Box::new(OpenAIAdapter::new(&cfg, &defaults).unwrap()),
                    },
                ));
            }
            adapters
        }

        fn request() -> ChatCompletionRequest {
            serde_json::from_value(serde_json::json!({
                "model": "m", "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap()
        }

        #[tokio::test]
        async fn a_stream_that_does_not_start_is_an_upstream_timeout() {
            for (kind, adapter) in adapters(vec![]).await {
                let e = adapter.chat_stream(&request(), "m").await.err().unwrap();
                assert!(matches!(e, ProxyError::UpstreamTimeout(_)), "{kind}: {e:?}");
            }
        }

        #[tokio::test]
        async fn an_error_response_that_stalls_keeps_its_status() {
            const STALLED: &str = "HTTP/1.1 503 Service Unavailable\r\n\
                                   content-length: 100\r\n\r\npartial";
            for (kind, adapter) in adapters(vec![(0, STALLED)]).await {
                let request = request();
                let answer = adapter.chat_stream(&request, "m");
                let e = tokio::time::timeout(Duration::from_secs(10), answer)
                    .await
                    .expect("the request ends")
                    .err()
                    .unwrap();
                assert!(
                    matches!(&e, ProxyError::ProviderError { status: 503, message, .. }
                        if message == "partial"),
                    "{kind}: {e:?}"
                );
            }
        }

        #[tokio::test]
        async fn a_stream_that_goes_silent_ends_with_an_upstream_timeout() {
            for (kind, adapter) in adapters(vec![(0, HEAD)]).await {
                let mut stream = adapter.chat_stream(&request(), "m").await.unwrap();
                let last = tokio::time::timeout(Duration::from_secs(10), async {
                    let mut last = None;
                    while let Some(item) = stream.next().await {
                        last = Some(item);
                    }
                    last
                })
                .await
                .expect("the stream ends");
                assert!(
                    matches!(last, Some(Err(ProxyError::UpstreamTimeout(_)))),
                    "{kind}: {last:?}"
                );
            }
        }

        /// Keep-alives for longer than either limit: the stream is slow, not
        /// silent. The upstream then goes silent and the limit applies.
        #[tokio::test]
        async fn keep_alives_count_as_activity() {
            let pieces = [(0, HEAD)]
                .into_iter()
                .chain([(600, ": keep-alive\n\n"); 4])
                .collect();
            for (kind, adapter) in adapters(pieces).await {
                let started = std::time::Instant::now();
                let mut stream = adapter.chat_stream(&request(), "m").await.unwrap();
                while stream.next().await.is_some() {}
                assert!(
                    started.elapsed() > Duration::from_millis(3000),
                    "{kind}: ended after {:?}",
                    started.elapsed()
                );
            }
        }

        #[tokio::test]
        async fn a_whole_answer_may_take_longer_than_ttfb() {
            let request = request();
            for (kind, adapter) in adapters(vec![]).await {
                let answer = adapter.chat(&request, "m");
                assert!(
                    tokio::time::timeout(Duration::from_millis(1500), answer)
                        .await
                        .is_err(),
                    "{kind}: cut off"
                );
            }
        }

        /// The passthrough surfaces: Anthropic Messages and native Responses.
        #[tokio::test]
        async fn native_streams_have_the_same_limits() {
            fn is_timeout<T>(item: Option<Result<T, ProxyError>>) -> bool {
                matches!(item, Some(Err(ProxyError::UpstreamTimeout(_))))
            }
            let request = request();
            let body = serde_json::Map::new();

            for (kind, adapter) in adapters(vec![]).await {
                let error = match kind {
                    "anthropic" => adapter.anthropic_messages_stream(&request, "m").await.err(),
                    "openai" => adapter.responses_stream(&body, "m").await.err(),
                    _ => continue,
                };
                assert!(
                    matches!(error, Some(ProxyError::UpstreamTimeout(_))),
                    "{kind}: {error:?}"
                );
            }
            for (kind, adapter) in adapters(vec![(0, HEAD)]).await {
                let timed_out = match kind {
                    "anthropic" => {
                        let stream = adapter.anthropic_messages_stream(&request, "m").await;
                        is_timeout(stream.unwrap().next().await)
                    }
                    "openai" => {
                        let stream = adapter.responses_stream(&body, "m").await;
                        is_timeout(stream.unwrap().next().await)
                    }
                    _ => continue,
                };
                assert!(timed_out, "{kind}");
            }
        }
    }
}
