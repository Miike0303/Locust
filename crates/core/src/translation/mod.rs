mod batching;
mod cost_limit;
mod dialogue_window;
pub(crate) use dialogue_window::natural_cmp;
mod manager;
mod protection;
mod provider;
mod rate_limit;
mod retry;

pub use cost_limit::run_fallback_chain;
pub use manager::{load_pending_entries, unique_provider_chain, TranslationManager};
pub use protection::collapse_runaway_letters;
pub use provider::{
    bills_per_request, settings_cost_limit, LangPair, ProviderInfo, ProviderRegistry,
    TranslationOptions, TranslationOptionsRequest, TranslationProvider,
};
pub use rate_limit::{
    default_requests_per_minute, parse_retry_after, rate_limiter_for, requests_per_minute_for,
    GoogleRateStats, RateLimiter, GOOGLE_INITIAL_RPM, GOOGLE_MAX_RPM, GOOGLE_MIN_RPM,
};
pub use retry::{is_retryable, with_retry, RetryConfig};

#[cfg(test)]
mod tests;
