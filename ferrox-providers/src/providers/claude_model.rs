//! What a Claude model accepts, judged from its model id. Shared by the
//! Anthropic and Bedrock adapters.

/// How a model takes extended thinking.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ThinkingStyle {
    /// `{"type":"adaptive"}` + `output_config.effort` (Claude 4.6+). Manual
    /// budgets are rejected with a 400 on 4.7+.
    Adaptive {
        /// Claude 4.7+: accepts `xhigh`, and defaults `thinking.display` to
        /// `"omitted"`, which would leave nothing to surface as reasoning —
        /// so `"summarized"` is asked for explicitly.
        since_4_7: bool,
    },
    /// `{"type":"enabled","budget_tokens":N}` with `N < max_tokens`
    /// (Claude 3.7 up to 4.5).
    Manual,
}

/// Classify a model id by the thinking style it accepts, or `None` when it
/// takes no derived thinking.
///
/// Understands first-party (`claude-opus-4-7`, `claude-3-7-sonnet-20250219`),
/// Bedrock (`us.anthropic.claude-sonnet-4-6-v1:0`) and Vertex
/// (`claude-opus-4-5@20251101`) ids. The version is the first one- or
/// two-digit number and the one right after it, so a date suffix is never
/// read as a minor version. Families newer than Opus (`fable`, `mythos`) and
/// any Claude 4.7+ are adaptive. Claude before 3.7 has no extended thinking,
/// and non-Claude models behind this adapter (Z.AI GLM, Kimi) or ids that do
/// not parse get `None`: never inventing thinking is the one choice that
/// cannot turn a working request into a 400.
pub(super) fn thinking_style(model_id: &str) -> Option<ThinkingStyle> {
    let lower = model_id.to_ascii_lowercase();
    let (_, rest) = lower.split_once("claude-")?;
    let mut tokens = rest.split(['-', '@', ':', '.']).peekable();
    let mut version: Option<(u32, u32)> = None;
    let mut modern_family = false;
    while let Some(tok) = tokens.next() {
        if tok == "fable" || tok == "mythos" {
            modern_family = true;
        }
        if version.is_none()
            && (1..=2).contains(&tok.len())
            && let Ok(major) = tok.parse::<u32>()
        {
            let minor = tokens
                .peek()
                .filter(|t| (1..=2).contains(&t.len()))
                .and_then(|t| t.parse::<u32>().ok())
                .unwrap_or(0);
            version = Some((major, minor));
        }
    }
    let adaptive = |since_4_7| ThinkingStyle::Adaptive { since_4_7 };
    match version {
        _ if modern_family => Some(adaptive(true)),
        Some(v) if v >= (4, 7) => Some(adaptive(true)),
        Some(v) if v >= (4, 6) => Some(adaptive(false)),
        Some(v) if v >= (3, 7) => Some(ThinkingStyle::Manual),
        _ => None,
    }
}

/// The `temperature` and `top_p` to send to `model_id`, without the values
/// Anthropic answers with a 400:
///
/// - Claude 4.7+ takes neither (only their defaults), thinking or not.
/// - Older Claude takes one of the two. `temperature` wins, unless it is the
///   default of 1 and only `top_p` says anything.
///
/// Non-Claude models and Claude ids that do not parse as 4.7+ keep their
/// `temperature`; non-Claude models keep both.
pub(super) fn accepted_sampling(
    model_id: &str,
    temperature: Option<f32>,
    top_p: Option<f32>,
) -> (Option<f32>, Option<f32>) {
    let accepted = if matches!(
        thinking_style(model_id),
        Some(ThinkingStyle::Adaptive { since_4_7: true })
    ) {
        (None, None)
    } else if temperature.is_some()
        && top_p.is_some()
        && model_id.to_ascii_lowercase().contains("claude")
    {
        if temperature == Some(1.0) {
            (None, top_p)
        } else {
            (temperature, None)
        }
    } else {
        (temperature, top_p)
    };
    if accepted != (temperature, top_p) {
        tracing::debug!(
            model = %model_id,
            dropped_temperature = temperature.is_some() && accepted.0.is_none(),
            dropped_top_p = top_p.is_some() && accepted.1.is_none(),
            "dropped sampling parameters the model rejects"
        );
    }
    accepted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_style_per_model_family() {
        let adaptive_new = Some(ThinkingStyle::Adaptive { since_4_7: true });
        let adaptive_46 = Some(ThinkingStyle::Adaptive { since_4_7: false });
        let manual = Some(ThinkingStyle::Manual);
        let cases = [
            ("claude-opus-4-7", &adaptive_new),
            ("claude-opus-4-8", &adaptive_new),
            ("claude-opus-5", &adaptive_new),
            ("claude-opus-5-5", &adaptive_new),
            ("claude-sonnet-5", &adaptive_new),
            ("claude-fable-5-1", &adaptive_new),
            ("claude-mythos-5-1", &adaptive_new),
            ("us.anthropic.claude-opus-4-7-v1:0", &adaptive_new),
            ("claude-opus-4-6", &adaptive_46),
            ("claude-sonnet-4-6", &adaptive_46),
            ("eu.anthropic.claude-sonnet-4-6", &adaptive_46),
            ("claude-sonnet-4-5", &manual),
            ("claude-haiku-4-5-20251001", &manual),
            ("claude-opus-4-5@20251101", &manual),
            // A date suffix is not a minor version.
            ("claude-opus-4-20250514", &manual),
            ("claude-3-7-sonnet-20250219", &manual),
            // Before 3.7 there is no extended thinking.
            ("claude-3-5-haiku-20241022", &None),
            ("claude-3-haiku-20240307", &None),
            // Non-Claude upstreams and ids that do not parse.
            ("glm-4.6", &None),
            ("glm-5.1", &None),
            ("kimi-k2", &None),
            ("kimi-for-coding", &None),
            ("claude-latest", &None),
        ];
        for (model, want) in cases {
            assert_eq!(&thinking_style(model), want, "{model}");
        }
    }

    #[test]
    fn accepted_sampling_per_model_family() {
        let (t, p) = (Some(0.2), Some(0.9));
        for model in [
            "claude-opus-4-7",
            "claude-sonnet-5-5",
            "claude-fable-5-1",
            "us.anthropic.claude-opus-4-7-v1:0",
        ] {
            for (temperature, top_p) in [(t, None), (None, p), (t, p), (Some(1.0), None)] {
                assert_eq!(
                    accepted_sampling(model, temperature, top_p),
                    (None, None),
                    "{model}"
                );
            }
        }
        for model in [
            "claude-opus-4-6",
            "claude-haiku-4-5",
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
            "claude-latest",
        ] {
            assert_eq!(accepted_sampling(model, t, p), (t, None), "{model}");
            assert_eq!(accepted_sampling(model, t, None), (t, None), "{model}");
            assert_eq!(accepted_sampling(model, None, p), (None, p), "{model}");
            let default = Some(1.0);
            assert_eq!(accepted_sampling(model, default, p), (None, p), "{model}");
            assert_eq!(
                accepted_sampling(model, default, None),
                (default, None),
                "{model}"
            );
        }
        for model in ["glm-4.6", "kimi-k2", "amazon.nova-pro-v1:0"] {
            assert_eq!(accepted_sampling(model, t, p), (t, p), "{model}");
        }
    }
}
