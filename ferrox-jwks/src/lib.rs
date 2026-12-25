//! The public keys that JWT issuers sign their tokens with.
//!
//! The gateway checks the tokens of its trusted issuers and the control plane
//! those of partner issuers, so both use this crate. It finds the key for a
//! token. Verifying the token with it is up to the caller.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use anyhow::bail;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyAlgorithm};
use jsonwebtoken::{Algorithm, DecodingKey, Header};
use reqwest::redirect;
use serde::Deserialize;
use tokio::sync::{Mutex, OwnedMutexGuard};

/// Every algorithm except those with a shared secret. For an issuer outside the
/// operator's control: whoever can check a token signed with a shared secret
/// can also make one.
pub const ASYMMETRIC_ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// How long to wait after a refresh that a request caused before another request
/// can cause one. The `kid` is read before the signature is verified, so without
/// this anyone could make Ferrox flood an issuer.
const REFRESH_COOLDOWN: Duration = Duration::from_secs(5);

/// Longest time to wait for an issuer's keys.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest answer to accept from an issuer. Real key sets have a few kilobytes.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

const MAX_REDIRECTS: usize = 5;

/// Fetches and caches key sets by their URL. New URLs can be used at any time.
pub struct JwksCache {
    key_sets: RwLock<HashMap<String, Arc<KeySet>>>,
    fetcher: Fetcher,
    ttl: Duration,
    refresh_cooldown: Duration,
}

#[derive(Clone)]
struct Fetcher {
    client: reqwest::Client,
    timeout: Duration,
}

#[derive(Default)]
struct KeySet {
    cached: RwLock<Option<CachedKeys>>,
    /// When the last refresh caused by a request ended. Held during the refresh,
    /// so that other requests wait for its result.
    last_refresh: Arc<Mutex<Option<Instant>>>,
}

#[derive(Clone)]
struct CachedKeys {
    keys: Arc<JwkSet>,
    fetched_at: Instant,
}

impl KeySet {
    fn cached(&self) -> Option<CachedKeys> {
        self.cached
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn store(&self, keys: JwkSet) {
        *self.cached.write().unwrap_or_else(PoisonError::into_inner) = Some(CachedKeys {
            keys: Arc::new(keys),
            fetched_at: Instant::now(),
        });
    }
}

impl JwksCache {
    /// Fails only if the HTTP client can't be set up.
    pub fn new(ttl: Duration) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .redirect(redirect::Policy::custom(follow_redirect))
            .build()?;
        Ok(Self {
            key_sets: RwLock::default(),
            fetcher: Fetcher {
                client,
                timeout: FETCH_TIMEOUT,
            },
            ttl,
            refresh_cooldown: REFRESH_COOLDOWN,
        })
    }

    /// Returns the key for a token with this `header`, and the algorithm to
    /// verify it with. `None` if there is no such key, or if its algorithm is
    /// not in `allowed`. Without `allowed`, the key decides about the algorithm.
    ///
    /// Fetches the keys if they are missing or expired, or if none has the
    /// token's `kid`. If that fails, or was just done, uses the keys it has.
    pub async fn decoding_key(
        &self,
        jwks_uri: &str,
        allowed: Option<&[Algorithm]>,
        header: &Header,
    ) -> Option<(DecodingKey, Algorithm)> {
        let keys = self.keys_for(jwks_uri, header.kid.as_deref()).await?;
        let jwk = find_jwk(&keys, header.kid.as_deref())?;
        let algorithm = select_algorithm(jwk, allowed, header.alg)?;
        Some((DecodingKey::from_jwk(jwk).ok()?, algorithm))
    }

    /// Fetches the keys of all `jwks_uris`, one after the other.
    pub async fn refresh_all(&self, jwks_uris: &[String]) {
        for jwks_uri in jwks_uris {
            match self.fetcher.fetch(jwks_uri).await {
                Ok(keys) => {
                    self.key_set(jwks_uri).store(keys);
                    tracing::debug!(%jwks_uri, "Fetched the issuer's keys");
                }
                Err(error) => {
                    tracing::warn!(%jwks_uri, %error, "Failed to fetch the issuer's keys");
                }
            }
        }
    }

    /// Spawns a background task that refreshes the keys of `jwks_uris` at 80% of
    /// the TTL.
    pub fn spawn_refresh_task(self: Arc<Self>, jwks_uris: Vec<String>) {
        let refresh_interval = self.ttl.mul_f32(0.8);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(refresh_interval);
            ticker.tick().await; // skip immediate first tick
            loop {
                ticker.tick().await;
                self.refresh_all(&jwks_uris).await;
            }
        });
    }

    /// Puts keys in the cache as if they had just been fetched.
    #[cfg(any(test, feature = "test-util"))]
    pub fn seed(&self, jwks_uri: &str, keys: JwkSet) {
        self.key_set(jwks_uri).store(keys);
    }

    fn key_set(&self, jwks_uri: &str) -> Arc<KeySet> {
        let key_sets = self.key_sets.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(key_set) = key_sets.get(jwks_uri) {
            return key_set.clone();
        }
        drop(key_sets);
        let mut key_sets = self
            .key_sets
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        key_sets.entry(jwks_uri.to_string()).or_default().clone()
    }

    async fn keys_for(&self, jwks_uri: &str, kid: Option<&str>) -> Option<Arc<JwkSet>> {
        let key_set = self.key_set(jwks_uri);
        let usable = || {
            let cached = key_set.cached()?;
            let fresh = cached.fetched_at.elapsed() < self.ttl;
            (fresh && find_jwk(&cached.keys, kid).is_some()).then_some(cached.keys)
        };
        if let Some(keys) = usable() {
            return Some(keys);
        }

        let last_refresh = key_set.last_refresh.clone().lock_owned().await;
        // Another request may have refreshed the keys in the meantime.
        if let Some(keys) = usable() {
            return Some(keys);
        }
        if last_refresh.is_none_or(|at| at.elapsed() >= self.refresh_cooldown) {
            tracing::debug!(%jwks_uri, ?kid, "Refreshing the issuer's keys");
            // On its own task, so that it finishes even if the client that
            // caused it disconnects.
            let refresh = refresh(
                self.fetcher.clone(),
                jwks_uri.to_string(),
                key_set.clone(),
                last_refresh,
            );
            if let Err(error) = tokio::spawn(refresh).await {
                tracing::error!(%jwks_uri, %error, "Refreshing the issuer's keys failed");
            }
        }
        key_set.cached().map(|cached| cached.keys)
    }
}

/// Fetches the keys and ends the refresh that `last_refresh` stands for.
async fn refresh(
    fetcher: Fetcher,
    jwks_uri: String,
    key_set: Arc<KeySet>,
    mut last_refresh: OwnedMutexGuard<Option<Instant>>,
) {
    match fetcher.fetch(&jwks_uri).await {
        Ok(keys) => key_set.store(keys),
        Err(error) => {
            tracing::warn!(
                %jwks_uri, %error,
                "Failed to refresh the issuer's keys. Using the old ones if there are any"
            );
        }
    }
    *last_refresh = Some(Instant::now());
}

impl Fetcher {
    async fn fetch(&self, jwks_uri: &str) -> Result<JwkSet, anyhow::Error> {
        let mut response = self
            .client
            .get(jwks_uri)
            .timeout(self.timeout)
            .send()
            .await?
            .error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                bail!("the answer is larger than {MAX_RESPONSE_BYTES} bytes");
            }
            body.extend_from_slice(&chunk);
        }
        parse_key_set(&body)
    }
}

/// Follows a few redirects, but never from HTTPS to plain HTTP, where anyone on
/// the way could replace the keys.
fn follow_redirect(attempt: redirect::Attempt<'_>) -> redirect::Action {
    let downgrade = attempt.url().scheme() != "https"
        && attempt.previous().iter().any(|url| url.scheme() == "https");
    if downgrade {
        attempt.error("redirect from HTTPS to another scheme")
    } else if attempt.previous().len() > MAX_REDIRECTS {
        attempt.error("too many redirects")
    } else {
        attempt.follow()
    }
}

/// Leaves out keys of a type that isn't known, as RFC 7517 asks, so that they
/// don't make the others unusable.
fn parse_key_set(body: &[u8]) -> Result<JwkSet, anyhow::Error> {
    #[derive(Deserialize)]
    struct RawKeySet {
        keys: Vec<serde_json::Value>,
    }
    let raw: RawKeySet = serde_json::from_slice(body)?;
    let keys = raw
        .keys
        .into_iter()
        .filter_map(|key| serde_json::from_value(key).ok())
        .collect();
    Ok(JwkSet { keys })
}

/// Finds the key with this `kid`. A single key without a `kid` matches any, as
/// there is nothing to choose from. Without a `kid`, returns the first key.
fn find_jwk<'a>(keys: &'a JwkSet, kid: Option<&str>) -> Option<&'a Jwk> {
    match kid {
        Some(kid) => keys.find(kid).or(match keys.keys.as_slice() {
            [only] if only.common.key_id.is_none() => Some(only),
            _ => None,
        }),
        None => keys.keys.first(),
    }
}

/// The algorithm to verify a token with: the key's own if it names one, else,
/// with an `allowed` list, the token's if it suits the key. The token's
/// algorithm is not verified yet, so it never counts on its own.
fn select_algorithm(
    jwk: &Jwk,
    allowed: Option<&[Algorithm]>,
    token_algorithm: Algorithm,
) -> Option<Algorithm> {
    let named = jwk.common.key_algorithm.as_ref().and_then(to_algorithm);
    let Some(allowed) = allowed else {
        return named.or_else(|| algorithms_for(&jwk.algorithm).first().copied());
    };
    let algorithm = named.unwrap_or(token_algorithm);
    let suits_key = algorithms_for(&jwk.algorithm).contains(&algorithm);
    (suits_key && allowed.contains(&algorithm)).then_some(algorithm)
}

fn to_algorithm(algorithm: &KeyAlgorithm) -> Option<Algorithm> {
    match algorithm {
        KeyAlgorithm::HS256 => Some(Algorithm::HS256),
        KeyAlgorithm::HS384 => Some(Algorithm::HS384),
        KeyAlgorithm::HS512 => Some(Algorithm::HS512),
        KeyAlgorithm::RS256 => Some(Algorithm::RS256),
        KeyAlgorithm::RS384 => Some(Algorithm::RS384),
        KeyAlgorithm::RS512 => Some(Algorithm::RS512),
        KeyAlgorithm::ES256 => Some(Algorithm::ES256),
        KeyAlgorithm::ES384 => Some(Algorithm::ES384),
        KeyAlgorithm::PS256 => Some(Algorithm::PS256),
        KeyAlgorithm::PS384 => Some(Algorithm::PS384),
        KeyAlgorithm::PS512 => Some(Algorithm::PS512),
        KeyAlgorithm::EdDSA => Some(Algorithm::EdDSA),
        _ => None,
    }
}

/// The algorithms that a key can be used with, the most common one first.
fn algorithms_for(key: &AlgorithmParameters) -> &'static [Algorithm] {
    match key {
        AlgorithmParameters::RSA(_) => &[
            Algorithm::RS256,
            Algorithm::RS384,
            Algorithm::RS512,
            Algorithm::PS256,
            Algorithm::PS384,
            Algorithm::PS512,
        ],
        AlgorithmParameters::EllipticCurve(key) => match key.curve {
            EllipticCurve::P256 => &[Algorithm::ES256],
            EllipticCurve::P384 => &[Algorithm::ES384],
            _ => &[],
        },
        AlgorithmParameters::OctetKeyPair(_) => &[Algorithm::EdDSA],
        AlgorithmParameters::OctetKey(_) => &[Algorithm::HS256, Algorithm::HS384, Algorithm::HS512],
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::{Value, json};

    use super::*;

    const RSA_N: &str = "0vx7agoebGcQSuuPiLJXZptN9nndrQmbXEps2aiAFbWhM78LhWx4cbbfAAtVT86zwu1RK7aPFFxuhDR1L6tSoc_BJECPebWKRXjBZCiFV4n3oknjhMstn64tZ_2W-5JsGY4Hc5n9yBXArwl93lqt7_RN5w6Cf0h4QyQ5v-65YGjQR0_FDW2QvzqY368QQMicAtaSqzs8KJZgnYb9c7d0zgdAZHzu6qMQvRL5hajrn1n91CbOpbISD08qNLyrdkt-bFTWhAI4vMQFh6WeZu0fM4lFd2NcRwr3XPksINHaQ-G_xBniIqbw0Ls1jF44-csFCur-kEgU8awapJzKnqDKgw";
    const EC_X: &str = "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU";
    const EC_Y: &str = "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0";

    fn rsa(kid: &str) -> Value {
        json!({"kty": "RSA", "kid": kid, "n": RSA_N, "e": "AQAB"})
    }

    fn oct(kid: &str) -> Value {
        json!({"kty": "oct", "kid": kid, "k": URL_SAFE_NO_PAD.encode("a shared secret")})
    }

    /// `key` with the fields of `changes`.
    fn with(mut key: Value, changes: Value) -> Value {
        for (name, value) in changes.as_object().unwrap() {
            key[name] = value.clone();
        }
        key
    }

    fn jwk(key: Value) -> Jwk {
        serde_json::from_value(key).unwrap()
    }

    fn key_set(keys: &[Value]) -> JwkSet {
        JwkSet {
            keys: keys.iter().cloned().map(jwk).collect(),
        }
    }

    fn header(algorithm: Algorithm, kid: Option<&str>) -> Header {
        let mut header = Header::new(algorithm);
        header.kid = kid.map(str::to_string);
        header
    }

    // ── Finding a key ─────────────────────────────────────────────────────────

    #[test]
    fn a_kid_only_matches_its_own_key() {
        let keys = key_set(&[rsa("a"), rsa("b")]);
        assert_eq!(find_jwk(&keys, Some("b")), Some(&keys.keys[1]));
        assert_eq!(find_jwk(&keys, Some("c")), None);
        assert_eq!(find_jwk(&key_set(&[rsa("a")]), Some("c")), None);
        assert_eq!(find_jwk(&key_set(&[]), Some("a")), None);
    }

    #[test]
    fn a_single_key_without_a_kid_matches_any_kid() {
        let unnamed = with(rsa("a"), json!({"kid": null}));
        assert!(find_jwk(&key_set(std::slice::from_ref(&unnamed)), Some("c")).is_some());
        assert!(find_jwk(&key_set(&[rsa("a"), unnamed]), Some("c")).is_none());
    }

    #[test]
    fn a_token_without_a_kid_gets_the_first_key() {
        let keys = key_set(&[rsa("a"), rsa("b")]);
        assert_eq!(find_jwk(&keys, None), Some(&keys.keys[0]));
        assert_eq!(find_jwk(&key_set(&[]), None), None);
    }

    #[test]
    fn keys_of_an_unknown_type_are_left_out() {
        let body = json!({"keys": [{"kty": "AKP", "kid": "new", "pub": "x"}, rsa("a")]});
        let keys = parse_key_set(body.to_string().as_bytes()).unwrap();
        assert_eq!(keys, key_set(&[rsa("a")]));

        assert!(parse_key_set(b"{}").is_err());
        assert!(parse_key_set(b"<html>").is_err());
    }

    // ── Choosing the algorithm ────────────────────────────────────────────────

    #[test]
    fn without_a_list_the_key_decides() {
        use Algorithm::*;
        let ec = json!({"kty": "EC", "crv": "P-256", "x": EC_X, "y": EC_Y});
        for (key, algorithm) in [
            (rsa("a"), RS256),
            (with(rsa("a"), json!({"alg": "PS384"})), PS384),
            // Not a signature algorithm.
            (with(rsa("a"), json!({"alg": "RSA-OAEP"})), RS256),
            (ec.clone(), ES256),
            (with(ec, json!({"crv": "P-384"})), ES384),
            (json!({"kty": "OKP", "crv": "Ed25519", "x": EC_X}), EdDSA),
            (oct("a"), HS256),
            (with(oct("a"), json!({"alg": "HS512"})), HS512),
        ] {
            // Whatever the token says.
            for token_algorithm in [RS512, HS256] {
                assert_eq!(
                    select_algorithm(&jwk(key.clone()), None, token_algorithm),
                    Some(algorithm),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn with_a_list_only_allowed_algorithms_that_suit_the_key_are_used() {
        use Algorithm::*;
        let rs256 = with(rsa("a"), json!({"alg": "RS256"}));
        let cases: &[(&Value, &[Algorithm], Algorithm, Option<Algorithm>)] = &[
            // The key names its algorithm.
            (&rs256, &[RS256, ES256], RS256, Some(RS256)),
            (&rs256, &[RS256, ES256], ES256, Some(RS256)),
            (&rs256, &[PS256], PS256, None),
            // It doesn't, so the token's is used.
            (&rsa("a"), &[RS256, PS256], PS256, Some(PS256)),
            (&rsa("a"), &[RS256], PS256, None),
            (&rsa("a"), &[RS256, ES256], ES256, None),
            // An RSA key used as a shared secret.
            (&rsa("a"), &[RS256, HS256], HS256, None),
            (&oct("a"), ASYMMETRIC_ALGORITHMS, HS256, None),
            (&oct("a"), ASYMMETRIC_ALGORITHMS, RS256, None),
            // The key claims an algorithm that it can't be used with.
            (
                &with(oct("a"), json!({"alg": "RS256"})),
                &[RS256],
                RS256,
                None,
            ),
            (&rs256, &[], RS256, None),
        ];
        for (key, allowed, token_algorithm, expected) in cases {
            assert_eq!(
                select_algorithm(&jwk((*key).clone()), Some(allowed), *token_algorithm),
                *expected,
                "{key} {allowed:?} {token_algorithm:?}"
            );
        }
    }

    // ── Fetching and caching ──────────────────────────────────────────────────

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}")
    }

    /// An issuer on localhost whose keys can be changed. Answers with an error
    /// while it has none.
    struct TestIssuer {
        jwks_uri: String,
        kid: Arc<Mutex<Option<&'static str>>>,
        fetches: Arc<AtomicUsize>,
    }

    impl TestIssuer {
        async fn start(kid: &'static str) -> Self {
            let current = Arc::new(Mutex::new(Some(kid)));
            let fetches = Arc::new(AtomicUsize::new(0));
            let (keys, count) = (current.clone(), fetches.clone());
            let answer = move || async move {
                count.fetch_add(1, Ordering::SeqCst);
                // Long enough for concurrent requests to overlap.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let kid = *keys.lock().unwrap();
                kid.map(|kid| axum::Json(json!({"keys": [rsa(kid)]})))
                    .ok_or(StatusCode::SERVICE_UNAVAILABLE)
            };
            let base = serve(Router::new().route("/jwks.json", get(answer))).await;
            Self {
                jwks_uri: format!("{base}/jwks.json"),
                kid: current,
                fetches,
            }
        }

        fn set_kid(&self, kid: Option<&'static str>) {
            *self.kid.lock().unwrap() = kid;
        }

        fn fetches(&self) -> usize {
            self.fetches.load(Ordering::SeqCst)
        }

        async fn prefetched_cache(&self) -> JwksCache {
            let cache = cache();
            cache
                .refresh_all(std::slice::from_ref(&self.jwks_uri))
                .await;
            cache
        }

        async fn has_key(&self, cache: &JwksCache, kid: &str) -> bool {
            let header = header(Algorithm::RS256, Some(kid));
            cache
                .decoding_key(&self.jwks_uri, None, &header)
                .await
                .is_some()
        }
    }

    fn cache() -> JwksCache {
        JwksCache::new(Duration::from_secs(300)).unwrap()
    }

    #[tokio::test]
    async fn keys_are_fetched_on_first_use_and_then_cached() {
        let issuer = TestIssuer::start("key").await;
        let cache = cache();
        for _ in 0..5 {
            assert!(issuer.has_key(&cache, "key").await);
        }
        assert_eq!(issuer.fetches(), 1);
    }

    #[tokio::test]
    async fn a_new_key_is_found_on_first_use() {
        let issuer = TestIssuer::start("old").await;
        let cache = issuer.prefetched_cache().await;
        issuer.set_kid(Some("new"));

        assert!(issuer.has_key(&cache, "new").await);
        assert!(!issuer.has_key(&cache, "old").await);
        assert_eq!(issuer.fetches(), 2);
    }

    #[tokio::test]
    async fn requests_share_a_refresh() {
        let issuer = TestIssuer::start("old").await;
        let cache = issuer.prefetched_cache().await;
        issuer.set_kid(Some("new"));

        let requests = (0..20).map(|_| issuer.has_key(&cache, "new"));
        let found = futures::future::join_all(requests).await;
        assert!(found.into_iter().all(|found| found));
        assert_eq!(issuer.fetches(), 2);
    }

    #[tokio::test]
    async fn unknown_kids_cause_one_refresh_per_cooldown() {
        for kid_during_refresh in [Some("key"), None] {
            let issuer = TestIssuer::start("key").await;
            let cache = issuer.prefetched_cache().await;
            issuer.set_kid(kid_during_refresh);

            for i in 0..20 {
                assert!(!issuer.has_key(&cache, &format!("made-up-{i}")).await);
            }
            assert_eq!(issuer.fetches(), 2);
            assert!(issuer.has_key(&cache, "key").await);
        }
    }

    #[tokio::test]
    async fn a_refresh_finishes_without_the_request_that_caused_it() {
        let issuer = TestIssuer::start("old").await;
        let cache = issuer.prefetched_cache().await;
        issuer.set_kid(Some("new"));

        let refreshing = async {
            while issuer.fetches() < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            _ = issuer.has_key(&cache, "new") => panic!("the request was not cancelled"),
            () = refreshing => {}
        }
        assert!(issuer.has_key(&cache, "new").await);
        assert!(!issuer.has_key(&cache, "made-up").await);
        assert_eq!(issuer.fetches(), 2);
    }

    #[tokio::test]
    async fn an_unknown_kid_refreshes_again_after_the_cooldown() {
        let issuer = TestIssuer::start("old").await;
        let mut cache = issuer.prefetched_cache().await;
        cache.refresh_cooldown = Duration::from_millis(100);

        assert!(!issuer.has_key(&cache, "new").await);
        issuer.set_kid(Some("new"));
        tokio::time::sleep(cache.refresh_cooldown).await;
        assert!(issuer.has_key(&cache, "new").await);
    }

    #[tokio::test]
    async fn expired_keys_are_used_while_the_issuer_is_down() {
        let issuer = TestIssuer::start("key").await;
        let mut cache = issuer.prefetched_cache().await;
        cache.ttl = Duration::ZERO;
        issuer.set_kid(None);

        for _ in 0..5 {
            assert!(issuer.has_key(&cache, "key").await);
        }
        assert_eq!(issuer.fetches(), 2);
    }

    #[tokio::test]
    async fn a_disallowed_algorithm_does_not_cause_a_refresh() {
        let issuer = TestIssuer::start("key").await;
        let cache = issuer.prefetched_cache().await;
        let header = header(Algorithm::RS256, Some("key"));
        let key = cache
            .decoding_key(&issuer.jwks_uri, Some(&[Algorithm::ES256]), &header)
            .await;
        assert!(key.is_none());
        assert_eq!(issuer.fetches(), 1);
    }

    #[tokio::test]
    async fn issuers_have_their_own_keys() {
        let (a, b) = (TestIssuer::start("a").await, TestIssuer::start("b").await);
        let cache = cache();
        assert!(a.has_key(&cache, "a").await);
        assert!(b.has_key(&cache, "b").await);
        assert!(!a.has_key(&cache, "b").await);
    }

    #[tokio::test]
    async fn a_slow_or_large_answer_is_an_error() {
        let endless = || async {
            let chunk = || Ok::<_, std::io::Error>(vec![b' '; 65536]);
            axum::body::Body::from_stream(futures::stream::repeat_with(chunk))
        };
        let slow = || async { tokio::time::sleep(Duration::from_secs(60)).await };
        let app = Router::new()
            .route("/slow", get(slow))
            .route("/large", get(endless));
        let base = serve(app).await;
        let mut cache = cache();

        let error = cache
            .fetcher
            .fetch(&format!("{base}/large"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("larger than"), "{error}");

        cache.fetcher.timeout = Duration::from_millis(100);
        assert!(cache.fetcher.fetch(&format!("{base}/slow")).await.is_err());
    }

    #[tokio::test]
    async fn a_few_redirects_are_followed() {
        let to = |target: &'static str| {
            get(
                move || async move { (StatusCode::FOUND, [(header::LOCATION, target)]).into_response() },
            )
        };
        let app = Router::new()
            .route("/moved", to("/jwks.json"))
            .route("/loop", to("/loop"))
            .route(
                "/jwks.json",
                get(|| async { axum::Json(json!({"keys": [rsa("a")]})) }),
            );
        let base = serve(app).await;
        assert!(
            cache()
                .fetcher
                .fetch(&format!("{base}/moved"))
                .await
                .is_ok()
        );
        assert!(
            cache()
                .fetcher
                .fetch(&format!("{base}/loop"))
                .await
                .is_err()
        );
    }
}
