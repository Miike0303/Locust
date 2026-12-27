use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use walkdir::WalkDir;

use crate::backup::{BackupManager, RevisionOriginal};
use crate::database::{Database, EntryFilter, RecordedBackup};
use crate::error::{LocustError, Result};
use crate::language_code::validate_language_code;
use crate::models::{OutputMode, ProgressEvent, StringEntry};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum FormatStability {
    /// Extensively tested and reliable.
    Stable,
    /// Works but has known edge cases or limited testing.
    Experimental,
    /// Not yet functional — shown as "coming soon" in the UI.
    ComingSoon,
}

impl FormatStability {
    /// Wire / JSON value (`stable` | `experimental` | `comingsoon`).
    pub fn as_api_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Experimental => "experimental",
            Self::ComingSoon => "comingsoon",
        }
    }

    /// Human label for CLI tables and logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Experimental => "experimental",
            Self::ComingSoon => "coming soon",
        }
    }

    /// Sort key: usable formats first (stable → experimental → coming soon).
    pub fn rank(self) -> u8 {
        match self {
            Self::Stable => 0,
            Self::Experimental => 1,
            Self::ComingSoon => 2,
        }
    }
}

/// Extracted rows and diagnostics that do not require a row to carry them.
#[derive(Clone, Debug)]
pub struct Extraction {
    pub entries: Vec<StringEntry>,
    pub warnings: Vec<String>,
    /// Only a complete extraction authorizes removing saved rows absent here.
    /// A complete empty result therefore removes all saved rows of its format.
    pub complete: bool,
}

impl Extraction {
    /// Bound persisted/displayed diagnostics using the legacy warning ordering
    /// and limits. Completeness is independent of the presentation limit.
    pub fn bounded_warnings(&self) -> Vec<String> {
        let mut warnings = std::collections::BTreeSet::new();
        for message in self.warnings.iter().filter(|message| !message.is_empty()) {
            warnings.insert(message.chars().take(2048).collect::<String>());
            if warnings.len() >= 128 {
                break;
            }
        }
        if !self.complete && warnings.is_empty() {
            warnings
                .insert("Extraction is incomplete; missing saved entries were preserved.".into());
        }
        warnings.into_iter().collect()
    }
}

pub trait FormatPlugin: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn description(&self) -> &str {
        ""
    }
    fn supported_extensions(&self) -> &[&str];
    /// Validate the user's source selection before locks, backup, inventory,
    /// output reservation or writes. This is distinct from inject's copied
    /// destination (which may be a directory for a single-file source).
    fn validate_source(&self, _source: &Path) -> Result<()> {
        Ok(())
    }
    fn supported_modes(&self) -> Vec<OutputMode> {
        vec![OutputMode::Replace]
    }
    /// Indicates how reliable this format plugin is for production use.
    /// The UI uses this to label/hide formats appropriately.
    fn stability(&self) -> FormatStability {
        FormatStability::Stable
    }

    fn detect(&self, path: &Path) -> bool {
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let ext_lower = ext.to_lowercase();
            self.supported_extensions().iter().any(|supported| {
                let s = supported.strip_prefix('.').unwrap_or(supported);
                s.to_lowercase() == ext_lower
            })
        } else {
            false
        }
    }

    fn extract(&self, path: &Path) -> Result<Vec<StringEntry>>;

    /// Override to report incomplete extraction even when no rows are readable.
    /// Legacy plugins keep their extraction API and Unreal metadata diagnostics.
    fn extract_with_diagnostics(&self, path: &Path) -> Result<Extraction> {
        let entries = self.extract(path)?;
        let warnings = crate::project::extraction_warnings(&entries);
        Ok(Extraction {
            complete: warnings.is_empty(),
            entries,
            warnings,
        })
    }

    fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport>;

    /// Physical original needed for a row's revision proof. Container plugins
    /// may opt in to mapping a virtual member to its archive; the default keeps
    /// exact entry-file matching. Core still supplies only verified prior writes
    /// with a pristine counterpart, never arbitrary paths requested here.
    fn revision_original_path(&self, file_path: &Path) -> PathBuf {
        file_path.to_path_buf()
    }

    /// Retarget old source locators to a verified previous Direct result.
    /// Keys are files in the private current-game copy; values are their exact
    /// original backup readers. Core verifies the prior result and backup first;
    /// readers verify the exact bytes consumed against that immutable snapshot.
    /// Implementations may change only these transient entries, never either
    /// tree. Unsupported/ambiguous locators retain normal source-match checks.
    fn prepare_revision_entries(
        &self,
        _entries: &mut [StringEntry],
        _originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<()> {
        Ok(())
    }

    /// Whether a repeated Direct injection leaves the texts that have no translation
    /// any more as the previous one wrote them. Core then gives the plugin the
    /// original of those files.
    fn keeps_cleared_texts(&self) -> bool {
        false
    }

    /// Inject into a private Direct transaction copy using verified originals.
    /// Core has verified the previous output and pristine provenance; each
    /// reader additionally verifies the exact original bytes consumed. Binary
    /// plugins may rebuild from those bytes instead of retargeting locators.
    /// Only completed output may be written to `path`, never to the originals.
    fn inject_revision(
        &self,
        path: &Path,
        entries: &mut [StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<InjectionReport> {
        self.prepare_revision_entries(entries, originals)?;
        self.inject(path, entries)
    }

    /// Inject while the caller retains exclusive access to this selection.
    /// Plugins which acquire their own game lock must override this method and
    /// reuse the validated guard instead of acquiring a second lock.
    fn inject_under_lock(
        &self,
        path: &Path,
        entries: &[StringEntry],
        game_lock: &crate::patch::GameLock,
    ) -> Result<InjectionReport> {
        game_lock.validate_selection(path)?;
        self.inject(path, entries)
    }

    /// Whether a Direct injection creates files that the game did not have, and leaves
    /// texts in them that have no translation any more.
    fn keeps_generated_texts(&self) -> bool {
        false
    }

    /// Called after `inject_revision` when `keeps_generated_texts`. The files in
    /// `generated` came from Direct injections, not with the game. Take the
    /// translations out that `rows`, all rows of the project, no longer has. A
    /// transaction cannot remove a file, so it has to say what the game says without
    /// it. Returns the files that changed and the warnings: what cannot be read must
    /// not stop the injection.
    fn reset_generated_files(
        &self,
        _path: &Path,
        _rows: &[StringEntry],
        _generated: &[PathBuf],
    ) -> Result<(Vec<PathBuf>, Vec<String>)> {
        Ok(Default::default())
    }

    /// Whether the added language finds its lines by the text or the code that the
    /// game had when it was extracted. A Direct injection changes those.
    fn add_needs_original_scripts(&self) -> bool {
        false
    }

    fn inject_add(
        &self,
        _path: &Path,
        _lang: &str,
        _entries: &[StringEntry],
    ) -> Result<InjectionReport> {
        Err(LocustError::UnsupportedFormat(format!(
            "{} does not support Add mode",
            self.name()
        )))
    }

    /// Like `inject_add`, with the ids of the texts that had a translation once and
    /// have none now. An earlier injection of the language may have written them. The
    /// files in `created` came from such injections, not with the game.
    fn inject_add_again(
        &self,
        path: &Path,
        lang: &str,
        entries: &[StringEntry],
        _cleared: &HashSet<String>,
        _created: &HashSet<PathBuf>,
    ) -> Result<InjectionReport> {
        self.inject_add(path, lang, entries)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectionReport {
    /// Counts by reason; older plugins may leave this empty. Consumers must
    /// present the remainder as unclassified, never infer it means too long.
    #[serde(default)]
    pub skip_reasons: std::collections::BTreeMap<String, usize>,
    pub files_modified: usize,
    pub strings_written: usize,
    pub strings_skipped: usize,
    pub warnings: Vec<String>,
    /// Paths of every file this injection actually wrote. `locust patch`
    /// packs from this list (persisted per language in the project database)
    /// because entries only name where text was READ: for archive-based
    /// engines that diverges — Ren'Py rewrites `file_path` to the `.rpa`
    /// while injection writes loose `.rpy` files plus a generated
    /// `zzz_locust_translate.rpy` that extraction deliberately skips, so the
    /// written files can never become database entries.
    ///
    /// `serde(default)` keeps reports from older WASM plugins deserializable;
    /// they simply record nothing.
    #[serde(default)]
    pub files_written: Vec<PathBuf>,
}

impl InjectionReport {
    pub fn skip(&mut self, reason: &str, count: usize) {
        self.strings_skipped += count;
        *self.skip_reasons.entry(reason.to_string()).or_default() += count;
    }

    pub fn classify_remaining_skips(&mut self) {
        let classified: usize = self.skip_reasons.values().sum();
        if classified < self.strings_skipped {
            *self.skip_reasons.entry("unclassified".into()).or_default() +=
                self.strings_skipped - classified;
        }
    }
}

/// Result of [`inject_direct`] — shape compatible with MultiLangReport UI fields
/// plus backup path for the desktop/CLI tables.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectInjectReport {
    /// Always `"direct"`.
    pub mode: String,
    pub languages_processed: Vec<String>,
    pub languages_failed: Vec<(String, String)>,
    /// Retained backup, or empty when an unchanged run discarded its duplicate
    /// and there is no recorded original backup to show.
    pub backup_id: String,
    /// Backup associated with the files being packed, which can precede a no-op.
    #[serde(default)]
    pub pristine_backup_id: Option<String>,
    /// Absolute path of the retained backup. An unchanged run may show its
    /// previously recorded original, or None if it has none. A pre-write backup
    /// is still mandatory even when its redundant copy is discarded afterward.
    pub backup_path: Option<String>,
    pub files_modified: usize,
    pub strings_written: usize,
    pub strings_skipped: usize,
    pub warnings: Vec<String>,
    pub files_written: Vec<PathBuf>,
    /// Same injection stats under each language key (one inject pass).
    pub reports: HashMap<String, InjectionReport>,
    /// Per-key recording outcome — callers MUST surface the zero-write cases.
    pub outcomes: Vec<(String, RecordOutcome)>,
}

// Used only in the outside-root containment error: for direct mode that means
// the project db references files from a DIFFERENT copy of the game, so the
// unblocking advice is to inject against that copy — not to restore backups.
const DIRECT_RECORD_REMEDY: &str =
    "The project database references files outside this directory — it was likely \
     extracted from a DIFFERENT copy of the game (the one containing the file(s) \
     above). Run inject --direct against that game copy instead, with the same \
     -P project and language(s).";

const REPLACE_RECORD_REMEDY: &str =
    "The copied output does not contain these translations. Choose a new output \
     folder and re-run Replace with the same project database and language.";

#[cfg(test)]
std::thread_local! {
    static REPLACE_BEFORE_DEST_LOCK: std::cell::Cell<Option<fn(&Path)>> =
        const { std::cell::Cell::new(None) };
    static REPLACE_AFTER_DEST_LOCK: std::cell::Cell<Option<fn(&Path)>> =
        const { std::cell::Cell::new(None) };
    static DIRECT_REVISION_AFTER_VERIFY: std::cell::Cell<Option<fn(&Path)>> =
        const { std::cell::Cell::new(None) };
}

/// Inject translated strings **into the game tree in place**, create a backup
/// first, and record the injection for `locust patch` packing. Shared by CLI
/// `--direct`, HTTP, and the desktop app.
pub fn inject_direct(
    registry: &FormatRegistry,
    db: &Database,
    backup_manager: &BackupManager,
    game_path: &Path,
    format_id: &str,
    languages: &[String],
) -> Result<DirectInjectReport> {
    for language in languages {
        validate_language_code(language)?;
    }
    if languages.len() > 1 {
        return Err(LocustError::InjectionError(
            "one project database can inject only one target language per run; use a separate pivot/database for each target language"
                .into(),
        ));
    }
    let plugin = registry
        .get(format_id)
        .ok_or_else(|| LocustError::UnsupportedFormat(format!("format not found: {format_id}")))?;
    plugin.validate_source(game_path)?;

    let entries = db.get_entries(&EntryFilter::default())?;
    let cleared = match plugin.keeps_cleared_texts() {
        true => db.cleared_entries()?,
        false => Default::default(),
    };
    let mut untranslated = Vec::new();
    if plugin.keeps_cleared_texts() || plugin.keeps_generated_texts() {
        let blank = |e: &&StringEntry| e.translation.as_deref().is_none_or(str::is_empty);
        untranslated.extend(entries.iter().filter(blank).cloned());
    }
    let translated: Vec<_> = entries
        .into_iter()
        .filter(|e| e.translation.is_some())
        .collect();
    let translated = restore_physical_sources(entries_for_target(translated, game_path)?)?;
    let selected = game_path.canonicalize()?;
    let game_path = selected.as_path();

    let recording_root = if game_path.is_file() {
        game_path.parent().unwrap()
    } else {
        game_path
    };
    let (run, mut report, outcomes) = crate::injection_transaction::run_with_backup(
        game_path,
        format_id,
        languages.first().map(String::as_str),
        || prepare_direct_backup(db, backup_manager, game_path, recording_root, languages),
        |work, selected_copy, run| {
            let mut entries = entries_for_copy(translated, game_path, work)?;
            // Rows without a translation never stopped an injection. When their
            // files are not known, no file starts again from its original.
            let untranslated = untranslated_for_copy(untranslated, game_path, work).ok();
            inject_direct_revision(
                plugin,
                &mut entries,
                (untranslated.as_deref(), &cleared),
                backup_manager,
                recording_root,
                work,
                selected_copy,
                run,
            )
        },
        |report, run| {
            record_direct_injection(db, backup_manager, languages, recording_root, report, run)
        },
        |run, report, outcomes| {
            discard_direct_noop_backup(db, backup_manager, run, report, outcomes)
        },
    )?;
    if plugin.add_needs_original_scripts() && !report.files_written.is_empty() {
        let mut added =
            crate::injection_transaction::added_languages(recording_root).unwrap_or_default();
        added.retain(|language| !languages.contains(language));
        if !added.is_empty() {
            report.warnings.push(format!(
                "the game no longer shows all the text of the languages that were added to it ({}): \
                 they need its original text. To keep several languages, restore the backup from \
                 before the first Direct injection, saved games included, and use Add for each \
                 of them.",
                added.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    let pristine_backup_id = db
        .get_injection(languages.first().map(String::as_str))?
        .filter(|record| crate::database::paths_identical(&record.root, recording_root))
        .and_then(|record| record.pristine_backup.map(|backup| backup.id));
    let (backup_id, backup_path) = match run.report_backup {
        Some((id, path)) => (id, Some(path.display().to_string())),
        None => (String::new(), None),
    };

    let lang_keys: Vec<String> = if languages.is_empty() {
        vec!["(unspecified)".into()]
    } else {
        languages.to_vec()
    };
    let mut reports = HashMap::new();
    for lang in &lang_keys {
        reports.insert(lang.clone(), report.clone());
    }

    Ok(DirectInjectReport {
        mode: "direct".into(),
        languages_processed: lang_keys,
        languages_failed: vec![],
        backup_id,
        pristine_backup_id,
        backup_path,
        files_modified: report.files_modified,
        strings_written: report.strings_written,
        strings_skipped: report.strings_skipped,
        warnings: report.warnings.clone(),
        files_written: report.files_written.clone(),
        reports,
        outcomes,
    })
}

struct DirectBackupRun {
    entry: crate::backup::BackupEntry,
    prior: Option<DirectPriorMerge>,
    report_backup: Option<(String, PathBuf)>,
}

/// Called only for a completed, empty transaction while GameLock remains held.
fn discard_direct_noop_backup(
    db: &Database,
    manager: &BackupManager,
    run: &mut DirectBackupRun,
    report: &mut InjectionReport,
    outcomes: &[(String, RecordOutcome)],
) -> Result<()> {
    if outcomes.is_empty()
        || !outcomes.iter().all(|(_, outcome)| {
            matches!(
                outcome,
                RecordOutcome::KeptPrevious { .. } | RecordOutcome::NothingRecorded
            )
        })
    {
        return Ok(());
    }
    // Never prune other generations or infer that another language cannot use
    // this one. The new ID must remain unreferenced even in this project.
    for lang in db.list_recorded_langs()? {
        if db
            .get_injection(lang.as_deref())?
            .and_then(|r| r.pristine_backup)
            .is_some_and(|backup| backup.id == run.entry.id)
        {
            report.warnings.push(
                "unchanged injection backup retained because a recording references it".into(),
            );
            return Ok(());
        }
    }
    manager
        .ensure_redundant_backup(&run.entry)
        .map_err(|error| {
            LocustError::InjectionError(format!(
                "{error}; backup retained at {}",
                run.entry.path.display()
            ))
        })?;
    let retained = run
        .prior
        .as_ref()
        .and_then(|prior| prior.provenance.as_ref());
    let retained = retained
        .map(|backup| {
            let root = backup.storage_root.as_deref().unwrap_or(manager.root());
            Ok::<_, LocustError>((
                backup.id.clone(),
                std::path::absolute(root.join(&backup.id))?,
            ))
        })
        .transpose()?;
    // Even a partial deletion failure must not advertise a damaged duplicate
    // as a usable backup. Pack keeps its separately recorded original ID.
    run.report_backup = retained;
    match manager.delete_backup(&run.entry.id) {
        Ok(()) => report.warnings.push("unchanged injection: redundant new backup removed".into()),
        Err(error) => report.warnings.push(format!(
            "unchanged injection completed, but duplicate backup cleanup was incomplete at {}: {error}; inspect that directory before manual cleanup",
            run.entry.path.display()
        )),
    }
    Ok(())
}

/// Archive plugins keep the archive that they replace in a private folder beside
/// the new one. A translated copy does not need it: the selected game still has
/// that archive. Removes only files and folders that this injection created.
fn discard_previous_archives(
    report: &mut InjectionReport,
    staging: crate::patch::stream::TrackedStaging,
) {
    let parents: std::collections::HashSet<PathBuf> = report
        .files_written
        .iter()
        .filter_map(|file| file.parent()?.canonicalize().ok())
        .collect();
    let children = |folder: &Path| -> Vec<PathBuf> {
        let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).collect()
    };
    let mut private = Vec::new();
    for folder in parents.iter().flat_map(|parent| children(parent)) {
        if staging.owns_directory(&folder) {
            let mut files = children(&folder);
            files.retain(|file| staging.owns_file(file));
            private.push((folder, files));
        }
    }
    // Its open handles would keep the folders in use on Windows.
    drop(staging);
    for (folder, files) in private {
        for file in files {
            if std::fs::remove_file(&file).is_ok() {
                let removed = file.display().to_string();
                report
                    .warnings
                    .retain(|warning| !warning.contains(&removed));
            }
        }
        let _ = std::fs::remove_dir(folder); // only when it is empty
    }
}

struct DirectPriorMerge {
    files: Vec<PathBuf>,
    /// The recording names a later state of some files, which was undone.
    outdated: bool,
    provenance: Option<RecordedBackup>,
}

/// Put the original of the files with a cleared text into the private copy and out
/// of `originals`: the plugin writes the translations that are left into it. A file
/// stays as it is when its original is not known (`false`) or when one of its rows
/// was not read from it. Returns the files that changed and the warnings.
fn start_files_again(
    plugin: &dyn FormatPlugin,
    selection: &Path,
    files: Vec<(PathBuf, bool)>,
    rows: &[StringEntry],
    originals: &mut HashMap<PathBuf, crate::backup::RevisionOriginal>,
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    const LARGEST: u64 = 256 * 1024 * 1024; // the translated files stay in memory
    let (mut previous, mut kept, mut total) = (HashMap::new(), Vec::new(), 0);
    for (file, known) in files {
        total += std::fs::metadata(&file)?.len();
        if !known || total > LARGEST {
            kept.push(file);
            continue;
        }
        let (original, translated) = (originals[&file].read_bytes()?, std::fs::read(&file)?);
        if original != translated {
            std::fs::write(&file, original)?;
            previous.insert(file, translated);
        }
    }
    if !previous.is_empty() {
        let found = plugin.extract(selection)?;
        let sources: HashMap<_, _> = found.into_iter().map(|row| (row.id, row.source)).collect();
        for row in rows {
            if sources.get(&row.id) != Some(&row.source) {
                let file = plugin.revision_original_path(&row.file_path);
                if let Some(translated) = previous.remove(&file) {
                    std::fs::write(&file, translated)?;
                    kept.push(file);
                }
            }
        }
    }
    let warnings = kept.iter().map(|file| {
        format!(
            "{} may still have the text of translations that were removed; to be sure, restore the original game and inject again",
            file.file_name().unwrap_or_default().to_string_lossy()
        )
    });
    let warnings = warnings.collect();
    let started: Vec<_> = previous.into_keys().collect();
    for file in &started {
        originals.remove(file);
    }
    Ok((started, warnings))
}

#[allow(clippy::too_many_arguments)]
fn inject_direct_revision(
    plugin: &dyn FormatPlugin,
    entries: &mut [StringEntry],
    (untranslated, cleared): (Option<&[StringEntry]>, &HashSet<String>),
    backup_manager: &BackupManager,
    recording_root: &Path,
    work: &Path,
    selected_copy: &Path,
    run: &DirectBackupRun,
) -> Result<InjectionReport> {
    let Some(prior) = &run.prior else {
        return plugin.inject(selected_copy, entries);
    };
    let Some(provenance) = &prior.provenance else {
        // Preserve the revision dispatch even without a pristine counterpart.
        // Default plugins retain their existing behavior; containers that need
        // original bytes can explicitly refuse instead of treating this as a
        // fresh injection into a previously translated archive.
        return plugin.inject_revision(selected_copy, entries, &HashMap::new());
    };
    let manager = provenance
        .storage_root
        .as_ref()
        .map(|root| BackupManager::new(crate::backup::recorded_backup_root(root)));
    let work = work.canonicalize()?;
    manager
        .as_ref()
        .unwrap_or(backup_manager)
        .with_verified_pristine_tree(&provenance.id, &provenance.source_path, |pristine| {
            #[cfg(test)]
            DIRECT_REVISION_AFTER_VERIFY.with(|hook| {
                if let Some(hook) = hook.take() {
                    hook(pristine.root());
                }
            });
            let every_row_is_known = untranslated.is_some();
            let untranslated = untranslated.unwrap_or_default();
            let mut originals = HashMap::new();
            let file_of = |entry: &StringEntry| plugin.revision_original_path(&entry.file_path);
            let cleared_files: HashSet<_> = untranslated
                .iter()
                .filter(|entry| cleared.contains(&entry.id))
                .map(file_of)
                .collect();
            let mut entry_files: HashSet<_> = entries.iter().map(file_of).collect();
            entry_files.extend(cleared_files.iter().cloned());
            let before = match cleared_files.is_empty() {
                true => Default::default(),
                false => crate::injection_transaction::contents_before_injection(recording_root)?,
            };
            let mut restart = Vec::new();
            let mut generated = Vec::new();
            for file in &prior.files {
                let relative =
                    crate::database::rel_under_root(file, recording_root).ok_or_else(|| {
                        LocustError::InjectionError("prior file escaped recording root".into())
                    })?;
                let current = work.join(&relative);
                // Generated overlays have no original counterpart. Never use
                // another file as a guessed baseline for those outputs.
                if !entry_files.contains(&current) {
                    if let Ok(None) = pristine.revision_original(Path::new(&relative)) {
                        generated.push(current);
                    }
                    continue;
                }
                if let Some(original) = pristine.revision_original(Path::new(&relative))? {
                    if cleared_files.contains(&current) {
                        // A file that changed after the backup and before its first
                        // translation has another original.
                        let key = crate::injection_transaction::output_key(Path::new(&relative));
                        let known = before.get(&key).map(|(hash, size)| (hash.as_str(), *size));
                        restart.push((current.clone(), known == Some(original.content())));
                    }
                    originals.insert(current, original);
                }
            }
            // Some backup formats materialize a temporary pristine tree, so
            // consume the readers while the verified tree is still alive.
            let rows: Vec<_> = entries.iter().chain(untranslated).cloned().collect();
            let (started, mut warnings) =
                start_files_again(plugin, selected_copy, restart, &rows, &mut originals)?;
            let mut report = plugin.inject_revision(selected_copy, entries, &originals)?;
            let identity = |file: &PathBuf| file.canonicalize().unwrap_or_else(|_| file.clone());
            let written: HashSet<_> = report.files_written.iter().map(identity).collect();
            // Files without any translation left are the original again.
            for file in started {
                if !written.contains(&identity(&file)) {
                    report.files_modified += 1;
                    report.files_written.push(file);
                }
            }
            // A file that the project reads its rows from is not a generated one.
            let row_files: HashSet<_> = rows.iter().map(file_of).collect();
            generated.retain(|file| file.is_file() && !row_files.contains(file));
            if every_row_is_known && plugin.keeps_generated_texts() && !generated.is_empty() {
                let (mut reset, unread) =
                    plugin.reset_generated_files(selected_copy, &rows, &generated)?;
                warnings.extend(unread);
                reset.retain(|file| !written.contains(&identity(file)));
                report.files_modified += reset.len();
                report.files_written.extend(reset);
            }
            report.warnings.append(&mut warnings);
            Ok(report)
        })
}

/// GameLock is already held by `injection_transaction::run_with_backup`. Read prior state, hash live
/// members, and validate O *before* creating this run's A backup or recovery
/// metadata so a drifted/missing generation cannot install new output.
fn prepare_direct_backup(
    db: &Database,
    backup_manager: &BackupManager,
    selection: &Path,
    recording_root: &Path,
    languages: &[String],
) -> Result<DirectBackupRun> {
    let prior = db
        .get_injection(languages.first().map(String::as_str))?
        .filter(|record| crate::database::paths_identical(&record.root, recording_root));
    let prior = match prior {
        Some(record) => {
            refuse_incompatible_direct_scope(selection, &record)?;
            if folder_was_replaced(selection, recording_root, &record)? {
                None
            } else {
                Some(record)
            }
        }
        None => None,
    };
    let (prior, outdated) = match prior {
        Some(record) => {
            let (record, outdated) =
                crate::injection_transaction::with_reinstated_direct_files(recording_root, record)?;
            (Some(record), outdated)
        }
        None => (None, false),
    };
    let mut merge = match &prior {
        Some(record) => {
            prepare_same_root_direct_merge(backup_manager, selection, recording_root, record)?
        }
        None => None,
    };
    if let Some(merge) = &mut merge {
        merge.outdated = outdated;
    }
    crate::injection_transaction::refuse_unrecorded_direct_outputs(selection, prior.as_ref())?;
    // Other projects and no-op recordings can still require older originals.
    // Automatic global pruning cannot establish that they are unreferenced.
    let entry = backup_manager.create_backup(selection).map_err(|e| {
        without_backup(
            e,
            "direct inject is refused without a backup. Close the programs that use the game, free disk space or fix the backup directory, then re-run.",
        )
    })?;
    Ok(DirectBackupRun {
        report_backup: Some((entry.id.clone(), std::path::absolute(&entry.path)?)),
        entry,
        prior: merge,
    })
}

/// A full disk is named with its sizes, and needs no other advice.
fn without_backup(error: LocustError, advice: &str) -> LocustError {
    match error {
        LocustError::PatchError(_) => error,
        error => LocustError::BackupError(format!("{error} — {advice}")),
    }
}

/// Whether the folder is another one than the folder that `recording` describes:
/// the history that the injection left there is gone, and none of the recorded
/// files has the recorded content. This is what a new version of the game looks
/// like after it took the place of the old folder. Its files are the original of
/// this injection. A translated copy never had a history, and its backup is of the
/// game that it was made from.
pub(crate) fn folder_was_replaced(
    selection: &Path,
    root: &Path,
    recording: &crate::database::InjectionRecording,
) -> Result<bool> {
    let injected_here = recording.pristine_backup.as_ref().is_some_and(|backup| {
        [selection, root]
            .iter()
            .any(|path| crate::database::paths_identical(&backup.source_path, path))
    });
    if !injected_here
        || crate::injection_transaction::store_root(root)?.is_some()
        || root.join(".locust").try_exists()?
    {
        return Ok(false);
    }
    for file in &recording.files {
        let relative = Path::new(&file.rel);
        ensure_injection_path(root, relative)?;
        match crate::database::sha256_file(&root.join(relative)) {
            Ok((hash, size)) if hash == file.hash && size == file.size => return Ok(false),
            Ok(_) => {}
            Err(_) if !root.join(relative).try_exists()? => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

fn prepare_same_root_direct_merge(
    backup_manager: &BackupManager,
    selection: &Path,
    recording_root: &Path,
    prior: &crate::database::InjectionRecording,
) -> Result<Option<DirectPriorMerge>> {
    refuse_incompatible_direct_scope(selection, prior)?;
    let reverted =
        crate::injection_transaction::verified_reverted_direct_files(recording_root, prior)?;
    let mut files = Vec::with_capacity(prior.files.len());
    for recorded in &prior.files {
        if reverted.contains(&crate::injection_transaction::output_key(Path::new(
            &recorded.rel,
        ))) {
            continue;
        }
        files.push(verify_recorded_injection_member(recording_root, recorded)?);
    }
    // Every saved output was restored. This run's backup becomes the pristine
    // baseline; do not merge originals into the next output recording.
    if files.is_empty() {
        return Ok(None);
    }
    if let Some(provenance) = &prior.pristine_backup {
        validate_recorded_pristine_backup(backup_manager, provenance)?;
    }
    Ok(Some(DirectPriorMerge {
        files,
        outdated: false,
        provenance: prior.pristine_backup.clone(),
    }))
}

/// A selected file and a leftover folder inventory share the parent
/// `recording_root`. Hashing those siblings would attribute a foreign file to
/// this invocation; refuse the incompatible scope instead of guessing.
pub(crate) fn refuse_incompatible_direct_scope(
    selection: &Path,
    prior: &crate::database::InjectionRecording,
) -> Result<()> {
    if !selection.is_file() {
        return Ok(());
    }
    let allowed = selection
        .file_name()
        .ok_or_else(|| LocustError::InjectionError("selected game file has no name".into()))?;
    let foreign: Vec<&str> = prior
        .files
        .iter()
        .filter(|file| {
            Path::new(&file.rel)
                .components()
                .next()
                .map(|component| component.as_os_str())
                != Some(allowed)
        })
        .map(|file| file.rel.as_str())
        .collect();
    if foreign.is_empty() {
        return Ok(());
    }
    Err(LocustError::InjectionError(format!(
        "previous same-root Direct recording includes {} file(s) outside the selected file \"{}\" (e.g. {}). Refusing before hashing a sibling or foreign path; inject the folder that owns that inventory, or start a new generation at a different root.",
        foreign.len(),
        allowed.to_string_lossy(),
        foreign.iter().take(3).copied().collect::<Vec<_>>().join(", "),
    )))
}

pub(crate) fn verify_recorded_injection_member(
    recording_root: &Path,
    file: &crate::database::RecordedFile,
) -> Result<PathBuf> {
    let relative = Path::new(&file.rel);
    ensure_injection_path(recording_root, relative)?;
    let absolute = recording_root.join(relative);
    let Some(rel) = crate::database::rel_under_root(&absolute, recording_root) else {
        return Err(LocustError::InjectionError(format!(
            "previously injected file \"{}\" is not under this recording root",
            file.rel
        )));
    };
    if rel != file.rel {
        return Err(LocustError::InjectionError(format!(
            "previously injected file \"{}\" does not round-trip under this recording root",
            file.rel
        )));
    }
    match crate::database::sha256_file(&absolute) {
        Ok((hash, size)) if hash == file.hash && size == file.size => Ok(absolute),
        Ok(_) => Err(injected_file_changed(&file.rel)),
        Err(error) => Err(LocustError::InjectionError(format!(
            "previously injected file \"{}\" cannot be verified ({error}); refusing to install new output",
            file.rel
        ))),
    }
}

pub(crate) fn injected_file_changed(rel: &str) -> LocustError {
    LocustError::InjectionError(format!(
        "source_changed: previously injected file \"{rel}\" no longer matches its recorded hash/size; refusing to install new output until that file is restored. If this folder holds a new version of the game, move the whole folder away, put the new version in its place, open or extract it again and inject"
    ))
}

fn validate_recorded_pristine_backup(
    fallback: &BackupManager,
    provenance: &RecordedBackup,
) -> Result<()> {
    let stored = match &provenance.storage_root {
        Some(root) if !root.is_absolute() => {
            return Err(LocustError::InjectionError(format!(
                "the original files of this game are in a backup on another system ({}); \
                 put a clean copy of the game in another folder and update the project to it",
                root.display()
            )));
        }
        Some(root) => Some(BackupManager::new(crate::backup::recorded_backup_root(
            root,
        ))),
        None => None,
    };
    stored.as_ref().unwrap_or(fallback).with_pristine_tree(
        &provenance.id,
        &provenance.source_path,
        |_| Ok(()),
    )?;
    Ok(())
}

fn record_direct_injection(
    db: &Database,
    backup_manager: &BackupManager,
    languages: &[String],
    recording_root: &Path,
    report: &InjectionReport,
    run: &DirectBackupRun,
) -> Result<Vec<(String, RecordOutcome)>> {
    let lang = languages.first().map(String::as_str);
    let generation = RecordedBackup {
        id: run.entry.id.clone(),
        source_path: run.entry.source_path.clone(),
        storage_root: Some(std::path::absolute(backup_manager.root())?),
    };
    let (files, provenance): (Vec<PathBuf>, Option<&RecordedBackup>) =
        if report.files_written.is_empty()
            && !run.prior.as_ref().is_some_and(|prior| prior.outdated)
        {
            (Vec::new(), None)
        } else if let Some(prior) = &run.prior {
            (
                union_recorded_paths(&report.files_written, &prior.files),
                prior.provenance.as_ref(),
            )
        } else {
            (report.files_written.clone(), Some(&generation))
        };
    let outcome = record_injection_for_lang_with_backup(
        db,
        lang,
        recording_root,
        &files,
        DIRECT_RECORD_REMEDY,
        Some(&run.entry.id),
        provenance,
    )?;
    Ok(vec![(lang.unwrap_or("(unspecified)").to_owned(), outcome)])
}

fn union_recorded_paths(written: &[PathBuf], prior: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = written.to_vec();
    // Resolve each spelling once. Pairwise paths_identical calls repeatedly
    // canonicalized both sides, turning large partial injections into O(n²)
    // filesystem lookups. Preserve the order and existing written duplicates.
    let mut identities: std::collections::HashSet<_> = written
        .iter()
        .map(|path| crate::database::path_identity_key(path))
        .collect();
    for path in prior {
        let identity = crate::database::path_identity_key(path);
        // paths_identical deliberately does not equate empty identity keys.
        if identity.is_empty() || identities.insert(identity) {
            files.push(path.clone());
        }
    }
    files
}

pub struct FormatRegistry {
    plugins: Vec<Box<dyn FormatPlugin>>,
}

impl FormatRegistry {
    pub fn new() -> Self {
        Self {
            plugins: Vec::new(),
        }
    }

    pub fn register(&mut self, plugin: Box<dyn FormatPlugin>) {
        self.plugins.push(plugin);
    }

    pub fn detect(&self, path: &Path) -> Option<&dyn FormatPlugin> {
        self.plugins
            .iter()
            .find(|p| p.detect(path))
            .map(|p| p.as_ref())
    }

    pub fn get(&self, id: &str) -> Option<&dyn FormatPlugin> {
        self.plugins
            .iter()
            .find(|p| p.id() == id)
            .map(|p| p.as_ref())
    }

    pub fn list(&self) -> Vec<PluginInfo> {
        let mut out: Vec<PluginInfo> = self
            .plugins
            .iter()
            .map(|p| PluginInfo {
                id: p.id().to_string(),
                name: p.name().to_string(),
                description: p.description().to_string(),
                extensions: p
                    .supported_extensions()
                    .iter()
                    .map(|e| e.to_string())
                    .collect(),
                supported_modes: p.supported_modes(),
                stability: p.stability(),
            })
            .collect();

        // No display-only light-novel stub: TyranoBuilder, NScripter, KiriKiri,
        // and YU-RIS are real plugins in `locust-formats` (Experimental). Leftover
        // work is archive/engine-adjacent leftovers (cxdec, exotic YPF schemes, asar, NSA, …).

        // Usable engines first: stable → experimental → coming soon, then id.
        out.sort_by(|a, b| {
            a.stability
                .rank()
                .cmp(&b.stability.rank())
                .then_with(|| a.id.cmp(&b.id))
        });

        out
    }
}

impl Default for FormatRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// `path` from the root of its disk, as extraction saves it. Outside Windows only
/// the disk can tell where `..` leads.
pub fn whole_path(path: &Path) -> std::io::Result<PathBuf> {
    let goes_up = path
        .components()
        .any(|part| part == std::path::Component::ParentDir);
    if goes_up && !cfg!(windows) {
        return path.canonicalize();
    }
    std::path::absolute(path)
}

/// The name of the game's folder or file, also for paths such as `.` that do not end in it.
pub fn game_folder_name(path: &Path) -> String {
    let resolved = path.file_name().is_none().then(|| path.canonicalize());
    let resolved = resolved.and_then(std::result::Result::ok);
    let name = resolved.as_deref().unwrap_or(path).file_name();
    name.unwrap_or_default().to_string_lossy().into_owned()
}

fn is_program(path: &Path) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    extension.is_some_and(|extension| {
        ["exe", "bat", "cmd", "lnk", "sh", "x86_64", "appimage"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn has_program(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|files| files.flatten().any(|file| is_program(&file.path())))
}

/// `Binaries/Win64` of Unreal, `lib/py3-windows-x86_64` of Ren'Py, and similar ones.
fn is_program_folder(dir: &Path) -> bool {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let name = name.to_ascii_lowercase();
    let known = [
        "binaries",
        "engine",
        "win64",
        "win32",
        "wingdk",
        "linux",
        "lib",
        "bin",
        "x64",
        "x86",
        "x86_64",
        "resources",
    ];
    known.contains(&name.as_str())
        || ["py2-", "py3-", "windows-", "linux-"]
            .iter()
            .any(|platform| name.starts_with(platform))
}

/// Resolve a file path (executable, .html, .rpy, etc.) to the game root directory.
/// If the path is already a directory, return it as-is.
/// If it's a file, walk up to find the directory that a plugin can detect, but
/// not above the folder with the program, except the folders where engines keep
/// it: the folder that contains all games can look like a game as well.
pub fn resolve_game_root(path: &Path, registry: &FormatRegistry) -> PathBuf {
    if path.is_dir() {
        return path.to_path_buf();
    }

    // If a plugin can detect the file directly (e.g., .html, .rpy, .rpa), return it
    if registry.detect(path).is_some() {
        return path.to_path_buf();
    }

    // Walk up parent directories to find one a plugin recognizes
    let mut current = path.parent();
    while let Some(dir) = current {
        if registry.detect(dir).is_some() {
            return dir.to_path_buf();
        }
        if !is_program_folder(dir) && (is_program(path) || has_program(dir)) {
            break;
        }
        // Not the drive, which holds everything. A program does not climb that far
        // unless its own game is there.
        let is_drive = |folder: &Path| folder.has_root() && folder.parent().is_none();
        current = dir
            .parent()
            .filter(|parent| is_program(path) || !is_drive(parent));
    }

    // Fallback: return the parent directory of the file
    path.parent().unwrap_or(path).to_path_buf()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub extensions: Vec<String>,
    pub supported_modes: Vec<OutputMode>,
    #[serde(default = "default_stability")]
    pub stability: FormatStability,
}

fn default_stability() -> FormatStability {
    FormatStability::Stable
}

// ─── Multi-language injection pipeline ──────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct MultiLangReport {
    pub mode: OutputMode,
    pub languages_processed: Vec<String>,
    pub languages_failed: Vec<(String, String)>,
    pub backup_id: String,
    pub reports: HashMap<String, InjectionReport>,
    /// The root each language's injection targeted: the per-language copy in
    /// Replace mode, the game path itself in Add mode. The recording `locust
    /// patch` packs from is keyed on this root — only the injector knows
    /// which tree it wrote into, so it must say so per language.
    pub injected_roots: HashMap<String, PathBuf>,
    /// Add and Replace record while their GameLock(s) are still held. Callers
    /// return these immutable outcomes instead of rehashing files after commit.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub recording_outcomes: HashMap<String, RecordOutcome>,
}

/// Policy for Add or Replace injection. Direct has its own unchanged API.
#[derive(Debug, Clone)]
pub struct MultiLangInjectionOptions {
    pub mode: OutputMode,
    /// Refuse Replace before backup/output when a known binary capacity is
    /// exceeded. This is not a completeness guarantee: unknown capacities,
    /// missing translations and unexpected plugin skips are not covered.
    /// Unsupported modes are refused rather than silently ignoring the flag.
    pub require_binary_slot_fit: bool,
}

impl Default for MultiLangInjectionOptions {
    fn default() -> Self {
        Self {
            mode: OutputMode::Replace,
            require_binary_slot_fit: false,
        }
    }
}

pub struct MultiLangInjector {
    pub registry: Arc<FormatRegistry>,
    pub db: Arc<Database>,
    pub backup_manager: Arc<BackupManager>,
}

impl MultiLangInjector {
    pub fn new(
        registry: Arc<FormatRegistry>,
        db: Arc<Database>,
        backup_manager: Arc<BackupManager>,
    ) -> Self {
        Self {
            registry,
            db,
            backup_manager,
        }
    }

    pub async fn inject(
        &self,
        project_path: &Path,
        format_id: &str,
        mode: OutputMode,
        languages: Vec<String>,
        output_dir: Option<PathBuf>,
        tx: mpsc::Sender<ProgressEvent>,
    ) -> Result<MultiLangReport> {
        self.inject_with_options(
            project_path,
            format_id,
            MultiLangInjectionOptions {
                mode,
                ..Default::default()
            },
            languages,
            output_dir,
            tx,
        )
        .await
    }

    /// Inject with an explicit policy, using one all-rows snapshot for both
    /// preflight (including untranslated shared-budget members) and dispatch.
    pub async fn inject_with_options(
        &self,
        project_path: &Path,
        format_id: &str,
        options: MultiLangInjectionOptions,
        languages: Vec<String>,
        output_dir: Option<PathBuf>,
        tx: mpsc::Sender<ProgressEvent>,
    ) -> Result<MultiLangReport> {
        for language in &languages {
            validate_language_code(language)?;
        }
        let mode = options.mode;
        if options.require_binary_slot_fit && mode != OutputMode::Replace {
            return Err(LocustError::InjectionError(
                "require_binary_slot_fit is supported only for Replace mode".into(),
            ));
        }
        if mode == OutputMode::Add && output_dir.is_some() {
            return Err(LocustError::InjectionError(
                "Add mode writes the language into the game itself; leave out output_dir, or use Replace mode to write a translated copy there"
                    .into(),
            ));
        }
        if languages.len() != 1 {
            return Err(LocustError::InjectionError(
                "one project database can inject exactly one target language per run; use a separate pivot/database for each target language"
                    .into(),
            ));
        }
        let plugin = self.registry.get(format_id).ok_or_else(|| {
            LocustError::UnsupportedFormat(format!("format not found: {}", format_id))
        })?;
        plugin.validate_source(project_path)?;
        let mut entries = self.db.get_entries(&EntryFilter::default())?;
        if mode == OutputMode::Add {
            entries = restore_physical_sources(entries_for_target(entries, project_path)?)?;
        } else {
            // Validate before backup/copy, retaining raw paths for warnings and
            // semantic sources for the physical-source checks after remapping.
            check_entries_for_target(&mut entries, project_path, false)?;
            for entry in &entries {
                validated_injection_source(entry)?;
            }
        }
        if options.require_binary_slot_fit {
            // Physical provenance, stale sources and encoding checks above
            // retain precedence. Check the same physical representation the
            // plugin receives: a semantic-equal pivot target can still grow a
            // grouped blob. Never filter out untranslated group members.
            entries = restore_physical_sources(entries)?;
            let issues = crate::validation::binary_slot_oversize_issues(&entries);
            if !issues.is_empty() {
                // Return a fatal error even when nobody consumes progress.
                // Counts only: validator details may contain private prose.
                return Err(LocustError::InjectionError(format!(
                    "{} translation(s) exceed known binary slot capacity; Replace is refused before backup or output; run validation and resolve the capacity issues",
                    issues.len()
                )));
            }
        }
        if mode == OutputMode::Add {
            return self
                .inject_add(project_path, plugin, languages, entries, tx)
                .await;
        }
        match mode {
            OutputMode::Replace => {
                self.inject_replace(
                    project_path,
                    plugin,
                    languages,
                    entries,
                    output_dir.ok_or_else(|| {
                        LocustError::InjectionError(
                            "output_dir is required for Replace mode".to_string(),
                        )
                    })?,
                    tx,
                )
                .await
            }
            OutputMode::Add => {
                unreachable!("Add mode is handled by the transaction above")
            }
        }
    }

    async fn inject_replace(
        &self,
        project_path: &Path,
        plugin: &dyn FormatPlugin,
        languages: Vec<String>,
        entries: Vec<StringEntry>,
        output_dir: PathBuf,
        tx: mpsc::Sender<ProgressEvent>,
    ) -> Result<MultiLangReport> {
        let game_name = game_folder_name(project_path);
        // Preflight every destination before acquiring a lock or making a backup.
        let destinations = languages
            .iter()
            .map(|lang| {
                let dest = output_dir.join(format!("{game_name}-{lang}"));
                ensure_replace_destination(&output_dir, &dest)?;
                Ok((lang, dest))
            })
            .collect::<Result<Vec<_>>>()?;
        let selected = project_path.canonicalize()?;
        let source_root = if selected.is_file() {
            selected.parent().unwrap()
        } else {
            &selected
        };
        refuse_output_inside_game(&selected, &output_dir)?;
        // Known before the backup, which reads and writes the whole game.
        let existing = destinations
            .iter()
            .find(|(_, dest)| std::fs::symlink_metadata(dest).is_ok());
        if let Some((lang, dest)) = existing {
            return Ok(MultiLangReport {
                mode: OutputMode::Replace,
                languages_processed: Vec::new(),
                languages_failed: vec![((*lang).clone(), copy_exists(dest).to_string())],
                backup_id: String::new(),
                reports: HashMap::new(),
                injected_roots: HashMap::new(),
                recording_outcomes: HashMap::new(),
            });
        }
        ensure_space_for_copy(&selected, &output_dir)?;
        // Keep the source generation stable from recovery preflight through
        // backup, copy, plugin dispatch and atomic provenance recording.
        let source_lock = crate::patch::GameLock::acquire(source_root)?;
        crate::injection_transaction::ensure_no_pending_under_lock(&source_lock)?;
        crate::injection_transaction::refuse_direct_copy_source(&selected)?;
        refuse_unfinished_copy(source_root)?;
        let backup = self.backup_manager.create_backup(&selected).map_err(|e| {
            without_backup(
                e,
                "injection is refused without a backup for recovery. \
                 Close the programs that use the game, free up disk space or fix the backup \
                 directory, then re-run.",
            )
        })?;
        let provenance = RecordedBackup {
            id: backup.id.clone(),
            source_path: backup.source_path.clone(),
            storage_root: Some(std::path::absolute(self.backup_manager.root())?),
        };
        let backup_id = backup.id.clone();
        let total = languages.len();
        let mut languages_processed = Vec::new();
        let mut languages_failed = Vec::new();
        let mut reports = HashMap::new();
        let mut injected_roots = HashMap::new();
        let mut recording_outcomes = HashMap::new();

        // inject accepts exactly one language, which consumes the loaded rows.
        for (idx, ((lang, dest), entries)) in destinations.into_iter().zip([entries]).enumerate() {
            let copied = copy_dir_for_inject_under_lock(&selected, &dest, &source_lock);
            let (dest_lock, copy) = match copied {
                Ok(copied) => copied,
                Err(e) => {
                    languages_failed.push((lang.clone(), e.to_string()));
                    continue;
                }
            };

            emit_binary_slot_preflight(&entries, &tx).await;

            // Plugins such as Unity write entry.file_path directly. Remap
            // BEFORE dispatch, not after writes when recording containment.
            let entries = match entries_for_copy(entries, project_path, &dest) {
                Ok(entries) => match restore_physical_sources(entries) {
                    Ok(entries) => entries,
                    Err(error) => {
                        languages_failed.push((lang.clone(), error.to_string()));
                        continue;
                    }
                },
                Err(error) => {
                    languages_failed.push((lang.clone(), error.to_string()));
                    continue;
                }
            };
            let (injected, staging) = crate::patch::stream::track_prepared_staging(|| {
                plugin.inject_under_lock(&dest, &entries, &dest_lock)
            });
            match crate::backup::progress::settle(injected) {
                Ok(mut report) => {
                    discard_previous_archives(&mut report, staging);
                    report.classify_remaining_skips();
                    #[cfg(test)]
                    REPLACE_AFTER_DEST_LOCK.with(|hook| {
                        if let Some(callback) = hook.get() {
                            callback(dest_lock.root());
                        }
                    });
                    let outcome = record_injection_for_lang_with_backup(
                        &self.db,
                        Some(lang),
                        &dest,
                        &report.files_written,
                        REPLACE_RECORD_REMEDY,
                        Some(&backup_id),
                        Some(&provenance),
                    )?;
                    // Not before: a copy that the project does not know cannot be packed.
                    report.warnings.extend(copy.keep());
                    recording_outcomes.insert(lang.clone(), outcome);
                    reports.insert(lang.clone(), report);
                    injected_roots.insert(lang.clone(), dest.clone());
                    languages_processed.push(lang.clone());
                }
                Err(e) => {
                    // Its open handles would keep the folders in use on Windows.
                    drop(staging);
                    drop(copy);
                    languages_failed.push((lang.clone(), e.to_string()));
                }
            }

            let _ = tx
                .send(ProgressEvent::BatchCompleted {
                    completed: idx + 1,
                    total,
                    cost_so_far: 0.0,
                    cost_is_complete: true,
                    language: Some(lang.clone()),
                })
                .await;
            drop(dest_lock);
        }

        Ok(MultiLangReport {
            mode: OutputMode::Replace,
            languages_processed,
            languages_failed,
            backup_id,
            reports,
            injected_roots,
            recording_outcomes,
        })
    }

    async fn inject_add(
        &self,
        project_path: &Path,
        plugin: &dyn FormatPlugin,
        languages: Vec<String>,
        entries: Vec<StringEntry>,
        tx: mpsc::Sender<ProgressEvent>,
    ) -> Result<MultiLangReport> {
        let total = languages.len();
        let mut languages_processed = Vec::new();
        let mut languages_failed = Vec::new();
        let mut reports = HashMap::new();
        let mut injected_roots = HashMap::new();
        let mut backup_id = String::new();
        let mut recording_outcomes = HashMap::new();

        // inject accepts exactly one language, which consumes the preflight rows.
        for (idx, (lang, entries)) in languages.iter().zip([entries]).enumerate() {
            let selected = project_path.canonicalize()?;
            emit_binary_slot_preflight(&entries, &tx).await;
            let cleared = self.db.cleared_entries()?;

            let recording_root = if selected.is_file() {
                selected.parent().unwrap()
            } else {
                &selected
            };
            let mut created_backup = None;
            let result = crate::injection_transaction::run_add(
                &selected,
                plugin,
                Some(lang),
                || {
                    if plugin.add_needs_original_scripts() {
                        crate::injection_transaction::refuse_add_over_direct(&selected)?;
                    }
                    let prior = crate::injection_transaction::matching_add_recording(
                        recording_root,
                        &self.db,
                        lang,
                    )?;
                    let backup = self.backup_manager.create_backup(&selected).map_err(|e| {
                        without_backup(
                            e,
                            "injection is refused without a backup for recovery. Close the \
                             programs that use the game, then re-run.",
                        )
                    })?;
                    created_backup = Some(backup.id.clone());
                    Ok((backup, prior))
                },
                |work, selected_copy| {
                    let entries = entries_for_copy(entries, &selected, work)?;
                    let mut created = HashSet::new();
                    for file in crate::injection_transaction::added_language_files(&selected)? {
                        if let Some(rel) = crate::database::rel_under_root(&file, recording_root) {
                            created.extend(work.join(rel).canonicalize().ok());
                        }
                    }
                    plugin.inject_add_again(selected_copy, lang, &entries, &cleared, &created)
                },
                |report, (backup, prior)| {
                    if let Some((prior, changed)) = prior {
                        // The same text again writes nothing, but the recording still
                        // needs the current state of the files that languages share.
                        if !report.files_written.is_empty() || !changed.is_empty() {
                            self.db.extend_injection_recording(
                                prior,
                                &report.files_written,
                                None,
                            )?;
                            return Ok(RecordOutcome::Recorded {
                                files: self.db.get_injection(Some(lang))?.unwrap().files.len(),
                            });
                        }
                    }
                    let provenance = RecordedBackup {
                        id: backup.id.clone(),
                        source_path: backup.source_path.clone(),
                        storage_root: Some(std::path::absolute(self.backup_manager.root())?),
                    };
                    record_injection_for_lang_with_backup(
                        &self.db,
                        Some(lang),
                        recording_root,
                        &report.files_written,
                        "Inspect the injection transaction and recover before retrying.",
                        Some(&backup.id),
                        Some(&provenance),
                    )
                },
            );
            if let Some(id) = created_backup {
                backup_id = id;
            }
            match result {
                Ok((_, mut report, outcome)) => {
                    recording_outcomes.insert(lang.clone(), outcome);
                    report.classify_remaining_skips();
                    reports.insert(lang.clone(), report);
                    injected_roots.insert(
                        lang.clone(),
                        if selected.is_file() {
                            recording_root.to_path_buf()
                        } else {
                            project_path.to_path_buf()
                        },
                    );
                    languages_processed.push(lang.clone());
                }
                Err(e) => {
                    languages_failed.push((lang.clone(), e.to_string()));
                }
            }

            let _ = tx
                .send(ProgressEvent::BatchCompleted {
                    completed: idx + 1,
                    total,
                    cost_so_far: 0.0,
                    cost_is_complete: true,
                    language: Some(lang.clone()),
                })
                .await;
        }

        Ok(MultiLangReport {
            mode: OutputMode::Add,
            languages_processed,
            languages_failed,
            backup_id,
            reports,
            injected_roots,
            recording_outcomes,
        })
    }
}

/// Like the translated rows, without the checks of a translation.
fn untranslated_for_copy(
    mut entries: Vec<StringEntry>,
    source: &Path,
    destination: &Path,
) -> Result<Vec<StringEntry>> {
    for entry in &mut entries {
        let source = entry.injection_source().map(str::to_owned);
        entry.source = source.map_err(LocustError::InjectionError)?;
    }
    entries_for_copy(entries, source, destination)
}

/// Convert semantic pivot rows to the immutable physical source expected by
/// format plugins. Only `source` changes; IDs, translations, paths and locator
/// metadata remain byte-for-byte/logically unchanged.
fn restore_physical_sources(mut entries: Vec<StringEntry>) -> Result<Vec<StringEntry>> {
    for entry in &mut entries {
        entry.source = validated_injection_source(entry)?.to_string();
    }
    Ok(entries)
}

fn validated_injection_source(entry: &StringEntry) -> Result<&str> {
    entry
        .require_current_translation()
        .map_err(LocustError::InjectionError)?;
    entry
        .require_preserved_translation_controls()
        .map_err(LocustError::InjectionError)?;
    crate::validation::binary_slot_budget(entry).map_err(|error| {
        LocustError::InjectionError(format!(
            "invalid injection provenance for '{}': {error}",
            entry.id
        ))
    })?;
    if let Some(issue) = crate::validation::unencodable_translation_issue(entry) {
        return Err(LocustError::InjectionError(issue.message));
    }
    entry
        .injection_source()
        .map_err(LocustError::InjectionError)
}

/// Compare lexical paths without following interior links. The database's
/// rel_under_root resolves existing paths, which is appropriate for recording
/// identity but would hide a link before the pre-write safety check.
fn injection_relative(path: &Path, root: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    fn comparable(path: &Path) -> PathBuf {
        let path = path.as_os_str().to_string_lossy();
        if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{rest}"))
        } else {
            PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(&path))
        }
    }
    #[cfg(not(windows))]
    fn comparable(path: &Path) -> PathBuf {
        path.to_path_buf()
    }
    let path = comparable(path);
    let root = comparable(root);
    let parts: Vec<_> = path.components().collect();
    let root_parts: Vec<_> = root.components().collect();
    if parts.len() <= root_parts.len() {
        return None;
    }
    if !parts.iter().zip(&root_parts).all(|(a, b)| {
        #[cfg(windows)]
        {
            let fold =
                |part: &std::path::Component| part.as_os_str().to_string_lossy().to_lowercase();
            fold(a) == fold(b)
        }
        #[cfg(not(windows))]
        {
            a == b
        }
    }) {
        return None;
    }
    Some(parts[root_parts.len()..].iter().collect())
}

pub(crate) fn validate_injection_spelling(path: &Path) -> Result<()> {
    use std::path::Component;
    if path.as_os_str().is_empty()
        || path.components().any(|c| {
            matches!(c, Component::ParentDir)
                || matches!(c, Component::Normal(name) if cfg!(windows) && name.to_string_lossy().contains(':'))
        })
        || (!path.is_absolute()
            && path
                .components()
                .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir)))
    {
        return Err(LocustError::InjectionError(format!(
            "unsafe injection path: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Calls of [`ensure_injection_path`], which reads the disk.
    static PATH_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Inspect only real filesystem components. A UnityFS entry is represented as
/// bundle-file/CAB-node; probing its virtual suffix would fail with ENOTDIR.
/// All suffix components are still validated before the physical walk stops.
fn ensure_injection_path(root: &Path, relative: &Path) -> Result<()> {
    use std::path::Component;
    #[cfg(test)]
    PATH_CHECKS.set(PATH_CHECKS.get() + 1);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(LocustError::InjectionError(format!(
            "unsafe relative injection path: {}",
            relative.display()
        )));
    }
    if relative.components().next().is_some_and(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(".locust")
            || component
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(crate::injection_transaction::STORE_DIR)
    }) {
        return Err(LocustError::InjectionError(
            "reserved recovery directory cannot be an injection target".into(),
        ));
    }
    let mut prefix = PathBuf::new();
    for component in relative.components() {
        prefix.push(component.as_os_str());
        crate::patch::zipsec::ensure_no_links(root, &prefix)?;
        match std::fs::symlink_metadata(root.join(&prefix)) {
            Ok(metadata) if metadata.is_file() => break,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Normalize every dispatched entry to the selected physical game root before
/// backup or plugin writes. Missing ordinary targets remain reportable by the
/// format plugin; external paths, traversal and existing interior links fail
/// the entire preflight. An explicitly selected root junction is resolved once.
fn entries_for_target(mut entries: Vec<StringEntry>, selection: &Path) -> Result<Vec<StringEntry>> {
    check_entries_for_target(&mut entries, selection, true)?;
    Ok(entries)
}

fn check_entries_for_target(
    entries: &mut [StringEntry],
    selection: &Path,
    normalize_paths: bool,
) -> Result<()> {
    let absolute = std::path::absolute(selection)?;
    let selected = selection.canonicalize()?;
    let is_file = selected.is_file();
    let alias_root = if is_file {
        absolute.parent().unwrap()
    } else {
        &absolute
    };
    let root = if is_file {
        selected.parent().unwrap()
    } else {
        &selected
    };
    // A few such rows can stay behind after an extraction that was not complete.
    let foreign = |entry: &StringEntry| {
        let path = &entry.file_path;
        !path.is_absolute() && crate::database::is_absolute_anywhere(path)
    };
    if let (Some(first), true) = (entries.first(), entries.iter().all(foreign)) {
        return Err(LocustError::InjectionError(format!(
            "this project was made on another system, where the game was at another place ({}). Open the game in the Locust app, which moves the project along with it, or extract the game again",
            first.file_path.display()
        )));
    }
    // Many rows share a file, and one pass asks the disk about it once.
    let mut checked: HashMap<PathBuf, PathBuf> = HashMap::new();
    for entry in entries {
        if let Some(relative) = checked.get(&entry.file_path) {
            if normalize_paths {
                entry.file_path = root.join(relative);
            }
            continue;
        }
        validate_injection_spelling(&entry.file_path)?;
        let from_cwd = std::path::absolute(&entry.file_path)?;
        let relative = injection_relative(&from_cwd, alias_root)
            .or_else(|| injection_relative(&from_cwd, root))
            .or_else(|| {
                (!entry.file_path.is_absolute()).then(|| {
                    entry
                        .file_path
                        .components()
                        .filter(|component| !matches!(component, std::path::Component::CurDir))
                        .collect()
                })
            })
            .ok_or_else(|| {
                LocustError::InjectionError(format!(
                    "entry '{}' references a file outside the selected game: {}. Select the folder that the project was extracted from; if the game was moved, extract its new folder into this project (`locust extract`, which names the option that it needs)",
                    entry.id,
                    entry.file_path.display()
                ))
            })?;
        // A selected file authorizes that file (and its virtual container
        // nodes), not every sibling file in its parent directory.
        if is_file && !relative.starts_with(selected.file_name().unwrap()) {
            return Err(LocustError::InjectionError(format!(
                "entry '{}' is outside the selected game file",
                entry.id
            )));
        }
        ensure_injection_path(root, &relative)?;
        checked.insert(entry.file_path.clone(), relative.clone());
        if normalize_paths {
            entry.file_path = root.join(relative);
        }
    }
    Ok(())
}

fn entries_for_copy(
    entries: Vec<StringEntry>,
    source: &Path,
    destination: &Path,
) -> Result<Vec<StringEntry>> {
    let mut entries = entries_for_target(entries, source)?;
    let selected = source.canonicalize()?;
    let root = if selected.is_file() {
        selected.parent().unwrap()
    } else {
        &selected
    };
    let destination = destination.canonicalize()?;
    if !destination.is_dir() {
        return Err(LocustError::InjectionError(
            "injection copy must be a directory".into(),
        ));
    }
    let mut checked: HashMap<PathBuf, PathBuf> = HashMap::new();
    for entry in &mut entries {
        if let Some(target) = checked.get(&entry.file_path) {
            entry.file_path = target.clone();
            continue;
        }
        let relative = injection_relative(&entry.file_path, root).ok_or_else(|| {
            LocustError::InjectionError(format!("entry '{}' is outside the source game", entry.id))
        })?;
        ensure_injection_path(&destination, &relative)?;
        let target = destination.join(relative);
        checked.insert(entry.file_path.clone(), target.clone());
        entry.file_path = target;
    }
    Ok(entries)
}
/// Warn (trace + progress event) when translations exceed tagged binary slots.
async fn emit_binary_slot_preflight(
    entries: &[crate::models::StringEntry],
    tx: &mpsc::Sender<ProgressEvent>,
) {
    let issues = crate::validation::binary_slot_oversize_issues(entries);
    if issues.is_empty() {
        return;
    }
    tracing::warn!(
        count = issues.len(),
        "translations exceed binary inject slot length (UTF-8 / UTF-16LE / Shift-JIS); \
         engine will skip them — run locust validate for entry IDs"
    );
    let _ = tx.send(ProgressEvent::ValidationFailed { issues }).await;
}

/// What [`record_injection_for_lang`] did for one language key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordOutcome {
    /// The written files were containment-checked and persisted.
    Recorded { files: usize },
    /// Zero files written; the previous recording for this key (dated
    /// `recorded_at`) was kept — its files are still on disk, and the
    /// pack-time hash check catches real staleness. Callers MUST surface
    /// this: silent keeps were the stale-recording hazard.
    KeptPrevious { recorded_at: String },
    /// Zero files written and no previous recording exists — `locust patch`
    /// will refuse until an inject writes at least one file. Callers MUST
    /// tell the user why nothing was recorded and name a remedy that fits
    /// (skipped translations, or an already-mutated original tree).
    NothingRecorded,
}

/// Containment-check `files` against `root`, then persist the recording for
/// `lang` (`None` = the reserved language-unspecified key). Any file outside
/// the root records NOTHING for the language and fails loudly with `remedy` —
/// recording it would point `locust patch` at a tree injection never targeted,
/// which is exactly how patches silently shipped original files.
pub fn record_injection_for_lang(
    db: &Database,
    lang: Option<&str>,
    root: &Path,
    files: &[PathBuf],
    remedy: &str,
    backup_id: Option<&str>,
) -> Result<RecordOutcome> {
    record_injection_for_lang_with_backup(db, lang, root, files, remedy, backup_id, None)
}

fn record_injection_for_lang_with_backup(
    db: &Database,
    lang: Option<&str>,
    root: &Path,
    files: &[PathBuf],
    remedy: &str,
    backup_id: Option<&str>,
    pristine_backup: Option<&RecordedBackup>,
) -> Result<RecordOutcome> {
    use crate::database::rel_under_root;
    let root_abs = std::path::absolute(root)?;
    let label = lang.unwrap_or("(unspecified)");
    let outside: Vec<&PathBuf> = files
        .iter()
        .filter(|p| rel_under_root(p, &root_abs).is_none())
        .collect();
    if !outside.is_empty() {
        let shown: Vec<String> = outside
            .iter()
            .take(3)
            .map(|p| format!("  {}", p.display()))
            .collect();
        let more = if outside.len() > shown.len() {
            format!("\n  ... and {} more", outside.len() - shown.len())
        } else {
            String::new()
        };
        let backup_note = match backup_id {
            Some(id) if id != "none" => {
                format!("\nBackup {id} holds the pre-injection files.")
            }
            _ => String::new(),
        };
        return Err(LocustError::InjectionError(format!(
            "injection for language \"{label}\" wrote {} file(s) OUTSIDE its target \
             root \"{}\":\n{}{more}\nNothing was recorded for \"{label}\" — the output \
             at \"{}\" does not contain these translations.{backup_note}\n{remedy}",
            outside.len(),
            root_abs.display(),
            shown.join("\n"),
            root_abs.display(),
        )));
    }
    if files.is_empty() {
        return Ok(match db.get_injection(lang)? {
            Some(prev) => RecordOutcome::KeptPrevious {
                recorded_at: prev.recorded_at,
            },
            None => RecordOutcome::NothingRecorded,
        });
    }
    db.record_injection_with_backup(lang, &root_abs, files, pristine_backup)?;
    Ok(RecordOutcome::Recorded { files: files.len() })
}

/// Return the recordings already committed under lock for every language
/// `report` successfully injected. This is THE mandatory companion to
/// [`MultiLangInjector::inject`]: every caller — the CLI, the HTTP server, the
/// desktop app — must go through here. Add and Replace persist hashes and
/// provenance before those locks drop; this function returns those outcomes
/// and refuses to rehash files that may have changed. `remedy` remains part of
/// the caller contract (containment now fails inside the injector). Languages
/// are visited in `languages` order so a failure reports the same way every
/// run; the returned outcomes let the caller surface zero-write runs (see
/// [`RecordOutcome`]).
pub fn record_multilang_injection(
    db: &Database,
    report: &MultiLangReport,
    languages: &[String],
    remedy: &dyn Fn(&str) -> String,
) -> Result<Vec<(String, RecordOutcome)>> {
    let _ = (db, remedy);
    let mut outcomes = Vec::new();
    for lang in languages {
        if !report.reports.contains_key(lang) {
            continue; // failed language — the caller reports it, nothing to record
        }
        let kind = match report.mode {
            OutputMode::Add => "Add",
            OutputMode::Replace => "Replace",
        };
        let outcome = report.recording_outcomes.get(lang).ok_or_else(|| {
            LocustError::InjectionError(format!(
                "{kind} injection has no committed recording outcome for {lang}; refusing to record possibly changed files after its transaction"
            ))
        })?;
        outcomes.push((lang.clone(), outcome.clone()));
    }
    Ok(outcomes)
}

/// Check path components without requiring the output directories to exist.
/// Parent steps in the suffix are refused rather than followed outside the root.
fn ensure_replace_destination(output_dir: &Path, dest: &Path) -> Result<()> {
    let output_dir = std::path::absolute(output_dir)?;
    let dest = std::path::absolute(dest)?;
    let direct_child = dest.strip_prefix(&output_dir).is_ok_and(|relative| {
        let mut components = relative.components();
        matches!(components.next(), Some(std::path::Component::Normal(_)))
            && components.next().is_none()
    });
    if !direct_child {
        return Err(LocustError::InjectionError(
            "Replace destination must be a direct child of output_dir".into(),
        ));
    }
    Ok(())
}

/// In a translated copy from its start until its injection has ended. It tells
/// half a game, left by a process that was killed, from a finished copy.
const UNFINISHED_COPY: &str = ".locust-unfinished-copy";

fn copy_exists(dest: &Path) -> LocustError {
    if std::fs::symlink_metadata(dest.join(UNFINISHED_COPY)).is_ok() {
        return copy_unfinished(dest);
    }
    LocustError::InjectionError(format!(
        "output copy already exists: \"{}\"; choose a new output folder to preserve existing files",
        dest.display()
    ))
}

fn copy_unfinished(dest: &Path) -> LocustError {
    LocustError::InjectionError(format!(
        "output copy is unfinished: \"{}\"; Locust was stopped while it made this copy; if you played it, keep its saved games, then rename or delete the folder and inject again",
        dest.display()
    ))
}

/// Half a game must not be extracted, copied or injected as if it were whole.
pub(crate) fn refuse_unfinished_copy(root: &Path) -> Result<()> {
    if std::fs::symlink_metadata(root.join(UNFINISHED_COPY)).is_ok() {
        return Err(copy_unfinished(root));
    }
    Ok(())
}

/// The nearest folder of `path` that exists.
fn existing_ancestor(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let found = absolute.ancestors().find(|folder| folder.exists());
    Ok(found.unwrap_or(&absolute).to_path_buf())
}

/// A copy inside the game would change the original, and would be part of its
/// next backup and extraction. `game` is resolved; a single file has no inside.
fn refuse_output_inside_game(game: &Path, output_dir: &Path) -> Result<()> {
    let folder = existing_ancestor(output_dir)?;
    if game.is_dir() && folder.canonicalize()?.starts_with(game) {
        return Err(LocustError::InjectionError(
            "the output folder is inside the game; choose a folder outside it".into(),
        ));
    }
    Ok(())
}

fn ensure_space_for_copy(game: &Path, output_dir: &Path) -> Result<()> {
    let needed = WalkDir::new(game)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .filter(std::fs::Metadata::is_file)
        .fold(0u64, |total, file| total.saturating_add(file.len()));
    use crate::patch::diskspace::{check_space, volume_space};
    match volume_space(&existing_ancestor(output_dir)?) {
        // The smallest reserve: this copy is what the user wants the space for.
        Some((free, _)) => check_space("the translated copy", needed, free, 0),
        None => Ok(()),
    }
}

#[cfg(test)]
fn copy_dir_for_inject(src: &Path, dst: &Path) -> Result<()> {
    let source = src.canonicalize()?;
    let root = if source.is_file() {
        source.parent().unwrap()
    } else {
        &source
    };
    let lock = crate::patch::GameLock::acquire(root)?;
    let (_dest_lock, copy) = copy_dir_for_inject_under_lock(&source, dst, &lock)?;
    copy.keep();
    Ok(())
}

/// The folder of a translated copy, made by this run. It is removed when the
/// copy or the injection fails: half a game is of no use, and the next try would
/// refuse the folder because it exists.
struct FreshCopy(Option<PathBuf>);

impl FreshCopy {
    /// Returns a warning when the mark cannot be removed.
    fn keep(mut self) -> Option<String> {
        let mark = self.0.take()?.join(UNFINISHED_COPY);
        let error = crate::patch::stream::when_free(|| std::fs::remove_file(&mark)).err()?;
        Some(format!(
            "The translated copy is complete, but \"{}\" could not be removed: {error}. Delete that file, or Locust takes the copy for an unfinished one",
            mark.display()
        ))
    }
}

impl Drop for FreshCopy {
    fn drop(&mut self) {
        let Some(path) = self.0.take() else { return };
        if let Err(error) = remove_failed_copy(&path) {
            tracing::warn!(%error, path = %path.display(), "Cannot remove a failed translated copy");
        }
    }
}

/// The mark goes last: the process can end meanwhile, or a file can be in use, and
/// what is left must not look like a finished copy.
fn remove_failed_copy(path: &Path) -> std::io::Result<()> {
    for item in std::fs::read_dir(path)? {
        let item = item?;
        if item.file_name() == UNFINISHED_COPY {
            continue;
        }
        if item.file_type()?.is_dir() {
            std::fs::remove_dir_all(item.path())?;
        } else {
            std::fs::remove_file(item.path())?;
        }
    }
    std::fs::remove_dir_all(path)
}

fn copy_dir_for_inject_under_lock(
    src: &Path,
    dst: &Path,
    lock: &crate::patch::GameLock,
) -> Result<(crate::patch::GameLock, FreshCopy)> {
    let source = src.canonicalize()?;
    let root = if source.is_file() {
        source.parent().unwrap()
    } else {
        &source
    };
    if root != lock.root() {
        return Err(LocustError::InjectionError(
            "copy source does not match the held game lock".into(),
        ));
    }
    // A store is game-bound authority, so it must not follow a copied game.
    // Reject pending or unrecognized metadata before creating any output;
    // skip only the exact, validated root namespace, preserving similar names.
    crate::injection_transaction::ensure_no_pending_under_lock(lock)?;
    let exclude_store = crate::injection_transaction::validate_store(root)?;
    refuse_unfinished_copy(root)?;
    // An existing output can contain junctions/hardlinks back to the original.
    // Reserve a fresh directory atomically instead of overwriting such a tree.
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(copy_exists(dst));
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir(dst)?;
    let target = dst.canonicalize()?;
    #[cfg(test)]
    REPLACE_BEFORE_DEST_LOCK.with(|hook| {
        if let Some(callback) = hook.get() {
            callback(&target);
        }
    });
    let dest_lock = crate::patch::GameLock::acquire(&target)?;
    if dest_lock.root() != target.as_path() {
        return Err(LocustError::InjectionError(
            "destination lock does not match the reserved copy".into(),
        ));
    }
    // Anything that is already here belongs to another program.
    let is_empty = std::fs::read_dir(&target)?.next().is_none();
    let copy = FreshCopy(is_empty.then(|| target.clone()));
    if is_empty {
        std::fs::File::create_new(target.join(UNFINISHED_COPY))?.sync_all()?;
    }
    #[cfg(test)]
    REPLACE_AFTER_DEST_LOCK.with(|hook| {
        if let Some(callback) = hook.get() {
            callback(dest_lock.root());
        }
    });
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for entry in WalkDir::new(&source)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let is_store = e.path().parent() == Some(root)
                && if cfg!(windows) {
                    e.file_name()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(crate::injection_transaction::STORE_DIR)
                } else {
                    e.file_name() == crate::injection_transaction::STORE_DIR
                };
            e.path() != target && !(exclude_store && is_store)
        })
    {
        let entry = entry.map_err(|e| LocustError::IoError(std::io::Error::other(e)))?;
        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|e| LocustError::InjectionError(e.to_string()))?;
        crate::patch::zipsec::ensure_no_links(root, rel)?;
        crate::patch::zipsec::ensure_no_links(&target, rel)?;
        let destination = target.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&destination)?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            bytes = bytes.saturating_add(entry.metadata().map_err(std::io::Error::other)?.len());
            files.push(rel.to_owned());
        }
    }
    use crate::backup::progress::{self, Step};
    progress::step(Step::Copy, bytes);
    crate::backup::bounded_file_work(
        &files,
        crate::backup::file_worker_count(files.len(), bytes),
        |rel| {
            // Recheck after the coordinator's traversal, before opening bytes.
            crate::patch::zipsec::ensure_no_links(root, rel)?;
            crate::patch::zipsec::ensure_no_links(&target, rel)?;
            let mut input = std::fs::File::open(root.join(rel))?;
            let mut output = std::fs::File::create_new(target.join(rel))?;
            progress::copy(&mut input, &mut output)?;
            let permissions = input.metadata()?.permissions();
            let read_only = permissions.readonly();
            output.set_permissions(permissions)?;
            drop(output);
            if read_only {
                // A game copied from a disc. The plugin has to write here.
                crate::injection_transaction::make_writable(&target.join(rel))?;
            }
            Ok(())
        },
    )?;
    progress::step(Step::Write, 0);
    Ok((dest_lock, copy))
}

#[cfg(test)]
mod tests {
    #[test]
    fn parallel_replace_copy_keeps_source_and_destination_independent() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("game");
        let destination = temp.path().join("copy");
        std::fs::create_dir_all(source.join("assets/empty")).unwrap();
        let content = vec![0x5a; 3 * 1024 * 1024];
        for name in ["a.bin", "b.bin", "c.bin"] {
            std::fs::write(source.join("assets").join(name), &content).unwrap();
        }
        super::copy_dir_for_inject(&source, &destination).unwrap();
        assert!(destination.join("assets/empty").is_dir());
        for name in ["a.bin", "b.bin", "c.bin"] {
            assert_eq!(
                std::fs::read(destination.join("assets").join(name)).unwrap(),
                content
            );
        }
        std::fs::write(destination.join("assets/a.bin"), b"edited copy").unwrap();
        assert_eq!(std::fs::read(source.join("assets/a.bin")).unwrap(), content);
    }

    #[test]
    fn replace_destination_requires_one_normal_child_component() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("output");
        for suffix in ["game-es", "game-pt-BR", "./game-zh_CN"] {
            assert!(ensure_replace_destination(&output, &output.join(suffix)).is_ok());
        }
        for dest in [
            output.clone(),
            output.join("."),
            output.join(".."),
            output.join("../evil"),
            output.join("nested/game-es"),
            output.join("game-es/../../evil"),
            temp.path().join("elsewhere/game-es"),
        ] {
            let error = ensure_replace_destination(&output, &dest).unwrap_err();
            assert!(
                error.to_string().contains("direct child"),
                "{dest:?}: {error}"
            );
        }
        assert!(!output.exists());
    }

    // Exercise the locked preparation body without acquiring the OS lock. The
    // full public injection/restore workflow is covered in direct_after_restore.
    fn restored_direct_fixture() -> (tempfile::TempDir, Database, BackupManager, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let game = temp.path().join("game");
        fs::create_dir(&game).unwrap();
        let game = game.canonicalize().unwrap();
        let file = game.join("one.html");
        fs::write(&file, b"ONE").unwrap();
        let manager = BackupManager::new(temp.path().join("backups"));
        let backup = manager.create_backup(&game).unwrap();
        let db = Database::open(&temp.path().join("project.db")).unwrap();
        fs::write(&file, b"Uno").unwrap();
        db.record_injection_with_backup(
            Some("es"),
            &game,
            std::slice::from_ref(&file),
            Some(&RecordedBackup {
                id: backup.id,
                source_path: backup.source_path,
                storage_root: Some(manager.root().to_path_buf()),
            }),
        )
        .unwrap();
        let store = game.join(crate::injection_transaction::STORE_DIR);
        let id = uuid::Uuid::new_v4().to_string();
        let operation = store.join("operations").join(&id);
        fs::create_dir_all(&operation).unwrap();
        let write = |path: PathBuf, value: serde_json::Value| {
            fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        };
        write(
            store.join("store.json"),
            serde_json::json!({
                "schema_version": 1, "kind": "locust-injection-store", "game_root": game,
            }),
        );
        write(operation.join("phase.json"), serde_json::json!("completed"));
        write(
            operation.join("identity.json"),
            serde_json::json!({
                "schema_version": 1, "transaction_id": id, "game_root": game,
                "mode": "direct", "format": "source-match", "language": "es",
            }),
        );
        let fingerprint = |bytes: &[u8]| {
            serde_json::json!({
                "sha256": crate::database::sha256_hex(bytes), "size": bytes.len(),
                "readonly": false, "unix_mode": null,
            })
        };
        write(
            operation.join("plan.json"),
            serde_json::json!({
                "schema_version": 1, "transaction_id": id, "game_root": game,
                "prepared_at": chrono::Utc::now(), "created_dirs": [],
                "files": [{"path": "one.html", "original": fingerprint(b"ONE"),
                           "result": fingerprint(b"Uno")}],
            }),
        );
        // State produced by BackupManager::restore: originals on disk, a
        // per-path restored marker, and the old project recording untouched.
        fs::write(&file, b"ONE").unwrap();
        write(
            operation.join("restored.json"),
            serde_json::json!(["one.html"]),
        );
        (temp, db, manager, game)
    }

    #[test]
    fn direct_restore_preparation_accepts_verified_original_as_new_baseline() {
        let (_temp, db, manager, game) = restored_direct_fixture();
        let before = db.get_injection(Some("es")).unwrap();
        let run = prepare_direct_backup(&db, &manager, &game, &game, &["es".into()])
            .unwrap_or_else(|error| panic!("verified restored original must be accepted: {error}"));
        assert!(
            run.prior.is_none(),
            "fully reverted inventory starts a new baseline"
        );
        assert_eq!(
            fs::read(run.entry.path.join("payload/one.html")).unwrap(),
            b"ONE"
        );
        assert_eq!(db.get_injection(Some("es")).unwrap(), before);
    }

    #[test]
    fn direct_restore_preparation_still_rejects_drift() {
        let (_temp, db, manager, game) = restored_direct_fixture();
        fs::write(game.join("one.html"), b"drift").unwrap();
        let error = match prepare_direct_backup(&db, &manager, &game, &game, &["es".into()]) {
            Ok(_) => panic!("restore history must not authorize new drift"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("no longer matches its recorded hash/size"),
            "{error}"
        );
        assert_eq!(manager.list_backups().unwrap().len(), 1);
    }

    fn restored_operation(game: &Path) -> PathBuf {
        fs::read_dir(
            game.join(crate::injection_transaction::STORE_DIR)
                .join("operations"),
        )
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
    }

    #[test]
    fn direct_restore_preparation_requires_matching_completed_direct_history() {
        for variant in [
            "no-restore",
            "wrong-output",
            "wrong-language",
            "unknown-mode",
            "aborted",
            "unknown",
        ] {
            let (_temp, db, manager, game) = restored_direct_fixture();
            let operation = restored_operation(&game);
            match variant {
                "no-restore" => fs::remove_file(operation.join("restored.json")).unwrap(),
                "aborted" => fs::write(operation.join("phase.json"), b"\"aborted\"").unwrap(),
                "unknown" => fs::remove_file(operation.join("identity.json")).unwrap(),
                "wrong-output" => {
                    let path = operation.join("plan.json");
                    let mut plan: serde_json::Value =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    plan["files"][0]["result"]["size"] = 99.into();
                    fs::write(path, serde_json::to_vec(&plan).unwrap()).unwrap();
                }
                _ => {
                    let path = operation.join("identity.json");
                    let mut identity: serde_json::Value =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    if variant == "unknown-mode" {
                        identity["mode"] = serde_json::Value::Null;
                    } else {
                        identity["language"] = "fr".into();
                    }
                    fs::write(path, serde_json::to_vec(&identity).unwrap()).unwrap();
                }
            }
            let error = match prepare_direct_backup(&db, &manager, &game, &game, &["es".into()]) {
                Ok(_) => panic!("{variant} must not authorize restored bytes"),
                Err(error) => error.to_string(),
            };
            assert!(
                error.contains("no longer matches its recorded hash/size"),
                "{variant}: {error}"
            );
            assert_eq!(manager.list_backups().unwrap().len(), 1);
        }
    }

    #[test]
    fn direct_restore_preparation_checks_remaining_members_after_partial_restore() {
        for drift in [false, true] {
            let (_temp, db, manager, game) = restored_direct_fixture();
            let prior = db.get_injection(Some("es")).unwrap().unwrap();
            let second = game.join("two.html");
            fs::write(&second, b"Dos").unwrap();
            // Record both injected outputs, then put the verified first original
            // back. Only the first member appears in restored.json.
            fs::write(game.join("one.html"), b"Uno").unwrap();
            db.record_injection_with_backup(
                Some("es"),
                &game,
                &[game.join("one.html"), second.clone()],
                prior.pristine_backup.as_ref(),
            )
            .unwrap();
            fs::write(game.join("one.html"), b"ONE").unwrap();
            if drift {
                fs::write(&second, b"drift").unwrap();
            }
            let result = prepare_direct_backup(&db, &manager, &game, &game, &["es".into()]);
            if drift {
                let error = match result {
                    Ok(_) => panic!("unrestored drift must still refuse"),
                    Err(error) => error.to_string(),
                };
                assert!(
                    error.contains("previously injected file \"two.html\" no longer matches"),
                    "{error}"
                );
                assert_eq!(manager.list_backups().unwrap().len(), 1);
            } else {
                let run = result.unwrap();
                let merge = run
                    .prior
                    .expect("still-applied member retains the original baseline");
                assert_eq!(merge.files, vec![second]);
                assert_eq!(merge.provenance, prior.pristine_backup);
            }
        }
    }

    #[test]
    fn direct_restore_preparation_accepts_only_verified_removal_of_created_output() {
        let (_temp, db, manager, game) = restored_direct_fixture();
        let path = restored_operation(&game).join("plan.json");
        let mut plan: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        plan["files"][0]["original"] = serde_json::Value::Null;
        fs::write(path, serde_json::to_vec(&plan).unwrap()).unwrap();
        // The path was created by injection, so restore must have removed it.
        // An unrelated file occupying that path is still drift.
        let result = prepare_direct_backup(&db, &manager, &game, &game, &["es".into()]);
        assert!(result.is_err());
        fs::remove_file(game.join("one.html")).unwrap();
        let run = prepare_direct_backup(&db, &manager, &game, &game, &["es".into()]).unwrap();
        assert!(run.prior.is_none());
    }

    fn reference_path_union(written: &[PathBuf], prior: &[PathBuf]) -> Vec<PathBuf> {
        let mut files = written.to_vec();
        for path in prior {
            if !files
                .iter()
                .any(|existing| crate::database::paths_identical(existing, path))
            {
                files.push(path.clone());
            }
        }
        files
    }

    #[test]
    fn indexed_path_union_preserves_alias_identity_and_order() {
        let base = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let first = base.path().join("First.html");
        let second = base.path().join("Second.html");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let written = vec![first.clone(), first.clone()];
        let mut prior = vec![
            first.canonicalize().unwrap(),
            second.clone(),
            base.path().join(".").join("Second.html"),
            second
                .strip_prefix(std::env::current_dir().unwrap())
                .unwrap()
                .to_path_buf(),
            base.path().join("missing.html"),
            base.path().join("missing.html"),
        ];
        #[cfg(windows)]
        prior.push(PathBuf::from(second.to_string_lossy().to_uppercase()));
        // Root's empty Unix identity is intentionally never considered equal.
        prior.push(PathBuf::from(std::path::MAIN_SEPARATOR_STR));
        prior.push(PathBuf::from(std::path::MAIN_SEPARATOR_STR));
        assert_eq!(
            union_recorded_paths(&written, &prior),
            reference_path_union(&written, &prior)
        );
    }

    #[test]
    #[ignore = "explicit filesystem path-identity performance measurement"]
    fn measure_indexed_path_union_against_pairwise_reference() {
        let base = tempfile::tempdir().unwrap();
        for count in [250, 500] {
            let paths: Vec<_> = (0..count)
                .map(|i| base.path().join(format!("{i}.html")))
                .collect();
            for path in &paths {
                std::fs::write(path, b"original").unwrap();
            }
            let started = std::time::Instant::now();
            let expected = reference_path_union(&paths[..1], &paths[1..]);
            let reference = started.elapsed();
            let started = std::time::Instant::now();
            let indexed = union_recorded_paths(&paths[..1], &paths[1..]);
            let optimized = started.elapsed();
            assert_eq!(indexed, expected);
            eprintln!(
                "path union count={count} pairwise_ms={} indexed_ms={}",
                reference.as_secs_f64() * 1000.0,
                optimized.as_secs_f64() * 1000.0
            );
        }
    }

    use super::*;
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn injection_cannot_target_recovery_metadata() {
        let game = tempfile::tempdir().unwrap();
        let entry = StringEntry::new(
            "bad",
            "source",
            game.path().join(".locust/backup/original.txt"),
        );
        let error = entries_for_target(vec![entry], game.path()).unwrap_err();
        assert!(error.to_string().contains("reserved recovery directory"));
    }

    #[test]
    fn plugin_conversion_restores_only_physical_source() {
        let mut entry = StringEntry::new("same-id", "English", PathBuf::from("game.mock"));
        entry.translation = Some("Español".into());
        entry.metadata.insert(
            "locust_injection_source".into(),
            serde_json::json!("日本語"),
        );
        entry
            .metadata
            .insert("locator".into(), serde_json::json!({"offset": 7}));
        let original_metadata = entry.metadata.clone();
        let converted = restore_physical_sources(vec![entry]).unwrap().remove(0);
        assert_eq!(converted.id, "same-id");
        assert_eq!(converted.source, "日本語");
        assert_eq!(converted.translation.as_deref(), Some("Español"));
        assert_eq!(converted.file_path, PathBuf::from("game.mock"));
        assert_eq!(converted.metadata, original_metadata);
    }

    #[test]
    fn direct_rejects_multiple_languages_before_backup_or_dispatch() {
        let game = tempfile::tempdir().unwrap();
        let backup = game.path().join("backups");
        let error = inject_direct(
            &FormatRegistry::new(),
            &Database::open_in_memory().unwrap(),
            &BackupManager::new(backup.clone()),
            game.path(),
            "missing",
            &["es".into(), "fr".into()],
        )
        .unwrap_err();
        assert!(error.to_string().contains("separate pivot/database"));
        assert!(!backup.exists());
    }

    struct EntryPathWriter {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FormatPlugin for EntryPathWriter {
        fn id(&self) -> &str {
            "entry-path-writer"
        }
        fn name(&self) -> &str {
            "Test entry path writer"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".mock"]
        }
        fn supported_modes(&self) -> Vec<OutputMode> {
            vec![OutputMode::Add, OutputMode::Replace]
        }
        fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
            Ok(Vec::new())
        }
        fn inject(&self, _: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut files = Vec::new();
            for entry in entries {
                // Simulate both ordinary entry.file_path writes and UnityFS's
                // virtual node -> physical container resolution.
                let physical = entry
                    .file_path
                    .ancestors()
                    .find(|p| p.is_file())
                    .ok_or_else(|| {
                        LocustError::InjectionError("test backing file missing".into())
                    })?;
                fs::write(physical, entry.translation.as_deref().unwrap_or("written"))?;
                files.push(physical.to_path_buf());
            }
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: files.len(),
                strings_written: entries.len(),
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: files,
            })
        }
        fn inject_add(
            &self,
            path: &Path,
            _: &str,
            entries: &[StringEntry],
        ) -> Result<InjectionReport> {
            self.inject(path, entries)
        }
    }

    #[test]
    fn direct_entry_preflight_rejects_external_and_traversal_before_backup() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        fs::create_dir(&game).unwrap();
        let external = fixture.path().join("outside.mock");
        fs::write(&external, "ORIGINAL OUTSIDE").unwrap();
        fs::write(game.join("inside.mock"), "ORIGINAL INSIDE").unwrap();
        for (i, bad) in [
            external.clone(),
            PathBuf::from("../outside.mock"),
            game.join("../outside.mock"),
            PathBuf::from("nested/../inside.mock"),
        ]
        .into_iter()
        .enumerate()
        {
            let db = Database::open_in_memory().unwrap();
            let mut entry = StringEntry::new("bad", "ORIGINAL", bad);
            entry.translation = Some("CORRUPTED".into());
            db.save_entries(&[entry]).unwrap();
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut registry = FormatRegistry::new();
            registry.register(Box::new(EntryPathWriter {
                calls: calls.clone(),
            }));
            let backup = fixture.path().join(format!("backup-{i}"));
            assert!(inject_direct(
                &registry,
                &db,
                &BackupManager::new(backup.clone()),
                &game,
                "entry-path-writer",
                &["es".into()]
            )
            .is_err());
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(
                !backup.exists(),
                "Invalid input must not create/prune backups"
            );
            assert_eq!(fs::read_to_string(&external).unwrap(), "ORIGINAL OUTSIDE");
            assert_eq!(
                fs::read_to_string(game.join("inside.mock")).unwrap(),
                "ORIGINAL INSIDE"
            );
        }
    }

    #[tokio::test]
    async fn add_entry_preflight_rejects_external_before_backup_or_plugin() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(game.join("inside.mock"), "ORIGINAL INSIDE").unwrap();
        let external = fixture.path().join("outside.mock");
        fs::write(&external, "ORIGINAL OUTSIDE").unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut entry = StringEntry::new("external", "ORIGINAL", external.clone());
        entry.translation = Some("CORRUPTED".into());
        db.save_entries(&[entry]).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(EntryPathWriter {
            calls: calls.clone(),
        }));
        let backup = fixture.path().join("backup");
        let injector = MultiLangInjector::new(
            Arc::new(registry),
            db,
            Arc::new(BackupManager::new(backup.clone())),
        );
        let (tx, _rx) = mpsc::channel(10);
        assert!(injector
            .inject(
                &game,
                "entry-path-writer",
                OutputMode::Add,
                vec!["es".into()],
                None,
                tx
            )
            .await
            .is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!backup.exists());
        assert_eq!(fs::read_to_string(&external).unwrap(), "ORIGINAL OUTSIDE");
    }

    #[test]
    fn virtual_bundle_and_relative_paths_map_to_only_the_copy() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        let copy = fixture.path().join("copy");
        fs::create_dir(&game).unwrap();
        fs::write(game.join("data.unity3d"), "ORIGINAL BUNDLE").unwrap();
        fs::write(game.join("inside.mock"), "ORIGINAL INSIDE").unwrap();
        copy_dir_for_inject(&game, &copy).unwrap();
        let mut virtual_entry = StringEntry::new(
            "virtual",
            "ORIGINAL",
            PathBuf::from("data.unity3d/CAB-node/level0"),
        );
        virtual_entry.translation = Some("TRANSLATED BUNDLE".into());
        let mut relative = StringEntry::new("relative", "ORIGINAL", PathBuf::from("./inside.mock"));
        relative.translation = Some("TRANSLATED INSIDE".into());
        let relocated = entries_for_copy(vec![virtual_entry, relative], &game, &copy).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        EntryPathWriter { calls }.inject(&copy, &relocated).unwrap();
        assert_eq!(
            fs::read_to_string(game.join("data.unity3d")).unwrap(),
            "ORIGINAL BUNDLE"
        );
        assert_eq!(
            fs::read_to_string(game.join("inside.mock")).unwrap(),
            "ORIGINAL INSIDE"
        );
        assert_eq!(
            fs::read_to_string(copy.join("data.unity3d")).unwrap(),
            "TRANSLATED BUNDLE"
        );
        assert_eq!(
            fs::read_to_string(copy.join("inside.mock")).unwrap(),
            "TRANSLATED INSIDE"
        );
        let missing = StringEntry::new("missing", "source", PathBuf::from("not-present.mock"));
        assert!(
            entries_for_target(vec![missing], &game).is_ok(),
            "Plugin must report normal missing targets"
        );
    }

    #[test]
    fn a_file_is_checked_once_for_all_its_rows() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        let copy = fixture.path().join("copy");
        for root in [&game, &copy] {
            fs::create_dir(root).unwrap();
            fs::write(root.join("a.mock"), "A").unwrap();
            fs::write(root.join("b.mock"), "B").unwrap();
        }
        let row = |id: usize, file: &Path| StringEntry::new(id.to_string(), "source", file.into());
        let mut rows: Vec<_> = (0..50)
            .map(|id| row(id, &game.join(["a.mock", "b.mock"][id % 2])))
            .collect();
        rows.push(row(50, Path::new("a.mock")));

        PATH_CHECKS.set(0);
        let target = entries_for_target(rows.clone(), &game).unwrap();
        assert_eq!(PATH_CHECKS.get(), 3, "one for each path that rows record");
        PATH_CHECKS.set(0);
        let copied = entries_for_copy(rows.clone(), &game, &copy).unwrap();
        assert_eq!(PATH_CHECKS.get(), 5, "and one for each file of the copy");
        for (rows, root) in [(target, &game), (copied, &copy)] {
            let root = root.canonicalize().unwrap();
            assert_eq!(rows.len(), 51);
            for (id, entry) in rows.iter().enumerate() {
                let file = if id % 2 == 0 { "a.mock" } else { "b.mock" };
                assert_eq!(entry.id, id.to_string());
                assert_eq!(entry.file_path, root.join(file));
            }
        }

        // A file that was accepted says nothing about the next one.
        rows.push(row(51, &fixture.path().join("outside.mock")));
        let error = entries_for_target(rows, &game).unwrap_err().to_string();
        assert!(
            error.contains("entry '51' references a file outside"),
            "{error}"
        );
    }

    #[test]
    fn selected_file_scope_rejects_siblings_and_copies_its_virtual_nodes() {
        let fixture = tempfile::tempdir().unwrap();
        let file = fixture.path().join("data.unity3d");
        fs::write(&file, "BUNDLE").unwrap();
        let sibling = fixture.path().join("sibling.mock");
        fs::write(&sibling, "OUTSIDE SELECTED FILE").unwrap();
        assert!(
            entries_for_target(vec![StringEntry::new("sibling", "source", sibling)], &file)
                .is_err()
        );
        let copy = fixture.path().join("copy");
        copy_dir_for_inject(&file, &copy).unwrap();
        let result = entries_for_copy(
            vec![StringEntry::new("virtual", "source", file.join("CAB-node"))],
            &file,
            &copy,
        )
        .unwrap();
        assert_eq!(
            result[0].file_path,
            copy.canonicalize().unwrap().join("data.unity3d/CAB-node")
        );
        assert_eq!(
            fs::read_to_string(copy.join("data.unity3d")).unwrap(),
            "BUNDLE"
        );
    }

    #[cfg(any(windows, unix))]
    fn make_injection_directory_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let output = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", "New-Item -ItemType Junction -Path $env:LOCUST_ENTRY_LINK -Target $env:LOCUST_ENTRY_TARGET -ErrorAction Stop | Out-Null"])
                .env("LOCUST_ENTRY_LINK", link).env("LOCUST_ENTRY_TARGET", target)
                .creation_flags(0x08000000).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    #[cfg(any(windows, unix))]
    fn entry_preflight_accepts_selected_root_link_but_rejects_interior_links() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        let outside = fixture.path().join("outside");
        fs::create_dir(&game).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(game.join("inside.mock"), "INSIDE").unwrap();
        fs::write(outside.join("outside.mock"), "OUTSIDE").unwrap();
        let selected = fixture.path().join("selected-link");
        let interior = game.join("interior-link");
        make_injection_directory_link(&game, &selected);
        make_injection_directory_link(&outside, &interior);
        let good = entries_for_target(
            vec![StringEntry::new(
                "inside",
                "source",
                selected.join("inside.mock"),
            )],
            &selected,
        );
        let bad = entries_for_target(
            vec![StringEntry::new(
                "outside",
                "source",
                selected.join("interior-link/outside.mock"),
            )],
            &selected,
        );
        #[cfg(windows)]
        {
            fs::remove_dir(&interior).unwrap();
            fs::remove_dir(&selected).unwrap();
        }
        #[cfg(unix)]
        {
            fs::remove_file(&interior).unwrap();
            fs::remove_file(&selected).unwrap();
        }
        assert_eq!(
            good.unwrap()[0].file_path,
            game.canonicalize().unwrap().join("inside.mock")
        );
        assert!(bad.is_err());
        assert_eq!(
            fs::read_to_string(outside.join("outside.mock")).unwrap(),
            "OUTSIDE"
        );
    }

    #[test]
    fn copy_reserves_new_output_and_keeps_media_independent() {
        let base = tempfile::tempdir().unwrap();
        let original = base.path().join("original");
        let copy = base.path().join("copy");
        fs::create_dir(&original).unwrap();
        fs::write(original.join("movie.mp4"), b"original media").unwrap();
        copy_dir_for_inject(&original, &copy).unwrap();
        fs::write(copy.join("movie.mp4"), b"edited media").unwrap();
        assert_eq!(
            fs::read(original.join("movie.mp4")).unwrap(),
            b"original media"
        );
        assert!(copy_dir_for_inject(&original, &copy).is_err());
        assert_eq!(fs::read(copy.join("movie.mp4")).unwrap(), b"edited media");
        let nested = original.join("new-output");
        copy_dir_for_inject(&original, &nested).unwrap();
        assert!(nested.join("movie.mp4").is_file());
        assert!(!nested.join("new-output").exists());
    }

    #[test]
    fn a_read_only_file_of_the_game_can_be_written_in_the_copy() {
        let base = tempfile::tempdir().unwrap();
        let original = base.path().join("original");
        let copy = base.path().join("copy");
        fs::create_dir(&original).unwrap();
        let script = original.join("script.txt");
        fs::write(&script, "original").unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&script, permissions).unwrap();
        copy_dir_for_inject(&original, &copy).unwrap();
        fs::write(copy.join("script.txt"), "translated").unwrap();
        assert!(fs::metadata(&script).unwrap().permissions().readonly());
        assert_eq!(fs::read_to_string(&script).unwrap(), "original");
        crate::injection_transaction::make_writable(&script).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_typed_in_another_letter_case_is_the_same_folder() {
        let file = Path::new(r"C:\Juegos\ÉTÉ\data\Map001.json");
        let found = injection_relative(file, Path::new(r"\\?\C:\juegos\Été"));
        assert_eq!(found.unwrap(), Path::new(r"data\Map001.json"));
        assert!(injection_relative(file, Path::new(r"C:\Juegos\Ete")).is_none());
    }

    #[test]
    fn copy_entries_relocate_before_a_path_based_plugin_can_write() {
        let base_guard = tempfile::Builder::new()
            .prefix("locust_copy_paths_")
            .tempdir()
            .unwrap();
        let base = base_guard.path().to_path_buf();
        let original = base.join("original");
        let copy = base.join("copy");
        fs::create_dir_all(&original).unwrap();
        fs::create_dir_all(&copy).unwrap();
        fs::write(original.join("dialogue.assets"), "original").unwrap();
        fs::write(copy.join("dialogue.assets"), "original").unwrap();
        let entry = StringEntry::new("line", "original", original.join("dialogue.assets"));
        let relocated = entries_for_copy(vec![entry], &original, &copy).unwrap();
        fs::write(&relocated[0].file_path, "translated").unwrap();
        assert_eq!(
            fs::read_to_string(original.join("dialogue.assets")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(copy.join("dialogue.assets")).unwrap(),
            "translated"
        );
        let external = StringEntry::new("bad", "original", base.join("outside.assets"));
        assert!(entries_for_copy(vec![external], &original, &copy).is_err());
        let traversal = StringEntry::new("bad", "original", PathBuf::from("../outside.assets"));
        assert!(entries_for_copy(vec![traversal], &original, &copy).is_err());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn format_stability_labels_and_rank() {
        assert_eq!(FormatStability::Stable.as_api_str(), "stable");
        assert_eq!(FormatStability::Experimental.as_api_str(), "experimental");
        assert_eq!(FormatStability::ComingSoon.as_api_str(), "comingsoon");
        assert_eq!(FormatStability::ComingSoon.label(), "coming soon");
        assert!(FormatStability::Stable.rank() < FormatStability::Experimental.rank());
        assert!(FormatStability::Experimental.rank() < FormatStability::ComingSoon.rank());
    }

    struct MockFormatPlugin;

    impl FormatPlugin for MockFormatPlugin {
        fn id(&self) -> &str {
            "mock"
        }
        fn name(&self) -> &str {
            "Mock Format"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".mock"]
        }
        fn supported_modes(&self) -> Vec<OutputMode> {
            vec![OutputMode::Replace, OutputMode::Add]
        }

        fn extract(&self, _path: &Path) -> Result<Vec<StringEntry>> {
            let entries = vec![
                StringEntry::new("mock#0", "Hello", PathBuf::from("game.mock")),
                StringEntry::new("mock#1", "World", PathBuf::from("game.mock")),
                StringEntry::new("mock#2", "Test", PathBuf::from("game.mock")),
            ];
            Ok(entries)
        }

        fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
            let out_path = path.with_extension("injected");
            let mut lines = Vec::new();
            let mut written = 0;
            let mut skipped = 0;
            for entry in entries {
                if let Some(ref t) = entry.translation {
                    lines.push(format!("{}={}", entry.id, t));
                    written += 1;
                } else {
                    skipped += 1;
                }
            }
            fs::write(&out_path, lines.join("\n"))?;
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 1,
                strings_written: written,
                strings_skipped: skipped,
                warnings: Vec::new(),
                files_written: vec![out_path],
            })
        }

        fn inject_add(
            &self,
            path: &Path,
            lang: &str,
            entries: &[StringEntry],
        ) -> Result<InjectionReport> {
            let lang_dir = path.join("tl").join(lang);
            fs::create_dir_all(&lang_dir)?;
            let out_path = lang_dir.join("mock.txt");
            let mut lines = Vec::new();
            let mut written = 0;
            let mut skipped = 0;
            for entry in entries {
                if let Some(ref t) = entry.translation {
                    lines.push(format!("{}={}", entry.id, t));
                    written += 1;
                } else {
                    skipped += 1;
                }
            }
            fs::write(&out_path, lines.join("\n"))?;
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 1,
                strings_written: written,
                strings_skipped: skipped,
                warnings: Vec::new(),
                files_written: vec![out_path],
            })
        }
    }

    struct MockFormatPlugin2;

    impl FormatPlugin for MockFormatPlugin2 {
        fn id(&self) -> &str {
            "mock2"
        }
        fn name(&self) -> &str {
            "Mock Format 2"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".mock"]
        }
        fn extract(&self, _path: &Path) -> Result<Vec<StringEntry>> {
            Ok(vec![])
        }
        fn inject(&self, _path: &Path, _entries: &[StringEntry]) -> Result<InjectionReport> {
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 0,
                strings_written: 0,
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: Vec::new(),
            })
        }
    }

    fn make_registry() -> FormatRegistry {
        let mut reg = FormatRegistry::new();
        reg.register(Box::new(MockFormatPlugin));
        reg
    }

    /// Accepts a folder that contains a `.mock` file, like most plugins.
    struct FolderMock;
    impl FormatPlugin for FolderMock {
        fn id(&self) -> &str {
            "folder-mock"
        }
        fn name(&self) -> &str {
            "Folder Mock"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".mock"]
        }
        fn detect(&self, path: &Path) -> bool {
            path.join("game.mock").is_file()
        }
        fn extract(&self, _path: &Path) -> Result<Vec<StringEntry>> {
            Ok(vec![])
        }
        fn inject(&self, _path: &Path, _entries: &[StringEntry]) -> Result<InjectionReport> {
            unreachable!()
        }
    }

    #[test]
    fn a_program_belongs_to_its_own_game_only() {
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(FolderMock));
        let dir = tempdir();
        let games = dir.path().join("games");
        let file = |path: &str| {
            let path = games.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "").unwrap();
            path
        };
        // A loose file of another game makes the whole folder look like a game.
        file("game.mock");
        for (program, root) in [
            ("Unsupported/Game.exe", "Unsupported"),
            ("Unsupported/start.BAT", "Unsupported"),
            (
                "Unsupported/Binaries/Win64/Game.exe",
                "Unsupported/Binaries/Win64",
            ),
            // Its game is the folder with the program, and nothing above it.
            ("Unsupported/readme.txt", "Unsupported"),
            ("Unsupported/data/maps/01.map", "Unsupported/data/maps"),
        ] {
            assert_eq!(
                resolve_game_root(&file(program), &registry),
                games.join(root),
                "{program}"
            );
        }
        for game in ["Unreal/Project", "RenPy", "Plain"] {
            file(&format!("{game}/game.mock"));
        }
        for (path, root) in [
            ("Plain/Game.exe", "Plain"),
            (
                "Unreal/Project/Binaries/Win64/Project-Win64-Shipping.exe",
                "Unreal/Project",
            ),
            ("RenPy/lib/py3-windows-x86_64/RenPy.exe", "RenPy"),
            ("Plain/Engine/Binaries/Win64/UE4Game.exe", "Plain"),
            ("Plain/resources/elevate.exe", "Plain"),
            ("Plain/data/maps/first/Map001.bin", "Plain"),
        ] {
            assert_eq!(
                resolve_game_root(&file(path), &registry),
                games.join(root),
                "{path}"
            );
        }
    }

    #[test]
    fn the_drive_is_not_a_game() {
        struct Asked(Arc<std::sync::Mutex<Vec<PathBuf>>>);
        impl FormatPlugin for Asked {
            fn id(&self) -> &str {
                "asked"
            }
            fn name(&self) -> &str {
                "Asked"
            }
            fn supported_extensions(&self) -> &[&str] {
                &[]
            }
            fn detect(&self, path: &Path) -> bool {
                self.0.lock().unwrap().push(path.to_path_buf());
                false
            }
            fn extract(&self, _path: &Path) -> Result<Vec<StringEntry>> {
                unreachable!()
            }
            fn inject(&self, _path: &Path, _entries: &[StringEntry]) -> Result<InjectionReport> {
                unreachable!()
            }
        }
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(Asked(asked.clone())));
        let dir = tempdir();
        let drive = dir.path().ancestors().last().unwrap().to_path_buf();
        let file = dir.path().join("maps/01.map");
        assert_eq!(resolve_game_root(&file, &registry), dir.path().join("maps"));
        let tested = std::mem::take(&mut *asked.lock().unwrap());
        assert!(tested.contains(&dir.path().to_path_buf()));
        assert!(!tested.contains(&drive), "{tested:?}");
        // Unless the file is right there, as on a disc.
        for file in ["no such file.map", "Binaries/Win64/no such game.exe"] {
            asked.lock().unwrap().clear();
            resolve_game_root(&drive.join(file), &registry);
            assert!(asked.lock().unwrap().contains(&drive), "{file}");
        }
    }

    #[test]
    fn test_registry_detect_by_extension() {
        let reg = make_registry();
        assert!(reg.detect(Path::new("game.mock")).is_some());
    }

    #[test]
    fn test_registry_detect_case_insensitive() {
        let reg = make_registry();
        assert!(reg.detect(Path::new("game.MOCK")).is_some());
    }

    #[test]
    fn test_registry_unknown_extension() {
        let reg = make_registry();
        assert!(reg.detect(Path::new("game.xyz")).is_none());
    }

    #[test]
    fn test_registry_get_by_id() {
        let reg = make_registry();
        assert!(reg.get("mock").is_some());
        assert_eq!(reg.get("mock").unwrap().id(), "mock");
    }

    #[test]
    fn test_registry_list() {
        let reg = make_registry();
        let list = reg.list();
        // Registered plugins only — light-novel ComingSoon stub removed (Tyrano is real).
        // QSP is a real formats crate plugin, not a core stub.
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "mock");
        assert!(list.iter().all(|p| p.id != "light-novel"));
        assert!(list.iter().all(|p| p.id != "qsp"));
    }

    #[test]
    fn test_mock_extract_returns_3_entries() {
        let tmp_guard = tempdir();
        let tmp = tmp_guard.path().to_path_buf();
        let file = tmp.join("game.mock");
        fs::write(&file, "").unwrap();
        let plugin = MockFormatPlugin;
        let entries = plugin.extract(&file).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, "mock#0");
        assert_eq!(entries[1].source, "World");
    }

    #[test]
    fn test_inject_replace_roundtrip() {
        let tmp_guard = tempdir();
        let tmp = tmp_guard.path().to_path_buf();
        let file = tmp.join("game.mock");
        fs::write(&file, "").unwrap();
        let plugin = MockFormatPlugin;
        let mut entries = plugin.extract(&file).unwrap();
        entries[0].translation = Some("Hola".to_string());
        entries[1].translation = Some("Mundo".to_string());
        entries[2].translation = Some("Prueba".to_string());
        plugin.inject(&file, &entries).unwrap();
        let injected = fs::read_to_string(file.with_extension("injected")).unwrap();
        assert!(injected.contains("mock#0=Hola"));
        assert!(injected.contains("mock#1=Mundo"));
        assert!(injected.contains("mock#2=Prueba"));
    }

    #[test]
    fn test_inject_add_creates_lang_dir() {
        let tmp_guard = tempdir();
        let tmp = tmp_guard.path().to_path_buf();
        let plugin = MockFormatPlugin;
        let mut entries = plugin.extract(&tmp).unwrap();
        entries[0].translation = Some("Hola".to_string());
        plugin.inject_add(&tmp, "es", &entries).unwrap();
        let lang_file = tmp.join("tl").join("es").join("mock.txt");
        assert!(lang_file.exists());
    }

    #[test]
    fn test_inject_report_counts() {
        let tmp_guard = tempdir();
        let tmp = tmp_guard.path().to_path_buf();
        let file = tmp.join("game.mock");
        fs::write(&file, "").unwrap();
        let plugin = MockFormatPlugin;
        let mut entries = plugin.extract(&file).unwrap();
        entries[0].translation = Some("Hola".to_string());
        entries[1].translation = Some("Mundo".to_string());
        // entries[2] has no translation
        let report = plugin.inject(&file, &entries).unwrap();
        assert_eq!(report.strings_written, 2);
        assert_eq!(report.strings_skipped, 1);
    }

    #[test]
    fn test_detect_prefers_first_registered() {
        let mut reg = FormatRegistry::new();
        reg.register(Box::new(MockFormatPlugin));
        reg.register(Box::new(MockFormatPlugin2));
        let detected = reg.detect(Path::new("game.mock")).unwrap();
        assert_eq!(detected.id(), "mock");
    }

    fn tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("locust_test_")
            .tempdir()
            .unwrap()
    }

    #[test]
    fn a_backup_on_another_system_is_explained() {
        let foreign = if cfg!(windows) {
            "/home/user/backups"
        } else {
            r"C:\backups"
        };
        let recorded = RecordedBackup {
            id: "backup".into(),
            source_path: "game".into(),
            storage_root: Some(foreign.into()),
        };
        let local = tempdir();
        let error =
            validate_recorded_pristine_backup(&BackupManager::new(local.path().into()), &recorded)
                .unwrap_err()
                .to_string();
        assert!(error.contains("clean copy of the game"), "{error}");
        assert!(error.contains(foreign), "{error}");
    }

    // ─── MultiLangInjector tests ────────────────────────────

    use crate::backup::BackupManager;
    use crate::database::Database;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    fn make_game_dir() -> (tempfile::TempDir, PathBuf) {
        let dir_guard = tempdir();
        let dir = dir_guard.path().join("mygame");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("game.mock"), "").unwrap();
        fs::write(dir.join("image.png"), "fake png data").unwrap();
        (dir_guard, dir)
    }

    fn setup_injector() -> (Vec<tempfile::TempDir>, MultiLangInjector, PathBuf, PathBuf) {
        let (_game_guard, game_dir) = make_game_dir();
        let backup_root_guard = tempdir();
        let backup_root = backup_root_guard.path().join("backups");
        let output_dir_guard = tempdir();
        let output_dir = output_dir_guard.path().join("output");
        fs::create_dir_all(&output_dir).unwrap();

        let db = Arc::new(Database::open_in_memory().unwrap());
        let backup = Arc::new(BackupManager::new(backup_root.clone()));

        // Save some entries with translations
        let mut entries = vec![
            StringEntry::new("mock#0", "Hello", PathBuf::from("game.mock")),
            StringEntry::new("mock#1", "World", PathBuf::from("game.mock")),
            StringEntry::new("mock#2", "Test", PathBuf::from("game.mock")),
        ];
        for e in &mut entries {
            // Keep this fixture about injection/recording. Bracketed prefixes
            // are Ren'Py controls and the shared preflight now rejects extras.
            e.translation = Some(format!("translated: {}", e.source));
        }
        db.save_entries(&entries).unwrap();

        let mut registry = FormatRegistry::new();
        registry.register(Box::new(MockFormatPlugin));

        let injector = MultiLangInjector::new(Arc::new(registry), db, backup);
        (
            vec![_game_guard, backup_root_guard, output_dir_guard],
            injector,
            game_dir,
            output_dir,
        )
    }

    async fn assert_inject_materializes_entries_once(mode: OutputMode) {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(game.join("game.mock"), "original").unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let entries: Vec<_> = (0..32)
            .map(|i| {
                let mut entry = StringEntry::new(format!("line-{i}"), "Hello", "game.mock".into());
                entry.translation = Some("Hola".into());
                entry
            })
            .collect();
        db.save_entries(&entries).unwrap();
        let mut registry = make_registry();
        registry.register(Box::new(ContainedMock));
        let injector = MultiLangInjector::new(
            Arc::new(registry),
            db,
            Arc::new(BackupManager::new(fixture.path().join("backups"))),
        );
        let format = if mode == OutputMode::Add {
            "mock"
        } else {
            "contained"
        };
        let (tx, _rx) = mpsc::channel(100);
        let output = (mode == OutputMode::Replace).then(|| fixture.path().join("output"));
        crate::database::ENTRY_ROWS_MATERIALIZED.with(|count| count.set(Some(0)));
        let result = injector
            .inject(&game, format, mode, vec!["es".into()], output, tx)
            .await;
        let materialized =
            crate::database::ENTRY_ROWS_MATERIALIZED.with(|count| count.replace(None));
        let report = result.unwrap();
        assert!(
            report.languages_failed.is_empty(),
            "{:?}",
            report.languages_failed
        );
        assert_eq!(report.languages_processed, vec!["es"]);
        assert_eq!(report.reports["es"].strings_written, entries.len());
        assert_eq!(materialized, Some(entries.len()));
    }

    #[tokio::test]
    async fn add_materializes_entries_once() {
        assert_inject_materializes_entries_once(OutputMode::Add).await;
    }

    #[tokio::test]
    async fn replace_materializes_entries_once() {
        assert_inject_materializes_entries_once(OutputMode::Replace).await;
    }

    #[tokio::test]
    async fn test_replace_single_language() {
        let (_injector_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let (tx, mut rx) = mpsc::channel(100);

        let report = injector
            .inject(
                &game_dir,
                "contained",
                OutputMode::Replace,
                vec!["es".to_string()],
                Some(output_dir.clone()),
                tx,
            )
            .await
            .unwrap();

        rx.close();
        while rx.recv().await.is_some() {}

        assert_eq!(report.languages_processed, vec!["es"]);
        let dest = output_dir.join("mygame-es");
        assert!(dest.exists());
        assert!(dest.join("game.mock").exists());
        // The injector is the only party that knows which tree it targeted;
        // the recording `locust patch` packs from is keyed on this root.
        assert_eq!(
            report.injected_roots.get("es"),
            Some(&dest),
            "Replace mode must report the per-language copy as the injected root"
        );
    }

    async fn replace_into(
        injector: &MultiLangInjector,
        game: &Path,
        output: &Path,
    ) -> Result<MultiLangReport> {
        let (tx, _rx) = mpsc::channel(100);
        let languages = vec!["es".to_string()];
        let output = Some(output.to_path_buf());
        injector
            .inject(
                game,
                "contained",
                OutputMode::Replace,
                languages,
                output,
                tx,
            )
            .await
    }

    thread_local! {
        static MARKED_WHILE_COPYING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[tokio::test]
    async fn an_unfinished_copy_is_marked_until_it_is_complete() {
        let (_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let copy = output_dir.join("mygame-es");
        REPLACE_AFTER_DEST_LOCK.with(|hook| {
            hook.set(Some(|root: &Path| {
                if root.join(UNFINISHED_COPY).is_file() {
                    MARKED_WHILE_COPYING.with(|marked| marked.set(true));
                }
            }));
        });
        let first = replace_into(&injector, &game_dir, &output_dir).await;
        REPLACE_AFTER_DEST_LOCK.with(|hook| hook.set(None));
        assert_eq!(first.unwrap().languages_processed, ["es"]);
        assert!(MARKED_WHILE_COPYING.with(|marked| marked.get()));
        assert!(!copy.join(UNFINISHED_COPY).exists());
    }

    #[tokio::test]
    async fn a_copy_that_was_cut_short_is_named_and_left_alone() {
        let (_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let copy = output_dir.join("mygame-es");
        // What a copy looks like after the process was killed.
        fs::create_dir_all(&copy).unwrap();
        fs::write(copy.join(UNFINISHED_COPY), "").unwrap();
        fs::write(copy.join("half.dat"), "half").unwrap();
        let report = replace_into(&injector, &game_dir, &output_dir)
            .await
            .unwrap();
        assert!(report.languages_processed.is_empty());
        let reason = &report.languages_failed[0].1;
        assert!(reason.contains("unfinished"), "{reason}");
        assert!(reason.contains("mygame-es"), "{reason}");
        assert_eq!(report.backup_id, "");
        assert_eq!(fs::read_to_string(copy.join("half.dat")).unwrap(), "half");
    }

    #[test]
    fn rows_from_another_system_are_refused_with_the_way_out() {
        let game = tempdir();
        fs::write(game.path().join("a.json"), b"[]").unwrap();
        let foreign = if cfg!(windows) {
            "/home/player/Game/a.json"
        } else {
            r"C:\Games\Game\a.json"
        };
        let here = StringEntry::new("here", "Hi", game.path().join("a.json"));
        let check = |file: PathBuf| {
            let mut rows = [StringEntry::new("a", "Hi", file)];
            check_entries_for_target(&mut rows, game.path(), false)
        };
        // One that an incomplete extraction left behind does not stop the others.
        let mut mixed = [here, StringEntry::new("a", "Hi", PathBuf::from(foreign))];
        if let Err(error) = check_entries_for_target(&mut mixed, game.path(), false) {
            assert!(!error.to_string().contains("another system"), "{error}");
        }
        let error = check(foreign.into()).unwrap_err().to_string();
        assert!(error.contains("another system"), "{error}");
        assert!(error.contains(foreign), "{error}");
        check(game.path().join("a.json")).unwrap();
        check("a.json".into()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_copy_that_cannot_be_removed_whole_keeps_its_mark() {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = tempdir();
        let copy = temp.path().join("game-es");
        fs::create_dir_all(copy.join("www")).unwrap();
        fs::write(copy.join(UNFINISHED_COPY), "").unwrap();
        fs::write(copy.join("Game.exe"), "game").unwrap();
        fs::write(copy.join("www/map.json"), "{}").unwrap();
        let in_use = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(copy.join("www/map.json"))
            .unwrap();
        drop(FreshCopy(Some(copy.clone())));
        assert!(!copy.join("Game.exe").exists());
        assert!(copy.join("www/map.json").exists());
        assert!(copy.join(UNFINISHED_COPY).exists());
        drop(in_use);
        drop(FreshCopy(Some(copy.clone())));
        assert!(!copy.exists());
    }

    #[test]
    fn an_unfinished_copy_is_not_copied_again() {
        let temp = tempdir();
        let game = temp.path().join("game-es");
        fs::create_dir(&game).unwrap();
        fs::write(game.join("half.dat"), "half").unwrap();
        fs::write(game.join(UNFINISHED_COPY), "").unwrap();
        let destination = temp.path().join("copy");
        let error = copy_dir_for_inject(&game, &destination).unwrap_err();
        assert!(error.to_string().contains("unfinished"), "{error}");
        assert!(!destination.exists());
    }

    #[tokio::test]
    async fn an_unfinished_copy_is_refused_before_its_backup() {
        let (_guards, injector, game_dir, output_dir) = setup_contained_injector();
        fs::write(game_dir.join(UNFINISHED_COPY), "").unwrap();
        let error = replace_into(&injector, &game_dir, &output_dir)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unfinished"), "{error}");
        assert!(injector.backup_manager.list_backups().unwrap().is_empty());
        assert!(!output_dir.join("mygame-es").exists());
    }

    #[tokio::test]
    async fn an_add_injection_with_an_output_folder_is_refused() {
        let (_guards, injector, game, output) = setup_contained_injector();
        let (tx, _rx) = mpsc::channel(100);
        let error = injector
            .inject(
                &game,
                "contained",
                OutputMode::Add,
                vec!["es".into()],
                Some(output),
                tx,
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("leave out output_dir"),
            "{error}"
        );
        assert!(injector.backup_manager.list_backups().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unfinished_copy_is_not_opened_or_injected_as_a_game() {
        let (_guards, injector, game, output) = setup_contained_injector();
        fs::write(game.join(UNFINISHED_COPY), "").unwrap();
        let before = fs::read(game.join("game.mock")).unwrap();
        let error = crate::project::lock_game_source(&game).err().unwrap();
        assert!(error.to_string().contains("unfinished"), "{error}");
        let error = inject_direct(
            &injector.registry,
            &injector.db,
            &injector.backup_manager,
            &game,
            "contained",
            &["es".into()],
        )
        .unwrap_err();
        assert!(error.to_string().contains("unfinished"), "{error}");
        assert_eq!(fs::read(game.join("game.mock")).unwrap(), before);
        assert!(injector.backup_manager.list_backups().unwrap().is_empty());
        // The mark is what stops it.
        fs::remove_file(game.join(UNFINISHED_COPY)).unwrap();
        let report = replace_into(&injector, &game, &output).await.unwrap();
        assert_eq!(report.languages_processed, ["es"]);
    }

    #[tokio::test]
    async fn a_copy_that_the_project_cannot_record_does_not_stay() {
        let (mut guards, mut injector, game, output) = setup_contained_injector();
        // Dropped after the injector, which has the project open.
        guards.push(tempdir());
        let path = guards.last().unwrap().path().join("project.db");
        let db = Database::open(&path).unwrap();
        let rows = injector.db.get_entries(&EntryFilter::default()).unwrap();
        db.save_entries(&rows).unwrap();
        injector.db = Arc::new(db);
        let other = rusqlite::Connection::open(&path).unwrap();
        other
            .execute_batch("CREATE TRIGGER full BEFORE INSERT ON injected_files BEGIN SELECT RAISE(FAIL, 'disk full'); END;")
            .unwrap();
        assert!(replace_into(&injector, &game, &output).await.is_err());
        assert!(!output.join("mygame-es").exists());
        other.execute_batch("DROP TRIGGER full;").unwrap();
        let report = replace_into(&injector, &game, &output).await.unwrap();
        assert_eq!(report.languages_processed, ["es"]);
    }

    #[tokio::test]
    async fn a_copy_that_exists_is_refused_without_another_backup() {
        let (_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let first = replace_into(&injector, &game_dir, &output_dir)
            .await
            .unwrap();
        assert!(!first.backup_id.is_empty());
        let copy = output_dir.join("mygame-es");
        fs::write(copy.join("save.dat"), "my game").unwrap();

        let second = replace_into(&injector, &game_dir, &output_dir)
            .await
            .unwrap();
        assert!(second.languages_processed.is_empty());
        let (lang, reason) = &second.languages_failed[0];
        assert_eq!(lang, "es");
        assert!(reason.contains("already exists"), "{reason}");
        assert!(reason.contains("mygame-es"), "{reason}");
        assert_eq!(second.backup_id, "");
        assert_eq!(injector.backup_manager.list_backups().unwrap().len(), 1);
        assert_eq!(
            fs::read_to_string(copy.join("save.dat")).unwrap(),
            "my game"
        );
    }

    #[tokio::test]
    async fn a_copy_inside_the_game_is_refused() {
        let (_guards, injector, game_dir, _output_dir) = setup_contained_injector();
        for output in [game_dir.clone(), game_dir.join("new").join("folder")] {
            let error = replace_into(&injector, &game_dir, &output)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("inside the game"), "{error}");
        }
        assert!(!game_dir.join("mygame-es").exists());
        assert!(!game_dir.join("new").exists());
        assert!(injector.backup_manager.list_backups().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_copy_without_enough_free_space_is_refused_before_the_backup() {
        use crate::patch::diskspace::ForcedSpace;
        let (_guards, injector, game_dir, output_dir) = setup_contained_injector();
        // The game has a few bytes, and no volume may be filled completely.
        let forced = ForcedSpace::set(1 << 20, 10 << 30);
        let error = replace_into(&injector, &game_dir, &output_dir.join("new"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("not enough free disk space"), "{error}");
        assert!(!output_dir.join("new").exists());
        assert!(injector.backup_manager.list_backups().unwrap().is_empty());
        drop(forced);
        let report = replace_into(&injector, &game_dir, &output_dir)
            .await
            .unwrap();
        assert_eq!(report.languages_processed, ["es"]);
    }

    #[test]
    fn an_injection_without_space_for_its_working_copy_makes_no_backup() {
        use crate::patch::diskspace::ForcedSpace;
        let (_guards, injector, game_dir, _output_dir) = setup_contained_injector();
        let inject = || {
            inject_direct(
                &injector.registry,
                &injector.db,
                &injector.backup_manager,
                &game_dir,
                "contained",
                &["es".into()],
            )
        };
        let forced = ForcedSpace::set(1, 1 << 40);
        let error = inject().unwrap_err().to_string();
        assert!(
            error.starts_with("patch error: not enough free disk space for a working copy"),
            "{error}"
        );
        assert!(injector.backup_manager.list_backups().unwrap().is_empty());
        assert!(!game_dir
            .join(crate::injection_transaction::STORE_DIR)
            .exists());
        drop(forced);
        inject().unwrap();
    }

    #[tokio::test]
    async fn test_replace_rejects_multiple_languages_for_one_database() {
        let (_injector_guards, injector, game_dir, output_dir) = setup_injector();
        let (tx, _rx) = mpsc::channel(100);

        let error = injector
            .inject(
                &game_dir,
                "mock",
                OutputMode::Replace,
                vec!["es".to_string(), "fr".to_string(), "de".to_string()],
                Some(output_dir.clone()),
                tx,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("separate pivot/database"));
        assert!(!output_dir.join("mygame-es").exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_replace_copies_on_windows() {
        let (_injector_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let (tx, mut rx) = mpsc::channel(100);

        let report = injector
            .inject(
                &game_dir,
                "contained",
                OutputMode::Replace,
                vec!["es".to_string()],
                Some(output_dir.clone()),
                tx,
            )
            .await
            .unwrap();

        rx.close();
        while rx.recv().await.is_some() {}

        assert_eq!(report.languages_processed.len(), 1);
        let png = output_dir.join("mygame-es").join("image.png");
        assert!(png.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_replace_output_does_not_share_inodes_with_original_on_unix() {
        let (_injector_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let (tx, mut rx) = mpsc::channel(100);

        injector
            .inject(
                &game_dir,
                "contained",
                OutputMode::Replace,
                vec!["es".to_string()],
                Some(output_dir.clone()),
                tx,
            )
            .await
            .unwrap();

        rx.close();
        while rx.recv().await.is_some() {}

        let png = output_dir.join("mygame-es").join("image.png");
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(&png).unwrap();
        let original = fs::metadata(game_dir.join("image.png")).unwrap();
        assert_ne!((meta.dev(), meta.ino()), (original.dev(), original.ino()));
        assert_eq!(meta.nlink(), 1);
    }

    #[tokio::test]
    async fn test_add_single_language() {
        let (_injector_guards, injector, game_dir, _output_dir) = setup_injector();
        let (tx, mut rx) = mpsc::channel(100);

        let report = injector
            .inject(
                &game_dir,
                "mock",
                OutputMode::Add,
                vec!["fr".to_string()],
                None,
                tx,
            )
            .await
            .unwrap();

        rx.close();
        while rx.recv().await.is_some() {}

        assert_eq!(report.languages_processed, vec!["fr"]);
        assert!(game_dir.join("tl").join("fr").exists());
        assert_eq!(
            report.injected_roots.get("fr"),
            Some(&game_dir),
            "Add mode must report the game path itself as the injected root"
        );
    }

    #[tokio::test]
    async fn separate_language_databases_keep_separate_values() {
        let (_es_guards, es, es_game, _) = setup_injector();
        let (_fr_guards, fr, fr_game, _) = setup_injector();
        es.db
            .save_translation("mock#0", "Español", "manual")
            .await
            .unwrap();
        fr.db
            .save_translation("mock#0", "Français", "manual")
            .await
            .unwrap();

        let (es_tx, _es_rx) = mpsc::channel(10);
        es.inject(
            &es_game,
            "mock",
            OutputMode::Add,
            vec!["es".into()],
            None,
            es_tx,
        )
        .await
        .unwrap();
        let (fr_tx, _fr_rx) = mpsc::channel(10);
        fr.inject(
            &fr_game,
            "mock",
            OutputMode::Add,
            vec!["fr".into()],
            None,
            fr_tx,
        )
        .await
        .unwrap();

        let es_text = fs::read_to_string(es_game.join("tl/es/mock.txt")).unwrap();
        let fr_text = fs::read_to_string(fr_game.join("tl/fr/mock.txt")).unwrap();
        assert!(es_text.contains("mock#0=Español"));
        assert!(fr_text.contains("mock#0=Français"));
        assert!(!es_text.contains("Français"));
        assert!(!fr_text.contains("Español"));
    }

    #[tokio::test]
    async fn test_add_rejects_multiple_languages_for_one_database() {
        let (_injector_guards, injector, game_dir, _output_dir) = setup_injector();
        let (tx, _rx) = mpsc::channel(100);

        let error = injector
            .inject(
                &game_dir,
                "mock",
                OutputMode::Add,
                vec!["fr".to_string(), "de".to_string()],
                None,
                tx,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("separate pivot/database"));
        assert!(!game_dir.join("tl").exists());
    }

    #[tokio::test]
    async fn test_backup_created_before_inject() {
        let (_injector_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let (tx, mut rx) = mpsc::channel(100);

        // Replace mode with output_dir skips backup (original untouched)
        let report = injector
            .inject(
                &game_dir,
                "contained",
                OutputMode::Replace,
                vec!["es".to_string()],
                Some(output_dir),
                tx,
            )
            .await
            .unwrap();

        rx.close();
        while rx.recv().await.is_some() {}

        // Replace retains its recovery backup even though entry paths are now
        // remapped into the output copy before plugin dispatch.
        assert_ne!(
            report.backup_id, "skip-replace-mode",
            "Replace mode with an output_dir must not skip the backup"
        );
        assert_ne!(
            report.backup_id, "none",
            "a backup must have been created, not merely attempted"
        );
    }

    #[tokio::test]
    async fn test_backup_failure_is_fatal_and_nothing_is_injected() {
        // An unsuccessful backup must refuse the operation before any copy or
        // injection, keeping the promised recovery path available.
        let (_game_guard, game_dir) = make_game_dir();
        let output_dir_guard = tempdir();
        let output_dir = output_dir_guard.path().join("output");
        fs::create_dir_all(&output_dir).unwrap();
        // A backup root that is a FILE: create_backup cannot create its
        // timestamp directory under it, on any platform.
        let bad_backup_root_guard = tempdir();
        let bad_backup_root = bad_backup_root_guard.path().join("not_a_dir");
        fs::write(&bad_backup_root, b"occupied").unwrap();

        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut entries = vec![StringEntry::new(
            "mock#0",
            "Hello",
            PathBuf::from("game.mock"),
        )];
        entries[0].translation = Some("Hola".to_string());
        db.save_entries(&entries).unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(MockFormatPlugin));
        let injector = MultiLangInjector::new(
            Arc::new(registry),
            db,
            Arc::new(BackupManager::new(bad_backup_root)),
        );

        let (tx, mut rx) = mpsc::channel(100);
        let err = injector
            .inject(
                &game_dir,
                "mock",
                OutputMode::Replace,
                vec!["es".to_string()],
                Some(output_dir.clone()),
                tx,
            )
            .await
            .expect_err("a failed backup must refuse the injection, not shrug");
        rx.close();
        while rx.recv().await.is_some() {}

        assert!(
            err.to_string().contains("without a backup"),
            "the refusal must say why the backup matters: {err}"
        );
        assert!(
            !output_dir.join("mygame-es").exists(),
            "nothing may be copied or injected after the backup failed"
        );
    }

    #[tokio::test]
    async fn test_backup_created_for_add_mode() {
        let (_injector_guards, injector, game_dir, _output_dir) = setup_injector();
        let (tx, mut rx) = mpsc::channel(100);

        // Add mode should create a real backup
        injector
            .inject(
                &game_dir,
                "mock",
                OutputMode::Add,
                vec!["es".to_string()],
                None,
                tx,
            )
            .await
            .unwrap();

        rx.close();
        while rx.recv().await.is_some() {}

        let backups = injector.backup_manager.list_backups().unwrap();
        assert!(!backups.is_empty());
    }

    #[tokio::test]
    async fn test_single_language_plugin_failure_is_reported() {
        let (_game_guard, game_dir) = make_game_dir();
        let backup_root_guard = tempdir();
        let backup_root = backup_root_guard.path().join("backups");

        let db = Arc::new(Database::open_in_memory().unwrap());
        let backup = Arc::new(BackupManager::new(backup_root));

        let entries = vec![StringEntry::new(
            "mock#0",
            "Hello",
            PathBuf::from("game.mock"),
        )];
        db.save_entries(&entries).unwrap();

        // Register a plugin where inject_add fails for the requested language.
        struct FailOnBadLang;
        impl FormatPlugin for FailOnBadLang {
            fn id(&self) -> &str {
                "failmock"
            }
            fn name(&self) -> &str {
                "Fail Mock"
            }
            fn supported_extensions(&self) -> &[&str] {
                &[".mock"]
            }
            fn supported_modes(&self) -> Vec<OutputMode> {
                vec![OutputMode::Add]
            }
            fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
                Ok(vec![])
            }
            fn inject(&self, _: &Path, _: &[StringEntry]) -> Result<InjectionReport> {
                Ok(InjectionReport {
                    skip_reasons: Default::default(),
                    files_modified: 0,
                    strings_written: 0,
                    strings_skipped: 0,
                    warnings: vec![],
                    files_written: vec![],
                })
            }
            fn inject_add(
                &self,
                _path: &Path,
                lang: &str,
                _entries: &[StringEntry],
            ) -> Result<InjectionReport> {
                if lang == "bad" {
                    return Err(LocustError::InjectionError("bad language".to_string()));
                }
                fs::create_dir_all(_path.join("tl").join(lang))?;
                Ok(InjectionReport {
                    skip_reasons: Default::default(),
                    files_modified: 1,
                    strings_written: 1,
                    strings_skipped: 0,
                    warnings: vec![],
                    files_written: vec![],
                })
            }
        }

        let mut registry = FormatRegistry::new();
        registry.register(Box::new(FailOnBadLang));
        let injector = MultiLangInjector::new(Arc::new(registry), db, backup);

        let (tx, mut rx) = mpsc::channel(100);

        let report = injector
            .inject(
                &game_dir,
                "failmock",
                OutputMode::Add,
                vec!["bad".to_string()],
                None,
                tx,
            )
            .await
            .unwrap();

        rx.close();
        while rx.recv().await.is_some() {}

        assert!(report.languages_processed.is_empty());
        assert_eq!(report.languages_failed.len(), 1);
        assert_eq!(report.languages_failed[0].0, "bad");
    }

    // ─── Recording seam tests: record_multilang_injection is the mandatory
    // companion to MultiLangInjector::inject for EVERY caller ───────────────

    /// A plugin that writes INSIDE the tree it is handed — the containment
    /// check must pass and the write must be recorded under that root.
    struct ContainedMock;

    impl FormatPlugin for ContainedMock {
        fn id(&self) -> &str {
            "contained"
        }
        fn name(&self) -> &str {
            "Contained Mock"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".mock"]
        }
        fn supported_modes(&self) -> Vec<OutputMode> {
            vec![OutputMode::Replace]
        }
        fn extract(&self, _path: &Path) -> Result<Vec<StringEntry>> {
            Ok(vec![])
        }
        fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
            let out = path.join("game.injected");
            let lines: Vec<String> = entries
                .iter()
                .filter_map(|e| e.translation.as_ref().map(|t| format!("{}={}", e.id, t)))
                .collect();
            fs::write(&out, lines.join("\n"))?;
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 1,
                strings_written: lines.len(),
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: vec![out],
            })
        }
    }

    fn setup_contained_injector() -> (Vec<tempfile::TempDir>, MultiLangInjector, PathBuf, PathBuf) {
        let (_game_guard, game_dir) = make_game_dir();
        let backup_root_guard = tempdir();
        let backup_root = backup_root_guard.path().join("backups");
        let output_dir_guard = tempdir();
        let output_dir = output_dir_guard.path().join("output");
        fs::create_dir_all(&output_dir).unwrap();

        let db = Arc::new(Database::open_in_memory().unwrap());
        let backup = Arc::new(BackupManager::new(backup_root));
        let mut entries = vec![StringEntry::new(
            "mock#0",
            "Hello",
            PathBuf::from("game.mock"),
        )];
        entries[0].translation = Some("Hola".to_string());
        db.save_entries(&entries).unwrap();

        let mut registry = FormatRegistry::new();
        registry.register(Box::new(ContainedMock));
        let injector = MultiLangInjector::new(Arc::new(registry), db, backup);
        (
            vec![_game_guard, backup_root_guard, output_dir_guard],
            injector,
            game_dir,
            output_dir,
        )
    }

    #[tokio::test]
    async fn replace_after_restored_direct_does_not_copy_game_bound_history() {
        let (_injector_guards, injector, game, output) = setup_contained_injector();
        fs::create_dir(game.join(".locust-injections-notes")).unwrap();
        fs::write(game.join(".locust-injections-notes/user.txt"), b"user").unwrap();
        fs::create_dir_all(game.join("assets/.locust-injections")).unwrap();
        fs::write(game.join("assets/.locust-injections/user.txt"), b"nested").unwrap();
        fs::create_dir_all(game.join(".locust")).unwrap();
        fs::write(game.join(".locust/user.txt"), b"existing metadata").unwrap();
        let direct = inject_direct(
            &injector.registry,
            &injector.db,
            &injector.backup_manager,
            &game,
            "contained",
            &["es".into()],
        )
        .unwrap();
        assert!(crate::injection_transaction::validate_store(&game).unwrap());
        let source_marker = fs::read(game.join(".locust-injections/store.json")).unwrap();
        assert!(game.join("game.injected").is_file());
        // Replace refuses active Direct outputs. Restore the verified original
        // first, retaining committed history to exercise copy exclusion safely.
        injector.backup_manager.restore(&direct.backup_id).unwrap();
        assert!(!game.join("game.injected").exists());
        assert_eq!(fs::read(game.join("game.mock")).unwrap(), b"");
        assert_eq!(fs::read(game.join("image.png")).unwrap(), b"fake png data");
        assert!(crate::injection_transaction::validate_store(&game).unwrap());
        assert!(crate::injection_transaction::status(&game)
            .unwrap()
            .applied
            .is_empty());
        let source_history = || {
            WalkDir::new(game.join(crate::injection_transaction::STORE_DIR))
                .into_iter()
                .map(|entry| entry.unwrap())
                .filter(|entry| entry.file_type().is_file())
                .map(|entry| (entry.path().to_path_buf(), fs::read(entry.path()).unwrap()))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let restored_history = source_history();
        let (tx, _rx) = mpsc::channel(10);
        let report = injector
            .inject(
                &game,
                "contained",
                OutputMode::Replace,
                vec!["es".into()],
                Some(output),
                tx,
            )
            .await
            .unwrap();
        assert!(
            report.languages_failed.is_empty(),
            "{:?}",
            report.languages_failed
        );
        let copy = &report.injected_roots["es"];
        assert!(!copy.join(crate::injection_transaction::STORE_DIR).exists());
        assert_eq!(
            fs::read(copy.join(".locust-injections-notes/user.txt")).unwrap(),
            b"user"
        );
        assert_eq!(
            fs::read(copy.join("assets/.locust-injections/user.txt")).unwrap(),
            b"nested"
        );
        assert_eq!(
            fs::read(copy.join(".locust/user.txt")).unwrap(),
            b"existing metadata"
        );
        // Relative entries are deliberately reusable against the selected copy.
        inject_direct(
            &injector.registry,
            &injector.db,
            &injector.backup_manager,
            copy,
            "contained",
            &["es".into()],
        )
        .unwrap();
        assert!(crate::injection_transaction::validate_store(copy).unwrap());
        assert!(crate::injection_transaction::status(copy)
            .unwrap()
            .pending
            .is_none());
        assert_eq!(
            fs::read(game.join(".locust-injections/store.json")).unwrap(),
            source_marker
        );
        assert_ne!(
            fs::read(copy.join(".locust-injections/store.json")).unwrap(),
            source_marker
        );
        assert_eq!(source_history(), restored_history);
    }

    #[tokio::test]
    async fn replace_rejects_unknown_and_pending_before_backup_or_output() {
        for pending in [false, true] {
            let (_injector_guards, injector, game, output) = setup_contained_injector();
            let metadata = game.join(crate::injection_transaction::STORE_DIR);
            if pending {
                let result = crate::injection_transaction::run(
                    &game,
                    "contained",
                    Some("es"),
                    || Ok(()),
                    |_, selection| ContainedMock.inject(selection, &[]),
                    |_| Err::<(), _>(LocustError::InjectionError("record interrupted".into())),
                );
                assert!(result.is_err());
                assert!(crate::injection_transaction::status(&game)
                    .unwrap()
                    .pending
                    .is_some());
            } else {
                fs::create_dir(&metadata).unwrap();
                fs::write(metadata.join("user.txt"), b"unrecognized user data").unwrap();
            }
            let output_count = fs::read_dir(&output).unwrap().count();
            let (tx, _rx) = mpsc::channel(10);
            assert!(injector
                .inject(
                    &game,
                    "contained",
                    OutputMode::Replace,
                    vec!["es".into()],
                    Some(output.clone()),
                    tx
                )
                .await
                .is_err());
            assert!(injector.backup_manager.list_backups().unwrap().is_empty());
            assert_eq!(fs::read_dir(&output).unwrap().count(), output_count);
            // The standalone copying seam must enforce the same preflight.
            let destination = output.join("standalone");
            assert!(copy_dir_for_inject(&game, &destination).is_err());
            assert!(!destination.exists());
            if !pending {
                assert_eq!(
                    fs::read(metadata.join("user.txt")).unwrap(),
                    b"unrecognized user data"
                );
            }
        }
    }

    #[tokio::test]
    async fn replace_keeps_source_lock_through_plugin_dispatch() {
        struct CheckLock(PathBuf);
        impl FormatPlugin for CheckLock {
            fn id(&self) -> &str {
                "locked-copy"
            }
            fn name(&self) -> &str {
                "Locked Copy"
            }
            fn supported_extensions(&self) -> &[&str] {
                &["mock"]
            }
            fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
                Ok(vec![])
            }
            fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
                assert!(crate::patch::GameLock::acquire(&self.0).is_err());
                assert!(
                    crate::patch::GameLock::acquire(path).is_err(),
                    "destination must stay locked through plugin inject"
                );
                ContainedMock.inject(path, entries)
            }
        }
        let (_injector_guards, mut injector, game, output) = setup_contained_injector();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(CheckLock(game.clone())));
        injector.registry = Arc::new(registry);
        let (tx, _rx) = mpsc::channel(10);
        let report = injector
            .inject(
                &game,
                "locked-copy",
                OutputMode::Replace,
                vec!["es".into()],
                Some(output),
                tx,
            )
            .await
            .unwrap();
        assert!(report.languages_failed.is_empty());
        assert_eq!(report.languages_processed, vec!["es"]);
        assert!(crate::patch::GameLock::acquire(&game).is_ok());
        let dest = report.injected_roots.get("es").expect("dest root");
        assert!(crate::patch::GameLock::acquire(dest).is_ok());
    }

    #[test]
    fn replace_copy_rejects_a_lock_for_another_game() {
        let source = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let lock = crate::patch::GameLock::acquire(other.path()).unwrap();
        let destination = other.path().join("output");
        assert!(copy_dir_for_inject_under_lock(source.path(), &destination, &lock).is_err());
        assert!(!destination.exists());
    }

    #[test]
    fn default_plugin_dispatch_rejects_a_guard_for_another_root() {
        let source = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let lock = crate::patch::GameLock::acquire(other.path()).unwrap();
        let result = ContainedMock.inject_under_lock(source.path(), &[], &lock);
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("different game root"));
        assert_eq!(fs::read_dir(source.path()).unwrap().count(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn replace_copy_excludes_validated_history_with_windows_case_alias() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        fs::write(source.path().join("game.mock"), b"Hello").unwrap();
        let metadata = source.path().join(".LOCUST-INJECTIONS");
        fs::create_dir(&metadata).unwrap();
        fs::write(
            metadata.join("store.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "kind": "locust-injection-store",
                "game_root": source.path().canonicalize().unwrap()
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(crate::injection_transaction::validate_store(source.path()).unwrap());
        let destination = output.path().join("copy");
        copy_dir_for_inject(source.path(), &destination).unwrap();
        assert!(!destination.join(".LOCUST-INJECTIONS").exists());
        assert_eq!(fs::read(destination.join("game.mock")).unwrap(), b"Hello");
    }

    thread_local! {
        static STOLEN_DEST_LOCK: RefCell<Option<crate::patch::GameLock>> = const { RefCell::new(None) };
        static DEST_LOCK_OBSERVATIONS: Cell<usize> = const { Cell::new(0) };
    }

    struct DestLockSeam;
    impl Drop for DestLockSeam {
        fn drop(&mut self) {
            REPLACE_BEFORE_DEST_LOCK.with(|hook| hook.set(None));
            REPLACE_AFTER_DEST_LOCK.with(|hook| hook.set(None));
            STOLEN_DEST_LOCK.with(|slot| *slot.borrow_mut() = None);
            DEST_LOCK_OBSERVATIONS.with(|count| count.set(0));
        }
    }

    fn steal_reserved_dest(path: &Path) {
        STOLEN_DEST_LOCK.with(|slot| {
            *slot.borrow_mut() = Some(crate::patch::GameLock::acquire(path).unwrap());
        });
    }

    fn observe_dest_locked(path: &Path) {
        assert!(
            crate::patch::GameLock::acquire(path).is_err(),
            "destination must be locked: {}",
            path.display()
        );
        DEST_LOCK_OBSERVATIONS.with(|count| count.set(count.get() + 1));
    }

    #[tokio::test]
    async fn test_record_multilang_injection_records_every_processed_language() {
        let (_injector_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let decoy = injector.backup_manager.create_backup(&game_dir).unwrap();
        let (tx, mut rx) = mpsc::channel(100);
        let langs = vec!["es".to_string()];
        let report = injector
            .inject(
                &game_dir,
                "contained",
                OutputMode::Replace,
                langs.clone(),
                Some(output_dir.clone()),
                tx,
            )
            .await
            .unwrap();
        rx.close();
        while rx.recv().await.is_some() {}

        assert_eq!(
            report.recording_outcomes.get("es"),
            Some(&RecordOutcome::Recorded { files: 1 })
        );
        let rec = injector
            .db
            .get_injection(Some("es"))
            .unwrap()
            .expect("Replace must record under lock before returning");
        let backup = rec
            .pristine_backup
            .as_ref()
            .expect("Replace must store exact backup provenance");
        assert_eq!(backup.id, report.backup_id);
        assert_ne!(
            backup.id, decoy.id,
            "must not pair the latest leftover backup"
        );
        assert!(
            crate::database::paths_identical(&backup.source_path, &game_dir),
            "source_path must be the original selected game, got {}",
            backup.source_path.display()
        );
        let expected_store = std::path::absolute(injector.backup_manager.root()).unwrap();
        assert_eq!(
            backup.storage_root.as_ref(),
            Some(&expected_store),
            "storage_root must be the absolute backup store"
        );
        assert!(
            crate::database::paths_identical(&rec.root, &output_dir.join("mygame-es")),
            "the recording root must be the per-language copy, got {}",
            rec.root.display()
        );
        assert_eq!(rec.files.len(), 1);
        assert_eq!(rec.files[0].rel, "game.injected");

        let recorded_before = serde_json::to_value(&rec).unwrap();
        let outcomes =
            record_multilang_injection(&injector.db, &report, &langs, &|_| "remedy".to_string())
                .unwrap();
        assert_eq!(
            outcomes,
            vec![("es".to_string(), RecordOutcome::Recorded { files: 1 })]
        );
        let recorded_after = injector.db.get_injection(Some("es")).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&recorded_after).unwrap(),
            recorded_before,
            "the Replace companion must never rehash or rewrite a completed recording"
        );
    }

    #[tokio::test]
    async fn test_record_multilang_injection_containment_failure_is_loud_and_records_nothing() {
        // MockFormatPlugin writes `<dest>.injected` — a SIBLING of the
        // per-language copy, outside its root. Recording must hard-fail inside
        // the injector and persist nothing for that language.
        let (_injector_guards, injector, game_dir, output_dir) = setup_injector();
        let (tx, mut rx) = mpsc::channel(100);
        let langs = vec!["es".to_string()];
        let err = injector
            .inject(
                &game_dir,
                "mock",
                OutputMode::Replace,
                langs.clone(),
                Some(output_dir),
                tx,
            )
            .await
            .expect_err("outside writes must fail Replace before a companion rehash");
        rx.close();
        while rx.recv().await.is_some() {}

        let msg = err.to_string();
        assert!(
            msg.contains("OUTSIDE its target root"),
            "the containment violation must be loud: {msg}"
        );
        assert!(
            msg.contains("Nothing was recorded"),
            "the caller must know no recording exists: {msg}"
        );
        assert!(
            msg.contains(REPLACE_RECORD_REMEDY),
            "the injector remedy must be attached: {msg}"
        );
        let backups = injector.backup_manager.list_backups().unwrap();
        assert_eq!(backups.len(), 1);
        assert!(
            msg.contains(&format!("Backup {}", backups[0].id)),
            "the backup that holds the pre-injection files must be named: {msg}"
        );
        assert!(
            injector.db.get_injection(Some("es")).unwrap().is_none(),
            "a containment failure must record NOTHING"
        );
    }

    #[test]
    fn replace_copy_holds_destination_lock_before_bytes() {
        let _seam = DestLockSeam;
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("game.mock"), b"Hello").unwrap();
        let destination = source.path().join("copy");
        REPLACE_AFTER_DEST_LOCK.with(|hook| hook.set(Some(observe_dest_locked)));
        copy_dir_for_inject(source.path(), &destination).unwrap();
        assert!(
            DEST_LOCK_OBSERVATIONS.with(|count| count.get()) >= 1,
            "destination lock must be observed before copy bytes"
        );
        assert_eq!(fs::read(destination.join("game.mock")).unwrap(), b"Hello");
        assert!(crate::patch::GameLock::acquire(&destination).is_ok());
    }

    #[test]
    fn replace_busy_destination_after_reserve_does_not_delete() {
        let _seam = DestLockSeam;
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("game.mock"), b"Hello").unwrap();
        let output = tempfile::tempdir().unwrap();
        let destination = output.path().join("copy");
        REPLACE_BEFORE_DEST_LOCK.with(|hook| hook.set(Some(steal_reserved_dest)));
        let err = copy_dir_for_inject(source.path(), &destination).unwrap_err();
        assert!(
            err.to_string().contains("game busy"),
            "a competing dest lock must fail closed: {err}"
        );
        assert!(destination.exists(), "busy destination must not be deleted");
        assert!(
            !destination.join("game.mock").exists(),
            "bytes must not be copied under a competing dest lock"
        );
        STOLEN_DEST_LOCK.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(fs::read(source.path().join("game.mock")).unwrap(), b"Hello");
    }

    #[tokio::test]
    async fn replace_holds_destination_lock_through_copy_inject_and_record() {
        let _seam = DestLockSeam;
        let (_injector_guards, injector, game, output) = setup_contained_injector();
        REPLACE_AFTER_DEST_LOCK.with(|hook| hook.set(Some(observe_dest_locked)));
        let (tx, _rx) = mpsc::channel(10);
        let report = injector
            .inject(
                &game,
                "contained",
                OutputMode::Replace,
                vec!["es".into()],
                Some(output),
                tx,
            )
            .await
            .unwrap();
        assert!(report.languages_failed.is_empty());
        assert_eq!(
            DEST_LOCK_OBSERVATIONS.with(|count| count.get()),
            2,
            "destination lock must be observed during copy and again during record"
        );
        let dest = report.injected_roots.get("es").unwrap();
        assert!(crate::patch::GameLock::acquire(dest).is_ok());
        assert!(injector.db.get_injection(Some("es")).unwrap().is_some());
    }

    #[tokio::test]
    async fn replace_plugin_failure_does_not_record() {
        struct FailInject;
        impl FormatPlugin for FailInject {
            fn id(&self) -> &str {
                "fail-replace"
            }
            fn name(&self) -> &str {
                "Fail Replace"
            }
            fn supported_extensions(&self) -> &[&str] {
                &[".mock"]
            }
            fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
                Ok(vec![])
            }
            fn inject(&self, _: &Path, _: &[StringEntry]) -> Result<InjectionReport> {
                Err(LocustError::InjectionError("plugin refused".into()))
            }
        }
        let (_injector_guards, mut injector, game, output) = setup_contained_injector();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(FailInject));
        injector.registry = Arc::new(registry);
        let (tx, _rx) = mpsc::channel(10);
        let report = injector
            .inject(
                &game,
                "fail-replace",
                OutputMode::Replace,
                vec!["es".into()],
                Some(output.clone()),
                tx,
            )
            .await
            .unwrap();
        assert_eq!(report.languages_failed.len(), 1);
        assert!(report.languages_processed.is_empty());
        assert!(report.recording_outcomes.is_empty());
        // The next try needs the folder, and nobody can use half a game.
        assert_eq!(std::fs::read_dir(&output).unwrap().count(), 0);
        assert!(injector.db.get_injection(Some("es")).unwrap().is_none());
    }

    #[tokio::test]
    async fn replace_zero_write_preserves_previous_provenance() {
        struct ZeroWrite;
        impl FormatPlugin for ZeroWrite {
            fn id(&self) -> &str {
                "zero-replace"
            }
            fn name(&self) -> &str {
                "Zero Replace"
            }
            fn supported_extensions(&self) -> &[&str] {
                &[".mock"]
            }
            fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
                Ok(vec![])
            }
            fn inject(&self, _: &Path, _: &[StringEntry]) -> Result<InjectionReport> {
                Ok(InjectionReport {
                    skip_reasons: Default::default(),
                    files_modified: 0,
                    strings_written: 0,
                    strings_skipped: 0,
                    warnings: Vec::new(),
                    files_written: Vec::new(),
                })
            }
        }
        let (_injector_guards, injector, game, output) = setup_contained_injector();
        let (tx, _rx) = mpsc::channel(10);
        let first = injector
            .inject(
                &game,
                "contained",
                OutputMode::Replace,
                vec!["es".into()],
                Some(output.clone()),
                tx,
            )
            .await
            .unwrap();
        let previous = injector.db.get_injection(Some("es")).unwrap().unwrap();
        assert_eq!(
            first.recording_outcomes.get("es"),
            Some(&RecordOutcome::Recorded { files: 1 })
        );

        let mut registry = FormatRegistry::new();
        registry.register(Box::new(ZeroWrite));
        let zero = MultiLangInjector::new(
            Arc::new(registry),
            injector.db.clone(),
            injector.backup_manager.clone(),
        );
        let empty_out_guard = tempdir();
        let empty_out = empty_out_guard.path().join("output-zero");
        fs::create_dir_all(&empty_out).unwrap();
        let (tx, _rx) = mpsc::channel(10);
        let second = zero
            .inject(
                &game,
                "zero-replace",
                OutputMode::Replace,
                vec!["es".into()],
                Some(empty_out),
                tx,
            )
            .await
            .unwrap();
        assert_eq!(
            second.recording_outcomes.get("es"),
            Some(&RecordOutcome::KeptPrevious {
                recorded_at: previous.recorded_at.clone()
            })
        );
        let kept = injector.db.get_injection(Some("es")).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&kept).unwrap(),
            serde_json::to_value(&previous).unwrap(),
            "a zero-write Replace must not clobber prior recording or provenance"
        );
    }

    #[tokio::test]
    async fn replace_records_file_source_with_destination_root() {
        let parent_guard = tempdir();
        let parent = parent_guard.path().to_path_buf();
        let file = parent.join("game.mock");
        fs::write(&file, b"Hello").unwrap();
        let backup_root_guard = tempdir();
        let backup_root = backup_root_guard.path().join("backups");
        let output_dir_guard = tempdir();
        let output_dir = output_dir_guard.path().join("output");
        fs::create_dir_all(&output_dir).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut entries = vec![StringEntry::new("mock#0", "Hello", file.clone())];
        entries[0].translation = Some("Hola".into());
        db.save_entries(&entries).unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(ContainedMock));
        let injector = MultiLangInjector::new(
            Arc::new(registry),
            db,
            Arc::new(BackupManager::new(backup_root.clone())),
        );
        let (tx, _rx) = mpsc::channel(10);
        let report = injector
            .inject(
                &file,
                "contained",
                OutputMode::Replace,
                vec!["es".into()],
                Some(output_dir.clone()),
                tx,
            )
            .await
            .unwrap();
        assert!(
            report.languages_failed.is_empty(),
            "{:?}",
            report.languages_failed
        );
        let dest = output_dir.join("game.mock-es");
        assert_eq!(report.injected_roots.get("es"), Some(&dest));
        let rec = injector.db.get_injection(Some("es")).unwrap().unwrap();
        assert!(crate::database::paths_identical(&rec.root, &dest));
        let backup = rec.pristine_backup.expect("file-source provenance");
        assert!(
            crate::database::paths_identical(&backup.source_path, &file),
            "source_path must be the selected file, got {}",
            backup.source_path.display()
        );
        assert_eq!(
            backup.storage_root.as_ref(),
            Some(&std::path::absolute(&backup_root).unwrap())
        );
        assert_eq!(fs::read(&file).unwrap(), b"Hello");
    }

    #[test]
    fn replace_companion_refuses_missing_recording_outcomes() {
        let db = Database::open_in_memory().unwrap();
        let mut reports = HashMap::new();
        reports.insert(
            "es".into(),
            InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 1,
                strings_written: 1,
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: vec![PathBuf::from("game.injected")],
            },
        );
        let mut injected_roots = HashMap::new();
        injected_roots.insert("es".into(), PathBuf::from("copies/game-es"));
        let report = MultiLangReport {
            mode: OutputMode::Replace,
            languages_processed: vec!["es".into()],
            languages_failed: vec![],
            backup_id: "unused".into(),
            reports,
            injected_roots,
            recording_outcomes: HashMap::new(),
        };
        let err = record_multilang_injection(&db, &report, &["es".into()], &|_| "REMEDY".into())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("refusing to record possibly changed files after its transaction"),
            "{err}"
        );
        assert!(db.get_injection(Some("es")).unwrap().is_none());
    }

    #[test]
    fn test_record_injection_for_lang_zero_write_outcomes() {
        let db = Database::open_in_memory().unwrap();
        let root_guard = tempdir();
        let root = root_guard.path().to_path_buf();
        let file = root.join("data.bin");
        fs::write(&file, b"translated bytes").unwrap();

        // First-ever zero-write run: nothing to keep, nothing recorded.
        let outcome =
            record_injection_for_lang(&db, Some("es"), &root, &[], "remedy", None).unwrap();
        assert_eq!(outcome, RecordOutcome::NothingRecorded);
        assert!(db.get_injection(Some("es")).unwrap().is_none());

        // A real write records.
        let outcome =
            record_injection_for_lang(&db, Some("es"), &root, &[file], "remedy", None).unwrap();
        assert_eq!(outcome, RecordOutcome::Recorded { files: 1 });

        // A later zero-write run keeps the previous recording, visibly.
        let prev = db.get_injection(Some("es")).unwrap().unwrap();
        let outcome =
            record_injection_for_lang(&db, Some("es"), &root, &[], "remedy", None).unwrap();
        assert_eq!(
            outcome,
            RecordOutcome::KeptPrevious {
                recorded_at: prev.recorded_at.clone()
            }
        );
        assert!(
            db.get_injection(Some("es")).unwrap().is_some(),
            "a zero-write run must not clobber the last good recording"
        );
    }

    #[tokio::test]
    async fn test_multilang_report_structure() {
        let (_injector_guards, injector, game_dir, output_dir) = setup_contained_injector();
        let (tx, mut rx) = mpsc::channel(100);

        let report = injector
            .inject(
                &game_dir,
                "contained",
                OutputMode::Replace,
                vec!["es".to_string()],
                Some(output_dir),
                tx,
            )
            .await
            .unwrap();

        rx.close();
        while rx.recv().await.is_some() {}

        assert_eq!(report.mode, OutputMode::Replace);
        assert_eq!(report.languages_processed.len(), 1);
        assert!(report.languages_failed.is_empty());
        assert!(!report.backup_id.is_empty());
        assert!(report.reports.contains_key("es"));
        // Every processed language carries the root its injection targeted.
        assert!(report.injected_roots.contains_key("es"));
        assert_eq!(
            report.recording_outcomes.get("es"),
            Some(&RecordOutcome::Recorded { files: 1 })
        );
    }

    /// Writes the first translation over `target_rel` inside the game tree.
    /// Stands in for the 10 plugins `mutates_original_tree` used to skip —
    /// those all overwrite originals, same as this.
    struct InPlaceWritePlugin {
        id: &'static str,
        target_rel: &'static str,
    }

    #[test]
    fn noop_retention_reuses_original_backup_across_profiles() {
        let base = tempfile::tempdir().unwrap();
        let game = base.path().join("game");
        fs::create_dir(&game).unwrap();
        let source = game.join("story.txt");
        fs::write(&source, "Original").unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut entry = StringEntry::new("line", "Original", source.clone());
        entry.translation = Some("Traducido".into());
        db.save_entries(&[entry]).unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(InPlaceWritePlugin {
            id: "fixture",
            target_rel: "story.txt",
        }));
        let first_store = BackupManager::new(base.path().join("first-store"));
        let next_store = BackupManager::new(base.path().join("next-store"));
        let other = base.path().join("other.txt");
        fs::write(&other, "Unrelated backup").unwrap();
        let unrelated = first_store.create_backup(&other).unwrap();
        let first = inject_direct(
            &registry,
            &db,
            &first_store,
            &game,
            "fixture",
            &["es".into()],
        )
        .unwrap();
        let saved = db.get_injection(Some("es")).unwrap();
        for store in [&first_store, &next_store, &next_store] {
            let report =
                inject_direct(&registry, &db, store, &game, "fixture", &["es".into()]).unwrap();
            assert_eq!(report.files_modified, 0);
            assert!(matches!(
                report.outcomes[0].1,
                RecordOutcome::KeptPrevious { .. }
            ));
            assert_eq!(db.get_injection(Some("es")).unwrap(), saved);
            assert_eq!(first_store.list_backups().unwrap().len(), 2);
            assert!(next_store.list_backups().unwrap().is_empty());
            assert_eq!(report.backup_id, first.backup_id);
            assert_eq!(report.backup_path, first.backup_path);
            assert_eq!(report.pristine_backup_id, first.pristine_backup_id);
            assert!(Path::new(report.backup_path.as_ref().unwrap()).is_dir());
        }
        assert_eq!(fs::read_to_string(source).unwrap(), "Traducido");
        assert!(unrelated.path.join("manifest.json").is_file());
    }

    #[test]
    fn noop_retention_first_identity_injection_has_no_dangling_backup() {
        let base = tempfile::tempdir().unwrap();
        let game = base.path().join("game");
        fs::create_dir(&game).unwrap();
        let source = game.join("story.txt");
        fs::write(&source, "Original").unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut entry = StringEntry::new("line", "Original", source.clone());
        entry.translation = Some("Original".into());
        db.save_entries(&[entry]).unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(InPlaceWritePlugin {
            id: "fixture",
            target_rel: "story.txt",
        }));
        let store = BackupManager::new(base.path().join("backups"));
        let report = inject_direct(&registry, &db, &store, &game, "fixture", &[]).unwrap();
        assert_eq!(report.files_modified, 0);
        assert!(matches!(
            report.outcomes[0].1,
            RecordOutcome::NothingRecorded
        ));
        assert!(store.list_backups().unwrap().is_empty());
        assert!(report.backup_id.is_empty());
        assert!(report.backup_path.is_none());
        assert!(report.pristine_backup_id.is_none());
        assert!(db.get_injection(None).unwrap().is_none());
        assert_eq!(fs::read_to_string(source).unwrap(), "Original");
    }

    #[test]
    fn noop_retention_keeps_a_backup_referenced_by_another_language() {
        let base = tempfile::tempdir().unwrap();
        let game = base.path().join("game");
        fs::create_dir(&game).unwrap();
        let source = game.join("story.txt");
        fs::write(&source, "Original").unwrap();
        let db = Database::open_in_memory().unwrap();
        let manager = BackupManager::new(base.path().join("backups"));
        let entry = manager.create_backup(&game).unwrap();
        let provenance = RecordedBackup {
            id: entry.id.clone(),
            source_path: entry.source_path.clone(),
            storage_root: Some(manager.root().to_path_buf()),
        };
        db.record_injection_with_backup(Some("fr"), &game, &[source], Some(&provenance))
            .unwrap();
        let mut run = DirectBackupRun {
            report_backup: Some((entry.id.clone(), entry.path.clone())),
            entry,
            prior: None,
        };
        let mut report = InPlaceWritePlugin {
            id: "fixture",
            target_rel: "story.txt",
        }
        .inject(&game, &[])
        .unwrap();
        let _lock = crate::patch::GameLock::acquire(&game).unwrap();
        discard_direct_noop_backup(
            &db,
            &manager,
            &mut run,
            &mut report,
            &[("es".into(), RecordOutcome::NothingRecorded)],
        )
        .unwrap();
        assert!(run.entry.path.join("manifest.json").is_file());
        assert_eq!(run.report_backup.as_ref().unwrap().0, provenance.id);
        assert!(report
            .warnings
            .iter()
            .any(|s| s.contains("recording references")));
    }

    #[test]
    #[cfg(windows)]
    fn noop_retention_cleanup_failure_never_reports_the_damaged_duplicate() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::sync::{Arc, Mutex};
        struct LockDuplicate {
            store: PathBuf,
            held: Arc<Mutex<Option<fs::File>>>,
        }
        impl FormatPlugin for LockDuplicate {
            fn id(&self) -> &str {
                "fixture"
            }
            fn name(&self) -> &str {
                "fixture"
            }
            fn supported_extensions(&self) -> &[&str] {
                &[]
            }
            fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
                Ok(vec![])
            }
            fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
                let manager = BackupManager::new(self.store.clone());
                let backup = manager.list_backups()?.remove(0);
                let file = fs::OpenOptions::new()
                    .read(true)
                    .share_mode(1 | 2)
                    .open(backup.path.join("manifest.json"))?;
                *self.held.lock().unwrap() = Some(file);
                InPlaceWritePlugin {
                    id: "fixture",
                    target_rel: "story.txt",
                }
                .inject(path, entries)
            }
        }
        let base = tempfile::tempdir().unwrap();
        let game = base.path().join("game");
        fs::create_dir(&game).unwrap();
        let source = game.join("story.txt");
        fs::write(&source, "Original").unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut entry = StringEntry::new("line", "Original", source.clone());
        entry.translation = Some("Traducido".into());
        db.save_entries(&[entry]).unwrap();
        let store = BackupManager::new(base.path().join("backups"));
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(InPlaceWritePlugin {
            id: "fixture",
            target_rel: "story.txt",
        }));
        let first =
            inject_direct(&registry, &db, &store, &game, "fixture", &["es".into()]).unwrap();
        let saved = db.get_injection(Some("es")).unwrap();
        let held = Arc::new(Mutex::new(None));
        let mut locked_registry = FormatRegistry::new();
        locked_registry.register(Box::new(LockDuplicate {
            store: store.root().to_path_buf(),
            held: held.clone(),
        }));
        let report = inject_direct(
            &locked_registry,
            &db,
            &store,
            &game,
            "fixture",
            &["es".into()],
        )
        .unwrap();
        assert!(report
            .warnings
            .iter()
            .any(|s| s.contains("cleanup was incomplete")));
        assert_eq!(report.backup_id, first.backup_id);
        assert_eq!(report.backup_path, first.backup_path);
        assert_eq!(db.get_injection(Some("es")).unwrap(), saved);
        assert_eq!(fs::read_to_string(source).unwrap(), "Traducido");
        assert_eq!(
            fs::read_to_string(
                Path::new(report.backup_path.as_ref().unwrap()).join("payload/story.txt")
            )
            .unwrap(),
            "Original"
        );
        held.lock().unwrap().take();
    }

    impl FormatPlugin for InPlaceWritePlugin {
        fn id(&self) -> &str {
            self.id
        }
        fn name(&self) -> &str {
            self.id
        }
        fn supported_extensions(&self) -> &[&str] {
            &[]
        }
        fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
            Ok(vec![])
        }
        fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
            let target = path.join(self.target_rel);
            let Some(text) = entries.iter().find_map(|e| e.translation.as_deref()) else {
                return Ok(InjectionReport {
                    skip_reasons: Default::default(),
                    files_modified: 0,
                    strings_written: 0,
                    strings_skipped: 0,
                    warnings: Vec::new(),
                    files_written: Vec::new(),
                });
            };
            fs::write(&target, text.as_bytes())?;
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 1,
                strings_written: 1,
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: vec![target],
            })
        }
    }

    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in WalkDir::new(src).follow_links(false) {
            let entry = entry.unwrap();
            let rel = entry.path().strip_prefix(src).unwrap();
            let dest = dst.join(rel);
            if entry.file_type().is_dir() {
                fs::create_dir_all(&dest).unwrap();
            } else if entry.file_type().is_file() {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::copy(entry.path(), &dest).unwrap();
            }
        }
    }

    fn rpgmaker_mv_fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("formats")
            .join("tests")
            .join("fixtures")
            .join("rpgmaker_mv")
    }

    #[test]
    fn test_inject_direct_backs_up_rpgmaker_mv_fixture_before_write() {
        // rpgmaker-mv was not in the stale mutates_original_tree list, so
        // direct inject used to write the fixture with backup_id "none".
        let fixture = rpgmaker_mv_fixture_dir();
        let actors_rel = Path::new("data").join("Actors.json");
        assert!(
            fixture.join(&actors_rel).is_file(),
            "expected RPG Maker MV fixture at {}",
            fixture.display()
        );

        let game_dir_guard = tempdir();
        let game_dir = game_dir_guard.path().join("rpg");
        copy_tree(&fixture, &game_dir);
        let actors = game_dir.join(&actors_rel);
        let original = fs::read(&actors).unwrap();

        let db = Database::open_in_memory().unwrap();
        let mut entry = StringEntry::new("Actors.json#1#name", "Hero", actors.clone());
        entry.translation = Some("Héroe".into());
        db.save_entries(&[entry]).unwrap();

        let mut registry = FormatRegistry::new();
        registry.register(Box::new(InPlaceWritePlugin {
            id: "rpgmaker-mv",
            target_rel: "data/Actors.json",
        }));
        let mgr_guard = tempdir();
        let mgr = BackupManager::new(mgr_guard.path().join("bak"));

        let report = inject_direct(
            &registry,
            &db,
            &mgr,
            &game_dir,
            "rpgmaker-mv",
            &["es".into()],
        )
        .unwrap();

        assert_ne!(report.backup_id, "none", "must be a real backup id");
        assert!(!report.backup_id.is_empty());
        let backup_path = report
            .backup_path
            .as_deref()
            .expect("backup_path must be Some");
        let backed = Path::new(backup_path).join("payload").join(&actors_rel);
        assert!(backed.is_file(), "backup must contain {actors_rel:?}");
        let backed_bytes = fs::read(&backed).unwrap();
        assert_eq!(
            backed_bytes, original,
            "backup must hold the pre-inject fixture bytes"
        );
        let after = fs::read(&actors).unwrap();
        assert_eq!(after, "Héroe".as_bytes());
        assert_ne!(
            backed_bytes, after,
            "backup taken before the write, not after"
        );
    }

    #[test]
    fn test_inject_direct_backs_up_kirikiri_before_write() {
        // Same stale-list miss as RPG Maker — KiriKiri inject overwrites .ks.
        let game_dir_guard = tempdir();
        let game_dir = game_dir_guard.path().join("krkr");
        fs::create_dir_all(&game_dir).unwrap();
        let ks = game_dir.join("scenario.ks");
        let original = b"; comment\n*start\nHello, world!\nThis is narration.\n";
        fs::write(&ks, original).unwrap();

        let db = Database::open_in_memory().unwrap();
        let mut entry = StringEntry::new("scenario.ks#3", "Hello, world!", ks.clone());
        entry.translation = Some("Hola, mundo!".into());
        db.save_entries(&[entry]).unwrap();

        let mut registry = FormatRegistry::new();
        registry.register(Box::new(InPlaceWritePlugin {
            id: "kirikiri",
            target_rel: "scenario.ks",
        }));
        let mgr_guard = tempdir();
        let mgr = BackupManager::new(mgr_guard.path().join("bak"));

        let report =
            inject_direct(&registry, &db, &mgr, &game_dir, "kirikiri", &["es".into()]).unwrap();

        assert_ne!(report.backup_id, "none");
        let backup_path = report
            .backup_path
            .as_deref()
            .expect("backup_path must be Some");
        let backed = Path::new(backup_path).join("payload").join("scenario.ks");
        let backed_bytes = fs::read(&backed).unwrap();
        assert_eq!(backed_bytes, original);
        let after = fs::read(&ks).unwrap();
        assert_eq!(after, b"Hola, mundo!");
        assert_ne!(backed_bytes, after);
    }

    #[test]
    fn test_inject_direct_backup_failure_refuses_and_does_not_write() {
        // A previously excluded format used to skip backup entirely, so a
        // broken backup root still let inject overwrite the game.
        let game_dir_guard = tempdir();
        let game_dir = game_dir_guard.path().join("rpg");
        let data = game_dir.join("data");
        fs::create_dir_all(&data).unwrap();
        let actors = data.join("Actors.json");
        fs::write(&actors, b"ORIGINAL").unwrap();

        let db = Database::open_in_memory().unwrap();
        let mut entry = StringEntry::new("Actors.json#1#name", "Hero", actors.clone());
        entry.translation = Some("Héroe".into());
        db.save_entries(&[entry]).unwrap();

        let mut registry = FormatRegistry::new();
        registry.register(Box::new(InPlaceWritePlugin {
            id: "rpgmaker-mv",
            target_rel: "data/Actors.json",
        }));
        let bad_root_guard = tempdir();
        let bad_root = bad_root_guard.path().join("not_a_dir");
        fs::write(&bad_root, b"occupied").unwrap();
        let mgr = BackupManager::new(bad_root);

        let err = inject_direct(
            &registry,
            &db,
            &mgr,
            &game_dir,
            "rpgmaker-mv",
            &["es".into()],
        )
        .expect_err("a failed backup must refuse the inject");
        assert!(
            err.to_string().contains("without a backup"),
            "refusal must say why the backup matters: {err}"
        );
        assert_eq!(
            fs::read(&actors).unwrap(),
            b"ORIGINAL",
            "inject must not write after a failed backup"
        );
    }

    struct SourceMatchWriter;

    struct RevisionReader;

    #[test]
    fn direct_revision_without_provenance_still_dispatches_original_requirement() {
        struct RequiresOriginal;
        impl FormatPlugin for RequiresOriginal {
            fn id(&self) -> &str {
                "requires-original"
            }
            fn name(&self) -> &str {
                "requires-original"
            }
            fn supported_extensions(&self) -> &[&str] {
                &["pck"]
            }
            fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
                Ok(vec![])
            }
            fn inject(&self, _: &Path, _: &[StringEntry]) -> Result<InjectionReport> {
                panic!("a prior Direct output must not silently become a fresh injection")
            }
            fn prepare_revision_entries(
                &self,
                _: &mut [StringEntry],
                originals: &HashMap<PathBuf, RevisionOriginal>,
            ) -> Result<()> {
                assert!(originals.is_empty());
                Err(LocustError::InjectionError(
                    "verified original required".into(),
                ))
            }
        }
        let run = DirectBackupRun {
            entry: crate::backup::BackupEntry {
                id: "unused".into(),
                path: "unused".into(),
                created_at: chrono::Utc::now(),
                source_path: "unused".into(),
                file_count: 0,
                size_bytes: 0,
            },
            prior: Some(DirectPriorMerge {
                files: vec![],
                outdated: false,
                provenance: None,
            }),
            report_backup: None,
        };
        let error = inject_direct_revision(
            &RequiresOriginal,
            &mut [],
            (Some(&[]), &HashSet::new()),
            &BackupManager::new("unused".into()),
            Path::new("unused"),
            Path::new("unused"),
            Path::new("unused"),
            &run,
        )
        .unwrap_err();
        assert!(error.to_string().contains("verified original required"));
    }

    impl FormatPlugin for RevisionReader {
        fn id(&self) -> &str {
            "source-match"
        }
        fn name(&self) -> &str {
            "revision-reader"
        }
        fn supported_extensions(&self) -> &[&str] {
            &["html"]
        }
        fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
            Ok(vec![])
        }
        fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
            SourceMatchWriter.inject(path, entries)
        }
        fn prepare_revision_entries(
            &self,
            _: &mut [StringEntry],
            originals: &HashMap<PathBuf, RevisionOriginal>,
        ) -> Result<()> {
            for original in originals.values() {
                let _ = original.read_text()?;
            }
            Ok(())
        }
    }

    fn direct_revision_mutation_refused(mutate: fn(&Path), single_file: bool) {
        let (_game_guard, game, one, _) = two_html_game();
        let selection = if single_file { &one } else { &game };
        let db = Database::open_in_memory().unwrap();
        save_translated(&db, "one", "ONE", PathBuf::from("one.html"), "Uno");
        let mgr_guard = tempdir();
        let mgr = BackupManager::new(mgr_guard.path().join("backups"));
        let first = inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            selection,
            "source-match",
            &["es".into()],
        )
        .unwrap();
        let before = db.get_injection(Some("es")).unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(RevisionReader));
        DIRECT_REVISION_AFTER_VERIFY.with(|hook| hook.set(Some(mutate)));
        let result = inject_direct(
            &registry,
            &db,
            &mgr,
            selection,
            "source-match",
            &["es".into()],
        );
        DIRECT_REVISION_AFTER_VERIFY.with(|hook| assert!(hook.take().is_none()));
        assert!(result.is_err(), "changed original accepted: {result:?}");
        assert_eq!(fs::read(&one).unwrap(), b"Uno");
        assert_eq!(db.get_injection(Some("es")).unwrap(), before);
        assert!(Path::new(first.backup_path.as_ref().unwrap()).is_dir());
        assert_eq!(
            mgr.list_backups().unwrap().len(),
            2,
            "failed attempt retains recovery backup"
        );
        crate::injection_transaction::ensure_no_pending(selection).unwrap();
    }

    #[test]
    fn direct_revision_original_same_size_drift_refused() {
        direct_revision_mutation_refused(
            |tree| fs::write(tree.join("one.html"), b"BAD").unwrap(),
            false,
        );
    }
    #[test]
    fn direct_revision_original_growth_refused() {
        direct_revision_mutation_refused(
            |tree| fs::write(tree.join("one.html"), b"GROWN").unwrap(),
            false,
        );
    }
    #[test]
    fn direct_revision_original_shrink_refused() {
        direct_revision_mutation_refused(
            |tree| fs::write(tree.join("one.html"), b"O").unwrap(),
            false,
        );
    }
    #[test]
    fn direct_revision_original_deleted_refused() {
        direct_revision_mutation_refused(
            |tree| fs::remove_file(tree.join("one.html")).unwrap(),
            false,
        );
    }
    #[test]
    fn direct_revision_original_single_file_drift_refused() {
        direct_revision_mutation_refused(
            |tree| fs::write(tree.join("one.html"), b"BAD").unwrap(),
            true,
        );
    }

    impl FormatPlugin for SourceMatchWriter {
        fn id(&self) -> &str {
            "source-match"
        }
        fn name(&self) -> &str {
            "source-match"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".html"]
        }
        fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
            Ok(vec![])
        }
        fn inject(&self, _: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
            let mut files = Vec::new();
            let mut skipped = 0;
            for entry in entries {
                let Some(text) = entry.translation.as_deref() else {
                    skipped += 1;
                    continue;
                };
                match fs::read(&entry.file_path) {
                    Ok(current) if current == entry.source.as_bytes() => {
                        fs::write(&entry.file_path, text.as_bytes())?;
                        files.push(entry.file_path.clone());
                    }
                    Ok(_) => skipped += 1,
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: files.len(),
                strings_written: files.len(),
                strings_skipped: skipped,
                warnings: Vec::new(),
                files_written: files,
            })
        }
    }

    fn two_html_game() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let game_guard = tempdir();
        let game = game_guard.path().join("game");
        fs::create_dir_all(&game).unwrap();
        let one = game.join("one.html");
        let two = game.join("two.html");
        fs::write(&one, b"ONE").unwrap();
        fs::write(&two, b"TWO").unwrap();
        (game_guard, game, one, two)
    }

    fn direct_html_registry() -> FormatRegistry {
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(SourceMatchWriter));
        registry
    }

    fn save_translated(db: &Database, id: &str, source: &str, path: PathBuf, translation: &str) {
        let mut entry = StringEntry::new(id, source, path);
        entry.translation = Some(translation.into());
        db.save_entries(&[entry]).unwrap();
    }

    fn recorded_rels(db: &Database) -> Vec<String> {
        db.get_injection(Some("es"))
            .unwrap()
            .expect("recording")
            .files
            .into_iter()
            .map(|file| file.rel)
            .collect()
    }

    fn payload_file(backup_path: &str, rel: &str) -> PathBuf {
        Path::new(backup_path).join("payload").join(rel)
    }

    #[test]
    fn direct_first_injection_records_written_files_and_new_backup_as_pristine() {
        let (_game_guard, game, one, two) = two_html_game();
        let original_one = fs::read(&one).unwrap();
        let original_two = fs::read(&two).unwrap();
        let db = Database::open_in_memory().unwrap();
        save_translated(&db, "one", "ONE", PathBuf::from("one.html"), "Uno");
        let mgr_guard = tempdir();
        let mgr = BackupManager::new(mgr_guard.path().join("bak"));
        let report = inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &game,
            "source-match",
            &["es".into()],
        )
        .unwrap();

        assert_eq!(report.files_written.len(), 1);
        assert_eq!(
            report.outcomes,
            vec![("es".into(), RecordOutcome::Recorded { files: 1 })]
        );
        assert_eq!(
            report.pristine_backup_id.as_deref(),
            Some(report.backup_id.as_str())
        );
        let rec = db.get_injection(Some("es")).unwrap().unwrap();
        assert!(crate::database::paths_identical(&rec.root, &game));
        assert_eq!(recorded_rels(&db), vec!["one.html".to_string()]);
        assert_eq!(rec.pristine_backup.as_ref().unwrap().id, report.backup_id);
        assert_eq!(fs::read(&one).unwrap(), b"Uno");
        assert_eq!(fs::read(&two).unwrap(), original_two);
        assert_eq!(
            fs::read(payload_file(
                report.backup_path.as_deref().unwrap(),
                "one.html"
            ))
            .unwrap(),
            original_one
        );
    }

    #[test]
    fn direct_partial_injections_keep_union_and_original_provenance() {
        let (_game_guard, game, one, two) = two_html_game();
        let original_one = fs::read(&one).unwrap();
        let original_two = fs::read(&two).unwrap();
        let first_store_guard = tempdir();
        let first_store = first_store_guard.path().join("store1");
        let db = Database::open_in_memory().unwrap();
        save_translated(&db, "one", "ONE", PathBuf::from("one.html"), "Uno");
        let first_mgr = BackupManager::new(first_store.clone());
        let first = inject_direct(
            &direct_html_registry(),
            &db,
            &first_mgr,
            &game,
            "source-match",
            &["es".into()],
        )
        .unwrap();
        let original_id = first.pristine_backup_id.clone().unwrap();
        let original_path = first.backup_path.clone().unwrap();

        save_translated(&db, "two", "TWO", PathBuf::from("two.html"), "Dos");
        let second_mgr_guard = tempdir();
        let second_mgr = BackupManager::new(second_mgr_guard.path().join("store2"));
        let decoy = second_mgr.create_backup(&game).unwrap();
        let second = inject_direct(
            &direct_html_registry(),
            &db,
            &second_mgr,
            &game,
            "source-match",
            &["es".into()],
        )
        .unwrap();

        assert_eq!(second.files_written.len(), 1);
        assert!(
            second
                .files_written
                .iter()
                .any(|path| path.file_name() == Some(std::ffi::OsStr::new("two.html"))),
            "this run must report only the newly written file: {:?}",
            second.files_written
        );
        assert_eq!(
            second.outcomes,
            vec![("es".into(), RecordOutcome::Recorded { files: 2 })]
        );
        assert_eq!(
            second.pristine_backup_id.as_deref(),
            Some(original_id.as_str())
        );
        assert_ne!(second.backup_id, original_id, "report backup is new A");
        assert_ne!(
            second.backup_id, decoy.id,
            "must not pick a later store leftover"
        );
        let rec = db.get_injection(Some("es")).unwrap().unwrap();
        let mut rels = recorded_rels(&db);
        rels.sort();
        assert_eq!(rels, vec!["one.html".to_string(), "two.html".to_string()]);
        let provenance = rec.pristine_backup.expect("kept O provenance");
        assert_eq!(provenance.id, original_id);
        assert_eq!(
            provenance.storage_root.as_ref(),
            Some(&std::path::absolute(&first_store).unwrap())
        );
        assert_eq!(fs::read(&one).unwrap(), b"Uno");
        assert_eq!(fs::read(&two).unwrap(), b"Dos");
        assert_eq!(
            fs::read(payload_file(&original_path, "one.html")).unwrap(),
            original_one
        );
        assert_eq!(
            fs::read(payload_file(&original_path, "two.html")).unwrap(),
            original_two
        );
        let a_path = second.backup_path.as_deref().unwrap();
        assert_eq!(fs::read(payload_file(a_path, "one.html")).unwrap(), b"Uno");
        assert_eq!(
            fs::read(payload_file(a_path, "two.html")).unwrap(),
            original_two
        );
    }

    #[test]
    fn direct_drifted_prior_file_refuses_before_new_write() {
        let (_game_guard, game, one, two) = two_html_game();
        let original_two = fs::read(&two).unwrap();
        let db = Database::open_in_memory().unwrap();
        save_translated(&db, "one", "ONE", PathBuf::from("one.html"), "Uno");
        let mgr_guard = tempdir();
        let mgr = BackupManager::new(mgr_guard.path().join("bak"));
        inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &game,
            "source-match",
            &["es".into()],
        )
        .unwrap();
        fs::write(&one, b"tampered").unwrap();
        save_translated(&db, "two", "TWO", PathBuf::from("two.html"), "Dos");
        let err = inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &game,
            "source-match",
            &["es".into()],
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("no longer matches its recorded hash/size"),
            "{err}"
        );
        assert_eq!(fs::read(&two).unwrap(), original_two);
        assert_eq!(fs::read(&one).unwrap(), b"tampered");
        assert_eq!(recorded_rels(&db), vec!["one.html".to_string()]);
    }

    #[test]
    fn direct_invalid_original_backup_refuses_before_writes() {
        for kind in ["missing", "corrupt", "wrong"] {
            let (_game_guard, game, one, two) = two_html_game();
            let original_two = fs::read(&two).unwrap();
            let db = Database::open_in_memory().unwrap();
            save_translated(&db, "one", "ONE", PathBuf::from("one.html"), "Uno");
            let mgr_guard = tempdir();
            let mgr = BackupManager::new(mgr_guard.path().join("bak"));
            let first = inject_direct(
                &direct_html_registry(),
                &db,
                &mgr,
                &game,
                "source-match",
                &["es".into()],
            )
            .unwrap();
            let original_path = PathBuf::from(first.backup_path.as_ref().unwrap());
            // The copied manifest names this game; validation still needs it below.
            let other_guard = (kind == "wrong").then(tempdir);
            match kind {
                "missing" => fs::remove_dir_all(&original_path).unwrap(),
                "corrupt" => {
                    fs::write(original_path.join("payload").join("one.html"), b"CORRUPT").unwrap();
                }
                "wrong" => {
                    let other = other_guard.as_ref().unwrap().path().join("other");
                    fs::create_dir(&other).unwrap();
                    fs::write(other.join("n.txt"), b"nope").unwrap();
                    let wrong = mgr.create_backup(&other).unwrap();
                    fs::remove_dir_all(&original_path).unwrap();
                    copy_tree(&wrong.path, &original_path);
                }
                _ => unreachable!(),
            }
            save_translated(&db, "two", "TWO", PathBuf::from("two.html"), "Dos");
            let err = inject_direct(
                &direct_html_registry(),
                &db,
                &mgr,
                &game,
                "source-match",
                &["es".into()],
            )
            .expect_err(kind);
            let message = err.to_string();
            if kind == "wrong" {
                assert!(message.contains("different game"), "{kind}: {message}");
            }
            assert!(
                message.contains("backup")
                    || message.contains("manifest")
                    || message.contains("inventory")
                    || message.contains("different game"),
                "{kind}: {message}"
            );
            assert_eq!(
                fs::read(&two).unwrap(),
                original_two,
                "{kind} must not write two.html"
            );
            assert_eq!(
                fs::read(&one).unwrap(),
                b"Uno",
                "{kind} must not rewrite one.html"
            );
            assert_eq!(recorded_rels(&db), vec!["one.html".to_string()], "{kind}");
        }
    }

    #[test]
    fn direct_root_mismatch_starts_new_generation() {
        let (_game_a_guard, game_a, one_a, two_a) = two_html_game();
        let (_game_b_guard, game_b, one_b, two_b) = two_html_game();
        let db = Database::open_in_memory().unwrap();
        save_translated(&db, "one", "ONE", PathBuf::from("one.html"), "Uno");
        save_translated(&db, "two", "TWO", PathBuf::from("two.html"), "Dos");
        let mgr_guard = tempdir();
        let mgr = BackupManager::new(mgr_guard.path().join("bak"));
        let first = inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &game_a,
            "source-match",
            &["es".into()],
        )
        .unwrap();
        let first_id = first.pristine_backup_id.clone().unwrap();
        let after_a_one = fs::read(&one_a).unwrap();
        let after_a_two = fs::read(&two_a).unwrap();
        let second = inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &game_b,
            "source-match",
            &["es".into()],
        )
        .unwrap();
        let rec = db.get_injection(Some("es")).unwrap().unwrap();
        assert!(crate::database::paths_identical(&rec.root, &game_b));
        assert!(!crate::database::paths_identical(&rec.root, &game_a));
        assert_eq!(rec.pristine_backup.as_ref().unwrap().id, second.backup_id);
        assert_ne!(second.backup_id, first_id);
        let mut rels = recorded_rels(&db);
        rels.sort();
        assert_eq!(rels, vec!["one.html".to_string(), "two.html".to_string()]);
        assert_eq!(fs::read(&one_b).unwrap(), b"Uno");
        assert_eq!(fs::read(&two_b).unwrap(), b"Dos");
        assert_eq!(fs::read(&one_a).unwrap(), after_a_one);
        assert_eq!(fs::read(&two_a).unwrap(), after_a_two);
        assert_eq!(
            fs::read(payload_file(
                first.backup_path.as_deref().unwrap(),
                "one.html"
            ))
            .unwrap(),
            b"ONE"
        );
    }

    #[test]
    fn direct_noop_keeps_full_prior_recording() {
        let (_game_guard, game, one, two) = two_html_game();
        let db = Database::open_in_memory().unwrap();
        save_translated(&db, "one", "ONE", PathBuf::from("one.html"), "Uno");
        save_translated(&db, "two", "TWO", PathBuf::from("two.html"), "Dos");
        let mgr_guard = tempdir();
        let mgr = BackupManager::new(mgr_guard.path().join("bak"));
        let first = inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &game,
            "source-match",
            &["es".into()],
        )
        .unwrap();
        let before = db.get_injection(Some("es")).unwrap().unwrap();
        let second = inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &game,
            "source-match",
            &["es".into()],
        )
        .unwrap();
        assert!(second.files_written.is_empty());
        assert_eq!(
            second.outcomes,
            vec![(
                "es".into(),
                RecordOutcome::KeptPrevious {
                    recorded_at: before.recorded_at.clone()
                }
            )]
        );
        assert_eq!(
            second.backup_id, first.backup_id,
            "no-op reports the retained original, not its discarded duplicate"
        );
        assert_eq!(mgr.list_backups().unwrap().len(), 1);
        assert_eq!(
            second.pristine_backup_id.as_deref(),
            Some(first.backup_id.as_str())
        );
        let after = db.get_injection(Some("es")).unwrap().unwrap();
        assert_eq!(after.recorded_at, before.recorded_at);
        assert_eq!(after.pristine_backup, before.pristine_backup);
        let mut rels = recorded_rels(&db);
        rels.sort();
        assert_eq!(rels, vec!["one.html".to_string(), "two.html".to_string()]);
        assert_eq!(fs::read(&one).unwrap(), b"Uno");
        assert_eq!(fs::read(&two).unwrap(), b"Dos");
    }

    #[test]
    fn direct_selected_file_refuses_sibling_folder_inventory() {
        let (_game_guard, game, one, two) = two_html_game();
        let original_two = fs::read(&two).unwrap();
        let db = Database::open_in_memory().unwrap();
        save_translated(&db, "one", "ONE", PathBuf::from("one.html"), "Uno");
        let mgr_guard = tempdir();
        let mgr = BackupManager::new(mgr_guard.path().join("bak"));
        inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &game,
            "source-match",
            &["es".into()],
        )
        .unwrap();
        // Retain the injection inventory while letting the current entries
        // pass selection preflight, so this tests the prior-inventory guard.
        db.clear_entries().unwrap();
        save_translated(&db, "two", "TWO", PathBuf::from("two.html"), "Dos");
        let err = inject_direct(
            &direct_html_registry(),
            &db,
            &mgr,
            &two,
            "source-match",
            &["es".into()],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("outside the selected file"),
            "{err}"
        );
        assert_eq!(fs::read(&two).unwrap(), original_two);
        assert_eq!(fs::read(&one).unwrap(), b"Uno");
        assert_eq!(recorded_rels(&db), vec!["one.html".to_string()]);
    }
}
