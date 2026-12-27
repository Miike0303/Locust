use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::error::{LocustError, Result};
use crate::models::{TranslationRequest, TranslationResult};

use super::provider::TranslationProvider;
use super::rate_limit::{rate_limiter_for, RateLimiter};

#[derive(Clone, Debug)]
pub struct RetryConfig {
    pub max_attempts: u32,
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
    pub backoff_multiplier: f64,
    pub overall_deadline: Option<Duration>,
    pub cancel: Option<CancellationToken>,
    /// Shared by the copies of this configuration: one run with one provider.
    pub silence: Silence,
}

/// The calls of a run since the provider last answered.
#[derive(Clone, Debug, Default)]
pub struct Silence(Arc<Mutex<Option<Unanswered>>>);

#[derive(Debug)]
struct Unanswered {
    since: tokio::time::Instant,
    calls: u32,
    reason: String,
}

/// A run stops asking a service that gave no answer for this long. A shorter
/// interruption only costs the batches that were sent during it.
const SILENCE_LIMIT: Duration = Duration::from_secs(15 * 60);
/// A single call to a slow local model can take longer than that.
const SILENT_CALLS: u32 = 3;

impl Silence {
    /// Why the service is given up, without another request.
    fn given_up(&self) -> Option<LocustError> {
        let silence = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let silence = silence.as_ref()?;
        (silence.calls >= SILENT_CALLS && silence.since.elapsed() >= SILENCE_LIMIT)
            .then(|| LocustError::ProviderError(silence.reason.clone()))
    }

    fn record(&self, outcome: &Result<ProviderCall>) {
        let mut silence = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(error) = outcome.as_ref().err().filter(|error| is_retryable(error)) else {
            *silence = None;
            return;
        };
        let silence = silence.get_or_insert_with(|| Unanswered {
            // Not the start of the call: a slow model was at work until now.
            since: tokio::time::Instant::now(),
            calls: 0,
            reason: String::new(),
        });
        silence.calls += 1;
        silence.reason = match error {
            LocustError::ProviderError(reason) => reason.clone(),
            other => other.to_string(),
        };
    }
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_delay_ms: 1000,
            max_delay_ms: 30000,
            backoff_multiplier: 2.0,
            // Reasoning models can legitimately need minutes for one batch.
            overall_deadline: Some(Duration::from_secs(180)),
            cancel: None,
            silence: Silence::default(),
        }
    }
}

pub async fn with_retry<F, Fut, T>(config: &RetryConfig, operation: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let deadline = config
        .overall_deadline
        .map(|d| tokio::time::Instant::now() + d);
    let mut last_err = None;

    for attempt in 0..config.max_attempts {
        if let Some(cancel) = &config.cancel {
            if cancel.is_cancelled() {
                return Err(LocustError::ProviderError("cancelled".into()));
            }
        }
        if let Some(dl) = deadline {
            if tokio::time::Instant::now() >= dl {
                return Err(last_err.unwrap_or_else(|| {
                    LocustError::ProviderError("retry deadline exceeded".into())
                }));
            }
        }

        // Bound the in-flight request too, not just the delay between attempts.
        // Dropping the future cancels the local HTTP wait when the job is stopped.
        let outcome = tokio::select! {
            biased;
            _ = async {
                match &config.cancel {
                    Some(cancel) => cancel.cancelled().await,
                    None => std::future::pending().await,
                }
            } => return Err(LocustError::ProviderError("cancelled".into())),
            _ = async {
                match deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending().await,
                }
            } => return Err(last_err.unwrap_or_else(|| {
                // The first error says more: a retry can wait for the end of a block.
                LocustError::ProviderError("provider request timeout: retry deadline exceeded".into())
            })),
            outcome = operation() => outcome,
        };
        match outcome {
            Ok(v) => return Ok(v),
            Err(e) => {
                if is_retryable(&e) && attempt < config.max_attempts - 1 {
                    let wait_ms = requested_wait(&e).map_or(0, |wait| wait.as_millis() as u64);
                    if wait_ms > MAX_REQUESTED_WAIT_MS {
                        return Err(e);
                    }
                    let mut delay_ms = jitter_delay(compute_delay(config, attempt)).max(wait_ms);
                    if let Some(dl) = deadline {
                        let remaining = dl
                            .saturating_duration_since(tokio::time::Instant::now())
                            .as_millis() as u64;
                        // An earlier request would only be refused again, and a later one
                        // needs time for its answer.
                        if remaining == 0 || wait_ms > remaining / 2 {
                            return Err(e);
                        }
                        delay_ms = delay_ms.min(remaining);
                    }
                    tracing::warn!(
                        "Retryable error on attempt {}/{}: {}. Retrying in {}ms",
                        attempt + 1,
                        config.max_attempts,
                        e,
                        delay_ms
                    );
                    let sleep = tokio::time::sleep(Duration::from_millis(delay_ms));
                    if let Some(cancel) = &config.cancel {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                return Err(LocustError::ProviderError("cancelled".into()));
                            }
                            _ = sleep => {}
                        }
                    } else {
                        sleep.await;
                    }
                    last_err = Some(e);
                } else {
                    return Err(e);
                }
            }
        }
    }

    Err(last_err
        .unwrap_or_else(|| LocustError::ProviderError("retry exhausted with no error".to_string())))
}

fn compute_delay(config: &RetryConfig, attempt: u32) -> u64 {
    let delay = config.initial_delay_ms as f64 * config.backoff_multiplier.powi(attempt as i32);
    (delay as u64).min(config.max_delay_ms)
}

fn jitter_delay(base_ms: u64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let factor = 0.5 + (nanos % 1000) as f64 / 1000.0;
    ((base_ms as f64) * factor) as u64
}

// Provider translation and health-check errors share this envelope. Read only
// the first matching status so upstream body text cannot override the HTTP code.
fn returned_status(message: &str) -> Option<u16> {
    message.split("returned status ").skip(1).find_map(|tail| {
        let code = tail.get(..3)?;
        if code.bytes().all(|byte| byte.is_ascii_digit()) {
            code.parse().ok()
        } else {
            None
        }
    })
}

/// A job without a deadline does not sleep longer than this because a server says so.
const MAX_REQUESTED_WAIT_MS: u64 = 10 * 60 * 1000;

/// How long the server asks to wait: `X returned status 429 ...: retry after 20 s: ...`.
fn requested_wait(error: &LocustError) -> Option<Duration> {
    let message = error.to_string();
    let (_, status) = message.split_once("returned status ")?;
    let (_, detail) = status.split_once(": ")?;
    let (seconds, _) = detail.strip_prefix("retry after ")?.split_once(" s")?;
    Some(Duration::from_secs(seconds.parse().ok()?))
}

fn bare_status_codes(message: &str) -> impl Iterator<Item = u16> + '_ {
    let mut after_comparison = false;
    message.split_whitespace().filter_map(move |token| {
        let token = token.trim_matches(|c| {
            matches!(
                c,
                '(' | ')' | '[' | ']' | '{' | '}' | ':' | ',' | ';' | '.' | '!' | '?' | '\"' | '\''
            )
        });
        let skip = after_comparison;
        after_comparison = token.ends_with(['<', '>', '=']);
        // Preserve bare HTTP codes, but exclude IDs and numeric constraints such
        // as "max_tokens <= 500", whether or not the operator has a space.
        if skip || token.len() != 3 {
            return None;
        }
        token.parse().ok()
    })
}

pub fn is_retryable(e: &LocustError) -> bool {
    match e {
        LocustError::ProviderError(msg) => {
            let lower = msg.to_ascii_lowercase();
            // The rest is the model's answer. Game text such as "Network error"
            // says nothing about the connection, and every retry is paid.
            // A count of 500 texts is no server error either.
            if lower.starts_with("could not parse json array from response")
                || lower.starts_with("translation count mismatch")
            {
                return false;
            }
            // An account without credit gets the status of a rate limit. Other services
            // use OpenAI's `insufficient_quota` for limits per minute as well.
            let codes = [
                "credit_balance_exhausted",
                "spend_limit_exceeded",
                "enforced_spend_limit_reached",
            ];
            let openai = lower.starts_with("openai returned");
            if codes.iter().any(|code| lower.contains(code))
                || openai && lower.contains("insufficient_quota")
            {
                return false;
            }
            if let Some(status) = returned_status(&lower) {
                return matches!(status, 408 | 425 | 429 | 500..=599);
            }
            if lower.contains("cancelled")
                || lower.contains("unauthorized")
                || lower.contains("forbidden")
            {
                return false;
            }
            let mut retryable_status = false;
            for status in bare_status_codes(&lower) {
                if matches!(status, 401 | 403) {
                    return false;
                }
                retryable_status |= matches!(status, 429 | 500 | 502 | 503 | 504);
            }
            retryable_status
                || lower.contains("rate limit")
                || lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("connection")
                || lower.starts_with("google translate request failed")
                || lower.starts_with("google translate response read failed")
                || lower.contains("network")
                || lower.contains("dns")
        }
        LocustError::ProviderErrorWithUsage { error, .. } => is_retryable(error),
        LocustError::IoError(_) => true,
        _ => false,
    }
}

pub(super) struct ProviderCall {
    pub(super) results: Vec<TranslationResult>,
    pub(super) attempts: usize,
    pub(super) failed_ids: Vec<String>,
    pub(super) partial: bool,
    pub(super) rejected_results: Vec<TranslationResult>,
    pub(super) error: Option<String>,
}

impl ProviderCall {
    pub(super) fn reported_usage(&self) -> impl Iterator<Item = &TranslationResult> {
        self.results.iter().chain(&self.rejected_results)
    }
}

fn valid_partition(
    requests: &[TranslationRequest],
    successes: &[TranslationResult],
    failed: impl Iterator<Item = String>,
) -> bool {
    let expected: std::collections::HashSet<_> =
        requests.iter().map(|r| r.entry_id.as_str()).collect();
    let mut seen = std::collections::HashSet::new();
    expected.len() == requests.len()
        && successes
            .iter()
            .map(|r| r.entry_id.clone())
            .chain(failed)
            .all(|id| expected.contains(id.as_str()) && seen.insert(id))
        && seen.len() == expected.len()
}

pub(super) async fn call_provider(
    provider: Arc<dyn TranslationProvider>,
    requests: &[TranslationRequest],
    retry: &RetryConfig,
    cancel: &CancellationToken,
) -> Result<ProviderCall> {
    let limiter = rate_limiter_for(provider.id());
    call_provider_with_limiter(provider, requests, retry, cancel, limiter).await
}

async fn call_provider_with_limiter(
    provider: Arc<dyn TranslationProvider>,
    requests: &[TranslationRequest],
    retry: &RetryConfig,
    cancel: &CancellationToken,
    limiter: Arc<RateLimiter>,
) -> Result<ProviderCall> {
    if cancel.is_cancelled() {
        return Err(LocustError::ProviderError("cancelled".into()));
    }
    // The manager takes the cost of a call without a request as unknown, which would
    // end a paid run with a cost limit for the wrong reason.
    let watched = provider.is_free();
    if let Some(error) = retry.silence.given_up().filter(|_| watched) {
        return Err(error);
    }
    // Queueing for the first allowance is not HTTP latency. Slow provider
    // quotas may legitimately require more than the request deadline.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(LocustError::ProviderError("cancelled".into())),
        _ = limiter.acquire() => {}
    }
    let outcome = request_with_retry(provider, requests, retry, cancel, limiter).await;
    if watched {
        retry.silence.record(&outcome);
    }
    outcome
}

/// A model on the user's machine can need this long for one batch and its halves.
const LOCAL_DEADLINE: Duration = Duration::from_secs(30 * 60);

async fn request_with_retry(
    provider: Arc<dyn TranslationProvider>,
    requests: &[TranslationRequest],
    retry: &RetryConfig,
    cancel: &CancellationToken,
    limiter: Arc<RateLimiter>,
) -> Result<ProviderCall> {
    let mut cfg = retry.clone();
    cfg.cancel = Some(cancel.clone());
    if matches!(provider.id(), "ollama" | "lmstudio" | "argos") {
        let longer = |deadline: Duration| deadline.max(LOCAL_DEADLINE);
        cfg.overall_deadline = cfg.overall_deadline.map(longer);
    }
    #[derive(Default)]
    struct State {
        pending: Vec<TranslationRequest>,
        results: Vec<TranslationResult>,
        receipts: Vec<TranslationResult>,
        attempts: usize,
        partial: bool,
        rejected_results: Vec<TranslationResult>,
        error: Option<String>,
    }
    let state = Arc::new(tokio::sync::Mutex::new(State {
        pending: requests.to_vec(),
        ..Default::default()
    }));
    let outcome = with_retry(&cfg, || {
        let provider = provider.clone();
        let limiter = limiter.clone();
        let state = state.clone();
        async move {
            let mut state = state.lock().await;
            let is_retry = state.attempts > 0;
            state.attempts += 1;
            // Every HTTP attempt consumes rate allowance, including retries.
            if is_retry {
                limiter.acquire().await;
            }
            tracing::debug!(
                provider = provider.id(),
                strings = state.pending.len(),
                "dispatching translation requests"
            );
            let pending = state.pending.clone();
            match provider
                .translate_partial(&pending, &mut state.receipts)
                .await
            {
                None if state.receipts.is_empty() => {
                    let results = provider.translate(&pending).await?;
                    state.results.extend(results);
                    Ok(())
                }
                Some(failed)
                    if valid_partition(
                        &pending,
                        &state.receipts,
                        failed.iter().map(|(id, _)| id.clone()),
                    ) =>
                {
                    state.partial = true;
                    let receipts = std::mem::take(&mut state.receipts);
                    state.results.extend(receipts);
                    let retry_ids: std::collections::HashSet<_> = failed
                        .iter()
                        .filter(|(_, error)| is_retryable(error))
                        .map(|(id, _)| id.as_str())
                        .collect();
                    state
                        .pending
                        .retain(|r| retry_ids.contains(r.entry_id.as_str()));
                    let retry = failed.iter().position(|(_, error)| is_retryable(error));
                    // Without any answer the first error tells why.
                    let first = (state.results.is_empty() && !failed.is_empty()).then_some(0);
                    match retry.or(first) {
                        Some(index) => Err(failed.into_iter().nth(index).unwrap().1),
                        None => Ok(()),
                    }
                }
                _ => {
                    // Invalid IDs prevent storage, not accounting for reported work.
                    state.partial = true;
                    let receipts = std::mem::take(&mut state.receipts);
                    state.rejected_results.extend(receipts);
                    let error =
                        "provider returned mismatched or duplicate entry IDs in partial outcome";
                    state.error = Some(error.into());
                    Err(LocustError::ProviderError(error.into()))
                }
            }
        }
    })
    .await;
    let mut state = state.lock().await;
    // The interrupted future may already have published complete subchunks.
    // Synthesize failures only on interruption; normal omissions remain invalid.
    if !state.receipts.is_empty() {
        let completed: std::collections::HashSet<_> =
            state.receipts.iter().map(|r| r.entry_id.as_str()).collect();
        let missing = state
            .pending
            .iter()
            .filter(|r| !completed.contains(r.entry_id.as_str()))
            .map(|r| r.entry_id.clone());
        if valid_partition(&state.pending, &state.receipts, missing) {
            state.partial = true;
            let receipts = std::mem::take(&mut state.receipts);
            state.results.extend(receipts);
        } else {
            state.partial = true;
            let receipts = std::mem::take(&mut state.receipts);
            state.rejected_results.extend(receipts);
            state.error = Some("provider returned mismatched or duplicate entry IDs in interrupted partial outcome".into());
        }
    }
    if !state.partial || (state.results.is_empty() && state.error.is_none()) {
        outcome?;
    }
    let failed_ids = if state.partial {
        let completed: std::collections::HashSet<_> =
            state.results.iter().map(|r| r.entry_id.as_str()).collect();
        requests
            .iter()
            .filter(|r| !completed.contains(r.entry_id.as_str()))
            .map(|r| r.entry_id.clone())
            .collect()
    } else {
        Vec::new()
    };
    Ok(ProviderCall {
        results: std::mem::take(&mut state.results),
        attempts: state.attempts,
        failed_ids,
        partial: state.partial,
        rejected_results: std::mem::take(&mut state.rejected_results),
        error: state.error.take(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::MockProvider;
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn invalid_request_status_is_not_a_retryable_body_number() {
        let error = LocustError::ProviderError(
            "OpenAI returned status 400 Bad Request: max_tokens must be <= 500".into(),
        );
        assert!(!is_retryable(&error));
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_that_the_server_asks_for_is_respected() {
        let slow = "X returned status 429 Too Many Requests: retry after 40 s: not now";
        let long = "X returned status 429 Too Many Requests: retry after 100 s: not now";
        let quoted = "X returned status 429 Too Many Requests: please retry after 40 s: not now";
        let day = "X returned status 429 Too Many Requests: retry after 86400 s: not now";
        let limited = RetryConfig::default();
        let endless = RetryConfig {
            overall_deadline: None,
            ..RetryConfig::default()
        };
        for (config, message, waits, calls) in [
            (&limited, slow, 80..=81, 3),
            (&limited, long, 0..=0, 1),
            (&limited, quoted, 1..=5, 3),
            (&endless, long, 200..=201, 3),
            (&endless, day, 0..=0, 1),
        ] {
            let made = std::sync::atomic::AtomicU32::new(0);
            let start = tokio::time::Instant::now();
            let outcome: Result<()> = with_retry(config, || {
                made.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Err(LocustError::ProviderError(message.into())))
            })
            .await;
            assert!(outcome.unwrap_err().to_string().contains(message));
            assert_eq!(made.load(Ordering::SeqCst), calls, "{message}");
            let waited = start.elapsed().as_secs();
            assert!(waits.contains(&waited), "{message}: {waited}");
        }
    }

    #[test]
    fn an_account_without_credit_is_not_retried() {
        for (name, code, expected) in [
            ("OpenAI", "insufficient_quota", false),
            ("OpenAI", "credit_balance_exhausted", false),
            ("OpenAI", "project_spend_limit_exceeded", false),
            ("Claude", "enforced_spend_limit_reached", false),
            ("OpenAI", "rate_limit_exceeded", true),
            // Alibaba's service answers this for a limit per minute.
            ("Custom endpoint", "insufficient_quota", true),
        ] {
            let message = format!("{name} returned status 429 Too Many Requests: {code}");
            let error = LocustError::ProviderError(message);
            assert_eq!(is_retryable(&error), expected, "{name} {code}");
        }
    }

    #[test]
    fn transient_status_is_not_overridden_by_an_auth_number_in_the_body() {
        let error = LocustError::ProviderError(
            "OpenAI returned status 503 Service Unavailable: request_id=401abc".into(),
        );
        assert!(is_retryable(&error));
    }

    #[test]
    fn status_envelope_classifies_every_http_status_independently_of_the_body() {
        for status in 100..=599 {
            let expected = matches!(status, 408 | 425 | 429 | 500..=599);
            for body in [
                "max_tokens must be <= 500; timeout; connection; network; dns; rate limit",
                "request_id=401abc; 403 unauthorized forbidden cancelled; returned status 400",
            ] {
                let message = format!("Provider returned status {status}: {body}");
                assert_eq!(
                    is_retryable(&LocustError::ProviderError(message.clone())),
                    expected,
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn authentication_statuses_do_not_retry_real_error_bodies() {
        for message in [
            r#"OpenAI returned status 401 Unauthorized: {"error":{"message":"Incorrect API key provided","code":"invalid_api_key"},"request_id":"500abc"}"#,
            r#"Claude returned status 403 Forbidden: {"error":{"type":"permission_error","message":"Your API key does not have permission; rate limit 429"}}"#,
        ] {
            assert!(
                !is_retryable(&LocustError::ProviderError(message.into())),
                "{message}"
            );
        }
    }

    #[test]
    fn health_check_status_uses_the_same_policy() {
        for status in 100..=599 {
            let expected = matches!(status, 408 | 425 | 429 | 500..=599);
            for suffix in ["", ": timeout 500; request_id=401abc; cancelled"] {
                let message = format!("OpenAI health check returned status {status}{suffix}");
                assert_eq!(
                    is_retryable(&LocustError::ProviderError(message.clone())),
                    expected,
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn first_status_envelope_wins() {
        for (message, expected) in [
            (
                "Provider returned status 400: upstream returned status 503",
                false,
            ),
            (
                "Provider returned status 503: upstream returned status 401",
                true,
            ),
            ("PROVIDER RETURNED STATUS 503: UNAUTHORIZED CANCELLED", true),
            ("timeout 503: Provider returned status 400", false),
        ] {
            assert_eq!(
                is_retryable(&LocustError::ProviderError(message.into())),
                expected,
                "{message}"
            );
        }
    }

    #[test]
    fn status_code_must_immediately_follow_the_envelope_marker() {
        for message in [
            "Provider returned status unavailable 400: timeout",
            "Provider returned status  400: timeout",
            "Provider returned status 40: timeout",
        ] {
            assert!(
                is_retryable(&LocustError::ProviderError(message.into())),
                "{message}"
            );
        }
    }

    #[test]
    fn free_text_signals_keep_their_existing_priority() {
        for (message, expected) in [
            ("request TIMEOUT", true),
            ("request timed out", true),
            ("connection reset", true),
            (
                "Google Translate request failed: error sending request",
                true,
            ),
            (
                "Google Translate response read failed: error decoding response body",
                true,
            ),
            ("Google Translate returned invalid JSON: eof", false),
            ("network unavailable", true),
            ("DNS lookup failed", true),
            ("rate limit exceeded", true),
            ("cancelled", false),
            ("cancelled after timeout", false),
            ("unauthorized network request", false),
            ("forbidden: rate limit exceeded", false),
            ("400 request timeout", true),
            ("malformed response", false),
        ] {
            assert_eq!(
                is_retryable(&LocustError::ProviderError(message.into())),
                expected,
                "{message}"
            );
        }
    }

    #[test]
    fn free_text_status_numbers_must_be_whole_tokens() {
        for (message, expected) in [
            ("429 Too Many Requests", true),
            ("500 Internal Server Error", true),
            ("HTTP (502): Bad Gateway", true),
            ("503 Service Unavailable", true),
            ("504 Gateway Timeout", true),
            ("401: network failure", false),
            ("HTTP (403): timeout", false),
            ("401 Unauthorized: timeout 503", false),
            ("403 Forbidden: network 502", false),
            ("request_id=401abc: connection reset", true),
            ("request_id=403abc: 503 Service Unavailable", true),
            ("request_id=503abc", false),
            ("request_id=15003", false),
            ("request_503_id", false),
            ("request-503-id", false),
        ] {
            assert_eq!(
                is_retryable(&LocustError::ProviderError(message.into())),
                expected,
                "{message}"
            );
        }
    }

    #[test]
    fn free_text_numeric_limits_are_not_status_codes() {
        for comparison in ["<=", ">=", "<", ">", "=", "==", "!="] {
            for spacing in ["", " "] {
                let message = format!("max_tokens must be {comparison}{spacing}500");
                assert!(
                    !is_retryable(&LocustError::ProviderError(message.clone())),
                    "{message}"
                );
                let message = format!("request_id {comparison}{spacing}401: network unavailable");
                assert!(
                    is_retryable(&LocustError::ProviderError(message.clone())),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn game_text_in_a_broken_answer_is_not_a_network_error() {
        for answer in ["[\"Network error 500", "connection timeout", "[7, \"DNS\"]"] {
            let message = format!("could not parse JSON array from response: {answer}");
            assert!(
                !is_retryable(&LocustError::ProviderError(message)),
                "{answer}"
            );
        }
    }

    #[test]
    fn io_errors_remain_retryable() {
        assert!(is_retryable(&LocustError::IoError(std::io::Error::other(
            "cancelled: invalid value 401"
        ))));
    }

    /// Answers two rows and refuses the rest of a big batch. The rest fits in
    /// one request, for which it has no partial outcome.
    struct SplittingProvider;

    #[async_trait::async_trait]
    impl TranslationProvider for SplittingProvider {
        fn id(&self) -> &str {
            "splitting"
        }
        fn name(&self) -> &str {
            "Splitting"
        }
        fn is_free(&self) -> bool {
            true
        }
        fn requires_api_key(&self) -> bool {
            false
        }
        async fn translate(
            &self,
            requests: &[TranslationRequest],
        ) -> Result<Vec<TranslationResult>> {
            if requests[0].source == "refused" {
                return Err(LocustError::ProviderError("returned status 456".into()));
            }
            let answer = |request: &TranslationRequest| TranslationResult {
                entry_id: request.entry_id.clone(),
                translation: "ok".into(),
                detected_source_lang: None,
                provider: "splitting".into(),
                tokens_used: None,
                input_tokens: None,
                output_tokens: None,
                cost_usd: None,
            };
            Ok(requests.iter().map(answer).collect())
        }
        async fn translate_partial(
            &self,
            requests: &[TranslationRequest],
            successes: &mut Vec<TranslationResult>,
        ) -> Option<Vec<(String, LocustError)>> {
            if requests[0].source.starts_with("down") {
                let refuse = |request: &TranslationRequest| {
                    let error = LocustError::ProviderError(request.source.clone());
                    (request.entry_id.clone(), error)
                };
                return Some(requests.iter().map(refuse).collect());
            }
            if requests.len() <= 2 {
                return None;
            }
            successes.extend(self.translate(&requests[..2]).await.unwrap());
            let refuse = |request: &TranslationRequest| {
                let error = LocustError::ProviderError("returned status 503".into());
                (request.entry_id.clone(), error)
            };
            Some(requests[2..].iter().map(refuse).collect())
        }
        async fn estimate_cost(&self, _: usize, _: &str) -> Option<f64> {
            None
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    /// Answers each call as `answer` says for its number: after some seconds, with an error or not.
    struct Service {
        id: &'static str,
        calls: std::sync::atomic::AtomicU32,
        answer: fn(u32) -> (u64, Option<&'static str>),
    }

    #[async_trait::async_trait]
    impl TranslationProvider for Service {
        fn id(&self) -> &str {
            self.id
        }
        fn name(&self) -> &str {
            self.id
        }
        fn is_free(&self) -> bool {
            true
        }
        fn requires_api_key(&self) -> bool {
            false
        }
        async fn translate(
            &self,
            requests: &[TranslationRequest],
        ) -> Result<Vec<TranslationResult>> {
            let (seconds, error) = (self.answer)(self.calls.fetch_add(1, Ordering::SeqCst));
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            match error {
                Some(error) => Err(LocustError::ProviderError(error.into())),
                None => Ok(requests
                    .iter()
                    .map(|request| TranslationResult {
                        entry_id: request.entry_id.clone(),
                        translation: "ok".into(),
                        detected_source_lang: None,
                        provider: self.id.into(),
                        tokens_used: None,
                        input_tokens: None,
                        output_tokens: None,
                        cost_usd: None,
                    })
                    .collect()),
            }
        }
        async fn estimate_cost(&self, _: usize, _: &str) -> Option<f64> {
            None
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    fn service(id: &'static str, answer: fn(u32) -> (u64, Option<&'static str>)) -> Arc<Service> {
        Arc::new(Service {
            id,
            calls: 0.into(),
            answer,
        })
    }

    /// One batch of one row, as the manager sends it.
    async fn ask(service: &Arc<Service>, retry: &RetryConfig) -> Result<ProviderCall> {
        let request = TranslationRequest {
            entry_id: "row".into(),
            source: "Hello".into(),
            source_lang: "en".into(),
            target_lang: "es".into(),
            context: None,
            glossary_hint: None,
        };
        let cancel = CancellationToken::new();
        call_provider(service.clone(), &[request], retry, &cancel).await
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_local_model_can_finish_its_batch() {
        for (id, answers) in [
            ("ollama", true),
            ("lmstudio", true),
            ("argos", true),
            ("splitting", false),
        ] {
            let slow = service(id, |_| (400, None));
            let call = ask(&slow, &RetryConfig::default()).await;
            assert_eq!(call.is_ok(), answers, "{id}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_that_takes_too_long_keeps_the_first_reason() {
        let blocked = service("splitting", |call| match call {
            0 => (1, Some("Google Translate rate limit")),
            _ => (400, None),
        });
        let error = ask(&blocked, &RetryConfig::default()).await.err().unwrap();
        assert!(error.to_string().contains("rate limit"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_gives_up_a_service_that_is_gone() {
        let gone = service("ollama", |_| (0, Some("Ollama connection failed: refused")));
        let retry = RetryConfig::default();
        let start = tokio::time::Instant::now();
        for _ in 0..1250 {
            let error = ask(&gone, &retry.clone()).await.err().unwrap();
            assert!(error.to_string().contains("connection failed"), "{error}");
        }
        assert!(start.elapsed() < SILENCE_LIMIT + Duration::from_secs(10));
        // The next run asks again.
        let calls = gone.calls.load(Ordering::SeqCst);
        assert!(ask(&gone, &RetryConfig::default()).await.is_err());
        assert_eq!(gone.calls.load(Ordering::SeqCst), calls + 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_goes_on_after_one_long_call() {
        // The server stops after 16 minutes of work, and three batches fail until it is back.
        let slow = service("ollama", |call| match call {
            0 => (960, Some("Ollama connection failed: reset")),
            1..=8 => (0, Some("Ollama connection failed: refused")),
            _ => (0, None),
        });
        let retry = RetryConfig::default();
        for answers in [false, false, false, true] {
            assert_eq!(ask(&slow, &retry).await.is_ok(), answers);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_goes_on_after_an_interruption() {
        // Three attempts for each batch: the fifth answers, and so does every second one
        // after it. The others need ten minutes to fail.
        let shaky = service("ollama", |call| match call {
            12 => (0, None),
            call if call > 12 && call % 4 == 0 => (0, None),
            call if call > 12 => (200, Some("Ollama connection failed: refused")),
            _ => (0, Some("Ollama connection failed: refused")),
        });
        let retry = RetryConfig::default();
        let mut answered = 0;
        for _ in 0..40 {
            answered += u32::from(ask(&shaky, &retry).await.is_ok());
        }
        assert_eq!(answered, 18);
    }

    /// Otherwise the user only learns that every row failed.
    #[tokio::test(start_paused = true)]
    async fn a_batch_without_any_answer_says_why() {
        for reason in ["down: returned status 456", "down: returned status 503"] {
            let requests: Vec<_> = (0..3)
                .map(|index| TranslationRequest {
                    entry_id: format!("row-{index}"),
                    source: reason.into(),
                    source_lang: "en".into(),
                    target_lang: "es".into(),
                    context: None,
                    glossary_hint: None,
                })
                .collect();
            let outcome = call_provider(
                Arc::new(SplittingProvider),
                &requests,
                &RetryConfig::default(),
                &CancellationToken::new(),
            )
            .await;
            let error = outcome.err().expect("no row was translated");
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_rest_of_a_split_batch_can_be_one_whole_request() {
        for (last, expected_failures) in [("fine", vec![]), ("refused", vec!["row-2"])] {
            let requests: Vec<_> = ["fine", "fine", last]
                .iter()
                .enumerate()
                .map(|(index, source)| TranslationRequest {
                    entry_id: format!("row-{index}"),
                    source: (*source).into(),
                    source_lang: "en".into(),
                    target_lang: "es".into(),
                    context: None,
                    glossary_hint: None,
                })
                .collect();
            let call = call_provider(
                Arc::new(SplittingProvider),
                &requests,
                &RetryConfig::default(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(call.attempts, 2, "{last}");
            assert_eq!(call.failed_ids, expected_failures, "{last}");
            assert_eq!(call.results.len(), 3 - expected_failures.len(), "{last}");
            assert!(call.partial && call.error.is_none(), "{last}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_attempts_follow_the_envelope_status() {
        for (message, expected_attempts) in [
            (
                "OpenAI returned status 400 Bad Request: max_tokens must be <= 500",
                1,
            ),
            (
                "OpenAI returned status 503 Service Unavailable: request_id=401abc",
                3,
            ),
        ] {
            let attempts = std::sync::atomic::AtomicU32::new(0);
            let result: Result<()> = with_retry(&RetryConfig::default(), || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async { Err(LocustError::ProviderError(message.into())) }
            })
            .await;
            assert!(result.is_err());
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                expected_attempts,
                "{message}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_model_gets_three_minutes_to_answer() {
        let answer_after = |seconds| async move {
            with_retry(&RetryConfig::default(), || async move {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                Ok("Hola")
            })
            .await
        };
        assert_eq!(answer_after(170).await.unwrap(), "Hola");
        let error = answer_after(190).await.unwrap_err().to_string();
        assert!(error.contains("deadline exceeded"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn initial_rate_limit_queue_does_not_consume_http_deadline() {
        let provider = Arc::new(MockProvider::new());
        let limiter = Arc::new(RateLimiter::new(1));
        let request = TranslationRequest {
            entry_id: "rate".into(),
            source: "Hello".into(),
            source_lang: "en".into(),
            target_lang: "es".into(),
            context: None,
            glossary_hint: None,
        };
        let cancel = CancellationToken::new();
        for _ in 0..2 {
            call_provider_with_limiter(
                provider.clone(),
                std::slice::from_ref(&request),
                &RetryConfig::default(),
                &cancel,
                limiter.clone(),
            )
            .await
            .unwrap();
        }
        assert_eq!(provider.call_count.load(Ordering::SeqCst), 2);
    }
}
