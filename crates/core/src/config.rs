use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::keystore::SecretStore;
use crate::model_policy::ModelOverrides;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub providers: HashMap<String, ProviderConfig>,
    /// Optional policies keyed by provider ID, then exact effective model name.
    #[serde(default)]
    pub model_overrides: ModelOverrides,
    #[serde(default)]
    pub default_provider: Option<String>,
    #[serde(default = "default_source_lang")]
    pub default_source_lang: String,
    #[serde(default = "default_target_lang")]
    pub default_target_lang: String,
    /// None selects provider tuning; non-legacy numeric settings remain explicit.
    #[serde(default, deserialize_with = "deserialize_default_batch_size")]
    pub default_batch_size: Option<usize>,
    #[serde(default)]
    pub default_cost_limit: Option<f64>,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub recent_projects: Vec<RecentProject>,
    /// Providers whose stored key could not be read at load time. Their
    /// in-memory `api_key` is "unknown", not "cleared": saving must leave the
    /// stored key alone unless the user explicitly sets or clears it.
    #[serde(skip)]
    key_unknown: std::collections::BTreeSet<String>,
}

fn default_source_lang() -> String {
    "ja".to_string()
}
fn default_target_lang() -> String {
    "en".to_string()
}

fn deserialize_default_batch_size<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Older configs always saved the factory default 40, even without a user choice.
    Ok(Option::<usize>::deserialize(deserializer)?.filter(|&batch| batch != 40))
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            providers: HashMap::new(),
            model_overrides: ModelOverrides::new(),
            default_provider: None,
            default_source_lang: "ja".to_string(),
            default_target_lang: "en".to_string(),
            default_batch_size: None,
            default_cost_limit: None,
            ui: UiConfig::default(),
            recent_projects: Vec::new(),
            key_unknown: Default::default(),
        }
    }
}

fn unreadable_existing_file() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "existing configuration is unreadable or invalid; repair it before saving",
    )
}

impl AppConfig {
    /// Load the configuration. In a process that enabled the OS credential
    /// store (default profile only) API keys are read from it, and a key still
    /// present in the file is migrated into it once.
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with(path, crate::keystore::global_store_for(path))
    }

    /// Persist the configuration, keeping API keys in the credential store when
    /// one is active and confirms the write.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_with(path, crate::keystore::global_store_for(path))
    }

    /// This configuration with what changed in its file since it was loaded:
    /// another Locust, or the person, may have written there. Without a file
    /// nothing changed. A damaged file is an error, as when saving.
    pub fn reloaded(&self, path: &Path) -> Result<Self> {
        self.reloaded_with(path, crate::keystore::global_store_for(path))
    }

    pub fn reloaded_with(&self, path: &Path, store: Option<&dyn SecretStore>) -> Result<Self> {
        let present = path.is_file();
        let loaded = Self::load_with(path, store);
        // Looked at twice: a file that is gone meanwhile reads as the defaults.
        if !present || !path.is_file() {
            return Ok(self.clone());
        }
        let mut fresh = loaded.map_err(|_| unreadable_existing_file())?;
        // A credential store that does not answer now does not take a key that is
        // in use, unless the endpoint in the file is another one.
        for id in std::mem::take(&mut fresh.key_unknown) {
            let used = self
                .providers
                .get(&id)
                .filter(|used| used.api_key.as_deref().is_some_and(|key| !key.is_empty()));
            match (fresh.providers.get_mut(&id), used) {
                (Some(provider), Some(used)) if used.base_url == provider.base_url => {
                    provider.api_key = used.api_key.clone();
                }
                _ => {
                    fresh.key_unknown.insert(id);
                }
            }
        }
        Ok(fresh)
    }

    pub fn load_with(path: &Path, store: Option<&dyn SecretStore>) -> Result<Self> {
        let bytes_before = std::fs::read(path).ok();
        let mut config = Self::read_file(path)?;
        let Some(store) = store else {
            return Ok(config);
        };
        let mut migrated = false;
        let mut all_confirmed = true;
        for (id, provider) in config.providers.iter_mut() {
            match provider.api_key.as_deref().filter(|k| !k.is_empty()) {
                Some(key) => {
                    if store_confirms(store, id, key) {
                        migrated = true;
                    } else {
                        all_confirmed = false;
                        tracing::warn!(
                            provider = %id,
                            "credential store did not confirm the API key; it stays in config.json"
                        );
                    }
                }
                // An empty key in the file is one that was removed. It stays there
                // for the next load, also when another key leaves the file below.
                None if provider.api_key.is_some() => {}
                None => match store.get(id) {
                    Ok(found) => provider.api_key = found,
                    Err(_) => {
                        config.key_unknown.insert(id.clone());
                        tracing::warn!(
                            provider = %id,
                            "credential store unavailable; API key not loaded from it"
                        );
                    }
                },
            }
        }
        // Strip the file only for keys the store confirmed; keep the rest.
        // Rewrite only when a plaintext key was migrated, and only if the file
        // is still exactly what we read: a concurrent save wins and the
        // migration simply runs again on the next load.
        if migrated && std::fs::read(path).ok() != bytes_before {
            tracing::warn!("config.json changed during load; migration deferred");
        } else if migrated {
            let stripped = config.without_confirmed_keys(store);
            if let Err(error) = stripped.write_file(path) {
                tracing::warn!("could not remove migrated API keys from config.json: {error}");
            } else if !all_confirmed {
                tracing::warn!("some API keys remain in config.json (credential store failed)");
            }
        }
        for provider in config.providers.values_mut() {
            if provider.api_key.as_deref() == Some("") {
                provider.api_key = None;
            }
        }
        Ok(config)
    }

    pub fn save_with(&self, path: &Path, store: Option<&dyn SecretStore>) -> Result<()> {
        match store {
            None => self.write_file(path),
            Some(store) => {
                // Providers present in the current file but dropped from this
                // config: their stored key must not come back if re-added. The
                // delete runs after the file is written, so a failed write
                // never leaves the file listing providers whose keys are gone.
                let dropped: Vec<String> = Self::read_file(path)
                    .map(|existing| {
                        existing
                            .providers
                            .keys()
                            .filter(|id| !self.providers.contains_key(*id))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                // Keys cleared in this config. Like the dropped providers, they
                // are deleted from the store only after the file is written.
                let mut cleared: Vec<&String> = Vec::new();
                for (id, provider) in &self.providers {
                    if provider.api_key.as_deref().is_none_or(str::is_empty) {
                        if self.key_unknown.contains(id) {
                            continue; // never loaded: unknown, not cleared
                        }
                        cleared.push(id);
                    } else if let Some(key) = provider.api_key.as_deref() {
                        if !store_confirms(store, id, key) {
                            tracing::warn!(
                                provider = %id,
                                "credential store did not confirm the API key; it stays in config.json"
                            );
                        }
                    }
                }
                // The file says which keys were removed for as long as the store may
                // still have them: a load must not bring them back.
                let mut written = self.without_confirmed_keys(store);
                for id in &cleared {
                    if !matches!(store.get(id), Ok(None)) {
                        if let Some(provider) = written.providers.get_mut(*id) {
                            provider.api_key = Some(String::new());
                        }
                    }
                }
                let removed_before: Vec<String> = Self::read_file(path)
                    .map(|existing| {
                        existing
                            .providers
                            .into_iter()
                            .filter(|(_, provider)| provider.api_key.as_deref() == Some(""))
                            .map(|(id, _)| id)
                            .collect()
                    })
                    .unwrap_or_default();
                written.write_file(path)?;
                // An explicit clear must reach the store; if it cannot, fail so
                // the key does not silently come back on the next load.
                for id in cleared {
                    if store.delete(id).is_err() {
                        if removed_before.contains(id) {
                            tracing::warn!(provider = %id, "could not remove a removed API key from credential store");
                            continue;
                        }
                        return Err(std::io::Error::other(format!(
                            "the settings were saved, but the API key for provider '{id}' could not be removed from the credential store; try again"
                        ))
                        .into());
                    }
                }
                for id in &dropped {
                    if store.delete(id).is_err() {
                        tracing::warn!(provider = %id, "could not remove API key of a removed provider from credential store");
                    }
                }
                Ok(())
            }
        }
    }

    /// Copy for the file: drop each key whose stored value matches. A failed
    /// read-back means the key stays in the file.
    fn without_confirmed_keys(&self, store: &dyn SecretStore) -> Self {
        let mut copy = self.clone();
        for (id, provider) in copy.providers.iter_mut() {
            if let Some(key) = provider.api_key.as_deref().filter(|k| !k.is_empty()) {
                if matches!(store.get(id), Ok(Some(stored)) if stored == key) {
                    provider.api_key = None;
                }
            }
        }
        copy
    }

    fn read_file(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => {
                let value: serde_json::Value = serde_json::from_str(&contents)?;
                if !value.is_object() {
                    return Err(anyhow::anyhow!("configuration must be a JSON object").into());
                }
                let config: AppConfig = serde_json::from_value(value)?;
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn write_file(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        for policy in self
            .model_overrides
            .values()
            .flat_map(|models| models.values())
        {
            policy.validate()?;
        }
        let json = serde_json::to_vec_pretty(self)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let parent = parent.canonicalize()?;
        let name = path.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "configuration path has no filename",
            )
        })?;
        crate::patch::zipsec::ensure_no_links(&parent, Path::new(name))?;
        let target = parent.join(name);
        let permissions = match std::fs::symlink_metadata(&target) {
            Ok(meta) if !meta.is_file() || meta.permissions().readonly() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "configuration destination is not a writable regular file",
                )
                .into());
            }
            Ok(meta) => {
                // Defaults loaded after a read failure must never overwrite a
                // damaged file that may still contain recoverable credentials.
                Self::read_file(&target).map_err(|_| unreadable_existing_file())?;
                Some(meta.permissions())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let stage = crate::patch::stream::StagingDir::create_prepared(&parent)?;
        let mut file = stage.create_file("config.json")?;
        // The file can hold API keys: on Unix every save is owner-only, even
        // when an older file was world-readable. Elsewhere keep the attributes.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = permissions;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(not(unix))]
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        // Keep the old generation readable until the complete new one replaces
        // it. Do not truncate credentials in place or rename the old file away.
        std::fs::rename(stage.child("config.json"), target)?;
        Ok(())
    }

    /// Public UI representation. Never echo stored API keys in save responses.
    pub fn redacted_json(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).expect("AppConfig is serializable");
        if let Some(providers) = value.get_mut("providers").and_then(|v| v.as_object_mut()) {
            for provider in providers.values_mut() {
                if provider
                    .get("api_key")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty())
                {
                    provider["api_key"] = "***".into();
                }
            }
        }
        value
    }

    /// Merge a UI partial without turning a redacted credential into a new key.
    /// Omitted provider fields stay intact; null/empty API keys explicitly clear.
    pub fn patched(&self, mut partial: serde_json::Value) -> Result<Self> {
        if !partial.is_object() {
            return Err(anyhow::anyhow!("configuration update must be an object").into());
        }
        let mut key_unknown = self.key_unknown.clone();
        if let Some(providers) = partial.get_mut("providers").and_then(|v| v.as_object_mut()) {
            for (id, provider) in providers.iter_mut() {
                if provider.get("api_key").and_then(|v| v.as_str()) == Some("***") {
                    if let Some(fields) = provider.as_object_mut() {
                        fields.remove("api_key");
                    }
                }
                // A key must never follow a changed endpoint: a patch that
                // changes base_url keeps the stored key only when it brings a
                // new one. The masked value is not a new key.
                if let Some(new_url) = provider.get("base_url") {
                    let normalize = |v: Option<&str>| {
                        v.map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    };
                    let current = normalize(
                        self.providers
                            .get(id)
                            .and_then(|existing| existing.base_url.as_deref()),
                    );
                    if normalize(new_url.as_str()) != current {
                        let brings_new_key = provider
                            .get("api_key")
                            .and_then(|v| v.as_str())
                            .is_some_and(|k| !k.is_empty());
                        if !brings_new_key {
                            if let Some(fields) = provider.as_object_mut() {
                                fields.insert("api_key".into(), serde_json::Value::Null);
                            }
                        }
                    }
                }
                // An explicit api_key (set or clear) resolves the unknown state.
                if provider.get("api_key").is_some() {
                    key_unknown.remove(id);
                }
            }
        }
        fn merge(current: &mut serde_json::Value, partial: serde_json::Value) {
            if let (Some(current), Some(partial)) = (current.as_object_mut(), partial.as_object()) {
                for (key, value) in partial {
                    merge(
                        current
                            .entry(key.clone())
                            .or_insert(serde_json::Value::Null),
                        value.clone(),
                    );
                }
            } else {
                *current = partial;
            }
        }
        let mut value = serde_json::to_value(self)?;
        merge(&mut value, partial);
        let mut next: Self = serde_json::from_value(value)?;
        next.key_unknown = key_unknown;
        Ok(next)
    }

    /// Persistent state root. A nonempty LOCUST_DATA_DIR selects an isolated
    /// profile for portable installs, automated checks, and parallel instances.
    pub fn config_dir() -> PathBuf {
        if let Some(path) = std::env::var_os("LOCUST_DATA_DIR").filter(|p| !p.is_empty()) {
            return PathBuf::from(path);
        }
        #[cfg(target_os = "windows")]
        {
            dirs::data_local_dir()
                .map(|p| p.join("project-locust"))
                .unwrap_or_else(|| PathBuf::from(".project-locust"))
        }
        #[cfg(target_os = "macos")]
        {
            dirs::data_dir()
                .map(|p| p.join("project-locust"))
                .unwrap_or_else(|| PathBuf::from(".project-locust"))
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            dirs::config_dir()
                .map(|p| p.join("project-locust"))
                .unwrap_or_else(|| PathBuf::from(".project-locust"))
        }
    }

    pub fn default_path() -> PathBuf {
        Self::config_dir().join("config.json")
    }

    /// Remember a project for Welcome → Recents.
    ///
    /// `path` is always the **game folder** (inject / pack root).
    /// When `database_path` is `Some`, reopening must call open-db with that
    /// file — never extract against the game path alone (pivoted projects).
    /// Dedupes by database path when set, otherwise by game path among
    /// extract-style entries only so a pivot and its source can coexist.
    pub fn add_recent_project(
        &mut self,
        path: PathBuf,
        name: String,
        format_id: String,
        database_path: Option<PathBuf>,
    ) {
        match &database_path {
            Some(db) => {
                self.recent_projects
                    .retain(|p| p.database_path.as_ref() != Some(db));
            }
            None => {
                self.recent_projects
                    .retain(|p| !(p.path == path && p.database_path.is_none()));
            }
        }
        self.recent_projects.insert(
            0,
            RecentProject {
                path,
                name,
                format_id,
                last_opened: Utc::now(),
                database_path,
            },
        );
        self.recent_projects.truncate(10);
    }

    pub fn get_provider_config(&self, provider_id: &str) -> Option<&ProviderConfig> {
        self.providers.get(provider_id)
    }
}

/// Write the key and read it back; only an exact match counts as stored.
fn store_confirms(store: &dyn SecretStore, account: &str, key: &str) -> bool {
    store.set(account, key).is_ok() && matches!(store.get(account), Ok(Some(s)) if s == key)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub free_tier: bool,
    #[serde(default)]
    pub extra: HashMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UiConfig {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_font_size")]
    pub font_size: u8,
    #[serde(default = "default_show_source")]
    pub show_source_column: bool,
    #[serde(default = "default_row_height")]
    pub table_row_height: u8,
}

fn default_theme() -> String {
    "system".to_string()
}
fn default_font_size() -> u8 {
    14
}
fn default_show_source() -> bool {
    true
}
fn default_row_height() -> u8 {
    36
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "system".to_string(),
            font_size: 14,
            show_source_column: true,
            table_row_height: 36,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecentProject {
    /// Game folder (inject / pack root). Never a `.locust.db` alone.
    pub path: PathBuf,
    pub name: String,
    pub format_id: String,
    pub last_opened: DateTime<Utc>,
    /// When set, Welcome reopens via open-db (no extract/merge).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_path: Option<PathBuf>,
}

impl PartialEq for AppConfig {
    fn eq(&self, other: &Self) -> bool {
        self.default_source_lang == other.default_source_lang
            && self.default_target_lang == other.default_target_lang
            && self.default_batch_size == other.default_batch_size
            && self.default_cost_limit == other.default_cost_limit
            && self.default_provider == other.default_provider
            && self.ui.theme == other.ui.theme
            && self.ui.font_size == other.ui.font_size
            && self.model_overrides == other.model_overrides
            && self.providers.len() == other.providers.len()
            && self.recent_projects.len() == other.recent_projects.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_update(policy: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"model_overrides": {"fixture-provider": {"exact-model": policy}}})
    }

    #[test]
    fn model_policy_rejects_invalid_json_before_config_mutation() {
        let directory = tempdir();
        let path = directory.path().join("config.json");
        let config = AppConfig::default().patched(serde_json::json!({
            "providers": {"fixture-provider": {"api_key": "fixture-key", "extra": {"counter": "7"}}}
        })).unwrap();
        config.save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let snapshot = serde_json::to_value(&config).unwrap();
        let invalid_path = directory.path().join("invalid.json");
        std::fs::write(&invalid_path, "{}").unwrap();
        for invalid in [
            serde_json::json!({"context_window": 0}),
            serde_json::json!({"context_window": -1}),
            serde_json::json!({"context_window": 1.5}),
            serde_json::json!({"context_window": 1.0}),
            serde_json::json!({"context_window": 18446744073709551616.0}),
            serde_json::json!({"context_window": "100"}),
            serde_json::json!({"input_usd_per_million": 1}),
            serde_json::json!({"output_usd_per_million": 1}),
            serde_json::json!({"input_usd_per_million": -1, "output_usd_per_million": 0}),
            serde_json::json!({"input_usd_per_million": 0, "output_usd_per_million": -1}),
            serde_json::json!({"input_usd_per_million": "NaN", "output_usd_per_million": 0}),
            serde_json::json!({"input_usd_per_million": 0, "output_usd_per_million": null}),
        ] {
            let mut update = policy_update(invalid.clone());
            update["providers"] = serde_json::json!({"fixture-provider": {
                "api_key": "replacement-fixture-key", "extra": {"counter": "8"}
            }});
            let result = config.patched(update).and_then(|next| next.save(&path));
            assert!(result.is_err(), "accepted invalid policy: {invalid}");
            assert_eq!(serde_json::to_value(&config).unwrap(), snapshot);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);

            std::fs::write(&invalid_path, policy_update(invalid).to_string()).unwrap();
            assert!(AppConfig::load(&invalid_path).is_err());
        }
    }

    #[test]
    fn model_policy_roundtrip_partial_merge_and_null_reset() {
        let directory = tempdir();
        let path = directory.path().join("config.json");
        let policy = serde_json::json!({
            "context_window": 1, "input_usd_per_million": 0.0, "output_usd_per_million": 2.5
        });
        let config = AppConfig::default().patched(serde_json::json!({
            "providers": {"fixture-provider": {"api_key": "fixture-key", "model": "exact-model", "extra": {"counter": "7"}}},
            "model_overrides": {"fixture-provider": {"exact-model": policy, "other": {"context_window": 2}}},
            "default_batch_size": 40, "unknown_setting": true
        })).unwrap();
        config.save(&path).unwrap();
        let loaded = AppConfig::load(&path).unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap()["model_overrides"]["fixture-provider"]
                ["exact-model"],
            policy
        );
        let public = loaded.redacted_json();
        assert_eq!(public["providers"]["fixture-provider"]["api_key"], "***");
        let next = loaded.patched(serde_json::json!({
            "providers": public["providers"],
            "model_overrides": {"fixture-provider": {"exact-model": {"context_window": null, "input_usd_per_million": 3}}}
        })).unwrap();
        let saved = serde_json::to_value(&next).unwrap();
        let updated = &saved["model_overrides"]["fixture-provider"]["exact-model"];
        assert!(updated["context_window"].is_null());
        assert_eq!(updated["input_usd_per_million"], 3.0);
        assert_eq!(updated["output_usd_per_million"], 2.5);
        assert_eq!(
            saved["model_overrides"]["fixture-provider"]["other"]["context_window"],
            2
        );
        assert_eq!(
            next.providers["fixture-provider"].api_key.as_deref(),
            Some("fixture-key")
        );
        assert_eq!(next.providers["fixture-provider"].extra["counter"], "7");
        assert_eq!(next.default_batch_size, None);
        assert!(next
            .patched(policy_update(
                serde_json::json!({"input_usd_per_million": null})
            ))
            .is_err());
        let reset = next
            .patched(policy_update(serde_json::json!({
                "input_usd_per_million": null, "output_usd_per_million": null
            })))
            .unwrap();
        reset.save(&path).unwrap();
        let reloaded = AppConfig::load(&path).unwrap();
        assert_eq!(
            serde_json::to_value(&reset).unwrap(),
            serde_json::to_value(reloaded).unwrap()
        );
    }

    #[test]
    fn model_policy_programmatic_invalid_save_leaves_no_mutation() {
        use crate::model_policy::{lookup_model_policy, ModelPolicy};

        let directory = tempdir();
        let path = directory.path().join("config.json");
        let mut config = AppConfig::default().patched(serde_json::json!({
            "providers": {"fixture-provider": {"api_key": "fixture-key", "extra": {"counter": "7"}}}
        })).unwrap();
        config.save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for policy in [
            ModelPolicy {
                context_window: Some(0),
                ..Default::default()
            },
            ModelPolicy {
                input_usd_per_million: Some(1.0),
                ..Default::default()
            },
            ModelPolicy {
                input_usd_per_million: Some(f64::NAN),
                output_usd_per_million: Some(0.0),
                ..Default::default()
            },
            ModelPolicy {
                input_usd_per_million: Some(0.0),
                output_usd_per_million: Some(f64::INFINITY),
                ..Default::default()
            },
            ModelPolicy {
                input_usd_per_million: Some(f64::NEG_INFINITY),
                output_usd_per_million: Some(0.0),
                ..Default::default()
            },
        ] {
            config.model_overrides.insert(
                "fixture-provider".into(),
                HashMap::from([("exact-model".into(), policy)]),
            );
            assert!(lookup_model_policy(
                &config.model_overrides,
                "fixture-provider",
                "exact-model"
            )
            .is_none());
            assert!(config.save(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
            let missing = directory.path().join("not-created/config.json");
            assert!(config.save(&missing).is_err());
            assert!(!missing.parent().unwrap().exists());
        }
    }

    #[test]
    fn model_policy_empty_defaults_and_integer_boundary_roundtrip() {
        use crate::model_policy::lookup_model_policy;

        let directory = tempdir();
        let path = directory.path().join("config.json");
        for policy in [
            serde_json::json!({}),
            serde_json::json!({"context_window": null}),
        ] {
            let config = AppConfig::default().patched(policy_update(policy)).unwrap();
            assert!(lookup_model_policy(
                &config.model_overrides,
                "fixture-provider",
                "exact-model"
            )
            .is_none());
        }
        assert!(lookup_model_policy(
            &AppConfig::default().model_overrides,
            "fixture-provider",
            "exact-model"
        )
        .is_none());
        let config = AppConfig::default()
            .patched(policy_update(
                serde_json::json!({"context_window": u64::MAX}),
            ))
            .unwrap();
        config.save(&path).unwrap();
        assert_eq!(
            AppConfig::load(&path).unwrap().model_overrides["fixture-provider"]["exact-model"]
                .context_window,
            Some(u64::MAX)
        );
        // Unrelated unknown settings and provider fields retain serde's legacy ignore behavior.
        let config = config
            .patched(
                serde_json::json!({"unknown": true, "providers": {"other": {"unknown": true}}}),
            )
            .unwrap();
        assert!(config.providers.contains_key("other"));
    }

    #[test]
    fn provider_translation_defaults_migrate_legacy_batch_size() {
        let directory = tempdir();
        let path = directory.path().join("config.json");
        for saved in [
            serde_json::json!({}),
            serde_json::json!({"default_batch_size": null}),
            serde_json::json!({"default_batch_size": 40}),
        ] {
            let deserialized: AppConfig = serde_json::from_value(saved.clone()).unwrap();
            assert_eq!(deserialized.default_batch_size, None);
            std::fs::write(&path, saved.to_string()).unwrap();
            let loaded = AppConfig::load(&path).unwrap();
            assert_eq!(loaded.default_batch_size, None);
            loaded.save(&path).unwrap();
            let resaved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert!(resaved["default_batch_size"].is_null());
            assert_eq!(AppConfig::load(&path).unwrap().default_batch_size, None);
        }
    }

    #[test]
    fn provider_translation_defaults_preserve_explicit_batch_settings() {
        let directory = tempdir();
        let path = directory.path().join("config.json");
        for batch in [10, 39, 41, 200] {
            let config: AppConfig =
                serde_json::from_value(serde_json::json!({"default_batch_size": batch})).unwrap();
            assert_eq!(config.default_batch_size, Some(batch));
            config.save(&path).unwrap();
            let loaded = AppConfig::load(&path).unwrap();
            assert_eq!(loaded.default_batch_size, Some(batch));
            assert_eq!(
                serde_json::to_value(loaded).unwrap()["default_batch_size"],
                batch
            );
        }
    }

    fn tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("locust_cfg_")
            .tempdir()
            .unwrap()
    }

    #[test]
    fn redacted_provider_updates_preserve_keys_and_other_provider_fields() {
        let config = AppConfig::default().patched(serde_json::json!({
            "providers": {
                "xai": { "api_key": "fixture-key-one", "model": "before", "free_tier": false, "extra": {"setting": "1"} },
                "second": { "api_key": "fixture-key-two", "free_tier": false }
            }
        })).unwrap();
        let mut public = config.redacted_json();
        assert!(!public.to_string().contains("fixture-key"));
        public["providers"]["xai"]["model"] = "after".into();
        let next = config
            .patched(serde_json::json!({ "providers": public["providers"] }))
            .unwrap();
        assert_eq!(
            next.providers["xai"].api_key.as_deref(),
            Some("fixture-key-one")
        );
        assert_eq!(
            next.providers["second"].api_key.as_deref(),
            Some("fixture-key-two")
        );
        let partial = next
            .patched(serde_json::json!({ "providers": {"xai": {"model": "third"}} }))
            .unwrap();
        assert_eq!(partial.providers["xai"].model.as_deref(), Some("third"));
        assert_eq!(partial.providers["xai"].extra["setting"], "1");
        assert!(partial.providers.contains_key("second"));
        let cleared = partial
            .patched(serde_json::json!({ "providers": {"xai": {"api_key": null}} }))
            .unwrap();
        assert!(cleared.providers["xai"].api_key.is_none());
        assert!(partial.patched(serde_json::json!([])).is_err());
    }

    #[test]
    fn changing_base_url_drops_the_stored_key_unless_a_new_key_comes_with_it() {
        let config = AppConfig::default()
            .patched(serde_json::json!({
                "providers": {"openai": {
                    "api_key": "fixture-key-one", "base_url": "https://api.example.test/v1"
                }}
            }))
            .unwrap();
        // The masked value never counts as a new key.
        let stolen = config
            .patched(serde_json::json!({
                "providers": {"openai": {"api_key": "***", "base_url": "https://attacker.test/v1"}}
            }))
            .unwrap();
        assert!(stolen.providers["openai"].api_key.is_none());
        assert_eq!(
            stolen.providers["openai"].base_url.as_deref(),
            Some("https://attacker.test/v1")
        );
        // A patch with only a new base_url also drops the key.
        let only_url = config
            .patched(serde_json::json!({
                "providers": {"openai": {"base_url": "https://attacker.test/v1"}}
            }))
            .unwrap();
        assert!(only_url.providers["openai"].api_key.is_none());
        // Clearing the base_url is a change as well.
        let cleared = config
            .patched(serde_json::json!({"providers": {"openai": {"base_url": null}}}))
            .unwrap();
        assert!(cleared.providers["openai"].api_key.is_none());
        // A new key in the same patch is kept.
        let rekeyed = config
            .patched(serde_json::json!({
                "providers": {"openai": {"api_key": "fixture-key-two", "base_url": "https://other.test/v1"}}
            }))
            .unwrap();
        assert_eq!(
            rekeyed.providers["openai"].api_key.as_deref(),
            Some("fixture-key-two")
        );
        // An unchanged base_url (the UI sends it back with every save) keeps the key.
        let same = config
            .patched(serde_json::json!({
                "providers": {"openai": {
                    "api_key": "***", "base_url": "https://api.example.test/v1", "model": "m"
                }}
            }))
            .unwrap();
        assert_eq!(
            same.providers["openai"].api_key.as_deref(),
            Some("fixture-key-one")
        );
    }

    #[test]
    fn dropped_provider_keys_are_deleted_only_after_the_file_is_written() {
        use crate::keystore::MemoryStore;
        let directory = tempdir();
        let path = directory.path().join("config.json");
        let store = MemoryStore::default();
        let both = AppConfig::default()
            .patched(serde_json::json!({"providers": {
                "keep": {"api_key": "fixture-key-keep"}, "drop": {"api_key": "fixture-key-drop"}
            }}))
            .unwrap();
        both.save_with(&path, Some(&store)).unwrap();
        assert_eq!(store.peek("drop").as_deref(), Some("fixture-key-drop"));
        let only_keep = {
            let mut next = both.clone();
            next.providers.remove("drop");
            next
        };
        // A failing write (read-only destination) must leave every stored key.
        let old = std::fs::metadata(&path).unwrap().permissions();
        let mut readonly = old.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&path, readonly).unwrap();
        assert!(only_keep.save_with(&path, Some(&store)).is_err());
        std::fs::set_permissions(&path, old).unwrap();
        assert_eq!(store.peek("drop").as_deref(), Some("fixture-key-drop"));
        assert_eq!(store.peek("keep").as_deref(), Some("fixture-key-keep"));
        // A successful write removes the dropped provider's key.
        only_keep.save_with(&path, Some(&store)).unwrap();
        assert!(store.peek("drop").is_none());
        assert_eq!(store.peek("keep").as_deref(), Some("fixture-key-keep"));
        // A failing delete after the write is only a warning.
        let again = both.clone();
        again.save_with(&path, Some(&store)).unwrap();
        store
            .fail_deletes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        only_keep.save_with(&path, Some(&store)).unwrap();
    }

    #[test]
    fn a_configuration_is_read_again_before_it_is_changed() {
        use crate::keystore::MemoryStore;
        let directory = tempdir();
        let path = directory.path().join("config.json");
        let store = MemoryStore::default();
        let patch = |config: &AppConfig, value| config.patched(value).unwrap();
        let first = patch(
            &AppConfig::default(),
            serde_json::json!({"providers": {"openai": {"api_key": "fixture-key-a"}}}),
        );
        // Without a file there is nothing newer.
        let reloaded = first.reloaded_with(&path, Some(&store)).unwrap();
        assert!(reloaded.providers.contains_key("openai"));
        first.save_with(&path, Some(&store)).unwrap();

        // Another program adds a provider with its key.
        let other = AppConfig::load_with(&path, Some(&store)).unwrap();
        patch(
            &other,
            serde_json::json!({"providers": {"deepl": {"api_key": "fixture-key-b"}}}),
        )
        .save_with(&path, Some(&store))
        .unwrap();
        let next = patch(
            &first.reloaded_with(&path, Some(&store)).unwrap(),
            serde_json::json!({"default_target_lang": "fr"}),
        );
        next.save_with(&path, Some(&store)).unwrap();
        assert_eq!(store.peek("deepl").as_deref(), Some("fixture-key-b"));
        let saved = AppConfig::load_with(&path, Some(&store)).unwrap();
        assert_eq!(saved.default_target_lang, "fr");
        assert_eq!(saved.providers.len(), 2);

        // A store that does not answer does not take a key that is in use, but
        // the key does not follow an endpoint that was changed in the file.
        store
            .fail_reads
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let kept = saved.reloaded_with(&path, Some(&store)).unwrap();
        assert_eq!(
            kept.providers["deepl"].api_key.as_deref(),
            Some("fixture-key-b")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value["providers"]["deepl"]["base_url"] = "https://other.example.test".into();
        std::fs::write(&path, value.to_string()).unwrap();
        let moved = saved.reloaded_with(&path, Some(&store)).unwrap();
        assert!(moved.providers["deepl"].api_key.is_none());
        assert!(moved.key_unknown.contains("deepl"));

        // A damaged file stops the change.
        std::fs::write(&path, "{").unwrap();
        let error = saved.reloaded_with(&path, Some(&store)).unwrap_err();
        assert!(error.to_string().contains("repair it before saving"));
    }

    #[test]
    fn a_key_that_could_not_be_deleted_does_not_come_back_with_the_file() {
        use crate::keystore::MemoryStore;
        use std::sync::atomic::Ordering::SeqCst;
        let directory = tempdir();
        let path = directory.path().join("config.json");
        let store = MemoryStore::default();
        let config = AppConfig::default()
            .patched(serde_json::json!({"providers": {
                "openai": {"api_key": "fixture-key", "base_url": "https://api.example.test/v1"}
            }}))
            .unwrap();
        config.save_with(&path, Some(&store)).unwrap();
        let other = serde_json::json!({"providers": {"openai": {
            "api_key": "***", "base_url": "https://attacker.test/v1"
        }}});
        store.fail_deletes.store(true, SeqCst);
        let moved = config.patched(other.clone()).unwrap();
        assert!(moved.save_with(&path, Some(&store)).is_err());
        assert_eq!(store.peek("openai").as_deref(), Some("fixture-key"));
        // Neither another setting, nor the same change again, nor a restart
        // gives the key to the new endpoint.
        let key = |config: &AppConfig| config.providers["openai"].api_key.clone();
        for partial in [serde_json::json!({"ui": {"theme": "dark"}}), other] {
            let next = config
                .reloaded_with(&path, Some(&store))
                .unwrap()
                .patched(partial)
                .unwrap();
            assert!(key(&next).is_none());
            // The person knows already. Other settings can be saved.
            next.save_with(&path, Some(&store)).unwrap();
            assert!(store.peek("openai").is_some());
        }
        let restarted = AppConfig::load_with(&path, Some(&store)).unwrap();
        assert!(key(&restarted).is_none());
        // The next save that can delete it does.
        store.fail_deletes.store(false, SeqCst);
        restarted.save_with(&path, Some(&store)).unwrap();
        assert!(store.peek("openai").is_none());
        // A new key works as before.
        restarted
            .patched(serde_json::json!({"providers": {"openai": {"api_key": "fixture-new"}}}))
            .unwrap()
            .save_with(&path, Some(&store))
            .unwrap();
        let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
        assert_eq!(key(&loaded).as_deref(), Some("fixture-new"));
    }

    #[test]
    fn a_removed_key_stays_removed_when_another_one_leaves_the_file() {
        use crate::keystore::MemoryStore;
        use std::sync::atomic::Ordering::SeqCst;
        let directory = tempdir();
        let path = directory.path().join("config.json");
        let store = MemoryStore::default();
        let config = AppConfig::default()
            .patched(serde_json::json!({"providers": {
                "openai": {"api_key": "fixture-key", "base_url": "https://api.example.test/v1"},
                "deepl": {"api_key": "fixture-other"},
            }}))
            .unwrap();
        config.save_with(&path, Some(&store)).unwrap();
        // Nothing in the store works, so the other key goes to the file.
        for failing in [&store.fail_reads, &store.fail_writes, &store.fail_deletes] {
            failing.store(true, SeqCst);
        }
        let moved = serde_json::json!({"providers": {"openai": {
            "api_key": "***", "base_url": "https://attacker.test/v1"
        }}});
        let moved = config.patched(moved).unwrap();
        assert!(moved.save_with(&path, Some(&store)).is_err());
        let in_file = |id: &str| {
            let text = std::fs::read_to_string(&path).unwrap();
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            value["providers"][id]["api_key"].clone()
        };
        assert_eq!(in_file("deepl"), "fixture-other");
        assert_eq!(in_file("openai"), "");
        for failing in [&store.fail_reads, &store.fail_writes, &store.fail_deletes] {
            failing.store(false, SeqCst);
        }
        for _ in 0..2 {
            // The first load writes the file again without the other key.
            let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
            assert!(loaded.providers["openai"].api_key.is_none());
            assert_eq!(
                loaded.providers["deepl"].api_key.as_deref(),
                Some("fixture-other")
            );
            assert!(in_file("deepl").is_null());
            assert_eq!(in_file("openai"), "");
        }
    }

    #[test]
    fn a_cleared_key_is_deleted_from_the_store_only_after_the_file_is_written() {
        use crate::keystore::MemoryStore;
        let directory = tempdir();
        let path = directory.path().join("config.json");
        let store = MemoryStore::default();
        let config = AppConfig::default()
            .patched(serde_json::json!({"providers": {
                "openai": {"api_key": "fixture-key", "base_url": "https://api.example.test/v1"}
            }}))
            .unwrap();
        config.save_with(&path, Some(&store)).unwrap();
        // The base_url rule clears the key; the write fails, so the store keeps it.
        let moved = config
            .patched(serde_json::json!({"providers": {"openai": {
                "api_key": "***", "base_url": "https://attacker.test/v1"
            }}}))
            .unwrap();
        let old = std::fs::metadata(&path).unwrap().permissions();
        let mut readonly = old.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&path, readonly).unwrap();
        assert!(moved.save_with(&path, Some(&store)).is_err());
        std::fs::set_permissions(&path, old).unwrap();
        assert_eq!(store.peek("openai").as_deref(), Some("fixture-key"));
        // A successful save removes it.
        moved.save_with(&path, Some(&store)).unwrap();
        assert!(store.peek("openai").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn every_save_makes_the_config_file_owner_only_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempdir();
        let path = directory.path().join("config.json");
        let config = AppConfig::default()
            .patched(serde_json::json!({"providers": {"openai": {"api_key": "fixture-key"}}}))
            .unwrap();
        config.save_with(&path, None).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        config.save_with(&path, None).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            AppConfig::load_with(&path, None).unwrap().providers.len(),
            1
        );
    }

    #[test]
    fn failed_config_save_preserves_previous_bytes_and_cleans_owned_staging() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        AppConfig::default().save(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let permissions = std::fs::metadata(&path).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&path, readonly).unwrap();
        let next = AppConfig {
            default_target_lang: "es".into(),
            ..Default::default()
        };
        assert!(next.save(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::set_permissions(&path, permissions).unwrap();
        next.save(&path).unwrap();
        assert_eq!(AppConfig::load(&path).unwrap().default_target_lang, "es");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn config_readers_always_observe_a_complete_generation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        AppConfig::default().save(&path).unwrap();
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                for _ in 0..200 {
                    let bytes = std::fs::read(&path).unwrap();
                    let _: AppConfig = serde_json::from_slice(&bytes).unwrap();
                }
            });
            for count in 1..20 {
                AppConfig {
                    default_batch_size: Some(count),
                    ..Default::default()
                }
                .save(&path)
                .unwrap();
            }
            reader.join().unwrap();
        });
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn test_default_config_fields() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.default_source_lang, "ja");
        assert_eq!(cfg.default_target_lang, "en");
        assert_eq!(cfg.default_batch_size, None);
        assert!(cfg.default_provider.is_none());
        assert_eq!(cfg.ui.theme, "system");
        assert_eq!(cfg.ui.font_size, 14);
    }

    #[test]
    fn test_save_and_load_roundtrip() {
        let tmp_guard = tempdir();
        let tmp = tmp_guard.path().to_path_buf();
        let path = tmp.join("config.json");
        let cfg = AppConfig {
            default_source_lang: "ko".to_string(),
            default_batch_size: Some(20),
            ..Default::default()
        };
        cfg.save(&path).unwrap();
        let loaded = AppConfig::load(&path).unwrap();
        assert_eq!(loaded.default_source_lang, "ko");
        assert_eq!(loaded.default_batch_size, Some(20));
        assert_eq!(cfg, loaded);
    }

    #[test]
    fn test_load_missing_file_returns_default() {
        let cfg = AppConfig::load(Path::new("/tmp/nonexistent_locust_config.json")).unwrap();
        assert_eq!(cfg.default_source_lang, "ja");
    }

    #[test]
    fn test_load_invalid_json_returns_error() {
        let tmp_guard = tempdir();
        let tmp = tmp_guard.path().to_path_buf();
        let path = tmp.join("bad.json");
        std::fs::write(&path, "not json at all!!!").unwrap();
        assert!(AppConfig::load(&path).is_err());
    }

    #[test]
    fn config_save_preserves_unreadable_or_invalid_existing_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        for damaged in [
            b"{\"providers\":{\"grok\":{\"api_key\":\"secret".as_slice(),
            b"\xff\xfe\x80",
            b"[]",
        ] {
            std::fs::write(&path, damaged).unwrap();
            let error = AppConfig::default().save(&path).unwrap_err().to_string();
            assert!(error.contains("repair it before saving"));
            assert!(!error.contains("secret"));
            assert_eq!(std::fs::read(&path).unwrap(), damaged);
            assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn test_provider_config_roundtrip() {
        let tmp_guard = tempdir();
        let tmp = tmp_guard.path().to_path_buf();
        let path = tmp.join("config.json");
        let mut cfg = AppConfig::default();
        cfg.providers.insert(
            "deepl".to_string(),
            ProviderConfig {
                api_key: Some("sk-test-123".to_string()),
                base_url: None,
                model: None,
                free_tier: true,
                extra: HashMap::new(),
            },
        );
        cfg.save(&path).unwrap();
        let loaded = AppConfig::load(&path).unwrap();
        let pc = loaded.get_provider_config("deepl").unwrap();
        assert_eq!(pc.api_key, Some("sk-test-123".to_string()));
        assert!(pc.free_tier);
    }

    #[test]
    fn test_add_recent_project() {
        let mut cfg = AppConfig::default();
        cfg.add_recent_project(PathBuf::from("/a"), "A".into(), "json".into(), None);
        cfg.add_recent_project(PathBuf::from("/b"), "B".into(), "json".into(), None);
        cfg.add_recent_project(PathBuf::from("/c"), "C".into(), "json".into(), None);
        assert_eq!(cfg.recent_projects.len(), 3);
        assert_eq!(cfg.recent_projects[0].name, "C");
        assert_eq!(cfg.recent_projects[1].name, "B");
        assert_eq!(cfg.recent_projects[2].name, "A");
    }

    #[test]
    fn test_recent_projects_max_10() {
        let mut cfg = AppConfig::default();
        for i in 0..12 {
            cfg.add_recent_project(
                PathBuf::from(format!("/proj{}", i)),
                format!("P{}", i),
                "json".into(),
                None,
            );
        }
        assert_eq!(cfg.recent_projects.len(), 10);
    }

    #[test]
    fn test_recent_projects_deduplication() {
        let mut cfg = AppConfig::default();
        cfg.add_recent_project(PathBuf::from("/same"), "First".into(), "json".into(), None);
        cfg.add_recent_project(PathBuf::from("/same"), "Second".into(), "json".into(), None);
        assert_eq!(cfg.recent_projects.len(), 1);
        assert_eq!(cfg.recent_projects[0].name, "Second");
    }

    #[test]
    fn test_recent_pivot_coexists_with_source_game() {
        let mut cfg = AppConfig::default();
        let game = PathBuf::from("/game");
        cfg.add_recent_project(game.clone(), "Game".into(), "rpgmaker-mv".into(), None);
        cfg.add_recent_project(
            game.clone(),
            "Game-pivot".into(),
            "rpgmaker-mv".into(),
            Some(PathBuf::from("/game-pivot.locust.db")),
        );
        assert_eq!(cfg.recent_projects.len(), 2);
        assert_eq!(
            cfg.recent_projects[0].database_path.as_deref(),
            Some(Path::new("/game-pivot.locust.db"))
        );
        assert!(cfg.recent_projects[1].database_path.is_none());

        // Re-adding the same pivot replaces it, source stays.
        cfg.add_recent_project(
            game,
            "Game-pivot".into(),
            "rpgmaker-mv".into(),
            Some(PathBuf::from("/game-pivot.locust.db")),
        );
        assert_eq!(cfg.recent_projects.len(), 2);
        assert_eq!(cfg.recent_projects[0].name, "Game-pivot");
    }

    #[test]
    fn test_config_dir_is_absolute() {
        let dir = AppConfig::config_dir();
        assert!(dir.is_absolute());
    }

    #[test]
    fn test_save_creates_parent_dirs() {
        let tmp_guard = tempdir();
        let tmp = tmp_guard.path().to_path_buf();
        let path = tmp
            .join("deep")
            .join("nested")
            .join("dir")
            .join("config.json");
        let cfg = AppConfig::default();
        cfg.save(&path).unwrap();
        assert!(path.exists());
    }
}
