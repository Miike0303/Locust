use std::path::{Path, PathBuf};

use locust_core::config::AppConfig;
use locust_core::database::Database;

pub(crate) fn open_existing_project(path: &Path) -> anyhow::Result<Database> {
    require_existing_project(path)?;
    Database::open(path).map_err(|error| {
        // SQLite's own wording repeats three times through the cause chain.
        if error.to_string().contains("file is not a database") {
            anyhow::anyhow!(
                "not a Locust project database: {}. Select the .locust.db file created by `locust extract`.",
                path.display()
            )
        } else {
            error.into()
        }
    })
}

pub(crate) fn require_existing_project(path: &Path) -> anyhow::Result<()> {
    if !path.try_exists()? {
        anyhow::bail!(
            "project database not found: {}. Create it with `locust extract <game> -o \"{}\"`",
            path.display(),
            path.display()
        );
    }
    if path.metadata()?.is_dir() {
        anyhow::bail!("project database path is a directory: {}", path.display());
    }
    Ok(())
}

/// The name that the project has for a file typed as a path of its own, from
/// the current folder.
pub(crate) fn saved_file_name(db: &Database, file: PathBuf) -> anyhow::Result<PathBuf> {
    let known = db.get_string_facets()?.file_paths;
    if known.iter().any(|name| file.as_os_str() == name.as_str()) {
        return Ok(file);
    }
    let absolute = std::path::absolute(&file)?;
    let same = known.into_iter().find(|name| Path::new(name) == absolute);
    Ok(same.map_or(file, PathBuf::from))
}

/// Without the country: `es` and `es-MX` can share a project, the two Chinese
/// scripts cannot. None for anything but a language code, such as a name.
fn language_family(code: &str) -> Option<String> {
    let code = code.trim().to_ascii_lowercase().replace('_', "-");
    let mut parts = code.split('-');
    let primary = parts.next()?;
    if !matches!(primary.len(), 2 | 3) {
        return None;
    }
    let traditional =
        primary == "zh" && parts.any(|part| matches!(part, "tw" | "hk" | "mo" | "hant"));
    Some(if traditional { "zh-hant" } else { primary }.to_owned())
}

/// The language that the project is translated into, when it is not `target`: a
/// project holds one language, and a run for another one would mix both.
pub(crate) fn other_project_language(
    db: &Database,
    target: &str,
) -> anyhow::Result<Option<String>> {
    let stats = db.get_stats()?;
    if stats.translated + stats.reviewed + stats.approved == 0 {
        return Ok(None);
    }
    let wanted = language_family(target);
    // By family, the most recent first, with the texts of its runs.
    let mut held: Vec<(Option<String>, usize, String)> = Vec::new();
    for run in db.get_translation_runs()?.into_iter().rev() {
        if run.strings_translated == 0 {
            continue;
        }
        let family = language_family(&run.target_lang);
        match held.iter_mut().find(|(known, ..)| *known == family) {
            Some((_, texts, _)) => *texts += run.strings_translated,
            None => held.push((family, run.strings_translated, run.target_lang)),
        }
    }
    // A short run can be a mistake, and older texts can be gone: the target may
    // be the language of the last run or of most of the texts.
    let last = held.first().map(|(family, ..)| family.clone());
    let main = held.into_iter().rev().max_by_key(|(_, texts, _)| *texts);
    Ok(main
        .filter(|(family, ..)| {
            let known = family.is_some() && wanted.is_some();
            known && *family != wanted && last.as_ref() != Some(&wanted)
        })
        .map(|(.., language)| language))
}

/// Persistent backup root for inject / direct-inject. A nonempty
/// `LOCUST_BACKUP_ROOT` isolates tests or selects another volume; otherwise the
/// root follows `AppConfig::config_dir()`, including `LOCUST_DATA_DIR`.
pub(crate) fn locust_backup_root() -> PathBuf {
    #[cfg(test)]
    assert!(
        std::env::var_os("LOCUST_BACKUP_ROOT").is_some_and(|path| !path.is_empty())
            || std::env::var_os("LOCUST_DATA_DIR").is_some_and(|path| !path.is_empty()),
        "tests must set LOCUST_BACKUP_ROOT or LOCUST_DATA_DIR before selecting a backup root"
    );
    locust_core::backup::effective_backup_root()
}

pub(crate) fn format_observed_cost(amount: f64, complete: bool) -> String {
    if complete {
        format!("${amount:.4}")
    } else if amount > 0.0 {
        format!(">= ${amount:.4} (partial; total unknown)")
    } else {
        "Unknown (not reported)".into()
    }
}

pub(crate) fn format_duration(secs: f64) -> String {
    let s = secs as u64;
    if s >= 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{}s", s)
    }
}

pub(crate) fn load_config(path: &Option<PathBuf>) -> AppConfig {
    if let Some(path) = path.as_deref().filter(|path| !path.exists()) {
        eprintln!(
            "warning: config file {} not found; using the default settings",
            path.display()
        );
    }
    let path = path.clone().unwrap_or_else(AppConfig::default_path);
    AppConfig::load(&path).unwrap_or_else(|e| {
        eprintln!("warning: could not load config {}: {}", path.display(), e);
        AppConfig::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{EnvVarRestore, BACKUP_ROOT_LOCK};

    #[tokio::test]
    async fn backup_root_follows_data_dir_not_temp() {
        let _lock = BACKUP_ROOT_LOCK.lock().await;
        let _backup_root_restore = EnvVarRestore::capture("LOCUST_BACKUP_ROOT");
        let _data_dir_restore = EnvVarRestore::capture("LOCUST_DATA_DIR");
        let data_dir =
            std::env::temp_dir().join(format!("locust_cli_data_{}", uuid::Uuid::new_v4()));

        std::env::remove_var("LOCUST_BACKUP_ROOT");
        std::env::set_var("LOCUST_DATA_DIR", &data_dir);

        let expected = data_dir.join("backups");
        assert_eq!(locust_backup_root(), expected);
        assert_ne!(
            locust_backup_root(),
            std::env::temp_dir().join("locust_bak")
        );

        std::env::set_var("LOCUST_BACKUP_ROOT", "");
        assert_eq!(locust_backup_root(), expected);

        let override_root =
            std::env::temp_dir().join(format!("locust_cli_backup_{}", uuid::Uuid::new_v4()));
        std::env::set_var("LOCUST_BACKUP_ROOT", &override_root);
        assert_eq!(locust_backup_root(), override_root);
    }
}
