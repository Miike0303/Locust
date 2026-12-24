//! Published standard prices of the first-party APIs, checked on 2026-12-16.
//! A model that is not listed has no price: reporting a guess would save it as
//! a real cost and make a spend limit meaningless. `model_overrides` takes
//! precedence and covers any other model.

/// USD per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TokenPrice {
    input: f64,
    output: f64,
    /// Applies to the whole request once its prompt is longer than this.
    long_prompt: Option<(u32, f64, f64)>,
}

impl TokenPrice {
    const fn flat(input: f64, output: f64) -> Self {
        Self {
            input,
            output,
            long_prompt: None,
        }
    }

    /// OpenAI charges twice the input and 1.5 times the output price for a
    /// request whose prompt is longer than 272,000 tokens.
    const fn long_context(input: f64, output: f64) -> Self {
        Self {
            input,
            output,
            long_prompt: Some((272_000, input * 2.0, output * 1.5)),
        }
    }

    fn rates(&self, prompt_tokens: u32) -> (f64, f64) {
        match self.long_prompt {
            Some((threshold, input, output)) if prompt_tokens > threshold => (input, output),
            _ => (self.input, self.output),
        }
    }

    pub(crate) fn cost(&self, input_tokens: u32, output_tokens: u32) -> f64 {
        let (input, output) = self.rates(input_tokens);
        (f64::from(input_tokens) * input + f64::from(output_tokens) * output) / 1_000_000.0
    }

    /// The plain input price of `tokens` out of a prompt of `prompt_tokens`.
    pub(crate) fn input_cost(&self, prompt_tokens: u32, tokens: u32) -> f64 {
        f64::from(tokens) * self.rates(prompt_tokens).0 / 1_000_000.0
    }

    /// The adapters' rough estimate: 1.3 tokens per character, each way.
    pub(crate) fn estimate(&self, char_count: usize) -> f64 {
        let tokens = char_count as f64 * 1.3;
        (tokens * self.input + tokens * self.output) / 1_000_000.0
    }
}

/// <https://platform.claude.com/docs/en/about-claude/pricing>
pub(crate) fn claude(model: &str) -> Option<TokenPrice> {
    // Dated ids (`claude-haiku-4-5-20251001`) cost the same as the plain one.
    let model = match model.rsplit_once('-') {
        Some((name, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => model,
    };
    Some(match model {
        "claude-fable-5-2" => TokenPrice::flat(8.0, 40.0),
        "claude-fable-5-1" | "claude-fable-5" => TokenPrice::flat(10.0, 50.0),
        "claude-opus-5-5" => TokenPrice::flat(4.0, 20.0),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6"
        | "claude-opus-4-5" => TokenPrice::flat(5.0, 25.0),
        "claude-sonnet-5-5" | "claude-sonnet-5" => TokenPrice::flat(2.0, 10.0),
        "claude-sonnet-4-6" => TokenPrice::flat(3.0, 15.0),
        "claude-haiku-5-5" => TokenPrice {
            input: 0.1,
            output: 0.5,
            long_prompt: Some((100_000, 0.5, 2.5)),
        },
        "claude-haiku-4-5" => TokenPrice::flat(1.0, 5.0),
        _ => return None,
    })
}

/// <https://developers.openai.com/api/docs/pricing>, standard tier.
pub(crate) fn openai(model: &str) -> Option<TokenPrice> {
    // Dated ids (`gpt-4o-2024-08-06`) cost the same as the plain one.
    let model = match model
        .len()
        .checked_sub(11)
        .map(|at| model.split_at_checked(at))
    {
        Some(Some((name, date))) if is_date_suffix(date) && date != "-2024-05-13" => name,
        _ => model,
    };
    Some(match model {
        "gpt-4o-mini" => TokenPrice::flat(0.15, 0.6),
        "gpt-4o" => TokenPrice::flat(2.5, 10.0),
        "gpt-4.1" => TokenPrice::flat(2.0, 8.0),
        "gpt-4.1-mini" => TokenPrice::flat(0.4, 1.6),
        "gpt-5.1" => TokenPrice::flat(1.25, 10.0),
        "gpt-5.2" => TokenPrice::flat(1.75, 14.0),
        "gpt-5.4" => TokenPrice::long_context(2.5, 15.0),
        "gpt-5.4-mini" => TokenPrice::flat(0.75, 4.5),
        "gpt-5.4-nano" => TokenPrice::flat(0.2, 1.25),
        "gpt-5.5" | "gpt-5.6-sol" => TokenPrice::long_context(5.0, 30.0),
        "gpt-5.6-terra" => TokenPrice::long_context(2.0, 12.0),
        "gpt-5.6-luna" => TokenPrice::long_context(0.2, 1.2),
        "gpt-6-sol" | "gpt-6.1-sol" | "gpt-6.2-sol" => TokenPrice::long_context(2.0, 10.0),
        "gpt-6.1-terra" => TokenPrice::long_context(1.0, 5.0),
        "gpt-6-luna" => TokenPrice::long_context(0.1, 0.5),
        "gpt-6-astra" => TokenPrice::long_context(10.0, 50.0),
        "gpt-6.2-astra" | "gpt-6.3-astra" => TokenPrice::long_context(8.0, 40.0),
        _ => return None,
    })
}

/// `-YYYY-MM-DD`
fn is_date_suffix(text: &str) -> bool {
    text.bytes().enumerate().all(|(at, byte)| match at {
        0 | 5 | 8 => byte == b'-',
        _ => byte.is_ascii_digit(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similar_model_names_never_share_a_price() {
        assert_ne!(claude("claude-opus-5"), claude("claude-opus-5-5"));
        assert_eq!(
            claude("claude-haiku-4-5-20251001"),
            claude("claude-haiku-4-5")
        );
        for unlisted in ["claude-opus-5-5-preview", "claude-haiku-4-5-2025", "claude"] {
            assert_eq!(claude(unlisted), None, "{unlisted}");
        }
    }

    #[test]
    fn only_a_full_date_is_removed_from_an_openai_id() {
        assert_eq!(openai("gpt-4o-2024-11-20"), openai("gpt-4o"));
        assert_ne!(openai("gpt-4o-mini"), openai("gpt-4o"));
        // The first snapshot had a higher price and no current page lists it.
        assert_eq!(openai("gpt-4o-2024-05-13"), None);
        for unlisted in [
            "gpt-4o-11-20",
            "gpt-4o-2024-11-2x",
            "-2024-11-20",
            "ñandú-mini",
        ] {
            assert_eq!(openai(unlisted), None, "{unlisted}");
        }
    }

    #[test]
    fn a_long_prompt_reprices_the_whole_request() {
        let haiku = claude("claude-haiku-5-5").unwrap();
        assert!((haiku.cost(100_000, 1_000) - 0.0105).abs() < 1e-12);
        assert!((haiku.cost(100_001, 1_000) - 0.0525005).abs() < 1e-12);
    }
}
