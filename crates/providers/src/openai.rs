use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use locust_core::error::{LocustError, Result};
use locust_core::models::{TranslationRequest, TranslationResult};
use locust_core::translation::TranslationProvider;

use crate::token_prices::{self, TokenPrice};

pub struct OpenAiProvider {
    api_key: String,
    model: String,
    base_url: String,
    id: String,
    display_name: String,
    free: bool,
    /// None = unknown, no cost reported
    pricing: Option<TokenPrice>,
    client: reqwest::Client,
}

impl OpenAiProvider {
    pub(crate) fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    fn api_url(&self, path: &str) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/v1") || base.ends_with("/openai") {
            format!("{base}/{path}")
        } else {
            format!("{base}/v1/{path}")
        }
    }
    pub fn new(api_key: String, model: Option<String>, base_url: Option<String>) -> Self {
        let model = model.unwrap_or_else(|| "gpt-4o-mini".to_string());
        Self {
            pricing: token_prices::openai(&model),
            api_key,
            model,
            base_url: base_url.unwrap_or_else(|| "https://api.openai.com".to_string()),
            id: "openai".to_string(),
            display_name: "OpenAI".to_string(),
            free: false,
            client: reqwest::Client::new(),
        }
    }

    /// LM Studio exposes an OpenAI-compatible API on localhost, so this
    /// reuses the same client with local defaults and no cost tracking.
    pub fn lm_studio(base_url: Option<String>, model: Option<String>) -> Self {
        Self {
            // LM Studio ignores auth but the header must be present
            api_key: "lm-studio".to_string(),
            model: model.unwrap_or_else(|| "qwen/qwen3-14b".to_string()),
            base_url: base_url.unwrap_or_else(|| "http://localhost:1234".to_string()),
            id: "lmstudio".to_string(),
            display_name: "LM Studio (local LLM)".to_string(),
            free: true,
            pricing: None,
            client: reqwest::Client::new(),
        }
    }

    /// Any OpenAI-compatible chat-completions endpoint (DeepSeek, Grok,
    /// Gemini, vLLM, OpenRouter, ...). Pricing varies per service, so no
    /// cost is reported.
    pub fn compatible(
        id: String,
        display_name: String,
        api_key: String,
        base_url: String,
        model: String,
    ) -> Self {
        Self {
            api_key,
            model,
            base_url,
            id,
            display_name,
            free: false,
            pricing: None,
            client: reqwest::Client::new(),
        }
    }
}

pub(crate) fn build_system_prompt(req: &TranslationRequest) -> String {
    let mut prompt = format!(
        "You are a professional game translator. Translate the following strings from {} to {}.",
        req.source_lang, req.target_lang
    );
    if let Some(ref ctx) = req.context {
        prompt.push_str(&format!("\nGame context: {}", ctx));
    }
    if let Some(ref hint) = req.glossary_hint {
        prompt.push_str(&format!("\n{}", hint));
    }
    prompt.push_str(
        "\nRules:\n- Preserve all placeholder tokens like {PL_0}, {PL_1} exactly as-is\n- Preserve control codes such as \\C[6], \\N[1], \\V[2] exactly, but DO translate any visible text around or between them (e.g. a title inside \\C[5]...\\C[0])\n- Translate EVERY line fully, including labels, speaker prefixes and menu text; do not lazily echo untranslated source text just because translating feels redundant. It is fine for the output to equal the input ONLY when that is genuinely correct: lines made solely of placeholders/control codes, bare numbers, established proper nouns (follow the record's glossary), or words that are identical in both languages\n- When record-local context identifies a speaker argument, apply its role/title guidance only there; capitalization alone does not make a generic role a proper noun\n- Return ONLY a JSON array of translated strings, in the same order as input\n- Do not add explanations or notes",
    );
    prompt.push_str(target_language_rules(&req.target_lang));
    prompt
}

/// Extra style rules for specific target languages.
fn target_language_rules(target_lang: &str) -> &'static str {
    // Plain "es" (and Latin American variants) default to neutral Latin
    // American Spanish; es-ES keeps peninsular Spanish.
    if target_lang.starts_with("es") && target_lang != "es-ES" {
        return "\n- Use neutral Latin American Spanish: address groups as 'ustedes' (NEVER 'vosotros'), and avoid Spain-only slang (use 'mierda/carajo' not 'joder'; 'bien/ok' not 'vale'; 'imbécil' not 'gilipollas'; 'verga/pito' not 'polla')\n- Always include opening punctuation marks: \u{00bf} for questions and \u{00a1} for exclamations";
    }
    ""
}

/// Why an answer is unusable. The app recognizes these texts (`apiError.ts`).
/// They name no endpoint: a name such as "my-network" would look retryable.
pub(crate) const DECLINED: &str = "the model declined to translate this batch";
pub(crate) const CUT_OFF: &str =
    "the answer was too long and was cut off; use a smaller batch size";

/// The array that the prompt asks for, or the records of the input with a
/// `translation`, as smaller models answer.
fn translations(json: &str) -> Option<Vec<String>> {
    if let Ok(array) = serde_json::from_str(json) {
        return Some(array);
    }
    #[derive(Deserialize)]
    struct Record {
        index: usize,
        translation: String,
    }
    let records: Vec<Record> = serde_json::from_str(json).ok()?;
    let in_order = records.iter().enumerate().all(|(i, r)| r.index == i);
    in_order.then(|| records.into_iter().map(|r| r.translation).collect())
}

pub(crate) fn parse_json_array(text: &str) -> std::result::Result<Vec<String>, String> {
    // Try direct parse first
    if let Some(arr) = translations(text) {
        return Ok(arr);
    }
    // A local model can write its reasoning first, which quotes the input.
    let answer = text
        .split_once("</think>")
        .map_or(text, |(_, answer)| answer);
    // Lenient: find first [ and last ]
    if let (Some(start), Some(end)) = (answer.find('['), answer.rfind(']')) {
        if start <= end {
            if let Some(arr) = translations(&answer[start..=end]) {
                return Ok(arr);
            }
        }
    }
    Err(format!(
        "could not parse JSON array from response: {}",
        text
    ))
}

/// Keep the existing ordered-array response contract while carrying metadata
/// for EVERY source. A short UI slot must not become the entire batch's limit.
pub(crate) fn build_batch_prompt(requests: &[TranslationRequest]) -> Result<(String, String)> {
    let Some(first) = requests.first() else {
        return Err(LocustError::ProviderError("empty translation batch".into()));
    };
    if requests
        .iter()
        .any(|r| r.source_lang != first.source_lang || r.target_lang != first.target_lang)
    {
        return Err(LocustError::ProviderError(
            "mixed languages in translation batch".into(),
        ));
    }
    let mut shared = first.clone();
    shared.context = None;
    shared.glossary_hint = None;
    let mut system = build_system_prompt(&shared);
    system.push_str("\nInput is an array of records. Translate only each record's source. Its context and glossary apply only to that record. Return a JSON array of translated STRINGS in input order, one string per record; do not translate the metadata or return objects.");
    let records: Vec<_> = requests.iter().enumerate().map(|(index, r)| {
        serde_json::json!({"index": index, "source": r.source, "context": r.context, "glossary": r.glossary_hint})
    }).collect();
    Ok((
        system,
        serde_json::to_string(&records).map_err(|e| {
            LocustError::ProviderError(crate::error_sanitizer::sanitize_provider_error(
                &e.to_string(),
                &[],
            ))
        })?,
    ))
}

#[derive(Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
}

#[derive(Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
    usage: Option<ChatUsage>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
    finish_reason: Option<String>,
}

/// `content` is null when the model refuses or only produced reasoning.
#[derive(Deserialize)]
struct ChatChoiceMessage {
    content: Option<String>,
    refusal: Option<String>,
}

#[derive(Deserialize)]
struct ChatUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cache_write_tokens: Option<u32>,
}

impl OpenAiProvider {
    /// The name for error messages, which the app recognizes (`apiError.ts`). The name
    /// of a custom endpoint may hold a word such as "network", which looks retryable.
    fn error_name(&self) -> &str {
        if self.display_name.ends_with("(custom endpoint)") {
            "Custom endpoint"
        } else {
            &self.display_name
        }
    }
}

#[async_trait]
impl TranslationProvider for OpenAiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.display_name
    }

    fn is_free(&self) -> bool {
        self.free
    }

    fn requires_api_key(&self) -> bool {
        !self.free
    }

    fn effective_model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn supports_token_pricing(&self) -> bool {
        !self.free
    }

    async fn translate(&self, requests: &[TranslationRequest]) -> Result<Vec<TranslationResult>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let (system_prompt, user_content) = build_batch_prompt(requests)?;

        let body = ChatRequest {
            model: self.model.clone(),
            messages: vec![
                ChatMessage {
                    role: "system".to_string(),
                    content: system_prompt,
                },
                ChatMessage {
                    role: "user".to_string(),
                    content: user_content,
                },
            ],
        };

        let resp = self
            .client
            .post(self.api_url("chat/completions"))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                LocustError::ProviderError(format!(
                    "{} connection failed: {}",
                    self.error_name(),
                    crate::error_sanitizer::sanitize_provider_error(
                        &e.to_string(),
                        &[&self.api_key]
                    )
                ))
            })?;

        if !resp.status().is_success() {
            let name = self.error_name();
            return Err(crate::http_error::refused(name, &self.id, &self.api_key, resp).await);
        }

        let chat_resp: ChatResponse = resp.json().await.map_err(|e| {
            LocustError::ProviderError(crate::error_sanitizer::sanitize_provider_error(
                &format!("{} malformed response: {e}", self.error_name()),
                &[&self.api_key],
            ))
        })?;

        let usage = chat_resp.usage.as_ref();
        let tokens_used = usage.map(|u| u.total_tokens);
        let input_tokens = usage.map(|u| u.prompt_tokens);
        // Grok and Gemini count the reasoning, which is charged as output, only in the total.
        let output = |u: &ChatUsage| {
            let rest = u.total_tokens.saturating_sub(u.prompt_tokens);
            rest.max(u.completion_tokens)
        };
        let output_tokens = usage.map(output);
        let cost_usd = self.pricing.zip(usage).map(|(price, u)| {
            // GPT-5.6 and later charge 1.25 times the input price for the part
            // of the prompt they cache. Cached reads are cheaper, so counting
            // them in full never understates the cost.
            let written = u
                .prompt_tokens_details
                .as_ref()
                .and_then(|details| details.cache_write_tokens)
                .unwrap_or(0);
            price.cost(u.prompt_tokens, output(u))
                + price.input_cost(u.prompt_tokens, written) * 0.25
        });

        let rejected_usage = usage.map(|_| TranslationResult {
            entry_id: String::new(),
            translation: String::new(),
            detected_source_lang: None,
            provider: self.id.clone(),
            tokens_used,
            input_tokens,
            output_tokens,
            cost_usd,
        });
        let rejection = |error: LocustError| match &rejected_usage {
            Some(usage) => error.with_usage(usage.clone()),
            None => error,
        };

        let choice = chat_resp.choices.first();
        let content = choice
            .and_then(|c| c.message.content.as_deref())
            .unwrap_or("[]");
        let parsed = parse_json_array(content);

        // Name the cause when the answer is unusable, not the broken JSON.
        let refusal = choice.and_then(|c| c.message.refusal.as_deref());
        let cause = match choice.and_then(|c| c.finish_reason.as_deref()) {
            Some("length") => Some(CUT_OFF),
            Some("content_filter") => Some(DECLINED),
            _ if refusal.is_some_and(|text| !text.is_empty()) => Some(DECLINED),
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
                provider: self.id.clone(),
                tokens_used: if i == 0 { tokens_used } else { None },
                input_tokens: if i == 0 { input_tokens } else { None },
                output_tokens: if i == 0 { output_tokens } else { None },
                cost_usd: if i == 0 { cost_usd } else { None },
            })
            .collect())
    }

    /// One line that spoils the answer does not discard the others.
    async fn translate_partial(
        &self,
        requests: &[TranslationRequest],
        successes: &mut Vec<TranslationResult>,
    ) -> Option<Vec<(String, LocustError)>> {
        crate::halves::in_halves(self, requests, successes).await
    }

    async fn estimate_cost(&self, char_count: usize, _target_lang: &str) -> Option<f64> {
        self.pricing.map(|price| price.estimate(char_count))
    }

    async fn health_check(&self) -> Result<()> {
        let resp = self
            .client
            .get(self.api_url("models"))
            .timeout(std::time::Duration::from_secs(30))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .send()
            .await
            .map_err(|e| {
                LocustError::ProviderError(format!(
                    "{} health check failed: {}",
                    self.error_name(),
                    crate::error_sanitizer::sanitize_provider_error(
                        &e.to_string(),
                        &[&self.api_key]
                    )
                ))
            })?;

        if !resp.status().is_success() {
            return Err(LocustError::ProviderError(
                crate::error_sanitizer::sanitize_provider_error(
                    &format!(
                        "{} health check returned status {}",
                        self.error_name(),
                        resp.status()
                    ),
                    &[&self.api_key],
                ),
            ));
        }

        #[derive(Deserialize)]
        struct ModelsResponse {
            data: Vec<Model>,
        }
        #[derive(Deserialize)]
        struct Model {
            id: String,
        }

        if self.id == "lmstudio" {
            let model_guidance = || {
                LocustError::ProviderError(format!(
                    "LM Studio could not verify configured model '{}'. Load the model in LM Studio or update the configured model ID, then test the connection again.",
                    self.model
                ))
            };
            let models: ModelsResponse = resp.json().await.map_err(|_| model_guidance())?;
            if !models.data.iter().any(|model| model.id == self.model) {
                return Err(model_guidance());
            }
        } else if let Ok(ModelsResponse { data }) = resp.json().await {
            // The list can leave out other names of a model, so only a
            // translation tells whether this one exists. Gemini adds `models/`.
            let named = |model: &Model| {
                model.id == self.model
                    || model.id.strip_prefix("models/") == Some(self.model.as_str())
            };
            if !data.is_empty() && !data.iter().any(named) {
                let request = TranslationRequest {
                    entry_id: "connection-test".into(),
                    source: "Hello".into(),
                    source_lang: "en".into(),
                    target_lang: "es".into(),
                    context: None,
                    glossary_hint: None,
                };
                // A server that needs longer loads the model: the caller's limit is 30 s.
                let limit = std::time::Duration::from_secs(20);
                if let Ok(answer) = tokio::time::timeout(limit, self.translate(&[request])).await {
                    answer?;
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    #[test]
    fn malformed_brackets_return_an_error_instead_of_panicking() {
        assert!(parse_json_array("] before [").is_err());
        assert!(parse_json_array("nothing to parse").is_err());
    }

    #[test]
    fn reasoning_and_records_do_not_spoil_an_answer() {
        for answer in [
            r#"["Hola", "</think> [Adiós]"]"#,
            r#"<think>The input is [{"index":0,"source":"Hello"}].</think>
["Hola", "</think> [Adiós]"]"#,
            r#"[{"index":0,"translation":"Hola"},{"index":1,"translation":"</think> [Adiós]"}]"#,
        ] {
            let parsed = parse_json_array(answer);
            assert_eq!(parsed.unwrap(), ["Hola", "</think> [Adiós]"], "{answer}");
        }
        for answer in [
            r#"[{"index":1,"translation":"Hola"},{"index":0,"translation":"Adiós"}]"#,
            r#"[{"index":0,"source":"Hello"}]"#,
            r#"[{"translation":"Hola"}]"#,
        ] {
            assert!(parse_json_array(answer).is_err(), "{answer}");
        }
    }

    #[test]
    fn batch_keeps_different_contexts_and_glossaries_scoped_to_their_sources() {
        let first = make_request(Some("HARD MAX 4 bytes"), Some("Play = Juga"));
        let mut second = make_request(
            Some("A long line of dialogue, no width restriction"),
            Some("castle = castillo"),
        );
        second.entry_id = "e2".into();
        second.source = "The castle is over the hill".into();
        let (system, input) = build_batch_prompt(&[first, second]).unwrap();
        assert!(!system.contains("HARD MAX"));
        assert!(!system.contains("Play = Juga"));
        let records: serde_json::Value = serde_json::from_str(&input).unwrap();
        assert_eq!(records[0]["context"], "HARD MAX 4 bytes");
        assert_eq!(records[1]["source"], "The castle is over the hill");
        assert_eq!(records[1]["glossary"], "castle = castillo");
        assert_eq!(
            records[1]["context"],
            "A long line of dialogue, no width restriction"
        );
    }

    #[test]
    fn prompt_keeps_nonfirst_namebox_guidance_record_local() {
        let first = make_request(None, None);
        let mut speaker = make_request(
            Some("RECORD-LOCAL RPG Maker MV/MZ speaker arguments: byte 0 ({PL_0}<...>). Translate generic roles, occupations and descriptive titles into the target language; preserve established proper names and follow this record's glossary. Preserve every placeholder token and control code exactly, and keep the angle brackets."),
            Some("Lydia = Lidia"),
        );
        speaker.source = "{PL_0}<Alchemist>Hello".into();
        let (system, input) = build_batch_prompt(&[first, speaker.clone()]).unwrap();
        assert!(system.contains("established proper nouns (follow the record's glossary)"));
        assert!(system.contains("capitalization alone does not make a generic role a proper noun"));
        assert!(
            !system.contains("byte 0"),
            "position guidance must stay local"
        );
        let records: serde_json::Value = serde_json::from_str(&input).unwrap();
        assert!(records[0]["context"].is_null());
        assert_eq!(records[1]["source"], speaker.source);
        assert_eq!(records[1]["context"], speaker.context.unwrap());
        assert_eq!(records[1]["glossary"], "Lydia = Lidia");
    }

    #[tokio::test]
    async fn versioned_base_url_does_not_duplicate_v1() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(serde_json::json!({"choices":[{"message":{"content":"[\"Hola\"]"}}]}));
        });
        let provider = OpenAiProvider::new(
            "test".into(),
            None,
            Some(format!("{}/v1/", server.base_url())),
        );
        let result = provider
            .translate(&[make_request(None, None)])
            .await
            .unwrap();
        assert_eq!(result[0].translation, "Hola");
        mock.assert();
    }

    #[tokio::test]
    async fn gemini_compatible_prefix_is_used_without_extra_v1() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1beta/openai/chat/completions");
            then.status(200)
                .json_body(serde_json::json!({"choices":[{"message":{"content":"[\"Hola\"]"}}]}));
        });
        let provider = OpenAiProvider::compatible(
            "gemini".into(),
            "Gemini".into(),
            "test".into(),
            format!("{}/v1beta/openai", server.base_url()),
            "test-model".into(),
        );
        assert_eq!(
            provider
                .translate(&[make_request(None, None)])
                .await
                .unwrap()[0]
                .translation,
            "Hola"
        );
        mock.assert();
    }

    fn make_provider(server: &MockServer) -> OpenAiProvider {
        OpenAiProvider::new("test-key".to_string(), None, Some(server.base_url()))
    }

    fn make_request(ctx: Option<&str>, hint: Option<&str>) -> TranslationRequest {
        TranslationRequest {
            entry_id: "e1".to_string(),
            source: "Hello".to_string(),
            source_lang: "ja".to_string(),
            target_lang: "en".to_string(),
            context: ctx.map(|s| s.to_string()),
            glossary_hint: hint.map(|s| s.to_string()),
        }
    }

    #[tokio::test]
    async fn test_openai_translate_returns_array() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(serde_json::json!({
                "choices": [{"message": {"content": "[\"Hola\",\"Mundo\"]"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60}
            }));
        });

        let provider = make_provider(&server);
        let requests = vec![
            make_request(None, None),
            TranslationRequest {
                entry_id: "e2".to_string(),
                source: "World".to_string(),
                source_lang: "ja".to_string(),
                target_lang: "en".to_string(),
                context: None,
                glossary_hint: None,
            },
        ];

        let results = provider.translate(&requests).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].entry_id, "e1");
        assert_eq!(results[0].translation, "Hola");
        assert_eq!(results[1].translation, "Mundo");
        assert_eq!(results[0].tokens_used, Some(60));
    }

    #[tokio::test]
    async fn test_openai_system_prompt_includes_context() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("RPG battle system");
            then.status(200).json_body(serde_json::json!({
                "choices": [{"message": {"content": "[\"Hola\"]"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60}
            }));
        });

        let provider = make_provider(&server);
        let requests = vec![make_request(Some("RPG battle system"), None)];
        provider.translate(&requests).await.unwrap();
        mock.assert();
    }

    #[tokio::test]
    async fn test_openai_glossary_in_prompt() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("HP = Health Points");
            then.status(200).json_body(serde_json::json!({
                "choices": [{"message": {"content": "[\"Hola\"]"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60}
            }));
        });

        let provider = make_provider(&server);
        let requests = vec![make_request(None, Some("HP = Health Points"))];
        provider.translate(&requests).await.unwrap();
        mock.assert();
    }

    #[test]
    fn test_system_prompt_does_not_forbid_identical_output_for_protected_cases() {
        let req = make_request(None, None);
        let prompt = build_system_prompt(&req);

        // The old wording ("NEVER return a line unchanged from the source")
        // contradicts placeholder/control-code preservation and pressures the
        // model into mutating protected tokens on legitimately-identical lines
        // (pure placeholder lines, numbers, proper nouns, identical words).
        assert!(
            !prompt.contains("NEVER return a line unchanged"),
            "prompt must not contain an absolute never-unchanged directive: {prompt}"
        );
        // The rule's original intent — stop lazy echoing of untranslated text —
        // must still be present.
        assert!(
            prompt.contains("do not lazily echo untranslated source text"),
            "prompt must still discourage untranslated echoes: {prompt}"
        );
        // And it must explicitly carve out the legitimate identical-output cases.
        assert!(prompt.contains("placeholders/control codes"));
        assert!(prompt.contains("proper nouns"));
    }

    #[tokio::test]
    async fn test_openai_lenient_parse() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(serde_json::json!({
                "choices": [{"message": {"content": "```json\n[\"Hola\"]\n```"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60}
            }));
        });

        let provider = make_provider(&server);
        let requests = vec![make_request(None, None)];
        let results = provider.translate(&requests).await.unwrap();
        assert_eq!(results[0].translation, "Hola");
    }

    #[tokio::test]
    async fn test_compatible_provider_identity() {
        let provider = OpenAiProvider::compatible(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            "key".to_string(),
            "https://api.deepseek.com".to_string(),
            "deepseek-v4-flash".to_string(),
        );
        assert_eq!(provider.id(), "deepseek");
        assert_eq!(provider.name(), "DeepSeek");
        assert!(!provider.is_free());
        assert!(provider.requires_api_key());
        assert_eq!(provider.estimate_cost(1000, "es").await, None);
    }

    #[tokio::test]
    async fn test_count_mismatch_rejects_batch() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(serde_json::json!({
                "choices": [{"message": {"content": "[\"Hola\"]"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60}
            }));
        });

        let provider = make_provider(&server);
        let requests = vec![make_request(None, None), make_request(None, None)];
        let result = provider.translate(&requests).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("count mismatch"));
    }

    #[tokio::test]
    async fn test_lm_studio_translate_no_cost() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(serde_json::json!({
                "choices": [{"message": {"content": "[\"Hola\"]"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60}
            }));
        });

        let provider =
            OpenAiProvider::lm_studio(Some(server.base_url()), Some("qwen/qwen3-14b".to_string()));
        assert_eq!(provider.id(), "lmstudio");
        assert!(provider.is_free());
        assert!(!provider.requires_api_key());
        assert_eq!(provider.estimate_cost(1000, "en").await, None);

        let results = provider
            .translate(&[make_request(None, None)])
            .await
            .unwrap();
        assert_eq!(results[0].translation, "Hola");
        assert_eq!(results[0].provider, "lmstudio");
        assert_eq!(results[0].cost_usd, None);
        assert_eq!(results[0].tokens_used, Some(60));
    }

    /// A request that was not accepted costs nothing, so a job with a cost limit can go
    /// on. Other errors may come after the model has answered.
    #[tokio::test]
    async fn a_refused_request_has_a_known_cost_and_the_name_of_the_provider() {
        for (status, wait, cost, message) in [
            (
                429,
                "7",
                Some(0.0),
                "429 Too Many Requests: retry after 7 s: not now",
            ),
            (401, "soon", Some(0.0), "401 Unauthorized: not now"),
            (
                408,
                "7",
                None,
                "408 Request Timeout: retry after 7 s: not now",
            ),
            (403, "x", None, "403 Forbidden: not now"),
            (500, "x", None, "500 Internal Server Error: not now"),
        ] {
            let server = MockServer::start();
            server.mock(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(status)
                    .header("Retry-After", wait)
                    .body("not\n  now");
            });
            let provider = OpenAiProvider::compatible(
                "deepseek".into(),
                "DeepSeek".into(),
                "key".into(),
                server.base_url(),
                "model".into(),
            );
            let error = provider
                .translate(&[make_request(None, None)])
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("provider error: DeepSeek returned status {message}")
            );
            assert_eq!(error.usage().and_then(|usage| usage.cost_usd), cost);
        }
    }

    /// Some services leave the reasoning out of the completion tokens.
    #[tokio::test]
    async fn reasoning_tokens_are_charged_as_output() {
        let usage = |total: u32| {
            serde_json::json!({
                "choices": [{"message": {"content": "[\"Hola\"]"}}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": total}
            })
        };
        let known = answer(None, usage(120)).await.unwrap().remove(0);
        assert_eq!(known.output_tokens, Some(20));
        let more = answer(None, usage(620)).await.unwrap().remove(0);
        assert_eq!(more.output_tokens, Some(520));
        assert!(more.cost_usd.unwrap() > known.cost_usd.unwrap() * 10.0);
    }

    async fn answer(
        model: Option<&str>,
        body: serde_json::Value,
    ) -> Result<Vec<TranslationResult>> {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(body);
        });
        OpenAiProvider::new(
            "key".into(),
            model.map(str::to_string),
            Some(server.base_url()),
        )
        .translate(&[make_request(None, None)])
        .await
    }

    #[tokio::test]
    async fn a_refusal_is_not_retried_because_of_the_endpoint_name() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(serde_json::json!({
                "choices": [{"message": {"content": null, "refusal": "No."}}]
            }));
        });
        let provider = OpenAiProvider::compatible(
            "my-network".into(),
            "my-network (custom endpoint)".into(),
            "key".into(),
            server.base_url(),
            "model".into(),
        );
        let error = provider
            .translate(&[make_request(None, None)])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("declined to translate"));
        assert!(!locust_core::translation::is_retryable(&error), "{error}");
    }

    #[tokio::test]
    async fn only_unusable_answers_are_refused_or_cut() {
        let choice = |content: &str, refusal: Option<&str>, reason: &str| {
            serde_json::json!({"choices": [{
                "message": {"content": content, "refusal": refusal}, "finish_reason": reason
            }]})
        };
        // Every string arrived, whatever the reason to stop.
        for reason in ["length", "content_filter"] {
            let results = answer(None, choice("[\"Hola\"]", None, reason))
                .await
                .unwrap();
            assert_eq!(results[0].translation, "Hola", "{reason}");
        }
        // Compatible servers may send an empty refusal with every answer.
        let error = answer(None, choice("[]", Some(""), "stop")).await;
        assert!(error.unwrap_err().to_string().contains("count mismatch"));
    }

    #[tokio::test]
    async fn each_model_is_charged_at_its_own_price() {
        // 1,000 input and 2,000 output tokens, in USD.
        for (model, expected) in [
            (None, Some(0.00135)),
            (Some("gpt-4o"), Some(0.0225)),
            (Some("gpt-4o-2024-08-06"), Some(0.0225)),
            (Some("gpt-5.5"), Some(0.065)),
            (Some("gpt-6-luna"), Some(0.0011)),
            // A wrong price would be saved as a real cost; none is reported.
            (Some("gpt-4o-mini-tts-2025-03-20"), None),
            (Some("gpt-unknown"), None),
        ] {
            let results = answer(
                model,
                serde_json::json!({
                    "choices": [{"message": {"content": "[\"Hola\"]"}}],
                    "usage": {"prompt_tokens": 1000, "completion_tokens": 2000, "total_tokens": 3000}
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
        }
    }

    #[tokio::test]
    async fn cache_writes_are_charged_above_the_input_price() {
        let results = answer(
            Some("gpt-6-luna"),
            serde_json::json!({
                "choices": [{"message": {"content": "[\"Hola\"]"}}],
                "usage": {
                    "prompt_tokens": 2000, "completion_tokens": 0, "total_tokens": 2000,
                    "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 1000}
                }
            }),
        )
        .await
        .unwrap();
        // 1,000 plain tokens plus 1,000 at 1.25 times 0.10 USD per million.
        assert!((results[0].cost_usd.unwrap() - 0.000225).abs() < 1e-12);
    }

    #[tokio::test]
    async fn answers_without_text_say_why_and_keep_their_usage() {
        for (choice, message) in [
            (
                serde_json::json!({"message": {"content": null, "refusal": "network"}, "finish_reason": "stop"}),
                "declined to translate",
            ),
            (
                serde_json::json!({"message": {"content": null}, "finish_reason": "content_filter"}),
                "declined to translate",
            ),
            (
                serde_json::json!({"message": {"content": "[\"Ho"}, "finish_reason": "length"}),
                "smaller batch size",
            ),
        ] {
            let error = answer(
                None,
                serde_json::json!({
                    "choices": [choice],
                    "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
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
    async fn test_openai_cost_estimate_nonzero() {
        let provider = OpenAiProvider::new("key".to_string(), None, None);
        let cost = provider.estimate_cost(1000, "en").await;
        assert!(cost.is_some());
        assert!(cost.unwrap() > 0.0);
    }

    #[tokio::test]
    async fn test_openai_health_check_ok() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(200).json_body(serde_json::json!({"data": []}));
        });

        let provider = make_provider(&server);
        assert!(provider.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn test_openai_health_check_fails() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(401).body("Unauthorized");
        });

        let provider = make_provider(&server);
        assert!(provider.health_check().await.is_err());
    }

    async fn assert_lm_studio_model_guidance(body: &str) {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(GET).path("/v1/models");
            then.status(200).body(body);
        });
        let provider = OpenAiProvider::lm_studio(Some(server.base_url()), None);
        let error = provider.health_check().await.unwrap_err().to_string();
        assert!(error.contains("qwen/qwen3-14b"), "{error}");
        assert!(error.contains("Load the model in LM Studio"), "{error}");
        assert!(error.contains("configured model ID"), "{error}");
        mock.assert();
    }

    #[tokio::test]
    async fn lm_studio_health_empty_models_gives_guidance() {
        assert_lm_studio_model_guidance(r#"{"data":[]}"#).await;
    }

    #[tokio::test]
    async fn lm_studio_health_malformed_models_gives_guidance() {
        for body in ["not JSON", "{}", r#"{"data":[{}]}"#, r#"{"data":null}"#] {
            assert_lm_studio_model_guidance(body).await;
        }
    }

    #[tokio::test]
    async fn lm_studio_health_different_model_gives_guidance() {
        assert_lm_studio_model_guidance(r#"{"data":[{"id":"qwen/qwen3-14b-other"}]}"#).await;
    }

    #[tokio::test]
    async fn lm_studio_health_configured_model_passes() {
        for model in ["qwen/qwen3-14b", "custom-loaded-model"] {
            let server = MockServer::start();
            let mock = server.mock(|when, then| {
                when.method(GET).path("/v1/models");
                then.status(200).json_body(serde_json::json!({
                    "data": [{"id": "other-model"}, {"id": model}]
                }));
            });
            let provider = OpenAiProvider::lm_studio(
                Some(format!("{}/v1/", server.base_url())),
                (model != "qwen/qwen3-14b").then(|| model.to_string()),
            );
            provider.health_check().await.unwrap();
            mock.assert();
        }
    }

    #[tokio::test]
    async fn cloud_health_checks_ask_a_model_that_is_not_in_the_list() {
        for (status, works) in [(200, true), (404, false)] {
            let server = MockServer::start();
            let list = server.mock(|when, then| {
                when.method(GET).path("/v1/models");
                then.status(200).body(r#"{"data":[{"id":"other"}]}"#);
            });
            let answer = server.mock(|when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .body_contains("selected-model");
                then.status(status).json_body(serde_json::json!({
                    "choices": [{"message": {"content": "[\"Hola\"]"}}],
                    "error": {"message": "unknown model"}
                }));
            });
            let provider = OpenAiProvider::compatible(
                "grok".into(),
                "Grok".into(),
                "test-key".into(),
                server.base_url(),
                "selected-model".into(),
            );
            let result = provider.health_check().await;
            assert_eq!(result.is_ok(), works, "{result:?}");
            list.assert();
            answer.assert();
        }
    }

    #[tokio::test]
    async fn cloud_health_checks_only_list_a_known_model() {
        for (id, name) in [
            ("openai", "OpenAI"),
            ("deepseek", "DeepSeek"),
            ("grok", "Grok"),
        ] {
            for body in [
                r#"{"data":[]}"#,
                "not JSON",
                r#"{"data":[{"id":"other"},{"id":"selected-model"},{"id":"gpt-4o-mini"}]}"#,
                r#"{"data":[{"id":"models/selected-model"},{"id":"models/gpt-4o-mini"}]}"#,
            ] {
                let server = MockServer::start();
                let mut mock = server.mock(|when, then| {
                    when.method(GET).path("/v1/models");
                    then.status(200).body(body);
                });
                let provider = if id == "openai" {
                    make_provider(&server)
                } else {
                    OpenAiProvider::compatible(
                        id.into(),
                        name.into(),
                        "test-key".into(),
                        server.base_url(),
                        "selected-model".into(),
                    )
                };
                provider.health_check().await.unwrap();
                mock.assert();
                mock.delete();
                let unauthorized = server.mock(|when, then| {
                    when.method(GET).path("/v1/models");
                    then.status(401).body(body);
                });
                let error = provider.health_check().await.unwrap_err();
                assert!(!locust_core::translation::is_retryable(&error), "{error}");
                assert!(error.to_string().contains("returned status 401"), "{error}");
                unauthorized.assert();
            }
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
                when.method(POST).path("/v1/chat/completions");
                then.status(200).json_body(serde_json::json!({
                    "choices": [{"message": {"content": content}}], "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
                }));
            });
            let request = make_request(None, None);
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
            assert!((receipt.cost_usd.unwrap() - 0.000027).abs() < 1e-12);
            wire.assert_hits(1);
        }
    }
}
