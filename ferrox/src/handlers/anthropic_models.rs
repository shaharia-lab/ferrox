use axum::{Json, extract::State};

use crate::anthropic_types::{AnthropicModelObject, AnthropicModelsResponse};
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/anthropic/v1/models",
    tag = "Anthropic",
    security(("api_key_auth" = []), ("bearer_auth" = [])),
    responses(
        (status = 200, description = "Configured model aliases in Anthropic list format", body = AnthropicModelsResponse),
        (status = 401, description = "Missing or invalid credentials", body = ErrorResponse),
    )
)]
pub async fn list_models_anthropic(State(state): State<AppState>) -> Json<AnthropicModelsResponse> {
    let data: Vec<AnthropicModelObject> = state
        .config
        .models
        .iter()
        .map(|m| AnthropicModelObject {
            object_type: "model".to_string(),
            id: m.alias.clone(),
            display_name: m.alias.clone(),
            created_at: "1970-01-01T00:00:00Z".to_string(),
        })
        .collect();

    let first_id = data.first().map(|m| m.id.clone());
    let last_id = data.last().map(|m| m.id.clone());

    Json(AnthropicModelsResponse {
        data,
        has_more: false,
        first_id,
        last_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        Config, DefaultsConfig, ModelConfig, RateLimitingConfig, RoutingConfig, RoutingStrategy,
        ServerConfig, TelemetryConfig,
    };
    use crate::metrics::Metrics;
    use crate::providers::ProviderRegistry;
    use crate::ratelimit::MemoryBackend;
    use crate::router::ModelRouter;
    use axum::extract::State;
    use ferrox_jwks::JwksCache;
    use std::collections::HashMap;
    use std::sync::{Arc, atomic::AtomicBool};

    fn build_state(aliases: &[&str]) -> AppState {
        let models = aliases
            .iter()
            .map(|a| ModelConfig {
                alias: a.to_string(),
                classifier: None,
                routing: Some(RoutingConfig {
                    strategy: RoutingStrategy::RoundRobin,
                    targets: vec![],
                    fallback: vec![],
                }),
            })
            .collect();

        let config = Config {
            server: ServerConfig::default(),
            telemetry: TelemetryConfig::default(),
            defaults: DefaultsConfig::default(),
            providers: vec![],
            classifiers: vec![],
            models,
            virtual_keys: vec![],
            trusted_issuers: vec![],
            jwks_cache_ttl_secs: 300,
            rate_limiting: RateLimitingConfig::default(),
            usage_database_url: None,
            event_endpoints: vec![],
        };

        let registry: ProviderRegistry = HashMap::new();
        let router = ModelRouter::from_config(&config, &registry).unwrap();
        let resolver = crate::classifier::RouteResolver::build(&config, router).unwrap();
        let jwks_cache = JwksCache::new(std::time::Duration::from_secs(300)).unwrap();

        AppState {
            rate_limit_backend: Arc::new(MemoryBackend::new()),
            resolver: Arc::new(resolver),
            providers: Arc::new(registry),
            metrics: Arc::new(Metrics::new()),
            ready: Arc::new(AtomicBool::new(true)),
            jwks_cache: Arc::new(jwks_cache),
            config: Arc::new(config),
            usage_writer: crate::usage_writer::noop_writer(),
            budget_enforcer: Arc::new(crate::budget_enforcer::NoopBudgetEnforcer),
            event_dispatcher: crate::event_dispatcher::noop_dispatcher(),
        }
    }

    #[tokio::test]
    async fn returns_all_model_aliases() {
        let state = build_state(&["claude-sonnet", "gpt-4o", "gemini-flash"]);
        let Json(resp) = list_models_anthropic(State(state)).await;
        let ids: Vec<&str> = resp.data.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"claude-sonnet"));
        assert!(ids.contains(&"gpt-4o"));
        assert!(ids.contains(&"gemini-flash"));
    }

    #[tokio::test]
    async fn response_object_type_is_model() {
        let state = build_state(&["gpt-4o"]);
        let Json(resp) = list_models_anthropic(State(state)).await;
        assert_eq!(resp.data[0].object_type, "model");
    }

    #[tokio::test]
    async fn has_more_is_false() {
        let state = build_state(&["gpt-4o"]);
        let Json(resp) = list_models_anthropic(State(state)).await;
        assert!(!resp.has_more);
    }

    #[tokio::test]
    async fn first_and_last_id_set_when_models_present() {
        let state = build_state(&["alpha", "beta"]);
        let Json(resp) = list_models_anthropic(State(state)).await;
        assert!(resp.first_id.is_some());
        assert!(resp.last_id.is_some());
    }

    #[tokio::test]
    async fn first_and_last_id_none_when_no_models() {
        let state = build_state(&[]);
        let Json(resp) = list_models_anthropic(State(state)).await;
        assert!(resp.first_id.is_none());
        assert!(resp.last_id.is_none());
    }
}
