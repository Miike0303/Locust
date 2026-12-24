use locust_core::error::LocustError;
use locust_core::models::TranslationResult;
use locust_core::translation::parse_retry_after;
use reqwest::header::RETRY_AFTER;

use crate::error_sanitizer::sanitize_provider_error;

/// The error of an answer with a failed status. When the server says how long to
/// wait, that goes first: `with_retry` reads it there.
pub(crate) async fn refused(
    name: &str,
    provider: &str,
    secret: &str,
    resp: reqwest::Response,
) -> LocustError {
    let status = resp.status();
    let wait = resp
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| parse_retry_after(value.to_str().ok()?))
        .map(|wait| format!("retry after {} s: ", wait.as_secs_f64().ceil()))
        .unwrap_or_default();
    // In one line, or the app does not recognize the message.
    let body = resp.text().await.unwrap_or_default();
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let body = sanitize_provider_error(&body, &[secret]);
    let message = format!("{name} returned status {status}: {wait}{body}");
    let error = LocustError::ProviderError(sanitize_provider_error(&message, &[secret]));
    // No key, no credit, no such model, too large, too many requests, or DeepL's
    // quota: nothing was generated. Other refusals can have a price: xAI charges for
    // a text that breaks its rules.
    if !matches!(status.as_u16(), 401 | 402 | 404 | 413 | 429 | 456) {
        return error;
    }
    error.with_usage(TranslationResult {
        entry_id: String::new(),
        translation: String::new(),
        detected_source_lang: None,
        provider: provider.to_string(),
        tokens_used: Some(0),
        input_tokens: Some(0),
        output_tokens: Some(0),
        cost_usd: Some(0.0),
    })
}
