pub mod antigravity;
pub mod argos;
pub mod claude;
pub mod deepl;
mod error_sanitizer;
pub mod google;
mod halves;
mod http_error;
pub mod mock;
mod model_policy;
pub mod ollama;
pub mod openai;
pub mod retry;
mod token_prices;
pub mod xai_oauth;

use std::collections::HashSet;
use std::sync::Arc;

use locust_core::config::AppConfig;
use locust_core::translation::ProviderRegistry;
use serde::{Deserialize, Serialize};

/// Metadata for providers registered only when `config.providers[id].api_key` is set.
/// Shared by `default_registry` and `list_providers_for_api` so listing cannot drift.
pub struct KeyGatedProviderDef {
    pub id: &'static str,
    pub name: &'static str,
    pub is_free: bool,
    /// OpenAI-compatible endpoint defaults (`base_url`, `model`); `None` for native providers.
    pub compatible_defaults: Option<(&'static str, &'static str)>,
}

pub const KEY_GATED_PROVIDERS: &[KeyGatedProviderDef] = &[
    KeyGatedProviderDef {
        id: "deepl",
        name: "DeepL",
        is_free: false,
        compatible_defaults: None,
    },
    KeyGatedProviderDef {
        id: "openai",
        name: "OpenAI",
        is_free: false,
        compatible_defaults: None,
    },
    KeyGatedProviderDef {
        id: "claude",
        name: "Claude",
        is_free: false,
        compatible_defaults: None,
    },
    KeyGatedProviderDef {
        id: "deepseek",
        name: "DeepSeek",
        is_free: false,
        compatible_defaults: Some(("https://api.deepseek.com", "deepseek-v4-flash")),
    },
    KeyGatedProviderDef {
        id: "grok",
        name: "Grok (xAI)",
        is_free: false,
        compatible_defaults: Some(("https://api.x.ai", "grok-4.6")),
    },
    KeyGatedProviderDef {
        id: "gemini",
        name: "Google Gemini",
        is_free: false,
        compatible_defaults: Some((
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "gemini-2.5-flash",
        )),
    },
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoverableProviderInfo {
    pub id: String,
    pub name: String,
    pub is_free: bool,
    pub requires_api_key: bool,
    pub configured: bool,
}

/// Registered providers plus unconfigured key-gated catalog entries for GET /api/providers.
pub fn list_providers_for_api(reg: &ProviderRegistry) -> Vec<DiscoverableProviderInfo> {
    let mut out: Vec<DiscoverableProviderInfo> = reg
        .list()
        .into_iter()
        .map(|p| DiscoverableProviderInfo {
            id: p.id,
            name: p.name,
            is_free: p.is_free,
            requires_api_key: p.requires_api_key,
            configured: true,
        })
        .collect();

    let registered: HashSet<String> = out.iter().map(|p| p.id.clone()).collect();
    for def in KEY_GATED_PROVIDERS {
        if registered.contains(def.id) {
            continue;
        }
        out.push(DiscoverableProviderInfo {
            id: def.id.to_string(),
            name: def.name.to_string(),
            is_free: def.is_free,
            requires_api_key: true,
            configured: false,
        });
    }
    out
}

/// Remove the spaces and the last slash of each address. An empty one is the default.
fn with_clean_addresses(config: &AppConfig) -> AppConfig {
    let mut config = config.clone();
    for provider in config.providers.values_mut() {
        let address = provider.base_url.take().unwrap_or_default();
        let address = address.trim().trim_end_matches('/');
        provider.base_url = Some(address.to_string()).filter(|address| !address.is_empty());
    }
    config
}

pub fn default_registry(config: &AppConfig) -> ProviderRegistry {
    let config = &with_clean_addresses(config);
    let mut reg = ProviderRegistry::new();
    let mut register = |provider: Arc<dyn locust_core::translation::TranslationProvider>| {
        reg.register(model_policy::configure(provider, &config.model_overrides));
    };

    // Always register Google Translate (free, no API key needed)
    register(Arc::new(google::GoogleTranslateProvider::new()));

    // Mock provider for testing pipelines without hitting any service
    register(Arc::new(mock::MockProvider));

    // Register Argos if configured or use defaults
    if let Some(pc) = config.get_provider_config("argos") {
        let base_url = pc
            .base_url
            .clone()
            .unwrap_or_else(|| "http://localhost:5000".to_string());
        register(Arc::new(argos::ArgosProvider::new(base_url)));
    } else {
        register(Arc::new(argos::ArgosProvider::default()));
    }

    // Register DeepL if API key is configured
    if let Some(pc) = config.get_provider_config("deepl") {
        if let Some(ref api_key) = pc.api_key {
            register(Arc::new(deepl::DeepLProvider::new(
                api_key.clone(),
                pc.free_tier,
            )));
        }
    }

    // Register OpenAI if API key is configured
    if let Some(pc) = config.get_provider_config("openai") {
        if let Some(ref api_key) = pc.api_key {
            register(Arc::new(openai::OpenAiProvider::new(
                api_key.clone(),
                pc.model.clone(),
                pc.base_url.clone(),
            )));
        }
    }

    // Register Claude if API key is configured
    if let Some(pc) = config.get_provider_config("claude") {
        if let Some(ref api_key) = pc.api_key {
            register(Arc::new(claude::ClaudeProvider::new(
                api_key.clone(),
                pc.model.clone(),
                pc.base_url.clone(),
            )));
        }
    }

    // Register OpenAI-compatible API providers when an API key is configured.
    for def in KEY_GATED_PROVIDERS {
        let Some((default_url, default_model)) = def.compatible_defaults else {
            continue;
        };
        if let Some(pc) = config.get_provider_config(def.id) {
            if let Some(ref api_key) = pc.api_key {
                register(Arc::new(openai::OpenAiProvider::compatible(
                    def.id.to_string(),
                    def.name.to_string(),
                    api_key.clone(),
                    pc.base_url
                        .clone()
                        .unwrap_or_else(|| default_url.to_string()),
                    pc.model
                        .clone()
                        .unwrap_or_else(|| default_model.to_string()),
                )));
            }
        }
    }

    // Grok via SuperGrok/Premium+ subscription — registered once the user
    // has logged in with `locust auth grok`.
    if xai_oauth::load_tokens().is_some() {
        let model = config
            .get_provider_config("grok-sub")
            .and_then(|pc| pc.model.clone());
        register(Arc::new(xai_oauth::GrokSubscriptionProvider::new(model)));
    }

    // The CLI owns subscription login; discovery never spawns it or reads tokens.
    let antigravity_config = config.get_provider_config("antigravity");
    if antigravity::find_executable(antigravity_config).is_some() {
        register(Arc::new(antigravity::AntigravityProvider::new(
            antigravity_config,
        )));
    }

    // Any other config entry with a base_url is treated as a custom
    // OpenAI-compatible endpoint (vLLM, OpenRouter, self-hosted, ...).
    const KEYLESS_IDS: [&str; 7] = [
        "google",
        "mock",
        "argos",
        "lmstudio",
        "ollama",
        "grok-sub",
        "antigravity",
    ];
    for (id, pc) in &config.providers {
        if KEYLESS_IDS.contains(&id.as_str()) || KEY_GATED_PROVIDERS.iter().any(|def| def.id == id)
        {
            continue;
        }
        if let Some(ref base_url) = pc.base_url {
            register(Arc::new(openai::OpenAiProvider::compatible(
                id.clone(),
                format!("{} (custom endpoint)", id),
                pc.api_key.clone().unwrap_or_else(|| "none".to_string()),
                base_url.clone(),
                pc.model.clone().unwrap_or_else(|| "default".to_string()),
            )));
        }
    }

    // Register LM Studio if configured or use defaults (OpenAI-compatible local API)
    if let Some(pc) = config.get_provider_config("lmstudio") {
        register(Arc::new(openai::OpenAiProvider::lm_studio(
            pc.base_url.clone(),
            pc.model.clone(),
        )));
    } else {
        register(Arc::new(openai::OpenAiProvider::lm_studio(None, None)));
    }

    // Register Ollama if configured or use defaults
    if let Some(pc) = config.get_provider_config("ollama") {
        register(Arc::new(ollama::OllamaProvider::new(
            pc.base_url.clone(),
            pc.model.clone(),
        )));
    } else {
        register(Arc::new(ollama::OllamaProvider::default()));
    }

    reg
}

#[cfg(test)]
mod tests {
    use super::*;
    use locust_core::config::ProviderConfig;

    #[tokio::test]
    async fn model_policy_registry_uses_resolved_models() {
        let config = AppConfig::default().patched(serde_json::json!({
            "providers": {
                "openai": {"api_key": "fixture", "model": "fixture-model"},
                "custom": {"base_url": "http://127.0.0.1:1", "model": "fixture-model"}
            },
            "model_overrides": {
                "openai": {"fixture-model": {"input_usd_per_million": 2, "output_usd_per_million": 6}},
                "custom": {"fixture-model": {"context_window": 1000}}
            }
        })).unwrap();
        let reg = default_registry(&config);
        let provider = reg.get("openai").unwrap();
        assert_eq!(provider.effective_model(), Some("fixture-model"));
        assert!(provider.model_policy().is_some());
        assert_eq!(provider.estimate_cost(100, "es").await, Some(0.00104));
        let custom = reg.get("custom").unwrap();
        assert_eq!(custom.effective_model(), Some("fixture-model"));
        assert_eq!(custom.model_policy().unwrap().context_window, Some(1000));
        assert_eq!(custom.estimate_cost(100, "es").await, None);
    }

    #[test]
    fn a_provider_with_an_address_is_registered_once() {
        let mut config = AppConfig::default();
        let mut ids: Vec<String> = default_registry(&config)
            .list()
            .into_iter()
            .map(|provider| provider.id)
            .collect();
        ids.extend(KEY_GATED_PROVIDERS.iter().map(|def| def.id.to_string()));
        ids.push("custom".into());
        for id in &ids {
            let settings = ProviderConfig {
                api_key: Some("fixture".into()),
                base_url: Some("http://127.0.0.1:1".into()),
                model: None,
                free_tier: false,
                extra: Default::default(),
            };
            config.providers.insert(id.clone(), settings);
        }
        let mut registered: Vec<String> = default_registry(&config)
            .list()
            .into_iter()
            .map(|provider| provider.id)
            .collect();
        registered.sort();
        ids.sort();
        ids.dedup();
        assert_eq!(registered, ids);
    }

    /// The settings keep an address that was cleared as an empty text.
    #[tokio::test]
    async fn an_address_may_end_with_a_slash_or_be_empty() {
        let server = httpmock::MockServer::start();
        let tags = server.mock(|when, then| {
            when.path("/api/tags");
            then.status(200)
                .json_body(serde_json::json!({"models": [{"name": "llama3.2"}]}));
        });
        let config = AppConfig::default()
            .patched(serde_json::json!({"providers": {
                "ollama": {"base_url": format!(" {}/ ", server.base_url())},
                "argos": {"base_url": " "},
                "custom": {"base_url": "", "model": "m"},
            }}))
            .unwrap();
        let reg = default_registry(&config);
        reg.get("ollama").unwrap().health_check().await.unwrap();
        tags.assert();
        assert!(reg.get("argos").is_some() && reg.get("custom").is_none());
        let addresses = |config: &AppConfig| {
            let config = with_clean_addresses(config);
            ["ollama", "argos", "custom"].map(|id| config.providers[id].base_url.clone())
        };
        assert_eq!(addresses(&config), [Some(server.base_url()), None, None]);
    }

    #[test]
    fn list_providers_for_api_includes_unconfigured_key_gated_catalog() {
        let reg = default_registry(&AppConfig::default());
        let list = list_providers_for_api(&reg);

        let deepl = list
            .iter()
            .find(|p| p.id == "deepl")
            .expect("deepl should be discoverable without a key");
        assert_eq!(
            deepl,
            &DiscoverableProviderInfo {
                id: "deepl".to_string(),
                name: "DeepL".to_string(),
                is_free: false,
                requires_api_key: true,
                configured: false,
            }
        );

        assert!(
            list.iter().any(|p| p.id == "mock" && p.configured),
            "registered providers stay configured=true"
        );
    }

    #[test]
    fn list_providers_for_api_marks_key_gated_provider_configured_when_registered() {
        let mut config = AppConfig::default();
        config.providers.insert(
            "deepl".to_string(),
            ProviderConfig {
                api_key: Some("test-key".to_string()),
                base_url: None,
                model: None,
                free_tier: false,
                extra: std::collections::HashMap::new(),
            },
        );
        let reg = default_registry(&config);
        let list = list_providers_for_api(&reg);

        let deepl_entries: Vec<_> = list.iter().filter(|p| p.id == "deepl").collect();
        assert_eq!(deepl_entries.len(), 1, "deepl must not be duplicated");
        assert!(deepl_entries[0].configured);
        assert!(deepl_entries[0].requires_api_key);
    }
}
