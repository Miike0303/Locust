use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use locust_core::error::{LocustError, Result};
use locust_core::models::{TranslationRequest, TranslationResult};
use locust_core::translation::TranslationProvider;

use crate::token_prices;

pub struct ClaudeProvider {
    api_key: String,
    model: String,
    base_url: String,
    client: reqwest::Client,
}

impl ClaudeProvider {
    pub fn new(api_key: String, model: Option<String>, base_url: Option<String>) -> Self {
        Self {
            api_key,
            model: model.unwrap_or_else(|| "claude-haiku-4-5-20251001".to_string()),
            base_url: base_url.unwrap_or_else(|| "https://api.anthropic.com".to_string()),
            client: reqwest::Client::new(),
        }
    }
}

use crate::openai::{build_batch_prompt, parse_json_array};

/// Room for a full batch in any language, plus the thinking that newer models
/// add and count here. It also bounds what one call can overshoot a spend limit.
const MAX_TOKENS: u32 = 16_000;

#[derive(Serialize)]
struct ClaudeRequest {
    model: String,
    max_tokens: u32,
    system: String,
    messages: Vec<ClaudeMessage>,
}

#[derive(Serialize)]
struct ClaudeMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ClaudeResponse {
    content: Vec<ClaudeContent>,
    stop_reason: Option<String>,
    usage: Option<ClaudeUsage>,
}

/// Only text blocks carry `text`; a thinking block can come first.
#[derive(Deserialize)]
struct ClaudeContent {
    text: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    input_tokens: u32,
    output_tokens: u32,
}

#[async_trait]
impl TranslationProvider for ClaudeProvider {
    fn id(&self) -> &str {
        "claude"
    }

    fn name(&self) -> &str {
        "Claude (Anthropic)"
    }

    fn is_free(&self) -> bool {
        false
    }

    fn requires_api_key(&self) -> bool {
        true
    }

    fn effective_model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn supports_token_pricing(&self) -> bool {
        true
    }

    async fn translate(&self, requests: &[TranslationRequest]) -> Result<Vec<TranslationResult>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let (system_prompt, user_content) = build_batch_prompt(requests)?;

        let body = ClaudeRequest {
            model: self.model.clone(),
            max_tokens: MAX_TOKENS,
            system: system_prompt,
            messages: vec![ClaudeMessage {
                role: "user".to_string(),
                content: user_content,
            }],
        };

        let resp = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                LocustError::ProviderError(format!(
                    "Claude connection failed: {}",
                    crate::error_sanitizer::sanitize_provider_error(
                        &e.to_string(),
                        &[&self.api_key]
                    )
                ))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = crate::error_sanitizer::sanitize_provider_error(
                &resp.text().await.unwrap_or_default(),
                &[&self.api_key],
            );
            return Err(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!("Claude returned status {}: {}", status, body_text),
                    &[&self.api_key],
                ),
            ));
        }

        let claude_resp: ClaudeResponse = resp.json().await.map_err(|e| {
            LocustError::ProviderError(crate::error_sanitizer::sanitize_provider_error(
                &format!("Claude malformed response: {}", e),
                &[&self.api_key],
            ))
        })?;

        let usage = claude_resp.usage.as_ref();
        let tokens_used = usage.map(|u| u.input_tokens + u.output_tokens);
        let input_tokens = usage.map(|u| u.input_tokens);
        let output_tokens = usage.map(|u| u.output_tokens);
        let cost_usd = usage
            .zip(token_prices::claude(&self.model))
            .map(|(u, price)| price.cost(u.input_tokens, u.output_tokens));

        let rejected_usage = usage.map(|_| TranslationResult {
            entry_id: String::new(),
            translation: String::new(),
            detected_source_lang: None,
            provider: "claude".to_string(),
            tokens_used,
            input_tokens,
            output_tokens,
            cost_usd,
        });
        let rejection = |error: LocustError| match &rejected_usage {
            Some(usage) => error.with_usage(usage.clone()),
            None => error,
        };

        let content: String = claude_resp
            .content
            .iter()
            .filter_map(|block| block.text.as_deref())
            .collect();
        let parsed = parse_json_array(&content);

        // Name the cause when the answer is unusable, not the broken JSON.
        let cause = match claude_resp.stop_reason.as_deref() {
            Some("refusal") => Some("Claude declined to translate this batch"),
            Some("max_tokens") => {
                Some("Claude's answer was too long and was cut off; use a smaller batch size")
            }
            _ => None,
        };
        let complete = parsed
            .as_ref()
            .is_ok_and(|translations| translations.len() == requests.len());
        if let Some(cause) = cause.filter(|_| !complete) {
            return Err(rejection(LocustError::ProviderError(cause.into())));
        }

        let translations = parsed.map_err(|error| {
            rejection(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(&error, &[&self.api_key]),
            ))
        })?;

        // A count mismatch would silently shift every translation onto the
        // wrong entry via zip; discard the whole batch instead.
        if translations.len() != requests.len() {
            return Err(rejection(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!(
                        "translation count mismatch: sent {} strings, got {} back",
                        requests.len(),
                        translations.len()
                    ),
                    &[&self.api_key],
                ),
            )));
        }

        // Usage is batch-level; attach it to the first result only so that
        // summing across results yields the true totals.
        Ok(requests
            .iter()
            .zip(translations.iter())
            .enumerate()
            .map(|(i, (req, trans))| TranslationResult {
                entry_id: req.entry_id.clone(),
                translation: trans.clone(),
                detected_source_lang: None,
                provider: "claude".to_string(),
                tokens_used: if i == 0 { tokens_used } else { None },
                input_tokens: if i == 0 { input_tokens } else { None },
                output_tokens: if i == 0 { output_tokens } else { None },
                cost_usd: if i == 0 { cost_usd } else { None },
            })
            .collect())
    }

    async fn estimate_cost(&self, char_count: usize, _target_lang: &str) -> Option<f64> {
        token_prices::claude(&self.model).map(|price| price.estimate(char_count))
    }

    async fn health_check(&self) -> Result<()> {
        let body = ClaudeRequest {
            model: self.model.clone(),
            max_tokens: 1,
            system: String::new(),
            messages: vec![ClaudeMessage {
                role: "user".to_string(),
                content: "ping".to_string(),
            }],
        };

        let resp = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                LocustError::ProviderError(format!(
                    "Claude health check failed: {}",
                    crate::error_sanitizer::sanitize_provider_error(
                        &e.to_string(),
                        &[&self.api_key]
                    )
                ))
            })?;

        if !resp.status().is_success() {
            return Err(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!("Claude health check returned status {}", resp.status()),
                    &[&self.api_key],
                ),
            ));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    fn make_provider(server: &MockServer) -> ClaudeProvider {
        ClaudeProvider::new("test-key".to_string(), None, Some(server.base_url()))
    }

    #[tokio::test]
    async fn test_claude_translate_success() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/messages");
            then.status(200).json_body(serde_json::json!({
                "content": [{"text": "[\"Hola\",\"Mundo\"]"}],
                "usage": {"input_tokens": 40, "output_tokens": 10}
            }));
        });

        let provider = make_provider(&server);
        let requests = vec![
            TranslationRequest {
                entry_id: "e1".to_string(),
                source: "Hello".to_string(),
                source_lang: "en".to_string(),
                target_lang: "es".to_string(),
                context: None,
                glossary_hint: None,
            },
            TranslationRequest {
                entry_id: "e2".to_string(),
                source: "World".to_string(),
                source_lang: "en".to_string(),
                target_lang: "es".to_string(),
                context: None,
                glossary_hint: None,
            },
        ];

        let results = provider.translate(&requests).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].translation, "Hola");
        assert_eq!(results[1].translation, "Mundo");
        assert_eq!(results[0].provider, "claude");
        assert_eq!(results[0].tokens_used, Some(50));
    }

    #[tokio::test]
    async fn test_claude_correct_headers() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .header("x-api-key", "test-key")
                .header("anthropic-version", "2023-06-01");
            then.status(200).json_body(serde_json::json!({
                "content": [{"text": "[\"Hola\"]"}],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }));
        });

        let provider = make_provider(&server);
        let requests = vec![TranslationRequest {
            entry_id: "e1".to_string(),
            source: "Hello".to_string(),
            source_lang: "en".to_string(),
            target_lang: "es".to_string(),
            context: None,
            glossary_hint: None,
        }];

        provider.translate(&requests).await.unwrap();
        mock.assert();
    }

    #[tokio::test]
    async fn test_claude_health_check_ok() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/messages");
            then.status(200).json_body(serde_json::json!({
                "content": [{"text": "pong"}],
                "usage": {"input_tokens": 1, "output_tokens": 1}
            }));
        });

        let provider = make_provider(&server);
        assert!(provider.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn test_claude_cost_estimate() {
        let provider = ClaudeProvider::new("key".to_string(), None, None);
        let cost = provider.estimate_cost(1000, "en").await;
        assert!(cost.is_some());
        let c = cost.unwrap();
        // The default Haiku 4.5: 1300 tokens each way at 1 and 5 USD per million.
        let expected = (1300.0 * 1.0 + 1300.0 * 5.0) / 1_000_000.0;
        assert!(
            (c - expected).abs() < 1e-12,
            "cost={c}, expected={expected}"
        );
    }

    fn one_request() -> TranslationRequest {
        TranslationRequest {
            entry_id: "one".into(),
            source: "Hello".into(),
            source_lang: "en".into(),
            target_lang: "es".into(),
            context: None,
            glossary_hint: None,
        }
    }

    async fn answer(
        model: Option<&str>,
        body: serde_json::Value,
    ) -> Result<Vec<TranslationResult>> {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/messages");
            then.status(200).json_body(body);
        });
        ClaudeProvider::new(
            "key".into(),
            model.map(str::to_string),
            Some(server.base_url()),
        )
        .translate(&[one_request()])
        .await
    }

    #[tokio::test]
    async fn each_model_is_charged_at_its_own_price() {
        // 1,000 input and 2,000 output tokens, in USD.
        for (model, expected) in [
            (None, Some(0.011)),
            (Some("claude-haiku-4-5"), Some(0.011)),
            (Some("claude-sonnet-4-6"), Some(0.033)),
            (Some("claude-opus-4-6"), Some(0.055)),
            (Some("claude-opus-5-5"), Some(0.044)),
            (Some("claude-opus-5"), Some(0.055)),
            // A wrong price would be saved as a real cost; none is reported.
            (Some("claude-unknown-9"), None),
        ] {
            let results = answer(
                model,
                serde_json::json!({
                    "content": [{"type": "text", "text": "[\"Hola\"]"}],
                    "usage": {"input_tokens": 1000, "output_tokens": 2000}
                }),
            )
            .await
            .unwrap();
            assert_eq!(results[0].tokens_used, Some(3000), "{model:?}");
            match (results[0].cost_usd, expected) {
                (Some(cost), Some(expected)) => {
                    assert!((cost - expected).abs() < 1e-12, "{model:?}: {cost}")
                }
                (cost, expected) => assert_eq!(cost, expected, "{model:?}"),
            }
            let provider = ClaudeProvider::new("key".into(), model.map(str::to_string), None);
            assert_eq!(
                provider.estimate_cost(1000, "es").await.is_some(),
                expected.is_some(),
                "{model:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_answer_is_read_from_the_text_after_a_thinking_block() {
        let results = answer(
            Some("claude-opus-5-5"),
            serde_json::json!({
                "content": [
                    {"type": "thinking", "thinking": "", "signature": "sig"},
                    {"type": "text", "text": "[\"Hola\"]"}
                ],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }),
        )
        .await
        .unwrap();
        assert_eq!(results[0].translation, "Hola");
    }

    #[tokio::test]
    async fn refused_and_cut_answers_say_so_and_keep_their_usage() {
        for (stop_reason, content, message) in [
            ("refusal", serde_json::json!([]), "declined to translate"),
            (
                "max_tokens",
                serde_json::json!([{"type": "text", "text": "[\"Ho"}]),
                "smaller batch size",
            ),
        ] {
            let error = answer(
                None,
                serde_json::json!({
                    "content": content, "stop_reason": stop_reason,
                    "usage": {"input_tokens": 100, "output_tokens": 20}
                }),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
            assert!(!locust_core::translation::is_retryable(&error), "{error}");
            assert_eq!(error.usage().unwrap().tokens_used, Some(120));
        }
    }

    #[tokio::test]
    async fn w8_rejected_answers_carry_usage() {
        for (content, message) in [
            (
                "[\"Hola\"]",
                "translation count mismatch: sent 2 strings, got 1 back",
            ),
            (
                "not a JSON array",
                "could not parse JSON array from response: not a JSON array",
            ),
            (
                "[\"Hola\", 7]",
                "could not parse JSON array from response: [\"Hola\", 7]",
            ),
        ] {
            let server = MockServer::start();
            let wire = server.mock(|when, then| {
                when.method(POST).path("/v1/messages");
                then.status(200).json_body(serde_json::json!({
                    "content": [{"text": content}], "usage": {"input_tokens": 100, "output_tokens": 20}
                }));
            });
            let request = TranslationRequest {
                entry_id: "one".into(),
                source: "Hello".into(),
                source_lang: "en".into(),
                target_lang: "es".into(),
                context: None,
                glossary_hint: None,
            };
            let error = make_provider(&server)
                .translate(&[request.clone(), request])
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), format!("provider error: {message}"));
            let receipt = error
                .usage()
                .expect("rejected answer must retain its usage");
            assert_eq!(
                (
                    receipt.input_tokens,
                    receipt.output_tokens,
                    receipt.tokens_used
                ),
                (Some(100), Some(20), Some(120))
            );
            assert!((receipt.cost_usd.unwrap() - 0.0002).abs() < 1e-12);
            wire.assert_hits(1);
        }
    }
}
