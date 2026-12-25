use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use locust_core::error::{LocustError, Result};
use locust_core::models::{TranslationRequest, TranslationResult};
use locust_core::translation::{rate_limiter_for, LangPair, TranslationProvider};

pub struct DeepLProvider {
    api_key: String,
    free_tier: bool,
    base_url: String,
    client: reqwest::Client,
}

impl DeepLProvider {
    pub fn new(api_key: String, free_tier: bool) -> Self {
        // The keys of the free plan have this end.
        let free_tier = free_tier || api_key.trim_end().ends_with(":fx");
        let base_url = if free_tier {
            "https://api-free.deepl.com".to_string()
        } else {
            "https://api.deepl.com".to_string()
        };
        Self {
            api_key,
            free_tier,
            base_url,
            client: reqwest::Client::new(),
        }
    }

    /// Create with custom base URL (for testing)
    pub fn with_base_url(api_key: String, free_tier: bool, base_url: String) -> Self {
        Self {
            api_key,
            free_tier,
            base_url,
            client: reqwest::Client::new(),
        }
    }
}

/// Language variants DeepL accepts, as targets only.
/// <https://developers.deepl.com/docs/getting-started/supported-languages>
const TARGET_VARIANTS: [&str; 12] = [
    "DE-CH", "DE-DE", "EN-GB", "EN-US", "ES-419", "ES-ES", "FR-CA", "FR-FR", "PT-BR", "PT-PT",
    "ZH-HANS", "ZH-HANT",
];

/// DeepL's base code for `lang`: `zh-CN` is `ZH`, and `no` is `NB`.
fn source_code(lang: &str) -> String {
    let lang = lang.trim().to_uppercase();
    match lang.split(['-', '_']).next().unwrap_or_default() {
        "NO" => "NB".into(),
        base => base.into(),
    }
}

/// The closest target DeepL accepts. It rejects `zh-CN`, `zh-TW` and every
/// other region it does not list.
pub(crate) fn target_code(lang: &str) -> String {
    let code = lang.trim().to_uppercase().replace('_', "-");
    if TARGET_VARIANTS.contains(&code.as_str()) {
        return code;
    }
    let base = source_code(&code);
    let mut subtags = code.split('-').skip(1).peekable();
    match base.as_str() {
        // Latin American regions: es-ES is listed above.
        "ES" if subtags.peek().is_some() => "ES-419".into(),
        "ZH" if subtags.peek().is_some() => {
            // The script, when there is one, comes before the region.
            match subtags.next() {
                Some("HANT" | "TW" | "HK" | "MO") => "ZH-HANT".into(),
                _ => "ZH-HANS".into(),
            }
        }
        _ => base,
    }
}

/// DeepL refuses a request with more texts than this.
const MAX_TEXTS_PER_REQUEST: usize = 50;

#[derive(Serialize)]
struct DeepLRequest {
    text: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_lang: Option<String>,
    target_lang: String,
}

#[derive(Deserialize)]
struct DeepLResponse {
    translations: Vec<DeepLTranslation>,
}

#[derive(Deserialize)]
struct DeepLTranslation {
    text: String,
    detected_source_language: Option<String>,
}

#[async_trait]
impl TranslationProvider for DeepLProvider {
    fn id(&self) -> &str {
        "deepl"
    }

    fn name(&self) -> &str {
        "DeepL"
    }

    fn is_free(&self) -> bool {
        self.free_tier
    }

    fn requires_api_key(&self) -> bool {
        true
    }

    fn supported_languages(&self) -> Vec<LangPair> {
        let sources = [
            "BG", "CS", "DA", "DE", "EL", "EN", "ES", "ET", "FI", "FR", "HU", "ID", "IT", "JA",
            "KO", "LT", "LV", "NB", "NL", "PL", "PT", "RO", "RU", "SK", "SL", "SV", "TR", "UK",
            "ZH",
        ];
        let targets = [
            "BG", "CS", "DA", "DE", "EL", "EN-GB", "EN-US", "ES", "ET", "FI", "FR", "HU", "ID",
            "IT", "JA", "KO", "LT", "LV", "NB", "NL", "PL", "PT-BR", "PT-PT", "RO", "RU", "SK",
            "SL", "SV", "TR", "UK", "ZH-HANS", "ZH-HANT",
        ];
        let mut pairs = Vec::new();
        for &s in &sources {
            for &t in &targets {
                if !t.starts_with(s) {
                    pairs.push(LangPair {
                        source: s.to_lowercase(),
                        target: t.to_lowercase(),
                    });
                }
            }
        }
        pairs
    }

    async fn translate(&self, requests: &[TranslationRequest]) -> Result<Vec<TranslationResult>> {
        let mut results = Vec::with_capacity(requests.len());
        for chunk in requests.chunks(MAX_TEXTS_PER_REQUEST) {
            results.extend(self.translate_chunk(chunk).await?);
        }
        Ok(results)
    }

    /// A batch that takes several requests keeps what the first ones answered.
    async fn translate_partial(
        &self,
        requests: &[TranslationRequest],
        successes: &mut Vec<TranslationResult>,
    ) -> Option<Vec<(String, LocustError)>> {
        if requests.len() <= MAX_TEXTS_PER_REQUEST {
            return None;
        }
        for (index, chunk) in requests.chunks(MAX_TEXTS_PER_REQUEST).enumerate() {
            // The caller already waited for the first request.
            if index > 0 {
                rate_limiter_for("deepl").acquire().await;
            }
            match self.translate_chunk(chunk).await {
                Ok(results) => successes.extend(results),
                Err(error) => {
                    // The next requests would be refused for the same reason.
                    let usage = error.usage().cloned();
                    let message = match error.without_usage() {
                        LocustError::ProviderError(message) => message,
                        other => other.to_string(),
                    };
                    tracing::warn!("DeepL stopped after {} texts: {message}", successes.len());
                    return Some(
                        requests[index * MAX_TEXTS_PER_REQUEST..]
                            .iter()
                            .map(|request| {
                                let error = LocustError::ProviderError(message.clone());
                                let error = match &usage {
                                    Some(usage) => error.with_usage(usage.clone()),
                                    None => error,
                                };
                                (request.entry_id.clone(), error)
                            })
                            .collect(),
                    );
                }
            }
        }
        Some(Vec::new())
    }

    async fn estimate_cost(&self, char_count: usize, _target_lang: &str) -> Option<f64> {
        if self.free_tier {
            Some(0.0)
        } else {
            Some(char_count as f64 * 0.00002)
        }
    }

    async fn health_check(&self) -> Result<()> {
        let resp = self
            .client
            .get(format!("{}/v2/usage", self.base_url))
            .header("Authorization", format!("DeepL-Auth-Key {}", self.api_key))
            .send()
            .await
            .map_err(|e| {
                LocustError::ProviderError(format!(
                    "DeepL health check failed: {}",
                    crate::error_sanitizer::sanitize_provider_error(
                        &e.to_string(),
                        &[&self.api_key]
                    )
                ))
            })?;

        if !resp.status().is_success() {
            return Err(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!("DeepL health check returned status {}", resp.status()),
                    &[&self.api_key],
                ),
            ));
        }

        Ok(())
    }
}

impl DeepLProvider {
    /// One request. `requests` holds 1 to `MAX_TEXTS_PER_REQUEST` texts.
    async fn translate_chunk(
        &self,
        requests: &[TranslationRequest],
    ) -> Result<Vec<TranslationResult>> {
        let source = requests[0].source_lang.trim();
        let source_lang = if source.is_empty() || source.eq_ignore_ascii_case("auto") {
            None
        } else {
            Some(source_code(source))
        };
        let target_lang = target_code(&requests[0].target_lang);
        let texts: Vec<String> = requests.iter().map(|r| r.source.clone()).collect();

        let body = DeepLRequest {
            text: texts,
            source_lang,
            target_lang,
        };

        let resp = self
            .client
            .post(format!("{}/v2/translate", self.base_url))
            .header("Authorization", format!("DeepL-Auth-Key {}", self.api_key))
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                LocustError::ProviderError(format!(
                    "DeepL connection failed: {}",
                    crate::error_sanitizer::sanitize_provider_error(
                        &e.to_string(),
                        &[&self.api_key]
                    )
                ))
            })?;

        if !resp.status().is_success() {
            return Err(crate::http_error::refused("DeepL", "deepl", &self.api_key, resp).await);
        }

        let deepl_resp: DeepLResponse = resp.json().await.map_err(|e| {
            LocustError::ProviderError(crate::error_sanitizer::sanitize_provider_error(
                &format!("DeepL returned malformed response: {}", e),
                &[&self.api_key],
            ))
        })?;

        // DeepL responses are positional; a count mismatch can misattribute text.
        if deepl_resp.translations.len() != requests.len() {
            return Err(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!(
                        "DeepL returned mismatched translation count: expected {}, received {}",
                        requests.len(),
                        deepl_resp.translations.len()
                    ),
                    &[&self.api_key],
                ),
            ));
        }

        Ok(requests
            .iter()
            .zip(deepl_resp.translations.iter())
            .map(|(req, trans)| TranslationResult {
                entry_id: req.entry_id.clone(),
                translation: trans.text.clone(),
                detected_source_lang: trans.detected_source_language.clone(),
                provider: "deepl".to_string(),
                tokens_used: None,
                input_tokens: None,
                output_tokens: None,
                cost_usd: if self.free_tier {
                    Some(0.0)
                } else {
                    Some(req.source.chars().count() as f64 * 0.00002)
                },
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    fn make_provider(server: &MockServer) -> DeepLProvider {
        DeepLProvider::with_base_url("test-key".to_string(), false, server.base_url())
    }

    fn batch_requests() -> Vec<TranslationRequest> {
        [("e2", "Hello"), ("e1", "Goodbye")]
            .into_iter()
            .map(|(entry_id, source)| TranslationRequest {
                entry_id: entry_id.into(),
                source: source.into(),
                source_lang: "en".into(),
                target_lang: "es".into(),
                context: None,
                glossary_hint: None,
            })
            .collect()
    }

    async fn assert_count_mismatch(translations: &[&str]) {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v2/translate")
                .body_contains(r#""text":["Hello","Goodbye"]"#);
            then.status(200).json_body(serde_json::json!({
                "translations": translations.iter().map(|text| {
                    serde_json::json!({"text": text})
                }).collect::<Vec<_>>()
            }));
        });

        let outcome = make_provider(&server).translate(&batch_requests()).await;
        mock.assert_hits(1);
        let LocustError::ProviderError(message) = outcome.unwrap_err() else {
            panic!("count mismatch must reject the entire batch with a provider error");
        };
        assert!(message.contains("expected 2"), "{message}");
        assert!(
            message.contains(&format!("received {}", translations.len())),
            "{message}"
        );
        for sensitive in ["test-key", "Hello", "Goodbye", "EXTRA", "Hola", "Adiós"] {
            assert!(!message.contains(sensitive), "{message}");
        }
    }

    #[tokio::test]
    async fn test_deepl_translate_rejects_excess_prefix_response() {
        assert_count_mismatch(&["EXTRA", "Hola", "Adiós"]).await;
    }

    #[tokio::test]
    async fn test_deepl_translate_rejects_short_response() {
        assert_count_mismatch(&["Hola"]).await;
    }

    #[tokio::test]
    async fn test_deepl_translate_rejects_empty_response() {
        assert_count_mismatch(&[]).await;
    }

    #[tokio::test]
    async fn test_deepl_count_mismatch_error_uses_sanitizer() {
        let server = MockServer::start();
        let api_key = "expected 2";
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v2/translate")
                .header("Authorization", format!("DeepL-Auth-Key {api_key}"))
                .body_contains(r#""text":["Hello","Goodbye"]"#);
            then.status(200)
                .json_body(serde_json::json!({"translations": []}));
        });
        let provider = DeepLProvider::with_base_url(api_key.into(), false, server.base_url());
        let error = provider
            .translate(&batch_requests())
            .await
            .unwrap_err()
            .to_string();
        mock.assert_hits(1);
        assert!(!error.contains(api_key), "{error}");
        assert!(error.contains("[REDACTED]"), "{error}");
    }

    #[tokio::test]
    async fn test_deepl_exact_count_preserves_order_and_tier_receipts() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v2/translate")
                .body_contains(r#""text":["Hello","Goodbye"]"#);
            then.status(200).json_body(serde_json::json!({
                "translations": [
                    {"text": "Hola", "detected_source_language": "EN"},
                    {"text": "Adiós", "detected_source_language": "DE"}
                ]
            }));
        });
        let requests = batch_requests();
        for free_tier in [false, true] {
            let provider =
                DeepLProvider::with_base_url("test-key".into(), free_tier, server.base_url());
            let results = provider.translate(&requests).await.unwrap();
            assert_eq!(results.len(), 2);
            for (index, (translation, detected)) in
                [("Hola", "EN"), ("Adiós", "DE")].into_iter().enumerate()
            {
                let result = &results[index];
                assert_eq!(result.entry_id, requests[index].entry_id);
                assert_eq!(result.translation, translation);
                assert_eq!(result.detected_source_lang.as_deref(), Some(detected));
                assert_eq!(result.provider, "deepl");
                assert_eq!(
                    result.cost_usd,
                    Some(if free_tier {
                        0.0
                    } else {
                        requests[index].source.len() as f64 * 0.00002
                    })
                );
            }
        }
        mock.assert_hits(2);
    }

    #[tokio::test]
    async fn a_batch_over_fifty_texts_is_sent_in_several_requests() {
        let server = MockServer::start();
        let request = |index: usize| {
            let mut request = batch_requests().remove(0);
            request.entry_id = format!("row-{index}");
            request.source = format!("text {index}");
            request
        };
        let requests: Vec<_> = (0..101).map(request).collect();
        let mocks: Vec<_> = requests
            .chunks(50)
            .map(|chunk| {
                let texts: Vec<_> = chunk.iter().map(|r| r.source.clone()).collect();
                let answer: Vec<_> = texts
                    .iter()
                    .map(|text| serde_json::json!({"text": format!("es {text}")}))
                    .collect();
                server.mock(|when, then| {
                    when.method(POST)
                        .path("/v2/translate")
                        .json_body_partial(serde_json::json!({"text": texts}).to_string());
                    then.status(200)
                        .json_body(serde_json::json!({"translations": answer}));
                })
            })
            .collect();
        let results = make_provider(&server).translate(&requests).await.unwrap();
        assert_eq!(mocks.len(), 3);
        for mock in &mocks {
            mock.assert_hits(1);
        }
        assert_eq!(results.len(), requests.len());
        for (request, result) in requests.iter().zip(&results) {
            assert_eq!(result.entry_id, request.entry_id);
            assert_eq!(result.translation, format!("es {}", request.source));
        }
    }

    /// What an earlier request answered is paid for: it is kept, and only the
    /// rest is sent again.
    #[tokio::test]
    async fn a_refused_request_keeps_the_answers_of_the_earlier_ones() {
        let server = MockServer::start();
        let requests: Vec<_> = (0..120)
            .map(|index| {
                let mut request = batch_requests().remove(0);
                request.entry_id = format!("row-{index}");
                request.source = if index < 50 { "early" } else { "late" }.into();
                request
            })
            .collect();
        let answered = server.mock(|when, then| {
            when.method(POST).body_contains("early");
            let texts = vec![serde_json::json!({"text": "ok"}); 50];
            then.status(200)
                .json_body(serde_json::json!({"translations": texts}));
        });
        let refused = server.mock(|when, then| {
            when.method(POST).body_contains("late");
            then.status(429);
        });
        let provider = make_provider(&server);
        let mut successes = Vec::new();
        let failed = provider
            .translate_partial(&requests, &mut successes)
            .await
            .unwrap();
        answered.assert_hits(1);
        // The third request would be refused as well.
        refused.assert_hits(1);
        let ids = |range: std::ops::Range<usize>| -> Vec<_> {
            requests[range].iter().map(|r| r.entry_id.clone()).collect()
        };
        let received: Vec<_> = successes.iter().map(|r| r.entry_id.clone()).collect();
        assert_eq!(received, ids(0..50));
        let (failed_ids, errors): (Vec<_>, Vec<_>) = failed.into_iter().unzip();
        assert_eq!(failed_ids, ids(50..120));
        assert!(errors.iter().all(locust_core::translation::is_retryable));
        for error in &errors {
            assert_eq!(error.usage().unwrap().cost_usd, Some(0.0));
            assert_eq!(error.to_string().matches("provider error").count(), 1);
        }

        // One request has nothing to keep: its error is reported as it is.
        successes.clear();
        let one = provider
            .translate_partial(&requests[..50], &mut successes)
            .await;
        assert!(one.is_none() && successes.is_empty());
    }

    #[test]
    fn test_deepl_tier_classification_keeps_api_key_requirement() {
        for free_tier in [false, true] {
            let provider = DeepLProvider::new("test-key".into(), free_tier);
            assert_eq!(provider.is_free(), free_tier);
            assert!(provider.requires_api_key());
        }
    }

    #[tokio::test]
    async fn test_deepl_auth_and_quota_errors_remain_sanitized_provider_errors() {
        for free_tier in [false, true] {
            for status in [403, 456] {
                let server = MockServer::start();
                let mock = server.mock(|when, then| {
                    when.method(POST)
                        .path("/v2/translate")
                        .body_contains(r#""text":["Hello","Goodbye"]"#);
                    then.status(status)
                        .body("DeepL credential test-key: auth or quota failure");
                });
                let provider =
                    DeepLProvider::with_base_url("test-key".into(), free_tier, server.base_url());
                let outcome = provider.translate(&batch_requests()).await;
                mock.assert_hits(1);
                let LocustError::ProviderError(message) = outcome.unwrap_err().without_usage()
                else {
                    panic!("auth/quota failure must remain a provider error");
                };
                assert!(message.contains(&status.to_string()), "{message}");
                assert!(message.contains("auth or quota failure"), "{message}");
                assert!(!message.contains("test-key"), "{message}");
                assert!(message.contains("[REDACTED]"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn test_deepl_translate_success() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v2/translate");
            then.status(200).json_body(serde_json::json!({
                "translations": [
                    {"text": "Hola", "detected_source_language": "EN"}
                ]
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

        let results = provider.translate(&requests).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].translation, "Hola");
        assert_eq!(results[0].detected_source_lang, Some("EN".to_string()));
    }

    #[tokio::test]
    async fn test_deepl_translate_sends_uppercase_lang() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v2/translate")
                .json_body_partial(r#"{"source_lang":"EN","target_lang":"ES"}"#);
            then.status(200).json_body(serde_json::json!({
                "translations": [{"text": "Hola"}]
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

    async fn assert_source_lang_request(source_lang: &str, expected_source_lang: Option<&str>) {
        let server = MockServer::start();
        let mut expected_body = serde_json::json!({
            "text": ["Hello"],
            "target_lang": "ES"
        });
        if let Some(source_lang) = expected_source_lang {
            expected_body["source_lang"] = serde_json::json!(source_lang);
        }
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v2/translate")
                .json_body(expected_body);
            then.status(200).json_body(serde_json::json!({
                "translations": [{"text": "Hola"}]
            }));
        });
        let provider = make_provider(&server);
        let requests = [TranslationRequest {
            entry_id: "e1".to_string(),
            source: "Hello".to_string(),
            source_lang: source_lang.to_string(),
            target_lang: "es".to_string(),
            context: None,
            glossary_hint: None,
        }];

        let results = provider.translate(&requests).await;
        mock.assert();
        assert_eq!(results.unwrap()[0].translation, "Hola");
    }

    #[tokio::test]
    async fn languages_are_sent_with_the_codes_deepl_accepts() {
        for (source, target, sent_source, sent_target) in [
            // Codes Locust offers.
            ("ja", "zh-CN", "JA", "ZH-HANS"),
            ("ja", "zh-TW", "JA", "ZH-HANT"),
            ("zh-CN", "pt-BR", "ZH", "PT-BR"),
            ("en", "pt", "EN", "PT"),
            // Codes the command line and the API also take.
            ("zh_TW", "zh-HK", "ZH", "ZH-HANT"),
            ("en-US", "zh-Hans-SG", "EN", "ZH-HANS"),
            // The script decides when a region would say otherwise.
            ("en", "zh-Hans-HK", "EN", "ZH-HANS"),
            ("pt-BR", "es-MX", "PT", "ES-419"),
            ("ja", "es-ES", "JA", "ES-ES"),
            ("ja", "es_419", "JA", "ES-419"),
            ("no", "no", "NB", "NB"),
            ("ja", "en-gb", "JA", "EN-GB"),
            ("ja", "en-AU", "JA", "EN"),
            ("ja", "it-IT", "JA", "IT"),
        ] {
            let server = MockServer::start();
            let wire = server.mock(|when, then| {
                when.method(POST)
                    .path("/v2/translate")
                    .json_body(serde_json::json!({
                        "text": ["Hello"], "source_lang": sent_source, "target_lang": sent_target
                    }));
                then.status(200)
                    .json_body(serde_json::json!({"translations": [{"text": "ok"}]}));
            });
            let mut request = batch_requests().remove(0);
            request.source_lang = source.into();
            request.target_lang = target.into();
            let sent = make_provider(&server).translate(&[request]).await;
            assert!(sent.is_ok(), "{source} to {target}");
            wire.assert_hits(1);
        }
    }

    #[tokio::test]
    async fn the_cost_counts_characters_not_bytes() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v2/translate");
            then.status(200)
                .json_body(serde_json::json!({"translations": [{"text": "Hola"}]}));
        });
        let mut request = batch_requests().remove(0);
        request.source = "こんにちは".into();
        let results = make_provider(&server).translate(&[request]).await.unwrap();
        assert_eq!(results[0].cost_usd, Some(5.0 * 0.00002));
    }

    #[tokio::test]
    async fn auto_source_omits_source_lang() {
        assert_source_lang_request("auto", None).await;
    }

    #[tokio::test]
    async fn uppercase_auto_source_omits_source_lang() {
        assert_source_lang_request("AUTO", None).await;
    }

    #[tokio::test]
    async fn empty_source_omits_source_lang() {
        assert_source_lang_request("", None).await;
    }

    #[tokio::test]
    async fn trimmed_auto_source_omits_source_lang() {
        assert_source_lang_request(" \tAuTo\n", None).await;
    }

    #[tokio::test]
    async fn whitespace_source_omits_source_lang() {
        assert_source_lang_request(" \t\n", None).await;
    }

    #[tokio::test]
    async fn explicit_ja_source_sends_uppercase_lang() {
        assert_source_lang_request("ja", Some("JA")).await;
    }

    #[tokio::test]
    async fn test_deepl_health_check_ok() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/v2/usage");
            then.status(200).json_body(serde_json::json!({
                "character_count": 100,
                "character_limit": 500000
            }));
        });

        let provider = make_provider(&server);
        assert!(provider.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn test_deepl_health_check_unauthorized() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/v2/usage");
            then.status(403).body("Forbidden");
        });

        let provider = make_provider(&server);
        let result = provider.health_check().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("403"));
    }

    #[tokio::test]
    async fn test_deepl_cost_estimate_pro() {
        let provider = DeepLProvider::new("key".to_string(), false);
        let cost = provider.estimate_cost(1000, "es").await;
        assert_eq!(cost, Some(0.02));
    }

    /// The keys of the free plan end with `:fx` and only work at its address.
    #[test]
    fn a_free_key_uses_the_free_address() {
        for (key, free) in [("key:fx", true), (" key:fx\n", true), ("key", false)] {
            let provider = DeepLProvider::new(key.to_string(), false);
            assert_eq!(provider.is_free(), free, "{key}");
            assert_eq!(provider.base_url.contains("api-free"), free, "{key}");
        }
    }

    #[tokio::test]
    async fn test_deepl_free_tier_url() {
        let provider = DeepLProvider::new("key".to_string(), true);
        assert!(provider.base_url.contains("api-free.deepl.com"));

        let cost = provider.estimate_cost(1000, "es").await;
        assert_eq!(cost, Some(0.0));
    }
}
