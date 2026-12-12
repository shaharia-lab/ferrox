//! [`RouteResolver`]: the one place an inbound handler turns a model alias
//! into the pool that serves it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use sha2::Sha256;

use super::cache::{self, DecisionCache};
use super::{
    Classification, Classifier, ClassifierError, ClassifierInput, ClassifierRegistry, Tier,
};
use crate::config::Config;
use crate::error::ProxyError;
use crate::lb::RoutePool;
use crate::lb::circuit_breaker::CircuitBreaker;
use crate::router::ModelRouter;
use crate::telemetry::metrics::{CLASSIFIER_DECISIONS_TOTAL, CLASSIFIER_DURATION_SECONDS};

/// Response header naming the alias that served a request to a classified
/// alias.
pub const ROUTED_MODEL_HEADER: &str = "x-ferrox-routed-model";

/// The `tier` label of a decision with no configured tier to name.
const NO_TIER: &str = "none";

/// Request header a client sets to [`SKIP_CLASSIFIER`] to have a classified
/// alias served by its `fallback_alias` without the classifier being called.
const CLASSIFIER_HEADER: &str = "x-ferrox-classifier";
const SKIP_CLASSIFIER: &str = "skip";

/// Whether the request opts out of classification. Any other value of the
/// header is ignored.
pub fn skip_requested(headers: &HeaderMap) -> bool {
    headers
        .get(CLASSIFIER_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(SKIP_CLASSIFIER))
}

/// How a classified request came to be served by the alias that served it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The classifier chose a tier; its alias serves the request.
    Classified,
    /// The answer's confidence was below the alias's `confidence_threshold`.
    LowConfidence,
    /// The classifier did not answer within its `timeout_ms`.
    Timeout,
    /// The classifier failed, or the request had nothing to classify.
    Error,
    /// The classifier answered with a tier the alias does not list.
    UnknownChoice,
    /// The classifier's circuit breaker is open, so it was not called.
    BreakerOpen,
    /// The alias is in shadow mode: the classifier chose a tier that would
    /// have served the request, and `fallback_alias` served it instead.
    Shadow,
    /// The client asked to skip the classifier, so it was not called.
    OptOut,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Classified => "classified",
            Self::LowConfidence => "low_confidence",
            Self::Timeout => "timeout",
            Self::Error => "error",
            Self::UnknownChoice => "unknown_choice",
            Self::BreakerOpen => "breaker_open",
            Self::Shadow => "shadow",
            Self::OptOut => "opt_out",
        }
    }
}

/// What the classifier did for one request to a classified alias.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassificationRecord {
    pub reason: Reason,
    /// The classifier's answer, when it gave one — also when the answer was
    /// not followed (`low_confidence`, `unknown_choice`, `shadow`).
    pub classification: Option<Classification>,
    /// Why there is no answer (`timeout`, `error`, `breaker_open`, and an
    /// `unknown_choice` the backend itself refused). An `opt_out` has neither
    /// an answer nor an error: the classifier was never asked.
    pub error: Option<ClassifierError>,
    /// Time spent on classification, input extraction included.
    pub latency: Duration,
    /// The answer came from the decision cache; the classifier was not
    /// called for this request.
    pub cached: bool,
}

/// The routing decision for a request to a classified alias, as the usage
/// row and the `token_usage` webhook record it. Owned, so it outlives the
/// [`RouteDecision`] it was read from.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutingRecord {
    /// The classified alias the client asked for.
    pub requested_model: String,
    /// [`Reason::as_str`].
    pub reason: &'static str,
    /// The classifier's confidence, when it answered with a finite one.
    pub confidence: Option<f64>,
    /// Time spent on classification, input extraction included.
    pub latency_ms: u64,
    /// Tokens the classifier billed, when it answered.
    pub input_tokens: Option<u32>,
    /// The classifier model that answered, when one did.
    pub model: Option<String>,
}

/// The outcome of resolving a requested alias.
pub struct RouteDecision<'a> {
    /// The alias the client asked for. Authorization is checked against it.
    pub requested_alias: &'a str,
    /// The pool that serves the request. Its alias is the served alias.
    pub pool: Arc<RoutePool>,
    /// Set when the requested alias is a classified one.
    pub classification: Option<ClassificationRecord>,
}

impl RouteDecision<'_> {
    /// The statically routed alias that serves the request: the requested
    /// alias itself, or the tier or fallback alias a classified one resolved
    /// to. Logs, metrics and usage are recorded under it.
    pub fn served_alias(&self) -> &str {
        &self.pool.alias
    }

    /// What the usage row and the webhook record about this decision. `None`
    /// for a statically routed alias, which allocates nothing.
    pub fn routing_record(&self) -> Option<RoutingRecord> {
        let record = self.classification.as_ref()?;
        let answer = record.classification.as_ref();
        Some(RoutingRecord {
            requested_model: self.requested_alias.to_string(),
            reason: record.reason.as_str(),
            // JSON has no NaN or infinity: such a confidence is not recorded.
            confidence: answer.and_then(|c| c.confidence).filter(|c| c.is_finite()),
            latency_ms: record.latency.as_millis() as u64,
            input_tokens: answer.map(|c| c.input_tokens),
            model: answer.map(|c| c.model.clone()),
        })
    }

    /// Name the served alias in [`ROUTED_MODEL_HEADER`] on a successful
    /// response to a classified alias. A statically routed alias's response
    /// is returned untouched, as is one whose served alias cannot be a
    /// header value.
    pub fn with_routed_model_header(&self, mut response: Response) -> Response {
        if self.classification.is_some()
            && let Ok(alias) = HeaderValue::from_str(self.served_alias())
        {
            response.headers_mut().insert(ROUTED_MODEL_HEADER, alias);
        }
        response
    }

    /// Log the classifier's part in this decision. Silent for a statically
    /// routed alias.
    pub fn log_classification(&self, request_id: &str) {
        let Some(record) = &self.classification else {
            return;
        };
        let answer = record.classification.as_ref();
        tracing::info!(
            request_id = %request_id,
            requested_alias = %self.requested_alias,
            served_alias = %self.served_alias(),
            reason = record.reason.as_str(),
            tier = answer.map(|c| c.tier.as_str()),
            confidence = answer.and_then(|c| c.confidence),
            probabilities = answer.map(|c| tracing::field::debug(&c.probabilities)),
            classifier_model = answer.map(|c| c.model.as_str()),
            classifier_input_tokens = answer.map(|c| c.input_tokens),
            classifier_latency_ms = record.latency.as_millis() as u64,
            cached = record.cached,
            error = record.error.as_ref().map(tracing::field::display),
            "Classified request"
        );
    }
}

/// A classified alias, with everything a request needs resolved at startup.
struct ClassifiedRoute {
    /// `classifiers[].id` of the backend, the `classifier` metric label.
    classifier_id: String,
    classifier: Arc<dyn Classifier>,
    /// The classifier's breaker, shared by every alias that uses it.
    breaker: Arc<CircuitBreaker>,
    /// The classifier's decision cache, shared by every alias that uses it.
    /// `None` when the classifier's cache is disabled.
    cache: Option<Arc<DecisionCache>>,
    /// The configuration half of this alias's cache keys, hashed at startup.
    key_prefix: Sha256,
    tiers: Vec<Tier>,
    /// The pool serving each tier; parallel to `tiers`.
    tier_pools: Vec<Arc<RoutePool>>,
    fallback: Arc<RoutePool>,
    /// Shadow mode: an answer that would have been followed is recorded, and
    /// `fallback` serves the request all the same.
    shadow: bool,
    confidence_threshold: f64,
    timeout: Duration,
    max_input_chars: usize,
}

impl ClassifiedRoute {
    /// The pool to serve from, and the record of why.
    fn decide(
        &self,
        outcome: Result<Classification, ClassifierError>,
    ) -> (
        Arc<RoutePool>,
        Reason,
        Option<Classification>,
        Option<ClassifierError>,
    ) {
        let fallback = || self.fallback.clone();
        match outcome {
            Err(ClassifierError::Timeout) => (
                fallback(),
                Reason::Timeout,
                None,
                Some(ClassifierError::Timeout),
            ),
            Err(e) => {
                let reason = match e {
                    ClassifierError::BreakerOpen => Reason::BreakerOpen,
                    ClassifierError::UnknownChoice => Reason::UnknownChoice,
                    _ => Reason::Error,
                };
                (fallback(), reason, None, Some(e))
            }
            Ok(answer) => {
                let Some(tier) = self.tiers.iter().position(|t| t.name == answer.tier) else {
                    return (fallback(), Reason::UnknownChoice, Some(answer), None);
                };
                // A confidence that is not a number is not a confident answer.
                let unsure = answer
                    .confidence
                    .is_some_and(|c| c.is_nan() || c < self.confidence_threshold);
                if unsure {
                    return (fallback(), Reason::LowConfidence, Some(answer), None);
                }
                if self.shadow {
                    return (fallback(), Reason::Shadow, Some(answer), None);
                }
                (
                    self.tier_pools[tier].clone(),
                    Reason::Classified,
                    Some(answer),
                    None,
                )
            }
        }
    }
}

impl ClassifiedRoute {
    /// The decision for a request to `alias` whose classification, begun at
    /// `start`, ended in `outcome`. `cached` says the outcome is an answer
    /// read from the decision cache.
    fn decision<'a>(
        &self,
        alias: &'a str,
        outcome: Result<Classification, ClassifierError>,
        start: Instant,
        cached: bool,
    ) -> RouteDecision<'a> {
        let (pool, reason, classification, error) = self.decide(outcome);
        // Every label is bounded: the alias and the tier names come from the
        // config, the reason is a fixed set. An `unknown_choice` answer
        // carries a string the backend made up, which must not become one.
        let tier = classification
            .as_ref()
            .and_then(|answer| self.tiers.iter().find(|t| t.name == answer.tier))
            .map_or(NO_TIER, |t| t.name.as_str());
        let record = ClassificationRecord {
            reason,
            classification,
            error,
            latency: start.elapsed(),
            cached,
        };
        counted_decision(alias, pool, tier, record)
    }
}

/// The decision for a request to the classified alias `alias`, counted in
/// `ferrox_classifier_decisions_total`: the one place such a decision is
/// built, so none goes uncounted. `tier` is a configured tier's name or
/// [`NO_TIER`].
fn counted_decision<'a>(
    alias: &'a str,
    pool: Arc<RoutePool>,
    tier: &str,
    record: ClassificationRecord,
) -> RouteDecision<'a> {
    CLASSIFIER_DECISIONS_TOTAL
        .with_label_values(&[alias, tier, record.reason.as_str()])
        .inc();
    RouteDecision {
        requested_alias: alias,
        pool,
        classification: Some(record),
    }
}

impl ClassificationRecord {
    /// The answer, when it was followed — or would have been, in shadow
    /// mode. Only such an answer is worth keeping for the next identical
    /// input.
    fn followed(&self) -> Option<&Classification> {
        match self.reason {
            Reason::Classified | Reason::Shadow => self.classification.as_ref(),
            _ => None,
        }
    }
}

/// Resolves a requested model alias to the pool that serves it.
///
/// A statically routed alias resolves exactly as [`ModelRouter::resolve`]
/// does. A classified alias (`models[].classifier`) is resolved per request
/// by its classifier, to one of its tiers' aliases or to its
/// `fallback_alias`; from there the request is an ordinary one to that
/// alias, with the same strategy, retries, failover and circuit breakers.
pub struct RouteResolver {
    router: ModelRouter,
    classified: HashMap<String, ClassifiedRoute>,
}

impl RouteResolver {
    /// The resolver for `config`, with the classifier backends it names.
    pub fn build(config: &Config, router: ModelRouter) -> Result<Self, anyhow::Error> {
        Self::from_config(config, router, &super::build_registry(&config.classifiers)?)
    }

    /// `classifiers` holds the backend of every entry in `config.classifiers`.
    /// Every tier and fallback pool is looked up here, once, so no request
    /// can fail on one.
    pub fn from_config(
        config: &Config,
        router: ModelRouter,
        classifiers: &ClassifierRegistry,
    ) -> Result<Self, anyhow::Error> {
        // One breaker per classifier, however many aliases use it. A pool's
        // breaker is labelled with a provider name and a model alias; the
        // empty alias keeps a classifier's apart from every one of those.
        let breakers: HashMap<&str, Arc<CircuitBreaker>> = config
            .classifiers
            .iter()
            .map(|c| {
                let settings = c
                    .circuit_breaker
                    .clone()
                    .unwrap_or_else(|| config.defaults.circuit_breaker.clone());
                let breaker = CircuitBreaker::new(settings, format!("classifier:{}", c.id), "");
                (c.id.as_str(), Arc::new(breaker))
            })
            .collect();
        // One cache per classifier too; none for a classifier that turns
        // its cache off.
        let caches: HashMap<&str, Arc<DecisionCache>> = config
            .classifiers
            .iter()
            .filter_map(|c| {
                let ttl = Duration::from_secs(c.cache_ttl_secs);
                let cache = DecisionCache::new(&c.id, ttl, c.cache_max_entries as u64)?;
                Some((c.id.as_str(), Arc::new(cache)))
            })
            .collect();

        let mut classified = HashMap::new();
        for model in &config.models {
            let Some(alias) = &model.classifier else {
                continue;
            };
            let unknown = || {
                anyhow!(
                    "Model '{}' uses unknown classifier '{}'",
                    model.alias,
                    alias.classifier
                )
            };
            let settings = config
                .classifiers
                .iter()
                .find(|c| c.id == alias.classifier)
                .ok_or_else(unknown)?;
            let classifier = classifiers
                .get(&alias.classifier)
                .ok_or_else(unknown)?
                .clone();
            let pool = |target: &str| {
                router
                    .resolve(target)
                    .with_context(|| format!("Model '{}' cannot be classified", model.alias))
            };

            let mut tiers = Vec::with_capacity(alias.tiers.len());
            let mut tier_pools = Vec::with_capacity(alias.tiers.len());
            for (name, tier) in &alias.tiers {
                tier_pools.push(pool(&tier.alias)?);
                tiers.push(Tier {
                    name: name.clone(),
                    when: tier.when.clone(),
                });
            }
            classified.insert(
                model.alias.clone(),
                ClassifiedRoute {
                    classifier_id: settings.id.clone(),
                    classifier,
                    breaker: breakers[settings.id.as_str()].clone(),
                    cache: caches.get(settings.id.as_str()).cloned(),
                    key_prefix: cache::key_prefix(
                        &model.alias,
                        &settings.id,
                        &settings.model,
                        &tiers,
                    ),
                    tiers,
                    tier_pools,
                    fallback: pool(&alias.fallback_alias)?,
                    shadow: alias.shadow,
                    confidence_threshold: alias.confidence_threshold,
                    timeout: Duration::from_millis(settings.timeout_ms),
                    max_input_chars: settings.max_input_chars,
                },
            );
        }
        Ok(Self { router, classified })
    }

    /// Resolve `alias`. `input` builds the classifier's view of the request,
    /// given the cap on its size; it is called only for a classified alias,
    /// so a statically routed one costs the same single map lookup as
    /// [`ModelRouter::resolve`].
    ///
    /// The classifier never fails a request: the only error is the ordinary
    /// "not configured" one for an alias that does not exist. While its
    /// circuit breaker is open it is not called at all, so a classifier that
    /// keeps timing out stops adding its `timeout_ms` to every request.
    ///
    /// An answer that was followed is kept in the classifier's decision
    /// cache, and an identical input to the same alias is then served from
    /// it without a call until the entry expires.
    ///
    /// `skip_classifier` is the client's opt-out ([`skip_requested`]): a
    /// classified alias is then served by its `fallback_alias` and the
    /// classifier is left alone. It is never looked at for a statically
    /// routed alias.
    pub async fn resolve<'a>(
        &self,
        alias: &'a str,
        skip_classifier: bool,
        input: impl FnOnce(usize) -> ClassifierInput,
    ) -> Result<RouteDecision<'a>, ProxyError> {
        let not_configured = match self.router.resolve(alias) {
            Ok(pool) => {
                return Ok(RouteDecision {
                    requested_alias: alias,
                    pool,
                    classification: None,
                });
            }
            Err(e) => e,
        };
        let Some(route) = self.classified.get(alias) else {
            return Err(not_configured);
        };

        let start = Instant::now();
        // Before the breaker and the input: an opted-out request costs
        // neither, and says nothing about the classifier's health.
        if skip_classifier {
            let record = ClassificationRecord {
                reason: Reason::OptOut,
                classification: None,
                error: None,
                latency: start.elapsed(),
                cached: false,
            };
            return Ok(counted_decision(
                alias,
                route.fallback.clone(),
                NO_TIER,
                record,
            ));
        }
        // With a decision cache the input comes first, because the key is
        // made from it: an answer already given is served whatever state the
        // breaker is in, and costs neither a classifier call nor a probe.
        let (input, key) = match &route.cache {
            Some(decisions) => {
                let input = input(route.max_input_chars);
                if input.turns.is_empty() {
                    return Ok(route.decision(alias, Err(ClassifierError::NoInput), start, false));
                }
                let key = cache::key(&route.key_prefix, &input);
                // Through `decide` like a fresh answer, so a hit can select
                // nothing a fresh answer could not.
                if let Some(answer) = decisions.get(&key) {
                    return Ok(route.decision(alias, Ok(answer), start, true));
                }
                if !route.breaker.can_serve() {
                    return Ok(route.decision(
                        alias,
                        Err(ClassifierError::BreakerOpen),
                        start,
                        false,
                    ));
                }
                (input, Some((decisions, key)))
            }
            // Without one the breaker is asked before the input is built: an
            // open breaker costs a request no extraction either. Reads only,
            // so nothing is claimed for a request that then has nothing to
            // classify.
            None if route.breaker.can_serve() => (input(route.max_input_chars), None),
            None => {
                return Ok(route.decision(alias, Err(ClassifierError::BreakerOpen), start, false));
            }
        };
        let outcome = if input.turns.is_empty() {
            Err(ClassifierError::NoInput)
        } else {
            match route.breaker.try_acquire() {
                Some(permit) => {
                    let answer = route.classifier.classify(&input, &route.tiers);
                    // The call alone: a request the classifier was never asked about
                    // (breaker open, nothing to classify) is not a classifier latency.
                    let called = Instant::now();
                    let outcome = match tokio::time::timeout(route.timeout, answer).await {
                        Ok(outcome) => outcome,
                        Err(_) => Err(ClassifierError::Timeout),
                    };
                    CLASSIFIER_DURATION_SECONDS
                        .with_label_values(&[route.classifier_id.as_str()])
                        .observe(called.elapsed().as_secs_f64());
                    match &outcome {
                        // An answer nobody can use is still a classifier that works.
                        Ok(_) | Err(ClassifierError::UnknownChoice) => permit.success(),
                        Err(ClassifierError::Timeout | ClassifierError::Unavailable(_)) => {
                            permit.failure();
                        }
                        // Says nothing about the classifier's health: leave the
                        // breaker as it is.
                        Err(_) => drop(permit),
                    }
                    outcome
                }
                _ => Err(ClassifierError::BreakerOpen),
            }
        };
        let decision = route.decision(alias, outcome, start, false);
        // Failures, unknown choices and unsure answers are asked again.
        if let Some((decisions, key)) = key {
            let followed = decision.classification.as_ref().and_then(|r| r.followed());
            if let Some(answer) = followed {
                decisions.insert(key, answer.clone());
            }
        }
        Ok(decision)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::classifier::input::{Role, Turn};
    use crate::classifier::test_support::{
        Answer, FakeClassifier, Upstream, answer, gateway_config, registry_with, shadowed,
    };

    fn resolver(classifier: &Arc<FakeClassifier>) -> RouteResolver {
        resolver_for(&gateway_config(json!({})), classifier)
    }

    fn resolver_for(config: &Config, classifier: &Arc<FakeClassifier>) -> RouteResolver {
        let providers = Upstream::registry();
        let router = ModelRouter::from_config(config, &providers).unwrap();
        RouteResolver::from_config(config, router, &registry_with(classifier.clone())).unwrap()
    }

    fn input(_max_input_chars: usize) -> ClassifierInput {
        ClassifierInput {
            turns: vec![Turn {
                role: Role::User,
                text: "hi".to_string(),
            }],
        }
    }

    /// One case per reason, live and in shadow mode. The alias has tiers
    /// `simple` → `fast` and `complex` → `smart`, falls back to `smart`, and
    /// requires a confidence of 0.6, so only a followed `simple` answer is
    /// served by `fast`. In shadow mode nothing is: an answer that would
    /// have been followed is a `shadow`, every other outcome is unchanged.
    #[tokio::test]
    async fn every_outcome_has_a_reason_and_a_served_alias() {
        let failed = ClassifierError::Failed("upstream said 529".to_string());
        // (reply, reason and served alias live, reason in shadow mode, error)
        let cases = [
            (
                Answer::Tier("simple", Some(0.9)),
                (Reason::Classified, "fast"),
                Reason::Shadow,
                None,
            ),
            // A backend without calibrated confidence is taken at its word.
            (
                Answer::Tier("simple", None),
                (Reason::Classified, "fast"),
                Reason::Shadow,
                None,
            ),
            // Exactly the threshold is confident enough.
            (
                Answer::Tier("simple", Some(0.6)),
                (Reason::Classified, "fast"),
                Reason::Shadow,
                None,
            ),
            // A tier whose alias is the fallback's is still a followed answer.
            (
                Answer::Tier("complex", Some(0.9)),
                (Reason::Classified, "smart"),
                Reason::Shadow,
                None,
            ),
            (
                Answer::Tier("simple", Some(0.59)),
                (Reason::LowConfidence, "smart"),
                Reason::LowConfidence,
                None,
            ),
            (
                Answer::Tier("simple", Some(f64::NAN)),
                (Reason::LowConfidence, "smart"),
                Reason::LowConfidence,
                None,
            ),
            (
                Answer::Tier("medium", Some(0.9)),
                (Reason::UnknownChoice, "smart"),
                Reason::UnknownChoice,
                None,
            ),
            (
                Answer::Fail(failed.clone()),
                (Reason::Error, "smart"),
                Reason::Error,
                Some(failed),
            ),
            (
                Answer::Fail(ClassifierError::Timeout),
                (Reason::Timeout, "smart"),
                Reason::Timeout,
                Some(ClassifierError::Timeout),
            ),
            // Slower than `timeout_ms`: cut off by the resolver.
            (
                Answer::Hang,
                (Reason::Timeout, "smart"),
                Reason::Timeout,
                Some(ClassifierError::Timeout),
            ),
        ];

        for (reply, live, shadow_reason, error) in cases {
            for (shadow, (reason, served)) in [(false, live), (true, (shadow_reason, "smart"))] {
                let classifier = FakeClassifier::new(reply.clone());
                let mut config = gateway_config(json!({}));
                if shadow {
                    config = shadowed(config);
                }
                let resolver = resolver_for(&config, &classifier);

                let decision = resolver.resolve("auto", false, input).await.unwrap();
                let case = format!("{reply:?} shadow={shadow}");
                assert_eq!(decision.requested_alias, "auto", "{case}");
                assert_eq!(decision.served_alias(), served, "{case}");
                assert_eq!(classifier.calls(), 1, "{case}");

                let record = decision.classification.expect(&case);
                assert_eq!(record.reason, reason, "{case}");
                assert_eq!(record.error, error, "{case}");
                match reply {
                    // The answer is recorded whether or not it was followed.
                    // NaN never equals itself, so compare the tier.
                    Answer::Tier(tier, _) => {
                        assert_eq!(record.classification.expect(&case).tier, tier, "{case}");
                    }
                    _ => assert_eq!(record.classification, None, "{case}"),
                }
            }
        }
    }

    /// Shadow mode keeps the whole answer the classifier would have been
    /// followed on, not just its tier.
    #[tokio::test]
    async fn shadow_records_the_would_be_tier_with_its_confidence() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let resolver = resolver_for(&shadowed(gateway_config(json!({}))), &classifier);

        let decision = resolver.resolve("auto", false, input).await.unwrap();

        assert_eq!(decision.served_alias(), "smart");
        assert_eq!(classifier.calls(), 1);
        let record = decision.classification.unwrap();
        assert_eq!(record.reason, Reason::Shadow);
        assert_eq!(record.classification, Some(answer("simple", Some(0.9))));
        assert_eq!(record.error, None);
    }

    /// Opting out serves the fallback without reading the request or asking
    /// the classifier, in shadow mode too.
    #[tokio::test]
    async fn an_opt_out_never_builds_the_input_or_calls_the_classifier() {
        for shadow in [false, true] {
            let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
            let mut config = gateway_config(json!({}));
            if shadow {
                config = shadowed(config);
            }
            let resolver = resolver_for(&config, &classifier);

            let decision = resolver
                .resolve("auto", true, |_| {
                    panic!("an opt-out must not extract input")
                })
                .await
                .unwrap();

            assert_eq!(decision.requested_alias, "auto", "shadow={shadow}");
            assert_eq!(decision.served_alias(), "smart", "shadow={shadow}");
            assert_eq!(classifier.calls(), 0, "shadow={shadow}");
            let record = decision.classification.unwrap();
            assert_eq!(record.reason, Reason::OptOut, "shadow={shadow}");
            assert_eq!(record.classification, None, "shadow={shadow}");
            assert_eq!(record.error, None, "shadow={shadow}");
        }
    }

    /// The opt-out is decided before the breaker is asked: it is reported as
    /// an opt-out while the breaker is open, and leaves the breaker as it is.
    #[tokio::test]
    async fn an_opt_out_is_reported_as_one_while_the_breaker_is_open() {
        let classifier = FakeClassifier::new(Answer::Fail(ClassifierError::Timeout));
        let config = gateway_config(json!({
            "circuit_breaker": {"failure_threshold": 1, "recovery_timeout_secs": 30},
        }));
        let resolver = resolver_for(&config, &classifier);
        let reason = |decision: RouteDecision<'_>| decision.classification.unwrap().reason;

        let tripped = resolver.resolve("auto", false, input).await.unwrap();
        assert_eq!(reason(tripped), Reason::Timeout);

        let opted_out = resolver.resolve("auto", true, input).await.unwrap();
        assert_eq!(opted_out.served_alias(), "smart");
        assert_eq!(reason(opted_out), Reason::OptOut);

        let next = resolver.resolve("auto", false, input).await.unwrap();
        assert_eq!(reason(next), Reason::BreakerOpen);
        assert_eq!(classifier.calls(), 1);
    }

    #[test]
    fn only_the_skip_value_of_the_header_opts_out() {
        let cases = [
            (Some("skip"), true),
            (Some("SKIP"), true),
            (Some("Skip"), true),
            (Some(" skip "), true),
            (Some(""), false),
            (Some("skipped"), false),
            (Some("true"), false),
            (Some("fast"), false),
            (None, false),
        ];
        for (value, skips) in cases {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert(CLASSIFIER_HEADER, value.parse().unwrap());
            }
            assert_eq!(skip_requested(&headers), skips, "{value:?}");
        }

        // Not text at all: ignored like any other value.
        let mut headers = HeaderMap::new();
        let opaque = axum::http::HeaderValue::from_bytes(b"sk\xffip").unwrap();
        headers.insert(CLASSIFIER_HEADER, opaque);
        assert!(!skip_requested(&headers));
    }

    fn asking(text: &'static str) -> impl FnOnce(usize) -> ClassifierInput {
        move |_| ClassifierInput {
            turns: vec![Turn {
                role: Role::User,
                text: text.to_string(),
            }],
        }
    }

    /// The same alias as `auto`, under another name.
    fn with_second_alias(mut config: Config) -> Config {
        let mut second = config.models.last().unwrap().clone();
        second.alias = "auto-2".to_string();
        config.models.push(second);
        config
    }

    #[tokio::test]
    async fn an_identical_input_is_served_from_the_cache_without_a_call() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let resolver = resolver(&classifier);

        let first = resolver.resolve("auto", false, input).await.unwrap();
        let second = resolver.resolve("auto", false, input).await.unwrap();

        assert_eq!(classifier.calls(), 1);
        assert_eq!(first.served_alias(), "fast");
        assert_eq!(second.served_alias(), "fast");
        let first = first.classification.unwrap();
        assert!(!first.cached);
        assert_eq!(first.classification, Some(answer("simple", Some(0.9))));
        let second = second.classification.unwrap();
        assert!(second.cached);
        assert_eq!(second.reason, Reason::Classified);
        assert_eq!(second.error, None);
        // The same answer, with nothing billed for it this time.
        assert_eq!(
            second.classification,
            Some(Classification {
                input_tokens: 0,
                ..answer("simple", Some(0.9))
            })
        );

        // Another input is another question.
        let other = resolver
            .resolve("auto", false, asking("something else"))
            .await
            .unwrap();
        assert!(!other.classification.unwrap().cached);
        assert_eq!(classifier.calls(), 2);
    }

    /// An answer given for one alias is not reused for another, even one
    /// with the same classifier and tiers.
    #[tokio::test]
    async fn another_alias_with_the_same_input_is_a_miss() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let config = with_second_alias(gateway_config(json!({})));
        let resolver = resolver_for(&config, &classifier);

        for (alias, calls) in [("auto", 1), ("auto-2", 2), ("auto", 2), ("auto-2", 2)] {
            let decision = resolver.resolve(alias, false, input).await.unwrap();
            assert_eq!(decision.served_alias(), "fast", "{alias}");
            assert_eq!(classifier.calls(), calls, "{alias}");
        }
    }

    /// The key a route gives an input covers the classifier's model and
    /// every tier's `when` text, so a config change that could change the
    /// answer never finds the old one.
    #[test]
    fn a_changed_when_text_or_classifier_model_changes_the_key() {
        let classifier = FakeClassifier::new(Answer::Hang);
        let key = |config: &Config| {
            let resolver = resolver_for(config, &classifier);
            cache::key(&resolver.classified["auto"].key_prefix, &input(0))
        };
        let base = gateway_config(json!({}));

        let mut reworded = base.clone();
        let auto = reworded.models.iter_mut().find(|m| m.alias == "auto");
        let tiers = &mut auto.unwrap().classifier.as_mut().unwrap().tiers;
        tiers.get_mut("simple").unwrap().when = "Anything short".to_string();

        assert_eq!(key(&base), key(&gateway_config(json!({}))));
        assert_ne!(key(&base), key(&reworded));
        assert_ne!(key(&base), key(&gateway_config(json!({"model": "jev-2"}))));
    }

    /// Only an answer that was followed is kept: after any other outcome
    /// the same input asks the classifier again.
    #[tokio::test]
    async fn an_outcome_that_was_not_followed_is_not_cached() {
        let failed = ClassifierError::Failed("upstream said 529".to_string());
        let cases = [
            (Answer::Fail(ClassifierError::Timeout), Reason::Timeout),
            (Answer::Hang, Reason::Timeout),
            (Answer::Fail(failed), Reason::Error),
            (
                Answer::Fail(ClassifierError::Unavailable("down".to_string())),
                Reason::Error,
            ),
            (
                Answer::Fail(ClassifierError::UnknownChoice),
                Reason::UnknownChoice,
            ),
            (Answer::Tier("medium", Some(0.9)), Reason::UnknownChoice),
            (Answer::Tier("simple", Some(0.59)), Reason::LowConfidence),
            (
                Answer::Tier("simple", Some(f64::NAN)),
                Reason::LowConfidence,
            ),
        ];
        for (reply, reason) in cases {
            let classifier = FakeClassifier::new(reply.clone());
            let resolver = resolver(&classifier);

            for call in 1..=2 {
                let decision = resolver.resolve("auto", false, input).await.unwrap();
                let case = format!("{reply:?} call {call}");
                assert_eq!(decision.served_alias(), "smart", "{case}");
                assert_eq!(classifier.calls(), call, "{case}");
                let record = decision.classification.expect(&case);
                assert_eq!(record.reason, reason, "{case}");
                assert!(!record.cached, "{case}");
            }
        }
    }

    /// A shadow answer is one that would have been followed, so it is kept:
    /// the repeat is still served by the fallback and still reported as a
    /// shadow.
    #[tokio::test]
    async fn a_shadow_answer_is_cached() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let resolver = resolver_for(&shadowed(gateway_config(json!({}))), &classifier);

        for cached in [false, true] {
            let decision = resolver.resolve("auto", false, input).await.unwrap();
            assert_eq!(decision.served_alias(), "smart", "cached={cached}");
            let record = decision.classification.unwrap();
            assert_eq!(record.reason, Reason::Shadow, "cached={cached}");
            assert_eq!(record.cached, cached);
        }
        assert_eq!(classifier.calls(), 1);
    }

    /// An answer already given is served while the classifier is down; an
    /// input it has not answered falls back as before.
    #[tokio::test]
    async fn a_hit_is_served_while_the_breaker_is_open() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let config = gateway_config(json!({
            "circuit_breaker": {"failure_threshold": 1, "recovery_timeout_secs": 30},
        }));
        let resolver = resolver_for(&config, &classifier);
        resolver.resolve("auto", false, input).await.unwrap();

        let breaker = &resolver.classified["auto"].breaker;
        breaker.record_failure();
        assert!(!breaker.can_serve());

        let hit = resolver.resolve("auto", false, input).await.unwrap();
        assert_eq!(hit.served_alias(), "fast");
        let record = hit.classification.unwrap();
        assert_eq!(record.reason, Reason::Classified);
        assert!(record.cached);

        let miss = resolver
            .resolve("auto", false, asking("something else"))
            .await
            .unwrap();
        assert_eq!(miss.served_alias(), "smart");
        let record = miss.classification.unwrap();
        assert_eq!(record.reason, Reason::BreakerOpen);
        assert!(!record.cached);

        // Neither the hit nor the miss reached the classifier or took the
        // breaker's probe.
        assert_eq!(classifier.calls(), 1);
        assert!(!breaker.probe_in_flight());
    }

    /// `cache_ttl_secs: 0` or `cache_max_entries: 0` is no cache: every
    /// request calls the classifier, and an open breaker is noticed before
    /// the request is read.
    #[tokio::test]
    async fn a_disabled_cache_changes_nothing() {
        for off in [
            json!({"cache_ttl_secs": 0}),
            json!({"cache_max_entries": 0}),
        ] {
            let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
            let mut settings = off.clone();
            settings["circuit_breaker"] =
                json!({"failure_threshold": 1, "recovery_timeout_secs": 30});
            let resolver = resolver_for(&gateway_config(settings), &classifier);
            assert!(resolver.classified["auto"].cache.is_none(), "{off}");

            for call in 1..=2 {
                let decision = resolver.resolve("auto", false, input).await.unwrap();
                assert_eq!(decision.served_alias(), "fast", "{off}");
                assert!(!decision.classification.unwrap().cached, "{off}");
                assert_eq!(classifier.calls(), call, "{off}");
            }

            resolver.classified["auto"].breaker.record_failure();
            let decision = resolver
                .resolve("auto", false, |_| {
                    panic!("an open breaker must not extract input")
                })
                .await
                .unwrap();
            assert_eq!(
                decision.classification.unwrap().reason,
                Reason::BreakerOpen,
                "{off}"
            );
            assert_eq!(classifier.calls(), 2, "{off}");
        }
    }

    #[tokio::test]
    async fn a_cached_answer_expires_after_the_ttl() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let resolver = resolver_for(&gateway_config(json!({"cache_ttl_secs": 1})), &classifier);

        resolver.resolve("auto", false, input).await.unwrap();
        let hit = resolver.resolve("auto", false, input).await.unwrap();
        assert!(hit.classification.unwrap().cached);
        assert_eq!(classifier.calls(), 1);

        tokio::time::sleep(Duration::from_millis(1100)).await;

        let expired = resolver.resolve("auto", false, input).await.unwrap();
        assert_eq!(expired.served_alias(), "fast");
        assert!(!expired.classification.unwrap().cached);
        assert_eq!(classifier.calls(), 2);
    }

    /// `gateway_config` with the classified alias renamed, so a test owns
    /// the `ferrox_classifier_decisions_total` series it asserts on.
    fn config_with_alias(alias: &str) -> Config {
        let mut config = gateway_config(json!({}));
        let auto = config
            .models
            .iter_mut()
            .find(|m| m.alias == "auto")
            .unwrap();
        auto.alias = alias.to_string();
        config
    }

    fn decisions(alias: &str, tier: &str, reason: Reason) -> f64 {
        CLASSIFIER_DECISIONS_TOTAL
            .with_label_values(&[alias, tier, reason.as_str()])
            .get()
    }

    /// Every `tier` label value recorded for `alias`, as a scrape shows them.
    fn tier_labels(alias: &str) -> Vec<String> {
        let mut tiers: Vec<String> = crate::telemetry::metrics::gather()
            .lines()
            .filter(|l| l.starts_with("ferrox_classifier_decisions_total{"))
            .filter(|l| l.contains(&format!(r#"alias="{alias}""#)))
            .filter_map(|l| l.split(r#"tier=""#).nth(1)?.split('"').next())
            .map(str::to_string)
            .collect();
        tiers.sort_unstable();
        tiers.dedup();
        tiers
    }

    /// The `tier` label is a configured tier name or `none`, never a string
    /// the backend made up; each decision counts once under its reason.
    #[tokio::test]
    async fn decisions_are_counted_with_bounded_labels() {
        let alias = "auto-metric-labels";
        let config = config_with_alias(alias);
        let cases = [
            (
                Answer::Tier("simple", Some(0.9)),
                "simple",
                Reason::Classified,
            ),
            // The classifier named the tier, though it was not followed.
            (
                Answer::Tier("simple", Some(0.1)),
                "simple",
                Reason::LowConfidence,
            ),
            (
                Answer::Tier("made-up-by-the-backend", Some(0.9)),
                "none",
                Reason::UnknownChoice,
            ),
            (
                Answer::Fail(ClassifierError::UnknownChoice),
                "none",
                Reason::UnknownChoice,
            ),
            (
                Answer::Fail(ClassifierError::Timeout),
                "none",
                Reason::Timeout,
            ),
            (
                Answer::Fail(ClassifierError::Failed("boom".to_string())),
                "none",
                Reason::Error,
            ),
        ];
        let mut expected: HashMap<(&str, &str), f64> = HashMap::new();
        for (reply, tier, reason) in cases {
            let classifier = FakeClassifier::new(reply.clone());
            let resolver = resolver_for(&config, &classifier);
            resolver.resolve(alias, false, input).await.unwrap();

            let count = expected.entry((tier, reason.as_str())).or_default();
            *count += 1.0;
            assert_eq!(decisions(alias, tier, reason), *count, "{reply:?}");
        }

        assert_eq!(tier_labels(alias), ["none", "simple"]);
        // A statically routed alias is not a classifier decision.
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        resolver_for(&config, &classifier)
            .resolve("fast", false, input)
            .await
            .unwrap();
        assert!(tier_labels("fast").is_empty());
    }

    /// An opt-out, a shadow answer and a cached answer are decisions like
    /// any other: counted under their reason and recorded with the request.
    #[tokio::test]
    async fn an_opt_out_a_shadow_and_a_cache_hit_are_counted_and_recorded() {
        let alias = "auto-metric-modes";
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));

        let resolver = resolver_for(&config_with_alias(alias), &classifier);
        let decision = resolver.resolve(alias, true, input).await.unwrap();
        assert_eq!(decisions(alias, "none", Reason::OptOut), 1.0);
        let record = decision.routing_record().unwrap();
        assert_eq!(record.reason, "opt_out");
        assert_eq!(
            (record.confidence, record.input_tokens, record.model),
            (None, None, None)
        );

        // The second identical request is answered from the cache: counted
        // again, and recorded with the tokens this request was billed — none.
        let fresh = resolver.resolve(alias, false, input).await.unwrap();
        assert_eq!(fresh.routing_record().unwrap().input_tokens, Some(3));
        let hit = resolver.resolve(alias, false, input).await.unwrap();
        assert!(hit.classification.as_ref().unwrap().cached);
        assert_eq!(classifier.calls(), 1);
        assert_eq!(decisions(alias, "simple", Reason::Classified), 2.0);
        let record = hit.routing_record().unwrap();
        assert_eq!(record.reason, "classified");
        assert_eq!(record.input_tokens, Some(0));
        assert_eq!(record.model.as_deref(), Some("fake-1"));

        // Shadow mode names the tier that would have served the request.
        let resolver = resolver_for(&shadowed(config_with_alias(alias)), &classifier);
        let decision = resolver.resolve(alias, false, input).await.unwrap();
        assert_eq!(decision.served_alias(), "smart");
        assert_eq!(decisions(alias, "simple", Reason::Shadow), 1.0);
        assert_eq!(decision.routing_record().unwrap().reason, "shadow");
    }

    /// The duration histogram times the classifier call: a request the
    /// classifier was never asked about adds no sample.
    #[tokio::test]
    async fn only_a_call_to_the_classifier_is_timed() {
        let id = "timed-classifier";
        // Its own classifier id, so the series is this test's alone.
        let mut config = gateway_config(json!({}));
        config.classifiers[0].id = id.to_string();
        let auto = config
            .models
            .iter_mut()
            .find(|m| m.alias == "auto")
            .unwrap();
        auto.classifier.as_mut().unwrap().classifier = id.to_string();
        let samples = || {
            CLASSIFIER_DURATION_SECONDS
                .with_label_values(&[id])
                .get_sample_count()
        };
        let classifier = FakeClassifier::new(Answer::Hang);
        let providers = Upstream::registry();
        let router = ModelRouter::from_config(&config, &providers).unwrap();
        let backend: Arc<dyn Classifier> = classifier.clone();
        let registry = ClassifierRegistry::from([(id.to_string(), backend)]);
        let resolver = RouteResolver::from_config(&config, router, &registry).unwrap();

        resolver
            .resolve("auto", false, |_| ClassifierInput::default())
            .await
            .unwrap();
        assert_eq!(samples(), 0, "nothing to classify");

        // A timed-out call is a classifier latency too.
        let decision = resolver.resolve("auto", false, input).await.unwrap();
        assert_eq!(decision.classification.unwrap().reason, Reason::Timeout);
        assert_eq!(samples(), 1);
    }

    #[tokio::test]
    async fn the_routing_record_carries_what_the_classifier_reported() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let decision = resolver(&classifier)
            .resolve("auto", false, input)
            .await
            .unwrap();
        let record = decision.routing_record().unwrap();
        assert_eq!(record.requested_model, "auto");
        assert_eq!(record.reason, "classified");
        assert_eq!(record.confidence, Some(0.9));
        assert_eq!(record.input_tokens, Some(3));
        assert_eq!(record.model.as_deref(), Some("fake-1"));
        assert_eq!(
            record.latency_ms,
            decision.classification.unwrap().latency.as_millis() as u64
        );

        // No answer: only the request, the reason and the time spent.
        let classifier = FakeClassifier::new(Answer::Fail(ClassifierError::Timeout));
        let decision = resolver(&classifier)
            .resolve("auto", false, input)
            .await
            .unwrap();
        let record = decision.routing_record().unwrap();
        assert_eq!(record.reason, "timeout");
        assert_eq!(
            (record.confidence, record.input_tokens, record.model),
            (None, None, None)
        );

        // A confidence JSON cannot carry is not recorded.
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(f64::NAN)));
        let decision = resolver(&classifier)
            .resolve("auto", false, input)
            .await
            .unwrap();
        let record = decision.routing_record().unwrap();
        assert_eq!(record.reason, "low_confidence");
        assert_eq!(record.confidence, None);
        assert_eq!(record.model.as_deref(), Some("fake-1"));

        let decision = resolver(&classifier)
            .resolve("fast", false, input)
            .await
            .unwrap();
        assert_eq!(decision.routing_record(), None);
    }

    #[tokio::test]
    async fn the_routed_model_header_is_set_for_a_classified_alias_only() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let resolver = resolver(&classifier);
        let header = |response: Response| {
            response
                .headers()
                .get(ROUTED_MODEL_HEADER)
                .map(|v| v.to_str().unwrap().to_string())
        };

        let decision = resolver.resolve("auto", false, input).await.unwrap();
        let response = decision.with_routed_model_header(Response::default());
        assert_eq!(header(response).as_deref(), Some("fast"));

        let decision = resolver.resolve("fast", false, input).await.unwrap();
        let response = decision.with_routed_model_header(Response::default());
        assert_eq!(header(response), None);
    }

    #[tokio::test]
    async fn a_request_with_nothing_to_classify_serves_the_fallback_without_a_call() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let resolver = resolver(&classifier);

        let decision = resolver
            .resolve("auto", false, |_| ClassifierInput::default())
            .await
            .unwrap();

        assert_eq!(decision.served_alias(), "smart");
        assert_eq!(classifier.calls(), 0);
        let record = decision.classification.unwrap();
        assert_eq!(record.reason, Reason::Error);
        assert_eq!(record.error, Some(ClassifierError::NoInput));
    }

    #[tokio::test]
    async fn the_classifier_sees_the_capped_input_and_the_alias_tiers() {
        let classifier = FakeClassifier::new(Answer::Tier("complex", Some(1.0)));
        let config = gateway_config(json!({"max_input_chars": 42}));
        let resolver = resolver_for(&config, &classifier);

        let decision = resolver
            .resolve("auto", false, |max_input_chars| {
                assert_eq!(max_input_chars, 42);
                input(max_input_chars)
            })
            .await
            .unwrap();

        assert_eq!(decision.served_alias(), "smart");
        let record = decision.classification.unwrap();
        assert_eq!(record.reason, Reason::Classified);
        assert_eq!(record.classification, Some(answer("complex", Some(1.0))));
        let (seen, tiers) = classifier.seen().unwrap();
        assert_eq!(seen, input(0));
        assert_eq!(tiers, ["complex", "simple"]);
    }

    #[tokio::test]
    async fn a_static_alias_never_builds_the_input_or_calls_the_classifier() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let resolver = resolver(&classifier);

        // The opt-out is not looked at for a static alias.
        for skip_classifier in [false, true] {
            let decision = resolver
                .resolve("fast", skip_classifier, |_| {
                    panic!("a static alias must not extract input")
                })
                .await
                .unwrap();

            assert_eq!(decision.requested_alias, "fast");
            assert_eq!(decision.served_alias(), "fast");
            assert!(decision.classification.is_none());
        }
        assert_eq!(classifier.calls(), 0);
    }

    #[tokio::test]
    async fn an_unknown_alias_is_the_ordinary_not_configured_error() {
        let classifier = FakeClassifier::new(Answer::Tier("simple", Some(0.9)));
        let resolver = resolver(&classifier);

        let result = resolver
            .resolve("nope", false, |_| {
                panic!("an unknown alias must not extract input")
            })
            .await;

        match result {
            Err(ProxyError::ModelNotFound(msg)) => {
                assert_eq!(msg, "Model alias 'nope' is not configured");
            }
            Err(e) => panic!("unexpected error: {e}"),
            Ok(_) => panic!("an unknown alias must not resolve"),
        }
        assert_eq!(classifier.calls(), 0);
    }

    #[test]
    fn a_classified_alias_without_its_backend_or_pools_fails_at_startup() {
        let config = gateway_config(json!({}));
        let router = || ModelRouter::from_config(&config, &Upstream::registry()).unwrap();

        let err = RouteResolver::from_config(&config, router(), &ClassifierRegistry::new())
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            "Model 'auto' uses unknown classifier 'fake'"
        );

        // Bypassing `validate()`: a fallback that has no pool.
        let mut broken = config.clone();
        let auto = broken
            .models
            .iter_mut()
            .find(|m| m.alias == "auto")
            .unwrap();
        auto.classifier.as_mut().unwrap().fallback_alias = "missing".to_string();
        let classifier = FakeClassifier::new(Answer::Hang);
        let err = RouteResolver::from_config(&broken, router(), &registry_with(classifier))
            .err()
            .unwrap();
        assert_eq!(
            format!("{err:#}"),
            "Model 'auto' cannot be classified: Model not found: Model alias 'missing' is not configured"
        );
    }
}
