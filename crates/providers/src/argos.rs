use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use locust_core::error::{LocustError, Result};
use locust_core::models::{TranslationRequest, TranslationResult};
use locust_core::translation::TranslationProvider;

pub struct ArgosProvider {
    base_url: String,
    client: reqwest::Client,
}

impl ArgosProvider {
    pub fn new(base_url: String) -> Self {
        Self {
            base_url,
            client: reqwest::Client::new(),
        }
    }
}

impl Default for ArgosProvider {
    fn default() -> Self {
        Self::new("http://localhost:5000".to_string())
    }
}

/// The code of a language in LibreTranslate. Every version knows the short codes; none
/// knows `zh-CN`, `zh-TW` or a region such as `es-419`.
fn language_code(code: &str) -> String {
    match crate::deepl::target_code(code).as_str() {
        "ZH-HANT" => return "zt".into(),
        "PT-BR" => return "pb".into(),
        _ => {}
    }
    let base = code.trim().split(['-', '_']).next().unwrap_or_default();
    base.to_lowercase()
}

#[derive(Serialize)]
struct ArgosRequest {
    q: Vec<String>,
    source: String,
    target: String,
}

#[derive(Deserialize)]
struct ArgosResponse {
    #[serde(rename = "translatedText")]
    translated_text: Vec<String>,
}

#[async_trait]
impl TranslationProvider for ArgosProvider {
    fn id(&self) -> &str {
        "argos"
    }

    fn name(&self) -> &str {
        "Argos Translate (offline & free)"
    }

    fn is_free(&self) -> bool {
        true
    }

    fn requires_api_key(&self) -> bool {
        false
    }

    async fn translate(&self, requests: &[TranslationRequest]) -> Result<Vec<TranslationResult>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let sources: Vec<String> = requests.iter().map(|r| r.source.clone()).collect();

        let body = ArgosRequest {
            q: sources,
            source: language_code(&requests[0].source_lang),
            target: language_code(&requests[0].target_lang),
        };

        let resp = self
            .client
            .post(format!("{}/translate", self.base_url))
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                LocustError::ProviderError(crate::error_sanitizer::sanitize_provider_error(
                    &format!("Argos connection failed: {}", e),
                    &[],
                ))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!("Argos returned status {status}: {}", body.trim()),
                    &[],
                ),
            ));
        }

        let argos_resp: ArgosResponse = resp.json().await.map_err(|e| {
            LocustError::ProviderError(crate::error_sanitizer::sanitize_provider_error(
                &format!("Argos returned malformed response: {}", e),
                &[],
            ))
        })?;

        if argos_resp.translated_text.len() != requests.len() {
            return Err(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!(
                        "Argos returned {} translations for {} requests",
                        argos_resp.translated_text.len(),
                        requests.len()
                    ),
                    &[],
                ),
            ));
        }

        Ok(requests
            .iter()
            .zip(argos_resp.translated_text.iter())
            .map(|(req, text)| TranslationResult {
                entry_id: req.entry_id.clone(),
                translation: text.clone(),
                detected_source_lang: None,
                provider: "argos".to_string(),
                tokens_used: None,
                input_tokens: None,
                output_tokens: None,
                cost_usd: None,
            })
            .collect())
    }

    async fn estimate_cost(&self, _char_count: usize, _target_lang: &str) -> Option<f64> {
        None
    }

    async fn health_check(&self) -> Result<()> {
        let resp = self
            .client
            .get(format!("{}/languages", self.base_url))
            .send()
            .await
            .map_err(|e| {
                LocustError::ProviderError(crate::error_sanitizer::sanitize_provider_error(&format!(
                    "Argos is not running at {}. Locust needs a LibreTranslate server. Install and start it with: pip install libretranslate && libretranslate. Error: {}",
                    self.base_url, e
                ), &[]))
            })?;

        if !resp.status().is_success() {
            return Err(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!("Argos health check failed with status {}", resp.status()),
                    &[],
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

    #[tokio::test]
    async fn test_argos_translate_success() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/translate");
            then.status(200).json_body(serde_json::json!({
                "translatedText": ["Hola"]
            }));
        });

        let provider = ArgosProvider::new(server.base_url());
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
        assert_eq!(results[0].provider, "argos");
    }

    #[tokio::test]
    async fn test_argos_translate_batch() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/translate");
            then.status(200).json_body(serde_json::json!({
                "translatedText": ["Hola", "Mundo", "Prueba"]
            }));
        });

        let provider = ArgosProvider::new(server.base_url());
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
            TranslationRequest {
                entry_id: "e3".to_string(),
                source: "Test".to_string(),
                source_lang: "en".to_string(),
                target_lang: "es".to_string(),
                context: None,
                glossary_hint: None,
            },
        ];

        let results = provider.translate(&requests).await.unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].translation, "Hola");
        assert_eq!(results[1].translation, "Mundo");
        assert_eq!(results[2].translation, "Prueba");
    }

    #[test]
    fn the_language_codes_of_the_server_are_used() {
        for (code, expected) in [
            ("zh-CN", "zh"),
            ("zh-TW", "zt"),
            ("zh-Hant", "zt"),
            ("zh_MO", "zt"),
            ("pt-BR", "pb"),
            ("pt", "pt"),
            ("es-419", "es"),
            ("ja", "ja"),
            ("auto", "auto"),
        ] {
            assert_eq!(language_code(code), expected, "{code}");
        }
    }

    #[tokio::test]
    async fn a_refusal_says_why() {
        let server = MockServer::start();
        let endpoint = server.mock(|when, then| {
            when.method(POST)
                .path("/translate")
                .json_body_partial(r#"{"source": "ja", "target": "zh"}"#);
            then.status(400)
                .body("{\"error\": \"zh is not supported\"}\n");
        });
        let request = TranslationRequest {
            entry_id: "e1".to_string(),
            source: "Hello".to_string(),
            source_lang: "ja".to_string(),
            target_lang: "zh-CN".to_string(),
            context: None,
            glossary_hint: None,
        };
        let provider = ArgosProvider::new(server.base_url());
        let error = provider.translate(&[request]).await.unwrap_err();
        endpoint.assert();
        let error = error.to_string();
        assert!(
            error.contains("Argos returned status 400 Bad Request: "),
            "{error}"
        );
        assert!(error.contains("zh is not supported"), "{error}");
        // The app only recognizes an error of one line.
        assert!(!error.contains('\n'));
    }

    #[tokio::test]
    async fn test_argos_health_check_ok() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/languages");
            then.status(200).json_body(serde_json::json!([]));
        });

        let provider = ArgosProvider::new(server.base_url());
        assert!(provider.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn test_argos_health_check_down() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Own the endpoint instead of assuming a shared fixed port is unused.
        // Accept the request, then close without an HTTP response: a transport
        // failure, distinct from a running server returning an error status.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.shutdown().await.unwrap();
        });
        let provider = ArgosProvider::new(format!("http://{address}"));
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), provider.health_check())
                .await
                .expect("owned endpoint must close promptly");
        server.await.unwrap();
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains(&format!("Argos is not running at http://{address}")));
        assert!(err_msg.contains("pip install libretranslate && libretranslate"));
    }

    #[tokio::test]
    async fn test_argos_health_check_status_error() {
        let server = MockServer::start();
        let endpoint = server.mock(|when, then| {
            when.method(GET).path("/languages");
            then.status(503);
        });
        let provider = ArgosProvider::new(server.base_url());
        let error = provider.health_check().await.unwrap_err().to_string();
        endpoint.assert();
        assert!(error.contains("Argos health check failed with status 503"));
        assert!(!error.contains("libretranslate"));
    }

    #[tokio::test]
    async fn test_argos_wrong_response_shape() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/translate");
            then.status(200).body("{\"wrong\": \"shape\"}");
        });

        let provider = ArgosProvider::new(server.base_url());
        let requests = vec![TranslationRequest {
            entry_id: "e1".to_string(),
            source: "Hello".to_string(),
            source_lang: "en".to_string(),
            target_lang: "es".to_string(),
            context: None,
            glossary_hint: None,
        }];

        let result = provider.translate(&requests).await;
        assert!(result.is_err());
    }
}
