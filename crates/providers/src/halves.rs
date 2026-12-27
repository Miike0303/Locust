//! A model that refuses one line, or joins two, spoils its whole answer. The
//! batch is asked again in halves, so that the other lines get a translation.

use locust_core::error::LocustError;
use locust_core::models::{TranslationRequest, TranslationResult};
use locust_core::translation::{rate_limiter_for, TranslationProvider};

use crate::antigravity::same_error;
use crate::openai::{CUT_OFF, DECLINED};

/// The model answered, but not with one translation for each text.
fn is_bad_answer(error: &LocustError) -> bool {
    let LocustError::ProviderError(message) = error else {
        return false;
    };
    message == DECLINED
        || message == CUT_OFF
        || message.starts_with("could not parse JSON array from response")
        || message.starts_with("translation count mismatch")
        || is_too_long(message)
}

/// LM Studio, llama.cpp and OpenAI refuse a batch that is larger than the model's context.
fn is_too_long(message: &str) -> bool {
    message.contains("returned status 400")
        && ["context length", "context size", "context_length"]
            .iter()
            .any(|text| message.contains(text))
}

/// Add what `spent` cost to `usage`.
fn add_usage(usage: &mut TranslationResult, spent: &TranslationResult) {
    let tokens = |a: Option<u32>, b: Option<u32>| Some(a?.saturating_add(b?));
    usage.tokens_used = tokens(usage.tokens_used, spent.tokens_used);
    usage.input_tokens = tokens(usage.input_tokens, spent.input_tokens);
    usage.output_tokens = tokens(usage.output_tokens, spent.output_tokens);
    usage.cost_usd = usage.cost_usd.zip(spent.cost_usd).map(|(a, b)| a + b);
}

fn usage_of(provider: &str, cost_usd: Option<f64>) -> TranslationResult {
    let tokens = cost_usd.map(|_| 0);
    TranslationResult {
        entry_id: String::new(),
        translation: String::new(),
        detected_source_lang: None,
        provider: provider.into(),
        tokens_used: tokens,
        input_tokens: tokens,
        output_tokens: tokens,
        cost_usd,
    }
}

/// [`TranslationProvider::translate_partial`] for a provider that sends each
/// batch in one request. The next result or error carries the price of the bad
/// answers before it.
pub(crate) async fn in_halves(
    provider: &dyn TranslationProvider,
    requests: &[TranslationRequest],
    successes: &mut Vec<TranslationResult>,
) -> Option<Vec<(String, LocustError)>> {
    if requests.len() < 2 {
        return None;
    }
    // Down to one line, and three more: then the model refuses all of it.
    let patience = requests.len().ilog2() + 4;
    let mut bad_answers = 0;
    let mut spent: Option<TranslationResult> = None;
    let earlier = successes.len();
    // A model without a price of its own gets one from the tokens.
    let priced = |usage: Option<&TranslationResult>| {
        let tokens = usage.and_then(|usage| usage.input_tokens.zip(usage.output_tokens));
        tokens.is_some() || provider.is_free()
    };
    let mut all_priced = true;
    let mut failures: Vec<(String, LocustError)> = Vec::new();
    let mut parts = vec![requests];
    let mut first = true;
    while let Some(part) = parts.pop() {
        // The caller already waited for the first request.
        if !std::mem::take(&mut first) {
            rate_limiter_for(provider.id()).acquire().await;
        }
        let error = match provider.translate(part).await {
            Ok(mut results) => {
                bad_answers = 0;
                all_priced &= priced(results.first());
                if let (Some(result), Some(spent)) = (results.first_mut(), spent.take()) {
                    add_usage(result, &spent);
                }
                successes.extend(results);
                continue;
            }
            Err(error) => error,
        };
        all_priced &= priced(error.usage());
        let nothing = || usage_of(provider.id(), Some(0.0));
        let mut usage = error.usage().cloned().unwrap_or_else(nothing);
        if let Some(spent) = spent.take() {
            add_usage(&mut usage, &spent);
        }
        let error = error.without_usage();
        let bad = is_bad_answer(&error);
        bad_answers += u32::from(bad);
        let stop = !bad || bad_answers >= patience;
        if !stop && part.len() > 1 {
            let (left, right) = part.split_at(part.len() / 2);
            parts.extend([right, left]);
            spent = Some(usage);
            continue;
        }
        let mut lost = part.to_vec();
        if stop {
            lost.extend(parts.drain(..).rev().flatten().cloned());
        }
        tracing::warn!("{} rows without a translation: {error}", lost.len());
        for request in lost {
            // The others are no more calls, and have no price of their own.
            let usage = std::mem::replace(&mut usage, nothing());
            failures.push((request.entry_id, same_error(&error).with_usage(usage)));
        }
    }
    if !all_priced {
        // One unknown price hides among known ones, and a cost limit would not see it:
        // it counts as unknown alone in an error, or in all the results.
        if let Some(usage) = failures.last_mut().and_then(|(_, error)| error.usage_mut()) {
            *usage = usage_of(provider.id(), None);
        } else {
            for result in &mut successes[earlier..] {
                result.tokens_used = None;
                result.input_tokens = None;
                result.output_tokens = None;
                result.cost_usd = None;
            }
        }
    }
    Some(failures)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use locust_core::error::Result;

    const WRONG_KEY: &str = "OpenAI returned status 401 Unauthorized: network key 500";

    /// Refuses every batch with a "bad" text; each call costs 10 tokens and 0.1 USD.
    struct Picky {
        calls: Mutex<Vec<usize>>,
        error: &'static str,
    }

    fn receipt(id: &str, cost: Option<f64>) -> TranslationResult {
        TranslationResult {
            entry_id: id.into(),
            translation: "x".into(),
            detected_source_lang: None,
            provider: "picky".into(),
            tokens_used: cost.map(|_| 10),
            input_tokens: cost.map(|_| 6),
            output_tokens: cost.map(|_| 4),
            cost_usd: cost,
        }
    }

    fn request(id: &str, source: &str) -> TranslationRequest {
        TranslationRequest {
            entry_id: id.into(),
            source: source.into(),
            source_lang: "ja".into(),
            target_lang: "es".into(),
            context: None,
            glossary_hint: None,
        }
    }

    #[async_trait::async_trait]
    impl TranslationProvider for Picky {
        fn id(&self) -> &str {
            "mock"
        }
        fn name(&self) -> &str {
            "Picky"
        }
        fn is_free(&self) -> bool {
            false
        }
        fn requires_api_key(&self) -> bool {
            false
        }
        fn supports_token_pricing(&self) -> bool {
            true
        }
        async fn translate(
            &self,
            requests: &[TranslationRequest],
        ) -> Result<Vec<TranslationResult>> {
            self.calls.lock().unwrap().push(requests.len());
            if self.error == "no price" && requests.len() == 4 {
                return Err(LocustError::ProviderError(CUT_OFF.into()));
            }
            if self.error == WRONG_KEY {
                return Err(LocustError::ProviderError(WRONG_KEY.into()));
            }
            if requests.iter().any(|request| request.source == "bad") {
                let error = match self.error {
                    "no price" => CUT_OFF,
                    error => error,
                };
                let error = LocustError::ProviderError(error.into());
                return Err(error.with_usage(receipt("", Some(0.1))));
            }
            let ids = requests.iter().map(|request| &request.entry_id);
            Ok(ids
                .enumerate()
                .map(|(i, id)| receipt(id, (i == 0).then_some(0.1)))
                .collect())
        }
        async fn translate_partial(
            &self,
            requests: &[TranslationRequest],
            successes: &mut Vec<TranslationResult>,
        ) -> Option<Vec<(String, LocustError)>> {
            in_halves(self, requests, successes).await
        }
        async fn estimate_cost(&self, _: usize, _: &str) -> Option<f64> {
            None
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    type Outcome = (
        Vec<usize>,
        Vec<TranslationResult>,
        Vec<(String, LocustError)>,
    );

    async fn run(rows: usize, bad: &[usize], error: &'static str) -> Outcome {
        let provider = Picky {
            calls: Mutex::default(),
            error,
        };
        let requests: Vec<_> = (0..rows)
            .map(|i| {
                let source = if bad.contains(&i) { "bad" } else { "good" };
                request(&i.to_string(), source)
            })
            .collect();
        let mut done = Vec::new();
        let failed = in_halves(&provider, &requests, &mut done).await.unwrap();
        // Everything that the calls cost is reported, once.
        let calls = provider.calls.into_inner().unwrap();
        let reported = done
            .iter()
            .chain(failed.iter().filter_map(|(_, error)| error.usage()));
        let (tokens, cost) = reported.fold((0, 0.0), |(tokens, cost), usage| {
            (
                tokens + usage.tokens_used.unwrap_or(0),
                cost + usage.cost_usd.unwrap_or(0.0),
            )
        });
        assert_eq!(tokens as usize, calls.len() * 10);
        assert!((cost - calls.len() as f64 * 0.1).abs() < 1e-9);
        assert_eq!(done.len() + failed.len(), rows);
        (calls, done, failed)
    }

    #[tokio::test]
    async fn one_refused_line_does_not_stop_the_others() {
        for error in [
            DECLINED,
            CUT_OFF,
            "translation count mismatch: sent 40 strings, got 39 back",
            "could not parse JSON array from response: Sorry",
            "LM Studio (local LLM) returned status 400 Bad Request: {\"error\":\"the model is loaded with context length of only 4096 tokens\"}",
            "Custom endpoint returned status 400 Bad Request: the request exceeds the available context size",
        ] {
            for bad in [0, 16, 39] {
                let (calls, done, failed) = run(40, &[bad], error).await;
                assert_eq!(done.len(), 39, "{error}");
                assert_eq!(failed[0].0, bad.to_string());
                assert!(calls.len() <= 13, "{calls:?}");
            }
        }
        let (calls, done, _) = run(40, &[], DECLINED).await;
        assert_eq!((calls, done.len()), (vec![40], 40));
        let (_, done, _) = run(40, &[3, 4, 5, 30], DECLINED).await;
        assert_eq!(done.len(), 36);
    }

    #[tokio::test]
    async fn a_batch_that_is_refused_as_a_whole_is_not_asked_line_by_line() {
        let all: Vec<_> = (0..40).collect();
        let (calls, done, failed) = run(40, &all, DECLINED).await;
        assert!(done.is_empty());
        assert_eq!(calls.len(), 9, "{calls:?}");
        for (_, error) in &failed {
            assert!(error.to_string().contains(DECLINED));
        }
    }

    /// The manager takes a batch with one known price for a known batch.
    #[tokio::test]
    async fn an_answer_without_a_price_is_not_hidden_by_the_others() {
        for bad in [None, Some("b")] {
            let provider = Picky {
                calls: Mutex::default(),
                error: "no price",
            };
            // The whole batch is refused, and then `b` or none.
            let requests = ["a", "b", "c", "d"].map(|id| {
                let source = if Some(id) == bad { "bad" } else { "good" };
                request(id, source)
            });
            let mut done = vec![receipt("earlier", Some(0.5))];
            let failed = in_halves(&provider, &requests, &mut done).await.unwrap();
            assert_eq!(done[0].cost_usd, Some(0.5));
            let prices: Vec<_> = done[1..].iter().filter_map(|row| row.cost_usd).collect();
            let Some(id) = bad else {
                assert_eq!((done.len(), failed.len()), (5, 0));
                assert!(prices.is_empty());
                assert!(done[1..].iter().all(|row| row.input_tokens.is_none()));
                continue;
            };
            assert_eq!((done.len(), failed.len()), (4, 1));
            assert_eq!(failed[0].0, id);
            assert!(!prices.is_empty());
            let usage = failed[0].1.usage().unwrap();
            assert_eq!((usage.cost_usd, usage.input_tokens), (None, None));
        }
    }

    #[tokio::test]
    async fn other_errors_are_not_asked_again_here() {
        let error = "LM Studio (local LLM) returned status 400 Bad Request: no model is loaded";
        assert_eq!(run(40, &[7], error).await.0, [40]);
        let error = "OpenAI returned status 429 Too Many Requests: retry after 20 s: slow down";
        let (calls, _, failed) = run(40, &[7], error).await;
        assert_eq!(calls, [40]);
        for (_, error) in &failed {
            // The first knows the price; the others are not another unpriced call.
            assert!(error.usage().is_some());
            assert!(locust_core::translation::is_retryable(error));
        }
    }

    #[tokio::test]
    async fn the_providers_that_send_one_request_use_it() {
        use crate::{claude::ClaudeProvider, ollama::OllamaProvider, openai::OpenAiProvider};
        let server = httpmock::MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST);
            then.status(200).json_body(serde_json::json!({
                "choices": [{"message": {"content": "[]"}}],
                "content": [{"type": "text", "text": "[]"}],
                "message": {"role": "assistant", "content": "[]"}
            }));
        });
        let url = Some(server.base_url());
        let providers: [Box<dyn TranslationProvider>; 3] = [
            Box::new(OpenAiProvider::new("key".into(), None, url.clone())),
            Box::new(ClaudeProvider::new("key".into(), None, url.clone())),
            Box::new(OllamaProvider::new(url, None)),
        ];
        let requests = ["a", "b"].map(|id| request(id, "good"));
        for (i, provider) in providers.iter().enumerate() {
            let failed = provider.translate_partial(&requests, &mut Vec::new()).await;
            assert_eq!(failed.unwrap().len(), 2, "{}", provider.id());
            // The batch, and then each line.
            assert_eq!(mock.hits(), (i + 1) * 3, "{}", provider.id());
        }
    }

    #[tokio::test]
    async fn an_error_without_a_price_keeps_its_text() {
        let provider = Picky {
            calls: Mutex::default(),
            error: WRONG_KEY,
        };
        let requests = ["a", "b"].map(|id| request(id, "good"));
        let failed = in_halves(&provider, &requests, &mut Vec::new()).await;
        let failed = failed.unwrap();
        assert_eq!(failed.len(), 2);
        for (_, error) in &failed {
            assert_eq!(error.to_string(), format!("provider error: {WRONG_KEY}"));
            assert!(!locust_core::translation::is_retryable(error));
        }
        assert_eq!(failed[1].1.usage().unwrap().cost_usd, None);
    }

    #[tokio::test]
    async fn a_model_policy_keeps_partial_results_with_its_own_price() {
        let provider = Arc::new(Picky {
            calls: Mutex::default(),
            error: DECLINED,
        });
        let requests = [request("a", "good"), request("b", "bad")];
        let provider = crate::model_policy::with_prices(provider, 1_000_000.0, 2_000_000.0);
        // From another part of the same run.
        let mut done = vec![receipt("earlier", Some(0.5))];
        let failed = provider.translate_partial(&requests, &mut done).await;
        let failed = failed.expect("the policy hides the partial results");
        assert_eq!(done[0].cost_usd, Some(0.5));
        // Two calls of 6 tokens in and 4 out, and then one more.
        assert_eq!(done[1].cost_usd, Some(28.0));
        assert_eq!(failed[0].1.usage().unwrap().cost_usd, Some(14.0));
    }
}
