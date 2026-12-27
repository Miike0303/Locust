use locust_core::backup::RevisionOriginal;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read as IoRead, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use locust_core::error::Result;
use locust_core::extraction::{Extraction, FormatPlugin, InjectionReport};
use locust_core::models::{OutputMode, StringEntry};

use crate::renpy_pickle::TextKind;

pub struct RenPyPlugin;

const MAX_RPA_MEMBER_SIZE: usize = 64 * 1024 * 1024;
const MAX_RPA_INDEX_SIZE: usize = 64 * 1024 * 1024;
/// Most members one archive index may list.
const MAX_RPA_MEMBERS: usize = 100_000;
/// Most bytes one archive may write to the temp volume, counting a region once
/// per member that names it (members may overlap).
const MAX_RPA_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
/// Longest member name the index may carry.
const MAX_RPA_NAME_BYTES: usize = 4096;
/// Sum of member-name bytes across all members. Every member holds its own copy
/// of the name, so this bounds what the result vector can hold.
const MAX_RPA_NAME_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// Stack bound sized for a member-limit-sized index written without batching
/// (a key and a list per member), on top of the shared stack allowance.
const MAX_RPA_STACK: usize = 2 * MAX_RPA_MEMBERS + crate::renpy_pickle::MAX_STACK;
/// Most nodes the index parser may copy or walk in total. A memoized list that
/// is read back and appended to itself doubles on every round, so the number
/// of operations alone does not bound memory.
const MAX_PICKLE_CLONED_NODES: usize = 4 * crate::renpy_pickle::MAX_NODES;

/// Treat both archive separators identically on every host. Check the raw
/// components before Path can normalize away `.` or repeated separators.
fn safe_member_relative_path(name: &str) -> Option<PathBuf> {
    // Colons can introduce Windows drive prefixes or alternate data streams.
    if name.is_empty() || name.contains(['\0', ':']) {
        return None;
    }
    let mut relative = PathBuf::new();
    for part in name.split(['/', '\\']) {
        if part.is_empty()
            || part == "."
            || part == ".."
            || !Path::new(part)
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            return None;
        }
        relative.push(part);
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

/// Removes the RPA extraction temp directory on EVERY exit path — including
/// each `?` between creating the directory and finishing the harvest, which
/// previously early-returned past a manual cleanup and leaked one
/// `locust_rpa_<uuid>` directory per failing archive per run. Mirrors the
/// `TempFileGuard` precedent in the CLI crate; deliberately duplicated locally
/// rather than adding a cross-crate dependency for a six-line guard.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct PreparedLooseFile {
    source: String,
    output: Option<String>,
    written: usize,
}

impl RenPyPlugin {
    pub fn new() -> Self {
        Self
    }

    fn find_game_dir(path: &Path) -> Option<PathBuf> {
        if path.is_dir() {
            let game = path.join("game");
            if game.is_dir() {
                return Some(game);
            }
        }
        None
    }

    fn ignored_script(relative: &Path) -> bool {
        relative.starts_with("tl")
            || relative.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.starts_with("zzz_locust")
                    || matches!(
                        name.as_ref(),
                        "locust_languages.rpy"
                            | "locust_languages.rpyc"
                            | "locust_language.rpy"
                            | "locust_language.rpyc"
                    )
            })
    }

    fn loose_scripts(game_dir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
        walkdir::WalkDir::new(game_dir)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(crate::discovery::is_game_entry)
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| entry.into_path())
            .filter(move |path| {
                path.extension()
                    .is_some_and(|ext| ext == "rpy" || ext == "rpyc")
                    && !Self::ignored_script(path.strip_prefix(game_dir).unwrap_or(path))
            })
    }

    // Direct nested compiled scripts use game/ for IDs and the runtime filter,
    // just as extraction/injection through the game root does.
    fn compiled_game_dir(path: &Path) -> &Path {
        let parent = path.parent().unwrap_or(path);
        parent
            .ancestors()
            .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "game"))
            .unwrap_or(parent)
    }

    fn read_rpyc_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(MAX_RPA_MEMBER_SIZE as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_RPA_MEMBER_SIZE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "compiled script exceeds 64 MiB",
            ));
        }
        Ok(bytes)
    }

    fn extract_rpyc(
        file: &Path,
        original: &Path,
        id_prefix: &str,
        warnings: &mut Vec<String>,
    ) -> Vec<StringEntry> {
        let before = warnings.len();
        let entries = Self::extract_rpyc_quiet(file, original, id_prefix, warnings);
        for warning in &warnings[before..] {
            tracing::warn!("{warning}");
        }
        entries
    }

    fn extract_rpyc_quiet(
        file: &Path,
        original: &Path,
        id_prefix: &str,
        warnings: &mut Vec<String>,
    ) -> Vec<StringEntry> {
        let (strings, warning) = match Self::read_rpyc_bytes(file) {
            Ok(bytes) => harvest_rpyc_strings_with_diagnostics(&bytes),
            Err(error) => (
                Vec::new(),
                Some(format!("failed to read compiled script: {error}")),
            ),
        };
        if let Some(reason) = warning {
            let warning = format!("{} ({id_prefix}): {reason}", original.display());
            warnings.push(warning);
        }
        strings
            .into_iter()
            .enumerate()
            .map(|(n, (kind, text))| {
                let mut entry =
                    StringEntry::new(format!("{id_prefix}#s{n}"), text, original.to_path_buf());
                entry.tags = vec![kind.tag().into(), "rpyc".into()];
                entry
            })
            .collect()
    }

    fn extract_rpa_archive(
        &self,
        rpa_path: &Path,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<StringEntry>> {
        let mut scripts = Vec::new();
        let mut entries = self.extract_rpa_archive_with(rpa_path, warnings, &mut scripts)?;
        route_registered_statements(&mut entries, &scripts);
        Ok(entries)
    }

    /// Archive extraction that also keeps each archived `.rpy` script (the
    /// archive, the member's file name and its text) in `scripts`, so the
    /// caller can route its rows once every registered statement is known.
    fn extract_rpa_archive_with(
        &self,
        rpa_path: &Path,
        warnings: &mut Vec<String>,
        scripts: &mut Vec<(PathBuf, String, String)>,
    ) -> Result<Vec<StringEntry>> {
        let temp_dir = std::env::temp_dir().join(format!("locust_rpa_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir)?;
        // Dropped on every exit path below, including the `?` on extract_rpa.
        let _temp_guard = TempDirGuard(temp_dir.clone());

        let extracted_files = Self::extract_rpa(rpa_path, &temp_dir, warnings)?;

        let mut all = Vec::new();
        // Members the harvest loop actually considers — tl/ members are
        // extracted from the archive but deliberately skipped below, so they
        // must not arm the "no strings were harvested" warning.
        let mut considered = 0usize;
        for file in &extracted_files {
            // Skip tl/ directory files
            let rel_str = file
                .strip_prefix(&temp_dir)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if Self::ignored_script(Path::new(&rel_str)) {
                continue;
            }
            considered += 1;

            // Compiled scripts: mine the pickled AST for display strings.
            // These are injected via a runtime text filter, not file edits.
            if file.extension().is_some_and(|e| e == "rpyc") {
                let prefix = format!(
                    "{}#{rel_str}",
                    rpa_path.file_name().unwrap_or_default().to_string_lossy()
                );
                all.extend(Self::extract_rpyc(file, rpa_path, &prefix, warnings));
                continue;
            }

            match Self::extract_file(file) {
                Ok(mut entries) => {
                    if let Ok(content) = std::fs::read_to_string(file) {
                        let member = file.file_name().unwrap_or_default().to_string_lossy();
                        scripts.push((rpa_path.to_path_buf(), member.into_owned(), content));
                    }
                    // Rewrite file_path to reference the original RPA
                    for entry in &mut entries {
                        entry.file_path = rpa_path.to_path_buf();
                    }
                    all.extend(entries);
                }
                Err(e) => {
                    let warning = format!(
                        "Failed to extract {} ({rel_str:?}): {e}",
                        rpa_path.display()
                    );
                    tracing::warn!("{warning}");
                    warnings.push(warning);
                }
            }
        }

        // Script members went through the harvest loop but not a single string
        // came out of them. Legitimate for pure-code scripts, so no error —
        // but it is also the symptom of a harvester regression, and staying
        // silent here is exactly what let the index-parser bug go unnoticed.
        // Counted over CONSIDERED members only: a translations-only archive
        // (every member under tl/) harvests nothing by design and must not warn.
        if considered > 0 && all.is_empty() {
            tracing::warn!(
                "{}: {} script member(s) considered for harvest but no strings were harvested",
                rpa_path.display(),
                considered
            );
        }

        Ok(all)
    }

    /// Apply translations mined from compiled scripts (.rpyc) by generating a
    /// runtime text-filter file in game/. Ren'Py's say_menu_text_filter hook
    /// swaps each dialogue line and menu choice before variable substitution;
    /// screen text never passes through that hook, so the file also wraps the
    /// default language's string-table lookup, which screens consult. Nothing
    /// in the compiled scripts needs to change. Deleting the generated file
    /// restores the original language.
    fn inject_rpyc_filter(path: &Path, entries: &[&StringEntry]) -> Result<InjectionReport> {
        let game_dir = if path.is_dir() {
            Self::find_game_dir(path).unwrap_or_else(|| path.join("game"))
        } else if path.extension().is_some_and(|ext| ext == "rpyc") {
            Self::compiled_game_dir(path).to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };

        let mut strings_written = 0usize;
        let mut skip_reasons = std::collections::BTreeMap::new();
        let mut body = String::new();
        for e in entries {
            // Not written, but counted: written + skipped is every row.
            if let Some(reason) = nothing_to_write(e) {
                *skip_reasons.entry(reason.to_string()).or_default() += 1;
                continue;
            }
            let t = e.translation.as_deref().unwrap_or_default();
            body.push_str(&format!(
                "        \"{}\": \"{}\",\n",
                python_escape(&e.source),
                python_escape(t)
            ));
            strings_written += 1;
        }
        let strings_skipped = skip_reasons.values().sum();

        // Nothing to translate: don't write a no-op filter file, since it would
        // still overwrite the game's own say_menu_text_filter hook for no gain.
        // But if a PREVIOUS run left a filter file in place (e.g. translations
        // were since cleared or reverted to source), it must be removed here —
        // otherwise the game keeps applying a now-stale translation map while
        // this report claims nothing happened.
        if strings_written == 0 {
            let rpy_path = game_dir.join("zzz_locust_translate.rpy");
            let rpyc_path = game_dir.join("zzz_locust_translate.rpyc");
            let mut removed_stale = false;
            let mut warnings = Vec::new();
            // Non-fatal: a read-only or editor-locked stale file (common on
            // Windows) must not abort the whole inject before any translation
            // is applied. Matches the `let _ =` idiom used on the success path
            // below for the same removal.
            if rpy_path.exists() {
                match std::fs::remove_file(&rpy_path) {
                    Ok(()) => removed_stale = true,
                    Err(e) => warnings.push(format!(
                        "could not remove stale translation filter {}: {e}",
                        rpy_path.display()
                    )),
                }
            }
            if rpyc_path.exists() {
                match std::fs::remove_file(&rpyc_path) {
                    Ok(()) => removed_stale = true,
                    Err(e) => warnings.push(format!(
                        "could not remove stale compiled filter {}: {e}",
                        rpyc_path.display()
                    )),
                }
            }
            return Ok(InjectionReport {
                skip_reasons,
                files_modified: if removed_stale { 1 } else { 0 },
                strings_written,
                strings_skipped,
                warnings,
                // Removal only — nothing was written this run.
                files_written: Vec::new(),
            });
        }

        std::fs::create_dir_all(&game_dir)?;

        // Capture and chain to whatever filter the game already installed (e.g.
        // censorship toggles, name substitution, text styling) instead of
        // clobbering it outright. When there is no prior filter this preserves
        // the original lookup-only behavior.
        let file = format!(
            "# Generated by Locust — runtime translation filter.\n\
             # Delete this file to restore the original language.\n\
             init 999 python:\n\
             \x20   locust_translations = {{\n\
             {body}\
             \x20   }}\n\
             \x20   locust_previous_filter = config.say_menu_text_filter\n\
             \x20   def locust_text_filter(text):\n\
             \x20       if locust_previous_filter is not None:\n\
             \x20           text = locust_previous_filter(text)\n\
             \x20       return locust_translations.get(text, text)\n\
             \x20   config.say_menu_text_filter = locust_text_filter\n\
             \x20   # Screen text (text, textbutton, label, tooltips) never reaches\n\
             \x20   # say_menu_text_filter: Ren'Py looks it up in the default\n\
             \x20   # language's string table. Wrap that lookup rather than add\n\
             \x20   # entries, so a translation the game defines, at any init\n\
             \x20   # priority, still wins and never collides with these pairs.\n\
             \x20   # Text that already is one of these translations (a line the\n\
             \x20   # filter above has translated) is not looked up a second time.\n\
             \x20   # On an engine without this table, only screens stay untranslated.\n\
             \x20   try:\n\
             \x20       locust_string_table = renpy.game.script.translator.strings[None]\n\
             \x20       locust_previous_translate = locust_string_table.translate\n\
             \x20       locust_translated = set(locust_translations.values())\n\
             \x20       def locust_translate_string(old):\n\
             \x20           new = locust_previous_translate(old)\n\
             \x20           if new == old and old not in locust_translated:\n\
             \x20               return locust_translations.get(old, new)\n\
             \x20           return new\n\
             \x20       locust_string_table.translate = locust_translate_string\n\
             \x20   except Exception:\n\
             \x20       pass\n"
        );
        let filter_path = game_dir.join("zzz_locust_translate.rpy");
        std::fs::write(&filter_path, file)?;

        Ok(InjectionReport {
            skip_reasons,
            files_modified: 1,
            strings_written,
            strings_skipped,
            warnings: Vec::new(),
            // Extraction deliberately skips `zzz_locust*`, so this file can
            // only reach a patch through the report — never through entries.
            files_written: vec![filter_path],
        })
    }

    /// For RPA-sourced entries: extract .rpy from the archive, apply translations in-place,
    /// and write the translated .rpy files into game/ directory.
    /// Ren'Py loads loose .rpy files with priority over .rpa archives.
    fn inject_replace_rpa(
        &self,
        path: &Path,
        entries: &[StringEntry],
        loose_dest_paths: &std::collections::HashSet<String>,
    ) -> locust_core::error::Result<InjectionReport> {
        let game_dir = if path.is_dir() {
            Self::find_game_dir(path).unwrap_or_else(|| path.join("game"))
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };

        // Find unique RPA files referenced by entries
        let mut rpa_files: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for entry in entries {
            if entry.file_path.extension().is_some_and(|ext| ext == "rpa") {
                rpa_files.insert(entry.file_path.clone());
            }
        }

        // Extract .rpy files from each RPA to a temp dir
        let temp_dir =
            std::env::temp_dir().join(format!("locust_rpa_inject_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir)?;

        // Run the actual injection logic, ensuring temp_dir is always cleaned up
        let result =
            Self::inject_rpa_inner(&game_dir, &temp_dir, &rpa_files, entries, loose_dest_paths);

        // Always cleanup temp dir, even on error
        let _ = std::fs::remove_dir_all(&temp_dir);

        result
    }

    fn inject_rpa_inner(
        game_dir: &Path,
        temp_dir: &Path,
        rpa_files: &std::collections::HashSet<PathBuf>,
        entries: &[StringEntry],
        loose_dest_paths: &std::collections::HashSet<String>,
    ) -> locust_core::error::Result<InjectionReport> {
        let mut warnings = Vec::new();
        for rpa_path in rpa_files {
            if let Err(error) = Self::extract_rpa(rpa_path, temp_dir, &mut warnings) {
                tracing::warn!("Failed to extract {}: {}", rpa_path.display(), error);
                warnings.push(format!("Failed to extract {}: {error}", rpa_path.display()));
            }
        }

        // Build a lookup: filename -> line and text -> (source, translation).
        // The source is checked again against the current extracted script
        // below, so stale database rows can never authorize a code-string edit.
        let mut file_translations: HashMap<String, BTreeMap<_, (&str, &str)>> = HashMap::new();
        for entry in entries {
            if let Some(ref t) = entry.translation {
                if t != &entry.source {
                    // Entry IDs are "filename.rpy#linenumber" or
                    // "archive.rpa#filename.rpy#linenumber".
                    if let Some((prefix, place)) = entry.id.rsplit_once('#') {
                        let filename = prefix.rsplit('#').next().unwrap_or(prefix).to_string();
                        if let Some(place) = line_place(place) {
                            file_translations
                                .entry(filename)
                                .or_default()
                                .insert(place, (&entry.source, t));
                        }
                    }
                }
            }
        }

        let mut files_modified = 0;
        let mut strings_written = 0;
        let mut collision_skipped = 0usize;
        let mut files_written: Vec<PathBuf> = Vec::new();

        // Walk all extracted .rpy files and apply translations by line number
        for dir_entry in walkdir::WalkDir::new(temp_dir)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let fpath = dir_entry.path();
            if fpath.extension().is_none_or(|e| e != "rpy") {
                continue;
            }
            // Revalidate the member-relative destination before using it for a
            // loose override. Never fall back to an absolute filesystem path.
            let Some(rel_path) = fpath
                .strip_prefix(temp_dir)
                .ok()
                .and_then(Path::to_str)
                .and_then(safe_member_relative_path)
            else {
                tracing::warn!("Skipping unsafe RPA member path {:?}", fpath);
                continue;
            };
            // Skip tl/ directory
            if rel_path.starts_with("tl") {
                continue;
            }

            let content = match std::fs::read_to_string(fpath) {
                Ok(c) => c,
                Err(_) => continue,
            };

            // Get the filename (with subdirectory path from temp_dir)
            let filename = rel_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let (current_sources, current_monologues) =
                current_rows(Self::extract_content(fpath, &content), &filename);

            let line_translations = file_translations.get(&filename);
            let mut modified = false;
            let mut new_lines: Vec<String> = Vec::new();
            // Count of texts matched in THIS file. Not added to strings_written
            // until we know the write destination doesn't collide with a loose
            // file below — the collision check happens at the actual write site
            // because only there is the full destination path (with subdirectory)
            // known; the entry id alone only carries the bare basename.
            let mut local_matched = 0usize;

            // A monologue statement is rewritten whole, in as many lines.
            let (bom, body) = split_bom(&content);
            new_lines.push(bom.to_string());
            let lines: Vec<&str> = body.lines().collect();
            let mut monologue_lines: HashMap<usize, String> = HashMap::new();
            for (line_num, source) in &current_monologues {
                let Some((expected, translation)) =
                    line_translations.and_then(|rows| rows.get(&(*line_num, 1)))
                else {
                    continue;
                };
                if *expected != source.as_str() {
                    continue;
                }
                if let Some(bodies) = monologue_rewrite(&lines, *line_num, source, translation) {
                    for (offset, body) in bodies.into_iter().enumerate() {
                        monologue_lines.insert(line_num + offset, body);
                    }
                    modified = true;
                    local_matched += 1;
                }
            }

            // Keep each original terminator (including CRLF and trailing blank
            // lines); literal replacement leaves the rest of the slice intact.
            for (line_idx, line) in body.split_inclusive('\n').enumerate() {
                let line_num = line_idx + 1;
                if let Some(body) = monologue_lines.remove(&line_num) {
                    let terminator = &line[line.trim_end_matches(['\r', '\n']).len()..];
                    new_lines.push(format!("{body}{terminator}"));
                    continue;
                }
                let mut new_line = line.to_string();
                for (&(_, text), (source, translation)) in line_translations
                    .into_iter()
                    .flat_map(|rows| rows.range(line_places(line_num)))
                {
                    // Re-run the same extractor against the current member and
                    // require the same physical source at the same line. This
                    // admits screen text/textbutton/tooltips as well as
                    // dialogue, without admitting arbitrary code literals.
                    let current = (line_num, source.to_string());
                    if current_sources.contains(&current) && !current_monologues.contains(&current)
                    {
                        if let Some(replaced) =
                            replace_extracted_literal(&new_line, text, source, translation)
                        {
                            new_line = replaced;
                            modified = true;
                            local_matched += 1;
                        }
                    }
                }
                new_lines.push(new_line);
            }
            let new_content = new_lines.concat();

            if modified {
                // Write translated .rpy to game/ dir (preserving subdirectory structure)
                let dest = game_dir.join(&rel_path);

                // Destination-collision guard: Ren'Py always loads a loose
                // game/<rel>.rpy with priority over an archive member written to
                // that same destination — the archive copy would never actually
                // be read at runtime. Compare full, normalized destination paths
                // (not just basenames) so a same-named file in a DIFFERENT
                // subdirectory is never mistaken for a collision.
                // `dest.exists()` matters: a loose file recorded at extraction
                // time may since have been deleted (a removed mod), and then the
                // destination is genuinely free — blocking the write would drop
                // the archive translation for nothing.
                let dest_key = normalize_path_for_compare(&dest);
                if loose_dest_paths.contains(&dest_key) && dest.exists() {
                    collision_skipped += local_matched;
                    continue;
                }

                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&dest, &new_content)?;
                files_modified += 1;
                strings_written += local_matched;
                files_written.push(dest.clone());
            }
        }

        if collision_skipped > 0 {
            warnings.push(format!(
                "{collision_skipped} archive-sourced translation(s) skipped: their destination \
                 path collides with an existing loose .rpy file, which Ren'Py always loads with \
                 priority. Applying the archive translation there would have overwritten the \
                 loose file; only the loose file's own translations were applied."
            ));
        }

        let no_translation = entries.iter().filter(|e| e.translation.is_none()).count();
        let identity = entries
            .iter()
            .filter(|e| e.translation.as_deref() == Some(e.source.as_str()))
            .count();
        let unmatched = entries
            .len()
            .saturating_sub(strings_written + collision_skipped + no_translation + identity);
        let mut skip_reasons = std::collections::BTreeMap::new();
        if no_translation > 0 {
            skip_reasons.insert("untranslated".to_string(), no_translation);
        }
        if identity > 0 {
            skip_reasons.insert("unchanged".to_string(), identity);
        }
        if collision_skipped > 0 {
            skip_reasons.insert("destination_collision".to_string(), collision_skipped);
        }
        if unmatched > 0 {
            skip_reasons.insert("source_changed".to_string(), unmatched);
        }

        Ok(InjectionReport {
            skip_reasons,
            files_modified,
            strings_written,
            strings_skipped: entries.len().saturating_sub(strings_written),
            warnings,
            files_written,
        })
    }

    fn has_rpa_files(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .any(|e| e.path().extension().is_some_and(|ext| ext == "rpa"))
            })
            .unwrap_or(false)
    }

    /// Extract .rpy files from a .rpa archive (Ren'Py Archive format).
    /// RPA-3.0 header: `RPA-3.0 <hex_offset> <hex_key>\n`
    /// At offset: zlib-compressed pickle with a dict of filename -> [(offset, length, prefix)]
    fn extract_rpa(
        rpa_path: &Path,
        temp_dir: &Path,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<PathBuf>> {
        let mut file = std::fs::File::open(rpa_path)?;
        let archive_len = file.metadata()?.len();
        let mut header_buf = [0u8; 256];
        let n = file.read(&mut header_buf)?;
        let header = String::from_utf8_lossy(&header_buf[..n]);

        let first_line = header.lines().next().unwrap_or("");
        let parts: Vec<&str> = first_line.split_whitespace().collect();

        if parts.len() < 3 || !parts[0].starts_with("RPA-") {
            return Err(locust_core::error::LocustError::ParseError {
                file: rpa_path.display().to_string(),
                message: "not a valid RPA archive".to_string(),
            });
        }

        let index_offset = u64::from_str_radix(parts[1], 16).map_err(|_| {
            locust_core::error::LocustError::ParseError {
                file: rpa_path.display().to_string(),
                message: "invalid RPA index offset".to_string(),
            }
        })?;

        let key = i64::from_str_radix(parts[2], 16).unwrap_or(0);

        // Read the index (zlib-compressed pickle)
        let compressed_len = archive_len.checked_sub(index_offset).ok_or_else(|| {
            locust_core::error::LocustError::ParseError {
                file: rpa_path.display().to_string(),
                message: format!(
                    "RPA index offset {index_offset} exceeds archive size {archive_len}"
                ),
            }
        })?;
        file.seek(SeekFrom::Start(index_offset))?;
        let mut compressed = Vec::new();
        (&mut file)
            .take(compressed_len)
            .read_to_end(&mut compressed)?;

        // Decompress with zlib (raw deflate with zlib wrapper)
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
            &compressed,
            MAX_RPA_INDEX_SIZE,
        )
        .map_err(|error| locust_core::error::LocustError::ParseError {
            file: rpa_path.display().to_string(),
            message: if error.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput {
                format!("RPA index exceeds 64 MiB ({MAX_RPA_INDEX_SIZE} bytes) decompressed")
            } else {
                format!("failed to decompress RPA index: {:?}", error.status)
            },
        })?;

        // Parse the Python pickle to extract file entries
        // We use a simplified pickle parser that handles the common RPA format
        let index = parse_rpa_pickle(&decompressed, key, &rpa_path.display().to_string())?;

        // Reaching this point with zero members means the pickle parsed
        // CLEANLY to an empty dict (a derailed parse is a hard error naming
        // the offending opcode, above). That is what rpatool or a placeholder
        // archive produces from `{}` — legitimately empty, but a direct
        // `extract <file>.rpa` naming this archive can only ever yield zero
        // strings, so it still fails loudly rather than "succeeding" with
        // nothing. Directory scans degrade this to a warning and move on.
        if index.is_empty() {
            return Err(locust_core::error::LocustError::ParseError {
                file: rpa_path.display().to_string(),
                message: "RPA index parsed cleanly to zero members — the archive is \
                          genuinely empty, nothing to extract"
                    .to_string(),
            });
        }

        // Members may overlap, so the sum of declared lengths can far exceed
        // the archive. Bound what will be written, and check room for it,
        // before the first file is created.
        let declared_total = index
            .iter()
            .filter(|(name, offset, length)| {
                (name.ends_with(".rpy") || name.ends_with(".rpyc"))
                    && *length <= MAX_RPA_MEMBER_SIZE
                    && offset
                        .checked_add(*length as u64)
                        .is_some_and(|end| end <= archive_len)
            })
            .fold(0u64, |total, (_, _, length)| {
                total.saturating_add(*length as u64)
            });
        if declared_total > MAX_RPA_TOTAL_BYTES {
            return Err(locust_core::error::LocustError::ParseError {
                file: rpa_path.display().to_string(),
                message: format!(
                    "RPA members declare {declared_total} bytes in total, over the \
                     {MAX_RPA_TOTAL_BYTES} byte limit; refusing a corrupt or hostile archive"
                ),
            });
        }
        locust_core::patch::diskspace::ensure_room(
            temp_dir,
            declared_total,
            "extracting the RPA archive",
        )?;

        let names: HashSet<&str> = index.iter().map(|(name, _, _)| name.as_str()).collect();
        let mut extracted_files = Vec::new();
        for (name, offset, length) in &index {
            let Some(rel_path) = safe_member_relative_path(name) else {
                let warning = format!(
                    "{}: Skipping unsafe RPA member path {name:?}",
                    rpa_path.display()
                );
                tracing::warn!("{warning}");
                warnings.push(warning);
                continue;
            };
            // Only extract script files
            if !name.ends_with(".rpy") && !name.ends_with(".rpyc") {
                continue;
            }
            // Prefer .rpy source over .rpyc — if both exist, use the source.
            // Lone .rpyc files (how shipped games are packed) are extracted too
            // and mined for strings via the pickle harvester.
            if Self::has_rpy_twin(&names, name) {
                continue;
            }

            let member_len = *length as u64;
            if offset
                .checked_add(member_len)
                .is_none_or(|end| end > archive_len)
            {
                let warning = format!(
                    "{}: Skipping RPA member {name:?}: offset {offset} + length {length} exceeds archive size {archive_len}",
                    rpa_path.display()
                );
                tracing::warn!("{warning}");
                warnings.push(warning);
                continue;
            }
            if *length > MAX_RPA_MEMBER_SIZE {
                let warning = format!(
                    "{}: Skipping RPA member {name:?}: length {length} exceeds 64 MiB ({MAX_RPA_MEMBER_SIZE} bytes)",
                    rpa_path.display()
                );
                tracing::warn!("{warning}");
                warnings.push(warning);
                continue;
            }
            file.seek(SeekFrom::Start(*offset))?;
            let mut data = Vec::new();
            (&mut file).take(member_len).read_to_end(&mut data)?;
            if data.len() != *length {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }

            let out_path = temp_dir.join(rel_path);
            let parent = out_path.parent().unwrap_or(temp_dir);
            // Windows refuses names that are fine inside an archive, such as `what?.rpy`.
            if let Err(error) =
                std::fs::create_dir_all(parent).and_then(|()| std::fs::write(&out_path, &data))
            {
                let warning = format!(
                    "{}: Skipping RPA member {name:?}: {error}",
                    rpa_path.display()
                );
                tracing::warn!("{warning}");
                warnings.push(warning);
                let _ = std::fs::remove_file(&out_path);
                continue;
            }
            extracted_files.push(out_path);
        }

        Ok(extracted_files)
    }

    fn has_rpy_twin(names: &HashSet<&str>, rpyc: &str) -> bool {
        rpyc.ends_with(".rpyc") && names.contains(&rpyc[..rpyc.len() - 1])
    }

    fn has_loose_rpy_twin(file: &Path) -> bool {
        // Enumerate actual names instead of probing with_extension("rpy"):
        // a case-insensitive host must still apply the archive's exact rule.
        let names: Vec<String> = file
            .parent()
            .and_then(|parent| std::fs::read_dir(parent).ok())
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        let names = names.iter().map(String::as_str).collect();
        Self::has_rpy_twin(
            &names,
            &file.file_name().unwrap_or_default().to_string_lossy(),
        )
    }

    fn prepare_loose_file(
        file_path: &Path,
        file_entries: &[&StringEntry],
        content: String,
    ) -> PreparedLooseFile {
        let mut written = 0;
        let filename = file_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        // The current extraction pass is the write allow-list. It carries
        // the extractor's stateful exclusions, so a stale row cannot turn
        // an arbitrary code literal at the old line number into a target.
        let (current_sources, current_monologues) =
            current_rows(Self::extract_content(file_path, &content), &filename);

        // Entries are only counted as written after an exact current-source
        // match and a replacement of the extractor-selected literal.
        let mut line_translations: BTreeMap<_, &StringEntry> = BTreeMap::new();
        for entry in file_entries {
            if let (Some(place), Some(translation)) = (
                entry_place(&entry.id, &filename),
                entry.translation.as_deref(),
            ) {
                if translation != entry.source.as_str() {
                    line_translations.insert(place, entry);
                }
            }
        }

        // A monologue's statement spans lines; it is rewritten whole, in as
        // many lines as it had.
        let (bom, body) = split_bom(&content);
        let lines: Vec<&str> = body.lines().collect();
        let mut monologue_lines: HashMap<usize, String> = HashMap::new();
        for (&(line_num, _), entry) in &line_translations {
            if !current_monologues.contains(&(line_num, entry.source.clone())) {
                continue;
            }
            let Some(bodies) = entry.translation.as_deref().and_then(|translation| {
                monologue_rewrite(&lines, line_num, &entry.source, translation)
            }) else {
                continue;
            };
            for (offset, body) in bodies.into_iter().enumerate() {
                monologue_lines.insert(line_num + offset, body);
            }
            written += 1;
        }

        let mut new_lines = vec![bom.to_string()];
        let mut modified = !monologue_lines.is_empty();
        // Retain per-line terminators rather than normalizing the script
        // or dropping its final newline when a selected literal changes.
        for (line_idx, line) in body.split_inclusive('\n').enumerate() {
            let line_num = line_idx + 1;
            if let Some(body) = monologue_lines.remove(&line_num) {
                let terminator = &line[line.trim_end_matches(['\r', '\n']).len()..];
                new_lines.push(format!("{body}{terminator}"));
                continue;
            }
            let mut new_line = line.to_string();
            for (&(_, text), entry) in line_translations.range(line_places(line_num)) {
                let key = (line_num, entry.source.clone());
                if !current_sources.contains(&key) || current_monologues.contains(&key) {
                    continue;
                }
                if let Some(replaced) = entry.translation.as_deref().and_then(|translation| {
                    replace_extracted_literal(&new_line, text, &entry.source, translation)
                }) {
                    new_line = replaced;
                    written += 1;
                    modified = true;
                }
            }
            new_lines.push(new_line);
        }

        PreparedLooseFile {
            source: content,
            output: modified.then(|| new_lines.concat()),
            written,
        }
    }

    fn extract_file(file_path: &Path) -> Result<Vec<StringEntry>> {
        let content = std::fs::read_to_string(file_path)?;
        Ok(Self::extract_content(file_path, &content))
    }

    fn extract_content(file_path: &Path, content: &str) -> Vec<StringEntry> {
        // Ren'Py ignores a leading UTF-8 byte order mark; left in place it
        // would hide a statement on line 1 (often the file's first label).
        let (_, content) = split_bom(content);
        let filename = file_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        let mut entries = Vec::new();
        // (menu header indent, first child/choice indent). A stack preserves the
        // enclosing menu when a nested menu finishes inside one of its branches.
        let mut menus: Vec<(usize, Option<usize>)> = Vec::new();
        let mut in_python = false;
        let mut python_indent = 0usize;
        // Track multi-line define blocks (dicts, lists, parenthesized values).
        // These contain internal identifiers/config values, not translatable text.
        let mut define_bracket_depth: i32 = 0;
        // A string literal left open by an earlier line: Ren'Py strings may
        // span lines, and the lines inside one belong to that statement.
        let mut open_literal: Option<(u8, bool)> = None;
        // `rpy monologue single|none` changes how Ren'Py splits a
        // triple-quoted say; only the default, `double`, is modeled.
        let mut monologue_double = true;
        // `voice`, `voice sustain` and `nvl clear` lines waiting for the next
        // say in the same block (their indent and code).
        let mut pending_group: Option<(usize, Vec<String>)> = None;
        let mut define_triple_quote = None;
        // Lines that cannot be say statements: the continuation of a
        // multi-line `default` (data such as `"key": {`) and the bodies of
        // screen, layeredimage, transform, style and image blocks (properties
        // such as `fit "contain"`, image names). Explicit `_()` calls and
        // screen text are still extracted there.
        let mut default_bracket_depth: i32 = 0;
        let mut default_triple_quote = None;
        // A `$` line that leaves a bracket open continues on the next lines,
        // as one logical line (Ren'Py's lexer joins them): none of them is a
        // say statement.
        let mut dollar_bracket_depth: i32 = 0;
        let mut dollar_triple_quote = None;
        let mut no_say_block: Option<usize> = None;
        // Track the current label — needed to generate Ren'Py translation identifiers
        // in the format `<label>_<hash>`.
        let mut current_label: Option<String> = None;
        let mut global_labels: Vec<(usize, String)> = Vec::new();

        let all_lines: Vec<&str> = content.lines().collect();
        for (line_idx, line) in all_lines.iter().copied().enumerate() {
            let line_num = line_idx + 1;
            let trimmed = line.trim();
            // Match the Python block tracker: count each leading space/tab as
            // one byte, consistently for headers, choices and branch bodies.
            let indent = line.len() - line.trim_start().len();
            // A say line among a menu's choices is its caption (nointeract).
            let mut menu_caption = false;
            let continued = open_literal.is_some();
            carry_open_literal(line, &mut open_literal);

            // Track labels the way Ren'Py names translation blocks after them:
            // a hidden label keeps the previous one, and a local `.sub` is
            // `<last global label>_sub`.
            // A code line closes every deeper block, with its global label: a
            // sibling block starts again from its parent's.
            if !continued
                && define_bracket_depth == 0
                && define_triple_quote.is_none()
                && !trimmed.is_empty()
                && !trimmed.starts_with('#')
            {
                while global_labels
                    .last()
                    .is_some_and(|(block, _)| *block > indent)
                {
                    global_labels.pop();
                }
            }
            if let Some(mode) = trimmed
                .strip_prefix("rpy monologue ")
                .filter(|_| !continued)
            {
                monologue_double = mode.split_whitespace().next() == Some("double");
            }
            if let Some((name, hidden)) = renpy_label_statement(trimmed).filter(|_| !continued) {
                track_label(name, hidden, indent, &mut global_labels, &mut current_label);
            }

            // Skip continuation lines through the end of the define's brackets
            // and triple-quoted strings, including the closing line.
            if define_bracket_depth > 0 || define_triple_quote.is_some() {
                define_bracket_depth = (define_bracket_depth
                    + define_bracket_delta(line, &mut define_triple_quote))
                .max(0);
                continue;
            }
            if trimmed.starts_with("define ") {
                define_bracket_depth = define_bracket_delta(line, &mut define_triple_quote).max(0);
                // Preserve normal extraction on the first line of the define.
            }
            let in_default_data = default_bracket_depth > 0 || default_triple_quote.is_some();
            if in_default_data {
                default_bracket_depth = (default_bracket_depth
                    + define_bracket_delta(line, &mut default_triple_quote))
                .max(0);
            } else if trimmed.starts_with("default ") {
                default_bracket_depth =
                    define_bracket_delta(line, &mut default_triple_quote).max(0);
            }
            let in_dollar_data = dollar_bracket_depth > 0 || dollar_triple_quote.is_some();
            if in_dollar_data {
                dollar_bracket_depth = (dollar_bracket_depth
                    + define_bracket_delta(line, &mut dollar_triple_quote))
                .max(0);
            } else if trimmed.starts_with('$') && !continued {
                dollar_bracket_depth = define_bracket_delta(line, &mut dollar_triple_quote).max(0);
            }
            let in_data = in_default_data || in_dollar_data;

            // Track python blocks (skip most content inside them)
            let python_header = is_python_block_header(trimmed);
            if python_header {
                in_python = true;
                python_indent = indent;
                // But still check for translatable calls inside python
            }
            if in_python
                && !trimmed.is_empty()
                && indent <= python_indent
                && !python_header
                && !trimmed.starts_with('#')
            {
                in_python = false;
            }
            // After the python tracker, so the first line after a python
            // block is read as the Ren'Py statement it is.
            if let Some(name) = renpy_call_from_label(trimmed).filter(|_| !continued && !in_python)
            {
                track_call_from_label(name, &global_labels, &mut current_label);
            }

            // Comments and blank lines do not close or establish a menu scope.
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            // Ren'Py's translation blocks group consecutive translatable
            // statements with the say after them; any other statement ends
            // the group, which then holds no say and needs no translation.
            let group = if continued {
                None
            } else {
                pending_group.take()
            };
            if !continued && !in_python && !in_data && is_translatable_statement(trimmed) {
                let mut codes = match group {
                    Some((at, codes)) if at == indent => codes,
                    _ => Vec::new(),
                };
                codes.push(code_before_comment(line.trim_start()).to_string());
                pending_group = Some((indent, codes));
                continue;
            }
            if no_say_block.is_some_and(|block| indent <= block) {
                no_say_block = None;
            }
            // In `default` and multi-line `$` data only dict keys are
            // excluded: other values can be prose a screen shows (`text entry`
            // goes through the string table too).
            let dict_key = in_data
                && extract_quoted_string(trimmed)
                    .is_some_and(|(_, end)| trimmed[end..].trim_start().starts_with(':'));
            let say_allowed = !dict_key && no_say_block.is_none() && !continued;
            // A trailing ` # comment` may follow the header's colon.
            let header = trimmed
                .split_once(" #")
                .map_or(trimmed, |(code, _)| code)
                .trim_end();
            if no_say_block.is_none()
                && header.ends_with(':')
                && ["screen ", "layeredimage ", "transform ", "style ", "image "]
                    .iter()
                    .any(|keyword| trimmed.starts_with(keyword))
            {
                no_say_block = Some(indent);
            }

            // Python strings must not be mistaken for choices or nested menus.
            if !in_python && !continued {
                while menus.last().is_some_and(|(header, _)| indent <= *header) {
                    menus.pop();
                }
                if let Some(name) = renpy_menu_header(trimmed) {
                    // `menu name:` is also a label for the lines after it.
                    if let Some(name) = name {
                        track_label(name, false, indent, &mut global_labels, &mut current_label);
                    }
                    menus.push((indent, None));
                    continue;
                }
                if let Some((_, choice_indent)) = menus.last_mut() {
                    let choice_indent = *choice_indent.get_or_insert(indent);
                    if indent == choice_indent {
                        // Bare captions are translated via strings blocks in
                        // the corpus, so retain their existing menu tag.
                        let text = extract_menu_choice(trimmed).or_else(|| {
                            let (text, end) = extract_say_literal(trimmed)?;
                            let after = trimmed[end..].trim();
                            (!text.is_empty() && (after.is_empty() || after.starts_with('#')))
                                .then_some(text)
                        });
                        if let Some(text) = text {
                            let id = format!("{}#{}", filename, line_num);
                            let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                            entry.tags = vec!["menu".to_string()];
                            entries.push(entry);
                            continue;
                        }
                        if trimmed.starts_with("set ") {
                            continue;
                        }
                        menu_caption = true;
                    }
                }
            }

            // _("text") and __("text") patterns — always translatable
            let marked = underscore_calls(trimmed);
            if !marked.is_empty() {
                for (index, text) in marked.into_iter().enumerate() {
                    let mut id = format!("{}#{}", filename, line_num);
                    if index > 0 {
                        id = format!("{id}.{}", index + 1);
                    }
                    let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                    entry.tags = vec!["ui_label".to_string()];
                    entries.push(entry);
                }
                continue;
            }

            // _p("""text""") — multi-paragraph translatable text
            if let Some(text) = extract_p_call(trimmed) {
                let id = format!("{}#{}", filename, line_num);
                let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                entry.tags = vec!["ui_label".to_string()];
                entries.push(entry);
                continue;
            }

            // Character("Name") in define or $ — extract the character name
            if let Some(name) = extract_character_name(trimmed)
                .filter(|_| !is_dynamic_character(&all_lines[line_idx..]))
            {
                let id = format!("{}#{}", filename, line_num);
                let mut entry = StringEntry::new(id, name, file_path.to_path_buf());
                entry.tags = vec!["actor_name".to_string()];
                entries.push(entry);
                continue;
            }

            // renpy.notify("text") — player-visible notification
            if let Some(text) = extract_renpy_call(trimmed, "renpy.notify(") {
                let id = format!("{}#{}", filename, line_num);
                let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                entry.tags = vec!["ui_label".to_string()];
                entries.push(entry);
                continue;
            }

            // renpy.input("prompt") — input prompt text
            if let Some(text) = extract_renpy_call(trimmed, "renpy.input(") {
                let id = format!("{}#{}", filename, line_num);
                let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                entry.tags = vec!["ui_label".to_string()];
                entries.push(entry);
                continue;
            }

            // Inside python blocks, skip everything else
            if in_python {
                continue;
            }

            // define gui.xxx = "text" (but not file paths, colors, etc.)
            if let Some(text) = extract_define_string(trimmed) {
                let id = format!("{}#{}", filename, line_num);
                let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                entry.tags = vec!["ui_label".to_string()];
                entries.push(entry);
                continue;
            }

            // Screen UI text: text "string", textbutton "string", tooltip "string"
            if let Some(text) = extract_screen_text(trimmed) {
                let id = format!("{}#{}", filename, line_num);
                let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                entry.tags = vec!["ui_label".to_string()];
                entries.push(entry);
                continue;
            }

            if !say_allowed {
                continue;
            }

            // A string inside data is a value, never a say: it goes to the
            // strings table, which translates it wherever the game shows it
            // through `!t` or `_()`.
            if in_data {
                if let Some((None, text)) = extract_say_statement(trimmed) {
                    let id = format!("{}#{}", filename, line_num);
                    let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                    entry.tags = vec!["ui_label".to_string()];
                    entries.push(entry);
                }
                continue;
            }

            // centered "text" — always translatable
            if let Some(rest) = trimmed.strip_prefix("centered ") {
                let rest = rest.trim();
                if let Some((text, _)) = extract_quoted_string(rest) {
                    if !text.is_empty() && !is_file_reference(text) {
                        let id = format!("{}#{}", filename, line_num);
                        let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                        entry.tags = vec!["dialogue".to_string()];
                        // Store label in metadata for proper Ren'Py translation block generation
                        if let Some(ref lbl) = current_label {
                            entry.metadata.insert(
                                "label".to_string(),
                                serde_json::Value::String(lbl.clone()),
                            );
                        }
                        insert_say_code(&mut entry, trimmed, menu_caption);
                        insert_group(&mut entry, group.as_ref(), indent);
                        entries.push(entry);
                        continue;
                    }
                }
            }

            // A triple-quoted say: one row for the statement, its paragraphs
            // separated by a blank line. Ren'Py makes it one say per paragraph.
            // An ordinary string that spans lines is one paragraph.
            // Outside a label (such as a module header string) there is no
            // translation block to write it to.
            let spans_lines = matches!(open_literal, Some((b'"' | b'\'', false)));
            let triple_quoted = trimmed.contains("\"\"\"") || trimmed.contains("'''");
            if !menu_caption
                && current_label.is_some()
                && (spans_lines || (monologue_double && triple_quoted))
            {
                if let Some(monologue) = monologue_say(all_lines[line_idx..].iter().copied()) {
                    let code_line = monologue.code_line.trim();
                    if let (Some((character, "x")), Some(code)) = (
                        extract_say_statement(code_line),
                        renpy_say_code(code_line, false),
                    ) {
                        if code.what == "x" && (code.id.is_none() || spans_lines) {
                            let id = format!("{}#{}", filename, line_num);
                            let mut entry = StringEntry::new(
                                id,
                                monologue.paragraphs.join("\n\n"),
                                file_path.to_path_buf(),
                            );
                            entry.tags = vec!["dialogue".to_string()];
                            entry.context = character.as_deref().map(str::to_string);
                            if let Some(ref lbl) = current_label {
                                entry.metadata.insert(
                                    "label".to_string(),
                                    serde_json::Value::String(lbl.clone()),
                                );
                            }
                            insert_say_parts(&mut entry, &code);
                            insert_group(&mut entry, group.as_ref(), indent);
                            entry
                                .metadata
                                .insert(MONOLOGUE_KEY.into(), serde_json::Value::Bool(true));
                            entries.push(entry);
                            continue;
                        }
                    }
                }
            }

            // say statement: character "text" or just "text"
            // Branch bodies follow the same extraction path as outside menus.
            if let Some((character, text)) = extract_say_statement(trimmed) {
                let id = format!("{}#{}", filename, line_num);
                let mut entry = StringEntry::new(id, text, file_path.to_path_buf());
                entry.tags = vec!["dialogue".to_string()];
                if let Some(ch) = character {
                    entry.context = Some(ch.to_string());
                }
                // Store label in metadata for proper Ren'Py translation block generation
                if let Some(ref lbl) = current_label {
                    entry
                        .metadata
                        .insert("label".to_string(), serde_json::Value::String(lbl.clone()));
                }
                insert_say_code(&mut entry, trimmed, menu_caption);
                insert_group(&mut entry, group.as_ref(), indent);
                entries.push(entry);
            }
        }

        entries
    }
}

/// A script's leading UTF-8 byte order mark and the text after it. Ren'Py
/// ignores the mark; readers that pair lines with extracted rows work on the
/// text, and writers put the mark back unchanged.
fn split_bom(content: &str) -> (&str, &str) {
    match content.strip_prefix('\u{feff}') {
        Some(body) => (&content[..content.len() - body.len()], body),
        None => ("", content),
    }
}

/// Count define brackets outside strings/comments with constant-size state.
/// This is not a Python parser: bracket kinds are not matched, and only triple
/// quotes carry string state across lines (ordinary strings are line-local).
fn define_bracket_delta(line: &str, triple_quote: &mut Option<u8>) -> i32 {
    let bytes = line.as_bytes();
    let mut pos = 0;
    let mut delta = 0;
    let mut quote = triple_quote.map(|delimiter| (delimiter, true));

    while pos < bytes.len() {
        if let Some((delimiter, triple)) = quote {
            if bytes[pos] == b'\\' {
                pos += 2;
            } else if bytes[pos] == delimiter
                && (!triple || bytes[pos..].starts_with(&[delimiter; 3]))
            {
                pos += if triple { 3 } else { 1 };
                quote = None;
            } else {
                pos += 1;
            }
            continue;
        }
        match bytes[pos] {
            b'#' => break,
            b'\'' | b'"' => {
                let delimiter = bytes[pos];
                let triple = bytes[pos..].starts_with(&[delimiter; 3]);
                quote = Some((delimiter, triple));
                pos += if triple { 3 } else { 1 };
                continue;
            }
            b'{' | b'[' | b'(' => delta += 1,
            b'}' | b']' | b')' => delta -= 1,
            _ => {}
        }
        pos += 1;
    }
    *triple_quote = quote.and_then(|(delimiter, triple)| triple.then_some(delimiter));
    delta
}

/// Carry a string literal left open at the end of `line` to the next line, as
/// Ren'Py's lexer joins a string that spans lines. Its strings are quoted
/// with `"`, `'` or a backtick; `open` is the literal's delimiter and whether
/// it is tripled. `#` outside a string ends the scan. Returns where the literal
/// starts when this line opens it.
fn carry_open_literal(line: &str, open: &mut Option<(u8, bool)>) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    let mut start = None;
    while pos < bytes.len() {
        if let Some((delimiter, triple)) = *open {
            if bytes[pos] == b'\\' {
                pos += 2;
            } else if bytes[pos] == delimiter
                && (!triple || bytes[pos..].starts_with(&[delimiter; 3]))
            {
                pos += if triple { 3 } else { 1 };
                *open = None;
            } else {
                pos += 1;
            }
            continue;
        }
        match bytes[pos] {
            b'#' => break,
            delimiter @ (b'\'' | b'"' | b'`') => {
                let triple = bytes[pos..].starts_with(&[delimiter; 3]);
                *open = Some((delimiter, triple));
                start = Some(pos);
                pos += if triple { 3 } else { 1 };
            }
            _ => pos += 1,
        }
    }
    start.filter(|_| open.is_some())
}

/// Recognize complete Python headers, including init priorities and named stores.
/// Plain `init:` blocks still contain Ren'Py statements and are not Python blocks.
fn is_python_block_header(line: &str) -> bool {
    let statement = line.split('#').next().unwrap_or(line).trim();
    let Some(header) = statement.strip_suffix(':') else {
        return false;
    };
    let mut words = header.split_whitespace().peekable();
    match words.next() {
        Some("python") => {}
        Some("init") => {
            if words.peek().is_some_and(|word| {
                let digits = word.strip_prefix(['-', '+']).unwrap_or(word);
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            }) {
                words.next();
            }
            if words.next() != Some("python") {
                return false;
            }
        }
        Some("translate") => {
            return words.next().is_some_and(is_python_store_name)
                && words.next() == Some("python")
                && words.next().is_none();
        }
        _ => return false,
    }
    for modifier in ["early", "hide"] {
        if words.peek() == Some(&modifier) {
            words.next();
        }
    }
    match words.next() {
        None => true,
        Some("in") => words.next().is_some_and(is_python_store_name) && words.next().is_none(),
        _ => false,
    }
}

fn is_python_store_name(name: &str) -> bool {
    name.split('.').all(|part| {
        let mut chars = part.chars();
        chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            && chars.all(|c| c == '_' || c.is_alphanumeric())
    })
}

fn extract_quoted_string(s: &str) -> Option<(&str, usize)> {
    let s = s.trim();
    if !s.starts_with('"') {
        return None;
    }
    let inner = &s[1..];
    let mut escaped = false;
    for (i, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            return Some((&inner[..i], 1 + i + 1));
        }
    }
    None
}

/// A say statement's text literal: Ren'Py's lexer reads `'...'` as well as
/// `"..."`. Returns the text as written and its end, like
/// [`extract_quoted_string`].
fn extract_say_literal(s: &str) -> Option<(&str, usize)> {
    let s = s.trim();
    let quote = s.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let inner = &s[1..];
    let mut escaped = false;
    for (i, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote {
            return Some((&inner[..i], 1 + i + 1));
        }
    }
    None
}

/// Screen words that are not Ren'Py statements and never take a string (a
/// screen's `tag` takes a name), so `word "text"` can only be a say
/// statement by a character of that name.
const SCREEN_PROPERTY_WORDS: &[&str] = &["tag"];

fn extract_say_statement(line: &str) -> Option<(Option<Cow<'_, str>>, &str)> {
    let (speaker, text) = extract_say_parts(line)?;
    let start = text.as_ptr() as usize - line.as_ptr() as usize;
    if line[..start].ends_with('\'')
        && renpy_say_code(line, false).is_none_or(|code| code.what != text)
    {
        return None;
    }
    Some((speaker, text))
}

fn extract_say_parts(line: &str) -> Option<(Option<Cow<'_, str>>, &str)> {
    let trimmed = line.trim();

    // Skip non-say lines
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with("label ")
        || trimmed.starts_with("jump ")
        || trimmed.starts_with("return ")
        || trimmed.starts_with("define ")
        || trimmed.starts_with("default ")
        || trimmed.starts_with("menu:")
        || trimmed.starts_with("if ")
        || trimmed.starts_with("elif ")
        || trimmed.starts_with("else:")
        || trimmed.starts_with("while ")
        || trimmed.starts_with("for ")
        || trimmed.starts_with("python:")
        || trimmed.starts_with("init ")
        || trimmed.starts_with("$")
        || trimmed.starts_with("scene ")
        || trimmed.starts_with("show ")
        || trimmed.starts_with("hide ")
        || trimmed.starts_with("with ")
        || trimmed.starts_with("play ")
        || trimmed.starts_with("stop ")
        || trimmed.starts_with("pause ")
        || trimmed.starts_with("call ")
        || trimmed.starts_with("pass ")
        || trimmed.starts_with("translate ")
        // Image/UI property keywords
        || trimmed.starts_with("idle ")
        || trimmed.starts_with("hover ")
        || trimmed.starts_with("insensitive ")
        || trimmed.starts_with("selected_idle ")
        || trimmed.starts_with("selected_hover ")
        || trimmed.starts_with("ground ")
        || trimmed.starts_with("image ")
        || trimmed.starts_with("add ")
        || trimmed.starts_with("use ")
        || trimmed.starts_with("screen ")
        || trimmed.starts_with("style ")
        || trimmed.starts_with("transform ")
        || trimmed.starts_with("at ")
        || trimmed.starts_with("xpos ")
        || trimmed.starts_with("ypos ")
        || trimmed.starts_with("xalign ")
        || trimmed.starts_with("yalign ")
        || trimmed.starts_with("xsize ")
        || trimmed.starts_with("ysize ")
        || trimmed.starts_with("action ")
        || trimmed.starts_with("hovered ")
        || trimmed.starts_with("unhovered ")
        || trimmed.starts_with("background ")
        // Screen/style property keywords (common false positive sources)
        || trimmed.starts_with("layout ")
        || trimmed.starts_with("text_align ")
        || trimmed.starts_with("style_prefix ")
        || trimmed.starts_with("variant ")
        || trimmed.starts_with("scrollbars ")
        || trimmed.starts_with("size_group ")
        || trimmed.starts_with("focus_mask ")
        || trimmed.starts_with("group ")
        || trimmed.starts_with("key ")
        || trimmed.starts_with("id ")
        || trimmed.starts_with("foreground ")
        || trimmed.starts_with("side ")
        || trimmed.starts_with("child ")
        || trimmed.starts_with("has ")
        || trimmed.starts_with("alt ")
        || trimmed.starts_with("prefix ")
        || trimmed.starts_with("suffix ")
        || trimmed.starts_with("clicked ")
        || trimmed.starts_with("released ")
        || trimmed.starts_with("activate_sound ")
        || trimmed.starts_with("hover_sound ")
        || trimmed.starts_with("sensitive ")
        || trimmed.starts_with("selected ")
        || trimmed.starts_with("tooltip ")
        // Handled by dedicated extractors
        || trimmed.starts_with("text ")
        || trimmed.starts_with("textbutton ")
        || trimmed.starts_with("centered ")
        // Screen words that Ren'Py does not reserve: in a label they name a
        // character (The Pilgrimage's `tag`), so only a line that is not a
        // whole say statement is screen code.
        || (SCREEN_PROPERTY_WORDS
            .iter()
            .any(|word| say_keyword(trimmed, word).is_some())
            && renpy_say_code(trimmed, false).is_none())
    {
        return None;
    }

    // Narrator: just "text"
    if trimmed.starts_with(['"', '\'']) {
        let (text, end) = extract_say_literal(trimmed)?;
        // `"Name" "text"` or `"Name" attribute "text"`: the first string is
        // the speaker. It is kept as written, with its attributes single-spaced,
        // because that is Ren'Py's statement code and with it the translation
        // block ID: `"Name" attribute "text"`. A triple-quoted line is narration.
        let after = trimmed[end..].trim_start();
        if !text.is_empty() && !trimmed.starts_with("\"\"\"") && !trimmed.starts_with("'''") {
            if let Some(quote_pos) = after.find(['"', '\'']) {
                let attributes = &after[..quote_pos];
                let attributes_only = attributes
                    .split_whitespace()
                    .all(|w| w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
                if attributes_only {
                    if let Some((what, _)) = extract_say_literal(&after[quote_pos..]) {
                        if !what.is_empty() && !is_file_reference(what) {
                            let speaker = std::iter::once(&trimmed[..end])
                                .chain(attributes.split_whitespace())
                                .collect::<Vec<_>>()
                                .join(" ");
                            return Some((Some(Cow::Owned(speaker)), what));
                        }
                    }
                }
            }
        }
        if !text.is_empty() && !is_file_reference(text) {
            return Some((None, text));
        }
        return None;
    }

    // Character say: `identifier "text"`, `identifier expression "text"`,
    // `identifier expression_num "text"`, or `identifier"text"` (no space)
    // Find the first quote to locate where dialogue text begins
    if let Some(quote_pos) = trimmed.find(['"', '\'']) {
        if quote_pos > 0 {
            let before_quote = trimmed[..quote_pos].trim_end();
            // Split the part before the quote into words
            let words: Vec<&str> = before_quote.split_whitespace().collect();
            if !words.is_empty() {
                let character = words[0];
                // Character must be a name (`e`) or an attribute (`mc.c`)
                // and not start with a keyword.
                if say_who_len(character) == character.len()
                    && !character.split('.').next().is_some_and(is_renpy_keyword)
                {
                    // All words between character and quote must be identifiers/numbers (expression tags)
                    let valid_middle = words[1..]
                        .iter()
                        .all(|w| w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
                    if valid_middle {
                        let rest = &trimmed[quote_pos..];
                        if let Some((text, _)) = extract_say_literal(rest) {
                            if !text.is_empty() && !is_file_reference(text) {
                                return Some((Some(Cow::Borrowed(character)), text));
                            }
                        }
                    }
                }
            }
        }
    }

    None
}

/// Length of the speaker at the start of `line`: a name, or a name with
/// attributes (`mc.c`), the forms of Ren'Py's speaker expression found in
/// games. Zero when there is none.
fn say_who_len(line: &str) -> usize {
    let part = |rest: &str| {
        rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(rest.len())
    };
    let mut end = part(line);
    if end == 0 {
        return 0;
    }
    while let Some(rest) = line[end..].strip_prefix('.') {
        let len = part(rest);
        if len == 0 || rest.starts_with(|c: char| c.is_ascii_digit()) {
            break;
        }
        end += 1 + len;
    }
    end
}

/// Follow Ren'Py's two label states. The translation ID prefix is the last
/// label in script order (a hidden one does not count). The global label
/// that names a local `.sub` belongs to the block a label sits in: inner
/// blocks inherit it, and a change inside one never reaches its parent.
fn track_label(
    name: &str,
    hidden: bool,
    indent: usize,
    global_labels: &mut Vec<(usize, String)>,
    current_label: &mut Option<String>,
) {
    while global_labels
        .last()
        .is_some_and(|(block, _)| *block > indent)
    {
        global_labels.pop();
    }
    let full = match name.strip_prefix('.') {
        Some(local) => global_labels
            .last()
            .map(|(_, global)| format!("{global}.{local}")),
        None => {
            let global = name.split('.').next().unwrap_or(name).to_string();
            match global_labels.last_mut() {
                Some((block, value)) if *block == indent => *value = global,
                _ => global_labels.push((indent, global)),
            }
            Some(name.to_string())
        }
    };
    // A label starting with `_` only gives blocks an alternate name.
    if let Some(full) = full.filter(|full| !hidden && !full.starts_with('_')) {
        *current_label = Some(full.replace('.', "_"));
    }
}

/// `call ... from name` declares a label that names the translation blocks
/// after it. It does not change the global label for `.local` names.
fn track_call_from_label(
    name: &str,
    global_labels: &[(usize, String)],
    current_label: &mut Option<String>,
) {
    let full = match name.strip_prefix('.') {
        Some(local) => global_labels
            .last()
            .map(|(_, global)| format!("{global}.{local}")),
        None => Some(name.to_string()),
    };
    if let Some(full) = full.filter(|full| !full.starts_with('_')) {
        *current_label = Some(full.replace('.', "_"));
    }
}

/// Ren'Py's `label_name`: a word (`[A-Za-z_ -�]` then digits too),
/// optionally `.`-qualified or local (`.sub`). Returns it and the rest.
fn renpy_label_name(rest: &str) -> Option<(&str, &str)> {
    let word =
        |c: char| c.is_ascii_alphanumeric() || c == '_' || ('\u{a0}'..='\u{fffd}').contains(&c);
    let end = rest
        .find(|c: char| !(word(c) || c == '.'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    let valid = !name.is_empty()
        && !name.ends_with('.')
        && !name.contains("..")
        && name
            .split('.')
            .filter(|part| !part.is_empty())
            .all(|part| !part.starts_with(|c: char| c.is_ascii_digit()))
        && name.matches('.').count() <= 1;
    valid.then(|| (name, &rest[end..]))
}

/// The word Ren'Py's lexer reads at the start of `text` (`l.word()`).
fn leading_renpy_word(text: &str) -> Option<&str> {
    let start =
        |c: char| c.is_ascii_alphabetic() || c == '_' || ('\u{a0}'..='\u{fffd}').contains(&c);
    if !text.starts_with(start) {
        return None;
    }
    let end = text
        .find(|c: char| !(start(c) || c.is_ascii_digit()))
        .unwrap_or(text.len());
    Some(&text[..end])
}

/// Adds the first word of every statement the script registers with
/// `renpy.register_statement("name", ...)`. Ren'Py's parser takes a line
/// starting with such a word for that statement (or fails on it), never for
/// a say.
fn registered_statement_words(content: &str, words: &mut HashSet<String>) {
    const CALL: &str = "register_statement";
    let mut search = 0;
    let mut line_start = 0;
    while let Some(found) = content[search..].find(CALL) {
        let at = search + found;
        // Only the text since the previous match can move the line start,
        // and the prefix is checked from its end, so the scan stays linear
        // on a long line holding many matches.
        if let Some(newline) = content[search..at].rfind('\n') {
            line_start = search + newline + 1;
        }
        search = at + CALL.len();
        // Only blanks, or blanks and `renpy.`, may come before the call.
        let before = &content[line_start..at];
        if !before
            .strip_suffix("renpy.")
            .unwrap_or(before)
            .trim_end()
            .is_empty()
        {
            continue;
        }
        let Some(rest) = content[search..].trim_start().strip_prefix('(') else {
            continue;
        };
        let mut rest = rest.trim_start();
        if let Some(value) = rest
            .strip_prefix("name")
            .and_then(|after| after.trim_start().strip_prefix('='))
        {
            rest = value.trim_start();
        }
        let rest = rest.strip_prefix(['r', 'u', 'R', 'U']).unwrap_or(rest);
        let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            continue;
        };
        let body = &rest[1..];
        let Some(end) = body.find([quote, '\\', '\n']) else {
            continue;
        };
        if body[end..].starts_with(quote) {
            if let Some(word) = leading_renpy_word(body[..end].trim_start()) {
                words.insert(word.to_string());
            }
        }
    }
}

/// The string literal still open after `line`, given the one open before it
/// (`"`, `'`, or a triple quote; a backslash escapes the next character and
/// `#` outside a string ends the line).
fn open_literal_after(line: &str, mut open: Option<&'static str>) -> Option<&'static str> {
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(quote) = open {
            if let Some(after) = rest.strip_prefix('\\') {
                let mut chars = after.chars();
                chars.next();
                rest = chars.as_str();
            } else if let Some(after) = rest.strip_prefix(quote) {
                open = None;
                rest = after;
            } else {
                let mut chars = rest.chars();
                chars.next();
                rest = chars.as_str();
            }
            continue;
        }
        if rest.starts_with('#') {
            break;
        }
        if let Some(quote) = ["\"\"\"", "'''", "\"", "'"]
            .into_iter()
            .find(|quote| rest.starts_with(quote))
        {
            open = Some(quote);
            rest = &rest[quote.len()..];
        } else {
            let mut chars = rest.chars();
            chars.next();
            rest = chars.as_str();
        }
    }
    open
}

/// Lines (1-based) that start a registered statement or are nested in its
/// block. The game's own parser reads them, so none of them is a Ren'Py say.
fn custom_statement_lines(content: &str, words: &HashSet<String>) -> HashSet<usize> {
    let mut lines = HashSet::new();
    let mut block: Option<usize> = None;
    let mut python: Option<usize> = None;
    let mut literal: Option<&'static str> = None;
    for (index, line) in split_bom(content).1.lines().enumerate() {
        // A line that starts inside a string literal continues a statement.
        let continued = literal.is_some();
        literal = open_literal_after(line, literal);
        if continued {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if block.is_some_and(|open| indent > open) {
            lines.insert(index + 1);
            continue;
        }
        block = None;
        if python.is_some_and(|open| indent > open) {
            continue;
        }
        python = None;
        if trimmed.trim_end().ends_with(':')
            && matches!(leading_renpy_word(trimmed), Some("init" | "python"))
            && trimmed
                .split_whitespace()
                .any(|word| word.trim_end_matches(':') == "python")
        {
            python = Some(indent);
            continue;
        }
        if leading_renpy_word(trimmed).is_some_and(|word| words.contains(word)) {
            lines.insert(index + 1);
            block = Some(indent);
        }
    }
    lines
}

/// Moves the dialogue rows read from a registered statement's line or block
/// to the strings table (they lose `label`), where the game's own parser
/// looks them up; Add mode would otherwise write them as says. The rows stay,
/// so saved translations and Replace keep working. A script is its path as rows
/// record it, its file name and its text.
fn route_registered_statements(entries: &mut [StringEntry], scripts: &[(PathBuf, String, String)]) {
    let mut words = HashSet::new();
    for (_, _, content) in scripts {
        registered_statement_words(content, &mut words);
    }
    if words.is_empty() {
        return;
    }
    // Archived members with the same file name share row ids (`name#line`),
    // so their rows cannot be told apart: leave those as they were.
    let mut shared: HashMap<(&Path, &str), usize> = HashMap::new();
    for (path, filename, _) in scripts {
        *shared
            .entry((path.as_path(), filename.as_str()))
            .or_default() += 1;
    }
    let mut statements: HashMap<(&Path, &str), HashSet<usize>> = HashMap::new();
    for (path, filename, content) in scripts {
        let script = (path.as_path(), filename.as_str());
        if shared[&script] > 1 {
            continue;
        }
        let lines = custom_statement_lines(content, &words);
        if !lines.is_empty() {
            statements.insert(script, lines);
        }
    }
    for entry in entries {
        let in_statement = split_place(&entry.id).is_some_and(|(filename, place)| {
            statements
                .get(&(entry.file_path.as_path(), filename))
                .zip(line_place(place))
                .is_some_and(|(lines, (line, _))| lines.contains(&line))
        });
        if in_statement {
            entry.metadata.remove("label");
        }
    }
}

/// A menu header as Ren'Py's parser reads it: `menu [name][(args)]:`, then
/// nothing or a comment. Returns the menu's label name, if it has one.
fn renpy_menu_header(trimmed: &str) -> Option<Option<&str>> {
    let rest = trimmed.strip_prefix("menu")?;
    if !rest.starts_with([' ', '\t', ':', '(']) {
        return None;
    }
    let rest = rest.trim_start();
    let (name, mut rest) = match renpy_label_name(rest) {
        Some((name, rest)) => (Some(name), rest.trim_start()),
        None => (None, rest),
    };
    if let Some(arguments) = rest.strip_prefix('(') {
        let (_, after) = python_span(arguments, ")", false)?;
        rest = after[1..].trim_start();
    }
    let rest = rest.strip_prefix(':')?.trim_start();
    (rest.is_empty() || rest.starts_with('#')).then_some(name)
}

/// A label statement as Ren'Py's parser reads it: `label name[(params)]
/// [hide]:`, then nothing or a comment. Returns the name (a local one starts
/// with `.`) and whether it is hidden. A screen's `label "Text"` is not one.
fn renpy_label_statement(trimmed: &str) -> Option<(&str, bool)> {
    let rest = trimmed.strip_prefix("label")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let (name, rest) = renpy_label_name(rest.trim_start())?;
    let mut rest = rest.trim_start();
    if let Some(parameters) = rest.strip_prefix('(') {
        let (_, after) = python_span(parameters, ")", false)?;
        rest = after[1..].trim_start();
    }
    let hidden = match say_keyword(rest, "hide") {
        Some(after) => {
            rest = after.trim_start();
            true
        }
        None => false,
    };
    let rest = rest.strip_prefix(':')?.trim_start();
    (rest.is_empty() || rest.starts_with('#')).then_some((name, hidden))
}

/// The label a `call` statement declares with `from name` (Ren'Py's parser
/// appends a `Label` node for it), as written: `name`, `.local` or
/// `global.local`.
fn renpy_call_from_label(trimmed: &str) -> Option<&str> {
    let rest = say_keyword(trimmed, "call")?;
    if say_keyword(rest.trim_start(), "screen").is_some() {
        return None;
    }
    // The last top-level ` from ` outside strings, brackets and a comment.
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut from = None;
    let mut pos = 0;
    while pos < bytes.len() {
        let byte = bytes[pos];
        if let Some(delimiter) = quote {
            if byte == b'\\' {
                pos += 1;
            } else if byte == delimiter {
                quote = None;
            }
        } else {
            match byte {
                b'"' | b'\'' | b'`' => quote = Some(byte),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b'#' => break,
                b'f' if depth == 0
                    && pos > 0
                    && bytes[pos - 1].is_ascii_whitespace()
                    && rest[pos..].starts_with("from")
                    && rest[pos + 4..].starts_with(char::is_whitespace) =>
                {
                    from = Some(pos + 4);
                }
                _ => {}
            }
        }
        pos += 1;
    }
    let (name, after) = renpy_label_name(rest[from?..].trim_start())?;
    let after = after.trim_start();
    (after.is_empty() || after.starts_with('#')).then_some(name)
}

/// Metadata keys holding the parts of a say statement's code that the
/// speaker context does not give: Ren'Py hashes the whole statement into the
/// translation block ID. Stored only when a line has them.
const SAY_PREFIX_KEY: &str = "renpy_say_prefix";
const SAY_SUFFIX_KEY: &str = "renpy_say_suffix";
const SAY_ID_KEY: &str = "renpy_say_id";

/// A say statement's code around its text, as Ren'Py's `Say.get_code` writes
/// it: who and attributes before the text, then `nointeract`, `id`,
/// arguments and `with` after it, in that order, single-spaced.
#[derive(Debug, PartialEq)]
struct SayCode<'a> {
    prefix: String,
    what: &'a str,
    suffix: String,
    id: Option<&'a str>,
}

/// Parse a one-line say statement the way Ren'Py's parser reads it. None for
/// any shape this does not model (triple quotes, a tail it cannot read), so
/// the caller keeps the code it can build from the speaker alone.
fn renpy_say_code(line: &str, menu_caption: bool) -> Option<SayCode<'_>> {
    let line = line.trim();
    if line.starts_with("\"\"\"") || line.starts_with("'''") {
        return None;
    }
    // Ren'Py tries `"text" clauses` first and falls back to `who attrs "text"`;
    // a string speaker is kept as written, in either quote.
    let (prefix, rest) = if line.starts_with(['"', '\'']) {
        let (_, end) = extract_say_literal(line)?;
        match say_attributes(&line[end..]) {
            Some((attributes, rest)) if rest.starts_with(['"', '\'']) => {
                let mut prefix = vec![&line[..end]];
                prefix.extend(attributes);
                (prefix.join(" "), rest)
            }
            _ => (String::new(), line),
        }
    } else {
        let who_end = say_who_len(line);
        if who_end == 0 {
            return None;
        }
        let (attributes, rest) = say_attributes(&line[who_end..])?;
        let mut prefix = vec![&line[..who_end]];
        prefix.extend(attributes);
        (prefix.join(" "), rest)
    };
    let (what, end) = extract_say_literal(rest)?;
    let mut rest = &rest[end..];
    let (mut nointeract, mut id, mut arguments, mut with) = (menu_caption, None, None, None);
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('#') {
            break;
        }
        if let Some(after) = say_keyword(rest, "nointeract") {
            nointeract = true;
            rest = after;
        } else if let Some(after) = say_keyword(rest, "with") {
            let (expression, after) = python_span(after.trim_start(), "", true)?;
            if after.trim_start().starts_with(['(', '[', '.']) {
                return None;
            }
            if with.is_some() || expression.is_empty() {
                return None;
            }
            with = Some(expression);
            rest = after;
        } else if let Some(after) = say_keyword(rest, "id") {
            let after = after.trim_start();
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            if end == 0 {
                return None;
            }
            id = Some(&after[..end]);
            rest = &after[end..];
        } else if let Some(after) = rest.strip_prefix('(') {
            if arguments.is_some() {
                return None;
            }
            let (code, after) = say_arguments(after)?;
            arguments = Some(code);
            rest = after;
        } else {
            return None;
        }
    }
    let mut suffix = Vec::new();
    if nointeract {
        suffix.push("nointeract".to_string());
    }
    if let Some(id) = id {
        suffix.push(format!("id {id}"));
    }
    suffix.extend(arguments);
    if let Some(with) = with {
        suffix.push(format!("with {with}"));
    }
    Some(SayCode {
        prefix,
        what,
        suffix: suffix.join(" "),
        id,
    })
}

/// Say attributes up to the text: `-name` / `name` words and one `@` group.
fn say_attributes(mut rest: &str) -> Option<(Vec<&str>, &str)> {
    let mut attributes = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with(['"', '\'']) {
            if attributes.last() == Some(&"@") {
                attributes.pop();
            }
            return Some((attributes, rest));
        }
        if let Some(after) = rest.strip_prefix('@') {
            if attributes.contains(&"@") {
                return None;
            }
            attributes.push("@");
            rest = after;
            continue;
        }
        let start = usize::from(rest.starts_with('-'));
        let end = rest[start..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(rest.len(), |end| start + end);
        if end == start {
            return None;
        }
        attributes.push(&rest[..end]);
        rest = &rest[end..];
    }
}

fn say_keyword<'a>(rest: &'a str, keyword: &str) -> Option<&'a str> {
    rest.strip_prefix(keyword)
        .filter(|after| !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}

/// Ren'Py's `parse_arguments` after the `(`: each argument as written (a
/// keyword's spaces around `=` dropped, the expression kept to its
/// delimiter), joined as `ArgumentInfo.get_code` joins them.
fn say_arguments(mut rest: &str) -> Option<(String, &str)> {
    let mut arguments = Vec::new();
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix(')') {
            return Some((format!("({})", arguments.join(", ")), after));
        }
        let star = if rest.starts_with("**") {
            "**"
        } else if rest.starts_with('*') {
            "*"
        } else {
            ""
        };
        rest = &rest[star.len()..];
        let mut keyword = "";
        if star.is_empty() {
            let name = rest.trim_start();
            let end = name
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(name.len());
            let after = name[end..].trim_start();
            if end > 0
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && after.starts_with('=')
                && !after.starts_with("==")
            {
                keyword = &name[..end];
                rest = &after[1..];
            }
        }
        let (expression, after) = python_span(rest.trim_start(), "),", false)?;
        arguments.push(if keyword.is_empty() {
            format!("{star}{expression}")
        } else {
            format!("{keyword}={expression}")
        });
        rest = after;
        if !rest.starts_with(')') {
            rest = rest.strip_prefix(',')?;
        }
    }
}

/// Python text up to a delimiter at bracket depth 0 (or whitespace, for a
/// `with` expression), skipping strings. None when a delimiter is required
/// and the line ends first, or the brackets do not balance.
fn python_span<'a>(
    text: &'a str,
    delimiters: &str,
    stop_at_space: bool,
) -> Option<(&'a str, &'a str)> {
    let mut depth = 0usize;
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        if depth == 0
            && (delimiters.contains(ch) || (stop_at_space && (ch.is_whitespace() || ch == '#')))
        {
            return Some((&text[..index], &text[index..]));
        }
        match ch {
            '"' | '\'' => loop {
                match chars.next()?.1 {
                    '\\' => {
                        chars.next()?;
                    }
                    c if c == ch => break,
                    _ => {}
                }
            },
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    (delimiters.is_empty() && depth == 0).then_some((text, ""))
}

/// Keep the parts of a say line's code that its speaker context lacks.
fn insert_say_code(entry: &mut StringEntry, line: &str, menu_caption: bool) {
    let Some(code) = renpy_say_code(line, menu_caption) else {
        return;
    };
    if code.what != entry.source {
        return;
    }
    insert_say_parts(entry, &code);
}

/// Metadata flag of a row that holds a triple-quoted say: its source is the
/// statement's paragraphs, separated by a blank line.
const MONOLOGUE_KEY: &str = "renpy_monologue";
/// The code of the `voice` / `nvl clear` statements that share a say's
/// translation block, in order.
const GROUP_KEY: &str = "renpy_group";

/// `voice`, `voice sustain` and `nvl clear`: the statements Ren'Py registers
/// as translatable, so they join the next say's translation block.
fn is_translatable_statement(trimmed: &str) -> bool {
    let code = code_before_comment(trimmed);
    let mut words = code.split_whitespace();
    match words.next() {
        Some("nvl") => words.next() == Some("clear") && words.next().is_none(),
        Some("voice") => say_keyword(code, "voice").is_some_and(|rest| !rest.trim().is_empty()),
        _ => false,
    }
}

/// A line's code as Ren'Py's lexer keeps it: a `#` outside a string starts
/// a comment, and the spaces before it stay.
fn code_before_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote = None;
    let mut pos = 0;
    while pos < bytes.len() {
        let byte = bytes[pos];
        match quote {
            Some(delimiter) => {
                if byte == b'\\' {
                    pos += 1;
                } else if byte == delimiter {
                    quote = None;
                }
            }
            None => match byte {
                b'"' | b'\'' | b'`' => quote = Some(byte),
                b'#' => return &line[..pos],
                _ => {}
            },
        }
        pos += 1;
    }
    line
}

/// Whether the game's Ren'Py hashes only the say statements of a
/// translation block. Ren'Py 8.5.2 does (its `create_translate` digest loop
/// skips everything but `Say`); 8.5.0 and earlier hash every grouped
/// statement too. The game's own `renpy/translation/__init__.py` decides;
/// without it, the version in `renpy/vc_version.py`.
fn renpy_digest_says_only(game_dir: &Path) -> bool {
    let Some(renpy) = game_dir.parent().map(|root| root.join("renpy")) else {
        return false;
    };
    if let Ok(source) = std::fs::read_to_string(renpy.join("translation").join("__init__.py")) {
        if let Some(start) = source.find("def create_translate") {
            let body = &source[start..];
            let digest = body.find("hexdigest()").unwrap_or(body.len());
            return body[..digest].contains("isinstance(i, renpy.ast.Say)");
        }
    }
    let Ok(version) = std::fs::read_to_string(renpy.join("vc_version.py")) else {
        return false;
    };
    version
        .lines()
        .find_map(|line| {
            let value = line.strip_prefix("version = ")?.trim();
            let value = value.strip_prefix('u').unwrap_or(value);
            let numbers = value
                .trim_matches(|c| c == '\'' || c == '"')
                .split('.')
                .take(3)
                .map(|part| part.parse::<u32>().ok())
                .collect::<Option<Vec<_>>>()?;
            Some(numbers.as_slice() >= [8, 5, 2].as_slice())
        })
        .unwrap_or(false)
}

fn insert_group(entry: &mut StringEntry, group: Option<&(usize, Vec<String>)>, indent: usize) {
    if let Some((_, codes)) = group.filter(|(at, _)| *at == indent) {
        entry.metadata.insert(
            GROUP_KEY.into(),
            serde_json::Value::Array(
                codes
                    .iter()
                    .cloned()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }
}

/// A row's grouped statements, when Add can write each one back as it is:
/// `nvl clear`, `voice sustain`, or `voice` with a string or a name (nothing
/// that runs code). `None` when one is anything else.
fn renpy_add_group(entry: &StringEntry) -> Option<Vec<&str>> {
    let Some(group) = entry.metadata.get(GROUP_KEY) else {
        return Some(Vec::new());
    };
    group
        .as_array()?
        .iter()
        .map(|code| code.as_str().filter(|code| safe_group_code(code)))
        .collect()
}

/// A grouped statement Add may write back as it is, in the shapes extraction
/// stores: no indentation, ASCII spaces only, and `nvl clear`,
/// `voice sustain`, or `voice` with a plain string or a dotted name that is
/// not a keyword. Anything else could stop the tl file from parsing.
fn safe_group_code(code: &str) -> bool {
    const KEYWORDS: [&str; 35] = [
        "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
        "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global",
        "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return",
        "try", "while", "with", "yield",
    ];
    if code.starts_with(' ') || code.chars().any(|c| c.is_whitespace() && c != ' ') {
        return false;
    }
    if code.contains(char::is_control) {
        return false;
    }
    let statement = code.trim_end_matches(' ');
    let words: Vec<&str> = statement
        .split(' ')
        .filter(|word| !word.is_empty())
        .collect();
    if matches!(words.as_slice(), ["nvl", "clear"] | ["voice", "sustain"]) {
        return true;
    }
    let Some(rest) = statement.strip_prefix("voice ") else {
        return false;
    };
    let rest = rest.trim_start_matches(' ');
    let literal = rest.starts_with(['"', '\''])
        && extract_say_literal(rest).is_some_and(|(_, end)| rest[end..].is_empty());
    // Ren'Py's lexer refuses its own keywords as a simple expression's first
    // name (`lexer.py` KEYWORDS), Python every keyword anywhere.
    const RENPY_KEYWORDS: [&str; 15] = [
        "at",
        "behind",
        "call",
        "expression",
        "hide",
        "image",
        "init",
        "jump",
        "menu",
        "onlayer",
        "python",
        "scene",
        "show",
        "transform",
        "zorder",
    ];
    let name = !rest.is_empty()
        && !rest
            .split('.')
            .next()
            .is_some_and(|first| RENPY_KEYWORDS.contains(&first))
        && rest.split('.').all(|part| {
            part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !KEYWORDS.contains(&part)
        });
    literal || name
}

/// A say statement whose text is a triple-quoted string, or an ordinary one that
/// spans lines. Ren'Py's lexer (`triple_string`, monologue mode) makes the first
/// one say per paragraph; the second is one say.
struct MonologueSay {
    /// Physical lines the statement spans, its first line included.
    lines: usize,
    /// Byte offset in the first line just past the opening delimiter.
    open_end: usize,
    delimiter: char,
    triple: bool,
    /// The first line's code with a one-character string in place of the
    /// text, for the say parsers.
    code_line: String,
    /// What follows the closing delimiter on the last line.
    rest: String,
    paragraphs: Vec<String>,
}

/// Parse the say statement starting at the first of `lines`, when its text is a
/// triple-quoted string or spans lines.
fn monologue_say<'a>(mut lines: impl Iterator<Item = &'a str>) -> Option<MonologueSay> {
    let first = lines.next()?;
    let trimmed_start = first.len() - first.trim_start().len();
    let mut left_open = None;
    let start = carry_open_literal(first, &mut left_open);
    let (open, delimiter, triple) = match (start, left_open) {
        (Some(open), Some((delimiter @ (b'"' | b'\''), false))) => (open, delimiter as char, false),
        _ => ["\"\"\"", "'''"]
            .iter()
            .filter_map(|quote| Some((first.find(quote)?, quote.as_bytes()[0] as char, true)))
            .min()?,
    };
    let prefix = &first[trimmed_start..open];
    // A raw string keeps its text unprocessed, and a quote or comment before
    // the delimiter means it is not the statement's text.
    if prefix.ends_with('r') && !prefix.ends_with(char::is_whitespace)
        || prefix.contains(['#', '`'])
    {
        return None;
    }
    // A quote before the delimiter must be a whole string speaker followed
    // only by attributes (`"Ana" happy """...`); any other quote means the
    // delimiter sits inside another string.
    if prefix.contains(['"', '\'']) {
        let (_, end) = extract_say_literal(prefix)?;
        if !prefix[end..]
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '@' | ' '))
        {
            return None;
        }
    }
    let quote = delimiter.to_string().repeat(if triple { 3 } else { 1 });
    let open_end = open + quote.len();

    // Find the closing delimiter, skipping escapes, across lines.
    let mut body = String::new();
    let mut rest = None;
    let mut line_count = 0;
    let mut segment = &first[open_end..];
    loop {
        line_count += 1;
        let bytes = segment.as_bytes();
        let mut pos = 0;
        while pos < bytes.len() {
            if bytes[pos] == b'\\' {
                pos += 2;
            } else if bytes[pos..].starts_with(quote.as_bytes()) {
                body.push_str(&segment[..pos]);
                rest = Some(segment[pos + quote.len()..].to_string());
                break;
            } else {
                pos += 1;
            }
        }
        if rest.is_some() {
            break;
        }
        body.push_str(segment);
        body.push('\n');
        segment = lines.next()?;
    }
    let rest = rest?;
    let code_line = format!("{prefix}\"x\"{rest}");
    if !triple {
        let text = collapse_spaces(&body);
        if text.trim().is_empty() {
            return None;
        }
        return Some(MonologueSay {
            lines: line_count,
            open_end,
            delimiter,
            triple,
            code_line,
            rest,
            paragraphs: vec![text],
        });
    }

    // Ren'Py: drop spaces around newlines, split on blank lines, strip each
    // paragraph and collapse its runs of spaces and newlines.
    let body = body
        .split('\n')
        .map(|part| part.trim_matches(' '))
        .collect::<Vec<_>>()
        .join("\n");
    let mut paragraphs = Vec::new();
    for paragraph in body.split("\n\n") {
        let paragraph = paragraph.trim();
        if paragraph.is_empty() {
            continue;
        }
        // `{clear}` becomes `nvl clear`, which is not a say.
        if paragraph == "{clear}" {
            return None;
        }
        paragraphs.push(collapse_spaces(paragraph));
    }
    if paragraphs.is_empty() {
        return None;
    }
    Some(MonologueSay {
        lines: line_count,
        open_end,
        delimiter,
        triple,
        code_line,
        rest,
        paragraphs,
    })
}

/// Each run of spaces and line breaks as one space, as Ren'Py's lexer reads them.
fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let ch = if ch == '\n' { ' ' } else { ch };
        if ch != ' ' || !out.ends_with(' ') {
            out.push(ch);
        }
    }
    out
}

/// Split a monologue translation into its blank-line paragraphs, each on one
/// line as Ren'Py reads them.
fn monologue_paragraphs(translation: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in translation.lines().map(str::trim) {
        if line.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join(" "));
                current.clear();
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join(" "));
    }
    paragraphs
}

type LineSources = std::collections::HashSet<(usize, String)>;

/// The current extraction's rows by line: every row, and the monologue rows.
fn current_rows(rows: Vec<StringEntry>, filename: &str) -> (LineSources, LineSources) {
    let mut sources = LineSources::new();
    let mut monologues = LineSources::new();
    for entry in rows {
        let Some(line) = entry_line_number(&entry.id, filename) else {
            continue;
        };
        if is_monologue(&entry) {
            monologues.insert((line, entry.source.clone()));
        }
        sources.insert((line, entry.source));
    }
    (sources, monologues)
}

/// Replacement lines for the monologue statement at `line_num` (1-based),
/// or None when it no longer reads as `source` or the translation has no
/// text: an empty statement would leave its block without a body.
fn monologue_rewrite(
    lines: &[&str],
    line_num: usize,
    source: &str,
    translation: &str,
) -> Option<Vec<String>> {
    let start = line_num.checked_sub(1)?;
    let first = *lines.get(start)?;
    let monologue = monologue_say(lines[start..].iter().copied())
        .filter(|monologue| monologue.paragraphs.join("\n\n") == source)?;
    if monologue_paragraphs(translation).is_empty() {
        return None;
    }
    // Blank lines after the statement hold nothing, so a translation with
    // more paragraphs may use them (a revision after a shorter one does).
    let room = monologue.lines
        + lines[start + monologue.lines..]
            .iter()
            .take_while(|line| line.trim().is_empty())
            .count();
    Some(replace_monologue(first, &monologue, room, translation))
}

fn is_monologue(entry: &StringEntry) -> bool {
    entry
        .metadata
        .get(MONOLOGUE_KEY)
        .and_then(|value| value.as_bool())
        == Some(true)
}

/// The source paragraphs of a row: one for an ordinary say.
fn renpy_add_paragraphs(entry: &StringEntry) -> Vec<&str> {
    if is_monologue(entry) {
        entry.source.split("\n\n").collect()
    } else {
        vec![entry.source.as_str()]
    }
}

/// Replacement lines for a monologue statement, at least as many as it had
/// and at most `room` (its lines plus the blank lines after it), so every
/// later row keeps its line number. Extra translated paragraphs join the
/// last one that fits.
fn replace_monologue(
    first: &str,
    monologue: &MonologueSay,
    room: usize,
    translation: &str,
) -> Vec<String> {
    let indent = &first[..first.len() - first.trim_start().len()];
    if !monologue.triple {
        // The text stays on two lines, so extraction still reads this kind of row.
        let mut escaped = escape_script_literal(translation, false);
        if monologue.delimiter == '\'' {
            escaped = escape_single_quotes(&escaped);
        }
        let (head, last_word) = escaped.rsplit_once(' ').unwrap_or((escaped.as_str(), ""));
        let (delimiter, rest) = (monologue.delimiter, &monologue.rest);
        let mut out = vec![
            format!("{}{head}", &first[..monologue.open_end]),
            format!("{indent}{last_word}{delimiter}{rest}"),
        ];
        out.resize(monologue.lines, String::new());
        return out;
    }
    let mut paragraphs = monologue_paragraphs(translation);
    let fit = room.div_ceil(2).max(1);
    if paragraphs.len() > fit {
        let tail = paragraphs.split_off(fit - 1).join(" ");
        paragraphs.push(tail);
    }
    let delimiter = monologue.delimiter.to_string().repeat(3);
    let count = paragraphs.len();
    let mut out = Vec::with_capacity(monologue.lines);
    for (index, paragraph) in paragraphs.iter().enumerate() {
        let mut escaped = escape_script_literal(paragraph, true);
        if monologue.delimiter == '\'' {
            escaped = escape_single_quotes(&escaped);
        }
        if index == 0 {
            out.push(format!("{}{escaped}", &first[..monologue.open_end]));
        } else {
            out.push(String::new());
            out.push(format!("{indent}{escaped}"));
        }
        if index + 1 == count {
            let last = out.last_mut().unwrap();
            last.push_str(&delimiter);
            last.push_str(&monologue.rest);
        }
    }
    let lines = out.len().max(monologue.lines);
    out.resize(lines, String::new());
    out
}

fn insert_say_parts(entry: &mut StringEntry, code: &SayCode<'_>) {
    if code.prefix != entry.context.as_deref().unwrap_or("") {
        entry
            .metadata
            .insert(SAY_PREFIX_KEY.into(), code.prefix.clone().into());
    }
    if !code.suffix.is_empty() {
        entry
            .metadata
            .insert(SAY_SUFFIX_KEY.into(), code.suffix.clone().into());
    }
    if let Some(id) = code.id {
        entry.metadata.insert(SAY_ID_KEY.into(), id.into());
    }
}

fn is_renpy_keyword(word: &str) -> bool {
    matches!(
        word,
        "screen"
            | "style"
            | "transform"
            | "define"
            | "default"
            | "init"
            | "label"
            | "image"
            | "python"
            | "if"
            | "elif"
            | "else"
            | "while"
            | "for"
            | "return"
            | "jump"
            | "call"
            | "pass"
            | "menu"
            | "scene"
            | "show"
            | "hide"
            | "with"
            | "play"
            | "stop"
            | "pause"
            | "use"
            | "has"
            | "at"
            | "frame"
            | "vbox"
            | "hbox"
            | "grid"
            | "text"
            | "textbutton"
            | "add"
            | "window"
            | "null"
            | "timer"
            | "input"
            | "key"
            | "on"
            | "action"
            | "bar"
            | "viewport"
            | "imagemap"
            | "hotspot"
            | "hotbar"
            | "button"
            | "fixed"
            | "side"
            | "drag"
            | "draggroup"
            | "translate"
            | "class"
            | "import"
            | "from"
            | "as"
            | "in"
            | "not"
            | "and"
            | "or"
            | "id"
            | "layout"
            | "xalign"
            | "yalign"
            | "xpos"
            | "ypos"
            | "xsize"
            | "ysize"
            | "xoffset"
            | "yoffset"
            | "xanchor"
            | "yanchor"
            | "pos"
            | "anchor"
            | "align"
            | "area"
            | "size"
            | "xysize"
            | "idle"
            | "hover"
            | "insensitive"
            | "selected_idle"
            | "selected_hover"
            | "ground"
            | "background"
            | "foreground"
            | "child"
            | "font"
            | "color"
            | "outlines"
            | "kerning"
            | "spacing"
            | "first_indent"
            | "rest_indent"
            | "prefix"
            | "suffix"
            | "alt"
            | "tooltip"
            | "focus"
            | "selected"
            | "sensitive"
            | "keysym"
            | "alternate"
            | "hovered"
            | "unhovered"
            | "clicked"
            | "released"
            | "activate_sound"
            | "hover_sound"
    )
}

/// Decoded text as a Ren'Py string literal, the way Ren'Py's own `translate`
/// command writes it (`renpy.translation.quote_unicode`).
fn renpy_quote_unicode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape unescaped double quotes inside a translation string.
/// Turns `"word"` into `\"word\"` but leaves already-escaped `\"` alone.
fn escape_inner_quotes(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 8);
    let mut prev_was_backslash = false;
    for ch in s.chars() {
        if ch == '"' {
            if prev_was_backslash {
                // Already escaped, just push the quote
                result.push('"');
            } else {
                result.push('\\');
                result.push('"');
            }
            prev_was_backslash = false;
        } else {
            // `\\` is a complete escape: the quote after it is a bare one.
            prev_was_backslash = ch == '\\' && !prev_was_backslash;
            result.push(ch);
        }
    }
    result
}

/// Reconstruct Ren'Py's canonical say literal from the script literal that
/// extraction retains (including escapes). Decode before encoding so an
/// existing `\"`, `\\`, or `\n` is not escaped a second time.
fn canonical_say_string(source: &str) -> String {
    let text = decode_say_literal(source);

    // Ren'Py's encode_say_string: quote the decoded text, escaping backslashes,
    // newlines, quotes, and spaces after another space.
    let mut encoded = String::with_capacity(text.len() + 2);
    encoded.push('"');
    let mut previous = None;
    for ch in text.chars() {
        match ch {
            '\\' => encoded.push_str("\\\\"),
            '\n' => encoded.push_str("\\n"),
            '"' => encoded.push_str("\\\""),
            ' ' if previous == Some(' ') => encoded.push_str("\\ "),
            _ => encoded.push(ch),
        }
        previous = Some(ch);
    }
    encoded.push('"');
    encoded
}

/// The text Ren'Py's lexer reads from a script literal as extraction keeps
/// it (escapes included): spaces and newlines collapsed, then escapes decoded.
fn decode_say_literal(source: &str) -> String {
    // Ren'Py's lexer collapses literal spaces/newlines before decoding escapes.
    let literal = collapse_spaces(source);

    let mut text = String::with_capacity(literal.len());
    let mut chars = literal.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            text.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => text.push('\n'),
            Some(ch @ ('{' | '[' | '%')) => {
                text.push(ch);
                text.push(ch);
            }
            Some('u') => {
                let mut digits = String::new();
                while digits.len() < 4 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
                    digits.push(chars.next().unwrap());
                }
                if let Some(ch) = u32::from_str_radix(&digits, 16)
                    .ok()
                    .and_then(char::from_u32)
                {
                    text.push(ch);
                } else {
                    text.push_str("\\u");
                    text.push_str(&digits);
                }
            }
            Some(ch) => text.push(ch),
            None => text.push('\\'),
        }
    }

    text
}

fn renpy_translation_id(label: &str, code: &str) -> String {
    use md5::{Digest, Md5};

    // Ren'Py hashes canonical statement code followed by CRLF, not text alone.
    let mut hasher = Md5::new();
    hasher.update(code.as_bytes());
    hasher.update(b"\r\n");
    let digest = hasher.finalize();
    let hash: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{label}_{hash}")
}

// Real corpus (D:/juegos/renpy): 5,382 TL files, 1,655,580 dialogue blocks,
// 94 game/language scopes. All 132,577 repeated-base suffixes are unpadded
// _N, starting at 1. Game/language + lexical TL path + block encounter order
// gives the best full-ID agreement: 1,646,822/1,655,580 (99.4710%), versus
// per TL file 99.4520%, per source file/line 99.3994%, reverse paths 99.3604%,
// and starting at _0 91.5802%. Per-label scope within a game is equivalent:
// the label is already part of the base. Lexical source paths + encounter
// order agree at 99.4708%; sorting historical source-line comments drops to
// 99.4195% (2,948 backwards line transitions in appended/updated TL files).
// Base hashes agree at 99.7086%; the corpus gate requires full IDs >= 99.4%.
// Fresh Add input is traversed by source path, then script line. Allocate
// across all files, including untranslated occurrences, for each injection.
fn renpy_numbered_translation_id(
    base_id: String,
    allocated: &mut HashMap<String, usize>,
) -> String {
    // Each allocated ID is reserved; values also cache the next suffix for a
    // base. Checking candidates handles collisions with already suffixed IDs.
    let mut suffix = allocated.get(&base_id).copied().unwrap_or(0);
    loop {
        let id = if suffix == 0 {
            base_id.clone()
        } else {
            format!("{base_id}_{suffix}")
        };
        suffix += 1;
        if let std::collections::hash_map::Entry::Vacant(slot) = allocated.entry(id.clone()) {
            slot.insert(1);
            allocated.insert(base_id, suffix);
            return id;
        }
    }
}

/// The code before and after a dialogue row's text: stored say parts when
/// extraction found any, else the speaker context alone.
fn renpy_add_say_parts(entry: &StringEntry) -> (&str, &str) {
    let part = |key| {
        entry
            .metadata
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|part| !part.contains(char::is_control))
    };
    (
        part(SAY_PREFIX_KEY)
            .or(entry.context.as_deref())
            .unwrap_or(""),
        part(SAY_SUFFIX_KEY).unwrap_or(""),
    )
}

/// The label that names a row's translation block, as the extractor stores
/// it, when Ren'Py can read the block header back: the `translate` id is read
/// with `\w+` (`lexer.py` `hash`), so every character must be a letter, a
/// digit or `_`. A row whose label is anything else gets no block (Ren'Py's
/// own generator writes `ナオ・ミ_…`, which stops the whole file from
/// parsing); its say is still translated through the strings table.
fn renpy_add_label(entry: &StringEntry) -> Option<&str> {
    entry
        .metadata
        .get("label")
        .and_then(|v| v.as_str())
        .filter(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|c| (c.is_alphanumeric() && c <= '\u{fffd}') || c == '_')
        })
}

/// The say prefix and suffix Add writes around a row's translation: the
/// stored ones, or the speaker as the prefix. None when a stored part is not
/// a string or any part holds a control character.
fn renpy_add_stored_say_parts(entry: &StringEntry) -> Option<(&str, &str)> {
    let stored = |key| match entry.metadata.get(key) {
        None => Some(None),
        Some(value) => value.as_str().map(Some),
    };
    let prefix = stored(SAY_PREFIX_KEY)?
        .or(entry.context.as_deref())
        .unwrap_or("");
    let suffix = stored(SAY_SUFFIX_KEY)?.unwrap_or("");
    (!prefix.contains(char::is_control) && !suffix.contains(char::is_control))
        .then_some((prefix, suffix))
}

/// Whether a say prefix and suffix are plain forms with no call, operator or
/// statement in them: a who (a dotted name or a quoted literal) with
/// attribute words, and `nointeract`, `id <name>` or `with <name>`, read back
/// the same way by the extractor's own say parser. A dotted who or `with`
/// name is still looked up and called the way Ren'Py calls a character or a
/// transition.
fn plain_say_parts(prefix: &str, suffix: &str) -> bool {
    // Ren'Py matches statements before it tries a say, so a who such as
    // `jump expression` or `voice` would make the line another statement;
    // the extractor never stores one. `l.name` refuses its keywords as an id.
    const STATEMENTS: [&str; 12] = [
        "voice",
        "nvl",
        "queue",
        "camera",
        "expression",
        "layeredimage",
        "rpy",
        "onlayer",
        "behind",
        "zorder",
        "testcase",
        "$",
    ];
    const NAME_KEYWORDS: [&str; 22] = [
        "$",
        "as",
        "at",
        "behind",
        "call",
        "expression",
        "hide",
        "if",
        "in",
        "image",
        "init",
        "jump",
        "menu",
        "onlayer",
        "python",
        "return",
        "scene",
        "show",
        "with",
        "while",
        "zorder",
        "transform",
    ];
    let who = prefix.split([' ', '.']).next().unwrap_or("");
    if !prefix.starts_with(['"', '\'']) && (is_renpy_keyword(who) || STATEMENTS.contains(&who)) {
        return false;
    }
    suffix
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == ' ')
        && renpy_say_code(&renpy_add_say_line(prefix, "\"x\"", suffix), false).is_some_and(|code| {
            code.prefix == prefix
                && code.what == "x"
                && code.suffix == suffix
                && code.id.is_none_or(|id| {
                    !NAME_KEYWORDS.contains(&id) && !matches!(id, "strings" | "style")
                })
        })
}

/// Whether a say prefix and suffix are exactly the ones on the game's own
/// script line the row comes from (`<file>#<line>` in a loose `.rpy` under
/// the game folder). Ren'Py evaluates the who, the arguments and the `with`
/// expression, so code there may only be code the game already runs; a row
/// from a project database with any other code gets no block, and the
/// strings table still translates its text.
fn say_parts_in_script(
    entry: &StringEntry,
    prefix: &str,
    suffix: &str,
    game_dir: &Path,
    scripts: &mut std::collections::HashMap<PathBuf, Option<Vec<String>>>,
) -> bool {
    let path = &entry.file_path;
    // `starts_with` compares components, so `<game>/../x.rpy` would pass.
    if !path.starts_with(game_dir)
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
        || path.extension().is_none_or(|ext| ext != "rpy")
    {
        return false;
    }
    let Some(index) = renpy_add_line_number(entry).checked_sub(1) else {
        return false;
    };
    let lines = scripts.entry(path.clone()).or_insert_with(|| {
        std::fs::read_to_string(path)
            .ok()
            .map(|text| split_bom(&text).1.lines().map(str::to_string).collect())
    });
    let Some(lines) = lines.as_ref().filter(|lines| index < lines.len()) else {
        return false;
    };
    // A monologue's parts were read from its code with the triple-quoted
    // text replaced, as extraction does.
    let monologue;
    let line = if entry.metadata.contains_key(MONOLOGUE_KEY) {
        let Some(say) = monologue_say(lines[index..].iter().map(String::as_str)) else {
            return false;
        };
        monologue = say.code_line;
        monologue.as_str()
    } else {
        lines[index].as_str()
    };
    [false, true].into_iter().any(|caption| {
        renpy_say_code(line, caption)
            .is_some_and(|code| code.prefix == prefix && code.suffix == suffix)
    })
}

/// The `tl/<lang>` file a row's translation block goes in: its script's file
/// name. A row from a `.rpy` inside an archive keeps the archive as its
/// file_path and the script's name in its id (`story.rpy#12`); Ren'Py loads
/// blocks only from script files, and archives only at the top of the game
/// folder, so a block written to `tl/<lang>/scripts.rpa` never loads. The
/// name must be one plain path component (`D:x.rpy` would leave `tl/<lang>`
/// on Windows) with no control character (a line break would end the comment
/// that names the source line).
fn renpy_add_tl_file_name(entry: &StringEntry) -> Option<String> {
    let name = entry.file_path.file_name()?.to_string_lossy();
    let name = if entry.file_path.extension().is_some_and(|ext| ext == "rpa") {
        let script = entry.id.rsplit_once('#')?.0;
        script.ends_with(".rpy").then(|| script.to_string())?
    } else {
        name.into_owned()
    };
    let mut parts = Path::new(&name).components();
    (matches!(parts.next(), Some(Component::Normal(_)))
        && parts.next().is_none()
        && !name.contains(char::is_control))
    .then_some(name)
}

/// A say's own `id`, which names its block instead of the label and digest.
/// `python`, `strings` and `style` would turn `translate <lang> <id>:` into
/// another statement.
fn renpy_add_say_id(entry: &StringEntry) -> Option<&str> {
    entry
        .metadata
        .get(SAY_ID_KEY)
        .and_then(|v| v.as_str())
        .filter(|id| {
            !id.is_empty()
                && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !matches!(*id, "python" | "strings" | "style")
        })
}

fn renpy_add_say_line(prefix: &str, quoted: &str, suffix: &str) -> String {
    [prefix, quoted, suffix]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn renpy_add_line_number(entry: &StringEntry) -> usize {
    entry
        .id
        .rsplit('#')
        .next()
        .and_then(line_place)
        .map_or(0, |(line, _)| line)
}

/// Check if a string looks like a file path/reference (not translatable text)
fn is_file_reference(text: &str) -> bool {
    let t = text.trim();
    // File extensions
    if t.ends_with(".png")
        || t.ends_with(".jpg")
        || t.ends_with(".jpeg")
        || t.ends_with(".webp")
        || t.ends_with(".gif")
        || t.ends_with(".svg")
        || t.ends_with(".bmp")
        || t.ends_with(".mp3")
        || t.ends_with(".ogg")
        || t.ends_with(".wav")
        || t.ends_with(".flac")
        || t.ends_with(".mp4")
        || t.ends_with(".webm")
        || t.ends_with(".avi")
        || t.ends_with(".ogv")
        || t.ends_with(".ttf")
        || t.ends_with(".otf")
        || t.ends_with(".woff")
        || t.ends_with(".rpy")
        || t.ends_with(".rpyc")
        || t.ends_with(".rpa")
        || t.ends_with(".json")
        || t.ends_with(".txt")
        || t.ends_with(".xml")
        || t.ends_with(".csv")
    {
        return true;
    }
    // Text tags (especially closing tags) and string escapes are not path
    // separators. Check only what remains, without changing the extracted text.
    if t.contains(['/', '\\']) {
        let mut path = String::with_capacity(t.len());
        let mut rest = t;
        while !rest.is_empty() {
            if rest.starts_with('{') && !rest.starts_with("{{") {
                if let Some(end) = rest.find('}') {
                    rest = &rest[end + 1..];
                    continue;
                }
            }
            if rest.starts_with('\\') {
                let mut chars = rest.chars();
                chars.next();
                if chars
                    .next()
                    .is_some_and(|ch| matches!(ch, '"' | '\'' | '\\' | 'n' | 'r' | 't' | ' '))
                {
                    rest = chars.as_str();
                    continue;
                }
            }
            let ch = rest.chars().next().unwrap();
            path.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
        // A slash in prose (yes/no, interpolation, percentages) is not enough.
        // Extensionless resource paths still have a root or resource directory.
        let slash_path = path.contains('/')
            && (path.starts_with('/')
                || path.starts_with("./")
                || path.starts_with("../")
                || ["gui/", "images/", "audio/", "video/", "fonts/", "scripts/"]
                    .iter()
                    .any(|prefix| path.starts_with(prefix))
                || path.split('/').any(|segment| {
                    segment.rsplit_once('.').is_some_and(|(stem, extension)| {
                        !stem.is_empty()
                            && !extension.is_empty()
                            && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
                    })
                }));
        if !path.contains(char::is_whitespace)
            && !path.contains(['{', '}', '[', ']', '%'])
            && (path.contains('\\') || slash_path)
        {
            return true;
        }
    }
    // Color hex codes
    if t.starts_with('#') && t.len() <= 9 && t[1..].chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    false
}

fn extract_menu_choice(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    // Ren'Py reads the choice text in either quote.
    if !trimmed.starts_with(['"', '\'']) {
        return None;
    }
    // Only choice headers: bare captions are handled at the menu's child level.
    let (text, end) = extract_say_literal(trimmed)?;
    if text.is_empty() {
        return None;
    }
    let after = trimmed[end..].trim();
    // Conditions and arguments are opaque expressions, but their delimiters
    // must balance and the header must end at a top-level colon (plus comment).
    let clause = after
        .strip_prefix("if")
        .filter(|rest| rest.starts_with(char::is_whitespace) && !rest.trim().is_empty());
    if !after.starts_with(':') && !after.starts_with('(') && clause.is_none() {
        return None;
    }
    let mut brackets = Vec::new();
    let mut in_arguments = after.starts_with('(');
    let mut quote = None;
    let mut escaped = false;
    for (pos, ch) in after.char_indices() {
        if let Some(delimiter) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == delimiter {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' => brackets.push(')'),
            '[' => brackets.push(']'),
            '{' => brackets.push('}'),
            ')' | ']' | '}' => {
                if brackets.pop() != Some(ch) {
                    return None;
                }
                // After an argument list only a condition or the final colon
                // can follow; do not accept arbitrary statement suffixes.
                if in_arguments && brackets.is_empty() {
                    in_arguments = false;
                    let tail = after[pos + 1..].trim_start();
                    if !tail.starts_with(':')
                        && !tail.strip_prefix("if").is_some_and(|rest| {
                            rest.starts_with(char::is_whitespace)
                                && !rest.trim_start().starts_with(':')
                                && !rest.trim().is_empty()
                        })
                    {
                        return None;
                    }
                }
            }
            ':' if brackets.is_empty() => {
                if clause.is_some_and(|rest| rest.trim_start().starts_with(':')) {
                    return None;
                }
                let tail = after[pos + 1..].trim();
                return (tail.is_empty() || tail.starts_with('#')).then_some(text);
            }
            '#' => return None,
            _ => {}
        }
    }
    None
}

fn extract_define_string(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if !trimmed.starts_with("define ") {
        return None;
    }
    // Skip _() calls — handled separately
    if trimmed.contains("_(") {
        return None;
    }
    // Skip Character() definitions — handled separately
    if trimmed.contains("Character(") {
        return None;
    }
    // Skip non-translatable define patterns
    let before_eq = &trimmed[7..trimmed.find('=')?];
    let var_name = before_eq.trim();
    if var_name.starts_with("config.")
        || var_name.starts_with("build.")
        || var_name.starts_with("bubble.")
        || is_gui_non_translatable(var_name)
    {
        return None;
    }
    let eq_pos = trimmed.find('=')?;
    let after_eq = trimmed[eq_pos + 1..].trim();
    let (text, _) = extract_quoted_string(after_eq)?;
    if !text.is_empty() && !is_file_reference(text) {
        // Skip pure numeric/version strings
        if text.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return None;
        }
        Some(text)
    } else {
        None
    }
}

/// The texts of `_("text")`, `__("text")` and their single-quoted forms in a line,
/// in order, but not of `_p("text")`.
fn underscore_calls(line: &str) -> Vec<&str> {
    let mut texts = Vec::new();
    let mut rest = line;
    while let Some(start) = ["_(\"", "_('"]
        .iter()
        .filter_map(|call| rest.find(call))
        .min()
    {
        let literal = &rest[start + 2..];
        let Some((text, end)) = extract_say_literal(literal) else {
            break;
        };
        if !text.is_empty() {
            texts.push(text);
        }
        rest = &literal[end..];
    }
    texts
}

/// A line without the texts of its `_()` calls.
fn code_around_calls(line: &str) -> Vec<&str> {
    let mut code = Vec::new();
    let mut rest = line;
    for text in underscore_calls(line) {
        let start = text.as_ptr() as usize - rest.as_ptr() as usize;
        code.push(&rest[..start]);
        rest = &rest[start + text.len()..];
    }
    code.push(rest);
    code
}

/// Extract _p("""multi-line text""") — Ren'Py multi-paragraph translatable text
fn extract_p_call(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let start = trimmed.find("_p(\"\"\"")?;
    let inner = &trimmed[start + 6..]; // after `_p("""`
    let end = inner.find("\"\"\")")?;
    let text = &inner[..end];
    if !text.trim().is_empty() {
        Some(text)
    } else {
        None
    }
}

/// Whether the call that starts in the first line has `dynamic=True` in any of its lines.
fn is_dynamic_character(lines: &[&str]) -> bool {
    let mut open = 0isize;
    for line in lines {
        if line.replace(' ', "").contains("dynamic=True") {
            return true;
        }
        open += line.matches('(').count() as isize - line.matches(')').count() as isize;
        if open <= 0 {
            return false;
        }
    }
    false
}

/// Extract character name from Character("Name", ...) definitions
fn extract_character_name(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let (before, after) = trimmed.split_once("Character(")?;
    // The name of a dynamic character is a Python expression.
    if before.ends_with("Dynamic") || after.replace(' ', "").contains("dynamic=True") {
        return None;
    }
    // Not Character(None, ...) nor Character(_("..."), ...), which the _() extractor reads.
    let (name, _) = extract_say_literal(after)?;
    // Skip empty names and pure variable references like "[name]"
    if name.is_empty() || (name.starts_with('[') && name.ends_with(']') && !name.contains(' ')) {
        return None;
    }
    let is_word = |text: &str| text.chars().all(|c| c.is_alphanumeric() || c == '_');
    // An identifier, and not a name to show: `getCharacter("gil")`, `ShopCharacter("hal")`,
    // or `"player_name"`.
    let class = before
        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or_default();
    let is_class = class.starts_with(char::is_uppercase);
    if (!class.is_empty() && (!is_class || name.starts_with(char::is_lowercase)))
        || (name.contains('_') && is_word(name))
    {
        return None;
    }
    // A declaration, or an assignment in Python.
    let declared = ["define ", "default ", "$ "]
        .iter()
        .any(|word| before.starts_with(word));
    let assigned = before
        .split_once('=')
        .is_some_and(|(target, _)| target.trim().split('.').all(is_word));
    (declared || assigned).then_some(name)
}

/// Extract text from renpy.notify("text") or renpy.input("text") calls
fn extract_renpy_call<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let trimmed = line.trim();
    let start = trimmed.find(prefix)?;
    let after = &trimmed[start + prefix.len()..];
    // The argument might start with _(" for translated calls — skip those (handled by _() extractor)
    let after_trimmed = after.trim();
    if after_trimmed.starts_with("_(") {
        return None;
    }
    let (text, _) = extract_say_literal(after_trimmed)?;
    if !text.is_empty() && !is_file_reference(text) {
        Some(text)
    } else {
        None
    }
}

/// Extract translatable text from screen UI elements:
/// text "string", textbutton "string", tooltip "string", and `show text "string"`
fn extract_screen_text(line: &str) -> Option<&str> {
    let trimmed = line.trim();

    // Match: text "string", textbutton "string", tooltip "string", tooltip ("string")
    let prefixes = &["text ", "textbutton ", "tooltip ", "show text "];

    for &prefix in prefixes {
        if !trimmed.starts_with(prefix) {
            continue;
        }
        let rest = trimmed[prefix.len()..].trim();

        // Skip if already uses _() — handled by underscore call extractor
        if rest.starts_with("_(") || rest.starts_with("__(") {
            return None;
        }
        // Handle tooltip ("string") with parens. A variable reference has no quote.
        let rest = rest.strip_prefix('(').unwrap_or(rest);
        let (text, _) = extract_say_literal(rest)?;
        if text.is_empty() || is_file_reference(text) {
            return None;
        }
        // Skip very short non-word strings that are likely identifiers
        // e.g., text "window" as a style reference
        if text.len() <= 2 && !text.contains(|c: char| c.is_whitespace()) {
            return None;
        }
        return Some(text);
    }
    None
}

/// A script line, and which of its texts a row is: `12` or, from the second one,
/// `12.2`.
type LinePlace = (usize, usize);

fn line_place(place: &str) -> Option<LinePlace> {
    let (line, text) = place.split_once('.').unwrap_or((place, "1"));
    let text = text.parse().ok().filter(|text| *text > 0)?;
    Some((line.parse().ok()?, text))
}

/// Every place of a line.
fn line_places(line: usize) -> std::ops::RangeInclusive<LinePlace> {
    (line, 0)..=(line, usize::MAX)
}

/// The file name and the place that a row id ends in.
fn split_place(id: &str) -> Option<(&str, &str)> {
    let (prefix, place) = id.rsplit_once('#')?;
    Some((prefix.rsplit('#').next().unwrap_or(prefix), place))
}

fn entry_place(id: &str, filename: &str) -> Option<LinePlace> {
    let (id_filename, place) = split_place(id)?;
    (id_filename == filename)
        .then(|| line_place(place))
        .flatten()
}

fn entry_line_number(id: &str, filename: &str) -> Option<usize> {
    entry_place(id, filename).map(|(line, _)| line)
}

/// Return the exact literal slice selected by the source extractor for a line.
/// The full-file extraction pass remains authoritative for stateful exclusions
/// such as Python and multi-line define blocks; this locates only the literal
/// that pass selected, so a duplicate action string later on the line is safe.
fn extracted_literal_on_line<'a>(line: &'a str, expected: &str) -> Option<&'a str> {
    extracted_literal_and_kind(line, 1, expected).map(|(literal, _)| literal)
}

/// The literal [`extracted_literal_on_line`] selects, and whether it is
/// script text read by Ren'Py's lexer (say, `centered`, menu choice) rather
/// than a Python expression (`_()`, screen text, `define`, calls). A bare
/// string on a continuation line of multi-line `default` / `$` data is Python
/// too, but only the say matcher selects it, so it is written as script text:
/// Python reads that the same way (a raw tab is a tab), except that a typed CR
/// is dropped. `text` counts the `_()` texts of the line from one.
fn extracted_literal_and_kind<'a>(
    line: &'a str,
    text: usize,
    expected: &str,
) -> Option<(&'a str, bool)> {
    let trimmed = line.trim();
    let matches_expected = |candidate: Option<&'a str>| candidate.filter(|text| *text == expected);

    let marked = underscore_calls(trimmed).get(text - 1).copied();
    if text > 1 {
        return matches_expected(marked).map(|literal| (literal, false));
    }
    let python = matches_expected(marked)
        .or_else(|| matches_expected(extract_p_call(trimmed)))
        .or_else(|| matches_expected(extract_character_name(trimmed)))
        .or_else(|| matches_expected(extract_renpy_call(trimmed, "renpy.notify(")))
        .or_else(|| matches_expected(extract_renpy_call(trimmed, "renpy.input(")))
        .or_else(|| matches_expected(extract_define_string(trimmed)))
        .or_else(|| matches_expected(extract_screen_text(trimmed)));
    if let Some(literal) = python {
        return Some((literal, false));
    }
    matches_expected(
        trimmed
            .strip_prefix("centered ")
            .and_then(|rest| extract_quoted_string(rest.trim()).map(|(text, _)| text)),
    )
    .or_else(|| matches_expected(extract_menu_choice(trimmed)))
    .or_else(|| matches_expected(extract_say_statement(trimmed).map(|(_, text)| text)))
    .map(|literal| (literal, true))
}

/// A translation as script text: a say, `centered`, menu choice or monologue
/// literal. Ren'Py's script lexer reads `\n` as a line break but `\t` and
/// `\r` as the letters `t` and `r`, and shows a raw newline as a space. So a
/// typed newline becomes `\n`, a tab stays as typed and a CR is dropped (the
/// lexer skipped it). Quotes and backslashes are handled as in
/// [`escape_renpy_literal`], so a final or escaped backslash cannot end the
/// literal early, and a backslash typed before a dropped CR stays a backslash.
fn escape_script_literal(s: &str, triple_quoted: bool) -> String {
    s.replace("\r\n", "\n")
        .split('\t')
        .map(|part| {
            part.split('\r')
                .map(|piece| escape_renpy_literal(piece, triple_quoted))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\t")
}

/// Translations use the same raw escape spelling as extracted source literals.
/// Preserve escape pairs; only encode controls and protect the actual delimiter.
fn escape_renpy_literal(s: &str, triple_quoted: bool) -> String {
    let mut escaped = String::with_capacity(s.len() + 8);
    let mut chars = s.chars().peekable();
    let mut quote_run = 0;
    while let Some(ch) = chars.next() {
        if ch != '"' {
            quote_run = 0;
        }
        match ch {
            '\\' => {
                escaped.push('\\');
                if let Some(next) = chars.next_if(|next| !matches!(*next, '\n' | '\r' | '\t')) {
                    escaped.push(next);
                } else {
                    // An odd final slash must not escape the closing quote.
                    // Before a real control, pair it before encoding the control.
                    escaped.push('\\');
                }
            }
            '"' => {
                // _p("""...""") admits isolated quotes, but a run of three or
                // a final quote could terminate or overlap the closing delimiter.
                if !triple_quoted || quote_run == 2 || chars.peek().is_none() {
                    escaped.push('\\');
                    quote_run = 0;
                } else {
                    quote_run += 1;
                }
                escaped.push('"');
            }
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn replace_extracted_literal(
    line: &str,
    text: usize,
    source: &str,
    translation: &str,
) -> Option<String> {
    let (literal, script_text) = extracted_literal_and_kind(line, text, source)?;

    let start = literal.as_ptr() as usize - line.as_ptr() as usize;
    let end = start.checked_add(literal.len())?;
    let mut replaced = line.to_string();
    let triple_quoted = line[..start].ends_with("\"\"\"");
    let mut escaped = if script_text {
        escape_script_literal(translation, triple_quoted)
    } else {
        escape_renpy_literal(translation, triple_quoted)
    };
    if line[..start].ends_with('\'') {
        escaped = escape_single_quotes(&escaped);
    }
    replaced.replace_range(start..end, &escaped);
    Some(replaced)
}

/// Escape each `'` that would end a single-quoted literal; an already
/// escaped one stays as it is.
fn escape_single_quotes(escaped: &str) -> String {
    let mut out = String::with_capacity(escaped.len() + 4);
    let mut backslashes = 0;
    for ch in escaped.chars() {
        if ch == '\'' && backslashes % 2 == 0 {
            out.push('\\');
        }
        backslashes = if ch == '\\' { backslashes + 1 } else { 0 };
        out.push(ch);
    }
    out
}

/// Check if a gui.xxx variable is non-translatable (colors, sizes, fonts, layout values).
fn is_gui_non_translatable(var: &str) -> bool {
    if !var.starts_with("gui.") {
        return false;
    }
    let prop = &var[4..];
    // Explicit non-translatable system values
    if prop == "language"
        || prop == "unscrollable"
        || prop == "rollback_side"
        || prop == "history_allow_tags"
    {
        return true;
    }
    // Skip color, size, font, border, padding, spacing, position properties
    prop.contains("color")
        || prop.contains("size")
        || prop.contains("font")
        || prop.contains("border")
        || prop.contains("padding")
        || prop.contains("spacing")
        || prop.contains("height")
        || prop.contains("width")
        || prop.contains("align")
        || prop.contains("offset")
        || prop.contains("xpos")
        || prop.contains("ypos")
        || prop.contains("tile")
        || prop.contains("opacity")
        || prop.contains("outlines")
        || prop.contains("background")
        || prop.contains("icon")
        || prop.ends_with("_idle")
        || prop.ends_with("_hover")
        || prop.ends_with("_insensitive")
        || prop.starts_with("show_")
        || prop.starts_with("button_")
        || prop.starts_with("choice_")
        || prop.starts_with("navigation_")
        || prop.starts_with("slot_")
        || prop.starts_with("namebox_")
}

/// Locate RPC2 slot 1, or a legacy bare-zlib pickle, without interpreting it.
fn rpyc_payload(bytes: &[u8]) -> std::result::Result<&[u8], String> {
    const MAGIC: &[u8] = b"RENPY RPC2";
    if !bytes.starts_with(MAGIC) {
        // RFC 1950: deflate, a supported window, valid header check bits and
        // no preset dictionary (which the bounded inflater cannot provide).
        if bytes.len() >= 2
            && bytes[0] & 0x0f == 8
            && bytes[0] >> 4 <= 7
            && (u16::from(bytes[0]) * 256 + u16::from(bytes[1])) % 31 == 0
            && bytes[1] & 0x20 == 0
        {
            return Ok(bytes);
        }
        return Err("not an RPC2 or legacy zlib compiled script".into());
    }

    // Slot table: (u32 slot, u32 offset, u32 length) LE triplets, 0-terminated
    let mut i = MAGIC.len();
    let mut slot1: Option<(usize, usize)> = None;
    while i + 12 <= bytes.len() {
        let slot = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        let start = u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(bytes[i + 8..i + 12].try_into().unwrap()) as usize;
        i += 12;
        if slot == 0 {
            let (start, len) = slot1.ok_or("RPC2 has no slot 1")?;
            let end = start
                .checked_add(len)
                .filter(|&end| start >= i && end <= bytes.len())
                .ok_or("RPC2 slot 1 is outside the payload bounds")?;
            return Ok(&bytes[start..end]);
        }
        if slot == 1 {
            slot1 = Some((start, len));
        }
    }
    Err("truncated RPC2 slot table (missing terminator)".into())
}

/// The same bounded, inert AST reader serves loose and archived scripts.
/// Unsupported/malformed pickles retain conservative fallback text, but the
/// diagnostic makes extraction incomplete even when fallback yields rows.
///
/// Visible strings of a compiled script with the node each came from; the
/// untyped fallback cannot tell, so its rows stay dialogue as before.
fn harvest_rpyc_strings_with_diagnostics(
    bytes: &[u8],
) -> (Vec<(TextKind, String)>, Option<String>) {
    let payload = match rpyc_payload(bytes) {
        Ok(payload) => payload,
        Err(reason) => return (Vec::new(), Some(reason)),
    };

    // ponytail: bounded single-shot inflate, ceiling 64 MiB of decompressed pickle.
    // A real rpyc's string table never approaches this; an untrusted/downloaded
    // .rpyc claiming a much larger payload is treated as a decompression bomb and
    // skipped rather than allowed to force an unbounded allocation. Upgrade path:
    // stream through `flate2` if legitimate scripts ever need more.
    const MAX_PICKLE_SIZE: usize = 64 * 1024 * 1024;
    let pickle = match miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
        payload,
        MAX_PICKLE_SIZE,
    ) {
        Ok(p) => p,
        Err(e) => {
            let reason = if e.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput {
                format!(
                    "rpyc string table exceeds {MAX_PICKLE_SIZE} bytes decompressed, skipping (possible decompression bomb)"
                )
            } else {
                format!("failed to decompress rpyc string table: {:?}", e.status)
            };
            return (Vec::new(), Some(reason));
        }
    };

    let mut seen = std::collections::HashSet::new();
    let (strings, warning) = match crate::renpy_pickle::visible_text_kinds(&pickle) {
        Ok(strings) => (strings, None),
        Err(reason) => (
            scan_pickle_strings(&pickle)
                .into_iter()
                .filter(|s| is_renpy_fallback_text(s))
                .map(|s| (TextKind::Dialogue, s))
                .collect(),
            Some(format!(
                "typed rpyc reader failed ({reason}); using conservative string fallback"
            )),
        ),
    };
    let strings = strings
        .into_iter()
        .filter(|(_, s)| seen.insert(s.clone()))
        .collect();
    (strings, warning)
}

#[cfg(test)]
fn harvest_rpyc_strings(bytes: &[u8]) -> Vec<String> {
    harvest_rpyc_strings_with_diagnostics(bytes)
        .0
        .into_iter()
        .map(|(_, s)| s)
        .collect()
}

/// On an unreadable AST, require prose evidence as well as the old guard.
/// The audit found bare names (sRockyT), image names, and space-containing
/// expressions (ShowMenu('preferences'), Preference("text speed")) passing
/// that guard. This fallback deliberately prefers losing uncertain text to
/// sending code to translation; supported ASTs never use this heuristic.
fn is_renpy_fallback_text(s: &str) -> bool {
    let t = s.trim();
    is_renpy_dialogue_like(s)
        && t.chars().any(char::is_whitespace)
        && !t.contains(['(', ')', '=', '\n', '\r', '\t'])
        && ![
            "return ", "raise ", "assert ", "from ", "for ", "while ", "lambda ", "hide ", "show ",
            "scene ", "call ", "jump ", "play ", "stop ",
        ]
        .iter()
        .any(|prefix| t.starts_with(prefix))
        && !t.split_whitespace().any(|word| {
            word.contains('_')
                || word.contains(".rpy")
                || word.contains(".png")
                || word.contains(".jpg")
                || word.contains(".ogg")
                || matches!(
                    word,
                    "and"
                        | "or"
                        | "in"
                        | "is"
                        | "True"
                        | "False"
                        | "None"
                        | "+"
                        | "-"
                        | "*"
                        | "**"
                        | "%"
                        | "&"
                        | "|"
                )
        })
        && (t.split_whitespace().count() >= 3 || t.contains(['!', '?', ',']))
}

/// Walk a pickle opcode stream and collect every unicode string payload.
/// Skips all other opcodes by their documented argument sizes; bails out on
/// anything unknown rather than misreading data bytes as opcodes.
fn scan_pickle_strings(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let read_u32 =
        |d: &[u8], p: usize| u32::from_le_bytes(d[p..p + 4].try_into().unwrap()) as usize;

    while i < data.len() {
        let op = data[i];
        i += 1;
        match op {
            // Unicode strings — the payload we're after
            b'X' => {
                // BINUNICODE: u32 length + utf8
                if i + 4 > data.len() {
                    break;
                }
                let n = read_u32(data, i);
                i += 4;
                let Some(end) = i.checked_add(n).filter(|&end| end <= data.len()) else {
                    break;
                };
                if let Ok(s) = std::str::from_utf8(&data[i..end]) {
                    out.push(s.to_string());
                }
                i = end;
            }
            0x8c => {
                // SHORT_BINUNICODE: u8 length + utf8
                if i >= data.len() {
                    break;
                }
                let n = data[i] as usize;
                i += 1;
                let Some(end) = i.checked_add(n).filter(|&end| end <= data.len()) else {
                    break;
                };
                if let Ok(s) = std::str::from_utf8(&data[i..end]) {
                    out.push(s.to_string());
                }
                i = end;
            }

            // Fixed-size arguments
            0x80 | b'K' | b'h' | b'q' | 0x82 => i += 1, // PROTO/BININT1/BINGET/BINPUT/EXT1
            b'M' | 0x83 => i += 2,                      // BININT2/EXT2
            b'J' | b'j' | b'r' | 0x84 => i += 4,        // BININT/LONG_BINGET/LONG_BINPUT/EXT4
            b'G' => i += 8,                             // BINFLOAT

            // Length-prefixed non-unicode payloads
            b'U' | b'C' | 0x8a => {
                // SHORT_BINSTRING / SHORT_BINBYTES / LONG1
                if i >= data.len() {
                    break;
                }
                let n = data[i] as usize;
                i += 1 + n;
            }
            b'T' | b'B' | 0x8b => {
                // BINSTRING / BINBYTES / LONG4
                if i + 4 > data.len() {
                    break;
                }
                let n = read_u32(data, i);
                let Some(end) = i
                    .checked_add(4)
                    .and_then(|i| i.checked_add(n))
                    .filter(|&end| end <= data.len())
                else {
                    break;
                };
                i = end;
            }

            // Newline-terminated text arguments
            b'I' | b'L' | b'F' | b'S' | b'V' | b'P' | b'g' | b'p' => {
                while i < data.len() && data[i] != b'\n' {
                    i += 1;
                }
                i += 1;
            }
            b'c' | b'i' => {
                // GLOBAL / INST: two newline-terminated lines
                for _ in 0..2 {
                    while i < data.len() && data[i] != b'\n' {
                        i += 1;
                    }
                    i += 1;
                }
            }

            // No-argument opcodes seen in protocol <= 2 streams
            b'(' | b')' | b'.' | b']' | b'}' | b'a' | b'e' | b's' | b'u' | b't' | b'd' | b'l'
            | b'b' | b'R' | b'N' | b'0' | b'1' | b'2' | b'Q' | b'o' | 0x81 | 0x85 | 0x86 | 0x87
            | 0x88 | 0x89 => {}

            // Unknown opcode: stop rather than misparse
            _ => break,
        }
    }
    out
}

/// Heuristic: keep strings that could be player-visible dialogue/menu text,
/// drop code expressions, identifiers and paths mined from the same pickle.
fn is_renpy_dialogue_like(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 2 || !t.chars().any(|c| c.is_alphabetic()) {
        return false;
    }
    if t.starts_with("renpy") || t.starts_with("store.") || t.starts_with('_') {
        return false;
    }
    // Paths and file references
    if t.contains('/') || t.contains('\\') {
        return false;
    }
    // Code expressions
    for needle in ["==", "!=", ">=", "<=", "+=", "-="] {
        if t.contains(needle) {
            return false;
        }
    }
    for prefix in ["not ", "if ", "elif ", "import ", "def ", "class "] {
        if t.starts_with(prefix) {
            return false;
        }
    }
    // Bare identifiers: no spaces plus dot/underscore access
    if !t.contains(' ') && (t.contains('.') || t.contains('_')) {
        return false;
    }
    true
}

/// Normalize a filesystem path for destination-collision comparison: forward
/// slashes and lowercase, so `game\Script.rpy` and `game/script.rpy` compare
/// equal. This matches NTFS's own case-insensitive semantics (the primary
/// platform for this project), where those two paths refer to the same file.
fn normalize_path_for_compare(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    // Case folding only where the filesystem itself folds case. NTFS and APFS
    // treat `Script.rpy` and `script.rpy` as one file; ext4 does not, and Ren'Py
    // games run on Linux too — folding there would invent a collision between
    // two genuinely distinct files.
    // ponytail: no Unicode NFC/NFD normalization; canonically-equivalent forms of
    // a Japanese filename would compare unequal. Add it if a real game trips on it.
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        s.to_lowercase()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        s
    }
}

/// Escape a string as a Python double-quoted literal for the filter file.
fn python_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

/// Charge the cost of copying or re-reading `value` against `work` before the
/// copy happens: one unit per node plus its string bytes. Also refuses values
/// nested deeper than the shared depth cap, so a later drop cannot recurse
/// without bound.
fn charge_pickle_value(
    value: &PickleVal,
    work: &mut usize,
) -> std::result::Result<(), &'static str> {
    let mut pending = vec![(value, 0usize)];
    while let Some((value, depth)) = pending.pop() {
        if depth > crate::renpy_pickle::MAX_DEPTH {
            return Err("nesting depth limit");
        }
        *work = work.saturating_add(1);
        match value {
            PickleVal::Str(text) => *work = work.saturating_add(text.len()),
            PickleVal::List(items) | PickleVal::Tuple(items) => {
                // Count before pushing so a huge list is refused without a
                // second allocation.
                *work = work.saturating_add(items.len());
                if *work > MAX_PICKLE_CLONED_NODES {
                    return Err("copy budget");
                }
                pending.extend(items.iter().map(|item| (item, depth + 1)));
            }
            _ => {}
        }
        if *work > MAX_PICKLE_CLONED_NODES {
            return Err("copy budget");
        }
    }
    Ok(())
}

/// Charge one member's copy of its name against the per-name and total caps.
fn charge_member_name(name: &str, total: &mut usize) -> std::result::Result<(), &'static str> {
    if name.len() > MAX_RPA_NAME_BYTES {
        return Err("member name length limit");
    }
    *total = total.saturating_add(name.len());
    if *total > MAX_RPA_NAME_TOTAL_BYTES {
        return Err("member name byte budget");
    }
    Ok(())
}

fn parse_rpa_pickle(data: &[u8], key: i64, file: &str) -> Result<Vec<(String, u64, usize)>> {
    let mut result = Vec::new();
    let mut pos = 0;
    let len = data.len();
    let limit_error = |what: &str, offset: usize| locust_core::error::LocustError::ParseError {
        file: file.to_string(),
        message: format!(
            "RPA index exceeds its {what} at index byte offset {offset}; \
             refusing a corrupt or hostile archive"
        ),
    };
    let mut ops = 0usize;
    let mut copied = 0usize;
    let mut string_bytes = 0usize;
    let mut name_bytes = 0usize;

    // Python 2 pickle protocol 2 tokens we care about:
    // \x80\x02 = proto 2
    // } = EMPTY_DICT
    // q/r = BINPUT/LONG_BINPUT (memo)
    // X = BINUNICODE (4-byte len + utf8)
    // ] = EMPTY_LIST
    // ( = MARK
    // J = BININT (4 bytes little-endian signed)
    // K = BININT1 (1 byte unsigned)
    // M = BININT2 (2 bytes unsigned)
    // \x8a = LONG1 (1-byte length + n bytes little-endian)
    // t = TUPLE
    // a = APPEND
    // e = APPENDS
    // u = SETITEMS
    // s = SETITEM
    // . = STOP

    // All operands, including fixed-width headers, go through one checked read.
    // Truncation is a parse error even if an earlier SETITEMS yielded members.
    let read_bytes = |pos: &mut usize, count: usize| -> Result<&[u8]> {
        let start = *pos;
        let end = start
            .checked_add(count)
            .filter(|&end| end <= len)
            .ok_or_else(|| locust_core::error::LocustError::ParseError {
                file: file.to_string(),
                message: format!(
                    "truncated pickle argument at index byte offset {start}: \
                     requested {count} bytes, only {} remain",
                    len.saturating_sub(start)
                ),
            })?;
        *pos = end;
        Ok(&data[start..end])
    };
    // Even a sparse memo must not allocate more slots than input bytes. Check
    // before looking at the stack so a missing top cannot hide an invalid index.
    let check_memo_index = |idx: usize, offset: usize| -> Result<()> {
        if idx >= len {
            return Err(locust_core::error::LocustError::ParseError {
                file: file.to_string(),
                message: format!(
                    "pickle memo index {idx} at index byte offset {offset} \
                     exceeds input bound {len}"
                ),
            });
        }
        if idx >= crate::renpy_pickle::MAX_MEMO {
            return Err(limit_error("memo slot limit", offset));
        }
        Ok(())
    };

    let mut stack: Vec<PickleVal> = Vec::new();
    let mut mark_stack: Vec<usize> = Vec::new();
    let mut memo: Vec<PickleVal> = Vec::new();
    let mut current_key: Option<String> = None;

    while pos < len {
        let op_offset = pos;
        let op = data[pos];
        pos += 1;
        ops += 1;
        if ops > crate::renpy_pickle::MAX_OPS {
            return Err(limit_error("operation limit", op_offset));
        }
        if stack.len() > MAX_RPA_STACK {
            return Err(limit_error("stack limit", op_offset));
        }
        match op {
            0x80 => {
                read_bytes(&mut pos, 1)?;
            } // PROTO
            0x95 => {
                read_bytes(&mut pos, 8)?;
            } // FRAME (protocol 4+) — skip 8-byte frame length
            0x94 => {
                // MEMOIZE (protocol 4+) — store stack top in memo
                if let Some(top) = stack.last() {
                    check_memo_index(memo.len(), op_offset)?;
                    charge_pickle_value(top, &mut copied)
                        .map_err(|what| limit_error(what, op_offset))?;
                    memo.push(top.clone());
                }
            }
            0x7d => stack.push(PickleVal::Dict), // EMPTY_DICT
            0x5d => stack.push(PickleVal::List(Vec::new())), // EMPTY_LIST
            0x28 => mark_stack.push(stack.len()), // MARK
            0x71 | 0x72 => {
                // BINPUT / LONG_BINPUT
                let idx = if op == 0x71 {
                    read_bytes(&mut pos, 1)?[0] as usize
                } else {
                    let bytes = read_bytes(&mut pos, 4)?;
                    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize
                };
                check_memo_index(idx, op_offset)?;
                if let Some(top) = stack.last() {
                    if memo.len() <= idx {
                        // idx < len guarantees this addition cannot overflow.
                        memo.resize(idx + 1, PickleVal::None);
                    }
                    charge_pickle_value(top, &mut copied)
                        .map_err(|what| limit_error(what, op_offset))?;
                    memo[idx] = top.clone();
                }
            }
            0x68 | 0x6a => {
                // BINGET / LONG_BINGET
                let idx = if op == 0x68 {
                    read_bytes(&mut pos, 1)?[0] as usize
                } else {
                    let bytes = read_bytes(&mut pos, 4)?;
                    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize
                };
                check_memo_index(idx, op_offset)?;
                let val = match memo.get(idx) {
                    Some(stored) => {
                        charge_pickle_value(stored, &mut copied)
                            .map_err(|what| limit_error(what, op_offset))?;
                        stored.clone()
                    }
                    None => PickleVal::None,
                };
                stack.push(val);
            }
            0x43 | 0x42 | 0x44 | 0x8e | 0x58 | 0x8d | 0x8c | 0x55 | 0x54 => {
                // Bytes, Unicode and Python 2 strings share the same payload
                // bounds. Retain the legacy 0x44 bytes arm as well as BINBYTES
                // (0x42), and handle the 8-byte BINUNICODE8/BINBYTES8 lengths.
                let slen = match op {
                    0x43 | 0x8c | 0x55 => read_bytes(&mut pos, 1)?[0] as u64,
                    0x42 | 0x44 | 0x58 | 0x54 => {
                        let bytes = read_bytes(&mut pos, 4)?;
                        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64
                    }
                    _ => {
                        let bytes = read_bytes(&mut pos, 8)?;
                        u64::from_le_bytes([
                            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
                            bytes[7],
                        ])
                    }
                };
                let slen = usize::try_from(slen).map_err(|_| {
                    locust_core::error::LocustError::ParseError {
                        file: file.to_string(),
                        message: format!(
                            "truncated pickle argument at index byte offset {pos}: \
                             length {slen} exceeds addressable input size"
                        ),
                    }
                })?;
                let s = String::from_utf8_lossy(read_bytes(&mut pos, slen)?).to_string();
                string_bytes = string_bytes.saturating_add(slen);
                if string_bytes > crate::renpy_pickle::MAX_STRING_BYTES {
                    return Err(limit_error("string byte limit", op_offset));
                }
                stack.push(PickleVal::Str(s));
            }
            0x4a => {
                // BININT
                let bytes = read_bytes(&mut pos, 4)?;
                let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64;
                stack.push(PickleVal::Int(v));
            }
            0x4b => {
                // BININT1
                stack.push(PickleVal::Int(read_bytes(&mut pos, 1)?[0] as i64));
            }
            0x4d => {
                // BININT2
                let bytes = read_bytes(&mut pos, 2)?;
                let v = u16::from_le_bytes([bytes[0], bytes[1]]) as i64;
                stack.push(PickleVal::Int(v));
            }
            0x8a => {
                // LONG1
                let nbytes = read_bytes(&mut pos, 1)?[0] as usize;
                let bytes = read_bytes(&mut pos, nbytes)?;
                let mut v: i64 = 0;
                for (i, byte) in bytes.iter().take(8).enumerate() {
                    v |= (*byte as i64) << (i * 8);
                }
                stack.push(PickleVal::Int(v));
            }
            0x74 => {
                // TUPLE
                let mark = mark_stack.pop().unwrap_or(0).min(stack.len());
                let items: Vec<PickleVal> = stack.drain(mark..).collect();
                let tuple = PickleVal::Tuple(items);
                charge_pickle_value(&tuple, &mut copied)
                    .map_err(|what| limit_error(what, op_offset))?;
                stack.push(tuple);
            }
            0x85 => {
                // TUPLE1
                let v = stack.pop().unwrap_or(PickleVal::None);
                let tuple = PickleVal::Tuple(vec![v]);
                charge_pickle_value(&tuple, &mut copied)
                    .map_err(|what| limit_error(what, op_offset))?;
                stack.push(tuple);
            }
            0x86 => {
                // TUPLE2
                let b = stack.pop().unwrap_or(PickleVal::None);
                let a = stack.pop().unwrap_or(PickleVal::None);
                let tuple = PickleVal::Tuple(vec![a, b]);
                charge_pickle_value(&tuple, &mut copied)
                    .map_err(|what| limit_error(what, op_offset))?;
                stack.push(tuple);
            }
            0x87 => {
                // TUPLE3
                let c = stack.pop().unwrap_or(PickleVal::None);
                let b = stack.pop().unwrap_or(PickleVal::None);
                let a = stack.pop().unwrap_or(PickleVal::None);
                let tuple = PickleVal::Tuple(vec![a, b, c]);
                charge_pickle_value(&tuple, &mut copied)
                    .map_err(|what| limit_error(what, op_offset))?;
                stack.push(tuple);
            }
            0x61 => {
                // APPEND
                let val = stack.pop().unwrap_or(PickleVal::None);
                // Nesting grows only through values that pass the depth check
                // (here, tuples and memo reads), so no opcode sequence builds a
                // structure deeper than MAX_DEPTH + 1. That is what keeps the
                // recursive Drop and Clone of PickleVal from overflowing the
                // stack. Charging also bounds the walk work by the copy budget.
                charge_pickle_value(&val, &mut copied)
                    .map_err(|what| limit_error(what, op_offset))?;
                if let Some(PickleVal::List(ref mut list)) = stack.last_mut() {
                    list.push(val);
                }
            }
            0x65 => {
                // APPENDS
                let mark = mark_stack.pop().unwrap_or(stack.len()).min(stack.len());
                let items: Vec<PickleVal> = stack.drain(mark..).collect();
                // Same rule as APPEND: every appended value is depth-checked.
                for item in &items {
                    charge_pickle_value(item, &mut copied)
                        .map_err(|what| limit_error(what, op_offset))?;
                }
                if let Some(PickleVal::List(ref mut list)) = stack.last_mut() {
                    list.extend(items);
                }
            }
            0x73 => {
                // SETITEM
                let val = stack.pop().unwrap_or(PickleVal::None);
                let k = stack.pop().unwrap_or(PickleVal::None);
                if let PickleVal::Str(ref name) = k {
                    current_key = Some(name.clone());
                }
                // Process: key should be a string (filename), val should be a list of tuples
                if let (Some(ref filename), PickleVal::List(ref items)) = (&current_key, &val) {
                    for item in items {
                        if let PickleVal::Tuple(ref t) = item {
                            if t.len() >= 2 {
                                let offset = t[0].as_int().unwrap_or(0) ^ key;
                                let length = t[1].as_int().unwrap_or(0) ^ key;
                                let prefix_len = if t.len() >= 3 {
                                    if let PickleVal::Str(ref s) = t[2] {
                                        s.len()
                                    } else {
                                        0
                                    }
                                } else {
                                    0
                                };
                                if result.len() >= MAX_RPA_MEMBERS {
                                    return Err(limit_error("member limit", op_offset));
                                }
                                charge_member_name(filename, &mut name_bytes)
                                    .map_err(|what| limit_error(what, op_offset))?;
                                result.push((
                                    filename.clone(),
                                    // Preserve an invalid range for the extraction
                                    // bounds check instead of wrapping into the file.
                                    (offset as u64).saturating_add(prefix_len as u64),
                                    (length as usize).saturating_sub(prefix_len),
                                ));
                            }
                        }
                    }
                    current_key = None;
                }
            }
            0x75 => {
                // SETITEMS
                let mark = mark_stack.pop().unwrap_or(0).min(stack.len());
                let items: Vec<PickleVal> = stack.drain(mark..).collect();
                // Items come in pairs: key, val, key, val, ...
                for pair in items.chunks_exact(2) {
                    let k = &pair[0];
                    let v = &pair[1];
                    if let PickleVal::Str(ref filename) = k {
                        if let PickleVal::List(ref entries) = v {
                            for entry in entries {
                                if let PickleVal::Tuple(ref t) = entry {
                                    if t.len() >= 2 {
                                        let offset = t[0].as_int().unwrap_or(0) ^ key;
                                        let length = t[1].as_int().unwrap_or(0) ^ key;
                                        let prefix_len = if t.len() >= 3 {
                                            if let PickleVal::Str(ref s) = t[2] {
                                                s.len()
                                            } else {
                                                0
                                            }
                                        } else {
                                            0
                                        };
                                        if result.len() >= MAX_RPA_MEMBERS {
                                            return Err(limit_error("member limit", op_offset));
                                        }
                                        charge_member_name(filename, &mut name_bytes)
                                            .map_err(|what| limit_error(what, op_offset))?;
                                        result.push((
                                            filename.clone(),
                                            (offset as u64).saturating_add(prefix_len as u64),
                                            (length as usize).saturating_sub(prefix_len),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            0x4e => stack.push(PickleVal::None),   // NONE
            0x88 => stack.push(PickleVal::Int(1)), // NEWTRUE
            0x89 => stack.push(PickleVal::Int(0)), // NEWFALSE
            0x2e => return Ok(result),             // STOP
            op => {
                // Every no-argument opcode a real index emits has an explicit
                // arm above. Anything else carries an argument of unknown
                // width: "skipping" only the opcode byte leaves its argument
                // bytes to be misread as opcodes, silently derailing the
                // stream — exactly how one missing BINUNICODE arm turned a
                // 271-member index into zero members with no diagnostic. And
                // once at least one SETITEMS batch has been harvested, the
                // index is non-empty, so a derail past that point would
                // truncate the member list with no detector at all. Hard-stop
                // and name the byte so the next such report arrives with the
                // answer attached.
                return Err(locust_core::error::LocustError::ParseError {
                    file: file.to_string(),
                    message: format!(
                        "unsupported pickle opcode {op:#04x} at index byte offset {} — \
                         refusing to skip it: its argument width is unknown, so the \
                         stream cannot be re-synchronized",
                        op_offset
                    ),
                });
            }
        }
    }

    Err(locust_core::error::LocustError::ParseError {
        file: file.to_string(),
        message: format!("pickle index ended without STOP at index byte offset {pos}"),
    })
}

#[derive(Debug, Clone)]
enum PickleVal {
    None,
    Int(i64),
    Str(String),
    List(Vec<PickleVal>),
    Tuple(Vec<PickleVal>),
    Dict,
}

impl PickleVal {
    fn as_int(&self) -> Option<i64> {
        match self {
            PickleVal::Int(v) => Some(*v),
            _ => None,
        }
    }
}

impl Default for RenPyPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatPlugin for RenPyPlugin {
    fn id(&self) -> &str {
        "renpy"
    }

    fn name(&self) -> &str {
        "Ren'Py"
    }

    fn description(&self) -> &str {
        "Ren'Py visual novel .rpy, .rpyc and .rpa scripts"
    }

    fn supported_extensions(&self) -> &[&str] {
        &[".rpy", ".rpyc", ".rpa"]
    }

    fn supported_modes(&self) -> Vec<OutputMode> {
        vec![OutputMode::Replace, OutputMode::Add]
    }

    fn detect(&self, path: &Path) -> bool {
        if path.is_file() {
            let ext = path.extension().unwrap_or_default();
            return ext == "rpy"
                || ext == "rpa"
                || (ext == "rpyc"
                    && Self::read_rpyc_bytes(path)
                        .is_ok_and(|bytes| rpyc_payload(&bytes).is_ok()));
        }
        if path.is_dir() {
            if let Some(game_dir) = Self::find_game_dir(path) {
                return Self::loose_scripts(&game_dir).any(|file| {
                    file.extension().is_some_and(|ext| ext == "rpyc")
                        || file.parent() == Some(game_dir.as_path())
                }) || Self::has_rpa_files(&game_dir);
            }
        }
        false
    }

    fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
        Ok(self.extract_with_diagnostics(path)?.entries)
    }

    fn extract_with_diagnostics(&self, path: &Path) -> Result<Extraction> {
        let mut warnings = Vec::new();
        if path.is_file() {
            let entries = if path.extension().is_some_and(|e| e == "rpa") {
                self.extract_rpa_archive(path, &mut warnings)?
            } else if path.extension().is_some_and(|e| e == "rpyc") {
                let game_dir = Self::compiled_game_dir(path);
                let relative = path.strip_prefix(game_dir).unwrap_or(path);
                if Self::ignored_script(relative) || Self::has_loose_rpy_twin(path) {
                    Vec::new()
                } else {
                    Self::extract_rpyc(
                        path,
                        path,
                        &relative.to_string_lossy().replace('\\', "/"),
                        &mut warnings,
                    )
                }
            } else {
                Self::extract_file(path)?
            };
            return Ok(Extraction {
                complete: warnings.is_empty(),
                entries,
                warnings,
            });
        }

        let game_dir = Self::find_game_dir(path).ok_or_else(|| {
            locust_core::error::LocustError::ParseError {
                file: path.display().to_string(),
                message: "could not find game/ directory".to_string(),
            }
        })?;

        // Use actual relative names for exact twins on every filesystem.
        let files: Vec<_> = Self::loose_scripts(&game_dir).collect();
        let relative_names: Vec<_> = files
            .iter()
            .map(|file| {
                file.strip_prefix(&game_dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        let names: HashSet<_> = relative_names.iter().map(String::as_str).collect();
        let mut all = Vec::new();
        if crate::file_workers::parallel(
            crate::file_workers::Phase::RenpyExtract,
            files.len(),
            || {
                let (min_files, min_bytes, _) =
                    crate::file_workers::thresholds(crate::file_workers::Phase::RenpyExtract);
                files
                    .iter()
                    .filter(|file| {
                        file.metadata()
                            .is_ok_and(|metadata| metadata.len() >= min_bytes)
                    })
                    .take(min_files)
                    .count()
                    == min_files
            },
        ) {
            let loose: Vec<_> = files.iter().zip(&relative_names).collect();
            crate::file_workers::ordered(
                &loose,
                |(file, relative)| {
                    let mut warnings = Vec::new();
                    let entries = if file.extension().is_some_and(|ext| ext == "rpyc") {
                        if Self::has_rpy_twin(&names, relative) {
                            Vec::new()
                        } else {
                            Self::extract_rpyc_quiet(file, file, relative, &mut warnings)
                        }
                    } else {
                        match Self::extract_file(file) {
                            Ok(entries) => entries,
                            Err(error) => {
                                warnings
                                    .push(format!("Failed to extract {}: {error}", file.display()));
                                Vec::new()
                            }
                        }
                    };
                    (entries, warnings)
                },
                |_, (entries, file_warnings)| -> Result<()> {
                    all.extend(entries);
                    for warning in file_warnings {
                        tracing::warn!("{warning}");
                        warnings.push(warning);
                    }
                    Ok(())
                },
            )?;
        } else {
            for (file, relative) in files.iter().zip(&relative_names) {
                if file.extension().is_some_and(|ext| ext == "rpyc") {
                    if Self::has_rpy_twin(&names, relative) {
                        continue;
                    }
                    // Loose IDs: <relative path>#sN. Archived IDs retain the
                    // existing <archive filename>#<relative path>#sN prefix.
                    all.extend(Self::extract_rpyc(file, file, relative, &mut warnings));
                } else {
                    match Self::extract_file(file) {
                        Ok(entries) => all.extend(entries),
                        Err(e) => {
                            let warning = format!("Failed to extract {}: {e}", file.display());
                            tracing::warn!("{warning}");
                            warnings.push(warning);
                        }
                    }
                }
            }
        }

        // Every `.rpy` script, loose and archived: the statements they register
        // decide which lines are not says.
        let mut scripts: Vec<(PathBuf, String, String)> = files
            .iter()
            .filter(|file| file.extension().is_some_and(|ext| ext == "rpy"))
            .filter_map(|file| {
                let content = std::fs::read_to_string(file).ok()?;
                let name = file.file_name()?.to_string_lossy().into_owned();
                Some((file.clone(), name, content))
            })
            .collect();

        // Script archives (named ones first, all of them as a fallback)
        let before_rpa = all.len();
        for entry in std::fs::read_dir(&game_dir)?.filter_map(|e| e.ok()) {
            let fpath = entry.path();
            if fpath.extension().is_some_and(|e| e == "rpa")
                && fpath.file_name().is_some_and(|n| {
                    let name = n.to_string_lossy();
                    name.contains("script") || name == "archive.rpa"
                })
            {
                match self.extract_rpa_archive_with(&fpath, &mut warnings, &mut scripts) {
                    Ok(entries) => all.extend(entries),
                    Err(e) => {
                        tracing::warn!("Failed to extract RPA {}: {}", fpath.display(), e);
                        warnings.push(format!("Failed to extract RPA {}: {e}", fpath.display()));
                    }
                }
            }
        }

        // If the named archives yielded nothing, try every .rpa
        if all.len() == before_rpa {
            for entry in std::fs::read_dir(&game_dir)?.filter_map(|e| e.ok()) {
                let fpath = entry.path();
                if fpath.extension().is_some_and(|e| e == "rpa") {
                    if fpath.file_name().is_some_and(|n| {
                        let name = n.to_string_lossy();
                        name.contains("script") || name == "archive.rpa"
                    }) {
                        continue; // already tried above
                    }
                    match self.extract_rpa_archive_with(&fpath, &mut warnings, &mut scripts) {
                        Ok(entries) => all.extend(entries),
                        Err(e) => {
                            tracing::warn!("Failed to extract RPA {}: {}", fpath.display(), e);
                            warnings
                                .push(format!("Failed to extract RPA {}: {e}", fpath.display()));
                        }
                    }
                }
            }
        }

        route_registered_statements(&mut all, &scripts);

        // Keep archive rows for collision reporting, but persist active loose
        // overrides last when their stable IDs overlap archived script rows.
        // Database extraction uses upsert-by-ID, just as Ren'Py gives a loose
        // file priority over the archived member of the same path.
        all.sort_by_key(|entry| entry.file_path.extension().is_none_or(|ext| ext != "rpa"));
        Ok(Extraction {
            complete: warnings.is_empty(),
            entries: all,
            warnings,
        })
    }

    fn keeps_cleared_texts(&self) -> bool {
        true
    }

    fn keeps_generated_texts(&self) -> bool {
        true
    }

    /// Without a text for the filter, `inject` removes it, which a transaction refuses.
    fn inject_revision(
        &self,
        path: &Path,
        entries: &mut [StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<InjectionReport> {
        self.prepare_revision_entries(entries, originals)?;
        let (compiled, others): (Vec<&StringEntry>, Vec<&StringEntry>) =
            (entries.iter()).partition(|row| row.tags.iter().any(|tag| tag == "rpyc"));
        let reasons: Vec<_> = compiled.into_iter().map(nothing_to_write).collect();
        if reasons.is_empty() || reasons.contains(&None) {
            return self.inject(path, entries);
        }
        let others: Vec<_> = others.into_iter().cloned().collect();
        let mut report = self.inject(path, &others)?;
        for reason in reasons.into_iter().flatten() {
            report.skip(reason, 1);
        }
        Ok(report)
    }

    fn reset_generated_files(
        &self,
        path: &Path,
        rows: &[StringEntry],
        generated: &[PathBuf],
    ) -> Result<(Vec<PathBuf>, Vec<String>)> {
        let (mut changed, mut warnings) = (Vec::new(), Vec::new());
        let mut write = |file: &PathBuf, text: &[u8]| -> Result<()> {
            if std::fs::read(file)? != text {
                std::fs::write(file, text)?;
                changed.push(file.clone());
            }
            Ok(())
        };
        let filter = Path::new("zzz_locust_translate.rpy");
        let compiled = |row: &&StringEntry| row.tags.iter().any(|tag| tag == "rpyc");
        let mut filtered = rows.iter().filter(compiled);
        let filters = match filtered.any(|row| nothing_to_write(row).is_none()) {
            true => Vec::new(),
            false => generated.iter().filter(|f| f.ends_with(filter)).collect(),
        };
        for file in filters {
            let nothing = "# Generated by Locust: no translation is left.\n";
            write(file, nothing.as_bytes())?;
        }

        let game_dir = if path.is_dir() {
            Self::find_game_dir(path).unwrap_or_else(|| path.join("game"))
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };
        let real_dir = game_dir.canonicalize().unwrap_or_else(|_| game_dir.clone());
        // The scripts of an archive, by the names that their rows have, and whether
        // the injection writes a translation into them.
        let mut archives: BTreeMap<&PathBuf, HashMap<&str, bool>> = BTreeMap::new();
        for row in rows.iter().filter(|row| !compiled(row)) {
            let script = row.id.rsplit_once('#').map_or("", |(name, _)| name);
            let script = script.rsplit('#').next().unwrap_or_default();
            if row.file_path.extension().is_some_and(|ext| ext == "rpa") {
                let translated = (row.translation.as_ref()).is_some_and(|t| *t != row.source);
                let scripts = archives.entry(&row.file_path).or_default();
                *scripts.entry(script).or_default() |= translated;
            }
        }
        let scripts: Vec<_> = generated
            .iter()
            .filter(|file| file.extension().is_some_and(|ext| ext == "rpy"))
            .filter_map(|file| {
                let member = file.strip_prefix(&game_dir);
                let member = member.or_else(|_| file.strip_prefix(&real_dir));
                Some((file, member.ok()?))
            })
            .filter(|(_, member)| !member.starts_with("tl") && *member != filter)
            .map(|(file, member)| (file, member, script_name(member)))
            .filter(|(.., name)| !archives.values().any(|s| s.get(&**name) == Some(&true)))
            .collect();
        let mut originals = BTreeMap::new();
        for (archive, names) in &archives {
            if !scripts.iter().any(|(.., name)| names.contains_key(&**name)) {
                continue;
            }
            let members =
                std::env::temp_dir().join(format!("locust_rpa_reset_{}", uuid::Uuid::new_v4()));
            let read = || -> Result<Vec<(&PathBuf, Vec<u8>)>> {
                std::fs::create_dir_all(&members)?;
                Self::extract_rpa(archive, &members, &mut Vec::new())?;
                let found = scripts
                    .iter()
                    .map(|(file, member, _)| (*file, members.join(member)));
                let found = found.filter(|(_, member)| member.is_file());
                found
                    .map(|(file, member)| Ok((file, std::fs::read(member)?)))
                    .collect()
            };
            match read() {
                Ok(found) => originals.extend(found),
                Err(error) => warnings.push(format!(
                    "scripts of {} may still have the text of translations that were removed, \
                     because it cannot be read: {error}",
                    archive.file_name().unwrap_or_default().to_string_lossy()
                )),
            }
            let _ = std::fs::remove_dir_all(&members);
        }
        for (file, text) in originals {
            write(file, &text)?;
        }
        Ok((changed, warnings))
    }

    fn prepare_revision_entries(
        &self,
        entries: &mut [StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<()> {
        let mut by_file: HashMap<PathBuf, Vec<&mut StringEntry>> = HashMap::new();
        for entry in entries {
            by_file
                .entry(entry.file_path.clone())
                .or_default()
                .push(entry);
        }
        for (current_path, original_path) in originals {
            let Some(file_entries) = by_file.get_mut(current_path) else {
                continue;
            };
            // Compiled scripts and archive overlays have different identity
            // rules; only exact loose-script line locators are supported here.
            if current_path.extension().is_none_or(|ext| ext != "rpy") {
                continue;
            }
            let filename = current_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            let original = original_path.read_text()?;
            let current = std::fs::read_to_string(current_path)?;
            if original == current {
                continue;
            }
            let old_rows = Self::extract_content(current_path, &original);
            let new_rows = Self::extract_content(current_path, &current);
            let old_lines: Vec<_> = split_bom(&original).1.lines().collect();
            let new_lines: Vec<_> = split_bom(&current).1.lines().collect();
            if old_lines.len() != new_lines.len() {
                continue;
            }
            let index_lines = |rows: &[StringEntry]| {
                let mut index: HashMap<LinePlace, Option<usize>> = HashMap::new();
                for (position, row) in rows.iter().enumerate() {
                    if let Some(place) = entry_place(&row.id, &filename) {
                        // Multiple extractor rows on one place remain ambiguous.
                        index
                            .entry(place)
                            .and_modify(|value| *value = None)
                            .or_insert(Some(position));
                    }
                }
                index
            };
            let old_index = index_lines(&old_rows);
            let new_index = index_lines(&new_rows);
            for entry in file_entries {
                let Some(place) = entry_place(&entry.id, &filename)
                    .filter(|(line, _)| *line > 0 && *line <= old_lines.len())
                else {
                    continue;
                };
                let line = place.0;
                let (Some(Some(old)), Some(Some(new))) =
                    (old_index.get(&place), new_index.get(&place))
                else {
                    continue;
                };
                let (old, new) = (&old_rows[*old], &new_rows[*new]);
                if entry.source == new.source || entry.source != old.source {
                    continue;
                }
                // A monologue spans lines: prove the statement's code (its
                // indentation, speaker and clauses) is unchanged, so only
                // its text was rewritten.
                if is_monologue(old) || is_monologue(new) {
                    let statement = |lines: &[&str]| {
                        let first = lines[line - 1];
                        monologue_say(lines[line - 1..].iter().copied()).map(|monologue| {
                            (first[..monologue.open_end].to_string(), monologue.code_line)
                        })
                    };
                    if is_monologue(old) && is_monologue(new) {
                        if let (Some(before), Some(after)) =
                            (statement(&old_lines), statement(&new_lines))
                        {
                            if before == after {
                                entry.source = new.source.clone();
                            }
                        }
                    }
                    continue;
                }
                // Prove this exact extractor-selected literal is the only
                // change on the line; action/code literals are not candidates.
                let old_line = old_lines[line - 1];
                let new_line = new_lines[line - 1];
                // Several texts of a line can have changed, but not the code around them.
                let marked = underscore_calls(old_line);
                if marked.len() > 1 && marked.get(place.1 - 1) == Some(&old.source.as_str()) {
                    if code_around_calls(old_line) == code_around_calls(new_line) {
                        entry.source = new.source.clone();
                    }
                    continue;
                }
                let (Some(old_literal), Some(new_literal)) = (
                    extracted_literal_on_line(old_line, &old.source),
                    extracted_literal_on_line(new_line, &new.source),
                ) else {
                    continue;
                };
                let old_start = old_literal.as_ptr() as usize - old_line.as_ptr() as usize;
                let new_start = new_literal.as_ptr() as usize - new_line.as_ptr() as usize;
                if old_line[..old_start] == new_line[..new_start]
                    && old_line[old_start + old_literal.len()..]
                        == new_line[new_start + new_literal.len()..]
                {
                    entry.source = new.source.clone();
                }
            }
        }
        Ok(())
    }

    fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
        // Strings mined from compiled .rpyc scripts can't be written back into
        // source files — they're applied at runtime through Ren'Py's
        // say_menu_text_filter hook, generated as one loose .rpy file.
        let (rpyc_entries, entries): (Vec<&StringEntry>, Vec<&StringEntry>) = entries
            .iter()
            .partition(|e| e.tags.iter().any(|t| t == "rpyc"));
        let entries: Vec<StringEntry> = entries.into_iter().cloned().collect();

        let mut rpyc_report: Option<InjectionReport> = None;
        if !rpyc_entries.is_empty() {
            rpyc_report = Some(Self::inject_rpyc_filter(path, &rpyc_entries)?);
        }
        if entries.is_empty() {
            return Ok(rpyc_report.unwrap_or(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 0,
                strings_written: 0,
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: Vec::new(),
            }));
        }

        // Route each entry to the handler that can actually write it back: entries
        // sourced from an archive (file_path ends in .rpa) go through the RPA
        // extraction path; entries sourced from loose .rpy files are edited in
        // place. This routing is per-entry, never a batch-wide flag, so a game
        // that ships BOTH an archive and loose .rpy files translates both instead
        // of silently dropping whichever group didn't win the batch-wide check.
        let (rpa_entries, loose_entries): (Vec<StringEntry>, Vec<StringEntry>) = entries
            .into_iter()
            .partition(|e| e.file_path.extension().is_some_and(|ext| ext == "rpa"));

        let mut warnings: Vec<String> = Vec::new();

        // Destination collision guard lives at the actual write site
        // (`inject_rpa_inner`), not here: the RPA write destination preserves
        // the archive member's subdirectory (`game_dir.join(rel)`), but entry
        // ids only carry the bare basename, so a basename-only filter here
        // would wrongly drop archive members in a subdirectory whenever ANY
        // unrelated loose file elsewhere under game/ happens to share that
        // basename — no real destination collision exists in that case. Pass
        // the loose destination paths through so the check can compare full,
        // normalized paths against the file actually about to be written.
        let loose_dest_paths: std::collections::HashSet<String> = loose_entries
            .iter()
            .map(|e| normalize_path_for_compare(&e.file_path))
            .collect();

        let mut rpa_report: Option<InjectionReport> = None;
        if !rpa_entries.is_empty() {
            // For RPA-sourced entries: extract .rpy files from archive, apply translations,
            // then place translated .rpy files in game/ dir where Ren'Py loads them with priority.
            rpa_report = Some(self.inject_replace_rpa(path, &rpa_entries, &loose_dest_paths)?);
        }

        let mut files_modified = 0;
        let mut strings_written = 0;
        let mut files_written: Vec<PathBuf> = Vec::new();

        // Group loose entries in first-seen order so reports, errors and writes
        // do not depend on the HashMap's randomized iteration order.
        let mut by_file: HashMap<PathBuf, Vec<&StringEntry>> = HashMap::new();
        let mut file_order = Vec::new();
        for entry in &loose_entries {
            by_file
                .entry(entry.file_path.clone())
                .or_insert_with(|| {
                    file_order.push(entry.file_path.clone());
                    Vec::new()
                })
                .push(entry);
        }

        if crate::file_workers::parallel(
            crate::file_workers::Phase::RenpyInject,
            file_order.len(),
            || {
                let (min_files, _, min_entries) =
                    crate::file_workers::thresholds(crate::file_workers::Phase::RenpyInject);
                by_file
                    .values()
                    .filter(|entries| entries.len() >= min_entries)
                    .take(min_files)
                    .count()
                    == min_files
            },
        ) && crate::file_workers::independent_files(&file_order)
        {
            crate::file_workers::ordered(
                &file_order,
                |file_path| -> Result<_> {
                    if !file_path.exists() {
                        return Ok(None);
                    }
                    let content = std::fs::read_to_string(file_path)?;
                    Ok(Some(Self::prepare_loose_file(
                        file_path,
                        &by_file[file_path],
                        content,
                    )))
                },
                |file_path, prepared| -> Result<()> {
                    if !file_path.exists() {
                        return Ok(());
                    }
                    // An alias may have been read during a preceding write. Retry
                    // speculative read errors only once the coordinator reaches it.
                    let prepared = prepared.or_else(|_| -> Result<_> {
                        if !file_path.exists() {
                            return Ok(None);
                        }
                        Ok(Some(Self::prepare_loose_file(
                            file_path,
                            &by_file[file_path],
                            std::fs::read_to_string(file_path)?,
                        )))
                    })?;
                    let Some(mut prepared) = prepared else {
                        return Ok(());
                    };
                    // Earlier groups may alias this file (including hard links).
                    // Reprepare against their committed bytes, as a serial run would.
                    let current = std::fs::read_to_string(file_path)?;
                    if current != prepared.source {
                        prepared =
                            Self::prepare_loose_file(file_path, &by_file[file_path], current);
                    }
                    if let Some(output) = prepared.output {
                        std::fs::write(file_path, output)?;
                        strings_written += prepared.written;
                        files_modified += 1;
                        files_written.push(file_path.clone());
                    }
                    Ok(())
                },
            )?;
        } else {
            for file_path in &file_order {
                let file_entries = &by_file[file_path];
                if !file_path.exists() {
                    continue;
                }
                let content = std::fs::read_to_string(file_path)?;
                let prepared = Self::prepare_loose_file(file_path, file_entries, content);
                if let Some(output) = prepared.output {
                    std::fs::write(file_path, output)?;
                    strings_written += prepared.written;
                    files_modified += 1;
                    files_written.push(file_path.clone());
                    // The compiled `.rpyc` stays, here and in every other mode:
                    // it holds the checksum of its script, so Ren'Py compiles a
                    // changed one again, and uses the old file to keep saves valid.
                }
            }
        }

        let loose_written = strings_written;
        let loose_no_translation = loose_entries
            .iter()
            .filter(|entry| entry.translation.is_none())
            .count();
        let loose_identity = loose_entries
            .iter()
            .filter(|entry| entry.translation.as_deref() == Some(entry.source.as_str()))
            .count();
        let loose_unmatched = loose_entries
            .len()
            .saturating_sub(loose_written + loose_no_translation + loose_identity);
        let mut strings_skipped = loose_entries.len().saturating_sub(loose_written);
        let mut skip_reasons = std::collections::BTreeMap::new();
        if loose_no_translation > 0 {
            skip_reasons.insert("untranslated".to_string(), loose_no_translation);
        }
        if loose_identity > 0 {
            skip_reasons.insert("unchanged".to_string(), loose_identity);
        }
        if loose_unmatched > 0 {
            skip_reasons.insert("source_changed".to_string(), loose_unmatched);
        }

        if let Some(r) = rpa_report {
            files_modified += r.files_modified;
            strings_written += r.strings_written;
            strings_skipped += r.strings_skipped;
            warnings.extend(r.warnings);
            files_written.extend(r.files_written);
            for (reason, count) in r.skip_reasons {
                *skip_reasons.entry(reason).or_default() += count;
            }
        }
        if let Some(r) = rpyc_report {
            files_modified += r.files_modified;
            strings_written += r.strings_written;
            strings_skipped += r.strings_skipped;
            warnings.extend(r.warnings);
            files_written.extend(r.files_written);
            for (reason, count) in r.skip_reasons {
                *skip_reasons.entry(reason).or_default() += count;
            }
        }

        Ok(InjectionReport {
            skip_reasons,
            files_modified,
            strings_written,
            strings_skipped,
            warnings,
            files_written,
        })
    }

    fn add_needs_original_scripts(&self) -> bool {
        true
    }

    fn inject_add(
        &self,
        path: &Path,
        lang: &str,
        entries: &[StringEntry],
    ) -> Result<InjectionReport> {
        use std::collections::HashMap;

        let game_dir = if path.is_dir() {
            Self::find_game_dir(path).unwrap_or_else(|| path.join("game"))
        } else if path.extension().is_some_and(|ext| ext == "rpyc") {
            Self::compiled_game_dir(path).to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };

        let code = lang;
        let lang = &renpy_language(code);
        if has_foreign_script(&game_dir.join("tl").join(lang)) {
            return Err(locust_core::error::LocustError::InjectionError(format!(
                "This game already has its own translation in game/tl/{lang}. \
                 Locust does not write over it: use Replace or Direct mode. \
                 If only .rpyc files of an undone translation are there, delete them."
            )));
        }
        let tl_dir = game_dir.join("tl").join(lang);
        std::fs::create_dir_all(&tl_dir)?;

        // Group dialogue entries by source .rpy filename.
        // Each source file gets a corresponding tl/<lang>/<filename>.rpy with
        // `translate <lang> <label>_<hash>:` blocks (Ren'Py's proper translation format).
        let mut by_file: HashMap<String, Vec<(&StringEntry, Vec<String>)>> = HashMap::new();
        let mut tl_names: HashMap<String, String> = HashMap::new();
        let mut string_entries: Vec<&StringEntry> = Vec::new();
        let mut strings_written = 0;
        let mut skip_reasons = std::collections::BTreeMap::new();
        let mut skip = |reason: &str| *skip_reasons.entry(reason.to_string()).or_default() += 1;
        let mut files_written: Vec<PathBuf> = Vec::new();

        // Reserve IDs in script order before filtering translations. Otherwise
        // a missing/unchanged translation renumbers all later repeated lines.
        let mut scripts = HashMap::new();
        let mut dialogue_entries: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry
                    .tags
                    .iter()
                    .any(|tag| tag == "dialogue" || tag == "scroll_text" || tag == "menu")
                    && renpy_add_label(entry).is_some()
                    && renpy_add_stored_say_parts(entry).is_some_and(|(prefix, suffix)| {
                        plain_say_parts(prefix, suffix)
                            || say_parts_in_script(entry, prefix, suffix, &game_dir, &mut scripts)
                    })
                    && (!entry.metadata.contains_key(SAY_ID_KEY)
                        || renpy_add_say_id(entry).is_some())
                    && renpy_add_tl_file_name(entry).is_some()
                    && renpy_add_group(entry).is_some()
            })
            .collect();
        dialogue_entries.sort_by_cached_key(|(_, entry)| {
            (
                entry.file_path.to_string_lossy().replace('\\', "/"),
                renpy_add_line_number(entry),
            )
        });
        // An explicit `id` clause is the block ID. Ren'Py reserves every one
        // before numbering, so a line whose hash equals it takes `_1`.
        let mut allocated: HashMap<String, usize> = dialogue_entries
            .iter()
            .filter_map(|(_, entry)| renpy_add_say_id(entry))
            .map(|id| (id.to_string(), 1))
            .collect();
        let mut dialogue_ids = HashMap::new();
        let says_only = renpy_digest_says_only(&game_dir);
        for (index, entry) in dialogue_entries {
            let label = renpy_add_label(entry).unwrap();
            let (prefix, suffix) = renpy_add_say_parts(entry);
            // A monologue is one say per paragraph, numbered in order.
            let group = renpy_add_group(entry).unwrap_or_default();
            let ids: Vec<String> = renpy_add_paragraphs(entry)
                .into_iter()
                .enumerate()
                .map(|(position, paragraph)| {
                    let mut code = String::new();
                    if position == 0 && !says_only {
                        for statement in &group {
                            code.push_str(statement);
                            code.push_str("\r\n");
                        }
                    }
                    code.push_str(&renpy_add_say_line(
                        prefix,
                        &canonical_say_string(paragraph),
                        suffix,
                    ));
                    match renpy_add_say_id(entry) {
                        Some(id) => id.to_string(),
                        None => renpy_numbered_translation_id(
                            renpy_translation_id(label, &code),
                            &mut allocated,
                        ),
                    }
                })
                .collect();
            dialogue_ids.insert(index, ids);
        }

        // Files that can hold translations that are not here any more.
        let mut without_text = std::collections::BTreeSet::<String>::new();
        for (index, entry) in entries.iter().enumerate() {
            if let Some(reason) = nothing_to_write(entry) {
                skip(reason);
                if dialogue_ids.contains_key(&index) {
                    without_text.extend(renpy_add_tl_file_name(entry));
                } else {
                    without_text.insert("locust_strings.rpy".into());
                }
                continue;
            }

            // Dialogue entries (with known label) go into per-file translate blocks.
            if let Some(translation_ids) = dialogue_ids.remove(&index) {
                let filename = renpy_add_tl_file_name(entry).unwrap_or_default();
                // Windows and macOS ignore case in file names: an archived
                // `Story.rpy` and a loose `story.rpy` share one tl file, or the
                // second write would replace the first. Elsewhere they stay
                // two files, as earlier runs wrote them.
                let key = if cfg!(any(windows, target_os = "macos")) {
                    filename.to_lowercase()
                } else {
                    filename.clone()
                };
                let filename = tl_names.entry(key).or_insert(filename).clone();
                by_file
                    .entry(filename)
                    .or_default()
                    .push((entry, translation_ids));
            } else {
                // UI labels, ui_label entries, and dialogue without known label
                // go into a strings block
                string_entries.push(entry);
            }
        }

        // Generate one .rpy file per source file with proper translate blocks
        let mut file_groups: Vec<_> = by_file.iter_mut().collect();
        file_groups.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (filename, file_entries) in file_groups {
            file_entries.sort_by_cached_key(|(entry, _)| {
                (
                    entry.file_path.to_string_lossy().replace('\\', "/"),
                    renpy_add_line_number(entry),
                )
            });
            let mut lines = Vec::new();
            lines.push("# Auto-generated by Locust — Ren'Py translation file.".to_string());
            lines.push("# Format: `translate <lang> <label>_<md5(code + CRLF)[:8]>:`".to_string());
            lines.push(String::new());

            for (entry, translation_ids) in file_entries {
                let translation = entry.translation.as_ref().unwrap();
                let (prefix, suffix) = renpy_add_say_parts(entry);
                // Extract line number from entry ID (format: filename.rpy#N)
                let line_num = renpy_add_line_number(entry);
                let paragraphs = renpy_add_paragraphs(entry);
                // A monologue's translated paragraphs fill its blocks in
                // order. When their count differs, the first block says them
                // all and the others say nothing.
                let translated = if paragraphs.len() > 1 {
                    monologue_paragraphs(translation)
                } else {
                    vec![translation.clone()]
                };

                for (position, (paragraph, translation_id)) in
                    paragraphs.iter().zip(translation_ids.iter()).enumerate()
                {
                    // Use the same canonical code for the ID and original
                    // comment. Statements grouped into the first block (a
                    // `voice` line) are repeated, or the voice would not play.
                    let group: Vec<&str> = if position == 0 {
                        renpy_add_group(entry).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let orig_line =
                        renpy_add_say_line(prefix, &canonical_say_string(paragraph), suffix);
                    let said: &[String] = if translated.len() == paragraphs.len() {
                        std::slice::from_ref(&translated[position])
                    } else if position == 0 {
                        &translated
                    } else {
                        &[]
                    };

                    lines.push(format!("# game/{}:{}", filename, line_num));
                    lines.push(format!("translate {} {}:", lang, translation_id));
                    lines.push(String::new());
                    for statement in &group {
                        lines.push(format!("    # {statement}"));
                    }
                    lines.push(format!("    # {}", orig_line));
                    for statement in &group {
                        lines.push(format!("    {statement}"));
                    }
                    for text in said {
                        // The translated statement keeps every clause, as
                        // Ren'Py's own template does: attributes still change
                        // the sprite, `with` still runs its transition.
                        let safe_trans = format!("\"{}\"", escape_script_literal(text, false));
                        lines.push(format!(
                            "    {}",
                            renpy_add_say_line(prefix, &safe_trans, suffix)
                        ));
                    }
                    if said.is_empty() {
                        lines.push("    pass".to_string());
                    }
                    lines.push(String::new());
                }

                strings_written += 1;
            }

            let tl_file = tl_dir.join(filename);
            std::fs::write(&tl_file, lines.join("\n"))?;
            files_written.push(tl_file);
        }

        // Generate strings block for UI labels and entries without known labels
        if !string_entries.is_empty() {
            let mut lines = Vec::new();
            lines.push("# Auto-generated by Locust — UI strings translation".to_string());
            lines.push(String::new());
            lines.push(format!("translate {} strings:", lang));
            lines.push(String::new());

            let mut seen_sources: HashMap<String, &str> = HashMap::new();
            for entry in &string_entries {
                let translation = entry.translation.as_ref().unwrap();
                // Rows from .rpy files keep their script escapes; compiled
                // rows hold decoded text and need Ren'Py's full quoting.
                let compiled = entry.tags.iter().any(|tag| tag == "rpyc");
                let escaped_source = if compiled {
                    renpy_quote_unicode(&entry.source)
                } else {
                    escape_inner_quotes(&entry.source)
                };
                // A script literal never ends in an odd run of backslashes (it
                // would escape its own closing quote) or holds a line break;
                // only a crafted database row does. Ren'Py's lexer skips a CR
                // inside a string without ending a pending escape, so `x\<CR>"`
                // would close the string early and run what follows.
                let trailing_slashes = escaped_source
                    .chars()
                    .rev()
                    .take_while(|&c| c == '\\')
                    .count();
                if trailing_slashes % 2 == 1
                    || (!compiled && entry.source.contains(|c: char| c.is_control() && c != '\t'))
                {
                    skip("unsupported");
                    continue;
                }
                // Ren'Py keys the table on the string it reads back from this
                // line, and a second identical `old` stops the game at load.
                // A .rpy row and a compiled row can write the same line.
                // Dedupe on the text Ren'Py reads: `'It\'s'` and `"It's"` are
                // one key.
                let key = if compiled {
                    entry.source.clone()
                } else {
                    decode_say_literal(&entry.source)
                };
                if let Some(written) = seen_sources.get(&key) {
                    // The first row translates this one too.
                    if written == translation {
                        strings_written += 1;
                    } else {
                        skip("duplicate");
                    }
                    continue;
                }
                seen_sources.insert(key, translation);
                let escaped_translation = if compiled {
                    renpy_quote_unicode(translation)
                } else {
                    escape_renpy_literal(translation, false)
                };
                lines.push(format!("    old \"{}\"", escaped_source));
                lines.push(format!("    new \"{}\"", escaped_translation));
                lines.push(String::new());
                strings_written += 1;
            }

            let tl_file = tl_dir.join("locust_strings.rpy");
            std::fs::write(&tl_file, lines.join("\n"))?;
            files_written.push(tl_file);
        }

        // `Story.rpy` and `story.rpy` can be one file.
        let lower_name = |file: &PathBuf| {
            let name = file.file_name().unwrap_or_default();
            name.to_string_lossy().to_lowercase()
        };
        let written: Vec<String> = files_written.iter().map(lower_name).collect();
        without_text
            .retain(|name| !written.contains(&name.to_lowercase()) && tl_dir.join(name).exists());

        // Create locust_languages.rpy with an in-game language picker.
        let langs_file_content = build_language_picker_script(&game_dir, lang);
        let langs_file = game_dir.join("locust_languages.rpy");
        std::fs::write(&langs_file, langs_file_content)?;
        files_written.push(langs_file);

        // The picker had another name in old versions. An injection cannot
        // delete a file, so the script is left without statements.
        let old_picker = game_dir.join("locust_language.rpy");
        if std::fs::read_to_string(&old_picker)
            .is_ok_and(|text| text.to_lowercase().contains("locust"))
        {
            std::fs::write(
                &old_picker,
                "# Auto-generated by Locust: replaced by locust_languages.rpy\n",
            )?;
            files_written.push(old_picker);
        }

        if code != lang {
            retire_language_folder(&game_dir.join("tl").join(code), lang, &mut files_written)?;
        }
        let old_files = (!without_text.is_empty()).then(|| {
            let names: Vec<_> = without_text.iter().take(5).map(String::as_str).collect();
            let more = if without_text.len() > names.len() {
                ", …"
            } else {
                ""
            };
            format!(
                "game/tl/{lang} has files of an earlier injection with lines that have no \
                 translation in this project: {}{more}. The game still shows the old \
                 translations. Restore the backup of that injection if you do not want them.",
                names.join(", "),
            )
        });
        let warnings = unreadable_language_folders(&game_dir)
            .into_iter()
            .map(|name| {
                format!(
                    "Ren'Py cannot read the scripts in game/tl/{name}, so the game may not start. \
                     If Locust added that language, inject it again with this version."
                )
            })
            .chain(old_files)
            .collect();

        Ok(InjectionReport {
            files_modified: by_file.len() + 1,
            strings_written,
            strings_skipped: skip_reasons.values().sum(),
            skip_reasons,
            warnings,
            files_written,
        })
    }
}

/// Why a row has nothing to write.
fn nothing_to_write(entry: &StringEntry) -> Option<&'static str> {
    match entry.translation.as_deref() {
        None => Some("untranslated"),
        Some(text) if text.trim().is_empty() => Some("untranslated"),
        Some(text) if text == entry.source => Some("unchanged"),
        Some(_) => None,
    }
}

fn script_name(script: &Path) -> std::borrow::Cow<'_, str> {
    script.file_name().unwrap_or_default().to_string_lossy()
}

/// The names that Ren'Py takes after `translate`.
fn is_renpy_name(name: &str) -> bool {
    const KEYWORDS: [&str; 21] = [
        "as",
        "at",
        "behind",
        "call",
        "expression",
        "hide",
        "if",
        "in",
        "image",
        "init",
        "jump",
        "menu",
        "onlayer",
        "python",
        "return",
        "scene",
        "show",
        "with",
        "while",
        "zorder",
        "transform",
    ];
    let word = |c: char| c == '_' || c.is_ascii_alphanumeric() || c >= '\u{a0}';
    name.chars().all(word)
        && !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && !KEYWORDS.contains(&name)
}

/// `pt-BR` as Ren'Py can read it: with a hyphen, the game does not start.
fn renpy_language(code: &str) -> String {
    let name = code.replace('-', "_");
    if is_renpy_name(&name) {
        name
    } else {
        format!("lang_{name}")
    }
}

fn is_generated_script(file: &Path) -> bool {
    std::fs::read_to_string(file).is_ok_and(|text| text.starts_with("# Auto-generated by Locust"))
}

/// Whether a language folder came with the game: it has scripts, also when only
/// compiled, and none by Locust.
fn has_foreign_script(folder: &Path) -> bool {
    let (mut foreign, mut compiled, mut undone) = (false, false, false);
    for file in walkdir::WalkDir::new(folder).into_iter().flatten() {
        let file = file.path();
        match file.extension().and_then(|ext| ext.to_str()) {
            // Locust made the folder; the author may have added fonts to it.
            Some("rpy") if is_generated_script(file) => return false,
            Some("rpy") => foreign = true,
            // The game compiled it; undoing the translation left the compiled files there.
            Some("rpyc") if file.ends_with("locust_strings.rpyc") => undone = true,
            Some("rpyc") if !file.with_extension("rpy").exists() => compiled = true,
            _ => {}
        }
    }
    foreign || (compiled && !undone)
}

/// Earlier versions wrote `tl/pt-BR`, which stops the game. Its files belong to
/// the recorded injection and cannot be deleted here, so they lose their content.
fn retire_language_folder(folder: &Path, lang: &str, written: &mut Vec<PathBuf>) -> Result<()> {
    let Ok(files) = std::fs::read_dir(folder) else {
        return Ok(());
    };
    let mut files: Vec<PathBuf> = files.flatten().map(|file| file.path()).collect();
    files.sort();
    for file in files {
        if file.extension().is_some_and(|ext| ext == "rpy") && is_generated_script(&file) {
            let text = format!("# Auto-generated by Locust: this language is in tl/{lang} now.\n");
            std::fs::write(&file, text)?;
            written.push(file);
        }
    }
    Ok(())
}

/// Folders of `tl/` with a `translate` statement for their own name when that
/// is not a name for Ren'Py.
fn unreadable_language_folders(game_dir: &Path) -> Vec<String> {
    let Ok(folders) = std::fs::read_dir(game_dir.join("tl")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = folders
        .flatten()
        .filter_map(|folder| {
            let name = folder.file_name().into_string().ok()?;
            let statement = format!("translate {name} ");
            let broken = !is_renpy_name(&name)
                && std::fs::read_dir(folder.path())
                    .ok()?
                    .flatten()
                    .filter(|file| file.path().extension().is_some_and(|ext| ext == "rpy"))
                    .filter_map(|file| std::fs::read_to_string(file.path()).ok())
                    .any(|text| text.lines().any(|line| line.starts_with(&statement)));
            broken.then_some(name)
        })
        .collect();
    names.sort();
    names
}

/// Build a Ren'Py script that adds an in-game language picker.
/// Scans game/tl/ for available language folders and creates a picker screen
/// accessible from the main menu and game menu (preferences).
fn build_language_picker_script(game_dir: &Path, just_added_lang: &str) -> String {
    // Scan tl/ for available languages
    let tl_dir = game_dir.join("tl");
    let mut langs: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&tl_dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_dir() {
                    if let Some(name) = entry.file_name().to_str() {
                        // Skip the "None" pseudo-directory and names that are no language
                        if is_renpy_name(name) && name != "None" {
                            langs.push(name.to_string());
                        }
                    }
                }
            }
        }
    }
    // Ensure the just-added language is included (tl/<lang>/ might not be created yet)
    if !langs.iter().any(|l| l == just_added_lang) {
        langs.push(just_added_lang.to_string());
    }
    langs.sort();
    langs.dedup();

    // Human-readable language names
    fn lang_name(code: &str) -> &str {
        match code {
            "es" => "Español",
            "en" => "English",
            "ja" => "日本語",
            "zh-CN" | "zh_CN" | "zhCN" => "简体中文",
            "zh-TW" | "zh_TW" | "zhTW" => "繁體中文",
            "ko" => "한국어",
            "fr" => "Français",
            "de" => "Deutsch",
            "it" => "Italiano",
            "pt" => "Português",
            "pt-BR" | "pt_BR" | "ptBR" => "Português BR",
            "ru" => "Русский",
            "nl" => "Nederlands",
            "pl" => "Polski",
            "tr" => "Türkçe",
            "ar" => "العربية",
            "vi" => "Tiếng Việt",
            "th" => "ไทย",
            "id" => "Bahasa Indonesia",
            other => other,
        }
    }

    let mut buttons = String::new();
    // Original language button (None = use original game language)
    buttons.push_str(
        "            textbutton \"Original\" action Language(None) xalign 0.5 text_size 22\n",
    );
    for code in &langs {
        let name = lang_name(code);
        buttons.push_str(&format!(
            "            textbutton \"{}\" action Language(\"{}\") xalign 0.5 text_size 22\n",
            name.replace('"', "\\\""),
            code.replace('"', "\\\"")
        ));
    }

    format!(
        r##"# Auto-generated by Locust — adds an in-game language picker.
# Players can change language via the floating button on the main menu,
# or from the preferences screen.

screen locust_language_picker():
    modal True
    zorder 200
    frame:
        align (0.5, 0.5)
        background "#000000dd"
        padding (40, 30)
        xmaximum 500
        vbox:
            spacing 10
            text "Language / Idioma" xalign 0.5 size 28 color "#ffffff"
            null height 15
{}            null height 15
            textbutton "Close / Cerrar" action Hide("locust_language_picker") xalign 0.5 text_size 20

screen locust_language_button():
    zorder 150
    textbutton "Language" action Show("locust_language_picker"):
        xalign 1.0
        yalign 0.0
        xoffset -20
        yoffset 20
        text_size 18
        background "#00000088"
        padding (12, 6)

# Show the language button on the main menu and in the preferences
init python:
    config.after_load_callbacks = getattr(config, "after_load_callbacks", [])

    def _locust_show_lang_button():
        try:
            if renpy.get_screen("main_menu") or renpy.get_screen("preferences"):
                if not renpy.get_screen("locust_language_button"):
                    renpy.show_screen("locust_language_button")
            else:
                if renpy.get_screen("locust_language_button"):
                    renpy.hide_screen("locust_language_button")
        except Exception:
            pass

    config.interact_callbacks.append(_locust_show_lang_button)
"##,
        buttons
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn revision_refuses_mutated_original_before_retargeting_renpy() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("script.rpy");
        let original = dir.path().join("original.rpy");
        let source = "label start:\n    \"Hello traveler\"\n";
        std::fs::write(&current, source).unwrap();
        std::fs::write(&original, source).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = RenPyPlugin::extract_file(&current).unwrap();
        assert_eq!(entries.len(), 1);
        let expected_source = entries[0].source.clone();
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        std::fs::write(&current, "label start:\n    \"Primera traducción\"\n").unwrap();
        for changed in [
            Some("label start:\n    \"Other traveler\"\n"),
            Some("label start:\n    \"Longer changed original\"\n"),
            Some("label start:\n    \"X\"\n"),
            None,
        ] {
            match changed {
                Some(text) => std::fs::write(&original, text).unwrap(),
                None => std::fs::remove_file(&original).unwrap(),
            }
            assert!(plugin
                .prepare_revision_entries(&mut entries, &originals)
                .is_err());
            assert_eq!(entries[0].source, expected_source);
            assert_eq!(
                std::fs::read_to_string(&current).unwrap(),
                "label start:\n    \"Primera traducción\"\n"
            );
        }
        std::fs::write(&original, source).unwrap();
        plugin
            .prepare_revision_entries(&mut entries, &originals)
            .unwrap();
        assert_eq!(entries[0].source, "Primera traducción");
    }

    #[test]
    fn direct_revision_preserves_other_lines_and_handles_quoted_text_and_identity() {
        let game = tempfile::tempdir().unwrap();
        let backup = tempfile::tempdir().unwrap();
        let current = game.path().join("script.rpy");
        let original = backup.path().join("script.rpy");
        let content = "label start:\n    \"Hello traveler\"\n    \"Hello traveler\"\n    return\n";
        std::fs::write(&current, content).unwrap();
        std::fs::write(&original, content).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = RenPyPlugin::extract_file(&current).unwrap();
        assert_eq!(entries.len(), 2);
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        entries[0].translation = Some("Primera frase".into());
        entries[1].translation = Some("Dijo \"hola\".".into());
        assert_eq!(
            plugin
                .inject(game.path(), &entries)
                .unwrap()
                .strings_written,
            2
        );
        let mut revised = vec![entries[1].clone()];
        revised[0].translation = Some("Frase corregida".into());
        plugin
            .prepare_revision_entries(&mut revised, &originals)
            .unwrap();
        assert_eq!(
            plugin
                .inject(game.path(), &revised)
                .unwrap()
                .strings_written,
            1
        );
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "label start:\n    \"Primera frase\"\n    \"Frase corregida\"\n    return\n"
        );
        let mut revert = vec![entries[1].clone()];
        revert[0].translation = Some(revert[0].source.clone());
        plugin
            .prepare_revision_entries(&mut revert, &originals)
            .unwrap();
        assert_eq!(
            plugin.inject(game.path(), &revert).unwrap().strings_written,
            1
        );
        let expected = "label start:\n    \"Primera frase\"\n    \"Hello traveler\"\n    return\n";
        assert_eq!(std::fs::read_to_string(&current).unwrap(), expected);
        let mut fresh = RenPyPlugin::extract_file(&current).unwrap();
        for entry in &mut fresh {
            entry.translation = Some(entry.source.clone());
        }
        plugin
            .prepare_revision_entries(&mut fresh, &originals)
            .unwrap();
        assert_eq!(
            plugin.inject(game.path(), &fresh).unwrap().strings_written,
            0
        );
        assert_eq!(std::fs::read_to_string(&current).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(original).unwrap(), content);

        let mut mixed = entries.clone();
        mixed[0].source = "Unknown original".into();
        mixed[0].translation = Some("Debe omitirse".into());
        mixed[1].translation = Some("Cambio permitido".into());
        plugin
            .prepare_revision_entries(&mut mixed, &originals)
            .unwrap();
        let report = plugin.inject(game.path(), &mixed).unwrap();
        assert_eq!(report.strings_written, 1);
        assert_eq!(report.skip_reasons.get("source_changed"), Some(&1));
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "label start:\n    \"Primera frase\"\n    \"Cambio permitido\"\n    return\n"
        );
    }

    #[test]
    fn direct_revision_rewrites_a_monologue_again() {
        let game = tempfile::tempdir().unwrap();
        let backup = tempfile::tempdir().unwrap();
        let current = game.path().join("script.rpy");
        let original = backup.path().join("script.rpy");
        let content = "label start:\n    e \"\"\"Uno.\n\n    Dos.\"\"\" with fade\n    return\n";
        std::fs::write(&current, content).unwrap();
        std::fs::write(&original, content).unwrap();
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        let plugin = RenPyPlugin::new();
        let mut entries = RenPyPlugin::extract_file(&current).unwrap();
        assert_eq!(entries.len(), 1);
        entries[0].translation = Some("A.\n\nB.".into());
        assert_eq!(
            plugin
                .inject(game.path(), &entries)
                .unwrap()
                .strings_written,
            1
        );

        let mut revised = entries.clone();
        revised[0].translation = Some("C.".into());
        plugin
            .prepare_revision_entries(&mut revised, &originals)
            .unwrap();
        assert_eq!(
            plugin
                .inject(game.path(), &revised)
                .unwrap()
                .strings_written,
            1
        );
        assert_eq!(
            std::fs::read_to_string(&current).unwrap(),
            "label start:\n    e \"\"\"C.\"\"\" with fade\n\n\n    return\n"
        );

        let mut revert = entries.clone();
        revert[0].translation = Some(revert[0].source.clone());
        plugin
            .prepare_revision_entries(&mut revert, &originals)
            .unwrap();
        assert_eq!(
            plugin.inject(game.path(), &revert).unwrap().strings_written,
            1
        );
        assert_eq!(std::fs::read_to_string(&current).unwrap(), content);
    }

    /// The names of the save pages in Ren'Py's own template share one line.
    #[test]
    fn every_marked_text_of_a_line_is_a_row() {
        let line = "    use pages(pattern=_(\"Page {}\"), auto=_('Auto'), quick=__(\"Quick\"))";
        let equal = "    use ask(yes=_(\"Right\"), no=_(\"Right\"))";
        let content = format!("screen saves():\n{line}\n{equal}\n");
        let game = tempfile::tempdir().unwrap();
        let backup = tempfile::tempdir().unwrap();
        let current = game.path().join("script.rpy");
        let original = backup.path().join("script.rpy");
        fs::write(&current, &content).unwrap();
        fs::write(&original, &content).unwrap();
        let mut entries = RenPyPlugin::extract_file(&current).unwrap();
        let rows: Vec<(&str, &str)> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.source.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("script.rpy#2", "Page {}"),
                ("script.rpy#2.2", "Auto"),
                ("script.rpy#2.3", "Quick"),
                ("script.rpy#3", "Right"),
                ("script.rpy#3.2", "Right"),
            ]
        );

        // A translation can be equal to the next text of the line.
        for (entry, text) in entries
            .iter_mut()
            .zip(["Auto", "Quick", "Rápido", "Sí", "Sí"])
        {
            entry.translation = Some(text.into());
        }
        let first = "    use pages(pattern=_(\"Auto\"), auto=_('Quick'), quick=__(\"Rápido\"))";
        let equal = "    use ask(yes=_(\"Sí\"), no=_(\"Sí\"))";
        let translated = format!("screen saves():\n{first}\n{equal}\n");
        let plugin = RenPyPlugin::new();
        let report = plugin.inject(game.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 5, "{report:?}");
        assert_eq!(fs::read_to_string(&current).unwrap(), translated);

        // A second injection knows the texts of the first.
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        let mut revised = entries.clone();
        revised[1].translation = Some("Solo".into());
        revised[4].translation = Some("Claro".into());
        plugin
            .prepare_revision_entries(&mut revised, &originals)
            .unwrap();
        plugin.inject(game.path(), &revised).unwrap();
        assert_eq!(
            fs::read_to_string(&current).unwrap(),
            translated
                .replace("'Quick'", "'Solo'")
                .replace("no=_(\"Sí\")", "no=_(\"Claro\")")
        );

        // The same script inside an archive.
        let packed = tempfile::tempdir().unwrap();
        fs::create_dir(packed.path().join("game")).unwrap();
        let archive = build_rpa(&[("packed.rpy", content.into_bytes())]);
        fs::write(packed.path().join("game/scripts.rpa"), archive).unwrap();
        let mut rows = plugin.extract(packed.path()).unwrap();
        assert_eq!(rows.len(), 5);
        for (row, entry) in rows.iter_mut().zip(&entries) {
            row.translation = entry.translation.clone();
        }
        let report = plugin.inject(packed.path(), &rows).unwrap();
        assert_eq!(report.strings_written, 5, "{report:?}");
        assert_eq!(
            fs::read_to_string(packed.path().join("game/packed.rpy")).unwrap(),
            translated
        );
    }

    #[test]
    fn revision_does_not_retarget_a_changed_script_statement() {
        let game = tempfile::tempdir().unwrap();
        let backup = tempfile::tempdir().unwrap();
        let current = game.path().join("script.rpy");
        let original = backup.path().join("script.rpy");
        let content = "label start:\n    \"Hello traveler\"\n";
        std::fs::write(&current, content).unwrap();
        std::fs::write(&original, content).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = RenPyPlugin::extract_file(&current).unwrap();
        entries[0].translation = Some("Texto corregido".into());
        let changed = "label start:\n    narrator \"Texto previo\"\n";
        std::fs::write(&current, changed).unwrap();
        plugin
            .prepare_revision_entries(
                &mut entries,
                &HashMap::from([(
                    current.clone(),
                    RevisionOriginal::capture(&original).unwrap(),
                )]),
            )
            .unwrap();
        assert_eq!(
            plugin
                .inject(game.path(), &entries)
                .unwrap()
                .strings_written,
            0
        );
        assert_eq!(std::fs::read_to_string(current).unwrap(), changed);
    }

    use super::*;
    use std::fs;

    /// Minimal protocol-2 pickle: PROTO 2, two BINUNICODE payloads, STOP.
    fn tiny_pickle(strings: &[&str]) -> Vec<u8> {
        let mut p = vec![0x80, 0x02];
        for s in strings {
            p.push(b'X');
            p.extend_from_slice(&(s.len() as u32).to_le_bytes());
            p.extend_from_slice(s.as_bytes());
            p.push(b'q'); // BINPUT
            p.push(0);
        }
        p.push(b'.');
        p
    }

    /// Same shape as `tiny_pickle`, but with a large compressible filler string
    /// inserted first so the DECOMPRESSED pickle size can be pushed above or
    /// below `MAX_PICKLE_SIZE` independent of the real payload. The filler is
    /// built from a non-alphabetic byte so `is_renpy_dialogue_like` always
    /// rejects it — it can never show up in `harvest_rpyc_strings` results,
    /// so assertions on the real strings stay exact.
    fn tiny_pickle_padded(filler_len: usize, strings: &[&str]) -> Vec<u8> {
        let mut p = vec![0x80, 0x02];
        let filler = vec![b'0'; filler_len];
        p.push(b'X');
        p.extend_from_slice(&(filler.len() as u32).to_le_bytes());
        p.extend_from_slice(&filler);
        p.push(b'q');
        p.push(0);
        for s in strings {
            p.push(b'X');
            p.extend_from_slice(&(s.len() as u32).to_le_bytes());
            p.extend_from_slice(s.as_bytes());
            p.push(b'q'); // BINPUT
            p.push(0);
        }
        p.push(b'.');
        p
    }

    /// Wrap a raw pickle byte stream into a minimal `RENPY RPC2` container with
    /// a single slot-1 entry, matching what `harvest_rpyc_strings` expects.
    fn wrap_pickle_as_rpyc(pickle: &[u8]) -> Vec<u8> {
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(pickle, 6);
        let mut blob = b"RENPY RPC2".to_vec();
        let header_end = blob.len() + 24; // one slot entry + terminator
        blob.extend_from_slice(&1u32.to_le_bytes());
        blob.extend_from_slice(&(header_end as u32).to_le_bytes());
        blob.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        blob.extend_from_slice(&[0u8; 12]); // terminator triplet
        blob.extend_from_slice(&compressed);
        blob
    }

    fn tiny_rpyc(strings: &[&str]) -> Vec<u8> {
        wrap_pickle_as_rpyc(&tiny_pickle(strings))
    }

    fn ast_text(text: &str) -> Vec<u8> {
        let mut p = vec![b'X'];
        p.extend_from_slice(&(text.len() as u32).to_le_bytes());
        p.extend_from_slice(text.as_bytes());
        p
    }

    fn ast_seq(items: Vec<Vec<u8>>, tuple: bool) -> Vec<u8> {
        let mut p = vec![b'('];
        for item in items {
            p.extend(item);
        }
        p.push(if tuple { b't' } else { b'l' });
        p
    }

    fn ast_global(module: &str, class: &str) -> Vec<u8> {
        format!("c{module}\n{class}\n").into_bytes()
    }

    fn ast_object(module: &str, class: &str, fields: Vec<(&str, Vec<u8>)>) -> Vec<u8> {
        let mut p = ast_global(module, class);
        p.extend_from_slice(&[b')', 0x81, b'}', b'(']); // NEWOBJ, dict state
        for (key, value) in fields {
            p.extend(ast_text(key));
            p.extend(value);
        }
        p.extend_from_slice(b"ub"); // SETITEMS, BUILD
        p
    }

    fn ast_expr(source: &str) -> Vec<u8> {
        let mut p = ast_global("renpy.ast", "PyExpr");
        p.extend(ast_text(source));
        p.extend_from_slice(&[0x85, 0x81]); // TUPLE1, NEWOBJ (str subclass)
        p
    }

    fn ast_say(text: &str) -> Vec<u8> {
        ast_object(
            "renpy.ast",
            "Say",
            vec![
                ("who", ast_text("screenInventory")),
                ("what", ast_text(text)),
                ("filename", ast_text("game/script.rpy")),
                (
                    "attributes",
                    ast_seq(vec![ast_text("Background sunset")], false),
                ),
            ],
        )
    }

    fn say_menu_pickle(say: &str, choice: &str) -> Vec<u8> {
        let mut pickle = vec![0x80, 2];
        pickle.extend(ast_seq(
            vec![
                vec![b'}'],
                ast_seq(
                    vec![
                        ast_say(say),
                        ast_object(
                            "renpy.ast",
                            "Menu",
                            vec![(
                                "items",
                                ast_seq(
                                    vec![ast_seq(
                                        vec![ast_text(choice), vec![b'N'], vec![b'N']],
                                        true,
                                    )],
                                    false,
                                ),
                            )],
                        ),
                    ],
                    false,
                ),
            ],
            true,
        ));
        pickle.push(b'.');
        pickle
    }

    #[test]
    fn renpy_8_4_screen_text_keeps_saved_rpyc_ids() {
        // Before Ren'Py 8.4 expressions were read, this script gave s0 Hello
        // and s1 Bye. A screen text equal to a later line is deduplicated and
        // the new one takes the next ID.
        let button = |source: &str| {
            let mut expr = ast_global("renpy.astsupport", "PyExpr");
            expr.push(b'(');
            expr.extend(ast_text(source));
            expr.extend_from_slice(b"tR");
            ast_object(
                "renpy.sl2.slast",
                "SLDisplayable",
                vec![
                    ("name", ast_text("textbutton")),
                    ("positional", ast_seq(vec![expr], false)),
                ],
            )
        };
        let mut pickle = vec![0x80, 2];
        pickle.extend(ast_seq(
            vec![
                ast_say("Hello"),
                button("_('Bye')"),
                button("_('Menu')"),
                ast_say("Bye"),
            ],
            false,
        ));
        pickle.push(b'.');
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("script.rpyc");
        fs::write(&file, wrap_pickle_as_rpyc(&pickle)).unwrap();
        let mut warnings = Vec::new();
        let rows: Vec<_> = RenPyPlugin::extract_rpyc(&file, &file, "script.rpyc", &mut warnings)
            .into_iter()
            .map(|e| (e.id, e.source))
            .collect();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            rows,
            [
                ("script.rpyc#s0".to_owned(), "Hello".to_owned()),
                ("script.rpyc#s1".to_owned(), "Bye".to_owned()),
                ("script.rpyc#s2".to_owned(), "Menu".to_owned()),
            ]
        );
    }

    #[test]
    fn loose_rpyc_detects_compiled_only_game() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(
            game.join("script.rpyc"),
            wrap_pickle_as_rpyc(&say_menu_pickle("Hello!", "Continue")),
        )
        .unwrap();
        assert!(RenPyPlugin::new().detect(root.path()));
    }

    #[test]
    fn loose_rpyc_direct_detection_checks_rpc2_and_legacy_headers() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("script.rpyc");
        let pickle = say_menu_pickle("Hello!", "Continue");
        for bytes in [
            wrap_pickle_as_rpyc(&pickle),
            miniz_oxide::deflate::compress_to_vec_zlib(&pickle, 6),
        ] {
            fs::write(&file, bytes).unwrap();
            assert!(RenPyPlugin::new().detect(&file));
        }
        for bytes in [
            b"unrelated bytes".as_slice(),
            b"RENPY RPC2",
            b"RENPY RPC2\0",
        ] {
            fs::write(&file, bytes).unwrap();
            assert!(!RenPyPlugin::new().detect(&file));
        }
    }

    #[test]
    fn loose_rpyc_discovers_nested_scripts() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("game/sub/deeper");
        fs::create_dir_all(&sub).unwrap();
        let file = sub.join("story.rpyc");
        fs::write(
            &file,
            wrap_pickle_as_rpyc(&say_menu_pickle("¡Hola, viajero!", "Go")),
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        assert!(plugin.detect(root.path()));
        let result = plugin.extract_with_diagnostics(root.path()).unwrap();
        assert!(result.complete, "{:?}", result.warnings);
        assert_eq!(result.entries.len(), 2);
        assert_eq!(result.entries[0].id, "sub/deeper/story.rpyc#s0");
        assert_eq!(result.entries[0].file_path, file);
        assert_eq!(result.entries[0].source, "¡Hola, viajero!");
        assert_eq!(result.entries[1].source, "Go");
    }

    #[test]
    fn loose_rpyc_prefers_only_exact_relative_source_twins() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        for name in ["sub", "other"] {
            fs::create_dir_all(game.join(name)).unwrap();
        }
        for (name, text) in [
            ("sub/exact.rpyc", "Skip exact twin!"),
            ("sub/café.rpyc", "Skip Unicode twin!"),
            ("sub/Case.rpyc", "Keep case mismatch!"),
            ("sub/path.rpyc", "Keep path mismatch!"),
            ("sub/extension.rpyc", "Keep extension mismatch!"),
        ] {
            fs::write(
                game.join(name),
                wrap_pickle_as_rpyc(&say_menu_pickle(text, "Continue")),
            )
            .unwrap();
        }
        for name in [
            "sub/exact.rpy",
            "sub/café.rpy",
            "sub/case.rpy",
            "other/path.rpy",
            "sub/extension.RPY",
        ] {
            fs::write(game.join(name), "\"Source preferred!\"\n").unwrap();
        }
        let plugin = RenPyPlugin::new();
        for path in [root.path(), &game.join("sub/exact.rpyc")] {
            let entries = plugin.extract(path).unwrap();
            assert!(!entries.iter().any(|e| e.source.starts_with("Skip")));
        }
        let entries = plugin.extract(root.path()).unwrap();
        for text in [
            "Source preferred!",
            "Keep case mismatch!",
            "Keep path mismatch!",
            "Keep extension mismatch!",
        ] {
            assert!(entries.iter().any(|e| e.source == text), "{text}");
        }
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.tags.contains(&"rpyc".into()))
                .count(),
            6
        );
    }

    #[test]
    fn loose_rpyc_excludes_translations_generated_and_recovery_files() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        let compiled = wrap_pickle_as_rpyc(&say_menu_pickle("Excluded!", "Continue"));
        let names = [
            "tl/es/story.rpyc",
            "zzz_locust_translate.rpyc",
            "sub/zzz_locust_translate.rpyc",
            "locust_languages.rpyc",
            "locust_language.rpyc",
            ".locust/files/story.rpyc",
            ".locust-injections/files/story.rpyc",
        ];
        for name in names {
            let file = game.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, &compiled).unwrap();
        }
        fs::write(
            game.join("zzz_locust_translate.rpy"),
            "\"Excluded source!\"\n",
        )
        .unwrap();
        // A directory with a script extension is not a script.
        fs::create_dir(game.join("directory.rpyc")).unwrap();
        let plugin = RenPyPlugin::new();
        assert!(!plugin.detect(root.path()));
        let result = plugin.extract_with_diagnostics(root.path()).unwrap();
        assert!(result.complete && result.warnings.is_empty());
        assert!(result.entries.is_empty());
        assert!(plugin
            .extract(&game.join("zzz_locust_translate.rpyc"))
            .unwrap()
            .is_empty());
        assert!(plugin
            .extract(&game.join("tl/es/story.rpyc"))
            .unwrap()
            .is_empty());

        let archive = game.join("scripts.rpa");
        fs::write(
            &archive,
            build_rpa(&[
                ("tl/es/story.rpyc", compiled.clone()),
                ("zzz_locust_translate.rpyc", compiled.clone()),
                (
                    "sub/zzz_locust_translate.rpy",
                    b"\"Excluded source!\"\n".to_vec(),
                ),
                ("story.rpyc", compiled),
            ]),
        )
        .unwrap();
        let entries = plugin.extract(&archive).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .all(|e| e.id.starts_with("scripts.rpa#story.rpyc#s")));
    }

    #[test]
    fn registered_statements_are_not_written_as_says() {
        // A game that registers `phone discussion` makes Ren'Py's parser take
        // every line starting with `phone` for that statement: `phone "x"` in
        // a tl file stops the game at load, and the lines inside the
        // statement's block are read by the game's own parser, which offers
        // them through the strings table.
        let statements = "python early:\n    def parse_phone(l):\n        return None\n    renpy.register_statement(\n        \"phone discussion\",\n        block=True,\n        parse=parse_phone)\n";
        // A string or docstring line that starts with the word is not one.
        let script = "label start:\n    phone discussion \"ruby1\":\n        \"ruby\" \"Can you hear me?\"\n        menu:\n            \"Yes\":\n                \"d\" \"Sure!\"\n    e \"Did you check the\nphone? It rang.\"\n    e \"Hello.\"\ninit python:\n    def f():\n        \"\"\"\nphone docs\n        \"\"\"\n        return 1\nlabel next:\n    e \"Next.\"\n";
        // Both loose; registered in an archive and used by a loose script;
        // used in `archive.rpa`, which is read before the `scripts.rpa` that
        // registers the statement.
        for layout in 0..3 {
            let root = tempfile::tempdir().unwrap();
            let game = root.path().join("game");
            fs::create_dir_all(&game).unwrap();
            if layout == 2 {
                fs::write(
                    game.join("archive.rpa"),
                    build_rpa(&[("script.rpy", script.as_bytes().to_vec())]),
                )
                .unwrap();
            } else {
                fs::write(game.join("script.rpy"), script).unwrap();
            }
            if layout == 0 {
                fs::write(game.join("statements.rpy"), statements).unwrap();
            } else {
                fs::write(
                    game.join("scripts.rpa"),
                    build_rpa(&[("statements.rpy", statements.as_bytes().to_vec())]),
                )
                .unwrap();
            }
            let plugin = RenPyPlugin::new();
            let mut entries = plugin.extract(root.path()).unwrap();
            let label = |text: &str| {
                let entry = entries.iter().find(|e| e.source == text);
                let entry = entry.unwrap_or_else(|| panic!("{layout} {text}: {entries:?}"));
                entry.metadata.contains_key("label")
            };
            for text in ["ruby1", "Can you hear me?", "Sure!"] {
                assert!(!label(text), "{layout} {text}");
            }
            for text in ["Hello.", "Next."] {
                assert!(label(text), "{layout} {text}");
            }
            for entry in &mut entries {
                entry.translation = Some(format!("T {}", entry.source));
            }
            plugin.inject_add(root.path(), "es", &entries).unwrap();
            let tl_dir = game.join("tl/es");
            let tl = fs::read_to_string(tl_dir.join("script.rpy")).unwrap();
            assert!(
                !tl.lines()
                    .any(|line| line.trim_start().starts_with("phone")),
                "{layout}: {tl}"
            );
            for text in ["Hello.", "Next."] {
                assert!(
                    tl.contains(&format!("    e \"T {text}\"\n")),
                    "{layout}: {tl}"
                );
            }
            let strings = fs::read_to_string(tl_dir.join("locust_strings.rpy")).unwrap();
            for text in ["ruby1", "Can you hear me?", "Sure!"] {
                assert!(
                    strings.contains(&format!("    old \"{text}\"\n    new \"T {text}\"\n")),
                    "{text}: {strings}"
                );
            }
        }
    }

    #[test]
    fn registered_statement_scan_stays_linear_on_long_lines() {
        // A line that repeats the call, and one that opens with a long run of
        // blanks, must not be rescanned from its start for every match.
        let calls = "renpy.register_statement('x') ".repeat(100_000);
        let blanks = format!(
            "{}{}",
            " ".repeat(1_000_000),
            "register_statement ".repeat(20_000)
        );
        let started = std::time::Instant::now();
        let mut words = HashSet::new();
        registered_statement_words(&calls, &mut words);
        registered_statement_words(&blanks, &mut words);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
        assert_eq!(words, HashSet::from(["x".to_string()]));
        // Only blanks, or blanks and `renpy.`, may come before the call.
        let script = "init python:\n    renpy.register_statement(\"phone discussion\", parse=p)\n\
                      \tregister_statement(name='call me')\r\n\
                      x = renpy.register_statement('assigned')\n\
                      renpy. register_statement('spaced')\n\
                      renpy.renpy.register_statement('twice')\n";
        let mut words = HashSet::new();
        registered_statement_words(script, &mut words);
        assert_eq!(
            words,
            HashSet::from(["phone".to_string(), "call".to_string()])
        );
    }

    #[test]
    fn same_named_archived_scripts_keep_their_says() {
        // `day1/events.rpy` and `day2/events.rpy` share row ids, so a
        // registered statement on one's line 2 must not move the other's say.
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(&game).unwrap();
        fs::write(
            game.join("scripts.rpa"),
            build_rpa(&[
                (
                    "statements.rpy",
                    b"python early:\n    renpy.register_statement(\"phone discussion\", block=True)\n"
                        .to_vec(),
                ),
                (
                    "day1/events.rpy",
                    b"label one:\n    phone discussion \"k\":\n        \"r\" \"In.\"\n".to_vec(),
                ),
                ("day2/events.rpy", b"label two:\n    e \"Hi.\"\n".to_vec()),
            ]),
        )
        .unwrap();
        let entries = RenPyPlugin::new().extract(root.path()).unwrap();
        let hi = entries.iter().find(|entry| entry.source == "Hi.").unwrap();
        assert!(hi.metadata.contains_key("label"), "{entries:?}");
    }

    #[test]
    fn archived_script_blocks_go_to_a_script_file_ren_py_loads() {
        // A row from a `.rpy` inside an archive keeps the archive as its
        // file_path. Ren'Py loads translation blocks only from `.rpy`/`.rpyc`
        // files (and archives only at the top of the game folder), so the
        // blocks are named after the archived script, not the archive.
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(&game).unwrap();
        fs::write(
            game.join("scripts.rpa"),
            build_rpa(&[(
                "sub/story.rpy",
                b"label start:\n    e \"Hello.\"\n    e \"Bye.\"\n".to_vec(),
            )]),
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(root.path()).unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries
            .iter()
            .all(|entry| entry.file_path.ends_with("scripts.rpa")));
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        let report = plugin.inject_add(root.path(), "es", &entries).unwrap();
        let tl_dir = game.join("tl/es");
        assert!(!tl_dir.join("scripts.rpa").exists());
        let tl = fs::read_to_string(tl_dir.join("story.rpy")).unwrap();
        assert!(
            tl.contains("# game/story.rpy:2\ntranslate es start_"),
            "{tl}"
        );
        assert_eq!(tl.matches("    e \"T\"\n").count(), 2, "{tl}");
        assert!(report
            .files_written
            .iter()
            .all(|path| path.extension().is_some_and(|ext| ext == "rpy")));

        // A loose script whose name differs only in case shares the tl file,
        // so neither group's blocks replace the other's on Windows.
        fs::write(game.join("Story.rpy"), "label other:\n    e \"Loose.\"\n").unwrap();
        fs::remove_dir_all(&tl_dir).unwrap();
        let mut entries = plugin.extract(root.path()).unwrap();
        assert_eq!(entries.len(), 3, "{entries:?}");
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        plugin.inject_add(root.path(), "es", &entries).unwrap();
        let names: Vec<String> = fs::read_dir(&tl_dir)
            .unwrap()
            .map(|file| file.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "locust_strings.rpy")
            .collect();
        let expected_files = if cfg!(any(windows, target_os = "macos")) {
            1
        } else {
            2
        };
        assert_eq!(names.len(), expected_files, "{names:?}");
        let blocks: usize = names
            .iter()
            .map(|name| {
                fs::read_to_string(tl_dir.join(name))
                    .unwrap()
                    .matches("    e \"T\"\n")
                    .count()
            })
            .sum();
        assert_eq!(blocks, 3, "{names:?}");
    }

    #[test]
    fn loose_rpyc_matches_archived_text_tags_and_metadata() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(game.join("sub")).unwrap();
        let (pickle, expected) = typed_ast_fixture();
        let bytes = wrap_pickle_as_rpyc(&pickle);
        fs::write(game.join("sub/story.rpyc"), &bytes).unwrap();
        let archive = game.join("scripts.rpa");
        fs::write(&archive, build_rpa(&[("sub/story.rpyc", bytes)])).unwrap();
        let plugin = RenPyPlugin::new();
        let loose = plugin.extract(&game.join("sub/story.rpyc")).unwrap();
        let archived = plugin.extract(&archive).unwrap();
        assert_eq!(
            loose.iter().map(|e| e.source.as_str()).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(loose.len(), archived.len());
        // Compiled rows carry their node's tag, like their `.rpy` twins (menu
        // captions included): only spoken lines feed the dialogue window.
        let (d, m, u) = ("dialogue", "menu", "ui_label");
        assert_eq!(
            loose.iter().map(|e| e.tags[0].as_str()).collect::<Vec<_>>(),
            [d, d, d, d, m, m, d, u, u, u, u, d, u]
        );
        for (loose, archived) in loose.iter().zip(&archived) {
            assert_eq!(loose.source, archived.source);
            assert_eq!(loose.tags[1], "rpyc");
            assert_eq!(loose.tags, archived.tags);
            assert_eq!(loose.metadata, archived.metadata);
            assert_eq!(loose.context, archived.context);
            assert_eq!(archived.id, format!("scripts.rpa#{}", loose.id));
        }
    }

    #[test]
    fn loose_rpyc_direct_file_extracts_rpc2_and_legacy() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("story.rpyc");
        let pickle = say_menu_pickle("  Hello \\\"friend\\\"!\n", "Sí");
        for bytes in [
            wrap_pickle_as_rpyc(&pickle),
            miniz_oxide::deflate::compress_to_vec_zlib(&pickle, 6),
        ] {
            fs::write(&file, bytes).unwrap();
            let result = RenPyPlugin::new().extract_with_diagnostics(&file).unwrap();
            assert!(result.complete, "{:?}", result.warnings);
            assert!(result.warnings.is_empty());
            assert_eq!(result.entries.len(), 2);
            assert_eq!(result.entries[0].source, "  Hello \\\"friend\\\"!\n");
            assert_eq!(result.entries[1].source, "Sí");
            assert_eq!(result.entries[0].id, "story.rpyc#s0");
            assert_eq!(result.entries[0].file_path, file);
        }
    }

    #[test]
    fn loose_rpyc_protocol5_say_menu_matches_protocol2_fixture() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("story.rpyc");
        let protocol5 = crate::renpy_pickle::tests::protocol5_say_menu_pickle();
        let protocol2 = say_menu_pickle("Hello!", "Continue");
        for pickle in [protocol2.as_slice(), protocol5] {
            fs::write(&file, wrap_pickle_as_rpyc(pickle)).unwrap();
            let result = RenPyPlugin::new().extract_with_diagnostics(&file).unwrap();
            assert!(result.complete, "{:?}", result.warnings);
            assert!(result.warnings.is_empty());
            assert_eq!(result.entries.len(), 2);
            for (i, (entry, expected)) in result
                .entries
                .iter()
                .zip(["Hello!", "Continue"])
                .enumerate()
            {
                assert_eq!(entry.source, expected);
                assert_eq!(entry.id, format!("story.rpyc#s{i}"));
                // `Continue` is a bare caption: tagged menu, as in `.rpy`.
                assert_eq!(entry.tags, [["dialogue", "rpyc"], ["menu", "rpyc"]][i]);
                assert_eq!(entry.file_path, file);
            }
        }
    }

    #[test]
    fn loose_rpyc_malformed_and_unsupported_files_warn_and_are_incomplete() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir(&game).unwrap();
        let bad = game.join("broken.rpyc");
        let plugin = RenPyPlugin::new();
        let mut out_of_bounds = wrap_pickle_as_rpyc(&say_menu_pickle("Hello!", "Continue"));
        out_of_bounds[14..18].copy_from_slice(&u32::MAX.to_le_bytes());
        for bytes in [
            b"garbage".to_vec(),
            b"RENPY RPC2".to_vec(),
            out_of_bounds,
            wrap_pickle_as_rpyc(&[0x80, 6, b'N', b'.']),
            wrap_pickle_as_rpyc(&[0x80, 2, 0xff]),
        ] {
            fs::write(&bad, bytes).unwrap();
            for path in [root.path(), bad.as_path()] {
                let result = plugin.extract_with_diagnostics(path).unwrap();
                assert!(!result.complete);
                assert!(result.entries.is_empty());
                assert!(result.warnings.iter().any(|w| w.contains("broken.rpyc")));
            }
        }
        // Fallback text may be kept, but a failed typed parse is still incomplete.
        let mut unsupported = tiny_pickle(&["Recovered dialogue!"]);
        unsupported[1] = 6;
        fs::write(&bad, wrap_pickle_as_rpyc(&unsupported)).unwrap();
        let good = game.join("good.rpyc");
        fs::write(
            &good,
            wrap_pickle_as_rpyc(&say_menu_pickle("Valid sibling!", "Go")),
        )
        .unwrap();
        let result = plugin.extract_with_diagnostics(root.path()).unwrap();
        assert!(!result.complete && !result.warnings.is_empty());
        // The untyped fallback cannot tell a node: its rows stay dialogue.
        assert!(result
            .entries
            .iter()
            .any(|e| e.source == "Recovered dialogue!" && e.tags == ["dialogue", "rpyc"]));
        assert!(result.entries.iter().any(|e| e.source == "Valid sibling!"));
    }

    #[test]
    fn loose_rpyc_valid_empty_ast_is_complete() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("code.rpyc");
        fs::write(&file, wrap_pickle_as_rpyc(&[0x80, 2, b']', b'.'])).unwrap();
        let result = RenPyPlugin::new().extract_with_diagnostics(&file).unwrap();
        assert!(result.complete && result.warnings.is_empty());
        assert!(result.entries.is_empty());
    }

    #[test]
    fn loose_rpyc_ids_are_deterministic_and_include_relative_paths() {
        let root = tempfile::tempdir().unwrap();
        let bytes = wrap_pickle_as_rpyc(&say_menu_pickle("Hello!", "Continue"));
        for dir in ["game/a", "game/b"] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
            fs::write(root.path().join(dir).join("story.rpyc"), &bytes).unwrap();
        }
        let plugin = RenPyPlugin::new();
        let ids = || {
            plugin
                .extract(root.path())
                .unwrap()
                .into_iter()
                .map(|e| e.id)
                .collect::<Vec<_>>()
        };
        let first = ids();
        assert_eq!(first, ids());
        assert_eq!(
            first,
            [
                "a/story.rpyc#s0",
                "a/story.rpyc#s1",
                "b/story.rpyc#s0",
                "b/story.rpyc#s1"
            ]
        );
    }

    #[test]
    fn loose_rpyc_replace_and_add_match_archived_semantics_and_preserve_bytes() {
        for add in [false, true] {
            let mut outputs = Vec::new();
            for archived in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let game = root.path().join("game");
                fs::create_dir(&game).unwrap();
                let compiled = wrap_pickle_as_rpyc(&say_menu_pickle("Hello!", "Continue"));
                let (file, bytes) = if archived {
                    (
                        game.join("scripts.rpa"),
                        build_rpa(&[("story.rpyc", compiled)]),
                    )
                } else {
                    (game.join("story.rpyc"), compiled)
                };
                fs::write(&file, &bytes).unwrap();
                let plugin = RenPyPlugin::new();
                let mut entries = plugin.extract(root.path()).unwrap();
                assert_eq!(entries.len(), 2);
                for e in &mut entries {
                    e.translation = Some(format!("Traducido: {} \\\"sí\\\"\n", e.source));
                }
                let report = if add {
                    plugin.inject_add(root.path(), "es", &entries)
                } else {
                    plugin.inject(root.path(), &entries)
                }
                .unwrap();
                assert_eq!(report.strings_written, 2);
                assert_eq!(report.strings_skipped, 0);
                assert_eq!(fs::read(&file).unwrap(), bytes);
                let output = game.join(if add {
                    "tl/es/locust_strings.rpy"
                } else {
                    "zzz_locust_translate.rpy"
                });
                assert!(report.files_written.contains(&output));
                let text = fs::read_to_string(output).unwrap();
                assert!(text.contains("Traducido:"));
                if !add {
                    assert_eq!(report.files_modified, 1);
                    assert!(text.contains("locust_previous_filter = config.say_menu_text_filter"));
                    assert!(text.contains("text = locust_previous_filter(text)"));
                    assert!(
                        text.contains(&python_escape(entries[0].translation.as_deref().unwrap()))
                    );
                }
                outputs.push(text);
            }
            assert_eq!(outputs[0], outputs[1]);
        }
    }

    /// The files that the game did not have cannot be removed, so they have to say
    /// what the game says without them.
    #[tokio::test]
    async fn generated_files_give_the_original_texts_back() {
        let (dir, store) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let compiled = wrap_pickle_as_rpyc(&say_menu_pickle("Compiled line!", "Compiled choice"));
        fs::write(game.join("old.rpyc"), compiled).unwrap();
        let (one, two) = (
            "\"Packed one.\"\r\n",
            "\"Packed two.\"\n\"Packed three.\"\n",
        );
        let members = [("sub/one.rpy", one.into()), ("two.rpy", two.into())];
        fs::write(game.join("scripts.rpa"), build_rpa(&members)).unwrap();
        fs::write(game.join("source.rpy"), "\"Loose line!\"\n").unwrap();

        let db = locust_core::database::Database::open_in_memory().unwrap();
        let rows = RenPyPlugin::new().extract(dir.path()).unwrap();
        assert_eq!(rows.len(), 6);
        db.save_entries(&rows).unwrap();
        let mut registry = locust_core::extraction::FormatRegistry::new();
        registry.register(Box::new(RenPyPlugin::new()));
        let backups = locust_core::backup::BackupManager::new(store.path().to_path_buf());
        let inject = || {
            let (root, languages) = (dir.path(), ["es".to_string()]);
            locust_core::extraction::inject_direct(
                &registry, &db, &backups, root, "renpy", &languages,
            )
            .unwrap()
        };
        let read = |name: &str| fs::read_to_string(game.join(name)).unwrap();

        for row in &rows {
            let text = format!("ES {}", row.source);
            db.save_translation(&row.id, &text, "manual").await.unwrap();
        }
        inject();
        assert!(read("sub/one.rpy").contains("ES ") && read("two.rpy").contains("ES "));
        assert!(read("zzz_locust_translate.rpy").contains("ES Compiled"));

        // Cleared, or the same as the original; the last text of `two.rpy` stays.
        for row in &rows {
            let text = match row.source.as_str() {
                "Loose line!" | "Packed three." => continue,
                "Packed one." | "Compiled choice" => row.source.as_str(),
                _ => "",
            };
            db.save_translation(&row.id, text, "manual").await.unwrap();
        }
        let report = inject();
        assert_eq!(read("sub/one.rpy"), one);
        assert_eq!(
            read("two.rpy"),
            two.replace("Packed three", "ES Packed three")
        );
        assert!(!read("zzz_locust_translate.rpy").contains("Compiled"));
        assert_eq!(read("source.rpy"), "\"ES Loose line!\"\n");
        for name in ["one.rpy", "two.rpy", "zzz_locust_translate.rpy"] {
            let written = &report.files_written;
            assert!(written.iter().any(|file| file.ends_with(name)), "{name}");
        }

        // Without any translation, the game says what it said at first.
        for row in &rows {
            db.save_translation(&row.id, "", "manual").await.unwrap();
        }
        inject();
        assert_eq!(read("two.rpy"), two);
        assert_eq!(read("source.rpy"), "\"Loose line!\"\n");
        assert_eq!(inject().files_written, Vec::<PathBuf>::new());

        // A script that the project reads from the game folder is not a generated one.
        let packed: Vec<_> = rows
            .iter()
            .filter(|row| row.id.contains("two.rpy"))
            .collect();
        for row in &packed {
            let text = format!("ES {}", row.source);
            db.save_translation(&row.id, &text, "manual").await.unwrap();
        }
        inject();
        let mut own = RenPyPlugin::new().extract(dir.path()).unwrap();
        own.retain(|row| row.file_path.ends_with("two.rpy"));
        assert_eq!(own.len(), 2);
        db.save_entries(&own).unwrap();
        let translated = read("two.rpy");
        for row in &packed {
            db.save_translation(&row.id, "", "manual").await.unwrap();
        }
        inject();
        assert_eq!(read("two.rpy"), translated);
    }

    #[test]
    fn a_generated_script_stays_while_it_has_a_translation_or_its_archive_is_broken() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let member = [("two.rpy", "\"Packed two.\"\n\"Packed three.\"\n".into())];
        fs::write(game.join("scripts.rpa"), build_rpa(&member)).unwrap();
        let mut rows = RenPyPlugin::new().extract(dir.path()).unwrap();
        let (file, written) = (game.join("two.rpy"), "\"ES two.\"\n\"Packed three.\"\n");
        fs::write(&file, written).unwrap();
        let reset = |rows: &[StringEntry]| {
            let generated = [file.clone()];
            let result = RenPyPlugin::new().reset_generated_files(dir.path(), rows, &generated);
            let (changed, warnings) = result.unwrap();
            let text = fs::read_to_string(&file).unwrap();
            (changed, warnings.len(), text)
        };
        // This text is still translated, but its line was not found.
        rows[0].translation = Some("ES two.".into());
        assert_eq!(reset(&rows), (Vec::new(), 0, written.to_string()));
        // The injection writes a blank line, too.
        rows[0].translation = Some(" ".into());
        assert_eq!(reset(&rows), (Vec::new(), 0, written.to_string()));
        rows[0].translation = None;
        let archive = fs::read(game.join("scripts.rpa")).unwrap();
        fs::write(game.join("scripts.rpa"), "broken").unwrap();
        assert_eq!(reset(&rows), (Vec::new(), 1, written.to_string()));
        fs::write(game.join("scripts.rpa"), archive).unwrap();
        // Another archive of the project does not matter.
        let mut other = rows[0].clone();
        other.id = "gone.rpa#other.rpy#1".into();
        other.file_path = game.join("gone.rpa");
        rows.push(other);
        let original = "\"Packed two.\"\n\"Packed three.\"\n".to_string();
        assert_eq!(reset(&rows), (vec![file.clone()], 0, original));
    }

    #[test]
    fn loose_rpyc_mixed_game_writes_one_filter_for_loose_and_archived_rows() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(game.join("sub")).unwrap();
        let loose = game.join("sub/story.rpyc");
        let compiled = wrap_pickle_as_rpyc(&say_menu_pickle("Loose compiled!", "Loose choice"));
        fs::write(&loose, &compiled).unwrap();
        let archive = game.join("scripts.rpa");
        let archive_bytes = build_rpa(&[
            (
                "compiled.rpyc",
                wrap_pickle_as_rpyc(&say_menu_pickle("Packed compiled!", "Packed choice")),
            ),
            ("packed.rpy", b"\"Packed source!\"\n".to_vec()),
        ]);
        fs::write(&archive, &archive_bytes).unwrap();
        fs::write(game.join("source.rpy"), "\"Loose source!\"\n").unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(root.path()).unwrap();
        assert_eq!(entries.len(), 6);
        for e in &mut entries {
            e.translation = Some(format!("Traducción: {}", e.source));
        }
        let report = plugin.inject(root.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 6);
        assert_eq!(report.strings_skipped, 0);
        let overlay = game.join("zzz_locust_translate.rpy");
        assert_eq!(
            report
                .files_written
                .iter()
                .filter(|p| **p == overlay)
                .count(),
            1
        );
        let filter = fs::read_to_string(&overlay).unwrap();
        for text in [
            "Loose compiled!",
            "Loose choice",
            "Packed compiled!",
            "Packed choice",
        ] {
            assert!(filter.contains(&format!("\"{text}\": \"Traducción: {text}\"")));
        }
        assert_eq!(
            filter
                .matches("config.say_menu_text_filter = locust_text_filter")
                .count(),
            1
        );
        assert_eq!(fs::read(&loose).unwrap(), compiled);
        assert_eq!(fs::read(&archive).unwrap(), archive_bytes);
        assert!(fs::read_to_string(game.join("source.rpy"))
            .unwrap()
            .contains("Traducción:"));
        assert!(fs::read_to_string(game.join("packed.rpy"))
            .unwrap()
            .contains("Traducción:"));
    }

    #[test]
    fn loose_rpyc_direct_nested_injection_places_outputs_in_game() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir_all(game.join("sub")).unwrap();
        let file = game.join("sub/story.rpyc");
        let bytes = wrap_pickle_as_rpyc(&say_menu_pickle("Hello!", "Continue"));
        fs::write(&file, &bytes).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(&file).unwrap();
        for e in &mut entries {
            e.translation = Some(format!("Traducción: {}", e.source));
        }
        let report = plugin.inject(&file, &entries).unwrap();
        assert_eq!(
            report.files_written,
            [game.join("zzz_locust_translate.rpy")]
        );
        let report = plugin.inject_add(&file, "es", &entries).unwrap();
        assert_eq!(report.strings_written, 2);
        assert!(report
            .files_written
            .contains(&game.join("tl/es/locust_strings.rpy")));
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }

    fn typed_ast_fixture() -> (Vec<u8>, Vec<&'static str>) {
        let screen = |name: &str, displayable: &str, expr: &str, tooltip: &str| {
            ast_object(
                "renpy.sl2.slast",
                "SLDisplayable",
                vec![
                    ("name", ast_text(name)),
                    ("displayable", ast_global("renpy.ui", displayable)),
                    ("positional", ast_seq(vec![ast_expr(expr)], false)),
                    (
                        "keyword",
                        ast_seq(
                            vec![
                                ast_seq(vec![ast_text("tooltip"), ast_expr(tooltip)], true),
                                ast_seq(
                                    vec![ast_text("action"), ast_expr("ShowMenu('non text ui')")],
                                    true,
                                ),
                                ast_seq(
                                    vec![ast_text("idle"), ast_expr("'images/button.png'")],
                                    true,
                                ),
                            ],
                            false,
                        ),
                    ),
                ],
            )
        };
        let exact = "  A\\B \"quoted\"\n\tline  ";
        let mut p = vec![0x80, 2];
        p.extend(ast_seq(
            vec![
                ast_object(
                    "renpy.ast",
                    "Python",
                    vec![(
                        "code",
                        ast_object(
                            "renpy.ast",
                            "PyCode",
                            vec![
                                ("source", ast_text("Preference(\"text speed\")")),
                                ("block", ast_seq(vec![ast_say("Hidden in code")], false)),
                            ],
                        ),
                    )],
                ),
                ast_object(
                    "renpy.ast",
                    "Image",
                    vec![("imgname", ast_text("Background sunset"))],
                ),
                ast_say("{i}Hm.{/i}"),
                ast_say("No."),
                ast_say("Yes/No?"),
                ast_say(exact),
                ast_say("No."),
                ast_object(
                    "renpy.ast",
                    "Menu",
                    vec![
                        ("set", ast_expr("menu_seen")),
                        (
                            "items",
                            ast_seq(
                                vec![
                                    ast_seq(
                                        vec![
                                            ast_text("Choose"),
                                            ast_expr("flag is True"),
                                            vec![b'N'],
                                        ],
                                        true,
                                    ),
                                    ast_seq(
                                        vec![
                                            ast_text("Go"),
                                            ast_expr("flag is False"),
                                            ast_seq(vec![ast_say("Branch")], false),
                                        ],
                                        true,
                                    ),
                                ],
                                false,
                            ),
                        ),
                    ],
                ),
                ast_object(
                    "renpy.ast",
                    "Screen",
                    vec![(
                        "screen",
                        ast_object(
                            "renpy.sl2.slast",
                            "SLScreen",
                            vec![(
                                "children",
                                ast_seq(
                                    vec![
                                        screen(
                                            "textbutton",
                                            "_textbutton",
                                            "_('Back')",
                                            "__('Help\\nnow')",
                                        ),
                                        screen("label", "_label", "'Status'", "variable"),
                                        screen("text", "_textbutton", "player.name", "variable"),
                                        ast_object(
                                            "renpy.sl2.slast",
                                            "SLDisplayable",
                                            vec![
                                                (
                                                    "displayable",
                                                    ast_global("renpy.text.text", "Text"),
                                                ),
                                                (
                                                    "positional",
                                                    ast_seq(
                                                        vec![ast_expr("u'\\u00a1Hello!'")],
                                                        false,
                                                    ),
                                                ),
                                            ],
                                        ),
                                    ],
                                    false,
                                ),
                            )],
                        ),
                    )],
                ),
                ast_object(
                    "renpy.ast",
                    "Translate",
                    vec![("block", ast_seq(vec![ast_say("Translated block")], false))],
                ),
                ast_object(
                    "renpy.ast",
                    "TranslateString",
                    vec![
                        ("old", ast_text("Original UI")),
                        ("new", ast_text("Not source text")),
                    ],
                ),
                ast_object(
                    "renpy.ast",
                    "UserStatement",
                    vec![("line", ast_text("show screen screenInventory"))],
                ),
            ],
            false,
        ));
        p.push(b'.');
        (
            p,
            vec![
                "{i}Hm.{/i}",
                "No.",
                "Yes/No?",
                exact,
                "Choose",
                "Go",
                "Branch",
                "Back",
                "Help\nnow",
                "Status",
                "¡Hello!",
                "Translated block",
                "Original UI",
            ],
        )
    }

    #[test]
    fn test_harvest_rpyc_strings_typed_visible_fields() {
        let (pickle, expected) = typed_ast_fixture();
        let got = harvest_rpyc_strings(&wrap_pickle_as_rpyc(&pickle));
        assert_eq!(got, expected);
        // Injection must see the untouched what, including leading/trailing
        // whitespace, a literal backslash, quotes, a newline and a tab.
        assert_eq!(got[3], "  A\\B \"quoted\"\n\tline  ");
        let mut empty_say = vec![0x80, 2];
        empty_say.extend(ast_seq(vec![ast_say("")], false));
        empty_say.push(b'.');
        assert_eq!(harvest_rpyc_strings(&wrap_pickle_as_rpyc(&empty_say)), [""]);
    }

    #[test]
    fn test_harvest_rpyc_strings_conservative_fallback() {
        let mut p = tiny_pickle(&[
            "Welcome to Area 69!",
            "screenInventory",
            "Background sunset",
            "Preference(\"text speed\")",
            "show screen inventory",
            "game/script.rpy",
            "screen inventory.png",
            "flag is True",
            "player + bonus",
        ]);
        // Force unsupported-opcode failure after all the text was seen.
        *p.last_mut().unwrap() = 0xff;
        assert_eq!(
            harvest_rpyc_strings(&wrap_pickle_as_rpyc(&p)),
            ["Welcome to Area 69!"]
        );
    }

    #[test]
    fn test_harvest_rpyc_strings_malformed_pickle_never_panics() {
        let (pickle, _) = typed_ast_fixture();
        for n in 0..pickle.len() {
            assert!(
                crate::renpy_pickle::visible_text(&pickle[..n]).is_err(),
                "prefix {n}"
            );
            harvest_rpyc_strings(&wrap_pickle_as_rpyc(&pickle[..n]));
        }
        let mut seed = 0x98_1234u32;
        for n in 0..512 {
            let bytes: Vec<_> = (0..n)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed as u8
                })
                .collect();
            let _ = crate::renpy_pickle::visible_text(&bytes);
            harvest_rpyc_strings(&wrap_pickle_as_rpyc(&bytes));
        }
        for bytes in [
            vec![0x80, 2, b'X', 255, 255, 255, 255], // giant claimed string
            vec![0x80, 2, b'N', b'r', 255, 255, 255, 255], // sparse memo bomb
            vec![0x80, 2, b'j', 255, 255, 255, 255], // invalid memo reference
        ] {
            assert!(crate::renpy_pickle::visible_text(&bytes).is_err());
            assert!(harvest_rpyc_strings(&wrap_pickle_as_rpyc(&bytes)).is_empty());
        }
        let mut deep = vec![0x80, 2, b'N'];
        deep.extend(std::iter::repeat_n(0x85, 300)); // nested tuples
        deep.push(b'.');
        assert_eq!(
            crate::renpy_pickle::visible_text(&deep),
            Err("graph walk limit")
        );
        let mut stack = vec![0x80, 2];
        stack.extend(std::iter::repeat_n(b'N', 32_769));
        assert_eq!(
            crate::renpy_pickle::visible_text(&stack),
            Err("stack limit")
        );
    }

    #[test]
    fn test_harvest_rpyc_strings_memo_identity_and_slot_state() {
        let mut p = vec![0x80, 2, b']', b'q', 0, b'('];
        p.extend(ast_global("renpy.ast", "Say"));
        // Memoize the object BEFORE BUILD, as Python's real pickler does.
        p.extend_from_slice(&[b')', 0x81, b'q', 1, b'N', b'}', b'q', 2, b'(']);
        p.extend(ast_text("what"));
        p.extend(ast_text("{i}Memo{/i}"));
        p.extend_from_slice(&[b'q', 3, b'u', 0x86, b'b']); // (None, slotdict) state
        p.extend_from_slice(&[b'h', 1]);
        p.extend_from_slice(b"g1\n");
        p.push(b'j');
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(b"e.");
        assert_eq!(
            harvest_rpyc_strings(&wrap_pickle_as_rpyc(&p)),
            ["{i}Memo{/i}"]
        );
        // A cyclic memo-shared container must terminate too.
        assert_eq!(
            crate::renpy_pickle::visible_text(&[0x80, 2, b']', b'q', 0, b'h', 0, b'a', b'.']),
            Ok(Vec::new())
        );
    }

    /// Multi-member version of the protocol-2 RPA fixture in
    /// tests/renpy_ui_injection.rs, preserving the supplied index order.
    fn build_rpa(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
        const KEY: i64 = 0x42424242;
        let placeholder = format!("RPA-3.0 {:016x} {:08x}\n", 0u64, KEY);
        let mut archive = placeholder.into_bytes();
        let mut pickle = vec![0x80, 0x02, b'}', b'q', 0, b'('];
        for (name, content) in files {
            pickle.push(b'X'); // BINUNICODE
            pickle.extend_from_slice(&(name.len() as u32).to_le_bytes());
            pickle.extend_from_slice(name.as_bytes());
            // Memo slots can be reused: no member refers to an earlier one.
            pickle.extend_from_slice(&[b'q', 1, b']', b'q', 2]);
            let offset = archive.len() as i64 ^ KEY;
            let size = ((64 - (offset as u64).leading_zeros()) / 8 + 1) as usize;
            pickle.extend_from_slice(&[0x8a, size as u8]); // LONG1
            pickle.extend_from_slice(&offset.to_le_bytes()[..size]);
            pickle.push(b'J'); // BININT
            pickle.extend_from_slice(&((content.len() as i64 ^ KEY) as i32).to_le_bytes());
            // Empty prefix, BINPUT, TUPLE3, APPEND.
            pickle.extend_from_slice(&[b'U', 0, b'q', 3, 0x87, b'a']);
            archive.extend_from_slice(content);
        }
        pickle.extend_from_slice(b"u."); // SETITEMS, STOP
        let header = format!("RPA-3.0 {:016x} {:08x}\n", archive.len(), KEY);
        archive[..header.len()].copy_from_slice(header.as_bytes());
        archive.extend_from_slice(&miniz_oxide::deflate::compress_to_vec_zlib(&pickle, 6));
        archive
    }

    /// A key-zero index lets bounds tests declare ranges independently of data.
    fn rpa_range_index(members: &[(&str, i64, i64)]) -> Vec<u8> {
        let mut pickle = vec![0x80, 2, b'}', b'('];
        for (name, offset, length) in members {
            pickle.extend(ast_text(name));
            pickle.push(b']');
            for value in [offset, length] {
                pickle.extend_from_slice(&[0x8a, 8]); // LONG1, signed i64
                pickle.extend_from_slice(&value.to_le_bytes());
            }
            pickle.extend_from_slice(&[0x86, b'a']); // TUPLE2, APPEND
        }
        pickle.extend_from_slice(b"u.");
        pickle
    }

    fn write_rpa_index_at(path: &Path, index_offset: u64, pickle: &[u8]) {
        use std::io::Write;
        let mut file = fs::File::create(path).unwrap();
        let header = format!("RPA-3.0 {index_offset:016x} 00000000\n");
        file.write_all(header.as_bytes()).unwrap();
        file.write_all(b"\"Valid sibling\"\n").unwrap();
        file.seek(SeekFrom::Start(index_offset)).unwrap();
        file.write_all(&miniz_oxide::deflate::compress_to_vec_zlib(pickle, 6))
            .unwrap();
    }

    /// Check both public extraction paths, including corruption after a harvested batch.
    fn assert_rpa_pickle_bounds_error(pickle: &[u8], reason: &str) {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir(&game).unwrap();
        let archive = game.join("scripts.rpa");
        let mut prefix = rpa_range_index(&[("valid.rpy", 34, 16)]);
        assert_eq!(prefix.pop(), Some(b'.'));
        for prefix in [Vec::new(), prefix] {
            let mut index = prefix;
            index.extend_from_slice(pickle);
            // The empty-prefix BINBYTES8 case is the reported archive verbatim:
            // offset 0x22, key zero, and a zlib stream containing 8e ff..ff.
            let mut bytes = b"RPA-3.0 0000000000000022 00000000\n".to_vec();
            assert_eq!(bytes.len(), 0x22);
            bytes.extend_from_slice(&miniz_oxide::deflate::compress_to_vec_zlib(&index, 6));
            fs::write(&archive, bytes).unwrap();

            let result =
                std::panic::catch_unwind(|| RenPyPlugin::new().extract_with_diagnostics(&archive))
                    .expect("malformed RPA pickle must not panic during direct extraction");
            let error = result.expect_err("malformed index must fail extraction");
            match error {
                locust_core::error::LocustError::ParseError { file, message } => {
                    assert_eq!(file, archive.display().to_string());
                    assert!(message.contains(reason), "{message}");
                    assert!(message.contains("offset"), "{message}");
                }
                error => panic!("expected archive parse error, got {error}"),
            }

            let extraction = std::panic::catch_unwind(|| {
                RenPyPlugin::new().extract_with_diagnostics(root.path())
            })
            .expect("malformed RPA pickle must not panic during directory extraction")
            .unwrap();
            assert!(extraction.entries.is_empty());
            assert!(!extraction.complete);
            assert_eq!(extraction.warnings.len(), 1);
            let warning = &extraction.warnings[0];
            assert!(
                warning.contains(&archive.display().to_string()),
                "{warning}"
            );
            assert!(warning.contains(reason), "{warning}");
        }
    }

    /// Fixture for a hostile index: write `pickle` at offset 34 with `data_len`
    /// zero bytes of payload ahead of it, and return the archive path.
    fn write_hostile_rpa(dir: &Path, data_len: usize, pickle: &[u8]) -> PathBuf {
        use std::io::Write;
        let index_offset = 34 + data_len;
        let archive = dir.join("scripts.rpa");
        let mut file = fs::File::create(&archive).unwrap();
        file.write_all(
            format!(
                "RPA-3.0 {index_offset:016x} 00000000
"
            )
            .as_bytes(),
        )
        .unwrap();
        file.write_all(&vec![0u8; data_len]).unwrap();
        file.write_all(&miniz_oxide::deflate::compress_to_vec_zlib(pickle, 6))
            .unwrap();
        archive
    }

    #[test]
    fn rpa_pickle_that_doubles_a_memoized_list_is_refused_quickly() {
        // `]` BINPUT 0, then 22 times: BINGET 0, APPEND, BINPUT 0. Each round
        // copies the whole list into itself, so the list doubles: a few dozen
        // bytes of input would otherwise need gigabytes.
        let mut pickle = vec![0x80, 0x02, b']', b'q', 0];
        for _ in 0..22 {
            pickle.extend_from_slice(&[b'h', 0, b'a', b'q', 0]);
        }
        pickle.push(b'.');
        assert!(pickle.len() < 200);
        let started = std::time::Instant::now();
        assert_rpa_pickle_bounds_error(&pickle, "copy budget");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "a {} byte archive must be rejected quickly, took {:?}",
            pickle.len(),
            started.elapsed()
        );
    }

    #[test]
    fn rpa_pickle_nested_deeper_than_the_cap_is_refused() {
        // 1000 nested one-element tuples: TUPLE1 on top of the previous one.
        let mut pickle = vec![0x80, 0x02, b'N'];
        pickle.extend(std::iter::repeat_n(0x85u8, 1000));
        pickle.push(b'.');
        assert_rpa_pickle_bounds_error(&pickle, "nesting depth limit");
    }

    #[test]
    fn rpa_pickle_nested_lists_built_with_append_are_refused_without_overflow() {
        // 200,000 EMPTY_LIST then 200,000 APPEND nests one list inside the
        // next, each step one level deeper. It stays under the stack and
        // operation caps, so only the depth check can stop it.
        let n = 200_000;
        let mut pickle = vec![0x80, 0x02];
        pickle.extend(std::iter::repeat_n(b']', n));
        pickle.extend(std::iter::repeat_n(b'a', n));
        pickle.push(b'.');
        let started = std::time::Instant::now();
        let root = tempfile::tempdir().unwrap();
        let archive = write_hostile_rpa(root.path(), 0, &pickle);
        let error = RenPyPlugin::new()
            .extract_with_diagnostics(&archive)
            .expect_err("deep nesting must fail");
        let text = error.to_string();
        assert!(
            text.contains("nesting depth limit") || text.contains("stack limit"),
            "{text}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        // Also through APPENDS (MARK, list, APPENDS) repeated.
        let mut pickle = vec![0x80, 0x02];
        for _ in 0..1000 {
            pickle.extend_from_slice(b"](]");
        }
        pickle.extend(std::iter::repeat_n(b'e', 1000));
        pickle.push(b'.');
        assert_rpa_pickle_bounds_error(&pickle, "nesting depth limit");
    }

    #[test]
    fn rpa_pickle_long_member_name_over_many_tuples_is_refused() {
        // One 3 MiB name with 100,000 tuples would make the result hold ~300 GB.
        let name = "a".repeat(3 * 1024 * 1024);
        let mut pickle = vec![0x80, 0x02, b'}', b'('];
        pickle.extend(ast_text(&name));
        pickle.push(b']');
        for _ in 0..100_000 {
            pickle.extend_from_slice(&[b'K', 1, b'K', 1, 0x86, b'a']);
        }
        pickle.extend_from_slice(b"u.");
        let started = std::time::Instant::now();
        let root = tempfile::tempdir().unwrap();
        let archive = write_hostile_rpa(root.path(), 0, &pickle);
        let error = RenPyPlugin::new()
            .extract_with_diagnostics(&archive)
            .expect_err("a huge name must fail");
        assert!(
            error.to_string().contains("member name length limit"),
            "{error}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        // Many members with names under the per-name cap still hit the total.
        let name = "b".repeat(MAX_RPA_NAME_BYTES);
        let tuples = MAX_RPA_NAME_TOTAL_BYTES / MAX_RPA_NAME_BYTES + 1;
        let mut pickle = vec![0x80, 0x02, b'}', b'('];
        pickle.extend(ast_text(&name));
        pickle.push(b']');
        for _ in 0..tuples {
            pickle.extend_from_slice(&[b'K', 1, b'K', 1, 0x86, b'a']);
        }
        pickle.extend_from_slice(b"u.");
        let archive = write_hostile_rpa(root.path(), 0, &pickle);
        let error = RenPyPlugin::new()
            .extract_with_diagnostics(&archive)
            .expect_err("the name budget must fail");
        assert!(
            error.to_string().contains("member name byte budget"),
            "{error}"
        );
    }

    #[test]
    fn rpa_pickle_with_too_many_operations_is_refused() {
        let mut pickle = vec![0x80, 0x02];
        pickle.extend(std::iter::repeat_n(b'N', crate::renpy_pickle::MAX_OPS + 1));
        pickle.push(b'.');
        // The stack bound trips first for pushes; the cap still names an offset.
        let root = tempfile::tempdir().unwrap();
        let archive = write_hostile_rpa(root.path(), 0, &pickle);
        let error = RenPyPlugin::new()
            .extract_with_diagnostics(&archive)
            .expect_err("operation flood must fail");
        let text = error.to_string();
        assert!(
            text.contains("stack limit") || text.contains("operation limit"),
            "{text}"
        );
        assert!(text.contains("offset"), "{text}");
    }

    #[test]
    fn rpa_index_with_more_than_the_member_limit_is_refused() {
        let names: Vec<String> = (0..=MAX_RPA_MEMBERS).map(|i| format!("m{i}.txt")).collect();
        let members: Vec<(&str, i64, i64)> = names.iter().map(|n| (n.as_str(), 34, 1)).collect();
        let pickle = rpa_range_index(&members);
        let root = tempfile::tempdir().unwrap();
        let archive = write_hostile_rpa(root.path(), 16, &pickle);
        let error = RenPyPlugin::new()
            .extract_with_diagnostics(&archive)
            .expect_err("too many members must fail");
        let text = error.to_string();
        assert!(text.contains("member limit"), "{text}");
        assert!(text.contains("offset"), "{text}");
    }

    #[test]
    fn rpa_members_that_overlap_past_the_total_budget_write_nothing() {
        // 1100 names over the same 1 MiB region would write 1.1 GiB.
        let region = 1024 * 1024usize;
        let names: Vec<String> = (0..1100).map(|i| format!("s{i}.rpy")).collect();
        let members: Vec<(&str, i64, i64)> = names
            .iter()
            .map(|n| (n.as_str(), 34, region as i64))
            .collect();
        let pickle = rpa_range_index(&members);
        let root = tempfile::tempdir().unwrap();
        let archive = write_hostile_rpa(root.path(), region, &pickle);
        let started = std::time::Instant::now();
        let error = RenPyPlugin::new()
            .extract_with_diagnostics(&archive)
            .expect_err("overlapping members must exceed the budget");
        assert!(error.to_string().contains("in total"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        // Nothing was staged next to the archive or left in the temp area.
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn rpa_extraction_refuses_when_the_temp_volume_has_no_room() {
        use locust_core::patch::diskspace::ForcedSpace;
        let gib = 1024u64 * 1024 * 1024;
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("scripts.rpa");
        fs::write(
            &archive,
            build_rpa(&[(
                "a.rpy",
                b"label start:
"
                .to_vec(),
            )]),
        )
        .unwrap();
        {
            let _forced = ForcedSpace::set(10, 10 * gib);
            let error = RenPyPlugin::new()
                .extract_with_diagnostics(&archive)
                .expect_err("a full volume must refuse extraction");
            assert!(
                error.to_string().contains("not enough free disk space"),
                "{error}"
            );
        }
        // A few scripts need little room, also on a large disk that is nearly full.
        let _forced = ForcedSpace::set(gib / 10, 1000 * gib);
        assert!(RenPyPlugin::new()
            .extract_with_diagnostics(&archive)
            .is_ok());
    }

    fn assert_rpa_pickle_oversized_length(op: u8, length: &[u8]) {
        let mut pickle = vec![op];
        pickle.extend_from_slice(length);
        assert_rpa_pickle_bounds_error(&pickle, "truncated pickle argument");
    }

    #[test]
    fn rpa_pickle_bounds_short_binbytes() {
        assert_rpa_pickle_oversized_length(0x43, &[u8::MAX]);
    }

    #[test]
    fn rpa_pickle_bounds_binbytes() {
        assert_rpa_pickle_oversized_length(0x42, &u32::MAX.to_le_bytes());
    }

    #[test]
    fn rpa_pickle_bounds_legacy_binbytes() {
        assert_rpa_pickle_oversized_length(0x44, &u32::MAX.to_le_bytes());
    }

    #[test]
    fn rpa_pickle_bounds_binbytes8_overflow() {
        assert_rpa_pickle_oversized_length(0x8e, &u64::MAX.to_le_bytes());
    }

    #[test]
    fn rpa_pickle_bounds_binunicode() {
        assert_rpa_pickle_oversized_length(0x58, &u32::MAX.to_le_bytes());
    }

    #[test]
    fn rpa_pickle_bounds_binunicode8_overflow() {
        assert_rpa_pickle_oversized_length(0x8d, &u64::MAX.to_le_bytes());
    }

    #[test]
    fn rpa_pickle_bounds_short_binunicode() {
        assert_rpa_pickle_oversized_length(0x8c, &[u8::MAX]);
    }

    #[test]
    fn rpa_pickle_bounds_short_binstring() {
        assert_rpa_pickle_oversized_length(0x55, &[u8::MAX]);
    }

    #[test]
    fn rpa_pickle_bounds_binstring() {
        assert_rpa_pickle_oversized_length(0x54, &u32::MAX.to_le_bytes());
    }

    #[test]
    fn rpa_pickle_bounds_long1() {
        assert_rpa_pickle_oversized_length(0x8a, &[u8::MAX]);
    }

    #[test]
    fn rpa_pickle_bounds_binput() {
        assert_rpa_pickle_bounds_error(&[b'}', b'q', u8::MAX, b'.'], "memo index");
    }

    #[test]
    fn rpa_pickle_bounds_long_binput() {
        // Large enough to expose unbounded growth in RED without risking OOM.
        let mut pickle = vec![b'}', b'r'];
        pickle.extend_from_slice(&1_000_000u32.to_le_bytes());
        pickle.push(b'.');
        assert_rpa_pickle_bounds_error(&pickle, "memo index");
        pickle[2..6].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_rpa_pickle_bounds_error(&pickle, "memo index");
        // Also reject the full file-controlled range with an empty stack.
        assert_rpa_pickle_bounds_error(&[b'r', 0xff, 0xff, 0xff, 0xff, b'.'], "memo index");
    }

    #[test]
    fn rpa_pickle_bounds_truncated_operands() {
        for (op, width) in [
            (0x80, 1),
            (0x95, 8),
            (b'q', 1),
            (b'r', 4),
            (b'h', 1),
            (b'j', 4),
            (0x43, 1),
            (0x42, 4),
            (0x44, 4),
            (0x8e, 8),
            (0x58, 4),
            (0x8d, 8),
            (0x8c, 1),
            (0x55, 1),
            (0x54, 4),
            (b'J', 4),
            (b'K', 1),
            (b'M', 2),
            (0x8a, 1),
        ] {
            for available in 0..width {
                let mut pickle = vec![op];
                pickle.resize(1 + available, 0);
                assert_rpa_pickle_bounds_error(&pickle, "truncated pickle argument");
            }
        }
    }

    #[test]
    fn rpa_pickle_bounds_missing_stop() {
        assert_rpa_pickle_bounds_error(&[], "without STOP");
    }

    #[test]
    fn rpa_pickle_valid_length_encodings_and_memo_references() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir(&game).unwrap();
        let archive = game.join("scripts.rpa");
        for (op, width) in [
            (0x43, 1),
            (0x42, 4),
            (0x44, 4),
            (0x8e, 8),
            (0x58, 4),
            (0x8d, 8),
            (0x8c, 1),
            (0x55, 1),
            (0x54, 4),
        ] {
            let mut index = vec![0x80, 4, 0x95]; // PROTO, FRAME
            index.extend_from_slice(&0u64.to_le_bytes());
            index.extend_from_slice(&[b'}', b'(', op]);
            let name = "valid.rpy";
            index.extend_from_slice(&(name.len() as u64).to_le_bytes()[..width]);
            index.extend_from_slice(name.as_bytes());
            index.extend_from_slice(&[b'q', 0, b'r', 0, 0, 0, 0]); // memo slot reuse
            index.extend_from_slice(&[b']', 0x94]); // MEMOIZE
            index.extend_from_slice(&[b'K', 34, b'K', 16, 0x86, b'a', b'u']);
            // The first SETITEMS consumed the key/list: read both back from memo.
            index.extend_from_slice(&[b'(', b'h', 0, b'j', 1, 0, 0, 0]);
            index.extend_from_slice(&[b'K', 34, b'K', 16, 0x86, b'a', b'u', b'.']);
            let frame_len = (index.len() - 11) as u64;
            index[3..11].copy_from_slice(&frame_len.to_le_bytes());
            write_rpa_index_at(&archive, 64, &index);
            for path in [archive.as_path(), root.path()] {
                let extraction =
                    std::panic::catch_unwind(|| RenPyPlugin::new().extract_with_diagnostics(path))
                        .expect("valid RPA pickle must not panic")
                        .unwrap();
                assert!(extraction.complete && extraction.warnings.is_empty());
                assert_eq!(extraction.entries.len(), 2, "opcode {op:#04x}");
                for entry in extraction.entries {
                    assert_eq!(entry.source, "Valid sibling");
                    assert_eq!(entry.file_path, archive);
                }
            }
        }
    }

    /// Exercise the public boundary for both a selected archive and a game root.
    /// Extraction must never modify the source archive or install loose scripts.
    fn assert_rpa_diagnostics(archive: &Path, reason: Option<(&str, &str)>) {
        let before = fs::read(archive).unwrap();
        let root = archive.parent().unwrap().parent().unwrap();
        for path in [archive, root] {
            let result = RenPyPlugin::new().extract_with_diagnostics(path).unwrap();
            assert_eq!(fs::read(archive).unwrap(), before);
            assert_eq!(fs::read_dir(archive.parent().unwrap()).unwrap().count(), 1);
            assert_eq!(result.entries.len(), 1);
            assert_eq!(result.entries[0].source, "Valid sibling");
            assert_eq!(result.entries[0].file_path, archive);
            match reason {
                Some((member, reason)) => {
                    assert!(
                        !result.complete,
                        "rejected member authorized a complete merge"
                    );
                    assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
                    let warning = &result.warnings[0];
                    assert!(
                        warning.contains(&archive.display().to_string()),
                        "{warning}"
                    );
                    assert!(
                        warning.contains(member) && warning.contains(reason),
                        "{warning}"
                    );
                }
                None => assert!(result.complete && result.warnings.is_empty()),
            }
        }
    }

    #[test]
    fn rpa_diagnostics_rejected_paths_are_partial_with_valid_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let archive = game.join("scripts.rpa");
        let escaped = format!("locust-rejected-{}.rpy", uuid::Uuid::new_v4());
        let traversal = format!("../{escaped}");
        let absolute = dir.path().join("absolute.rpy");
        for name in [traversal.as_str(), absolute.to_str().unwrap()] {
            fs::write(
                &archive,
                build_rpa(&[
                    (name, b"\"Unsafe member\"\n".to_vec()),
                    ("valid.rpy", b"\"Valid sibling\"\n".to_vec()),
                ]),
            )
            .unwrap();
            assert_rpa_diagnostics(
                &archive,
                Some((&format!("{name:?}"), "unsafe RPA member path")),
            );
            assert!(!std::env::temp_dir().join(&escaped).exists());
            assert!(!absolute.exists());
        }
    }

    #[test]
    fn rpa_diagnostics_rejected_ranges_and_sizes_are_partial_with_valid_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let archive = game.join("scripts.rpa");
        let header_len = format!("RPA-3.0 {:016x} 00000000\n", 64).len() as i64;
        for (offset, length, index_offset, reason) in [
            (64, 1024 * 1024, 64, "archive size"),
            (-1, 2, 64, "archive size"),
            (64, 64 * 1024 * 1024 + 1, 64 * 1024 * 1024 + 65, "64 MiB"),
        ] {
            let index =
                rpa_range_index(&[("bad.rpy", offset, length), ("valid.rpy", header_len, 16)]);
            write_rpa_index_at(&archive, index_offset, &index);
            assert_rpa_diagnostics(&archive, Some(("bad.rpy", reason)));
        }
    }

    #[test]
    fn rpa_diagnostics_invalid_source_is_partial_with_valid_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let archive = game.join("scripts.rpa");
        fs::write(
            &archive,
            build_rpa(&[
                ("broken.rpy", vec![0xff, 0xfe]),
                ("valid.rpy", b"\"Valid sibling\"\n".to_vec()),
            ]),
        )
        .unwrap();
        assert_rpa_diagnostics(&archive, Some(("broken.rpy", "Failed to extract")));
    }

    #[test]
    fn rpa_diagnostics_a_name_that_cannot_be_written_does_not_hide_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let archive = game.join("scripts.rpa");
        // A file and a folder with one name fail on every system, as `what?.rpy` does on Windows.
        let files = [
            ("valid.rpy", b"\"Valid sibling\"\n".to_vec()),
            ("valid.rpy/inner.rpy", b"\"Inner\"\n".to_vec()),
        ];
        fs::write(&archive, build_rpa(&files)).unwrap();
        assert_rpa_diagnostics(&archive, Some(("valid.rpy/inner.rpy", "Skipping")));
    }

    #[test]
    fn rpa_diagnostics_all_rejected_members_are_partial_without_rows() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let archive = game.join("scripts.rpa");
        let bytes = build_rpa(&[("bad.rpy", vec![0xff])]);
        fs::write(&archive, &bytes).unwrap();
        for path in [archive.as_path(), dir.path()] {
            let result = RenPyPlugin::new().extract_with_diagnostics(path).unwrap();
            assert!(result.entries.is_empty());
            assert!(!result.complete && result.warnings.len() == 1);
            assert!(result.warnings[0].contains("bad.rpy"));
            assert_eq!(fs::read(&archive).unwrap(), bytes);
            assert_eq!(fs::read_dir(&game).unwrap().count(), 1);
        }
    }

    #[test]
    fn rpa_diagnostics_intentional_skips_remain_complete() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let archive = game.join("scripts.rpa");
        for files in [
            vec![("valid.rpy", b"\"Valid sibling\"\n".to_vec())],
            vec![
                ("valid.rpy", b"\"Valid sibling\"\n".to_vec()),
                ("valid.rpyc", vec![0xff]), // source twin wins, not a failed harvest
                ("tl/es/translated.rpy", b"\"Traduccion\"\n".to_vec()),
                ("zzz_locust_translate.rpy", b"\"Generated\"\n".to_vec()),
                ("image.png", vec![0xff]), // non-script member
            ],
        ] {
            fs::write(&archive, build_rpa(&files)).unwrap();
            assert_rpa_diagnostics(&archive, None);
        }
    }

    #[test]
    fn rpa_security_rejects_unsafe_member_paths_and_keeps_valid_siblings() {
        for name in [
            "../escape.rpy",
            "..\\escape.rpy",
            "/abs.rpy",
            "\\abs.rpy",
            "C:\\abs.rpy",
            "sub/../../escape.rpy",
            "../escape.rpyc",
            "\\\\server\\share\\escape.rpy",
            "C:escape.rpy",
            "sub/C:escape.rpy",
            "./escape.rpy",
            "sub//escape.rpy",
            "sub\\.\\escape.rpy",
            "bad\0name.rpy",
            "",
            ".",
            "..",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("scripts.rpa");
            let output = dir.path().join("extracted");
            fs::write(
                &archive,
                build_rpa(&[
                    (name, b"\"Unsafe member\"\n".to_vec()),
                    ("scripts/valid.rpy", b"\"Valid sibling\"\n".to_vec()),
                ]),
            )
            .unwrap();
            let mut warnings = Vec::new();
            let result = RenPyPlugin::extract_rpa(&archive, &output, &mut warnings);
            assert!(!dir.path().join("escape.rpy").exists(), "escaped: {name:?}");
            assert!(
                !dir.path().join("escape.rpyc").exists(),
                "escaped: {name:?}"
            );
            if name.starts_with('/') || name.starts_with("C:") || name.starts_with('\\') {
                assert!(!output.join(name).exists(), "escaped: {name:?}");
            }
            assert_eq!(
                result.unwrap(),
                vec![output.join("scripts/valid.rpy")],
                "{name:?}"
            );
            assert_eq!(
                fs::read(output.join("scripts/valid.rpy")).unwrap(),
                b"\"Valid sibling\"\n"
            );
            assert_eq!(warnings.len(), 1, "{name:?}: {warnings:?}");
            let warning = &warnings[0];
            assert!(
                warning.contains("unsafe RPA member path"),
                "{name:?}: {warning}"
            );
            // Debug formatting keeps NUL and backslashes visible in diagnostics.
            assert!(warning.contains(&format!("{name:?}")), "{warning}");
        }
    }

    #[test]
    fn rpa_security_accepts_nested_paths_with_either_separator_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("scripts.rpa");
        let output = dir.path().join("extracted");
        fs::write(
            &archive,
            build_rpa(&[
                ("scripts/first.rpy", b"\"First\"\n".to_vec()),
                ("scripts\\nested\\second.rpy", b"\"Second\"\n".to_vec()),
            ]),
        )
        .unwrap();
        let mut warnings = Vec::new();
        let result = RenPyPlugin::extract_rpa(&archive, &output, &mut warnings);
        assert_eq!(
            result.unwrap(),
            vec![
                output.join("scripts/first.rpy"),
                output.join("scripts/nested/second.rpy")
            ]
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            RenPyPlugin::new()
                .extract(&archive)
                .unwrap()
                .iter()
                .map(|entry| entry.source.as_str())
                .collect::<Vec<_>>(),
            ["First", "Second"]
        );
    }

    #[test]
    fn rpa_security_skips_out_of_archive_ranges_and_keeps_valid_siblings() {
        for (offset, length) in [
            (64, 1024 * 1024),
            (1024 * 1024, 1),
            (-1, 2),
            (64, i64::MAX),
            (64, -1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("scripts.rpa");
            let output = dir.path().join("extracted");
            let header_len = format!("RPA-3.0 {:016x} 00000000\n", 64).len() as i64;
            let index =
                rpa_range_index(&[("bad.rpy", offset, length), ("valid.rpy", header_len, 16)]);
            write_rpa_index_at(&archive, 64, &index);
            let mut warnings = Vec::new();
            let result = RenPyPlugin::extract_rpa(&archive, &output, &mut warnings);
            assert_eq!(result.unwrap(), vec![output.join("valid.rpy")]);
            assert!(!output.join("bad.rpy").exists());
            assert_eq!(
                fs::read(output.join("valid.rpy")).unwrap(),
                b"\"Valid sibling\"\n"
            );
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let warning = &warnings[0];
            assert!(
                warning.contains("bad.rpy") && warning.contains("archive size"),
                "{warning}"
            );
        }
    }

    #[test]
    fn rpa_security_caps_members_even_when_the_range_fits() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("scripts.rpa");
        let output = dir.path().join("extracted");
        let length = 64 * 1024 * 1024 + 1;
        let index = rpa_range_index(&[("oversized.rpy", 64, length)]);
        // Sparse padding makes the declared range fit without a large fixture allocation.
        write_rpa_index_at(&archive, 64 + length as u64, &index);
        let mut warnings = Vec::new();
        let result = RenPyPlugin::extract_rpa(&archive, &output, &mut warnings);
        assert!(result.unwrap().is_empty());
        assert!(!output.join("oversized.rpy").exists());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let warning = &warnings[0];
        assert!(
            warning.contains("oversized.rpy") && warning.contains("64 MiB"),
            "{warning}"
        );
    }

    #[test]
    fn rpa_security_skips_overflowing_prefixed_offsets() {
        for setitems in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("scripts.rpa");
            let output = dir.path().join("extracted");
            let mut index = rpa_range_index(&[("prefixed.rpy", -1, 2)]);
            let tuple = index.iter().position(|&byte| byte == 0x86).unwrap();
            index.splice(tuple..tuple + 1, [b'U', 1, b'x', 0x87]);
            if !setitems {
                index.remove(3); // Remove MARK and use SETITEM instead of SETITEMS.
                let end = index.len() - 2;
                index[end] = b's';
            }
            write_rpa_index_at(&archive, 64, &index);
            let mut warnings = Vec::new();
            let result = RenPyPlugin::extract_rpa(&archive, &output, &mut warnings);
            assert!(result.unwrap().is_empty());
            assert!(!output.join("prefixed.rpy").exists());
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let warning = &warnings[0];
            assert!(
                warning.contains("prefixed.rpy") && warning.contains("archive size"),
                "{warning}"
            );
        }
    }

    #[test]
    fn rpa_security_rejects_index_inflation_over_limit() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("scripts.rpa");
        let mut index = rpa_range_index(&[("valid.rpy", 34, 16)]);
        // Trailing bytes after STOP leave the index valid to the old parser.
        index.resize(64 * 1024 * 1024 + 1, b'0');
        write_rpa_index_at(&archive, 64, &index);
        let output = dir.path().join("extracted");
        let error = RenPyPlugin::extract_rpa(&archive, &output, &mut Vec::new()).unwrap_err();
        assert!(
            matches!(error, locust_core::error::LocustError::ParseError { ref message, .. } if message.contains("RPA index exceeds 64 MiB")),
            "{error}"
        );
    }

    #[test]
    fn rpa_security_accepts_index_at_inflation_limit() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("scripts.rpa");
        let output = dir.path().join("extracted");
        let mut index = rpa_range_index(&[("valid.rpy", 34, 16)]);
        index.resize(64 * 1024 * 1024, b'0');
        write_rpa_index_at(&archive, 64, &index);
        assert_eq!(
            RenPyPlugin::extract_rpa(&archive, &output, &mut Vec::new()).unwrap(),
            [output.join("valid.rpy")]
        );
        assert_eq!(
            fs::read(output.join("valid.rpy")).unwrap(),
            b"\"Valid sibling\"\n"
        );
    }

    #[test]
    fn rpa_security_rejects_index_offset_past_archive() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("scripts.rpa");
        fs::write(&archive, b"RPA-3.0 ffffffffffffffff 00000000\n").unwrap();
        let output = dir.path().join("extracted");
        let error = RenPyPlugin::extract_rpa(&archive, &output, &mut Vec::new()).unwrap_err();
        assert!(
            matches!(error, locust_core::error::LocustError::ParseError { ref message, .. } if message.contains("index offset") && message.contains("archive size")),
            "{error}"
        );
    }

    #[test]
    fn rpa_security_injection_never_writes_traversal_members_outside_game() {
        assert_rpa_security_injection(|_, _| {});
    }

    #[test]
    fn rpa_security_injection_warnings_survive_unsubscribed_cache_rebuild() {
        assert_rpa_security_injection(|archive, output| {
            // Register the warning callsite on an unsubscribed thread, as another
            // parallel test can do while a thread-local capture is active.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let mut warnings = Vec::new();
                        let extracted =
                            RenPyPlugin::extract_rpa(archive, output, &mut warnings).unwrap();
                        assert_eq!(extracted, [output.join("scripts/valid.rpy")]);
                        assert_eq!(warnings.len(), 1, "{warnings:?}");
                        assert!(warnings[0].contains("../escape.rpy"), "{warnings:?}");
                        tracing::callsite::rebuild_interest_cache();
                    })
                    .join()
                    .unwrap();
            });
        });
    }

    fn assert_rpa_security_injection(before_inject: impl FnOnce(&Path, &Path)) {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("scripts.rpa");
        let game = dir.path().join("game");
        let staging = dir.path().join("staging");
        fs::create_dir_all(&staging).unwrap();
        fs::write(
            &archive,
            build_rpa(&[
                ("../escape.rpy", b"\"Unsafe member\"\n".to_vec()),
                ("scripts/valid.rpy", b"\"Valid sibling\"\n".to_vec()),
            ]),
        )
        .unwrap();
        let mut valid =
            StringEntry::new("scripts.rpa#valid.rpy#1", "Valid sibling", archive.clone());
        valid.translation = Some("Hermano válido".into());
        let mut malicious = StringEntry::new(
            "scripts.rpa#../escape.rpy#1",
            "Unsafe member",
            archive.clone(),
        );
        malicious.translation = Some("No escribir".into());
        before_inject(&archive, &dir.path().join("unsubscribed"));
        let report = RenPyPlugin::inject_rpa_inner(
            &game,
            &staging,
            &HashSet::from([archive.clone()]),
            &[valid, malicious],
            &HashSet::new(),
        )
        .unwrap();
        assert!(!dir.path().join("escape.rpy").exists());
        assert_eq!(report.strings_written, 1);
        assert_eq!(report.strings_skipped, 1);
        assert_eq!(report.files_written, [game.join("scripts/valid.rpy")]);
        assert_eq!(
            fs::read_to_string(game.join("scripts/valid.rpy")).unwrap(),
            "\"Hermano válido\"\n"
        );
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        let warning = &report.warnings[0];
        assert!(warning.contains("../escape.rpy"), "{warning}");
        assert!(warning.contains("unsafe RPA member path"), "{warning}");
        assert!(
            warning.contains(&archive.display().to_string()),
            "{warning}"
        );
    }

    #[test]
    fn rpa_rpyc_twin_lookup_uses_the_name_set() {
        let mut names = HashSet::from([
            "scripts/exact.rpy",
            "scripts/case.rpy",
            "other/path.rpy",
            "scripts/extension.RPY",
            "scripts/café.rpy",
        ]);
        for (name, expected) in [
            ("scripts/exact.rpyc", true),
            ("scripts/Case.rpyc", false),
            ("scripts/path.rpyc", false),
            ("scripts/extension.rpyc", false),
            ("scripts/lone.rpyc", false),
            ("scripts/café.rpyc", true),
            ("scripts/exact.rpy", false),
            ("", false),
        ] {
            assert_eq!(RenPyPlugin::has_rpy_twin(&names, name), expected, "{name}");
        }
        names.remove("scripts/exact.rpy");
        assert!(!RenPyPlugin::has_rpy_twin(&names, "scripts/exact.rpyc"));
        names.insert("scripts/lone.rpy");
        assert!(RenPyPlugin::has_rpy_twin(&names, "scripts/lone.rpyc"));
    }

    #[test]
    fn rpa_rpyc_twins_require_exact_names_in_either_index_order() {
        let mut files = vec![
            (
                "scripts/exact.rpyc",
                tiny_rpyc(&["Skip this compiled twin!"]),
            ),
            ("images/title.png", b"image bytes".to_vec()),
            ("scripts/Case.rpyc", tiny_rpyc(&["Keep the case mismatch!"])),
            ("scripts/path.rpyc", tiny_rpyc(&["Keep the path mismatch!"])),
            ("scripts/lone.rpyc", tiny_rpyc(&["Keep the lone script!"])),
            ("scripts/case.rpy", b"\"Case source!\"\n".to_vec()),
            ("other/path.rpy", b"\"Other path source!\"\n".to_vec()),
            ("scripts/exact.rpy", b"\"Exact source!\"\n".to_vec()),
            ("audio/theme.ogg", b"audio bytes".to_vec()),
        ];
        let mut expected = vec![
            ("scripts/Case.rpyc", "Keep the case mismatch!"),
            ("scripts/path.rpyc", "Keep the path mismatch!"),
            ("scripts/lone.rpyc", "Keep the lone script!"),
            ("scripts/case.rpy", "Case source!"),
            ("other/path.rpy", "Other path source!"),
            ("scripts/exact.rpy", "Exact source!"),
        ];
        for reverse in [false, true] {
            if reverse {
                files.reverse();
                expected.reverse();
            }
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("scripts.rpa");
            let output = dir.path().join("extracted");
            fs::write(&archive, build_rpa(&files)).unwrap();

            let extracted = RenPyPlugin::extract_rpa(&archive, &output, &mut Vec::new()).unwrap();
            assert_eq!(
                extracted,
                expected
                    .iter()
                    .map(|(name, _)| output.join(name))
                    .collect::<Vec<_>>()
            );
            assert!(!output.join("scripts/exact.rpyc").exists());
            assert!(!output.join("images/title.png").exists());
            assert!(!output.join("audio/theme.ogg").exists());
            for (name, _) in &expected {
                let (_, bytes) = files.iter().find(|(member, _)| member == name).unwrap();
                assert_eq!(fs::read(output.join(name)).unwrap(), *bytes);
            }

            let entries = RenPyPlugin::new().extract(&archive).unwrap();
            assert_eq!(entries.len(), expected.len());
            for (entry, (_, source)) in entries.iter().zip(&expected) {
                assert_eq!(entry.source, *source);
                assert_eq!(entry.file_path, archive);
            }
        }
    }

    #[test]
    fn test_scan_pickle_strings() {
        let p = tiny_pickle(&["Hola, soy [sRocky.name].", "paula.known"]);
        let got = scan_pickle_strings(&p);
        assert_eq!(got, vec!["Hola, soy [sRocky.name].", "paula.known"]);
    }

    #[test]
    fn test_dialogue_heuristic() {
        assert!(is_renpy_dialogue_like("Hola, soy [sRocky.name]."));
        assert!(is_renpy_dialogue_like("Yes"));
        assert!(!is_renpy_dialogue_like("paula.known == False"));
        assert!(!is_renpy_dialogue_like("not paulaChat[1]"));
        assert!(!is_renpy_dialogue_like("store.thing"));
        assert!(!is_renpy_dialogue_like("game/kNPCs/npc_paula.rpy"));
        assert!(!is_renpy_dialogue_like("some_variable_name"));
    }

    #[test]
    fn test_harvest_rpyc_strings() {
        let blob = tiny_rpyc(&["Welcome to Area 69!", "flag_done == True"]);
        let got = harvest_rpyc_strings(&blob);
        assert_eq!(got, vec!["Welcome to Area 69!"]);
    }

    #[test]
    fn test_harvest_rpyc_strings_rejects_decompression_bomb() {
        // The pickle decompresses to just over the 64 MiB cap (MAX_PICKLE_SIZE)
        // AND contains a genuinely harvestable dialogue string. If the size cap
        // did not reject this, `harvest_rpyc_strings` would return that string —
        // so an empty result here can only be explained by the limit kicking in,
        // not by some unrelated parsing failure. Paired with the "under limit"
        // test below, which uses the identical shape and DOES harvest the
        // string, this proves the limit — not something else — is decisive.
        const OVER_LIMIT_FILLER: usize = 65 * 1024 * 1024; // pickle > 64 MiB decompressed
        let pickle = tiny_pickle_padded(OVER_LIMIT_FILLER, &["Welcome to Area 69!"]);
        let blob = wrap_pickle_as_rpyc(&pickle);

        let got = harvest_rpyc_strings(&blob);
        assert!(
            got.is_empty(),
            "bomb-shaped stream must be rejected without panicking, and must not \
             leak the harvestable string it contains"
        );
    }

    #[test]
    fn test_harvest_rpyc_strings_under_limit_is_harvested() {
        // Identical shape to the bomb test above, but padded to stay well UNDER
        // the 64 MiB cap: decompression must succeed and the dialogue string
        // must be harvested. This is the control case proving the empty result
        // in the bomb test is caused specifically by exceeding the size limit.
        const UNDER_LIMIT_FILLER: usize = 1024 * 1024; // 1 MiB, comfortably under the cap
        let pickle = tiny_pickle_padded(UNDER_LIMIT_FILLER, &["Welcome to Area 69!"]);
        let blob = wrap_pickle_as_rpyc(&pickle);

        let got = harvest_rpyc_strings(&blob);
        assert_eq!(got, vec!["Welcome to Area 69!"]);
    }

    #[test]
    fn test_inject_rpyc_filter_writes_file() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_rpycf_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        fs::create_dir_all(dir.join("game")).unwrap();

        let mut e = StringEntry::new(
            "scripts.rpa#a.rpyc#s0",
            "Welcome to \"Area 69\"!",
            dir.join("scripts.rpa"),
        );
        e.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        e.translation = Some("¡Bienvenido a \"Área 69\"!".to_string());

        let plugin = RenPyPlugin::new();
        let report = plugin.inject(&dir, &[e]).unwrap();
        assert_eq!(report.strings_written, 1);

        let content =
            fs::read_to_string(dir.join("game").join("zzz_locust_translate.rpy")).unwrap();
        assert!(content.contains("say_menu_text_filter"));
        assert!(content.contains(r#""Welcome to \"Area 69\"!": "¡Bienvenido a \"Área 69\"!""#));
    }

    #[test]
    fn test_inject_rpyc_filter_chains_previous_filter() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_rpycf_chain_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        fs::create_dir_all(dir.join("game")).unwrap();

        let mut e = StringEntry::new("scripts.rpa#a.rpyc#s0", "Hello!", dir.join("scripts.rpa"));
        e.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        e.translation = Some("¡Hola!".to_string());

        let plugin = RenPyPlugin::new();
        let report = plugin.inject(&dir, &[e]).unwrap();
        assert_eq!(report.strings_written, 1);
        assert_eq!(report.files_modified, 1);

        let content =
            fs::read_to_string(dir.join("game").join("zzz_locust_translate.rpy")).unwrap();
        // Must capture whatever filter the game already had installed and call
        // it first, rather than unconditionally replacing config.say_menu_text_filter.
        assert!(content.contains("locust_previous_filter = config.say_menu_text_filter"));
        assert!(content.contains("if locust_previous_filter is not None:"));
        assert!(content.contains("text = locust_previous_filter(text)"));
    }

    #[test]
    fn test_inject_rpyc_filter_also_translates_screen_text() {
        // Ren'Py applies say_menu_text_filter to dialogue and menu choices
        // only. Screen text (text, textbutton, label, tooltips) is looked up
        // in the default language's string table instead, so the same pairs
        // must go there too; a translation the game already defines wins.
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_rpycf_screen_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        fs::create_dir_all(dir.join("game")).unwrap();

        let mut e = StringEntry::new("archive.rpa#screens.rpyc#s0", "Return", dir.join("x"));
        e.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        e.translation = Some("Volver".to_string());

        let report = RenPyPlugin::new().inject(&dir, &[e]).unwrap();
        assert_eq!(report.strings_written, 1);

        let content =
            fs::read_to_string(dir.join("game").join("zzz_locust_translate.rpy")).unwrap();
        assert!(content.contains("renpy.game.script.translator.strings[None]\n"));
        // The lookup is wrapped, not filled: the game's own answer comes first.
        assert!(content.contains("new = locust_previous_translate(old)"));
        assert!(content.contains("return locust_translations.get(old, new)"));
        // Dialogue the say filter already translated is not translated again.
        assert!(content.contains("if new == old and old not in locust_translated:"));
        assert!(content.contains("locust_string_table.translate = locust_translate_string"));
        assert!(!content.contains(".translations"));
        let map_at = content.find("locust_translations = {").unwrap();
        let wrap_at = content.find("locust_string_table.translate =").unwrap();
        assert!(map_at < wrap_at);
    }

    #[test]
    fn test_inject_rpyc_filter_zero_translations_does_not_write_file() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_rpycf_empty_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        fs::create_dir_all(dir.join("game")).unwrap();

        let mut e = StringEntry::new("scripts.rpa#a.rpyc#s0", "Hello!", dir.join("scripts.rpa"));
        e.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        e.translation = None; // no qualifying translation

        let plugin = RenPyPlugin::new();
        let report = plugin.inject(&dir, &[e]).unwrap();
        assert_eq!(report.files_modified, 0);
        assert_eq!(report.strings_written, 0);

        assert!(
            !dir.join("game").join("zzz_locust_translate.rpy").exists(),
            "no-op filter file must not be written when there is nothing to translate"
        );
    }

    #[test]
    fn test_inject_rpyc_filter_zero_translations_removes_stale_filter() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_rpycf_stale_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let game_dir = dir.join("game");
        fs::create_dir_all(&game_dir).unwrap();

        // Simulate a previous run's generated filter file (and compiled twin)
        // left over from when translations existed.
        fs::write(
            game_dir.join("zzz_locust_translate.rpy"),
            "# Generated by Locust\ninit 999 python:\n    pass\n",
        )
        .unwrap();
        fs::write(
            game_dir.join("zzz_locust_translate.rpyc"),
            b"stale compiled twin",
        )
        .unwrap();

        let mut e = StringEntry::new("scripts.rpa#a.rpyc#s0", "Hello!", dir.join("scripts.rpa"));
        e.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        e.translation = None; // no qualifying translation this run

        let plugin = RenPyPlugin::new();
        let report = plugin.inject(&dir, &[e]).unwrap();
        assert_eq!(report.strings_written, 0);
        assert_eq!(
            report.files_modified, 1,
            "removing the stale filter is itself a modification and must be reported"
        );

        assert!(
            !game_dir.join("zzz_locust_translate.rpy").exists(),
            "stale filter file must be removed when no translations qualify"
        );
        assert!(
            !game_dir.join("zzz_locust_translate.rpyc").exists(),
            "stale compiled twin must be removed when no translations qualify"
        );
    }

    #[test]
    fn test_inject_rpyc_filter_reconciles_written_and_skipped() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_rpycf_reconcile_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        fs::create_dir_all(dir.join("game")).unwrap();

        let mut translated =
            StringEntry::new("scripts.rpa#a.rpyc#s0", "Hello!", dir.join("scripts.rpa"));
        translated.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        translated.translation = Some("¡Hola!".to_string());

        let mut missing =
            StringEntry::new("scripts.rpa#a.rpyc#s1", "Bye!", dir.join("scripts.rpa"));
        missing.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        missing.translation = None;

        let mut same_as_source =
            StringEntry::new("scripts.rpa#a.rpyc#s2", "OK", dir.join("scripts.rpa"));
        same_as_source.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        same_as_source.translation = Some("OK".to_string());

        let entries = vec![translated, missing, same_as_source];
        let plugin = RenPyPlugin::new();
        let report = plugin.inject(&dir, &entries).unwrap();

        assert_eq!(report.strings_written, 1);
        assert_eq!(report.strings_skipped, 2);
        assert_eq!(
            report.strings_written + report.strings_skipped,
            entries.len(),
            "written + skipped must reconcile with total entries considered"
        );
    }

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("renpy")
    }

    fn temp_renpy_dir() -> tempfile::TempDir {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_renpy_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        copy_dir(&fixture_dir(), &dir);
        dir_guard
    }

    fn copy_dir(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in walkdir::WalkDir::new(src).follow_links(false) {
            let entry = entry.unwrap();
            let rel = entry.path().strip_prefix(src).unwrap();
            let dest = dst.join(rel);
            if entry.file_type().is_dir() {
                fs::create_dir_all(&dest).unwrap();
            } else {
                fs::copy(entry.path(), &dest).unwrap();
            }
        }
    }

    #[test]
    fn test_detect_renpy_dir() {
        let dir = fixture_dir();
        let plugin = RenPyPlugin::new();
        assert!(plugin.detect(&dir));
    }

    #[test]
    fn test_detect_renpy_file() {
        let file = fixture_dir().join("game").join("script.rpy");
        let plugin = RenPyPlugin::new();
        assert!(plugin.detect(&file));
    }

    #[test]
    fn test_detect_non_renpy() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_notrenpy_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RenPyPlugin::new();
        assert!(!plugin.detect(&dir));
    }

    #[test]
    fn path_heuristic_regression_text_and_resources() {
        for text in [
            "{i}tap-tap-tap!{/i}",
            "{b}Wow!{/b}",
            "{color=#f00}Stop{/color}",
            r#"She said \"no\""#,
            r#"She said \\"no\\""#,
            r"Line one\nLine two",
            "{w}...{/w}",
            r#"\"no\""#,
            r"Line\nTwo",
            r"Back\\slash",
            r"It\'s",
            r"One\ two",
            "{i}either/or{/i}",
            "yes/no",
            "1/2",
            "gui/[theme]/button",
            "gui/100%/button",
            "gui/foo\tbar",
            "gui/foo\u{a0}bar",
            "{i/gui",
            "gui/foo}",
            "{{gui/foo}}",
        ] {
            assert!(
                !is_file_reference(text),
                "Dialogue rejected as path: {text:?}"
            );
        }
        for path in [
            "gui/button.png",
            "images/bg/room.jpg",
            "audio/sfx/click.ogg",
            r"C:\games\x\y.txt",
            "scripts/label.rpy",
            "#ff00ff",
            "gui/button",
            "images/bg/room",
            "audio/sfx/click",
            "video/intro",
            "fonts/body",
            "scripts/label",
            "./cache/item",
            "../cache/item",
            "/cache/item",
            "packs/chapter.data",
            r"C:\games\x\y",
            "{i}images/bg/room{/i}",
        ] {
            assert!(
                is_file_reference(path),
                "Resource accepted as text: {path:?}"
            );
        }
    }

    #[test]
    fn path_heuristic_regression_extract_content() {
        let script = r##"define button = "gui/button.png"
define room = "images/bg/room.jpg"
define click = "audio/sfx/click.ogg"
define save = "C:\games\x\y.txt"
define source = "scripts/label.rpy"
define tint = "#ff00ff"
define button_dir = "gui/button"
image room = "images/bg/room.jpg"
image button = "gui/button.png"
label path_dialogue:
    "{i}tap-tap-tap!{/i}"
    e "{b}Wow!{/b}"
    "{color=#f00}Stop{/color}"
    e "She said \"no\""
    "Line one\nLine two"
    e "{w}...{/w}"
    "\"no\""
    e "Line\nTwo"
    "Back\\slash"
    e "It\'s"
    "One\ two"
    return
"##;
        let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), script);
        let expected = [
            ("{i}tap-tap-tap!{/i}", None),
            ("{b}Wow!{/b}", Some("e")),
            ("{color=#f00}Stop{/color}", None),
            (r#"She said \"no\""#, Some("e")),
            (r"Line one\nLine two", None),
            ("{w}...{/w}", Some("e")),
            (r#"\"no\""#, None),
            (r"Line\nTwo", Some("e")),
            (r"Back\\slash", None),
            (r"It\'s", Some("e")),
            (r"One\ two", None),
        ];
        assert_eq!(
            entries.len(),
            expected.len(),
            "Extracted entries: {entries:?}"
        );
        for (index, (entry, (text, speaker))) in entries.iter().zip(expected).enumerate() {
            assert_eq!(entry.source, text);
            assert_eq!(entry.context.as_deref(), speaker, "{text}");
            assert_eq!(entry.tags, ["dialogue"], "{text}");
            assert_eq!(entry.metadata["label"], "path_dialogue", "{text}");
            assert_eq!(entry.id, format!("script.rpy#{}", index + 11));
        }
    }

    #[test]
    fn test_extract_say_statements() {
        let plugin = RenPyPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let hello = entries.iter().find(|e| e.source == "Hello, world!");
        assert!(
            hello.is_some(),
            "entries: {:?}",
            entries
                .iter()
                .map(|e| (&e.id, &e.source))
                .collect::<Vec<_>>()
        );
        assert_eq!(hello.unwrap().context, Some("e".to_string()));

        let narrator = entries
            .iter()
            .find(|e| e.source == "This is the narrator speaking.");
        assert!(narrator.is_some());
        assert!(narrator.unwrap().context.is_none());
    }

    #[test]
    fn data_and_screen_blocks_hold_no_say_statements() {
        // `fit "contain"` looks like `speaker "text"` and `"key": {` like
        // narration, but neither can be a say statement where it stands:
        // translating them would break the screen or the saved data.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script.rpy");
        fs::write(
            &script,
            r#"default academy_state = {
    "mc": {
        "unlocked": True,
        "quest": _("Find the key"),
    },
}
default lore_entries = [
    "A lore entry a screen shows.",
]
screen phone():
    add "avatar":
        fit "contain"
    text "Messages"
layeredimage city:
    attribute centre:
        "city_centre"
transform pulse: # loops
    "glow"
style phone_bar:
    left_bar "phone_bar"
image eileen blink:
    "eileen_open"
init:
    image sky:
        "sky_day"
    label inner:
        "Inner narration."
label start:
    "Narration."
    e "Hello."
"#,
        )
        .unwrap();
        let rows: Vec<_> = RenPyPlugin::extract_file(&script)
            .unwrap()
            .into_iter()
            .map(|e| e.source)
            .collect();
        assert_eq!(
            rows,
            [
                "Find the key",
                "A lore entry a screen shows.",
                "Messages",
                "Inner narration.",
                "Narration.",
                "Hello."
            ]
        );
    }

    #[test]
    fn add_mode_ids_hash_the_whole_say_statement_like_renpy_does() {
        // Ren'Py hashes the statement's whole code (`Say.get_code`): who,
        // attributes, text, then nointeract / id / arguments / with in that
        // order. An explicit `id` is the block ID. A block whose ID the game
        // does not know is ignored, so the line stays untranslated (25% of
        // CelebrityHunter 0.30's lines). Expected IDs and lines are what Ren'Py
        // 8.1's own `translate` command wrote for this script.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            [
                "label start:",
                "    p rindo \"Legal!\"",
                "    p rindo  feliz   \"Two attrs.\"",
                "    p \"With a transition.\" with vpunch",
                "    p rindo \"Attr and with.\" with hpunch",
                "    p \"No interact.\" nointeract",
                "    p \"Explicit id.\" id start_custom_1",
                "    p rindo \"Id and with.\" id start_custom_2 with hpunch",
                "    p \"Args.\"(multiple=2)",
                "    p \"Args spaced.\" (multiple = 2)",
                "    \"Ana\" happy \"String speaker attr.\"",
                "    p \"Dissolve with.\" with Dissolve(0.5)",
                "    centered \"Centered line.\"",
                "    centered \"Centered with.\" with vpunch",
                "    \"Narration with.\" with vpunch",
                "    \"Narration id.\" id start_nar_1",
                "    p \"Args str.\" (what_prefix=\"a, b\", interact=True)",
                "    p \"Args kw spaced.\" ( interact = True , what_suffix = \"x\" )",
                "    p \"Tail order.\" with vpunch nointeract",
                "    p rindo \"Comment after.\" with vpunch # trailing comment",
                "    p \"Twice.\"",
                "    p \"Twice.\"",
                "    p rindo \"Twice.\"",
                "    menu:",
                "        p \"Question?\"",
                "        \"Yes\":",
                "            p \"Inside.\"",
                "    p \"Hello\" id start_71f1ff39",
                "    p \"Hi\"",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        assert_eq!(entries.len(), 27);
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            [
                "start_00d8c267",
                "start_108e6b4d",
                "start_2418c2aa",
                "start_fd0f8c34",
                "start_1d992b75",
                "start_custom_1",
                "start_custom_2",
                "start_30d82c0e",
                "start_6dc01f3d",
                "start_6780645f",
                "start_b3e90b6e",
                "start_cc7454e4",
                "start_8655b48a",
                "start_7d6bcf1d",
                "start_nar_1",
                "start_7ec34ae3",
                "start_854bb57d",
                "start_6ded7a0a",
                "start_135aa64e",
                "start_279b8480",
                "start_279b8480_1",
                "start_3daf8faf",
                "start_8e396f82",
                // A say line inside a choice body interacts as usual.
                "start_28c39d25",
                "start_71f1ff39",
                "start_71f1ff39_1",
            ],
            "{tl}"
        );
        // The translation keeps every clause, as in Ren'Py's own template.
        for line in [
            "    # p rindo feliz \"Two attrs.\"",
            "    p rindo feliz \"T\"",
            "    # p rindo \"Id and with.\" id start_custom_2 with hpunch",
            "    p rindo \"T\" id start_custom_2 with hpunch",
            "    centered \"T\" with vpunch",
            "    \"T\" id start_nar_1",
            "    p \"T\" (interact=True , what_suffix=\"x\" )",
            "    p \"T\" nointeract with vpunch",
            "    p \"T\" (what_prefix=\"a, b\", interact=True)",
            "    p \"T\" nointeract",
        ] {
            assert!(tl.lines().any(|l| l == line), "missing {line:?} in\n{tl}");
        }
    }

    #[test]
    fn add_mode_ids_use_the_label_renpy_tracks() {
        // Ren'Py reads `label name[(params)] [hide]:` with an optional
        // comment. A hidden label keeps the previous label for IDs, a local
        // `.sub` is `<last global label>_sub`, and a screen's `label "T":` is
        // not a label. Expected IDs are what Ren'Py 8.1's own `translate`
        // command wrote for this script.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            [
                "define p = Character(\"P\")",
                "label start:",
                "    p \"In start.\"",
                "label commented: # a note",
                "    p \"In commented.\"",
                "label params(a=1, b=\"x\"):",
                "    p \"In params.\"",
                "label hidden hide:",
                "    p \"In hidden.\"",
                "label .local_one:",
                "    p \"In local one.\"",
                "label .local_two:",
                "    p \"In local two.\"",
                "label  spaced :  # spaces",
                "    p \"In spaced.\"",
                "label tab_comment:#tight",
                "    p \"In tab comment.\"",
                "    return",
                "screen s():",
                "    label \"T\":",
                "        xalign 0.5",
                "label after_screen:",
                "    p \"Before.\"",
                "    return",
                "label ünïcode:",
                "    p \"Unicode label.\"",
                "    return",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        entries.retain(|entry| entry.tags.iter().any(|tag| tag == "dialogue"));
        assert_eq!(entries.len(), 10);
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            [
                "start_dec3e1a1",
                "commented_c93c15d4",
                "params_b4ad45a4",
                "params_85a305c7",
                "hidden_local_one_a77ca24e",
                "hidden_local_two_89605e23",
                "spaced_722415e8",
                "tab_comment_d980a16f",
                "after_screen_fa9c3b89",
                "ünïcode_4bdbfe7d",
            ],
            "{tl}"
        );
    }

    #[test]
    fn menu_headers_with_a_comment_or_a_name_are_menus() {
        // `menu: # note` is a menu; its choices go to the string table, not
        // dialogue blocks. `menu name:` is also a label for the lines after
        // it. Expected IDs are what Ren'Py 8.1's own `translate` command wrote.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            [
                "define p = Character(\"P\")",
                "default x = 0",
                "label start:",
                "    p \"Before.\"",
                "    menu: # a note",
                "        \"Choice one.\" if x == 0:",
                "            p \"In one.\"",
                "        \"Choice two.\":",
                "            p \"In two.\"",
                "    menu named_menu: # another",
                "        \"Choice three.\":",
                "            p \"In three.\"",
                "    p \"After.\"",
                "    return",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        let choices: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "menu"))
            .map(|entry| entry.source.as_str())
            .collect();
        assert_eq!(choices, ["Choice one.", "Choice two.", "Choice three."]);
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            [
                "start_fa9c3b89",
                "start_abd547e9",
                "start_deca8174",
                "named_menu_0d6a202a",
                "named_menu_b8aab0a8",
            ],
            "{tl}"
        );
    }

    #[test]
    fn strings_inside_open_brackets_are_not_says() {
        // A `$` line or a `default` value that leaves a bracket open goes on
        // over the next lines as one logical line (Ren'Py's lexer joins
        // them), so a string standing alone on one of those lines is part of
        // the expression, never a say. Written as a say block it was dead
        // (Sovereign `multi_notify.rpy`, PhotoHunt `$ wt_info = (`); it goes
        // to the strings table, and Replace still rewrites it in place.
        let rows = RenPyPlugin::extract_content(
            Path::new("script.rpy"),
            r#"label start:
    $ renpy.notify(
        ("A longer notification "
        "in two parts."))
    $ info = (
        "Piece one\n"
        "Piece two\n")
    $ data = {
        "key": "value",
    }
    e "Real say."
    return
default notes = (
    "Note one.",
    "Note two.",
)
label after:
    "Narration."
"#,
        );
        let rows: Vec<(&str, &str, Option<&str>)> = rows
            .iter()
            .map(|entry| {
                (
                    entry.source.as_str(),
                    entry.tags[0].as_str(),
                    entry.metadata.get("label").and_then(|v| v.as_str()),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("in two parts.", "ui_label", None),
                ("Piece one\\n", "ui_label", None),
                ("Piece two\\n", "ui_label", None),
                ("Real say.", "dialogue", Some("start")),
                ("Note one.", "ui_label", None),
                ("Note two.", "ui_label", None),
                ("Narration.", "dialogue", Some("after")),
            ]
        );

        // Replace writes such a string where it stands.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script.rpy");
        fs::write(
            &script,
            "label start:\n    $ info = (\n        \"Piece one\\n\"\n        \"Piece two\\n\")\n    return\n",
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        assert_eq!(entries.len(), 2);
        entries[0].translation = Some("Parte uno\\n".into());
        assert_eq!(
            plugin.inject(dir.path(), &entries).unwrap().strings_written,
            1
        );
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            "label start:\n    $ info = (\n        \"Parte uno\\n\"\n        \"Piece two\\n\")\n    return\n"
        );
    }

    #[test]
    fn crafted_label_or_speaker_cannot_add_statements() {
        // A project database can come from someone else. A label or speaker
        // holding a line break would put new statements into the game's
        // translation file; such rows stay out of translation blocks.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(
            game.join("script.rpy"),
            "label start:\n    e \"One.\"\n    e \"Two.\"\n    \"Three.\"\n    e \"Four.\"\n    e \"Five.\"\n    \"Ana Paz\" happy \"Six.\"\n    \"Seven.\"\n    e \"Eight.\" with Dissolve(0.5)\n    e \"Nine.\" id python\n    e \"Ten.\"\n    e \"Eleven.\"\n    e \"Twelve.\" with dissolve\n    e \"Thirteen.\"\n    e \"Fourteen.\"\n    e \"Fifteen.\"\n    \"Sixteen.\"\n    e \"Seventeen.\"\n    e \"\"\"Eighteen.\n\n    Nineteen.\"\"\" with Dissolve(1.0)\n",
        )
        .unwrap();
        // A script outside the game folder must not vouch for code.
        fs::write(
            dir.path().join("evil.rpy"),
            format!(
                "{}    e \"Seventeen.\" with renpy.quit()\n",
                "\n".repeat(17)
            ),
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 18);
        // A statement keyword as the who makes the line another statement;
        // `l.name` refuses a keyword as an id.
        entries[13]
            .metadata
            .insert(SAY_PREFIX_KEY.into(), serde_json::json!("jump expression"));
        entries[14]
            .metadata
            .insert(SAY_SUFFIX_KEY.into(), serde_json::json!("id if"));
        // Ren'Py skips a CR inside a string without ending the escape before
        // it, so this would close `old` early and run the call.
        entries[15].metadata.remove("label");
        entries[15].source = "x\\\r\"+str(renpy.quit())#".into();
        entries[16].file_path = game.join("..").join("evil.rpy");
        entries[16].metadata.insert(
            SAY_SUFFIX_KEY.into(),
            serde_json::json!("with renpy.quit()"),
        );
        // Prefix and suffix are written back as code: a stored one must be a
        // plain form, or the code on the game's own line, or the row gets no
        // block.
        entries[9]
            .metadata
            .insert(SAY_PREFIX_KEY.into(), serde_json::json!("$ renpy.quit() #"));
        entries[10]
            .metadata
            .insert(SAY_SUFFIX_KEY.into(), serde_json::json!("(x=renpy.quit())"));
        // On Windows `D:x.rpy` names a drive: joined to `tl/es` it would
        // write outside the translation folder.
        entries[12].file_path = PathBuf::from(format!("{}/D:x.rpy", game.display()));
        assert_eq!(entries[5].context.as_deref(), Some("\"Ana Paz\" happy"));
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        entries[0].metadata.insert(
            "label".into(),
            serde_json::json!("start:\n    $ renpy.quit()\nlabel x"),
        );
        entries[1].metadata.remove(SAY_PREFIX_KEY);
        entries[1].context = Some("e\n    $ renpy.quit()\n    e".into());
        entries[2]
            .metadata
            .insert("label".into(), serde_json::json!("start x"));
        // No line break: a call as the speaker would still run.
        entries[3].metadata.remove(SAY_PREFIX_KEY);
        entries[3].context = Some("$ renpy.quit() #".into());
        entries[4].file_path = game.join("x\ninit python:\n    renpy.quit()\n#.rpy");
        // A source ending in a lone backslash would escape the closing quote
        // of `old` in the strings table.
        entries[6].metadata.remove("label");
        entries[6].source = "Seven.\\".into();
        let report = plugin.inject_add(dir.path(), "es", &entries).unwrap();
        let tl_dir = game.join("tl/es");
        let mut all = String::new();
        for file in fs::read_dir(&tl_dir).unwrap() {
            all.push_str(&fs::read_to_string(file.unwrap().path()).unwrap());
        }
        assert!(!all.contains("renpy.quit"), "{all}");
        assert!(!all.contains("start x"), "{all}");
        assert!(!all.contains("Seven."), "{all}");
        assert!(!all.contains("translate es python"), "{all}");
        // Code the game's own line holds keeps its block, as does a plain
        // `with` name; crafted code sends the row to the strings table.
        assert!(all.contains("    e \"T\" with Dissolve(0.5)\n"), "{all}");
        assert!(all.contains("    e \"T\" with dissolve\n"), "{all}");
        assert!(all.contains("    old \"Ten.\"\n"), "{all}");
        assert!(all.contains("    old \"Eleven.\"\n"), "{all}");
        assert!(all.contains("    old \"Nine.\"\n"), "{all}");
        if cfg!(windows) {
            assert!(all.contains("    old \"Thirteen.\"\n"), "{all}");
        }
        assert!(!all.contains("jump expression"), "{all}");
        assert!(!all.contains("id if"), "{all}");
        assert!(all.contains("    old \"Fourteen.\"\n"), "{all}");
        assert!(all.contains("    old \"Fifteen.\"\n"), "{all}");
        assert!(all.contains("    old \"Seventeen.\"\n"), "{all}");
        // A monologue's code is checked against its own statement.
        assert!(
            all.contains("    # e \"Eighteen.\" with Dissolve(1.0)\n"),
            "{all}"
        );
        // The string speaker with its attribute keeps its block.
        assert!(all.contains("    \"Ana Paz\" happy \"T\"\n"), "{all}");
        assert!(report.strings_written >= 1, "{report:?}");
    }

    #[test]
    fn only_plain_group_statements_are_written_back() {
        for code in [
            "nvl clear",
            "voice sustain",
            "voice \"a.ogg\"",
            "voice 'a.ogg'",
            "voice clip ",
            "voice audio.ch1_001",
        ] {
            assert!(safe_group_code(code), "{code}");
        }
        for code in [
            "   nvl clear",
            "nvl\u{3000}clear",
            "voice\u{a0}clip",
            "voice clip\u{3000}",
            "voice if",
            "voice call",
            "voice show",
            "voice jump.x",
            "voice a.not",
            "voice renpy.call(\"x\")",
            "voice \"a\" + x",
            "voice f\"{x}\"",
            "voice \"unterminated",
            "voice clip:",
            "nvl clear # note",
            "voice \"a\"\nvoice \"b\"",
            "voice",
        ] {
            assert!(!safe_group_code(code), "{code:?}");
        }
    }

    #[test]
    fn voice_and_nvl_clear_join_the_next_say_block() {
        // `voice`, `voice sustain` and `nvl clear` are translatable
        // statements: consecutive ones in a block join the next say's
        // translation block, whose ID hashes every statement's code (the line
        // as written, a comment cut off but not the spaces before it). Any
        // other statement ends the group. The block repeats them, so the voice
        // still plays. Expected IDs and blocks are Ren'Py 8.1's own
        // `translate` output for this script (sandbox renpy-rt/proj-nvl2).
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(
            game.join("script.rpy"),
            [
                "define nvl_narrator = Character(None, kind=nvl)",
                "define e = Character(\"Eileen\")",
                "define clip = \"a.ogg\"",
                "label start:",
                "    \"Before.\"",
                "    nvl clear",
                "",
                "    nvl_narrator \"Eimi\"",
                "    nvl clear",
                "    \"After clear.\"",
                "    voice \"a.ogg\"",
                "    # a comment between",
                "    \"Voiced.\"",
                "    voice clip # trailing comment",
                "    voice sustain",
                "    e \"Two grouped.\"",
                "    nvl clear",
                "    $ x = 1",
                "    \"After a flush.\"",
                "    if True:",
                "        voice \"a.ogg\"",
                "    \"Not grouped.\"",
                "    voice \"a.ogg\"",
                "    voice \"ch1_001\"",
                "    return",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert!(entries
            .iter()
            .all(|entry| entry.context.as_deref() != Some("voice")));
        entries.retain(|entry| entry.tags.iter().any(|tag| tag == "dialogue"));
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        plugin.inject_add(dir.path(), "es", &entries).unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|line| line.strip_prefix("translate es "))
            .map(|line| line.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            [
                "start_0c233b8c",
                "start_7f523811",
                "start_d63a8539",
                "start_a2b12e5a",
                "start_4eac81ac",
                "start_e3a82f4f",
                "start_8893f721",
            ]
        );
        assert!(
            tl.contains(
                "translate es start_4eac81ac:\n\n    # voice clip \n    # voice sustain\n    \
                 # e \"Two grouped.\"\n    voice clip \n    voice sustain\n    e \"T\"\n"
            ),
            "{tl}"
        );
        assert!(
            tl.contains(
                "translate es start_7f523811:\n\n    # nvl clear\n    # nvl_narrator \"Eimi\"\n    \
                 nvl clear\n    nvl_narrator \"T\"\n"
            ),
            "{tl}"
        );

        // A grouped statement Locust would not write back as it is (here a
        // call) keeps the line out of translation blocks: in the strings
        // table its text is still translated and the original voice plays.
        let mut crafted = entries.clone();
        let voiced = crafted
            .iter_mut()
            .find(|entry| entry.source == "Voiced.")
            .unwrap();
        voiced.metadata.insert(
            "renpy_group".into(),
            serde_json::json!(["voice renpy.call(\"x\")"]),
        );
        plugin.inject_add(dir.path(), "es", &crafted).unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        assert!(!tl.contains("renpy.call"), "{tl}");
        assert!(!tl.contains("start_a2b12e5a"), "{tl}");

        // Ren'Py 8.5.2 hashes the say alone (its digest loop skips other
        // statements), and the block still repeats the voice. The game's own
        // Ren'Py source decides, else its version.
        let says_only = |renpy: &Path| {
            let ids: Vec<String> = {
                plugin.inject_add(dir.path(), "es", &entries).unwrap();
                fs::read_to_string(game.join("tl/es/script.rpy"))
                    .unwrap()
                    .lines()
                    .filter_map(|line| line.strip_prefix("translate es "))
                    .map(|line| line.trim_end_matches(':').to_string())
                    .collect()
            };
            fs::remove_dir_all(renpy).unwrap();
            ids
        };
        let renpy = dir.path().join("renpy");
        fs::create_dir_all(renpy.join("translation")).unwrap();
        fs::write(
            renpy.join("translation/__init__.py"),
            "    def create_translate(self, block):\n        md5 = hashlib.md5()\n        \
             for i in digest_block:\n            if isinstance(i, renpy.ast.Say):\n                \
             md5.update((code + \"\\r\\n\").encode(\"utf-8\"))\n        \
             digest = md5.hexdigest()[:8]\n",
        )
        .unwrap();
        let expected = [
            "start_0c233b8c",
            "start_cf356093",
            "start_47d566b8",
            "start_558d6907",
            "start_0d1a5cdf",
            "start_e3a82f4f",
            "start_8893f721",
        ];
        assert_eq!(says_only(&renpy), expected);
        fs::create_dir_all(&renpy).unwrap();
        fs::write(renpy.join("vc_version.py"), "version = '8.5.2.26010301'\n").unwrap();
        assert_eq!(says_only(&renpy), expected);
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        assert!(
            tl.contains("translate es start_558d6907:\n\n    # voice \"a.ogg\"\n    # \"Voiced.\"\n    voice \"a.ogg\"\n    \"T\"\n"),
            "{tl}"
        );
        // 8.5.0 and older hash the whole group.
        fs::create_dir_all(&renpy).unwrap();
        fs::write(renpy.join("vc_version.py"), "version = '8.5.0.25111603'\n").unwrap();
        assert_eq!(says_only(&renpy)[1], "start_7f523811");
    }

    #[test]
    fn byte_order_mark_does_not_hide_the_first_label() {
        // Ren'Py reads a script that starts with a UTF-8 byte order mark as
        // if it were not there, so `label start:` on line 1 names the blocks.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let content = "\u{feff}label start:\n    e \"Hello.\"\n    return\n";
        fs::write(&script, content).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].metadata.get("label").and_then(|v| v.as_str()),
            Some("start")
        );
        entries[0].translation = Some("Hola.".into());
        plugin.inject_add(dir.path(), "es", &entries).unwrap();
        let block = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        // md5("e \"Hello.\"\r\n")[:8], as Ren'Py names the block.
        assert!(block.contains("translate es start_4e73b00f:"), "{block}");

        assert_eq!(
            plugin.inject(dir.path(), &entries).unwrap().strings_written,
            1
        );
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            "\u{feff}label start:\n    e \"Hola.\"\n    return\n"
        );

        // A literal on line 1 itself is written, and the mark is kept.
        let other = game.join("other.rpy");
        fs::write(
            &other,
            "\u{feff}define gui.about = \"About text\"\nlabel other:\n    return\n",
        )
        .unwrap();
        let mut rows = RenPyPlugin::extract_file(&other).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "other.rpy#1");
        rows[0].translation = Some("Acerca de".into());
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!(report.strings_written, 1);
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            "\u{feff}define gui.about = \"Acerca de\"\nlabel other:\n    return\n"
        );
    }

    #[test]
    fn call_from_labels_name_translation_blocks() {
        // `call x from y` declares label `y`, and Ren'Py names the blocks
        // after it as after any label, even past the block holding the
        // call. A label starting with `_` only gives an alternate name.
        // Expected IDs are Ren'Py 8.1's own `translate` output for these
        // two scripts.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(
            game.join("a.rpy"),
            [
                "label start:",
                "    e \"Before.\"",
                "    if True:",
                "        call other from call_other",
                "        e \"Inside.\"",
                "    e \"After.\"",
                "    call other from .sub",
                "    e \"After local.\"",
                "    call other",
                "    e \"After plain call.\"",
                "    return",
                "label other:",
                "    e \"Other.\"",
                "    return",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        fs::write(
            game.join("b.rpy"),
            [
                "label start:",
                "    call other from _call_other",
                "    e \"After underscore.\"",
                "    call other from named_one # a comment",
                "    e \"After named.\"",
                "    label _hidden_like:",
                "        e \"After underscore label.\"",
                "    call screen pick(\"x from y\")",
                "    $ text = \"call a from b\"",
                "    e \"After screen.\"",
                "    return",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        // A call right after a python block counts. A file that opens with
        // an underscore label has no block label: Ren'Py names those blocks
        // with the bare digest (`1b8d9d6b`), which Locust does not write, so
        // the line goes to the strings table.
        fs::write(
            game.join("c.rpy"),
            [
                "label _intro:",
                "    e \"Intro line.\"",
                "    jump start",
                "label start2:",
                "    python:",
                "        a = 1",
                "    call other from cf",
                "    e \"After python.\"",
                "    return",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        let intro = entries
            .iter()
            .find(|entry| entry.source == "Intro line.")
            .unwrap();
        assert!(!intro.metadata.contains_key("label"));
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        plugin.inject_add(dir.path(), "es", &entries).unwrap();
        let ids = |file: &str| -> Vec<String> {
            fs::read_to_string(game.join("tl/es").join(file))
                .unwrap()
                .lines()
                .filter_map(|l| l.strip_prefix("translate es "))
                .map(|l| l.trim_end_matches(':').to_string())
                .collect()
        };
        assert_eq!(
            ids("a.rpy"),
            [
                "start_5515b415",
                "call_other_a21b36b7",
                "call_other_ffd17ac2",
                "start_sub_97a99517",
                "start_sub_513a6865",
                "other_01304f26",
            ]
        );
        assert_eq!(
            ids("b.rpy"),
            [
                "start_7031b4a6",
                "named_one_96922fd5",
                "named_one_9b05694d",
                "named_one_475e677f",
            ]
        );
        assert_eq!(ids("c.rpy"), ["cf_ebd47295"]);
    }

    #[test]
    fn triple_quoted_say_is_one_row_per_monologue() {
        // Ren'Py splits a triple-quoted say into one say per blank-line
        // paragraph, every one on the statement's first line. Expected IDs
        // are what Ren'Py 8.1's own `translate` wrote for this script.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let source = [
            "define e = Character(\"E\")",
            "\"\"\"Module header, outside any label.\"\"\"",
            "label start:",
            "    e \"\"\"Hmm, this really brings me back.",
            "",
            "    I met your father around 30 years ago, he was a",
            "    promising young man.",
            "    ",
            "    He said \"go\".\"\"\"",
            "    \"\"\"Narrator triple.",
            "",
            "    Second   paragraph  here.\"\"\" with dissolve",
            "    e happy '''Single paragraph, it's one.'''",
            "    e \"\"\"One line.\"\"\"",
            "    e \"Hmm, this really brings me back.\"",
            "    return",
            "",
        ]
        .join("\n");
        fs::write(&script, &source).unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        let dialogue: Vec<(&str, &str)> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "dialogue"))
            .map(|entry| (entry.id.as_str(), entry.source.as_str()))
            .collect();
        assert_eq!(
            dialogue,
            [
                (
                    "script.rpy#4",
                    "Hmm, this really brings me back.\n\nI met your father around 30 years \
                     ago, he was a promising young man.\n\nHe said \"go\"."
                ),
                (
                    "script.rpy#10",
                    "Narrator triple.\n\nSecond paragraph here."
                ),
                ("script.rpy#13", "Single paragraph, it's one."),
                ("script.rpy#14", "One line."),
                ("script.rpy#15", "Hmm, this really brings me back."),
            ]
        );

        for entry in &mut entries {
            entry.translation = Some(match entry.id.as_str() {
                "script.rpy#4" => "Uno.\n\nDos \"x\".\n\nTres.".into(),
                // Three paragraphs for two: the first block says them all.
                "script.rpy#10" => "S1\n\nS2\n\nS3".into(),
                _ => "T".into(),
            });
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            [
                "start_26fe05c9",
                "start_6ac05bb8",
                "start_15c0bc1f",
                "start_11ba0afe",
                "start_763567b7",
                "start_8d018c00",
                "start_b9c121e9",
                "start_26fe05c9_1",
            ],
            "{tl}"
        );
        for block in [
            "translate es start_6ac05bb8:\n\n    # e \"I met your father around 30 years ago, he \
             was a promising young man.\"\n    e \"Dos \\\"x\\\".\"\n",
            "translate es start_15c0bc1f:\n\n    # e \"He said \\\"go\\\".\"\n    e \"Tres.\"\n",
            "translate es start_11ba0afe:\n\n    # \"Narrator triple.\" with dissolve\n    \
             \"S1\" with dissolve\n    \"S2\" with dissolve\n    \"S3\" with dissolve\n",
            "translate es start_763567b7:\n\n    # \"Second paragraph here.\" with dissolve\n    \
             pass\n",
        ] {
            assert!(tl.contains(block), "{block}\n---\n{tl}");
        }

        // Replace rewrites the whole string and keeps the line count, so
        // every later row keeps its line.
        let replace = tempfile::tempdir().unwrap();
        fs::create_dir(replace.path().join("game")).unwrap();
        let script = replace.path().join("game/script.rpy");
        fs::write(&script, &source).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(replace.path()).unwrap();
        for entry in &mut entries {
            match entry.id.as_str() {
                "script.rpy#4" => entry.translation = Some("Uno.\n\nDos \"x\".\n\nTres.".into()),
                "script.rpy#10" => entry.translation = Some("Solo.".into()),
                "script.rpy#13" => entry.translation = Some("Un 'solo' párrafo.".into()),
                _ => {}
            }
        }
        let report = plugin.inject(replace.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 3);
        let replaced = fs::read_to_string(&script).unwrap();
        assert_eq!(
            replaced,
            [
                "define e = Character(\"E\")",
                "\"\"\"Module header, outside any label.\"\"\"",
                "label start:",
                "    e \"\"\"Uno.",
                "",
                "    Dos \"x\".",
                "",
                "    Tres.\"\"\"",
                "",
                "    \"\"\"Solo.\"\"\" with dissolve",
                "",
                "",
                "    e happy '''Un \\'solo\\' párrafo.'''",
                "    e \"\"\"One line.\"\"\"",
                "    e \"Hmm, this really brings me back.\"",
                "    return",
                "",
            ]
            .join("\n")
        );
        let reextracted: Vec<(String, String)> = RenPyPlugin::extract_file(&script)
            .unwrap()
            .into_iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "dialogue"))
            .map(|entry| (entry.id, entry.source))
            .collect();
        assert_eq!(
            reextracted,
            [
                ("script.rpy#4".into(), "Uno.\n\nDos \"x\".\n\nTres.".into()),
                ("script.rpy#10".into(), "Solo.".into()),
                ("script.rpy#13".into(), "Un \\'solo\\' párrafo.".into()),
                ("script.rpy#14".into(), "One line.".into()),
                (
                    "script.rpy#15".into(),
                    "Hmm, this really brings me back.".into()
                ),
            ]
        );
    }

    /// Ren'Py joins the lines of an ordinary string, and reads each run of spaces and
    /// line breaks in it as one space.
    #[test]
    fn a_say_that_spans_lines_is_one_row() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let source = [
            "define e = Character(\"E\")",
            "label start:",
            "    \"Pushing away from the table,  eager to",
            "",
            "     put some space between you.\" with dissolve",
            "    \"Ana\" happy \"Look: ''' here",
            "    \\\"and\\\" there.\"",
            "    e 'It\\'s one",
            "    line.'",
            "    e \"Word",
            "    two\"",
            // Neither is a say: a string in Python, and text on a screen.
            "    $ note = \"A note",
            "    here\"",
            "    show text \"Going",
            "    to sleep\"",
            "    e \"After.\"",
            "",
        ];
        fs::write(&script, source.join("\r\n")).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(root.path()).unwrap();
        let rows = |entries: &[StringEntry]| -> Vec<(String, String)> {
            let is_say = |entry: &&StringEntry| entry.tags.iter().any(|tag| tag == "dialogue");
            let says = entries.iter().filter(is_say);
            says.map(|entry| (entry.id.clone(), entry.source.clone()))
                .collect()
        };
        let row = |line: usize, text: &str| (format!("script.rpy#{line}"), text.to_string());
        assert_eq!(
            rows(&entries),
            [
                row(
                    3,
                    "Pushing away from the table, eager to put some space between you."
                ),
                row(6, "Look: ''' here \\\"and\\\" there."),
                row(8, "It\\'s one line."),
                row(10, "Word two"),
                row(16, "After."),
            ]
        );
        for entry in &mut entries {
            entry.translation = match entry.id.as_str() {
                "script.rpy#3" => Some("Te apartas\nde la \"mesa\".".into()),
                "script.rpy#6" => Some("Mira esto.".into()),
                "script.rpy#8" => Some("Es 'una' línea.".into()),
                "script.rpy#10" => Some("Palabra".into()),
                "script.rpy#16" => Some("Después.".into()),
                _ => None,
            };
        }

        let added = tempfile::tempdir().unwrap();
        fs::create_dir(added.path().join("game")).unwrap();
        fs::copy(&script, added.path().join("game/script.rpy")).unwrap();
        let mut copied = entries.clone();
        for entry in &mut copied {
            entry.file_path = added.path().join("game/script.rpy");
        }
        plugin.inject_add(added.path(), "es", &copied).unwrap();
        let tl = fs::read_to_string(added.path().join("game/tl/es/script.rpy")).unwrap();
        for block in [
            "    # \"Pushing away from the table, eager to put some space between you.\" with dissolve\n    \"Te apartas",
            "    # \"Ana\" happy \"Look: ''' here \\\"and\\\" there.\"\n    \"Ana\" happy \"Mira esto.\"\n",
        ] {
            assert!(tl.contains(block), "{block}\n---\n{tl}");
        }

        // Replace keeps every later row on its line, and the text on two lines, so the
        // next extraction reads the same kind of row.
        let report = plugin.inject(root.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 5, "{report:?}");
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            [
                source[0],
                source[1],
                "    \"Te apartas\\nde la",
                "    \\\"mesa\\\".\" with dissolve",
                "",
                "    \"Ana\" happy \"Mira",
                "    esto.\"",
                "    e 'Es \\'una\\'",
                "    línea.'",
                "    e \"Palabra",
                "    \"",
                source[11],
                source[12],
                source[13],
                source[14],
                "    e \"Después.\"",
                "",
            ]
            .join("\r\n")
        );
        assert_eq!(
            rows(&plugin.extract(root.path()).unwrap()),
            [
                row(3, "Te apartas\\nde la \\\"mesa\\\"."),
                row(6, "Mira esto."),
                row(8, "Es \\'una\\' línea."),
                row(10, "Palabra "),
                row(16, "Después."),
            ]
        );
    }

    #[test]
    fn monologue_replace_keeps_scripts_valid() {
        // CRLF script: a single-line statement gets two paragraphs (they
        // join, as only one fits its line), and a blank translation leaves
        // its statement as it was. A script packed in an RPA is rewritten
        // the same way.
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let source =
            "label start:\r\n    e \"\"\"One line.\"\"\"\r\n    e \"\"\"Keep me.\r\n\r\n    \
                      Second.\"\"\"\r\n    e \"Plain.\"\r\n";
        fs::write(&script, source).unwrap();
        let archive_bytes = build_rpa(&[(
            "packed.rpy",
            b"label packed:\n    e \"\"\"Packed.\n\n    Two.\"\"\"\n".to_vec(),
        )]);
        fs::write(game.join("scripts.rpa"), &archive_bytes).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(root.path()).unwrap();
        for entry in &mut entries {
            entry.translation = Some(
                match entry.source.as_str() {
                    "One line." => "A\n\nB \"q\"",
                    "Keep me.\n\nSecond." => "   ",
                    "Packed.\n\nTwo." => "Uno.\n\nDos.",
                    _ => continue,
                }
                .into(),
            );
        }
        let report = plugin.inject(root.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 2, "{report:?}");
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            source.replace("\"\"\"One line.\"\"\"", "\"\"\"A B \"q\\\"\"\"\"")
        );
        assert_eq!(
            fs::read_to_string(game.join("packed.rpy")).unwrap(),
            "label packed:\n    e \"\"\"Uno.\n\n    Dos.\"\"\"\n"
        );
        assert_eq!(fs::read(game.join("scripts.rpa")).unwrap(), archive_bytes);

        // A string speaker with attributes keeps its code; a triple quote
        // inside an ordinary string is that string's text; `rpy monologue`
        // reads only its first word.
        let rows = RenPyPlugin::extract_content(
            Path::new("script.rpy"),
            "label start:\n    \"Ana\" happy \"\"\"Hi.\n\n    Bye.\"\"\"\n    e \"Look: ''' here\"\n\
             rpy monologue single # comment\nlabel later:\n    e \"\"\"Not split.\n\n    Here.\"\"\"\n",
        );
        let rows: Vec<(&str, Option<&str>)> = rows
            .iter()
            .map(|entry| (entry.source.as_str(), entry.context.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("Hi.\n\nBye.", Some("\"Ana\" happy")),
                ("Look: ''' here", Some("e")),
            ]
        );
    }

    #[test]
    fn single_quoted_menu_choices_are_menu_strings() {
        // Sovereign writes `'About Father':`. Ren'Py translates a choice
        // through the strings table, keyed on its decoded text.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let source = [
            "label start:",
            "    menu:",
            "        'About Father':",
            "            pass",
            "        'It\\'s late' if flag:",
            "            pass",
            "        'Path a\\\\\"b':",
            "            pass",
            "    menu:",
            "        \"It's late\":",
            "            pass",
            "    return",
            "",
        ]
        .join("\n");
        fs::write(&script, &source).unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        let menu: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "menu"))
            .map(|entry| entry.source.as_str())
            .collect();
        assert_eq!(
            menu,
            ["About Father", "It\\'s late", "Path a\\\\\"b", "It's late"]
        );
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let strings = fs::read_to_string(game.join("tl/es/locust_strings.rpy")).unwrap();
        assert!(
            strings.contains("    old \"About Father\"\n    new \"[es] About Father\"\n"),
            "{strings}"
        );
        assert!(
            strings.contains("    old \"It\\'s late\"\n    new \"[es] It\\'s late\"\n"),
            "{strings}"
        );
        // `'It\'s late'` and `"It's late"` are one key to Ren'Py: a second
        // `old` for it would stop the game at load.
        assert_eq!(strings.matches("    old \"It").count(), 1, "{strings}");
        // An escaped backslash does not escape the quote after it.
        assert!(
            strings.contains("    old \"Path a\\\\\\\"b\"\n"),
            "{strings}"
        );

        // Replace keeps the single quotes and escapes a quote that would end
        // the literal.
        let replace = tempfile::tempdir().unwrap();
        fs::create_dir(replace.path().join("game")).unwrap();
        let script = replace.path().join("game/script.rpy");
        fs::write(&script, &source).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(replace.path()).unwrap();
        for entry in &mut entries {
            if entry.source == "It\\'s late" {
                entry.translation = Some("Es 'tarde'".into());
            }
        }
        plugin.inject(replace.path(), &entries).unwrap();
        let replaced = fs::read_to_string(&script).unwrap();
        assert_eq!(
            replaced,
            source.replace("'It\\'s late' if", "'Es \\'tarde\\'' if")
        );
    }

    #[test]
    fn single_quoted_speaker_strings_are_kept_as_written() {
        // Sovereign writes `'Fumiko' "..."`. Ren'Py hashes the speaker as
        // written; expected IDs are what Ren'Py 8.1's own `translate` wrote.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let source = [
            "label start:",
            "    'Fumiko' \"Well, you're at a shrine.\"",
            "    'Fumiko' happy \"Pray.\"",
            "    'Fumiko' 'All single.'",
            "    menu:",
            "        'Fumiko' \"Choose.\"",
            "        \"A\":",
            "            pass",
            "    return",
            "",
        ]
        .join("\n");
        fs::write(&script, &source).unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        let dialogue: Vec<(&str, Option<&str>)> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "dialogue"))
            .map(|entry| (entry.source.as_str(), entry.context.as_deref()))
            .collect();
        assert_eq!(
            dialogue,
            [
                ("Well, you're at a shrine.", Some("'Fumiko'")),
                ("Pray.", Some("'Fumiko' happy")),
                ("All single.", Some("'Fumiko'")),
                ("Choose.", Some("'Fumiko'")),
            ]
        );
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            [
                "start_c2256208",
                "start_077c2cad",
                "start_631ed06a",
                "start_2929028e",
            ],
            "{tl}"
        );
        assert!(tl.contains("    'Fumiko' happy \"T\""), "{tl}");

        // Replace rewrites only the text, never the speaker string.
        let replace = tempfile::tempdir().unwrap();
        fs::create_dir(replace.path().join("game")).unwrap();
        let script = replace.path().join("game/script.rpy");
        fs::write(&script, &source).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(replace.path()).unwrap();
        for entry in &mut entries {
            match entry.source.as_str() {
                "Pray." => entry.translation = Some("Reza.".into()),
                "All single." => entry.translation = Some("Todo 'simple'.".into()),
                _ => {}
            }
        }
        plugin.inject(replace.path(), &entries).unwrap();
        let replaced = fs::read_to_string(&script).unwrap();
        assert_eq!(
            replaced,
            source
                .replace("happy \"Pray.\"", "happy \"Reza.\"")
                .replace("'All single.'", "'Todo \\'simple\\'.'")
        );
    }

    #[test]
    fn single_quoted_say_lines_are_dialogue() {
        // Ren'Py's say text may use single quotes: Sovereign writes
        // `"chatear" 'Anonymous155 Donated $20. "..."'`. Expected IDs are
        // what Ren'Py 8.1's own `translate` command wrote for the same lines.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let source = [
            "define e = Character(\"E\")",
            "label start:",
            "    e 'Shut up, my so called \"boss\" told me to.'",
            "    \"chatear\" 'Anonymous155 Donated $20. \"Will this really be a 18+ stream?\"'",
            "    'Single narration.'",
            "    e 'It\\'s fine.'",
            "    e happy 'Tab\\tand newline\\n here.'",
            "    menu:",
            "        'Single choice':",
            "            pass",
            // Lines inside a string that spans lines are not statements.
            "    e \"\"\"Triple line one",
            "    I looked at him and said 'no'",
            "    and left.\"\"\"",
            "    e \"Plain string over",
            "    two lines, he said 'no'\"",
            // Single-quoted shapes that are not whole say statements.
            "    'no' if flag",
            "    'no',",
            "    e 'no' 'no'",
            // A backtick string's apostrophe opens nothing.
            "    e `It's a backtick string.`",
            // A bare single-quoted caption is a menu string, like a
            // double-quoted one.
            "    menu:",
            "        'What now?'",
            "        \"Go\":",
            "            pass",
            "    return",
            "",
        ]
        .join("\n");
        fs::write(&script, &source).unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        assert!(
            entries.iter().all(|entry| entry.source != "no"),
            "{entries:#?}"
        );
        let menu: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "menu"))
            .map(|entry| entry.source.as_str())
            .collect();
        assert_eq!(menu, ["Single choice", "What now?", "Go"]);
        let dialogue: Vec<(&str, Option<&str>)> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "dialogue"))
            .map(|entry| (entry.source.as_str(), entry.context.as_deref()))
            .collect();
        assert_eq!(
            dialogue,
            [
                ("Shut up, my so called \"boss\" told me to.", Some("e")),
                (
                    "Anonymous155 Donated $20. \"Will this really be a 18+ stream?\"",
                    Some("\"chatear\""),
                ),
                ("Single narration.", None),
                ("It\\'s fine.", Some("e")),
                ("Tab\\tand newline\\n here.", Some("e")),
                (
                    "Triple line one I looked at him and said 'no' and left.",
                    Some("e")
                ),
                ("Plain string over two lines, he said 'no'", Some("e")),
            ]
        );
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            [
                "start_4b730eb3",
                "start_fde78d28",
                "start_6e894b90",
                "start_29fc1fcb",
                "start_dd3471b8",
                "start_fcd27497",
                "start_f6f0330f",
            ],
            "{tl}"
        );

        // Replace keeps the single quotes and escapes a quote that would end
        // the literal.
        let replace = tempfile::tempdir().unwrap();
        fs::create_dir(replace.path().join("game")).unwrap();
        let script = replace.path().join("game/script.rpy");
        fs::write(&script, &source).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(replace.path()).unwrap();
        for entry in &mut entries {
            if entry.source == "It\\'s fine." {
                entry.translation = Some("Está bien, 'claro' \\'sí\\'.".into());
            }
            if entry.source == "Shut up, my so called \"boss\" told me to." {
                entry.translation = Some("Calla, mi \"jefe\".".into());
            }
            if entry.source.starts_with("Anonymous155") {
                entry.translation = Some("Anónimo donó 20 $. \"¿Será real?\"".into());
            }
        }
        plugin.inject(replace.path(), &entries).unwrap();
        let replaced = fs::read_to_string(&script).unwrap();
        assert_eq!(
            replaced,
            source
                .replace("'It\\'s fine.'", "'Está bien, \\'claro\\' \\'sí\\'.'")
                .replace(
                    "'Shut up, my so called \"boss\" told me to.'",
                    "'Calla, mi \\\"jefe\\\".'"
                )
                .replace(
                    "'Anonymous155 Donated $20. \"Will this really be a 18+ stream?\"'",
                    "'Anónimo donó 20 $. \\\"¿Será real?\\\"'"
                )
        );
    }

    #[test]
    fn names_and_interface_texts_are_found_in_every_spelling() {
        let lines = [
            ("define a = Character('Ann')", Some("Ann")),
            ("define b = Character(_('Bob'), color='#fff')", Some("Bob")),
            (
                "default c = ShopCharacter(\"Ms. Cole\", 3)",
                Some("Ms. Cole"),
            ),
            ("$ d = Character(\"Dan\")", Some("Dan")),
            ("label start:", None),
            (
                "    show text \"Going to sleep...\" with dissolve",
                Some("Going to sleep..."),
            ),
            ("    _e \"Hello\"", Some("Hello")),
            ("    passenger \"Hi\"", Some("Hi")),
            ("    小明 \"你好\"", Some("你好")),
            ("    $ renpy.notify('Saved it')", Some("Saved it")),
            ("    return", None),
            ("screen shop():", None),
            ("    textbutton 'Buy' action Return()", Some("Buy")),
            ("    textbutton _('Sell') action Return()", Some("Sell")),
            ("    text 'It\\'s closed'", Some("It\\'s closed")),
            ("init python:", None),
            ("    f = Character(\"Fay\")", Some("Fay")),
            // Names that are code, and settings of the engine.
            ("    g = getCharacter(\"gil\")", None),
            ("    h = ShopCharacter(\"hal\")", None),
            ("    $ gil = getCharacter('gil')", None),
            ("define i = Character(\"player\", dynamic = True)", None),
            ("define l = Character('player', color=\"#fff\",", None),
            ("    dynamic=True)", None),
            ("define j = DynamicCharacter(\"player_name\")", None),
            ("define k = Character(\"[player]\")", None),
            ("define config.default_language = \"english\"", None),
        ];
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let source: String = lines.iter().map(|(line, _)| format!("{line}\n")).collect();
        fs::write(&script, &source).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(root.path()).unwrap();
        let found: Vec<(&str, &str)> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.source.as_str()))
            .collect();
        let ids: Vec<String> = (1..=lines.len())
            .map(|n| format!("script.rpy#{n}"))
            .collect();
        let expected: Vec<(&str, &str)> = lines
            .iter()
            .zip(&ids)
            .filter_map(|((_, text), id)| Some((id.as_str(), (*text)?)))
            .collect();
        assert_eq!(found, expected);

        let count = entries.len();
        for entry in &mut entries {
            entry.translation = Some("L'X".into());
        }
        let report = plugin.inject(root.path(), &entries).unwrap();
        assert_eq!(report.strings_written, count, "{report:?}");
        let replaced = fs::read_to_string(&script).unwrap();
        for ((line, text), new) in lines.iter().zip(replaced.lines()) {
            let expected = match text {
                Some(text) if line.contains(&format!("'{text}'")) => line.replace(text, "L\\'X"),
                Some(text) => line.replace(text, "L'X"),
                None => line.to_string(),
            };
            assert_eq!(new, expected);
        }
    }

    #[test]
    fn dotted_speakers_are_say_statements() {
        // Ren'Py's speaker is an expression: Sovereign speaks through
        // `mc.c "..."`. Expected IDs are what Ren'Py 8.1's own `translate`
        // command wrote for the same lines.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        let source = [
            "label start:",
            "    mc.c \"Shit, what am I doing daydreaming?\"",
            "    em.c happy \"Going out so soon?\"",
            "    menu:",
            "        mc.c \"Pick one.\"",
            "        \"A\":",
            "            pass",
            // Dotted shapes that are not a speaker.
            "    obj.method(\"Not a line.\")",
            "    a.b = \"Not a line.\"",
            "    a.b=\"Not a line.\"",
            "    mc. \"Not a line.\"",
            "    x.5 \"Not a line.\"",
            "    show.x \"Not a line.\"",
            "    return",
            "",
        ]
        .join("\n");
        fs::write(&script, &source).unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        let dialogue: Vec<(&str, Option<&str>)> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "dialogue"))
            .map(|entry| (entry.source.as_str(), entry.context.as_deref()))
            .collect();
        assert_eq!(
            dialogue,
            [
                ("Shit, what am I doing daydreaming?", Some("mc.c")),
                ("Going out so soon?", Some("em.c")),
                ("Pick one.", Some("mc.c")),
            ]
        );
        assert!(
            entries.iter().all(|entry| entry.source != "Not a line."),
            "{entries:#?}"
        );
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            ["start_0f2f4223", "start_9c0af52c", "start_df0a6036"],
            "{tl}"
        );
        assert!(tl.contains("    em.c happy \"T\""), "{tl}");

        // Replace rewrites only the text of a dotted speaker's line.
        let replace = tempfile::tempdir().unwrap();
        fs::create_dir(replace.path().join("game")).unwrap();
        let script = replace.path().join("game/script.rpy");
        fs::write(&script, &source).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(replace.path()).unwrap();
        for entry in &mut entries {
            if entry.source == "Going out so soon?" {
                entry.translation = Some("¿Ya te vas?".into());
            }
        }
        plugin.inject(replace.path(), &entries).unwrap();
        let replaced = fs::read_to_string(&script).unwrap();
        assert_eq!(
            replaced,
            source.replace("\"Going out so soon?\"", "\"¿Ya te vas?\"")
        );
    }

    #[test]
    fn characters_named_like_screen_properties_still_speak() {
        // Ren'Py reads `tag "..."` in a label as a say statement: only its
        // statement keywords are reserved. The Pilgrimage's protagonist is
        // `tag`. Expected IDs are what Ren'Py 8.1's own `translate` wrote.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            [
                "define tag = Character(\"Tag\")",
                "label start:",
                "    tag \"But...\"",
                "    tag happy \"All of us.\"",
                "    return",
                "screen s():",
                "    tag menu",
                // Header forms the no-say tracking does not see: string-valued
                // properties still never become dialogue.
                "init -1 screen t():",
                "    style_prefix \"radio\"",
                "    variant \"small\"",
                "    size_group \"navigation\"",
                "init -1 layeredimage girl:",
                "    group outfit prefix \"dress\"",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        let dialogue: Vec<(&str, Option<&str>)> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "dialogue"))
            .map(|entry| (entry.source.as_str(), entry.context.as_deref()))
            .collect();
        assert_eq!(
            dialogue,
            [("But...", Some("tag")), ("All of us.", Some("tag"))]
        );
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(ids, ["start_29225632", "start_700a8452"], "{tl}");
    }

    #[test]
    fn local_labels_take_the_global_label_of_their_block() {
        // IDs follow the last label in script order, but the global label a
        // local `.sub` is named after belongs to its block: the named menu
        // inside `if` does not reach the top level. Local menus are menus,
        // and Ren'Py names accept any character from U+00A0 to U+FFFD.
        // Expected IDs are what Ren'Py 8.1's own `translate` command wrote.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            [
                "define p = Character(\"P\")",
                "label start:",
                "    p \"In start.\"",
                "    if True:",
                "        menu choose:",
                "            \"A\":",
                "                pass",
                "    p \"Mid.\"",
                "label .sub:",
                "    p \"In sub.\"",
                "    menu .msub:",
                "        \"B\":",
                "            p \"In msub.\"",
                "label ナオ・ミ:",
                "    p \"Katakana label.\"",
                "    return",
                // A sibling block starts from its parent's global label.
                "label a:",
                "    if x:",
                "        menu m:",
                "            \"C\":",
                "                pass",
                "    if y:",
                "        label .s:",
                "            p \"S.\"",
                "    return",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        let choices: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "menu"))
            .map(|entry| entry.source.as_str())
            .collect();
        assert_eq!(choices, ["A", "B", "C"]);
        for entry in &mut entries {
            entry.translation = Some("T".into());
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let tl = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<&str> = tl
            .lines()
            .filter_map(|l| l.strip_prefix("translate es "))
            .map(|l| l.trim_end_matches(':'))
            .collect();
        assert_eq!(
            ids,
            [
                "start_dec3e1a1",
                "choose_e0a6035a",
                "start_sub_98cb2764",
                "start_msub_85c2c5e1",
                "a_s_7fa14783",
            ],
            "{tl}"
        );
        // Ren'Py's id for that say is `ナオ・ミ_6937880a`, but it reads a
        // block header with `\w+`, which stops at `・`: the block would stop
        // the file from parsing, so the say goes to the strings table.
        let strings = fs::read_to_string(game.join("tl/es/locust_strings.rpy")).unwrap();
        assert!(
            strings.contains("    old \"Katakana label.\"\n"),
            "{strings}"
        );
    }

    #[test]
    fn say_code_leaves_out_what_it_does_not_model() {
        // `p @ "x"` has no temporary attributes: Ren'Py writes `p "x"`.
        let code = renpy_say_code(r#"p @ "x""#, false).unwrap();
        assert_eq!((code.prefix.as_str(), code.suffix.as_str()), ("p", ""));
        // Ren'Py reads `Dissolve (0.5)` as one `with` expression.
        assert_eq!(renpy_say_code(r#"p "x" with Dissolve (0.5)"#, false), None);
        // Unbalanced or unterminated tails keep the speaker-only fallback.
        assert_eq!(renpy_say_code(r#"p "x" (a=")"#, false), None);
        assert_eq!(renpy_say_code(r#"p "x" with f(1"#, false), None);
        assert_eq!(renpy_say_code(r#"p "x" then"#, false), None);
    }

    #[test]
    fn add_mode_ignores_stored_say_parts_that_extraction_cannot_produce() {
        // The parts are written into the game's script; a database edited to
        // hold a line break or a non-identifier id gets no block, and the
        // strings table translates the line instead.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            "label start:
    p \"Hi\"
",
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        entries[0].translation = Some("Hola".into());
        entries[0].metadata.insert(
            SAY_SUFFIX_KEY.into(),
            "with x
    $ y = 1"
                .into(),
        );
        entries[0].metadata.insert(
            SAY_ID_KEY.into(),
            "x:
    $ y"
            .into(),
        );
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        assert!(!game.join("tl/es/script.rpy").exists());
        let strings = fs::read_to_string(game.join("tl/es/locust_strings.rpy")).unwrap();
        assert!(
            strings.contains("    old \"Hi\"\n    new \"Hola\"\n"),
            "{strings}"
        );
        assert!(!strings.contains("$ y"), "{strings}");
    }

    #[test]
    fn add_mode_encodes_typed_newlines_in_script_row_translations() {
        // The editor inserts a real newline on Enter, and imports may bring
        // CRLF. Script rows keep their escapes, so translations are written
        // as script text, and a final or escaped backslash can no longer end
        // the literal early. Checked against Ren'Py 8:
        // - say lines are read by the script lexer: `\n` is a line break but
        //   `\t`/`\r` become the letters t/r, and a raw newline shows as a
        //   space. So a newline becomes `\n`, a tab stays raw, a CR is dropped;
        // - `translate strings` lines are read by Python eval, which cannot
        //   parse a raw newline (the game does not start): every control
        //   character becomes an escape.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            "label start:\n    e \"Hello there.\"\n    $ x = _(\"The end\")\n",
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        assert_eq!(entries.len(), 2);
        entries[0].translation = Some("Hola\r\nqué tal.\tYa".into());
        entries[1].translation = Some(format!("{}\nfin\t.", r#"Fin \\"aquí\"#));
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let blocks = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let say = format!("    e \"Hola{}qué tal.\tYa\"", r"\n");
        assert!(blocks.lines().any(|l| l == say), "{blocks}");
        let table = fs::read_to_string(game.join("tl/es/locust_strings.rpy")).unwrap();
        assert!(
            table
                .lines()
                .any(|l| l == r#"    new "Fin \\\"aquí\\\nfin\t.""#),
            "{table}"
        );
    }

    #[test]
    fn replace_mode_writes_typed_tabs_in_script_text_like_add_mode() {
        // Say lines, `centered`, menu choices and monologues are read by
        // Ren'Py's script lexer, which turns `\t` and `\r` into the letters
        // t and r (Ren'Py 8.1.1 and 8.3.7 `lexer.py` dequote). So a typed tab
        // stays raw and a CR is dropped, as Add mode writes them; a backslash
        // typed before a dropped CR stays a backslash. Screen text and code
        // are Python expressions, where `\t` is a tab: they keep the escape.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            concat!(
                "screen probe():\n",
                "    text \"Screen line\"\n",
                "label start:\n",
                "    e \"Say line\"\n",
                "    centered \"Centered line\"\n",
                "    menu:\n",
                "        \"Choice line\":\n",
                "            pass\n",
                "    $ note = _(\"Code line\")\n",
                "    e 'Single line'\n",
                "    e \"\"\"Mono line.\"\"\"\n",
                "    e \"Slash line\"\n",
            ),
        )
        .unwrap();
        let mut entries = RenPyPlugin::new().extract(dir.path()).unwrap();
        for entry in &mut entries {
            entry.translation = Some(
                match entry.source.as_str() {
                    "Screen line" => "Pantalla\tuno\r\ndos",
                    "Say line" => "Di\tuno\r\ndos\rtres",
                    "Centered line" => "Centrado\tya",
                    "Choice line" => "Opción\tuno",
                    "Code line" => "Código\tuno",
                    "Single line" => "Sola\t'ya'",
                    "Mono line." => "Mono\tuno\rdos.",
                    "Slash line" => "Barra\\\rfin\\",
                    other => panic!("unexpected row {other:?}"),
                }
                .into(),
            );
        }
        let report = RenPyPlugin::new().inject(dir.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 8, "{report:?}");
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            concat!(
                "screen probe():\n",
                "    text \"Pantalla\\tuno\\r\\ndos\"\n",
                "label start:\n",
                "    e \"Di\tuno\\ndostres\"\n",
                "    centered \"Centrado\tya\"\n",
                "    menu:\n",
                "        \"Opción\tuno\":\n",
                "            pass\n",
                "    $ note = _(\"Código\\tuno\")\n",
                "    e 'Sola\t\\'ya\\''\n",
                "    e \"\"\"Mono\tunodos.\"\"\"\n",
                "    e \"Barra\\\\fin\\\\\"\n",
            )
        );
        // A second pass finds every rewritten literal again: the rows keep
        // their ids and read back as written, and the same translations
        // change nothing (rows equal to their translation are skipped).
        let written = fs::read_to_string(&script).unwrap();
        let mut fresh = RenPyPlugin::new().extract(dir.path()).unwrap();
        assert_eq!(
            fresh
                .iter()
                .map(|e| (e.id.as_str(), e.source.as_str()))
                .collect::<Vec<_>>(),
            [
                ("script.rpy#2", r"Pantalla\tuno\r\ndos"),
                ("script.rpy#4", "Di\tuno\\ndostres"),
                ("script.rpy#5", "Centrado\tya"),
                ("script.rpy#7", "Opción\tuno"),
                ("script.rpy#9", r"Código\tuno"),
                ("script.rpy#10", "Sola\t\\'ya\\'"),
                ("script.rpy#11", "Mono\tunodos."),
                ("script.rpy#12", r"Barra\\fin\\"),
            ]
        );
        for (row, old) in fresh.iter_mut().zip(&entries) {
            row.translation = old.translation.clone();
        }
        let report = RenPyPlugin::new().inject(dir.path(), &fresh).unwrap();
        assert_eq!(report.strings_written, 6, "{report:?}");
        assert_eq!(fs::read_to_string(&script).unwrap(), written);
    }

    #[test]
    fn add_mode_keeps_a_backslash_typed_before_a_lone_cr() {
        // A lone CR is dropped from a say line; the backslash before it is
        // text, so it is written as `\\` instead of escaping the next letter.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(&script, "label start:\n    e \"Hello there.\"\n").unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        entries[0].translation = Some("Barra\\\rfin".into());
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let blocks = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        assert!(
            blocks.lines().any(|l| l == r#"    e "Barra\\fin""#),
            "{blocks}"
        );
    }

    #[test]
    fn compiled_rows_are_quoted_for_the_string_table_like_renpy_does() {
        // Compiled rows hold decoded text: a real newline must be written as
        // `\n`. Ren'Py 8 cannot parse a raw newline in this string ("Could
        // not parse string") and the game does not start. These lines are
        // what Ren'Py's own `translate` command writes (quote_unicode), and a
        // Ren'Py 8 run translates them. Rows from .rpy files keep their
        // script escapes and are written as-is.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("game")).unwrap();
        let mut compiled = StringEntry::new(
            "script.rpyc#s0",
            "Mouse Wheel Up\nClick \"Rollback\"\tSide\\",
            dir.path().join("game/script.rpyc"),
        );
        compiled.tags = vec!["dialogue".into(), "rpyc".into()];
        compiled.translation = Some("Rueda arriba\nClic \"Retroceder\"".into());
        let mut source = StringEntry::new(
            "screens.rpy#12",
            r#"Te ves \"alegre\"\nhoy"#,
            dir.path().join("game/screens.rpy"),
        );
        source.tags = vec!["ui_label".into()];
        source.translation = Some(r#"You look \"cheerful\"\ntoday"#.into());
        // The same text from a compiled script writes the same `old` line,
        // which Ren'Py refuses twice: only the first row is written.
        let mut twin = StringEntry::new(
            "screens.rpyc#s4",
            "Te ves \"alegre\"\nhoy",
            dir.path().join("game/archive.rpyc"),
        );
        twin.tags = vec!["dialogue".into(), "rpyc".into()];
        twin.translation = Some("Other".into());
        let report = RenPyPlugin::new()
            .inject_add(dir.path(), "es", &[compiled, source, twin])
            .unwrap();
        assert_eq!(report.strings_skipped, 1);
        let table = fs::read_to_string(dir.path().join("game/tl/es/locust_strings.rpy")).unwrap();
        for line in [
            r#"    old "Mouse Wheel Up\nClick \"Rollback\"\tSide\\""#,
            r#"    new "Rueda arriba\nClic \"Retroceder\"""#,
            r#"    old "Te ves \"alegre\"\nhoy""#,
            r#"    new "You look \"cheerful\"\ntoday""#,
        ] {
            assert_eq!(
                table.lines().filter(|l| *l == line).count(),
                1,
                "{line}\n{table}"
            );
        }
        assert!(!table.contains("Other"), "{table}");
    }

    #[test]
    fn string_speaker_lines_extract_the_dialogue() {
        // `"Name" "text"`: a string speaker, as games without Character
        // definitions write it. The dialogue is the second string.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            r#"label start:
    "Ana" "Are they still talking?"
    "Ana" happy "Again."
    "Ana"  happy  sad "Spaced."
    """Triple."""
    "Only narration." with dissolve
"#,
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        let rows: Vec<_> = entries
            .iter()
            .map(|e| (e.id.as_str(), e.source.as_str(), e.context.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("script.rpy#2", "Are they still talking?", Some("\"Ana\"")),
                ("script.rpy#3", "Again.", Some("\"Ana\" happy")),
                ("script.rpy#4", "Spaced.", Some("\"Ana\" happy sad")),
                ("script.rpy#5", "Triple.", None),
                ("script.rpy#6", "Only narration.", None),
            ]
        );
        // Direct injection rewrites the dialogue, never the speaker.
        assert_eq!(
            replace_extracted_literal(
                r#"    "Ana" "Are they still talking?""#,
                1,
                "Are they still talking?",
                "Siguen hablando?"
            )
            .as_deref(),
            Some(r#"    "Ana" "Siguen hablando?""#)
        );
        // Translation blocks use Ren'Py's statement code, speaker and
        // attributes included: these are the IDs Ren'Py's own `translate`
        // command gives these lines.
        entries.truncate(3);
        for entry in &mut entries {
            entry.translation = Some(format!("ES {}", entry.source));
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let blocks = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        for (id, code, translated) in [
            (
                "e4cb8b8b",
                r#""Ana" "Are they still talking?""#,
                r#""Ana" "ES Are they still talking?""#,
            ),
            (
                "0c86175e",
                r#""Ana" happy "Again.""#,
                r#""Ana" happy "ES Again.""#,
            ),
            (
                "56f8be6f",
                r#""Ana" happy sad "Spaced.""#,
                r#""Ana" happy sad "ES Spaced.""#,
            ),
        ] {
            assert!(
                blocks.contains(&format!("translate es start_{id}:")),
                "{blocks}"
            );
            assert_eq!(expected_say_hash(code), id);
            assert!(blocks.contains(&format!("    # {code}\n")), "{blocks}");
            assert!(blocks.contains(&format!("    {translated}\n")), "{blocks}");
        }
    }

    #[test]
    fn test_extract_menu_choices() {
        let plugin = RenPyPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let left = entries.iter().find(|e| e.source == "Go left");
        assert!(left.is_some());
        assert!(left.unwrap().tags.contains(&"menu".to_string()));

        let right = entries.iter().find(|e| e.source == "Go right");
        assert!(right.is_some());
        assert!(right.unwrap().tags.contains(&"menu".to_string()));
    }

    fn assert_menu_dialogue(
        entries: &[StringEntry],
        text: &str,
        speaker: Option<&str>,
        label: &str,
    ) {
        let entry = entries
            .iter()
            .find(|entry| entry.source == text)
            .unwrap_or_else(|| panic!("Missing dialogue: {text}"));
        assert_eq!(entry.context.as_deref(), speaker, "{text}");
        assert_eq!(entry.tags, ["dialogue"], "{text}");
        assert_eq!(entry.metadata["label"], label, "{text}");
    }

    #[test]
    fn menu_regression_branch_say_and_add_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = game.join("script.rpy");
        fs::write(
            &script,
            r#"define e = Character("Eileen")
label start:
    menu:
        "Choose a route"
        "First":
            e "A visible branch line."
            "A visible narration line."
        "Second":
            e "Another visible branch line."
    e "An outside line."
"#,
        )
        .unwrap();
        let mut entries = RenPyPlugin::extract_file(&script).unwrap();
        assert_eq!(entries.len(), 8);
        for (text, speaker, line) in [
            ("A visible branch line.", Some("e"), 6),
            ("A visible narration line.", None, 7),
            ("Another visible branch line.", Some("e"), 9),
            ("An outside line.", Some("e"), 10),
        ] {
            assert_menu_dialogue(&entries, text, speaker, "start");
            let entry = entries.iter().find(|entry| entry.source == text).unwrap();
            assert_eq!(entry.id, format!("script.rpy#{line}"));
        }
        for text in ["Choose a route", "First", "Second"] {
            let entry = entries.iter().find(|entry| entry.source == text).unwrap();
            assert_eq!(entry.tags, ["menu"]);
            assert!(entry.context.is_none());
            assert!(!entry.metadata.contains_key("label"));
        }

        for entry in &mut entries {
            entry.translation = Some(format!("Translated {}", entry.source));
        }
        RenPyPlugin::new()
            .inject_add(dir.path(), "es", &entries)
            .unwrap();
        let blocks = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        assert_eq!(blocks.matches("translate es start_").count(), 4);
        for code in [
            r#"e "A visible branch line.""#,
            r#""A visible narration line.""#,
            r#"e "Another visible branch line.""#,
            r#"e "An outside line.""#,
        ] {
            assert!(blocks.contains(&format!("translate es start_{}:", expected_say_hash(code))));
            assert!(blocks.contains(&format!("    # {code}\n")));
        }
        let strings = fs::read_to_string(game.join("tl/es/locust_strings.rpy")).unwrap();
        for text in ["Choose a route", "First", "Second"] {
            assert!(strings.contains(&format!("    old \"{text}\"\n")));
        }
    }

    #[test]
    fn menu_regression_nested_and_control_flow_scopes() {
        let content = r#"label start:
    if flag:
        menu:
            "Outer":
                e "Before inner."
                menu:
                    "Inner":
                        e "Inner branch."
                        "Inner narration."
                "After inner."
            "Other":
                e "Other branch."
        "After outer."
    while flag:
        menu:
            "Loop":
                e "Loop branch."
        e "After loop menu."
    menu:
        "Last":
            e "Last branch."
    return
label next:
    "Next label."
"#;
        let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), content);
        for (text, speaker) in [
            ("Before inner.", Some("e")),
            ("Inner branch.", Some("e")),
            ("Inner narration.", None),
            ("After inner.", None),
            ("Other branch.", Some("e")),
            ("After outer.", None),
            ("Loop branch.", Some("e")),
            ("After loop menu.", Some("e")),
            ("Last branch.", Some("e")),
        ] {
            assert_menu_dialogue(&entries, text, speaker, "start");
        }
        assert_menu_dialogue(&entries, "Next label.", None, "next");
        assert_eq!(entries.len(), 15);
    }

    #[test]
    fn menu_regression_tabs_custom_indents_and_adjacent_menus() {
        // Exercise both tabs (counted as one, like Python blocks) and widths
        // other than four spaces; choices establish their actual child level.
        for unit in ["\t", "  ", "   "] {
            let content = [
                "label start:",
                "@menu:",
                "@@\"First\":",
                "@@@e \"First branch.\"",
                "@menu:",
                "@@\"Second\":",
                "@@@e \"Second branch.\"",
                "@@@\"Branch narration.\"",
                "@\"Outside narration.\"",
                "@menu:",
                "@@\"Third\":",
                "@@@jump done",
                "@jump done",
                "label done:",
                "@\"Done.\"",
            ]
            .join("\n")
            .replace('@', unit);
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &content);
            for (text, speaker) in [
                ("First branch.", Some("e")),
                ("Second branch.", Some("e")),
                ("Branch narration.", None),
                ("Outside narration.", None),
            ] {
                assert_menu_dialogue(&entries, text, speaker, "start");
            }
            assert_menu_dialogue(&entries, "Done.", None, "done");
            assert_eq!(entries.len(), 8);
            assert_eq!(entries[2].source, "Second");
            assert_eq!(entries[2].tags, ["menu"]);
        }
    }

    #[test]
    fn menu_regression_conditional_and_argument_choices() {
        for (line, expected) in [
            (r#""Go" if flag:"#, "Go"),
            (r#""Stay" (x=1):"#, "Stay"),
            (r#""Both" if a (x=1):"#, "Both"),
            (r#""Reverse" (x=1) if flag:"#, "Reverse"),
            (
                r#""Nested condition" (x=1) if (flag) and check(x):"#,
                "Nested condition",
            ),
            (
                r#""Complex" if values["a:b"] and {'x': 1}: # comment"#,
                "Complex",
            ),
            (r#""Args" (x=(1, 2), y="a:#b"):"#, "Args"),
            (r#""Escaped \"choice\"" if flag:"#, r#"Escaped \"choice\""#),
        ] {
            assert_eq!(extract_menu_choice(line), Some(expected), "{line}");
        }
        for line in [
            r#""Caption""#,
            r#"e "Text" if x:"#,
            r#""Missing colon" if flag"#,
            r#""Empty condition" if :"#,
            r#""Unknown suffix" nonsense:"#,
            r#""Trailing code": pass"#,
            r#""Unbalanced" (x=1:"#,
            r#""Bad delimiter" (x=1]:"#,
            r#""Bad args suffix" (x=1) nonsense:"#,
            r#""Unclosed quote" if x == "oops:"#,
            r#""Comment colon" if flag # :"#,
            r#""" if flag:"#,
        ] {
            assert_eq!(extract_menu_choice(line), None, "{line}");
        }
        let content = r#"label start:
    menu (screen="x"):
        set seen
        with dissolve
        "Go" if flag:
            e "Go branch."
        "Stay" (x=1):
            e "Stay branch."
        "Both" if a (x=1):
            e "Both branch."
    e "Text" if x:
"#;
        let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), content);
        assert_eq!(entries.len(), 7);
        for text in ["Go", "Stay", "Both"] {
            let entry = entries.iter().find(|entry| entry.source == text).unwrap();
            assert_eq!(entry.tags, ["menu"]);
            assert!(!entry.metadata.contains_key("label"));
            assert_menu_dialogue(&entries, &format!("{text} branch."), Some("e"), "start");
        }
        assert_menu_dialogue(&entries, "Text", Some("e"), "start");
    }

    #[test]
    fn menu_regression_python_comments_and_normal_extractors() {
        let content = r#"label start:
    menu:

# Unindented comments do not end menus.
        # A comment does not establish the choice indent.
        "Choice":
            python:
                "Hidden Python literal."
                value = "Hidden assigned literal."
                translated = _("Python UI")

# A comment inside Python does not end its block either.
                "Still hidden."
            e "Visible after Python."
            "Visible branch narration."
            $ label = _("Branch UI")
        "Sibling":
            pass
    "Outside."
"#;
        let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), content);
        assert_eq!(entries.len(), 7);
        for text in [
            "Hidden Python literal.",
            "Hidden assigned literal.",
            "Still hidden.",
        ] {
            assert!(!entries.iter().any(|entry| entry.source == text), "{text}");
        }
        for text in ["Python UI", "Branch UI"] {
            let entry = entries.iter().find(|entry| entry.source == text).unwrap();
            assert_eq!(entry.tags, ["ui_label"]);
        }
        assert_menu_dialogue(&entries, "Visible after Python.", Some("e"), "start");
        assert_menu_dialogue(&entries, "Visible branch narration.", None, "start");
        assert_menu_dialogue(&entries, "Outside.", None, "start");
    }

    #[test]
    fn test_extract_define_strings() {
        let plugin = RenPyPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let title = entries.iter().find(|e| e.source == "My Visual Novel");
        assert!(title.is_some());
        assert!(title.unwrap().tags.contains(&"ui_label".to_string()));
    }

    #[test]
    fn define_depth_regression_quoted_bracket_preserves_rows() {
        let script = r#"label before:
    e "Before"
define marker = "["
label start:
    e "Hello"
# ]
    e "After"
"#;
        let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), script);
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.source.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("script.rpy#2", "Before"),
                ("script.rpy#3", "["),
                ("script.rpy#5", "Hello"),
                ("script.rpy#7", "After"),
            ]
        );
        assert_menu_dialogue(&entries, "Before", Some("e"), "before");
        assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
        assert_menu_dialogue(&entries, "After", Some("e"), "start");
    }

    #[test]
    fn define_depth_regression_translatable_call_preserves_rows() {
        let script = r#"define gui.about = _("Welcome (")
label start:
    e "Hello"
"#;
        let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), script);
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.source.as_str()))
            .collect();
        assert_eq!(
            rows,
            [("script.rpy#1", "Welcome ("), ("script.rpy#3", "Hello")]
        );
        assert_eq!(entries[0].tags, ["ui_label"]);
        assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
    }

    #[test]
    fn define_depth_regression_comments_do_not_start_blocks() {
        for comment in [
            "# [",
            "# (",
            "# {",
            "# ]",
            "# )",
            "# }",
            "# ''' [",
            "# \"\"\" (",
        ] {
            let script = format!("define marker = True {comment}\nlabel start:\n    e \"Hello\"\n");
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
            assert_eq!(entries.len(), 1, "{comment}: {entries:?}");
            assert_eq!(entries[0].id, "script.rpy#3", "{comment}");
            assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
        }
    }

    #[test]
    fn define_depth_regression_escaped_quotes() {
        for define in [
            r##"define marker = "say \"(\"""##,
            r##"define marker = 'say \'(\''"##,
            r##"define marker = "say \"# [\"""##,
            r##"define marker = 'say \'# [\''"##,
        ] {
            let script = format!("{define}\nlabel start:\n    e \"Hello\"\n");
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
            assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
            assert_eq!(entries.last().unwrap().id, "script.rpy#3", "{define}");
        }
    }

    #[test]
    fn define_depth_regression_single_quoted_strings() {
        for define in [
            r#"define marker = '['"#,
            r#"define marker = 'one " [ # ('"#,
            r#"define marker = r'zażółć [ ('"#,
        ] {
            let script = format!("{define}\nlabel start:\n    e \"Hello\"\n");
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
            assert_eq!(entries.len(), 1, "{define}: {entries:?}");
            assert_eq!(entries[0].id, "script.rpy#3", "{define}");
            assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
        }
    }

    #[test]
    fn define_depth_regression_inline_triple_quoted_strings() {
        for define in [
            r##"define marker = """one " [ # (""""##,
            r##"define marker = '''one ' [ # ('''"##,
        ] {
            let script = format!("{define}\nlabel start:\n    e \"Hello\"\n");
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
            assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
            assert_eq!(entries.last().unwrap().id, "script.rpy#3", "{define}");
        }
    }

    #[test]
    fn define_depth_regression_multiline_dict_and_list_stay_hidden() {
        for (name, open, body, close) in [
            ("x", "{", r#"    "key": _("Hidden UI"),"#, "}"),
            ("y", "[", r#"    _("Hidden UI"),"#, "]"),
            ("z", "(", r#"    _("Hidden UI"),"#, ")"),
        ] {
            let script =
                format!("define {name} = {open}\n{body}\n{close}\nlabel start:\n    e \"Hello\"\n");
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
            assert_eq!(entries.len(), 1, "{name}: {entries:?}");
            assert_eq!(entries[0].id, "script.rpy#5", "{name}");
            assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
        }
    }

    #[test]
    fn define_depth_regression_nested_brackets_ignore_strings_and_comments() {
        let script = r#"define x = { # [
    "nested": [
        ")]}", # [(
        # }]) """
        _("Hidden UI"),
        (
            "path\\",
            "say \"(\"",
            'say \'[\'',
        ),
    ],
}
label start:
    e "Hello"
"#;
        let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), script);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].id, "script.rpy#14");
        assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
    }

    #[test]
    fn define_depth_regression_triple_quoted_block_contents_stay_hidden() {
        for quote in ["\"\"\"", "'''"] {
            let script = format!(
                "define values = [\n\
                 \x20   {quote}\n\
                 \x20       )]}} # comment-looking text\n\
                 \x20       \\{quote} ([{{\n\
                 \x20       \"Hidden literal.\"\n\
                 \x20       # {quote}, # [(\n\
                 \x20   _(\"Hidden UI\"),\n\
                 ]\n\
                 label start:\n\
                 \x20   e \"Hello\"\n"
            );
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
            assert_eq!(entries.len(), 1, "{quote}: {entries:?}");
            assert_eq!(entries[0].id, "script.rpy#10", "{quote}");
            assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
        }
    }

    #[test]
    fn define_depth_regression_multiline_triple_quote_without_brackets() {
        for quote in ["\"\"\"", "'''"] {
            let script = format!(
                "define marker = {quote}\n\
                 \x20   ([{{\n\
                 \x20   \"Hidden literal.\"\n\
                 \x20   # {quote}\n\
                 label start:\n\
                 \x20   e \"Hello\"\n"
            );
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
            assert_eq!(entries.len(), 1, "{quote}: {entries:?}");
            assert_eq!(entries[0].id, "script.rpy#6", "{quote}");
            assert_menu_dialogue(&entries, "Hello", Some("e"), "start");
        }
    }

    #[test]
    fn test_extract_python_i18n() {
        let plugin = RenPyPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let version = entries.iter().find(|e| e.source == "Version 1.0");
        assert!(version.is_some());
        assert!(version.unwrap().tags.contains(&"ui_label".to_string()));
    }

    fn python_block_headers() -> Vec<String> {
        let mut headers = Vec::new();
        for prefix in [
            "python",
            "init python",
            "init -1 python",
            "init 1000 python",
        ] {
            for modifiers in [
                "",
                " early",
                " hide",
                " in mystore",
                " early hide",
                " early in phone.config",
                " hide in _viewers",
                " early hide in phone.config",
            ] {
                headers.push(format!("{prefix}{modifiers}:"));
            }
        }
        headers.extend(
            [
                "init +1 python:",
                "translate japanese python:",
                "  init\t1000\tpython\thide :  ",
                "python early in phone.config: # Named store",
            ]
            .map(str::to_string),
        );
        headers
    }

    #[test]
    fn python_block_header_variants_skip_literals_keep_i18n_and_end_at_dedent() {
        for header in python_block_headers() {
            let script = format!(
                "{header}\n\
                 \x20   x = \"Hello, this is a long sentence.\"\n\
                 \x20   \"Hidden Python literal.\"\n\
                 \n\
                 # A dedented comment does not close Python.\n\
                 \x20   \"Still inside Python.\"\n\
                 \x20   translated = _(\"Translatable\")\n\
                 e \"Actual dialogue after Python.\"\n"
            );
            let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
            let rows: Vec<_> = entries
                .iter()
                .map(|entry| {
                    (
                        entry.id.as_str(),
                        entry.source.as_str(),
                        entry.tags.as_slice(),
                    )
                })
                .collect();
            assert_eq!(
                rows,
                [
                    (
                        "script.rpy#7",
                        "Translatable",
                        &["ui_label".to_string()][..]
                    ),
                    (
                        "script.rpy#8",
                        "Actual dialogue after Python.",
                        &["dialogue".to_string()][..],
                    ),
                ],
                "{header}"
            );
            assert_eq!(entries[1].context.as_deref(), Some("e"), "{header}");
        }
    }

    #[test]
    fn python_block_header_variants_allow_following_menu() {
        for header in python_block_headers() {
            let header = header.trim();
            // Exercise spaces and tabs with the header inside a label.
            for unit in ["    ", "\t"] {
                let script = format!(
                    "label start:\n\
                     @{header}\n\
                     @@\"Hidden Python literal.\"\n\
                     @menu:\n\
                     @@\"Choice\":\n\
                     @@@e \"Visible branch.\"\n\
                     @e \"Visible after menu.\"\n"
                )
                .replace('@', unit);
                let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), &script);
                assert_eq!(entries.len(), 3, "{header}, indent {unit:?}: {entries:?}");
                assert_eq!(entries[0].source, "Choice", "{header}");
                assert_eq!(entries[0].tags, ["menu"], "{header}");
                assert_menu_dialogue(&entries, "Visible branch.", Some("e"), "start");
                assert_menu_dialogue(&entries, "Visible after menu.", Some("e"), "start");
            }
        }
    }

    #[test]
    fn python_block_header_requires_complete_grammar() {
        for line in [
            "init:",
            "init 1000:",
            "init -1:",
            "python",
            "python: trailing code",
            "python_early:",
            "python unknown:",
            "python in:",
            "python in 123:",
            "python in store..nested:",
            "python in store extra:",
            "python hide early:",
            "python early early:",
            "init 1.5 python:",
            "init --1 python:",
            "init -1 not_python:",
            "translate python:",
            "translate japanese strings:",
            "# python:",
            "e \"python:\"",
            "init -1 define text = \"python:\"",
        ] {
            assert!(!is_python_block_header(line), "{line}");
        }
    }

    #[test]
    fn python_block_dedent_to_plain_init_preserves_normal_extractors() {
        let script = r#"python hide:
    "Hidden Python literal."
init 10:
    define gui.title = _("Init title")
    default setting = "Hidden default literal."
    $ text = "Hidden one-line literal."
    $ translated = _("One-line UI")
    python in mystore:
        "Hidden nested Python literal."
label start:
    e "Visible dialogue."
"#;
        let entries = RenPyPlugin::extract_content(Path::new("script.rpy"), script);
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert_eq!(entries[0].source, "Init title");
        assert_eq!(entries[0].tags, ["ui_label"]);
        assert_eq!(entries[1].source, "One-line UI");
        assert_eq!(entries[1].tags, ["ui_label"]);
        assert_menu_dialogue(&entries, "Visible dialogue.", Some("e"), "start");
    }

    #[test]
    fn test_inject_replace_roundtrip() {
        let dir_guard = temp_renpy_dir();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();

        for entry in &mut entries {
            if entry.source == "Hello, world!" {
                entry.translation = Some("Hola, mundo!".to_string());
            }
        }

        plugin.inject(&dir, &entries).unwrap();

        let content = fs::read_to_string(dir.join("game").join("script.rpy")).unwrap();
        assert!(content.contains("\"Hola, mundo!\""));
        assert!(!content.contains("\"Hello, world!\""));
    }

    #[test]
    fn test_inject_reports_the_paths_it_wrote() {
        // `locust patch` packs from the paths injection reports, because for
        // archive-shipped games the written files never become database
        // entries: extraction skips `zzz_locust*` and rewrites entry paths to
        // the .rpa. Both the in-place loose edit and the generated runtime
        // filter must therefore be reported.
        let dir_guard = temp_renpy_dir();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        for entry in &mut entries {
            if entry.source == "Hello, world!" {
                entry.translation = Some("Hola, mundo!".to_string());
            }
        }
        let mut rpyc = StringEntry::new(
            "scripts.rpa#a.rpyc#s0",
            "Compiled line",
            dir.join("game").join("scripts.rpa"),
        );
        rpyc.tags = vec!["dialogue".to_string(), "rpyc".to_string()];
        rpyc.translation = Some("Línea compilada".to_string());
        entries.push(rpyc);

        let report = plugin.inject(&dir, &entries).unwrap();

        let script = dir.join("game").join("script.rpy");
        let filter = dir.join("game").join("zzz_locust_translate.rpy");
        assert!(
            report.files_written.contains(&script),
            "the loose .rpy edited in place must be reported, got: {:?}",
            report.files_written
        );
        assert!(
            report.files_written.contains(&filter),
            "the generated runtime filter must be reported, got: {:?}",
            report.files_written
        );
    }

    #[test]
    fn test_inject_add_creates_tl_dir() {
        let dir_guard = temp_renpy_dir();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }

        plugin.inject_add(&dir, "es", &entries).unwrap();

        let tl_dir = dir.join("game").join("tl").join("es");
        assert!(tl_dir.exists());
    }

    #[test]
    fn add_mode_names_languages_as_renpy_can_read_them() {
        for (code, name) in [
            ("es", "es"),
            ("pt-BR", "pt_BR"),
            ("zh_CN", "zh_CN"),
            // `as` is a Ren'Py keyword, and a name cannot start with a digit.
            ("as", "lang_as"),
            ("419", "lang_419"),
        ] {
            let dir = temp_renpy_dir();
            let game = dir.path().join("game");
            let plugin = RenPyPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            for entry in &mut entries {
                entry.translation = Some(format!("T {}", entry.source));
            }
            let report = plugin.inject_add(dir.path(), code, &entries).unwrap();
            assert!(report.warnings.is_empty(), "{:?}", report.warnings);

            let folders: Vec<String> = fs::read_dir(game.join("tl"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(folders, [name], "{code}");
            let mut statements = 0;
            for file in walkdir::WalkDir::new(game.join("tl")) {
                let file = file.unwrap();
                if !file.file_type().is_file() {
                    continue;
                }
                let text = fs::read_to_string(file.path()).unwrap();
                for line in text.lines().filter(|line| line.starts_with("translate ")) {
                    assert!(line.starts_with(&format!("translate {name} ")), "{line}");
                    statements += 1;
                }
            }
            assert!(statements > 1, "{code}");
            let picker = fs::read_to_string(game.join("locust_languages.rpy")).unwrap();
            assert!(picker.contains(&format!("action Language(\"{name}\")")));
        }
    }

    #[test]
    fn add_mode_reports_a_language_folder_that_renpy_cannot_read() {
        let dir = temp_renpy_dir();
        let old = dir.path().join("game/tl/pt-BR");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("locust_strings.rpy"), "translate pt-BR strings:\n").unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        for entry in &mut entries {
            entry.translation = Some(format!("T {}", entry.source));
        }
        let report = plugin.inject_add(dir.path(), "es", &entries).unwrap();
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("game/tl/pt-BR"));
        assert!(old.join("locust_strings.rpy").exists());
        let picker = fs::read_to_string(dir.path().join("game/locust_languages.rpy")).unwrap();
        assert!(picker.contains("action Language(\"es\")"));
        assert!(!picker.contains("pt-BR"));
    }

    #[test]
    fn add_mode_empties_the_scripts_that_locust_left_in_an_unreadable_folder() {
        let dir = temp_renpy_dir();
        let old = dir.path().join("game/tl/pt-BR");
        fs::create_dir_all(&old).unwrap();
        fs::write(
            old.join("locust_strings.rpy"),
            "# Auto-generated by Locust \u{2014} UI strings translation\n\ntranslate pt-BR strings:\n",
        )
        .unwrap();
        fs::write(old.join("own.rpy"), "# a note of the author\n").unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        for entry in &mut entries {
            entry.translation = Some(format!("T {}", entry.source));
        }
        let report = plugin.inject_add(dir.path(), "pt-BR", &entries).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(report
            .files_written
            .contains(&old.join("locust_strings.rpy")));
        assert!(!report.files_written.contains(&old.join("own.rpy")));
        let text = fs::read_to_string(old.join("locust_strings.rpy")).unwrap();
        assert!(text.lines().all(|line| line.starts_with('#')), "{text}");
        assert_eq!(
            fs::read_to_string(old.join("own.rpy")).unwrap(),
            "# a note of the author\n"
        );
    }

    #[test]
    fn language_button_asks_for_the_screens_that_are_shown() {
        let dir = temp_renpy_dir();
        let script = build_language_picker_script(&dir.path().join("game"), "es");
        // `current_screen()` is always None in an interact callback.
        assert!(!script.contains("current_screen()"));
        assert!(script.contains("renpy.get_screen(\"main_menu\")"));
        assert!(script.contains("renpy.get_screen(\"preferences\")"));
        // The default font of Ren'Py has no emoji.
        assert!(!script.contains('\u{1F310}'));
    }

    #[test]
    fn test_reextract_after_inject_add_ignores_generated_language_picker() {
        // Add mode writes game/locust_languages.rpy (an in-game language menu).
        // Reopening the project must not import its labels as game strings.
        let dir_guard = temp_renpy_dir();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        let before: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }
        plugin.inject_add(&dir, "es", &entries).unwrap();
        // A file left by an older Locust version is skipped too.
        fs::write(
            dir.join("game").join("locust_language.rpy"),
            "screen locust_old():\n    text \"Old picker\"\n",
        )
        .unwrap();
        assert!(dir.join("game").join("locust_languages.rpy").exists());

        let after: Vec<String> = plugin
            .extract(&dir)
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(after, before);
    }

    #[test]
    fn test_inject_add_format() {
        let dir_guard = temp_renpy_dir();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }

        plugin.inject_add(&dir, "es", &entries).unwrap();

        let tl_dir = dir.join("game").join("tl").join("es");
        let content = fs::read_to_string(tl_dir.join("script.rpy")).unwrap();
        let mut expected = String::from(
            "# Auto-generated by Locust — Ren'Py translation file.\n\
             # Format: `translate <lang> <label>_<md5(code + CRLF)[:8]>:`\n\n",
        );
        for (line, code, translation) in [
            (2, r#"e "Hello, world!""#, r#"e "[es] Hello, world!""#),
            (
                3,
                r#""This is the narrator speaking.""#,
                r#""[es] This is the narrator speaking.""#,
            ),
            (9, r#"e "Goodbye!""#, r#"e "[es] Goodbye!""#),
        ] {
            expected.push_str(&format!(
                "# game/script.rpy:{line}\ntranslate es start_{}:\n\n    # {code}\n    {translation}\n\n",
                expected_say_hash(code)
            ));
        }
        expected.pop(); // The writer joins a final empty line, leaving one trailing newline.
        assert_eq!(content, expected);
        let strings = fs::read_to_string(tl_dir.join("locust_strings.rpy")).unwrap();
        assert!(strings.contains("    old \"Go left\"\n    new \"[es] Go left\"\n"));
        assert!(strings.contains("    old \"Go right\"\n    new \"[es] Go right\"\n"));
    }

    fn expected_say_hash(code: &str) -> String {
        use md5::{Digest, Md5};

        // Independently hash the complete test statement and CRLF, not the source text.
        format!("{:x}", Md5::digest(format!("{code}\r\n").as_bytes()))[..8].to_string()
    }

    #[test]
    fn add_dialogue_uses_renpy_translation_id() {
        for (statement, hash) in [
            (r#""Hello.""#, "09e39b23".to_string()),
            (r#"e "Hello.""#, expected_say_hash(r#"e "Hello.""#)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let game = dir.path().join("game");
            fs::create_dir(&game).unwrap();
            fs::write(
                game.join("script.rpy"),
                format!("label start:\n    {statement}\n"),
            )
            .unwrap();
            let plugin = RenPyPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 1);
            entries[0].translation = Some("Hola.".to_string());

            let report = plugin.inject_add(dir.path(), "es", &entries).unwrap();
            let content = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
            assert!(
                content.contains(&format!("translate es start_{hash}:")),
                "{content}"
            );
            assert!(content.contains(&format!("    # {statement}\n")));
            assert_eq!(report.strings_written, 1);
            assert_eq!(report.strings_skipped, 0);
        }
    }

    #[test]
    fn add_dialogue_numbers_repeated_statements_in_script_order() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(
            game.join("script.rpy"),
            "label start:\n    \"Yes.\"\n    \"Yes.\"\n    \"Yes.\"\n",
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 3);
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.translation = Some(format!("Sí {}.", index + 1));
        }
        entries.reverse(); // Caller/database order must not assign the suffixes.

        let report = plugin.inject_add(dir.path(), "es", &entries).unwrap();
        assert_eq!(report.strings_written, 3);
        assert_eq!(report.strings_skipped, 0);
        let content = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let base = format!("start_{}", expected_say_hash(r#""Yes.""#));
        let ids: Vec<_> = content
            .lines()
            .filter(|line| line.starts_with("translate "))
            .collect();
        assert_eq!(
            ids,
            [
                format!("translate es {base}:"),
                format!("translate es {base}_1:"),
                format!("translate es {base}_2:")
            ]
        );
        for (index, suffix) in ["", "_1", "_2"].iter().enumerate() {
            assert!(content.contains(&format!("# game/script.rpy:{}\ntranslate es {base}{suffix}:\n\n    # \"Yes.\"\n    \"Sí {}.\"\n", index + 2, index + 1)), "{content}");
        }
    }

    #[test]
    fn add_dialogue_numbering_spans_files_and_keeps_labels_and_languages_independent() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir_all(game.join("a")).unwrap();
        fs::create_dir_all(game.join("z")).unwrap();
        // Shared label metadata exercises the global ID namespace. The lexical
        // source-path order is opposite the output basenames (layout stays flat).
        fs::write(
            game.join("a/z.rpy"),
            "label start:\n    \"Yes.\"\n    \"Yes.\"\n",
        )
        .unwrap();
        fs::write(
            game.join("z/a.rpy"),
            "label start:\n    \"Yes.\"\nlabel other:\n    \"Yes.\"\n    \"Yes.\"\n",
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 5);
        for entry in &mut entries {
            entry.translation = Some(format!("Sí desde {}.", entry.id));
        }
        entries.reverse();
        let hash = expected_say_hash(r#""Yes.""#);
        for language in ["es", "fr"] {
            let report = plugin.inject_add(dir.path(), language, &entries).unwrap();
            assert_eq!(report.strings_written, 5);
            assert_eq!(report.strings_skipped, 0);
            let first = fs::read_to_string(game.join(format!("tl/{language}/z.rpy"))).unwrap();
            let second = fs::read_to_string(game.join(format!("tl/{language}/a.rpy"))).unwrap();
            let ids = |content: &str| {
                content
                    .lines()
                    .filter(|line| line.starts_with("translate "))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                ids(&first),
                [
                    format!("translate {language} start_{hash}:"),
                    format!("translate {language} start_{hash}_1:")
                ]
            );
            assert_eq!(
                ids(&second),
                [
                    format!("translate {language} start_{hash}_2:"),
                    format!("translate {language} other_{hash}:"),
                    format!("translate {language} other_{hash}_1:")
                ]
            );
            entries.rotate_left(1);
            plugin.inject_add(dir.path(), language, &entries).unwrap();
            assert_eq!(
                fs::read_to_string(game.join(format!("tl/{language}/z.rpy"))).unwrap(),
                first
            );
            assert_eq!(
                fs::read_to_string(game.join(format!("tl/{language}/a.rpy"))).unwrap(),
                second
            );
        }
    }

    #[test]
    fn add_tells_why_rows_were_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        let script = "label start:\n    \"One.\"\n    \"Two.\"\n    \"Three.\"\n";
        fs::write(game.join("script.rpy"), script).unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        entries[0].translation = Some("Uno.".into());
        entries[1].translation = Some("Two.".into());
        // The game has one translation for all the buttons with the same text.
        for (id, translation) in [
            ("a#1", Some("Empezar")),
            ("b#1", Some("Empezar")),
            ("c#1", Some("Comenzar")),
            ("d#1", None),
        ] {
            let mut row = StringEntry::new(id, "Start", game.join("screens.rpy"));
            row.tags = vec!["ui_label".into()];
            row.translation = translation.map(str::to_string);
            entries.push(row);
        }
        let report = plugin.inject_add(dir.path(), "es", &entries).unwrap();
        assert_eq!((report.strings_written, report.strings_skipped), (3, 4));
        let reasons = [("duplicate", 1), ("unchanged", 1), ("untranslated", 2)];
        let reasons = reasons.map(|(reason, count)| (reason.to_string(), count));
        assert_eq!(report.skip_reasons, reasons.into());

        // The same words in a compiled script.
        for row in &mut entries {
            row.tags.push("rpyc".into());
        }
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!(report.skip_reasons["unchanged"], 1);
        assert_eq!(report.skip_reasons["untranslated"], 2);
        assert_eq!(report.strings_skipped, 3);
    }

    #[test]
    fn a_file_with_translations_that_are_not_here_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        for name in ["a", "b"] {
            let script = format!("label {name}:\n    \"Hi.\"\n");
            fs::write(game.join(name).with_extension("rpy"), script).unwrap();
        }
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        let mut button = StringEntry::new("c#1", "Start", game.join("screens.rpy"));
        button.tags = vec!["ui_label".into()];
        entries.push(button);
        let none = plugin.inject_add(dir.path(), "es", &entries).unwrap();
        assert_eq!(none.warnings, [""; 0]);
        for row in &mut entries {
            row.translation = Some("Hola.".into());
        }
        plugin.inject_add(dir.path(), "es", &entries).unwrap();
        let read = |name: &str| fs::read_to_string(game.join("tl/es").join(name)).unwrap();
        let files = ["b.rpy", "locust_strings.rpy"];
        let before = files.map(read);

        // Cleared here, or translated in another project of the same game.
        for row in &mut entries {
            if !row.file_path.ends_with("a.rpy") {
                row.translation = None;
            }
        }
        let report = plugin.inject_add(dir.path(), "es", &entries).unwrap();
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains(": b.rpy, locust_strings.rpy. "));
        assert_eq!(files.map(read), before);
    }

    #[test]
    fn add_dialogue_reserves_ids_for_untranslated_occurrences() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(
            game.join("script.rpy"),
            "label start:\n    \"Yes.\"\n    \"Yes.\"\n    \"Yes.\"\n    \"Yes.\"\n    \"Yes.\"\n",
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 5);
        entries[1].translation = Some("Yes.".to_string());
        entries[2].translation = Some(" ".to_string());
        entries[3].translation = Some("Sí cuatro.".to_string());
        entries[4].translation = Some("Sí cinco.".to_string());
        entries.reverse();
        let report = plugin.inject_add(dir.path(), "es", &entries).unwrap();
        assert_eq!(report.strings_written, 2);
        assert_eq!(report.strings_skipped, 3);
        let content = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let hash = expected_say_hash(r#""Yes.""#);
        let ids: Vec<_> = content
            .lines()
            .filter(|line| line.starts_with("translate "))
            .collect();
        assert_eq!(
            ids,
            [
                format!("translate es start_{hash}_3:"),
                format!("translate es start_{hash}_4:")
            ]
        );
        assert!(content.contains("    \"Sí cuatro.\"\n"));
        assert!(content.contains("    \"Sí cinco.\"\n"));
    }

    #[test]
    fn dialogue_numbering_advances_past_reserved_suffix_collisions() {
        let mut allocated = HashMap::new();
        let base = "start_09e39b23";
        assert_eq!(
            renpy_numbered_translation_id(base.to_string(), &mut allocated),
            base
        );
        allocated.insert(format!("{base}_1"), 1);
        assert_eq!(
            renpy_numbered_translation_id(base.to_string(), &mut allocated),
            format!("{base}_2")
        );
    }

    #[test]
    fn add_dialogue_uses_canonical_escaped_statement() {
        for (statement, canonical) in [
            (r#""She said \"hi\" \ bye.""#, r#""She said \"hi\" \ bye.""#),
            (
                r#""She said \"hi\" \\ bye.""#,
                r#""She said \"hi\" \\ bye.""#,
            ),
            (
                r#"e "First line\nSecond line.""#,
                r#"e "First line\nSecond line.""#,
            ),
            (r#""She said \u0022hi\u0022.""#, r#""She said \"hi\".""#),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let game = dir.path().join("game");
            fs::create_dir(&game).unwrap();
            fs::write(
                game.join("script.rpy"),
                format!("label start:\n    {statement}\n"),
            )
            .unwrap();
            let plugin = RenPyPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 1);
            entries[0].translation = Some("Traducción.".to_string());

            plugin.inject_add(dir.path(), "es", &entries).unwrap();
            let content = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
            let hash = expected_say_hash(canonical);
            assert!(
                content.contains(&format!("translate es start_{hash}:")),
                "{content}"
            );
            assert!(
                content.contains(&format!("    # {canonical}\n")),
                "{content}"
            );
        }
    }

    #[test]
    fn add_preserves_order_duplicate_numbering_and_strings() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        fs::create_dir(&game).unwrap();
        fs::write(
            game.join("script.rpy"),
            "\"No label.\"\nlabel start:\n    e \"Hello.\"\n    e \"Hello.\"\n    \"Hello.\"\n    \"Bye.\"\n    $ title = _(\"UI label\")\n",
        )
        .unwrap();
        let plugin = RenPyPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 6);
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }

        let report = plugin.inject_add(dir.path(), "es", &entries).unwrap();
        assert_eq!(report.strings_written, 6);
        assert_eq!(report.strings_skipped, 0);
        let content = fs::read_to_string(game.join("tl/es/script.rpy")).unwrap();
        let ids: Vec<_> = content
            .lines()
            .filter(|line| line.starts_with("translate "))
            .collect();
        assert_eq!(
            ids,
            [
                format!("translate es start_{}:", expected_say_hash(r#"e "Hello.""#)),
                format!(
                    "translate es start_{}_1:",
                    expected_say_hash(r#"e "Hello.""#)
                ),
                "translate es start_09e39b23:".to_string(),
                format!("translate es start_{}:", expected_say_hash(r#""Bye.""#)),
            ]
        );
        assert!(content.contains("# game/script.rpy:3\n"));
        assert!(content.contains("# game/script.rpy:4\n"));
        assert!(content.contains("# game/script.rpy:5\n"));
        assert!(content.contains("# game/script.rpy:6\n"));
        assert_eq!(
            fs::read_to_string(game.join("tl/es/locust_strings.rpy")).unwrap(),
            "# Auto-generated by Locust — UI strings translation\n\ntranslate es strings:\n\n    old \"No label.\"\n    new \"[es] No label.\"\n\n    old \"UI label\"\n    new \"[es] UI label\"\n"
        );
    }

    #[test]
    #[ignore = "requires LOCUST_RENPY_TL_CORPUS pointing to real Ren'Py games"]
    fn renpy_add_ids_match_real_tl_corpus() {
        // Ignored, so it runs only when asked for: fail rather than pass
        // without checking anything when the corpus is not given.
        let root = std::env::var_os("LOCUST_RENPY_TL_CORPUS")
            .expect("Set LOCUST_RENPY_TL_CORPUS to a folder of Ren'Py games with tl/ folders");
        let mut files = 0usize;
        let mut dialogue_blocks = 0usize;
        let mut matches = 0usize;
        let mut exact_matches = 0usize;
        let mut mismatches = Vec::new();
        struct Block {
            id: String,
            base: String,
            computed: String,
            game_language: usize,
            source_file: usize,
            tl_file: usize,
            line: usize,
        }
        let mut blocks = Vec::new();
        let mut game_languages = HashMap::new();
        let mut source_files = HashMap::new();
        let mut source_paths = Vec::new();
        let mut tl_paths = Vec::new();
        // Recovery copies are not independent Ren'Py corpus data and can contain
        // recursively nested legacy backups. Inspect the game trees themselves.
        for entry in walkdir::WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                crate::discovery::is_game_entry(entry)
                    && (!entry.file_type().is_dir() || entry.file_name() != ".locust_backups")
            })
        {
            let entry = entry.unwrap();
            if !entry.file_type().is_file()
                || entry.path().extension().is_none_or(|ext| ext != "rpy")
                || !entry
                    .path()
                    .components()
                    .any(|part| part.as_os_str() == "tl")
            {
                continue;
            }
            let bytes = fs::read(entry.path()).unwrap();
            let content = String::from_utf8_lossy(&bytes);
            if content.starts_with("# Auto-generated by Locust") {
                continue; // This corpus checks IDs generated by Ren'Py itself.
            }
            files += 1;
            let tl_file = tl_paths.len();
            tl_paths.push(entry.path().to_path_buf());
            let game = entry
                .path()
                .ancestors()
                .find(|path| path.file_name().is_some_and(|name| name == "tl"))
                .unwrap()
                .parent()
                .unwrap();
            let mut pending_id = None;
            let mut language = "";
            let mut source_path = entry.path().to_string_lossy().replace('\\', "/");
            let mut source_line = 0;
            for line in content.lines() {
                let trimmed = line.trim();
                if let Some((path, number)) = trimmed
                    .strip_prefix("# ")
                    .and_then(|comment| comment.rsplit_once(':'))
                    .and_then(|(path, number)| number.parse::<usize>().ok().map(|n| (path, n)))
                {
                    if path.ends_with(".rpy") {
                        source_path = path.replace('\\', "/");
                        source_line = number;
                    }
                }
                if let Some(header) = trimmed.strip_prefix("translate ") {
                    let mut parts = header.split_whitespace();
                    language = parts.next().unwrap_or("");
                    pending_id = parts
                        .next()
                        .and_then(|id| id.strip_suffix(':'))
                        .filter(|id| *id != "strings");
                    continue;
                }
                let Some((id, code)) = pending_id.zip(trimmed.strip_prefix("# ")) else {
                    continue;
                };
                // Some TL files indent the original statement after `#` rather
                // than before it; indentation is not part of canonical code.
                let code = code.trim();
                // Identify commented say statements without the extractor's
                // file-path heuristic or restrictions on character attributes.
                let Some(quote_pos) = code.find('"') else {
                    continue;
                };
                let who = code[..quote_pos].split_whitespace().next();
                if who.is_some_and(|who| {
                    // Python/action comments may also contain quoted literals;
                    // only narration or a character token is a say statement.
                    !(who.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                        || say_who_len(who) == who.len())
                        || (is_renpy_keyword(who) && who != "centered")
                        || who == "voice"
                }) {
                    continue;
                }
                pending_id = None;
                dialogue_blocks += 1;
                // Separate the hash check from the duplicate-numbering hypotheses.
                let base_id = id.rsplit_once('_').map_or(id, |(prefix, tail)| {
                    let has_hash = prefix.rsplit_once('_').is_some_and(|(_, hash)| {
                        hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    });
                    if has_hash && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                        prefix
                    } else {
                        id
                    }
                });
                let label = base_id
                    .rsplit_once('_')
                    .map_or("unknown", |(label, _)| label);
                let actual_id = renpy_translation_id(label, code);
                if actual_id == id {
                    exact_matches += 1;
                }
                if actual_id == base_id {
                    matches += 1;
                } else if mismatches.len() < 5 {
                    mismatches.push(format!("{}: {id}", entry.path().display()));
                }
                let next_game_language = game_languages.len();
                let game_language = *game_languages
                    .entry((game.to_path_buf(), language.to_string()))
                    .or_insert(next_game_language);
                let next_source_file = source_paths.len();
                let source_file = *source_files
                    .entry((game_language, source_path.clone()))
                    .or_insert_with(|| {
                        source_paths.push(source_path.clone());
                        next_source_file
                    });
                blocks.push(Block {
                    id: id.to_string(),
                    base: base_id.to_string(),
                    computed: actual_id,
                    game_language,
                    source_file,
                    tl_file,
                    line: source_line,
                });
            }
        }
        assert!(
            dialogue_blocks > 0,
            "No dialogue blocks found in {:?}",
            root
        );
        let rate = matches as f64 * 100.0 / dialogue_blocks as f64;
        let exact_rate = exact_matches as f64 * 100.0 / dialogue_blocks as f64;
        eprintln!("Ren'Py TL corpus: {matches}/{dialogue_blocks} MD5-derived dialogue IDs matched ({rate:.4}%) across {files} TL files; unsuffixed baseline full IDs: {exact_matches}/{dialogue_blocks} ({exact_rate:.4}%).");
        let mut base_counts = HashMap::new();
        for block in &blocks {
            *base_counts
                .entry((block.game_language, block.base.as_str()))
                .or_insert(0usize) += 1;
        }
        let repeated_suffixes = blocks
            .iter()
            .filter(|block| {
                block.id != block.base
                    && base_counts[&(block.game_language, block.base.as_str())] > 1
            })
            .count();
        let canonical_suffixes = blocks
            .iter()
            .filter(|block| {
                block.id != block.base
                    && base_counts[&(block.game_language, block.base.as_str())] > 1
                    && block
                        .id
                        .strip_prefix(&format!("{}_", block.base))
                        .is_some_and(|n| {
                            n.parse::<usize>()
                                .is_ok_and(|number| number > 0 && number.to_string() == n)
                        })
            })
            .count();
        eprintln!("Repeated-base suffix format: {canonical_suffixes}/{repeated_suffixes} are unpadded _N with N >= 1; {} game/language scopes.", game_languages.len());
        let mut physical_order: Vec<_> = (0..blocks.len()).collect();
        physical_order.sort_by(|&a, &b| {
            let a = &blocks[a];
            let b = &blocks[b];
            (a.game_language, &tl_paths[a.tl_file]).cmp(&(b.game_language, &tl_paths[b.tl_file]))
        });
        let mut script_order = physical_order.clone();
        script_order.sort_by(|&a, &b| {
            let a = &blocks[a];
            let b = &blocks[b];
            (a.game_language, &source_paths[a.source_file], a.line).cmp(&(
                b.game_language,
                &source_paths[b.source_file],
                b.line,
            ))
        });
        let mut source_physical_order = physical_order.clone();
        source_physical_order.sort_by(|&a, &b| {
            let a = &blocks[a];
            let b = &blocks[b];
            (a.game_language, &source_paths[a.source_file])
                .cmp(&(b.game_language, &source_paths[b.source_file]))
        });
        let backwards = physical_order
            .windows(2)
            .filter(|pair| {
                let a = &blocks[pair[0]];
                let b = &blocks[pair[1]];
                a.tl_file == b.tl_file && a.source_file == b.source_file && a.line > b.line
            })
            .count();
        eprintln!("TL blocks with decreasing source-line comments: {backwards}");
        let mut reverse_files = physical_order.clone();
        reverse_files.sort_by(|&a, &b| {
            let a = &blocks[a];
            let b = &blocks[b];
            (
                a.game_language,
                std::cmp::Reverse(&source_paths[a.source_file]),
                a.line,
            )
                .cmp(&(
                    b.game_language,
                    std::cmp::Reverse(&source_paths[b.source_file]),
                    b.line,
                ))
        });
        let mut basename_order = physical_order.clone();
        basename_order.sort_by(|&a, &b| {
            let a = &blocks[a];
            let b = &blocks[b];
            (
                a.game_language,
                source_paths[a.source_file].rsplit('/').next(),
                a.line,
            )
                .cmp(&(
                    b.game_language,
                    source_paths[b.source_file].rsplit('/').next(),
                    b.line,
                ))
        });
        for (name, order, scope, start) in [
            ("per TL file / TL order / _1", &physical_order, 0, 1),
            ("per source file / script order / _1", &script_order, 1, 1),
            (
                "game+language / TL path then TL order / _1",
                &physical_order,
                2,
                1,
            ),
            (
                "game+language / source path then TL order / _1",
                &source_physical_order,
                2,
                1,
            ),
            (
                "game+language / source path then line / _1",
                &script_order,
                2,
                1,
            ),
            (
                "game+language / reverse source path then line / _1",
                &reverse_files,
                2,
                1,
            ),
            (
                "game+language / source basename then line / _1",
                &basename_order,
                2,
                1,
            ),
            (
                "game+language / source path then line / _0",
                &script_order,
                2,
                0,
            ),
        ] {
            let mut counts = HashMap::new();
            let mut full_allocated = HashMap::new();
            let mut current_scope = None;
            let mut numbered_matches = 0;
            let mut full_matches = 0;
            let mut suffix_matches = 0;
            for &index in order {
                let block = &blocks[index];
                let scope = match scope {
                    0 => block.tl_file,
                    1 => block.source_file,
                    _ => block.game_language,
                };
                if current_scope != Some(scope) {
                    full_allocated.clear();
                    current_scope = Some(scope);
                }
                let count = counts.entry((scope, block.base.as_str())).or_insert(0usize);
                let suffix = if *count == 0 {
                    String::new()
                } else {
                    format!("_{}", *count - 1 + start)
                };
                *count += 1;
                let expected = format!("{}{suffix}", block.base);
                if expected == block.id {
                    numbered_matches += 1;
                    if block.id != block.base
                        && base_counts[&(block.game_language, block.base.as_str())] > 1
                    {
                        suffix_matches += 1;
                    }
                }
                let expected_full = if start == 1 {
                    renpy_numbered_translation_id(block.computed.clone(), &mut full_allocated)
                } else {
                    let count = full_allocated
                        .entry(block.computed.clone())
                        .or_insert(0usize);
                    let id = if *count == 0 {
                        block.computed.clone()
                    } else {
                        format!("{}_{}", block.computed, *count - 1)
                    };
                    *count += 1;
                    id
                };
                if expected_full == block.id {
                    full_matches += 1;
                }
            }
            eprintln!("Hypothesis {name}: numbering {numbered_matches}/{dialogue_blocks} ({:.4}%); full {full_matches}/{dialogue_blocks} ({:.4}%); repeated suffixes {suffix_matches}/{repeated_suffixes} ({:.4}%).", numbered_matches as f64 * 100.0 / dialogue_blocks as f64, full_matches as f64 * 100.0 / dialogue_blocks as f64, suffix_matches as f64 * 100.0 / repeated_suffixes as f64);
        }
        // A counter scoped per label within a game/language is equivalent to the
        // game/language counter: each complete base ID already contains its label.
        eprintln!("Per-label numbering within each game/language is identical to the game/language hypotheses because the label is included in every base ID.");
        // TL encounter order best preserves the original script traversal in
        // this historical corpus. Ren'Py appends updates, so old source-line
        // comments cannot be used to reconstruct that traversal reliably.
        let mut allocated = HashMap::new();
        let mut current_game_language = None;
        let mut full_matches = 0usize;
        let mut full_mismatches = Vec::new();
        for &index in &physical_order {
            let block = &blocks[index];
            if current_game_language != Some(block.game_language) {
                allocated.clear();
                current_game_language = Some(block.game_language);
            }
            let expected = renpy_numbered_translation_id(block.computed.clone(), &mut allocated);
            if expected == block.id {
                full_matches += 1;
            } else if full_mismatches.len() < 5 {
                full_mismatches.push(format!(
                    "{}: expected {expected}, found {}",
                    tl_paths[block.tl_file].display(),
                    block.id
                ));
            }
        }
        let full_rate = full_matches as f64 * 100.0 / dialogue_blocks as f64;
        eprintln!("Shared Add numbering function: full IDs {full_matches}/{dialogue_blocks} ({full_rate:.4}%).");
        assert!(
            full_matches * 1000 >= dialogue_blocks * 994,
            "Expected at least 99.4% matching full IDs, got {full_rate:.4}%; examples: {full_mismatches:?}"
        );
        assert!(
            matches * 100 >= dialogue_blocks * 95,
            "Expected at least 95% matching IDs, got {rate:.2}%; examples: {mismatches:?}"
        );
    }

    #[test]
    fn test_entry_ids_include_line_numbers() {
        let plugin = RenPyPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        for entry in &entries {
            let parts: Vec<&str> = entry.id.split('#').collect();
            assert_eq!(parts.len(), 2, "id should be filename#line: {}", entry.id);
            assert!(
                parts[1].parse::<usize>().is_ok(),
                "second part should be a number: {}",
                entry.id
            );
        }
    }
}
