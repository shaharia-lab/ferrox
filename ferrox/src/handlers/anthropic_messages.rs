use std::time::Instant;

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use futures::StreamExt as _;
use uuid::Uuid;

use crate::anthropic_types::{
    AnthropicMessagesRequest, anthropic_error_frame, openai_stream_to_anthropic_sse,
    to_anthropic_response, to_chat_completion_request,
};
use crate::budget_enforcer::BudgetReservation;
use crate::classifier::{ClassifierInput, skip_requested};
use crate::error::ProxyError;
use crate::handlers::chat::{dispatch, is_model_allowed};
use crate::handlers::finalize::{
    RequestFinalizer, Surface, record_error_count, record_error_metrics,
};
use crate::state::AppState;
use crate::types::RequestContext;

// ── Anthropic-format error responses ─────────────────────────────────────────

/// Map a `ProxyError` to an Anthropic API error response.
///
/// The mapping itself lives in `ferrox-providers` so that any consumer exposing
/// an Anthropic-native surface on the crate emits byte-identical errors; this is
/// only the axum wrapper around it.
fn proxy_error_to_anthropic_response(e: &ProxyError) -> Response {
    let (status, body) = ferrox_providers::error::anthropic_error_body(e);
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    (status, Json(body)).into_response()
}

#[utoipa::path(
    post,
    path = "/anthropic/v1/messages",
    tag = "Anthropic",
    security(("api_key_auth" = []), ("bearer_auth" = [])),
    request_body = AnthropicMessagesRequestCore,
    params(
        ("x-ferrox-classifier" = Option<String>, Header, nullable = false, description = "Set to `skip` \
            (case-insensitive) to skip classification for this request: a classified alias \
            is then served by its `fallback_alias` and the classifier is not called. Any \
            other value, and the header on a statically routed alias, has no effect."),
    ),
    responses(
        (status = 200, description = "Message response. JSON body (mirrors the Anthropic \
            Messages response), or an Anthropic SSE event stream when `stream=true`.",
            headers(("x-ferrox-routed-model" = String, description = "The statically routed \
                alias that served the request. Only present when `model` is a classified alias."))),
        (status = 401, description = "Missing or invalid credentials", body = ErrorResponse),
        (status = 403, description = "Model not permitted for this key", body = ErrorResponse),
        (status = 404, description = "Unknown model alias", body = ErrorResponse),
        (status = 429, description = "Rate limited or budget exceeded", body = ErrorResponse),
        (status = 502, description = "Upstream provider error", body = ErrorResponse),
        (status = 503, description = "No usable credential for the provider", body = ErrorResponse),
    )
)]
pub async fn anthropic_messages(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    reservation: Option<Extension<BudgetReservation>>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Result<Response, ProxyError> {
    let start = Instant::now();

    // Parse the raw body once, keeping the original JSON value so provider
    // adapters can forward it verbatim (preserving every Anthropic-specific
    // field the client sent).
    let raw: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(proxy_error_to_anthropic_response(
                &ProxyError::SerializationError(e),
            ));
        }
    };
    let req: AnthropicMessagesRequest = match serde_json::from_value(raw.clone()) {
        Ok(r) => r,
        Err(e) => {
            return Ok(proxy_error_to_anthropic_response(
                &ProxyError::SerializationError(e),
            ));
        }
    };

    if !is_model_allowed(&req.model, &ctx.allowed_models) {
        return Ok(proxy_error_to_anthropic_response(&ProxyError::Forbidden(
            format!(
                "Key '{}' is not authorized to use model '{}'",
                ctx.key_name, req.model
            ),
        )));
    }

    let is_streaming = req.is_streaming();
    let retry_config = &state.config.defaults.retry;

    // Forward the `anthropic-beta` header — the only user-controllable Anthropic
    // header documented in the official API reference.  Merge any `betas` array
    // from the request body with the header value into a single comma-separated
    // string (the Anthropic SDK sometimes sends betas via the body field).
    let beta_header_value: Option<String> = {
        let mut betas: Vec<String> = Vec::new();
        if let Some(v) = headers.get("anthropic-beta").and_then(|v| v.to_str().ok()) {
            betas.push(v.to_string());
        }
        if let Some(arr) = raw.get("betas").and_then(|v| v.as_array()) {
            for b in arr {
                if let Some(s) = b.as_str() {
                    betas.push(s.to_string());
                }
            }
        }
        if betas.is_empty() {
            None
        } else {
            Some(betas.join(","))
        }
    };

    let mut internal_req = to_chat_completion_request(req);

    // Attach the original body so the Anthropic provider can forward it verbatim.
    internal_req.raw_anthropic_body = Some(raw);

    if let Some(beta) = beta_header_value {
        internal_req
            .extra_headers
            .insert("anthropic-beta".to_string(), beta);
    }

    // Resolved on the chat form of the request, so a classified alias sees
    // the same input here as on `/v1/chat/completions`.
    let decision = match state
        .resolver
        .resolve(
            &internal_req.model,
            skip_requested(&headers),
            |max_input_chars| ClassifierInput::from_chat(&internal_req, max_input_chars),
        )
        .await
    {
        Ok(decision) => decision,
        Err(e) => return Ok(proxy_error_to_anthropic_response(&e)),
    };
    decision.log_classification(&ctx.request_id);
    let pool = &decision.pool;
    let model_alias = decision.served_alias();

    tracing::info!(
        request_id = %ctx.request_id,
        key_name   = %ctx.key_name,
        model_alias = %model_alias,
        streaming  = is_streaming,
        "Dispatching Anthropic-format request"
    );

    // Only one of the paths below builds a finalizer; the clone is a
    // refcount bump, and the reservation's claim settles it once.
    let reservation = reservation.map(|Extension(r)| r);
    let finalizer = |provider_name, model_id| {
        RequestFinalizer::new(
            &state,
            &ctx,
            reservation.clone(),
            model_alias.to_string(),
            provider_name,
            model_id,
            start,
            Surface::Anthropic,
        )
        .with_routing(decision.routing_record())
    };
    let internal_req = &internal_req;

    if is_streaming {
        let served = dispatch(
            pool,
            retry_config,
            true,
            |_| None,
            |provider, model_id| async move {
                if provider.supports_native_anthropic() {
                    provider
                        .anthropic_messages_stream(internal_req, &model_id)
                        .await
                        .map(Served::Native)
                } else {
                    provider
                        .chat_stream(internal_req, &model_id)
                        .await
                        .map(Served::Translated)
                }
            },
        )
        .await;
        let sse_stream = match served {
            Ok((Served::Native(events), provider_name, model_id)) => {
                // The upstream's own events, verbatim but for `model` on
                // `message_start`. The finalizer reads usage from
                // `message_delta` and holds `message_stop` back until the
                // request is settled; an upstream failure part-way ends the
                // stream with an `error` event.
                let model = internal_req.model.clone();
                finalizer(provider_name, model_id)
                    .wrap_stream(events)
                    .map(move |item| {
                        Ok::<_, ProxyError>(match item {
                            Ok(event) => {
                                let event = event.with_message_model(&model);
                                let frame = Event::default().data(event.data);
                                match event.event {
                                    Some(name) => frame.event(name),
                                    None => frame,
                                }
                            }
                            Err(e) => anthropic_error_frame(&e).into(),
                        })
                    })
                    .boxed()
            }
            Ok((Served::Translated(stream), provider_name, model_id)) => {
                // Meter the OpenAI-format stream before converting it to
                // Anthropic SSE; the converter drains it before emitting
                // `message_stop`, so usage is recorded ahead of that frame.
                let msg_id = format!("msg_{}", Uuid::new_v4().simple());
                openai_stream_to_anthropic_sse(
                    internal_req.model.clone(),
                    msg_id,
                    finalizer(provider_name, model_id)
                        .wrap_stream(stream)
                        .boxed(),
                )
                .boxed()
            }
            Err(e) => {
                record_error_count(model_alias, "", &e);
                return Ok(proxy_error_to_anthropic_response(&e));
            }
        };

        // Return a silent SSE comment; Anthropic SDK ignores it.
        let sse_stream = sse_stream.chain(futures::stream::once(async {
            Ok::<_, ProxyError>(Event::default().comment("done"))
        }));

        Ok(decision.with_routed_model_header(
            Sse::new(sse_stream)
                .keep_alive(KeepAlive::default())
                .into_response(),
        ))
    } else {
        let served = dispatch(
            pool,
            retry_config,
            false,
            |_| None,
            |provider, model_id| async move {
                if provider.supports_native_anthropic() {
                    provider
                        .anthropic_messages(internal_req, &model_id)
                        .await
                        .map(Served::Native)
                } else {
                    provider
                        .chat(internal_req, &model_id)
                        .await
                        .map(Served::Translated)
                }
            },
        )
        .await;
        let body = match served {
            Ok((Served::Native(resp), provider_name, model_id)) => {
                // The upstream's own message, every content block intact;
                // only `model` is the gateway's, as on the translated path.
                let resp = resp.with_model(&model_id);
                finalizer(provider_name, model_id)
                    .finish(resp.usage.as_ref())
                    .await;
                Json(resp.body).into_response()
            }
            Ok((Served::Translated(resp), provider_name, model_id)) => {
                finalizer(provider_name, model_id)
                    .finish(resp.usage.as_ref())
                    .await;
                Json(to_anthropic_response(resp)).into_response()
            }
            Err(e) => {
                record_error_metrics(model_alias, "", &e, start);
                return Ok(proxy_error_to_anthropic_response(&e));
            }
        };
        Ok(decision.with_routed_model_header(body))
    }
}

/// What one attempt produced: the upstream's own Anthropic answer (from an
/// Anthropic-protocol provider), or a chat answer still to be encoded as one.
enum Served<N, C> {
    Native(N),
    Translated(C),
}
