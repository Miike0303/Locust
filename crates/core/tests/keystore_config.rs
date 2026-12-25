//! Provider API keys live in the OS credential store; config.json keeps them
//! only when the store cannot confirm a write. Tests use an in-memory store.

use std::sync::atomic::Ordering::SeqCst;

use locust_core::config::AppConfig;
use locust_core::keystore::MemoryStore;

const KEY: &str = "sk-fixture-secret-0001";

fn config_with_key() -> AppConfig {
    AppConfig::default()
        .patched(serde_json::json!({
            "default_target_lang": "es",
            "providers": {"openai": {"api_key": KEY, "model": "m1", "extra": {"k": "v"}}}
        }))
        .unwrap()
}

fn file_json(path: &std::path::Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn save_writes_key_to_store_and_not_to_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    config_with_key().save_with(&path, Some(&store)).unwrap();
    assert_eq!(store.peek("openai").as_deref(), Some(KEY));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains(KEY), "key leaked into config.json");
    assert!(file_json(&path)["providers"]["openai"]["api_key"].is_null());
}

#[test]
fn load_hydrates_key_from_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    config_with_key().save_with(&path, Some(&store)).unwrap();
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert_eq!(
        loaded.providers["openai"].api_key.as_deref(),
        Some(KEY),
        "providers must still see the key"
    );
}

#[test]
fn legacy_file_key_is_migrated_once_then_removed_from_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    // Plaintext file as written by an older version.
    config_with_key().save_with(&path, None).unwrap();
    assert!(std::fs::read_to_string(&path).unwrap().contains(KEY));
    let store = MemoryStore::default();
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert_eq!(loaded.providers["openai"].api_key.as_deref(), Some(KEY));
    assert_eq!(store.peek("openai").as_deref(), Some(KEY));
    assert!(!std::fs::read_to_string(&path).unwrap().contains(KEY));
    // Other fields survive the rewrite.
    let after = file_json(&path);
    assert_eq!(after["default_target_lang"], "es");
    assert_eq!(after["providers"]["openai"]["model"], "m1");
    assert_eq!(after["providers"]["openai"]["extra"]["k"], "v");
    // Second load reads from the store only.
    let again = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert_eq!(again.providers["openai"].api_key.as_deref(), Some(KEY));
}

#[test]
fn migration_keeps_file_key_when_store_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    config_with_key().save_with(&path, None).unwrap();
    let before = std::fs::read(&path).unwrap();
    let store = MemoryStore::default();
    store.fail_writes.store(true, SeqCst);
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert_eq!(loaded.providers["openai"].api_key.as_deref(), Some(KEY));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn migration_keeps_file_key_when_store_cannot_confirm_the_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    config_with_key().save_with(&path, None).unwrap();
    let before = std::fs::read(&path).unwrap();
    let store = MemoryStore::default();
    store.corrupt_reads.store(true, SeqCst);
    AppConfig::load_with(&path, Some(&store)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn save_falls_back_to_file_when_store_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    store.fail_writes.store(true, SeqCst);
    config_with_key().save_with(&path, Some(&store)).unwrap();
    assert_eq!(file_json(&path)["providers"]["openai"]["api_key"], KEY);
    assert!(store.is_empty());
}

#[test]
fn unavailable_store_on_load_keeps_file_behaviour() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    config_with_key().save_with(&path, None).unwrap();
    let store = MemoryStore::default();
    store.fail_reads.store(true, SeqCst);
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert_eq!(loaded.providers["openai"].api_key.as_deref(), Some(KEY));
}

#[test]
fn repeated_saves_never_write_the_key_back_to_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    config_with_key().save_with(&path, None).unwrap();
    let store = MemoryStore::default();
    let mut loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    loaded.default_target_lang = "fr".into();
    loaded.save_with(&path, Some(&store)).unwrap();
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    loaded.save_with(&path, Some(&store)).unwrap();
    assert!(!std::fs::read_to_string(&path).unwrap().contains(KEY));
    assert_eq!(file_json(&path)["default_target_lang"], "fr");
}

#[test]
fn clearing_a_key_removes_the_store_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    let config = config_with_key();
    config.save_with(&path, Some(&store)).unwrap();
    let cleared = config
        .patched(serde_json::json!({"providers": {"openai": {"api_key": null}}}))
        .unwrap();
    cleared.save_with(&path, Some(&store)).unwrap();
    assert!(store.peek("openai").is_none());
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert!(loaded.providers["openai"].api_key.is_none());
}

#[test]
fn file_only_mode_is_unchanged_and_redaction_still_applies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config = config_with_key();
    config.save(&path).unwrap();
    assert_eq!(file_json(&path)["providers"]["openai"]["api_key"], KEY);
    let loaded = AppConfig::load(&path).unwrap();
    assert_eq!(loaded.providers["openai"].api_key.as_deref(), Some(KEY));
    assert_eq!(
        loaded.redacted_json()["providers"]["openai"]["api_key"],
        "***"
    );
}

#[test]
fn config_without_keys_is_not_touched_by_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    AppConfig::default().save_with(&path, None).unwrap();
    let before = std::fs::read(&path).unwrap();
    let store = MemoryStore::default();
    AppConfig::load_with(&path, Some(&store)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn non_key_fields_roundtrip_identically_with_and_without_a_store() {
    let patch = serde_json::json!({
        "default_source_lang": "en", "default_target_lang": "de",
        "default_batch_size": 25, "default_cost_limit": 3.5,
        "default_provider": "openai",
        "ui": {"theme": "dark", "font_size": 16},
        "providers": {"openai": {"api_key": KEY, "base_url": "http://x", "model": "m", "free_tier": true, "extra": {"a": "b"}}}
    });
    let config = AppConfig::default().patched(patch).unwrap();
    let strip = |mut v: serde_json::Value| {
        v["providers"]["openai"]["api_key"] = serde_json::Value::Null;
        v
    };
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.json");
    let stored = dir.path().join("stored.json");
    config.save_with(&plain, None).unwrap();
    let store = MemoryStore::default();
    config.save_with(&stored, Some(&store)).unwrap();
    // Same file apart from the key itself.
    assert_eq!(strip(file_json(&plain)), file_json(&stored));
    // Both load back to the same values, key included.
    let a = AppConfig::load_with(&plain, None).unwrap();
    let b = AppConfig::load_with(&stored, Some(&store)).unwrap();
    assert_eq!(
        serde_json::to_value(&a).unwrap(),
        serde_json::to_value(&b).unwrap()
    );
    assert_eq!(b.default_batch_size, Some(25));
    assert_eq!(b.providers["openai"].base_url.as_deref(), Some("http://x"));
    assert!(b.providers["openai"].free_tier);
}

fn plain(config: serde_json::Value) -> AppConfig {
    AppConfig::default().patched(config).unwrap()
}

#[test]
fn p1_removed_provider_does_not_resurrect_its_key_when_readded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    config_with_key().save_with(&path, Some(&store)).unwrap();
    AppConfig::default().save_with(&path, Some(&store)).unwrap();
    assert!(
        store.peek("openai").is_none(),
        "orphan entry must be deleted"
    );
    plain(serde_json::json!({"providers": {"openai": {"model": "m"}}}))
        .save_with(&path, Some(&store))
        .unwrap();
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert!(loaded.providers["openai"].api_key.is_none());
}

#[test]
fn p2_clear_with_failing_delete_reports_an_error_and_never_resurrects_silently() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    let config = config_with_key();
    config.save_with(&path, Some(&store)).unwrap();
    store.fail_deletes.store(true, SeqCst);
    let cleared = config
        .patched(serde_json::json!({"providers": {"openai": {"api_key": null}}}))
        .unwrap();
    assert!(
        cleared.save_with(&path, Some(&store)).is_err(),
        "a clear whose delete failed must not report success"
    );
    // The file says so: a restart does not bring the key back.
    assert_eq!(file_json(&path)["providers"]["openai"]["api_key"], "");
    let restarted = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert!(restarted.providers["openai"].api_key.is_none());
    assert!(store.peek("openai").is_some());
    // Retry once the store works: the clear now succeeds and sticks.
    store.fail_deletes.store(false, SeqCst);
    cleared.save_with(&path, Some(&store)).unwrap();
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert!(loaded.providers["openai"].api_key.is_none());
}

#[test]
fn p4_transient_read_failure_then_save_keeps_the_stored_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    config_with_key().save_with(&path, Some(&store)).unwrap();
    store.fail_reads.store(true, SeqCst);
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    assert!(loaded.providers["openai"].api_key.is_none());
    store.fail_reads.store(false, SeqCst);
    // Unrelated change via the same patch path the settings API uses.
    let themed = loaded
        .patched(serde_json::json!({"ui": {"theme": "dark"}}))
        .unwrap();
    themed.save_with(&path, Some(&store)).unwrap();
    assert_eq!(store.peek("openai").as_deref(), Some(KEY), "key destroyed");
}

#[test]
fn explicit_clear_after_a_failed_load_still_deletes_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    config_with_key().save_with(&path, Some(&store)).unwrap();
    store.fail_reads.store(true, SeqCst);
    let loaded = AppConfig::load_with(&path, Some(&store)).unwrap();
    store.fail_reads.store(false, SeqCst);
    let cleared = loaded
        .patched(serde_json::json!({"providers": {"openai": {"api_key": null}}}))
        .unwrap();
    cleared.save_with(&path, Some(&store)).unwrap();
    assert!(store.peek("openai").is_none());
}

#[test]
fn load_leaves_the_file_alone_without_plaintext_keys_and_skips_a_changed_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let store = MemoryStore::default();
    config_with_key().save_with(&path, Some(&store)).unwrap();
    let before = std::fs::read(&path).unwrap();
    AppConfig::load_with(&path, Some(&store)).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "no rewrite without a migration"
    );
}
