//! What a token of an issuer with a policy may do. The policy sets the limits,
//! and the token's claims can only lower them.

use uuid::Uuid;

use crate::config::{BudgetPeriodName, IssuerPolicyConfig, RateLimitConfig};

impl IssuerPolicyConfig {
    /// The models that both the claim and the policy allow.
    pub fn allowed_models(&self, claim: Option<Vec<String>>) -> Vec<String> {
        let all = |models: &[String]| models.iter().any(|m| m == "*");
        match claim {
            Some(claim) if !all(&claim) => {
                let mut models = claim;
                if !all(&self.allowed_models) {
                    models.retain(|m| self.allowed_models.contains(m));
                }
                models
            }
            _ => self.allowed_models.clone(),
        }
    }

    pub fn rate_limit(&self, claim: Option<RateLimitConfig>) -> RateLimitConfig {
        let default = &self.default_rate_limit;
        let Some(claim) = claim else {
            return default.clone();
        };
        let max = self.max_rate_limit.as_ref().unwrap_or(default);
        RateLimitConfig {
            requests_per_minute: claim.requests_per_minute.min(max.requests_per_minute),
            burst: claim.burst.min(max.burst),
        }
    }

    /// `None` if the policy has no budget. There is no period then that a claim
    /// could apply to.
    pub fn token_budget(&self, claim: Option<i64>) -> Option<(i64, BudgetPeriodName)> {
        let default = self.default_token_budget?;
        let max = self.max_token_budget.unwrap_or(default);
        let budget = claim.map_or(default, |claim| claim.min(max));
        Some((budget, self.budget_period?))
    }
}

/// The key for the rate limit and budget of an issuer's subject. No other issuer
/// has the same one, whatever its subjects are called, and neither does a
/// virtual key or a control plane client. It is a hash, since the subject comes
/// from the token and can be long.
pub fn subject_key(issuer: &str, subject: &str) -> String {
    // The length keeps the end of the issuer apart from the start of the subject.
    let name = format!("{}:{issuer}{subject}", issuer.len());
    format!(
        "issuer:{}",
        Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn limit(requests_per_minute: u32, burst: u32) -> RateLimitConfig {
        RateLimitConfig {
            requests_per_minute,
            burst,
        }
    }

    fn policy() -> IssuerPolicyConfig {
        IssuerPolicyConfig {
            allowed_models: models(&["fast", "smart"]),
            default_rate_limit: limit(60, 10),
            max_rate_limit: Some(limit(600, 60)),
            default_token_budget: Some(1000),
            max_token_budget: Some(5000),
            budget_period: Some(BudgetPeriodName::Daily),
        }
    }

    #[test]
    fn models_of_the_claim_and_the_policy() {
        for (policy_models, claim, expected) in [
            (&["fast", "smart"][..], None, &["fast", "smart"][..]),
            (&["fast", "smart"], Some(&["smart"][..]), &["smart"]),
            (&["fast", "smart"], Some(&["smart", "other"]), &["smart"]),
            (&["fast", "smart"], Some(&["other"]), &[]),
            (&["fast", "smart"], Some(&[]), &[]),
            (&["fast", "smart"], Some(&["*"]), &["fast", "smart"]),
            (&["fast"], Some(&["other", "*"]), &["fast"]),
            (&["*"], None, &["*"]),
            (&["*"], Some(&["other"]), &["other"]),
            (&["*"], Some(&["*"]), &["*"]),
            (&["*"], Some(&[]), &[]),
        ] {
            let policy = IssuerPolicyConfig {
                allowed_models: models(policy_models),
                ..policy()
            };
            assert_eq!(
                policy.allowed_models(claim.map(models)),
                models(expected),
                "{policy_models:?} {claim:?}"
            );
        }
    }

    #[test]
    fn rate_limit_of_the_claim_and_the_policy() {
        for (max, claim, expected) in [
            (Some((600, 60)), None, (60, 10)),
            (Some((600, 60)), Some((30, 5)), (30, 5)),
            (Some((600, 60)), Some((300, 30)), (300, 30)),
            (Some((600, 60)), Some((600, 60)), (600, 60)),
            (Some((600, 60)), Some((601, 61)), (600, 60)),
            // Each on its own.
            (Some((600, 60)), Some((30, 100)), (30, 60)),
            (Some((600, 60)), Some((900, 5)), (600, 5)),
            (Some((600, 60)), Some((0, 0)), (0, 0)),
            // The default is also the maximum if there is none.
            (None, None, (60, 10)),
            (None, Some((61, 11)), (60, 10)),
            (None, Some((30, 5)), (30, 5)),
        ] {
            let policy = IssuerPolicyConfig {
                max_rate_limit: max.map(|(rpm, burst)| limit(rpm, burst)),
                ..policy()
            };
            let result = policy.rate_limit(claim.map(|(rpm, burst)| limit(rpm, burst)));
            assert_eq!(
                (result.requests_per_minute, result.burst),
                expected,
                "{max:?} {claim:?}"
            );
        }
    }

    #[test]
    fn budget_of_the_claim_and_the_policy() {
        for (max, claim, expected) in [
            (Some(5000), None, 1000),
            (Some(5000), Some(10), 10),
            (Some(5000), Some(5000), 5000),
            (Some(5000), Some(5001), 5000),
            (Some(5000), Some(0), 0),
            (Some(5000), Some(-1), -1),
            (None, None, 1000),
            (None, Some(1001), 1000),
        ] {
            let policy = IssuerPolicyConfig {
                max_token_budget: max,
                ..policy()
            };
            assert_eq!(
                policy.token_budget(claim),
                Some((expected, BudgetPeriodName::Daily)),
                "{max:?} {claim:?}"
            );
        }

        let without_budget = IssuerPolicyConfig {
            default_token_budget: None,
            max_token_budget: None,
            budget_period: None,
            ..policy()
        };
        assert_eq!(without_budget.token_budget(None), None);
        assert_eq!(without_budget.token_budget(Some(10)), None);
    }

    #[test]
    fn subject_keys_do_not_collide() {
        let key = subject_key("https://a.example.com", "app");
        assert_eq!(key, subject_key("https://a.example.com", "app"));
        assert_ne!(key, subject_key("https://b.example.com", "app"));
        assert_ne!(key, subject_key("https://a.example.com", "app2"));
        // The same text, split elsewhere.
        assert_ne!(key, subject_key("https://a.example.comapp", ""));
    }
}
