use chrono::Utc;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::models::{Client, SigningKey};
use crate::error::CpError;

/// A signed JWT and its metadata.
pub struct SignedToken {
    /// The compact serialised JWT string (`header.payload.signature`).
    pub token: String,
    /// The `jti` claim embedded in the token.
    pub jti: String,
    /// UTC expiry timestamp (Unix seconds).
    pub expires_at: i64,
}

/// Rate-limit sub-object inside the `ferrox` custom claim.
#[derive(Debug, Serialize, Deserialize)]
struct RateLimitClaim {
    requests_per_minute: i32,
    burst: i32,
}

/// The `ferrox` custom claim namespace.
#[derive(Debug, Serialize, Deserialize)]
struct FerroxClaim {
    tenant_id: String,
    /// UUID of the client in the control-plane `clients` table.
    client_id: String,
    allowed_models: Vec<String>,
    rate_limit: RateLimitClaim,
    /// Maximum tokens allowed per budget period.  `None` means unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    token_budget: Option<i64>,
    /// Budget period: "daily" or "monthly".
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_period: Option<String>,
    /// Start of the first budget period, in Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_anchor: Option<i64>,
}

/// Full JWT claims payload.
#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    sub: String,
    iss: String,
    aud: String,
    exp: i64,
    iat: i64,
    jti: String,
    ferrox: FerroxClaim,
    /// Who the token was issued to, if a partner's token was exchanged for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    act: Option<Actor>,
}

/// The caller behind an exchanged token: the `act` claim of RFC 8693.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Actor {
    pub iss: String,
    pub sub: String,
}

/// Signs JWTs for control-plane clients.
///
/// The signing key is loaded from the database at startup and cached here.
/// Construct one instance per process (or refresh after key rotation).
pub struct JwtSigner {
    encoding_key: EncodingKey,
    kid: String,
    issuer: String,
}

impl JwtSigner {
    /// Create a `JwtSigner` from a [`SigningKey`] row whose private key bytes
    /// have already been decrypted.
    pub fn new(
        signing_key: &SigningKey,
        decrypted_private_key_der: &[u8],
        issuer: String,
    ) -> Result<Self, CpError> {
        let encoding_key = EncodingKey::from_rsa_der(decrypted_private_key_der);

        Ok(Self {
            encoding_key,
            kid: signing_key.kid.clone(),
            issuer,
        })
    }

    /// Sign a JWT for `client`.  The token is valid for `client.token_ttl_seconds`.
    #[cfg(test)]
    pub fn sign(&self, client: &Client) -> Result<SignedToken, CpError> {
        self.sign_until(client, i64::MAX, None)
    }

    /// Sign a JWT for `client` that expires after `client.token_ttl_seconds`, or
    /// at `not_after` if that is earlier.
    pub fn sign_until(
        &self,
        client: &Client,
        not_after: i64,
        act: Option<Actor>,
    ) -> Result<SignedToken, CpError> {
        let now = Utc::now().timestamp();
        let expires_at = not_after.min(now + i64::from(client.token_ttl_seconds));
        let jti = Uuid::new_v4().to_string();

        let claims = Claims {
            sub: client.name.clone(),
            iss: self.issuer.clone(),
            aud: "ferrox".to_string(),
            exp: expires_at,
            iat: now,
            jti: jti.clone(),
            ferrox: FerroxClaim {
                tenant_id: client.name.clone(),
                client_id: client.id.to_string(),
                allowed_models: client.allowed_models.clone(),
                rate_limit: RateLimitClaim {
                    requests_per_minute: client.rpm,
                    burst: client.burst,
                },
                token_budget: client.token_budget,
                budget_period: client.budget_period.clone(),
                budget_anchor: client
                    .token_budget
                    .and(client.budget_anchor_at)
                    .map(|anchor| anchor.timestamp()),
            },
            act,
        };

        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(self.kid.clone());

        let token = encode(&header, &claims, &self.encoding_key)
            .map_err(|e| CpError::JwtSigning(e.to_string()))?;

        Ok(SignedToken {
            token,
            jti,
            expires_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::encrypt::encrypt_private_key;
    use crate::crypto::keys::generate_keypair;
    use aws_lc_rs::rsa::PublicKey;
    use jsonwebtoken::{DecodingKey, Validation, decode};

    /// SPKI DER → PKCS#1 `RSAPublicKey` DER, which `DecodingKey::from_rsa_der`
    /// expects.
    fn pkcs1_public(spki_der: &[u8]) -> Vec<u8> {
        PublicKey::from_der(spki_der)
            .expect("public key ok")
            .as_ref()
            .to_vec()
    }

    fn make_client() -> Client {
        Client {
            id: Uuid::new_v4(),
            name: "test-client".to_string(),
            description: None,
            key_prefix: "pfxtest1".to_string(),
            api_key_hash: "hash".to_string(),
            allowed_models: vec!["gpt-4".to_string(), "claude-3".to_string()],
            rpm: 300,
            burst: 30,
            token_ttl_seconds: 900,
            active: true,
            created_at: Utc::now(),
            revoked_at: None,
            token_budget: None,
            budget_period: None,
            budget_reset_at: None,
            budget_anchor_at: None,
            budget_revoked_at: None,
        }
    }

    fn make_signing_key_and_signer() -> (SigningKey, JwtSigner) {
        let kp = generate_keypair().expect("keygen ok");
        let enc_key = crate::crypto::encrypt::test_key();
        let encrypted_private_key = encrypt_private_key(&kp.private_key_der, &enc_key);

        let signing_key = SigningKey {
            kid: kp.kid.clone(),
            algorithm: "RS256".to_string(),
            private_key: encrypted_private_key,
            public_key: kp.public_key_der.clone(),
            active: true,
            created_at: Utc::now(),
            retired_at: None,
        };

        let signer = JwtSigner::new(
            &signing_key,
            &kp.private_key_der,
            "https://ferrox-cp".to_string(),
        )
        .expect("signer creation ok");

        (signing_key, signer)
    }

    #[test]
    fn sign_produces_verifiable_jwt() {
        let (signing_key, signer) = make_signing_key_and_signer();
        let client = make_client();
        let signed = signer.sign(&client).expect("sign ok");

        assert!(!signed.token.is_empty());
        assert!(!signed.jti.is_empty());
        assert!(signed.expires_at > Utc::now().timestamp());

        // Verify using the public key — mirrors what the gateway does.
        // jsonwebtoken::DecodingKey::from_rsa_der expects PKCS#1 DER.
        let decoding_key = DecodingKey::from_rsa_der(&pkcs1_public(&signing_key.public_key));
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&["ferrox"]);

        let token_data =
            decode::<Claims>(&signed.token, &decoding_key, &validation).expect("jwt must verify");

        assert_eq!(token_data.claims.sub, client.name);
        assert_eq!(token_data.claims.iss, "https://ferrox-cp");
        assert_eq!(token_data.claims.aud, "ferrox");
        assert_eq!(
            token_data.claims.ferrox.allowed_models,
            client.allowed_models
        );
        assert_eq!(
            token_data.claims.ferrox.rate_limit.requests_per_minute,
            client.rpm
        );
        assert_eq!(token_data.claims.ferrox.rate_limit.burst, client.burst);
        assert_eq!(token_data.claims.ferrox.tenant_id, client.name);
        assert_eq!(token_data.claims.ferrox.client_id, client.id.to_string());
    }

    #[test]
    fn the_budget_anchor_is_sent_with_a_budget() {
        let (signing_key, signer) = make_signing_key_and_signer();
        let anchor = Utc::now();
        for (token_budget, want) in [(Some(1000), Some(anchor.timestamp())), (None, None)] {
            let client = Client {
                token_budget,
                budget_anchor_at: Some(anchor),
                ..make_client()
            };
            let signed = signer.sign(&client).expect("sign ok");
            let key = DecodingKey::from_rsa_der(&pkcs1_public(&signing_key.public_key));
            let mut validation = Validation::new(Algorithm::RS256);
            validation.set_audience(&["ferrox"]);
            let token = decode::<Claims>(&signed.token, &key, &validation).expect("valid");
            assert_eq!(token.claims.ferrox.budget_anchor, want);
        }
    }

    #[test]
    fn each_token_has_a_unique_jti() {
        let (_, signer) = make_signing_key_and_signer();
        let client = make_client();
        let t1 = signer.sign(&client).expect("sign ok");
        let t2 = signer.sign(&client).expect("sign ok");
        assert_ne!(t1.jti, t2.jti, "each token must have a unique jti");
    }

    #[test]
    fn token_expiry_matches_client_ttl() {
        let (_, signer) = make_signing_key_and_signer();
        let client = make_client(); // token_ttl_seconds = 900
        let before = Utc::now().timestamp();
        let signed = signer.sign(&client).expect("sign ok");
        let after = Utc::now().timestamp();

        assert!(signed.expires_at >= before + 900);
        assert!(signed.expires_at <= after + 900);
    }

    #[test]
    fn kid_header_matches_signing_key() {
        let (signing_key, signer) = make_signing_key_and_signer();
        let client = make_client();
        let signed = signer.sign(&client).expect("sign ok");

        // Decode header without verification to check kid.
        let header = jsonwebtoken::decode_header(&signed.token).expect("header ok");
        assert_eq!(header.kid.as_deref(), Some(signing_key.kid.as_str()));
    }

    #[test]
    fn token_is_not_valid_with_different_key() {
        let (_, signer) = make_signing_key_and_signer();
        let client = make_client();
        let signed = signer.sign(&client).expect("sign ok");

        // Generate a completely different keypair and try to verify.
        // Convert SPKI DER → PKCS#1 DER for DecodingKey.
        let other_kp = generate_keypair().expect("keygen ok");
        let decoding_key = DecodingKey::from_rsa_der(&pkcs1_public(&other_kp.public_key_der));
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&["ferrox"]);
        let result = decode::<Claims>(&signed.token, &decoding_key, &validation);
        assert!(
            result.is_err(),
            "token must not verify with a different key"
        );
    }

    /// A private key stored by the previous `rsa`-crate implementation (PKCS#1
    /// DER) must still sign, and verify against the JWKS the CP publishes for it.
    #[test]
    fn legacy_stored_key_still_signs_and_verifies_via_jwks() {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        let private = STANDARD
            .decode(include_str!("testdata/legacy_private_pkcs1.der.b64").trim())
            .unwrap();
        let spki = STANDARD
            .decode(include_str!("testdata/legacy_public_spki.der.b64").trim())
            .unwrap();
        let signing_key = SigningKey {
            kid: "legacy".to_string(),
            algorithm: "RS256".to_string(),
            private_key: vec![],
            public_key: spki.clone(),
            active: true,
            created_at: Utc::now(),
            retired_at: None,
        };
        let signer = JwtSigner::new(&signing_key, &private, "https://ferrox-cp".to_string())
            .expect("signer ok");
        let signed = signer
            .sign(&make_client())
            .expect("legacy key must still sign");

        // Verify the way the gateway does: from the published JWK components.
        let jwk = crate::crypto::jwks::public_key_to_jwk("legacy", &spki).unwrap();
        let decoding_key = DecodingKey::from_rsa_components(&jwk.n, &jwk.e).unwrap();
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&["ferrox"]);
        decode::<Claims>(&signed.token, &decoding_key, &validation).expect("jwt must verify");
    }
}
