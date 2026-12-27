use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use locust_core::backup::RevisionOriginal;
use locust_core::encoding::EncodingDetector;
use locust_core::error::{LocustError, Result};
use locust_core::extraction::{Extraction, FormatPlugin, InjectionReport};
use locust_core::models::{OutputMode, StringEntry};

use crate::rpgmaker_plugins;
use crate::util::{decode_lzstring_base64_bounded, parse_err, MAX_ENTRY_DECODED};

const ARRAY_FILES: &[&str] = &[
    "Actors", "Classes", "Skills", "Items", "Weapons", "Armors", "Enemies", "States", "Troops",
];

const EXTRACTABLE_FIELDS: &[(&str, &str)] = &[
    ("name", "actor_name"),
    ("nickname", "actor_nickname"),
    ("description", "description"),
    ("profile", "description"),
    ("message1", "dialogue"),
    ("message2", "dialogue"),
    ("message3", "dialogue"),
    ("message4", "dialogue"),
];

/// System.json type arrays that are shown to the player in menus.
const SYSTEM_TYPE_ARRAYS: &[(&str, &str)] = &[
    ("armorTypes", "ui_label"),
    ("elements", "ui_label"),
    ("equipTypes", "ui_label"),
    ("skillTypes", "ui_label"),
    ("weaponTypes", "ui_label"),
];

/// Known text-display plugin command prefixes (MV code 356).
const TEXT_DISPLAY_PLUGINS: &[&str] = &[
    "D_TEXT",    // Dynamic Text plugin (shows text on screen)
    "SHOW_TEXT", // Various show-text plugins
    "T_TEXT",    // Text plugins
    "GN_TEXT",   // Game Note text
    // Gab Window (Yanfly), Destination Window and a plugin with moving texts.
    "GabText",
    "DW_SET_DESTINATION",
    "DW_目標設定",
    "DW_SET_DESTINATION_WITH_ICON",
    "DW_アイコン付き目標設定",
    "SlidingText_unit",
];

/// Argument keys in MZ plugin commands (code 357) that contain translatable text.
const MZ_TRANSLATABLE_ARG_KEYS: &[&str] = &[
    "text",        // DTextPicture text
    "destination", // DestinationWindow quest objective
    "label",       // Choice labels (may be nested JSON)
    "message",     // Various message texts
    "description", // Description fields
    "choices",     // Choice arrays (nested JSON with labels)
    // LL_GalgeChoiceWindow (the explanation of each choice), LL_InfoPopupWIndow.
    "helpText",
    "messageText",
    // WD_Quest, quest, ARPG_Core pop-up.
    "newDescription",
    "DetailNote",
    "Text",
    // VisuStella: battle log, save description, gab windows, message pop-ups.
    "Text:str",
    "Text:json",
    "text:json",
    "MessageText:json",
];

/// Arguments that hold a list as JSON, and the field of each item with its text.
const MZ_LIST_ARGS: &[(&str, &str)] = &[("choices", "label"), ("helpText", "text")];

/// The text of an argument that the plugin parses as a JSON string (type `note`).
/// In other arguments, quotes are part of the text.
fn json_string(key: &str, value: &str) -> Option<String> {
    (key.ends_with(":json") || key == "DetailNote")
        .then(|| serde_json::from_str(value).ok())
        .flatten()
}

/// D_TEXT uses a literal space after the dispatcher and, optionally, before
/// its final integer font size. Keep slices so the size spelling is preserved.
fn parse_d_text_command(command: &str) -> Option<(&str, Option<&str>)> {
    let text = command.strip_prefix("D_TEXT ")?;
    let (body, size) = match text.rsplit_once(' ').filter(|(_, size)| {
        let digits = size.strip_prefix(['+', '-']).unwrap_or(size);
        !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())
    }) {
        Some((body, size)) => (body, Some(size)),
        _ => (text, None),
    };
    if body.trim().is_empty() {
        return None;
    }
    Some((body, size))
}

/// The text of a D_TEXT whose `original` has no literal size, so that the plugin
/// does not read a last word like `2` or `\V[1]` as one: it splits words only at
/// ordinary spaces. A last word that the original has too may be a size, such as
/// a variable, and stays apart.
fn without_new_d_text_size(original: &str, text: &str) -> String {
    let text = text.trim_end_matches(' ');
    match text.rsplit_once(' ') {
        Some((start, last))
            if last.contains(|c: char| c.is_ascii_digit())
                && original.rsplit_once(' ').map(|(_, word)| word.trim()) != Some(last.trim()) =>
        {
            format!("{start}\u{a0}{last}")
        }
        _ => text.to_string(),
    }
}

/// Literal text in an allow-listed display slot, excluding asset/lookup values.
fn has_plugin_display_text(text: &str) -> bool {
    let literal = literal_display_text(text);
    let text = literal.trim();
    if !text.chars().any(char::is_alphabetic) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if matches!(lower.as_str(), "true" | "false" | "null") {
        return false;
    }
    if lower.strip_prefix('#').is_some_and(|hex| {
        matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|c| c.is_ascii_hexdigit())
    }) {
        return false;
    }
    if lower.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext,
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "bmp"
                | "gif"
                | "svg"
                | "rpgmvp"
                | "png_"
                | "ogg"
                | "m4a"
                | "mp3"
                | "wav"
                | "flac"
                | "rpgmvo"
                | "rpgmvm"
                | "ogg_"
                | "m4a_"
                | "mp4"
                | "webm"
                | "avi"
                | "mov"
                | "ttf"
                | "otf"
                | "woff"
                | "woff2"
                | "json"
                | "jsono"
                | "js"
        )
    }) {
        return false;
    }
    // Bare switch/variable references are parameters, not displayed prose.
    for prefix in ["switch", "variable", "s[", "v["] {
        if lower.strip_prefix(prefix).is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_digit() || c.is_whitespace() || "[]:_#=".contains(c))
        }) {
            return false;
        }
    }
    if lower.starts_with('$') {
        return false;
    }
    // Explicit identifier spelling (e.g. quest_id) is not a literal UI label.
    if text.contains('_') && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    true
}

/// Where the text of `<Help Description>` is in a note. VisuStella shows it instead
/// of the description, and it is the only description of a state.
fn help_in_note(note: &str) -> Option<std::ops::Range<usize>> {
    const OPEN: &str = "<help description>";
    let lower = note.to_ascii_lowercase();
    let start = lower.find(OPEN)? + OPEN.len();
    let inside = &note[start..start + lower[start..].find("</help description>")?];
    let start = start + inside.len() - inside.trim_start().len();
    let text = inside.trim();
    has_plugin_display_text(text).then(|| start..start + text.len())
}

/// The translation of a row that a language file can hold. An empty text would hide
/// the original.
fn added_translation(entry: &StringEntry) -> Option<&str> {
    let translation = entry.translation.as_deref()?;
    (!translation.trim().is_empty()).then_some(translation)
}

/// The report of an Add injection, with a reason for each row that was left out.
fn add_report(untranslated: usize, unsupported: usize) -> InjectionReport {
    let reasons = [("untranslated", untranslated), ("unsupported", unsupported)];
    InjectionReport {
        skip_reasons: (reasons.iter().filter(|(_, count)| *count > 0))
            .map(|(reason, count)| (reason.to_string(), *count))
            .collect(),
        files_modified: 0,
        strings_written: 0,
        strings_skipped: untranslated + unsupported,
        warnings: Vec::new(),
        files_written: Vec::new(),
    }
}

/// Split the non-D_TEXT display commands into dispatcher, original prefix
/// (including separator whitespace), and body. D_TEXT has its own size grammar.
fn parse_mv_display_command(command: &str) -> Option<(&str, &str, &str)> {
    let (dispatcher, rest) = command.trim_start().split_once(char::is_whitespace)?;
    if dispatcher == "D_TEXT" || !TEXT_DISPLAY_PLUGINS.contains(&dispatcher) {
        return None;
    }
    let mut body = rest.trim_start();
    // The word between the command and its text.
    let is_argument: Option<fn(&str) -> bool> = match dispatcher {
        "DW_SET_DESTINATION_WITH_ICON" | "DW_アイコン付き目標設定" => {
            Some(|word| word.bytes().all(|b| b.is_ascii_digit()))
        }
        "SlidingText_unit" => Some(|word| word == "move"),
        _ => None,
    };
    if let Some(is_argument) = is_argument {
        let (word, text) = body.split_once(char::is_whitespace)?;
        if !is_argument(word) {
            return None;
        }
        body = text.trim_start();
    }
    let prefix = &command[..command.len() - body.len()];
    Some((dispatcher, prefix, body.trim_end()))
}

/// Extract only the body of known display plugins with literal text.
/// Technical/audio/system commands are skipped.
fn extract_plugin_command_text(command: &str) -> Option<String> {
    if command.split_whitespace().next() == Some("D_TEXT") {
        return parse_d_text_command(command)
            .filter(|(body, _)| has_plugin_display_text(body))
            .map(|(body, _)| body.to_string());
    }
    // Check the body alone: a dispatcher is alphabetic even with no visible text.
    parse_mv_display_command(command)
        .filter(|(_, _, body)| has_plugin_display_text(body))
        .map(|(_, _, body)| body.to_string())
}

/// Extract translatable strings from an MZ plugin command (code 357).
/// MZ format: [pluginName, commandName, commandDesc, {args}]
/// Returns Vec of (arg_key, text_value) pairs.
fn extract_mz_plugin_command(params: &[serde_json::Value]) -> Vec<(String, String)> {
    let mut results = Vec::new();
    if params.len() < 4 {
        return results;
    }
    let args = match params[3].as_object() {
        Some(a) => a,
        None => return results,
    };

    for &key in MZ_TRANSLATABLE_ARG_KEYS {
        if let Some(val) = args.get(key).and_then(|v| v.as_str()) {
            if val.trim().is_empty() {
                continue;
            }
            if let Some((_, field)) = MZ_LIST_ARGS.iter().find(|(list, _)| *list == key) {
                if let Ok(choices_arr) = serde_json::from_str::<Vec<serde_json::Value>>(val) {
                    for (ci, choice) in choices_arr.iter().enumerate() {
                        // Each choice might be a string (nested JSON) or an object
                        let choice_obj = if let Some(s) = choice.as_str() {
                            serde_json::from_str::<serde_json::Value>(s).ok()
                        } else {
                            Some(choice.clone())
                        };
                        if let Some(obj) = choice_obj {
                            if let Some(text) = obj.get(*field).and_then(|v| v.as_str()) {
                                if has_plugin_display_text(text) {
                                    results.push((format!("{key}#{ci}#{field}"), text.to_string()));
                                }
                            }
                        }
                    }
                }
                continue;
            }
            let text = json_string(key, val).unwrap_or_else(|| val.to_string());
            if has_plugin_display_text(&text) {
                results.push((key.to_string(), text));
            }
        }
    }
    results
}

#[derive(Debug, Clone, PartialEq)]
pub enum MvMzVersion {
    Mv,
    Mz,
    Unknown,
}

pub struct RpgMakerMvPlugin;

enum DataOutput {
    Pristine(Vec<u8>),
    Encoded(String),
}

struct PreparedDataFile {
    source: Option<Vec<u8>>,
    output: Option<DataOutput>,
    report: InjectionReport,
}

impl RpgMakerMvPlugin {
    pub fn new() -> Self {
        Self
    }

    pub(crate) fn find_data_dir(path: &Path) -> Option<PathBuf> {
        if path.is_dir() {
            // Check www/data first (MV typically uses www/data/)
            let www = path.join("www").join("data");
            if www.is_dir() && Self::has_rpgmaker_json(&www) {
                return Some(www);
            }
            let direct = path.join("data");
            if direct.is_dir() && Self::has_rpgmaker_json(&direct) {
                return Some(direct);
            }
            // Fallback: return any existing data dir even without known files
            if www.is_dir() {
                return Some(www);
            }
            if direct.is_dir() {
                return Some(direct);
            }
        }
        None
    }

    /// Keep the streaming serial traversal for counts outside the parallel gate.
    /// Probe errors are handled by that traversal at their original position.
    fn has_parallel_file_count(data_dir: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(data_dir) else {
            return false;
        };
        let mut count = 0;
        for entry in entries.take(65) {
            if entry.is_err() {
                return false;
            }
            count += 1;
        }
        (2..=64).contains(&count)
    }

    fn has_rpgmaker_json(dir: &Path) -> bool {
        // Plain deploy (editor / unencrypted)
        dir.join("Actors.json").exists()
            || dir.join("System.json").exists()
            || dir.join("Map001.json").exists()
            // POR_DatabaseEncoder deploy: same stems with .jsono (LZString base64)
            || dir.join("Actors.jsono").exists()
            || dir.join("System.jsono").exists()
            || dir.join("Map001.jsono").exists()
            // Any MapNNN.jsono is enough (some titles renumber maps)
            || Self::dir_has_map_data(dir)
            // Iavra multi-pack: data/lang_*_*.json{,o}
            || Self::dir_has_iavra_lang_pack(dir)
    }

    fn dir_has_map_data(dir: &Path) -> bool {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return false;
        };
        rd.filter_map(|e| e.ok()).any(|e| {
            let name = e.file_name();
            let Some(s) = name.to_str() else {
                return false;
            };
            Self::is_map_data_name(s)
        })
    }

    fn dir_has_iavra_lang_pack(dir: &Path) -> bool {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return false;
        };
        rd.filter_map(|e| e.ok()).any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(Self::is_iavra_lang_pack_name)
        })
    }

    fn is_map_data_name(name: &str) -> bool {
        let stem = Self::strip_data_ext(name);
        let stem_lower = stem.to_ascii_lowercase();
        stem_lower.starts_with("map")
            && stem_lower.len() > 3
            && stem_lower[3..].chars().all(|c| c.is_ascii_digit())
            && (name.ends_with(".json") || name.ends_with(".jsono"))
    }

    /// `lang_{pack}_{lang}.json` / `.jsono` (Iavra multi-file path template).
    fn is_iavra_lang_pack_name(name: &str) -> bool {
        let stem = Self::strip_data_ext(name);
        if !(name.ends_with(".json") || name.ends_with(".jsono")) {
            return false;
        }
        // lang_g_en, lang_h_jp, lang_terms_zh, ...
        let Some(rest) = stem.strip_prefix("lang_") else {
            return false;
        };
        rest.contains('_')
    }

    fn strip_data_ext(name: &str) -> &str {
        name.strip_suffix(".jsono")
            .or_else(|| name.strip_suffix(".json"))
            .unwrap_or(name)
    }

    /// POR / Iavra deploy: `.jsono` is LZString.compressToBase64 of UTF-16 code units.
    fn decode_data_file_text(file_path: &Path, raw: &str) -> Result<String> {
        let is_jsono = file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsono"));
        if !is_jsono {
            return Ok(raw.to_string());
        }
        let trimmed = raw.trim();
        decode_lzstring_base64_bounded(trimmed, MAX_ENTRY_DECODED)
            .map_err(|e| parse_err(&file_path.display().to_string(), e.to_string()))
    }

    /// True when the game's data files are wrapped by a protection plugin:
    /// System.json is `{"uid", "bid", "data": "<encoded>"}` instead of the
    /// real object. Cheap check: parse System.json and look for the `data`
    /// string wrapper plus the absence of any normal top-level field.
    fn is_encrypted(data_dir: &Path) -> bool {
        for name in ["System.json", "System.jsono"] {
            let path = data_dir.join(name);
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(text) = Self::decode_data_file_text(&path, &raw) else {
                continue;
            };
            let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let Some(obj) = json.as_object() else {
                continue;
            };
            return obj.get("data").is_some_and(|d| d.is_string())
                && obj.contains_key("uid")
                && !obj.contains_key("gameTitle")
                && !obj.contains_key("terms");
        }
        false
    }

    fn detect_version(game_root: &Path) -> MvMzVersion {
        if game_root.join("js").join("rmmz_core.js").exists() {
            return MvMzVersion::Mz;
        }
        // Deployed MV games keep the engine under www/js.
        if game_root.join("js").join("rpg_core.js").exists()
            || game_root
                .join("www")
                .join("js")
                .join("rpg_core.js")
                .exists()
        {
            return MvMzVersion::Mv;
        }
        if let Ok(pkg) = std::fs::read_to_string(game_root.join("package.json")) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&pkg) {
                if let Some(ver) = v.get("version").and_then(|v| v.as_str()) {
                    if ver.starts_with("1.") {
                        return MvMzVersion::Mz;
                    }
                }
            }
        }
        MvMzVersion::Unknown
    }

    fn is_known_data_file(name: &str) -> bool {
        if !(name.ends_with(".json") || name.ends_with(".jsono")) {
            return false;
        }
        let stem = Self::strip_data_ext(name);
        let stem_lower = stem.to_lowercase();
        for af in ARRAY_FILES {
            if stem_lower == af.to_lowercase() {
                return true;
            }
        }
        if stem_lower == "system" || stem_lower == "commonevents" {
            return true;
        }
        if stem_lower.starts_with("map")
            && stem_lower.len() > 3
            && stem_lower[3..].chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
        false
    }

    fn extract_file(file_path: &Path) -> Result<Vec<StringEntry>> {
        Self::extract_file_json(file_path, &Self::read_data_json(file_path)?)
    }

    fn extract_file_json(file_path: &Path, json: &serde_json::Value) -> Result<Vec<StringEntry>> {
        let filename = file_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let stem = Self::strip_data_ext(&filename);
        let stem_lower = stem.to_lowercase();

        if stem_lower == "system" {
            return Self::extract_system(&filename, json, file_path);
        }
        if stem_lower == "commonevents" {
            return Self::extract_events_file(&filename, json, file_path);
        }
        if stem_lower.starts_with("map") {
            return Self::extract_map(&filename, json, file_path);
        }

        // Array-of-objects file
        for af in ARRAY_FILES {
            if stem_lower == af.to_lowercase() {
                return Self::extract_array_file(&filename, json, file_path);
            }
        }

        Ok(Vec::new())
    }

    fn extract_array_file(
        filename: &str,
        json: &serde_json::Value,
        file_path: &Path,
    ) -> Result<Vec<StringEntry>> {
        let mut entries = Vec::new();
        let arr = json.as_array().ok_or_else(|| LocustError::ParseError {
            file: filename.to_string(),
            message: "expected JSON array".to_string(),
        })?;

        for (idx, item) in arr.iter().enumerate() {
            if item.is_null() {
                continue;
            }
            let obj = match item.as_object() {
                Some(o) => o,
                None => continue,
            };

            for &(field, tag) in EXTRACTABLE_FIELDS {
                if let Some(val) = obj.get(field).and_then(|v| v.as_str()) {
                    if val.trim().is_empty() {
                        continue;
                    }
                    let id = format!("{}#{}#{}", filename, idx, field);
                    let mut entry = StringEntry::new(id, val, file_path.to_path_buf())
                        .with_format_id("rpgmaker-mv");
                    entry.tags = vec![tag.to_string()];
                    entries.push(entry);
                }
            }
            if let Some(note) = obj.get("note").and_then(|v| v.as_str()) {
                if let Some(range) = help_in_note(note) {
                    let id = format!("{filename}#{idx}#note_help");
                    let mut entry = StringEntry::new(id, &note[range], file_path.to_path_buf())
                        .with_format_id("rpgmaker-mv");
                    entry.tags = vec!["description".to_string()];
                    entries.push(entry);
                }
            }

            // Troops (and similar) have pages with event commands (battle dialogue)
            if let Some(pages) = obj.get("pages").and_then(|v| v.as_array()) {
                for (page_idx, page) in pages.iter().enumerate() {
                    let list = match page.get("list").and_then(|v| v.as_array()) {
                        Some(l) => l,
                        None => continue,
                    };
                    Self::extract_event_commands(
                        &mut entries,
                        list,
                        file_path,
                        &format!("{}#{}#page_{}", filename, idx, page_idx),
                    );
                }
            }
        }

        Ok(entries)
    }

    /// Extract translatable strings from a list of RPG Maker event commands.
    /// Used by maps, common events, and troops.
    fn extract_event_commands(
        entries: &mut Vec<StringEntry>,
        list: &[serde_json::Value],
        file_path: &Path,
        id_prefix: &str,
    ) {
        // Speaker name from the last Show Text header (code 101, MZ params[4]);
        // passed as translation context so the model gets tone/gender right.
        let mut speaker: Option<String> = None;
        let mut skip_until = 0usize;

        for (cmd_idx, cmd) in list.iter().enumerate() {
            if cmd_idx < skip_until {
                continue;
            }
            let code = cmd.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            let params = match cmd.get("parameters").and_then(|v| v.as_array()) {
                Some(p) => p,
                None => continue,
            };

            match code {
                // Show Text header — extract the MZ name and retain dialogue context.
                101 => {
                    speaker = params
                        .get(4)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.to_string());
                    if let Some(name) = speaker.as_deref().filter(|s| has_speaker_text(s)) {
                        let id = format!("{}#cmd_{}#speaker", id_prefix, cmd_idx);
                        let mut entry = StringEntry::new(id, name, file_path.to_path_buf())
                            .with_format_id("rpgmaker-mv");
                        entry.tags = vec!["actor_name".to_string(), "speaker".to_string()];
                        entries.push(entry);
                    }
                }
                // Show Text / Scrolling Text content. Consecutive lines form ONE
                // message box, so merge the run into a single entry — the model
                // translates whole sentences and the injector re-wraps (#msg).
                401 | 405 => {
                    let mut lines: Vec<String> = Vec::new();
                    let mut end = cmd_idx;
                    while let Some(next) = list.get(end) {
                        if next.get("code").and_then(|v| v.as_i64()) != Some(code) {
                            break;
                        }
                        let line = next
                            .get("parameters")
                            .and_then(|v| v.as_array())
                            .and_then(|p| p.first())
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        lines.push(line.to_string());
                        end += 1;
                    }
                    skip_until = end;

                    let text = lines.join("\n");
                    if !text.trim().is_empty() {
                        let id = format!("{}#cmd_{}#msg", id_prefix, cmd_idx);
                        let tag = if code == 405 {
                            "scroll_text"
                        } else {
                            "dialogue"
                        };
                        let mut entry = StringEntry::new(id, &text, file_path.to_path_buf())
                            .with_format_id("rpgmaker-mv");
                        entry.tags = vec![tag.to_string()];
                        if code == 401 {
                            entry.context = speaker.clone();
                        }
                        entries.push(entry);
                    }
                }
                // Show Choices
                102 => {
                    if let Some(choices) = params.first().and_then(|v| v.as_array()) {
                        for (ci, choice) in choices.iter().enumerate() {
                            if let Some(text) = choice.as_str() {
                                if !text.trim().is_empty() {
                                    let id = format!("{}#cmd_{}#choice_{}", id_prefix, cmd_idx, ci);
                                    let mut entry =
                                        StringEntry::new(id, text, file_path.to_path_buf())
                                            .with_format_id("rpgmaker-mv");
                                    entry.tags = vec!["menu".to_string()];
                                    entries.push(entry);
                                }
                            }
                        }
                    }
                }
                // Change Actor Name / Nickname / Profile
                320 | 324 | 325 => {
                    if let Some(text) = params.get(1).and_then(|v| v.as_str()) {
                        if !text.trim().is_empty() {
                            let id = format!("{}#cmd_{}", id_prefix, cmd_idx);
                            let mut entry = StringEntry::new(id, text, file_path.to_path_buf())
                                .with_format_id("rpgmaker-mv");
                            let tag = match code {
                                324 => "actor_nickname",
                                325 => "description",
                                _ => "actor_name",
                            };
                            entry.tags = vec![tag.to_string()];
                            entries.push(entry);
                        }
                    }
                }
                // Plugin Command (MV: code 356)
                356 => {
                    if let Some(text) = params.first().and_then(|v| v.as_str()) {
                        if let Some(extracted) = extract_plugin_command_text(text) {
                            let id = format!("{}#cmd_{}", id_prefix, cmd_idx);
                            let mut entry =
                                StringEntry::new(id, &extracted, file_path.to_path_buf())
                                    .with_format_id("rpgmaker-mv");
                            entry.tags = vec!["plugin_cmd".to_string()];
                            if parse_d_text_command(text).is_some() {
                                entry.tags.push("d_text".to_string());
                            }
                            entries.push(entry);
                        }
                    }
                }
                // MZ Plugin Command (code 357): structured args
                357 => {
                    for (arg_key, text) in extract_mz_plugin_command(params) {
                        let id = format!("{}#cmd_{}#arg_{}", id_prefix, cmd_idx, arg_key);
                        let mut entry = StringEntry::new(id, &text, file_path.to_path_buf())
                            .with_format_id("rpgmaker-mv");
                        entry.tags = vec!["plugin_cmd".to_string()];
                        entries.push(entry);
                    }
                }
                _ => {}
            }
        }
    }

    fn extract_system(
        filename: &str,
        json: &serde_json::Value,
        file_path: &Path,
    ) -> Result<Vec<StringEntry>> {
        let mut entries = Vec::new();

        // gameTitle
        if let Some(title) = json.get("gameTitle").and_then(|v| v.as_str()) {
            if !title.trim().is_empty() {
                let mut entry = StringEntry::new(
                    format!("{}#gameTitle", filename),
                    title,
                    file_path.to_path_buf(),
                )
                .with_format_id("rpgmaker-mv");
                entry.tags = vec!["system".to_string()];
                entries.push(entry);
            }
        }

        // A letter such as "G" is a symbol, not a name to translate.
        if let Some(currency) = json.get("currencyUnit").and_then(|v| v.as_str()) {
            if !currency.trim().is_empty() && (currency.len() > 2 || !currency.is_ascii()) {
                let id = format!("{filename}#currencyUnit");
                entries.push(
                    StringEntry::new(id, currency, file_path.to_path_buf())
                        .with_format_id("rpgmaker-mv")
                        .with_tags(vec!["ui_label".to_string()]),
                );
            }
        }

        if let Some(terms) = json.get("terms").and_then(|v| v.as_object()) {
            // terms.basic[]
            if let Some(basic) = terms.get("basic").and_then(|v| v.as_array()) {
                for (i, val) in basic.iter().enumerate() {
                    if let Some(s) = val.as_str() {
                        if !s.trim().is_empty() {
                            let mut entry = StringEntry::new(
                                format!("{}#terms#basic#{}", filename, i),
                                s,
                                file_path.to_path_buf(),
                            )
                            .with_format_id("rpgmaker-mv");
                            entry.tags = vec!["ui_label".to_string()];
                            entries.push(entry);
                        }
                    }
                }
            }

            // terms.commands[]
            if let Some(cmds) = terms.get("commands").and_then(|v| v.as_array()) {
                for (i, val) in cmds.iter().enumerate() {
                    if let Some(s) = val.as_str() {
                        if !s.trim().is_empty() {
                            let mut entry = StringEntry::new(
                                format!("{}#terms#commands#{}", filename, i),
                                s,
                                file_path.to_path_buf(),
                            )
                            .with_format_id("rpgmaker-mv");
                            entry.tags = vec!["menu".to_string()];
                            entries.push(entry);
                        }
                    }
                }
            }

            // terms.params[]
            if let Some(params) = terms.get("params").and_then(|v| v.as_array()) {
                for (i, val) in params.iter().enumerate() {
                    if let Some(s) = val.as_str() {
                        if !s.trim().is_empty() {
                            let mut entry = StringEntry::new(
                                format!("{}#terms#params#{}", filename, i),
                                s,
                                file_path.to_path_buf(),
                            )
                            .with_format_id("rpgmaker-mv");
                            entry.tags = vec!["ui_label".to_string()];
                            entries.push(entry);
                        }
                    }
                }
            }

            // terms.messages {}
            if let Some(msgs) = terms.get("messages").and_then(|v| v.as_object()) {
                for (key, val) in msgs {
                    if let Some(s) = val.as_str() {
                        if !s.trim().is_empty() {
                            let mut entry = StringEntry::new(
                                format!("{}#terms#messages#{}", filename, key),
                                s,
                                file_path.to_path_buf(),
                            )
                            .with_format_id("rpgmaker-mv");
                            entry.tags = vec!["dialogue".to_string()];
                            entries.push(entry);
                        }
                    }
                }
            }
        }

        // Type arrays (armorTypes, elements, equipTypes, skillTypes, weaponTypes)
        for &(arr_name, tag) in SYSTEM_TYPE_ARRAYS {
            if let Some(arr) = json.get(arr_name).and_then(|v| v.as_array()) {
                for (i, val) in arr.iter().enumerate() {
                    if let Some(s) = val.as_str() {
                        if !s.trim().is_empty() {
                            let mut entry = StringEntry::new(
                                format!("{}#{}#{}", filename, arr_name, i),
                                s,
                                file_path.to_path_buf(),
                            )
                            .with_format_id("rpgmaker-mv");
                            entry.tags = vec![tag.to_string()];
                            entries.push(entry);
                        }
                    }
                }
            }
        }

        // Plugin parameters — custom menus, buttons, UI text
        if let Some(plugins) = json.get("plugins").and_then(|v| v.as_array()) {
            for (pi, plugin) in plugins.iter().enumerate() {
                let plugin_name = plugin
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                if let Some(params) = plugin.get("parameters").and_then(|v| v.as_object()) {
                    for (key, val) in params {
                        if let Some(s) = val.as_str() {
                            if s.trim().is_empty() {
                                continue;
                            }
                            // Only extract strings that contain CJK characters (actual Japanese text)
                            if !s.chars().any(|c| {
                                ('\u{3000}'..='\u{9FFF}').contains(&c)
                                    || ('\u{F900}'..='\u{FAFF}').contains(&c)
                                    || ('\u{FF00}'..='\u{FFEF}').contains(&c)
                            }) {
                                continue;
                            }
                            let id = format!("{}#plugins#{}#{}#{}", filename, pi, plugin_name, key);
                            let mut entry = StringEntry::new(id, s, file_path.to_path_buf())
                                .with_format_id("rpgmaker-mv");
                            entry.tags = vec!["plugin_param".to_string()];
                            entries.push(entry);
                        }
                    }
                }
            }
        }

        Ok(entries)
    }

    fn extract_map(
        filename: &str,
        json: &serde_json::Value,
        file_path: &Path,
    ) -> Result<Vec<StringEntry>> {
        let mut entries = Vec::new();

        // Map display name (shown when player enters the area)
        if let Some(dn) = json.get("displayName").and_then(|v| v.as_str()) {
            if !dn.trim().is_empty() {
                let mut entry = StringEntry::new(
                    format!("{}#displayName", filename),
                    dn,
                    file_path.to_path_buf(),
                )
                .with_format_id("rpgmaker-mv");
                entry.tags = vec!["location".to_string()];
                entries.push(entry);
            }
        }

        let events = match json.get("events").and_then(|v| v.as_array()) {
            Some(e) => e,
            None => return Ok(entries),
        };

        for (ev_idx, event) in events.iter().enumerate() {
            if event.is_null() {
                continue;
            }
            let pages = match event.get("pages").and_then(|v| v.as_array()) {
                Some(p) => p,
                None => continue,
            };

            for (page_idx, page) in pages.iter().enumerate() {
                let list = match page.get("list").and_then(|v| v.as_array()) {
                    Some(l) => l,
                    None => continue,
                };
                Self::extract_event_commands(
                    &mut entries,
                    list,
                    file_path,
                    &format!("{}#0#event_{}#page_{}", filename, ev_idx, page_idx),
                );
            }
        }

        Ok(entries)
    }

    fn extract_events_file(
        filename: &str,
        json: &serde_json::Value,
        file_path: &Path,
    ) -> Result<Vec<StringEntry>> {
        let mut entries = Vec::new();
        let arr = match json.as_array() {
            Some(a) => a,
            None => return Ok(entries),
        };

        for (ev_idx, event) in arr.iter().enumerate() {
            if event.is_null() {
                continue;
            }
            let list = match event.get("list").and_then(|v| v.as_array()) {
                Some(l) => l,
                None => continue,
            };
            Self::extract_event_commands(
                &mut entries,
                list,
                file_path,
                &format!("{}#{}", filename, ev_idx),
            );
        }

        Ok(entries)
    }

    fn apply_translation(
        json: &mut serde_json::Value,
        filename: &str,
        entry_id: &str,
        translation: &str,
    ) {
        // Parse entry_id to figure out where to write
        let suffix = match entry_id.strip_prefix(&format!("{}#", filename)) {
            Some(s) => s,
            None => return,
        };

        let parts: Vec<&str> = suffix.split('#').collect();

        // Iavra multi-pack flat object: "yes", "Map003_0", "skill1", …
        if parts.len() == 1 && Self::is_iavra_lang_pack_name(filename) {
            if let Some(obj) = json.as_object_mut() {
                obj.insert(
                    parts[0].to_string(),
                    serde_json::Value::String(translation.to_string()),
                );
            }
            return;
        }

        // Array file: "1#name" (but NOT CommonEvent commands like "201#cmd_97")
        if parts.len() == 2 && !parts[1].starts_with("cmd_") {
            if let Ok(idx) = parts[0].parse::<usize>() {
                let field = parts[1];
                if let Some(arr) = json.as_array_mut() {
                    if let Some(item) = arr.get_mut(idx) {
                        if let Some(obj) = item.as_object_mut() {
                            if field == "note_help" {
                                let Some(serde_json::Value::String(note)) = obj.get_mut("note")
                                else {
                                    return;
                                };
                                if let Some(range) = help_in_note(note) {
                                    note.replace_range(range, translation);
                                }
                            } else if obj.contains_key(field) {
                                obj.insert(
                                    field.to_string(),
                                    serde_json::Value::String(translation.to_string()),
                                );
                            }
                        }
                    }
                }
                return;
            }
        }

        // System: "gameTitle", "currencyUnit"
        if parts.len() == 1 && matches!(parts[0], "gameTitle" | "currencyUnit") {
            if let Some(obj) = json.as_object_mut() {
                obj.insert(
                    parts[0].to_string(),
                    serde_json::Value::String(translation.to_string()),
                );
            }
            return;
        }

        // System terms: "terms#basic#0", "terms#commands#0", "terms#params#0", "terms#messages#key"
        if parts.len() >= 3 && parts[0] == "terms" {
            if let Some(terms) = json
                .as_object_mut()
                .and_then(|o| o.get_mut("terms"))
                .and_then(|v| v.as_object_mut())
            {
                let section = parts[1];
                let key = parts[2];

                if section == "messages" {
                    if let Some(msgs) = terms.get_mut("messages").and_then(|v| v.as_object_mut()) {
                        msgs.insert(
                            key.to_string(),
                            serde_json::Value::String(translation.to_string()),
                        );
                    }
                } else if let Ok(idx) = key.parse::<usize>() {
                    if let Some(arr) = terms.get_mut(section).and_then(|v| v.as_array_mut()) {
                        if idx < arr.len() {
                            arr[idx] = serde_json::Value::String(translation.to_string());
                        }
                    }
                }
            }
            return;
        }

        // System type arrays: "armorTypes#1", "elements#2", etc.
        if parts.len() == 2 {
            let arr_name = parts[0];
            let is_type_array = SYSTEM_TYPE_ARRAYS.iter().any(|&(name, _)| name == arr_name);
            if is_type_array {
                if let Ok(idx) = parts[1].parse::<usize>() {
                    if let Some(arr) = json
                        .as_object_mut()
                        .and_then(|o| o.get_mut(arr_name))
                        .and_then(|v| v.as_array_mut())
                    {
                        if idx < arr.len() {
                            arr[idx] = serde_json::Value::String(translation.to_string());
                        }
                    }
                }
                return;
            }
        }

        // Plugin parameters: "plugins#0#PluginName#paramKey"
        if parts.len() >= 4 && parts[0] == "plugins" {
            if let Ok(pi) = parts[1].parse::<usize>() {
                let param_key = parts[3];
                if let Some(plugins) = json
                    .as_object_mut()
                    .and_then(|o| o.get_mut("plugins"))
                    .and_then(|v| v.as_array_mut())
                {
                    if let Some(plugin) = plugins.get_mut(pi) {
                        if let Some(params) =
                            plugin.get_mut("parameters").and_then(|v| v.as_object_mut())
                        {
                            if params.contains_key(param_key) {
                                params.insert(
                                    param_key.to_string(),
                                    serde_json::Value::String(translation.to_string()),
                                );
                            }
                        }
                    }
                }
            }
            return;
        }

        // Map displayName
        if parts.len() == 1 && parts[0] == "displayName" {
            if let Some(obj) = json.as_object_mut() {
                obj.insert(
                    "displayName".to_string(),
                    serde_json::Value::String(translation.to_string()),
                );
            }
            return;
        }

        // Map/CommonEvents/Troops commands
        if suffix.contains("event_") && suffix.contains("cmd_") {
            // Map: "0#event_1#page_0#cmd_5"
            Self::apply_map_translation(json, suffix, translation);
        } else if suffix.contains("page_") && suffix.contains("cmd_") {
            // Troops: "1#page_2#cmd_13" (array item with pages)
            Self::apply_troops_translation(json, suffix, translation);
        } else if suffix.contains("cmd_") {
            // CommonEvents: "1#cmd_3"
            Self::apply_common_event_translation(json, suffix, translation);
        }
    }

    fn apply_map_translation(json: &mut serde_json::Value, suffix: &str, translation: &str) {
        let parts: Vec<&str> = suffix.split('#').collect();
        // Format: "0#event_N#page_N#cmd_N[#choice_N]"
        if parts.len() < 4 {
            return;
        }
        let ev_idx: usize = parts[1]
            .strip_prefix("event_")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let page_idx: usize = parts[2]
            .strip_prefix("page_")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let cmd_idx: usize = parts[3]
            .strip_prefix("cmd_")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let events = match json.get_mut("events").and_then(|v| v.as_array_mut()) {
            Some(e) => e,
            None => return,
        };
        let event = match events.get_mut(ev_idx) {
            Some(e) if !e.is_null() => e,
            _ => return,
        };
        let pages = match event.get_mut("pages").and_then(|v| v.as_array_mut()) {
            Some(p) => p,
            None => return,
        };
        let page = match pages.get_mut(page_idx) {
            Some(p) => p,
            None => return,
        };
        let list = match page.get_mut("list").and_then(|v| v.as_array_mut()) {
            Some(l) => l,
            None => return,
        };

        if parts.last() == Some(&"msg") {
            Self::apply_message_block(list, cmd_idx, translation);
            return;
        }

        let cmd = match list.get_mut(cmd_idx) {
            Some(c) => c,
            None => return,
        };

        if parts.last() == Some(&"speaker") {
            Self::apply_speaker_translation(cmd, translation);
        } else if parts.len() == 5 && parts[4].starts_with("choice_") {
            let ci: usize = parts[4]
                .strip_prefix("choice_")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if let Some(params) = cmd.get_mut("parameters").and_then(|v| v.as_array_mut()) {
                if let Some(choices) = params.first_mut().and_then(|v| v.as_array_mut()) {
                    if ci < choices.len() {
                        choices[ci] = serde_json::Value::String(translation.to_string());
                    }
                }
            }
        } else if parts.len() >= 5 && parts[4].starts_with("arg_") {
            // MZ Plugin Command (code 357): inject into structured args
            let arg_suffix = &suffix[suffix.find("#arg_").unwrap_or(suffix.len())..];
            Self::apply_mz_plugin_arg(cmd, arg_suffix, translation);
        } else {
            let code = cmd.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            if code == 356 {
                Self::apply_mv_plugin_command(cmd, translation);
                return;
            }
            if let Some(params) = cmd.get_mut("parameters").and_then(|v| v.as_array_mut()) {
                if matches!(code, 320 | 324 | 325) {
                    // Change Actor Name / Nickname / Profile: text is in params[1]
                    if let Some(val) = params.get_mut(1) {
                        *val = serde_json::Value::String(translation.to_string());
                    }
                } else if let Some(first) = params.first_mut() {
                    *first = serde_json::Value::String(translation.to_string());
                }
            }
        }
    }

    fn apply_mv_plugin_command(cmd: &mut serde_json::Value, translation: &str) {
        let Some(first) = cmd
            .get_mut("parameters")
            .and_then(|v| v.as_array_mut())
            .and_then(|p| p.first_mut())
        else {
            return;
        };
        let rebuilt = if first
            .as_str()
            .is_some_and(|s| s.split_whitespace().next() == Some("D_TEXT"))
        {
            let Some((body, size)) = first.as_str().and_then(parse_d_text_command) else {
                return;
            };
            match size {
                Some(size) => format!("D_TEXT {translation} {size}"),
                None => format!("D_TEXT {}", without_new_d_text_size(body, translation)),
            }
        } else if let Some((dispatcher, prefix, _)) =
            first.as_str().and_then(parse_mv_display_command)
        {
            // Older projects may retain translations containing the dispatcher.
            let body = translation
                .strip_prefix(dispatcher)
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map(str::trim_start)
                .unwrap_or(translation);
            format!("{prefix}{body}")
        } else {
            translation.to_string()
        };
        *first = serde_json::Value::String(rebuilt);
    }

    fn apply_speaker_translation(cmd: &mut serde_json::Value, translation: &str) {
        if cmd.get("code").and_then(|v| v.as_i64()) != Some(101) {
            return;
        }
        if let Some(name) = cmd
            .get_mut("parameters")
            .and_then(|v| v.as_array_mut())
            .and_then(|p| p.get_mut(4))
        {
            if name.as_str().is_some_and(has_speaker_text) {
                *name = serde_json::Value::String(translation.to_string());
            }
        }
    }

    fn apply_mz_plugin_arg(cmd: &mut serde_json::Value, arg_suffix: &str, translation: &str) {
        // arg_suffix is like "#arg_text" or "#arg_choices#0#label" or "#arg_destination"
        let arg_parts: Vec<&str> = arg_suffix.trim_start_matches('#').split('#').collect();
        if arg_parts.is_empty() {
            return;
        }
        let arg_key = arg_parts[0].strip_prefix("arg_").unwrap_or(arg_parts[0]);

        let params = match cmd.get_mut("parameters").and_then(|v| v.as_array_mut()) {
            Some(p) => p,
            None => return,
        };
        let args = match params.get_mut(3).and_then(|v| v.as_object_mut()) {
            Some(a) => a,
            None => return,
        };

        if arg_parts.len() >= 3 {
            // The text of a list item: "arg_choices#0#label"
            let choice_idx: usize = arg_parts[1].parse().unwrap_or(0);
            if let Some(choices_str) = args.get(arg_key).and_then(|v| v.as_str()) {
                if let Ok(mut choices_arr) =
                    serde_json::from_str::<Vec<serde_json::Value>>(choices_str)
                {
                    if let Some(choice_val) = choices_arr.get_mut(choice_idx) {
                        // Choice may be a string containing JSON
                        let mut choice_obj = if let Some(s) = choice_val.as_str() {
                            serde_json::from_str::<serde_json::Value>(s).unwrap_or_default()
                        } else {
                            choice_val.clone()
                        };
                        if let Some(obj) = choice_obj.as_object_mut() {
                            obj.insert(
                                arg_parts[2].to_string(),
                                serde_json::Value::String(translation.to_string()),
                            );
                        }
                        // Write back
                        if choice_val.is_string() {
                            *choice_val = serde_json::Value::String(choice_obj.to_string());
                        } else {
                            *choice_val = choice_obj;
                        }
                        // Serialize choices array back
                        if let Ok(new_str) = serde_json::to_string(&choices_arr) {
                            args.insert(arg_key.to_string(), serde_json::Value::String(new_str));
                        }
                    }
                }
            }
        } else {
            // Simple arg replacement (text, destination, message, etc.)
            if let Some(value) = args.get_mut(arg_key) {
                let encoded = value
                    .as_str()
                    .is_some_and(|text| json_string(arg_key, text).is_some());
                *value = serde_json::Value::String(if encoded {
                    serde_json::Value::from(translation).to_string()
                } else {
                    translation.to_string()
                });
            }
        }
    }

    fn apply_common_event_translation(
        json: &mut serde_json::Value,
        suffix: &str,
        translation: &str,
    ) {
        let parts: Vec<&str> = suffix.split('#').collect();
        if parts.len() < 2 {
            return;
        }
        let ev_idx: usize = parts[0].parse().unwrap_or(0);
        let cmd_idx: usize = parts[1]
            .strip_prefix("cmd_")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let arr = match json.as_array_mut() {
            Some(a) => a,
            None => return,
        };
        let event = match arr.get_mut(ev_idx) {
            Some(e) if !e.is_null() => e,
            _ => return,
        };
        let list = match event.get_mut("list").and_then(|v| v.as_array_mut()) {
            Some(l) => l,
            None => return,
        };

        if parts.last() == Some(&"msg") {
            Self::apply_message_block(list, cmd_idx, translation);
            return;
        }

        let cmd = match list.get_mut(cmd_idx) {
            Some(c) => c,
            None => return,
        };

        if parts.last() == Some(&"speaker") {
            Self::apply_speaker_translation(cmd, translation);
        } else if parts.len() == 3 && parts[2].starts_with("choice_") {
            let ci: usize = parts[2]
                .strip_prefix("choice_")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if let Some(params) = cmd.get_mut("parameters").and_then(|v| v.as_array_mut()) {
                if let Some(choices) = params.first_mut().and_then(|v| v.as_array_mut()) {
                    if ci < choices.len() {
                        choices[ci] = serde_json::Value::String(translation.to_string());
                    }
                }
            }
        } else if parts.len() >= 3 && parts[2].starts_with("arg_") {
            let arg_suffix = &suffix[suffix.find("#arg_").unwrap_or(suffix.len())..];
            Self::apply_mz_plugin_arg(cmd, arg_suffix, translation);
        } else {
            let code = cmd.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            if code == 356 {
                Self::apply_mv_plugin_command(cmd, translation);
                return;
            }
            if let Some(params) = cmd.get_mut("parameters").and_then(|v| v.as_array_mut()) {
                if matches!(code, 320 | 324 | 325) {
                    if let Some(val) = params.get_mut(1) {
                        *val = serde_json::Value::String(translation.to_string());
                    }
                } else if let Some(first) = params.first_mut() {
                    *first = serde_json::Value::String(translation.to_string());
                }
            }
        }
    }

    fn apply_troops_translation(json: &mut serde_json::Value, suffix: &str, translation: &str) {
        let parts: Vec<&str> = suffix.split('#').collect();
        // Format: "idx#page_N#cmd_N[#choice_N|#arg_X]"
        if parts.len() < 3 {
            return;
        }
        let item_idx: usize = parts[0].parse().unwrap_or(0);
        let page_idx: usize = parts[1]
            .strip_prefix("page_")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let cmd_idx: usize = parts[2]
            .strip_prefix("cmd_")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let arr = match json.as_array_mut() {
            Some(a) => a,
            None => return,
        };
        let item = match arr.get_mut(item_idx) {
            Some(e) if !e.is_null() => e,
            _ => return,
        };
        let pages = match item.get_mut("pages").and_then(|v| v.as_array_mut()) {
            Some(p) => p,
            None => return,
        };
        let page = match pages.get_mut(page_idx) {
            Some(p) => p,
            None => return,
        };
        let list = match page.get_mut("list").and_then(|v| v.as_array_mut()) {
            Some(l) => l,
            None => return,
        };

        if parts.last() == Some(&"msg") {
            Self::apply_message_block(list, cmd_idx, translation);
            return;
        }

        let cmd = match list.get_mut(cmd_idx) {
            Some(c) => c,
            None => return,
        };

        if parts.last() == Some(&"speaker") {
            Self::apply_speaker_translation(cmd, translation);
        } else if parts.len() == 4 && parts[3].starts_with("choice_") {
            let ci: usize = parts[3]
                .strip_prefix("choice_")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if let Some(params) = cmd.get_mut("parameters").and_then(|v| v.as_array_mut()) {
                if let Some(choices) = params.first_mut().and_then(|v| v.as_array_mut()) {
                    if ci < choices.len() {
                        choices[ci] = serde_json::Value::String(translation.to_string());
                    }
                }
            }
        } else if parts.len() >= 4 && parts[3].starts_with("arg_") {
            let arg_suffix = &suffix[suffix.find("#arg_").unwrap_or(suffix.len())..];
            Self::apply_mz_plugin_arg(cmd, arg_suffix, translation);
        } else {
            let code = cmd.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            if code == 356 {
                Self::apply_mv_plugin_command(cmd, translation);
                return;
            }
            if let Some(params) = cmd.get_mut("parameters").and_then(|v| v.as_array_mut()) {
                if matches!(code, 320 | 324 | 325) {
                    if let Some(val) = params.get_mut(1) {
                        *val = serde_json::Value::String(translation.to_string());
                    }
                } else if let Some(first) = params.first_mut() {
                    *first = serde_json::Value::String(translation.to_string());
                }
            }
        }
    }

    /// Replace a run of consecutive message lines (code 401/405) starting at
    /// `cmd_idx` with the translation re-wrapped to the original line width.
    /// The run may grow or shrink; callers must apply entries in descending
    /// cmd_idx order so earlier indices stay valid.
    fn apply_message_block(list: &mut Vec<serde_json::Value>, cmd_idx: usize, translation: &str) {
        let code = match list
            .get(cmd_idx)
            .and_then(|c| c.get("code"))
            .and_then(|v| v.as_i64())
        {
            Some(c @ (401 | 405)) => c,
            _ => return,
        };

        let mut run_len = 0usize;
        let mut max_width = 0usize;
        let mut source_lines = Vec::new();
        while let Some(cmd) = list.get(cmd_idx + run_len) {
            if cmd.get("code").and_then(|v| v.as_i64()) != Some(code) {
                break;
            }
            if let Some(text) = cmd
                .get("parameters")
                .and_then(|v| v.as_array())
                .and_then(|p| p.first())
                .and_then(|v| v.as_str())
            {
                max_width = max_width.max(display_width(text));
                source_lines.push(text);
            } else {
                source_lines.push("");
            }
            run_len += 1;
        }
        if run_len == 0 {
            return;
        }

        // Wrap to the width the game's own text was wrapped at.
        let width = max_width.max(MIN_WIDTH);
        let markers = source_line_markers(&source_lines);
        let wrap = |text: &str| {
            let flat = one_line(text);
            // A leading name tag (\n<Name>) may contain spaces; wrap only its body.
            let (name_tag, body) = split_name_tag(&flat);
            let mut lines: Vec<String> = split_before_markers(body, &markers)
                .into_iter()
                .flat_map(|item| wrap_message(item, width))
                .collect();
            if !name_tag.is_empty() {
                lines[0] = format!("{}{}", name_tag, lines[0]);
            }
            lines
        };
        // Both engines consume the entire 401/405 run: Show Text paginates at
        // the window height, and Scrolling Text renders all lines. Keep that
        // behaviour rather than truncating a translation to four commands.
        // A speaker line stays on its own line above the wrapped dialogue.
        let source_text = source_lines.join("\n");
        let (speaker, source_body, body) = match split_speaker_line(&source_text, translation) {
            Some((speaker, body)) => (Some(speaker), source_lines[1..].join("\n"), body),
            None => (None, source_text, translation),
        };
        let mut lines =
            preserve_blank_line_layout(&source_body, body, wrap).unwrap_or_else(|| wrap(body));
        if let Some(speaker) = speaker {
            lines.insert(0, speaker);
        }

        let template = list[cmd_idx].clone();
        let new_cmds: Vec<serde_json::Value> = lines
            .into_iter()
            .map(|line| {
                let mut cmd = template.clone();
                if let Some(params) = cmd.get_mut("parameters").and_then(|v| v.as_array_mut()) {
                    if let Some(first) = params.first_mut() {
                        *first = serde_json::Value::String(line);
                    }
                }
                cmd
            })
            .collect();

        list.splice(cmd_idx..cmd_idx + run_len, new_cmds);
    }

    /// Parse `lang_{pack}_{lang}` stem → (pack, lang).
    fn parse_iavra_pack_stem(stem: &str) -> Option<(&str, &str)> {
        let rest = stem.strip_prefix("lang_")?;
        let (pack, lang) = rest.rsplit_once('_')?;
        if pack.is_empty() || lang.is_empty() {
            return None;
        }
        Some((pack, lang))
    }

    /// Prefer `en`, then `jp`/`ja`, then any other lang code present on disk.
    fn pick_iavra_source_lang(available: &[String]) -> Option<String> {
        if available.is_empty() {
            return None;
        }
        for pref in ["en", "jp", "ja", "zh"] {
            if available.iter().any(|l| l == pref) {
                return Some(pref.to_string());
            }
        }
        let mut sorted = available.to_vec();
        sorted.sort();
        sorted.into_iter().next()
    }

    fn list_iavra_packs(data_dir: &Path) -> Result<Vec<(String, String, PathBuf)>> {
        // (pack, lang, path)
        let mut out = Vec::new();
        for dir_entry in std::fs::read_dir(data_dir)? {
            let dir_entry = dir_entry?;
            let path = dir_entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !Self::is_iavra_lang_pack_name(name) {
                continue;
            }
            let stem = Self::strip_data_ext(name);
            let Some((pack, lang)) = Self::parse_iavra_pack_stem(stem) else {
                continue;
            };
            out.push((pack.to_string(), lang.to_string(), path));
        }
        out.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        Ok(out)
    }

    fn extract_iavra_pack_file(file_path: &Path) -> Result<Vec<StringEntry>> {
        Self::extract_iavra_pack_json(file_path, &Self::read_data_json(file_path)?)
    }

    fn extract_iavra_pack_json(
        file_path: &Path,
        json: &serde_json::Value,
    ) -> Result<Vec<StringEntry>> {
        let filename = file_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let stem = Self::strip_data_ext(&filename);
        let (pack, lang) =
            Self::parse_iavra_pack_stem(stem).ok_or_else(|| LocustError::ParseError {
                file: file_path.display().to_string(),
                message: format!("not an Iavra lang pack name: {filename}"),
            })?;

        let obj = json.as_object().ok_or_else(|| LocustError::ParseError {
            file: file_path.display().to_string(),
            message: "Iavra lang pack root must be a JSON object".to_string(),
        })?;

        let mut entries = Vec::new();
        for (key, val) in obj {
            let Some(text) = val.as_str() else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            let id = format!("{filename}#{key}");
            let mut entry = StringEntry::new(id, text.to_string(), file_path.to_path_buf())
                .with_format_id("rpgmaker-mv");
            entry = entry.with_tags(vec![
                "iavra".to_string(),
                format!("pack:{pack}"),
                format!("lang:{lang}"),
            ]);
            entry.context = Some(format!("iavra/{pack}/{lang}/{key}"));
            entries.push(entry);
        }
        Ok(entries)
    }

    /// Extract all Iavra multi-packs for the preferred source language.
    fn extract_iavra_packs(
        game: &Path,
        data_dir: &Path,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<StringEntry>> {
        let mut packs = Self::list_iavra_packs(data_dir)?;
        if packs.is_empty() {
            return Ok(Vec::new());
        }
        // A language that Locust added is a translation, also when it is `en`.
        let added: HashSet<PathBuf> =
            locust_core::injection_transaction::added_language_files(game)?
                .iter()
                .filter_map(|file| file.canonicalize().ok())
                .collect();
        if !added.is_empty() {
            packs.retain(|(_, _, path)| {
                path.canonicalize()
                    .map_or(true, |path| !added.contains(&path))
            });
        }
        let langs: Vec<String> = {
            let mut u = packs
                .iter()
                .map(|(_, lang, _)| lang.clone())
                .collect::<Vec<_>>();
            u.sort();
            u.dedup();
            u
        };
        let Some(source_lang) = Self::pick_iavra_source_lang(&langs) else {
            return Ok(Vec::new());
        };

        let mut all = Vec::new();
        if crate::file_workers::parallel(
            crate::file_workers::Phase::RpgExtract,
            packs.len(),
            || {
                let (min_files, min_bytes, _) =
                    crate::file_workers::thresholds(crate::file_workers::Phase::RpgExtract);
                packs
                    .iter()
                    .filter(|(_, lang, path)| {
                        *lang == source_lang
                            && path
                                .metadata()
                                .is_ok_and(|metadata| metadata.len() >= min_bytes)
                    })
                    .take(min_files)
                    .count()
                    == min_files
            },
        ) {
            let selected: Vec<_> = packs
                .into_iter()
                .filter(|(_, lang, _)| *lang == source_lang)
                .collect();
            crate::file_workers::ordered(
                &selected,
                |(_, _, path)| Self::extract_iavra_pack_file(path),
                |(pack, lang, path), result| -> Result<()> {
                    match result {
                        Ok(entries) => {
                            tracing::info!(
                                "Iavra pack {} ({}): {} strings",
                                pack,
                                lang,
                                entries.len()
                            );
                            all.extend(entries);
                        }
                        Err(error) => {
                            tracing::warn!("Failed Iavra pack {}: {}", path.display(), error);
                            warnings.push(format!(
                                "skipped Iavra pack {}: {error}",
                                path.strip_prefix(data_dir).unwrap_or(path).display()
                            ));
                        }
                    }
                    Ok(())
                },
            )?;
        } else {
            for (pack, lang, path) in packs {
                if lang != source_lang {
                    continue;
                }
                match Self::extract_iavra_pack_file(&path) {
                    Ok(entries) => {
                        tracing::info!("Iavra pack {} ({}): {} strings", pack, lang, entries.len());
                        all.extend(entries);
                    }
                    Err(e) => {
                        tracing::warn!("Failed Iavra pack {}: {}", path.display(), e);
                        warnings.push(format!(
                            "skipped Iavra pack {}: {e}",
                            path.strip_prefix(data_dir).unwrap_or(&path).display()
                        ));
                    }
                }
            }
        }
        Ok(all)
    }
}

/// A displayed speaker needs literal content beyond control codes and whitespace.
fn has_speaker_text(s: &str) -> bool {
    literal_display_text(s).chars().any(char::is_alphabetic)
}

/// Strip engine/plugin escapes and lookup tags before testing literal content.
fn literal_display_text(s: &str) -> String {
    let mut literal = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let mut had_letters = false;
            while chars.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                chars.next();
                had_letters = true;
            }
            // Plugin escapes also use angle/brace arguments, e.g. \tl{A0026}.
            let end = match chars.peek() {
                Some('[') => Some(']'),
                Some('<') if had_letters => Some('>'),
                Some('{') if had_letters => Some('}'),
                _ => None,
            };
            if let Some(end) = end {
                for c in chars.by_ref() {
                    if c == end {
                        break;
                    }
                }
            } else if !had_letters && chars.peek().is_some_and(|c| "{}$.|!><^".contains(*c)) {
                chars.next();
            }
        } else if c == '<' {
            // Formatting tags are not a literal speaker name.
            for c in chars.by_ref() {
                if c == '>' {
                    break;
                }
            }
        } else if c == '{' && chars.peek() == Some(&'{') {
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
            }
            if chars.peek() == Some(&'}') {
                chars.next();
            }
        } else {
            literal.push(c);
        }
    }
    literal
}

/// Visible length of a message line, skipping RPG Maker control codes such
/// as \C[6], \N[1], \V[2], \G, \{, \}, \$, \., \|, \!, \>, \<, \^.
pub(crate) fn visible_len(s: &str) -> usize {
    measure(s, |_| 1)
}

/// The columns of a text on screen: Chinese, Japanese and Korean characters take two.
pub(crate) fn display_width(s: &str) -> usize {
    measure(s, |c| if is_wide(c) { 2 } else { 1 })
}

/// The columns that the windows of every game have. Sources with only short lines
/// would wrap a translation absurdly early.
pub(crate) const MIN_WIDTH: usize = 40;

/// How to measure the lines of a translation. Those of a source are always as wide
/// as on screen.
pub(crate) fn line_measure(translation: &str) -> fn(&str) -> usize {
    if translation.contains(is_cjk_letter) {
        display_width
    } else {
        visible_len
    }
}

pub(crate) fn is_hangul(c: char) -> bool {
    matches!(c, '\u{ac00}'..='\u{d7a3}')
}

fn is_cjk_letter(c: char) -> bool {
    is_hangul(c)
        || matches!(c,
            '\u{3041}'..='\u{3096}'
            | '\u{30a1}'..='\u{30fa}'
            | '\u{30fc}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{20000}'..='\u{3ffff}')
}

pub(crate) fn is_wide(c: char) -> bool {
    is_cjk_letter(c)
        || matches!(c,
            '\u{3000}'..='\u{303f}'
            | '\u{30fb}'
            | '\u{ff01}'..='\u{ff60}'
            | '\u{ffe0}'..='\u{ffe6}')
}

/// Characters that do not start a line in Chinese and Japanese.
const NOT_FIRST: &[char] = &[
    '、', '。', '，', '．', '！', '？', '：', '；', '」', '』', '）', '】', '〉', '》', '”', '’',
    '…', '‥', '～', '・', 'ー', '々', 'ぁ', 'ぃ', 'ぅ', 'ぇ', 'ぉ', 'っ', 'ゃ', 'ゅ', 'ょ', 'ァ',
    'ィ', 'ゥ', 'ェ', 'ォ', 'ッ', 'ャ', 'ュ', 'ョ', '.', ',', '!', '?', ')', ']',
];
/// Characters that do not end a line.
const NOT_LAST: &[char] = &['「', '『', '（', '【', '〈', '《', '“', '‘', '('];

/// The parts of a word between which a line may break: one word in most
/// languages, each character in Chinese and Japanese. A code such as `\C[2]`
/// goes with the character after it.
fn line_units(word: &str) -> Vec<&str> {
    if !word.contains(is_cjk_letter) {
        return vec![word];
    }
    let breaks = |c: char| is_wide(c) && !is_hangul(c);
    let mut units = Vec::new();
    let mut start = 0;
    let mut previous = None;
    let mut at = 0;
    while let Some((offset, c)) = first_visible_char(&word[at..]) {
        if let Some(previous) = previous {
            let allowed = breaks(previous) || breaks(c);
            if allowed && !NOT_FIRST.contains(&c) && !NOT_LAST.contains(&previous) {
                units.push(&word[start..at]);
                start = at;
            }
        }
        previous = Some(c);
        at += offset + c.len_utf8();
    }
    units.push(&word[start..]);
    units
}

/// A text without its line breaks. A line break next to a Chinese or Japanese
/// character does not stand for a space, except beside a word such as `Unity`.
pub(crate) fn one_line(text: &str) -> String {
    let joins = |c: char| is_wide(c) && !is_hangul(c);
    let in_word = |c: char| c.is_alphanumeric() && !joins(c);
    let cjk = text.contains(is_cjk_letter);
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        for (index, word) in line.split_whitespace().enumerate() {
            let sides = [out.chars().last(), first_visible_char(word).map(|(_, c)| c)];
            let beside = |test: &dyn Fn(char) -> bool| sides.into_iter().flatten().any(test);
            let glued = cjk && index == 0 && beside(&joins) && !beside(&in_word);
            if !out.is_empty() && !glued {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    out
}

fn measure(s: &str, width_of: impl Fn(char) -> usize) -> usize {
    let mut chars = s.chars().peekable();
    let mut n = 0usize;
    while let Some(c) = chars.next() {
        if c == '\\' {
            let mut had_letters = false;
            while chars.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                chars.next();
                had_letters = true;
            }
            if chars.peek() == Some(&'[') {
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                }
            } else if had_letters && chars.peek() == Some(&'<') {
                // YEP-style name tag (\n<Name>) renders in its own box
                for c in chars.by_ref() {
                    if c == '>' {
                        break;
                    }
                }
            } else if !had_letters && chars.peek().is_some_and(|c| "{}$.|!><^\\".contains(*c)) {
                chars.next();
            }
        } else {
            n += width_of(c);
        }
    }
    n
}

/// One MPP_ChoiceEX condition in a Show Choices option. `if(cond)` shows the
/// option only while `cond` holds and `en(cond)` greys it out otherwise. The
/// plugin finds them anywhere in the text with `/\s?if\((.+?)\)/` and
/// `/\s?en\((.+?)\)/`, hides them from the player and runs `cond` through
/// `eval`: they are code inside translatable text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChoiceCondition<'a> {
    /// Byte range of the whole match, with the one whitespace `\s?` takes.
    start: usize,
    end: usize,
    keyword: &'a str,
    condition: &'a str,
}

/// Line terminators, which JavaScript's `.` does not match.
fn is_js_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Every MPP_ChoiceEX condition in `text`, left to right, matched like the
/// plugin's expressions: no word boundary before the keyword, at least one
/// character inside, up to the first `)` on the same line. One pass over the
/// text: a translation of any length cannot stall injection.
fn choice_conditions(text: &str) -> Vec<ChoiceCondition<'_>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(keyword_at) = next_choice_keyword(text, from) {
        let open = keyword_at + 3;
        let Some(first) = text[open..]
            .chars()
            .next()
            .filter(|c| !is_js_line_break(*c))
        else {
            from = keyword_at + 1;
            continue;
        };
        let inside = open + first.len_utf8();
        let close = text[inside..]
            .find(|c: char| c == ')' || is_js_line_break(c))
            .map_or(text.len(), |at| inside + at);
        if !text[close..].starts_with(')') {
            // No `)` before the line ends: no later keyword on this line can
            // find one either.
            from = close;
            continue;
        }
        let start = text[from..keyword_at]
            .chars()
            .next_back()
            .filter(|c| c.is_whitespace())
            .map_or(keyword_at, |c| keyword_at - c.len_utf8());
        found.push(ChoiceCondition {
            start,
            end: close + 1,
            keyword: &text[keyword_at..keyword_at + 2],
            condition: &text[open..close],
        });
        from = close + 1;
    }
    found
}

/// Byte offset of the first `if(` or `en(` that starts at or after `from`.
fn next_choice_keyword(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut at = from + 2;
    while at < bytes.len() {
        let paren = at + bytes[at..].iter().position(|&b| b == b'(')?;
        if matches!(&bytes[paren - 2..paren], b"if" | b"en") {
            return Some(paren - 2);
        }
        at = paren + 1;
    }
    None
}

/// Whether `text` holds exactly `wanted`'s conditions, in the same order.
fn has_choice_conditions(wanted: &[ChoiceCondition<'_>], text: &str) -> bool {
    let found = choice_conditions(text);
    found.len() == wanted.len()
        && found
            .iter()
            .zip(wanted)
            .all(|(f, w)| f.keyword == w.keyword && f.condition == w.condition)
}

/// The text to write for a Show Choices option so its MPP_ChoiceEX conditions
/// keep working, or `None` when that cannot be done safely: the row is then
/// skipped and the game keeps its own option.
///
/// Machine translation renames the keywords (`if(` becomes `si(`, `en(`
/// becomes `es(`), which leaves every hidden option visible. When the
/// source's conditions lead the option, as they do in most games, and the
/// translation still starts with each of them in order, under any short
/// keyword, the source's prefix replaces them. Conditions that end the option
/// are restored the same way, read from the end. A translation may never add
/// a condition: the plugin would run it as code.
fn choice_translation_keeping_conditions<'t>(
    source: &str,
    translation: &'t str,
) -> Option<std::borrow::Cow<'t, str>> {
    let wanted = choice_conditions(source);
    if has_choice_conditions(&wanted, translation) {
        return Some(std::borrow::Cow::Borrowed(translation));
    }
    if wanted.is_empty() {
        return None;
    }
    let Some(prefix_end) = wanted
        .iter()
        .try_fold(0, |at, w| (w.start == at).then_some(w.end))
    else {
        return trailing_conditions_restored(source, translation, &wanted);
    };
    let mut rest = translation;
    for w in &wanted {
        // The renamed keyword: up to six letters, maybe a space, then the
        // source's own `(cond)`.
        let call = rest.trim_start();
        let keyword = call
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(call.len());
        if call[..keyword].chars().count() > 6 {
            return None;
        }
        rest = call[keyword..]
            .trim_start()
            .strip_prefix('(')?
            .strip_prefix(w.condition)?
            .strip_prefix(')')?;
    }
    let source_text = &source[prefix_end..];
    let gap = &source_text[..source_text.len() - source_text.trim_start().len()];
    let body = rest.trim_start();
    if body.is_empty() && !source_text.trim().is_empty() {
        return None;
    }
    let repaired = format!("{}{gap}{body}", &source[..prefix_end]);
    has_choice_conditions(&wanted, &repaired).then_some(std::borrow::Cow::Owned(repaired))
}

/// [`choice_translation_keeping_conditions`] for conditions that end the
/// option (`Talk if(s[2])`): the translation must end with each of them in
/// order, and its text gets the source's conditions back. The renamed keyword
/// is a short ASCII word glued to `(` (`si(`, `wenn(`), or nothing when the
/// translation dropped it; a word followed by a space stays text, so no word
/// is lost (`Hablar con ella (s[2])`). A keyword in another script is refused:
/// it cannot be told apart from the word before it. One case stays ambiguous:
/// a translation that drops the keyword and glues its last word to `(`
/// (`ella(s[2])`) looks like a renamed keyword (`es(s[12])`, the shape machine
/// translation gave in a real game), so that word is replaced.
fn trailing_conditions_restored<'t>(
    source: &str,
    translation: &'t str,
    wanted: &[ChoiceCondition<'_>],
) -> Option<std::borrow::Cow<'t, str>> {
    let suffix_start = wanted
        .iter()
        .rev()
        .try_fold(source.len(), |at, w| (w.end == at).then_some(w.start))?;
    let mut rest = translation;
    for w in wanted.iter().rev() {
        // The source's own `(cond)`, then the keyword glued to it: up to six
        // ASCII letters that start a word.
        let call = rest
            .trim_end()
            .strip_suffix(')')?
            .strip_suffix(w.condition)?
            .strip_suffix('(')?;
        let before = call.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        if call.len() - before.len() > 6
            || !(before.is_empty() || before.ends_with(|c: char| c.is_whitespace() || c == ')'))
        {
            return None;
        }
        rest = before;
    }
    let body = rest.trim_end();
    if body.is_empty() && !source[..suffix_start].trim().is_empty() {
        return None;
    }
    let repaired = format!("{body}{}", &source[suffix_start..]);
    has_choice_conditions(wanted, &repaired).then_some(std::borrow::Cow::Owned(repaired))
}

/// Show Choices rows (`…#cmd_N#choice_M`) carry MPP_ChoiceEX conditions.
fn is_show_choices_row(id: &str) -> bool {
    id.rsplit_once("#choice_")
        .is_some_and(|(_, index)| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
}

/// Word-wrap to lines whose visible length fits `width`. A word longer than
/// the width gets its own line rather than being split.
/// Fields that carry the game's own hand-wrapped line breaks — Iavra pack
/// values, item/actor `description` — get one flat line back from a provider,
/// which overflows the window. Restore the source's line width when the
/// translation exceeds it.
///
/// A single-line source is a name/label slot: it renders on one line, so an
/// overlong translation needs shorter wording, never a line break.
pub(crate) fn rewrap_to_source_width(source: &str, translation: &str) -> String {
    if !source.contains('\n') {
        return translation.to_string();
    }
    let width = source.lines().map(display_width).max().unwrap_or(0);
    if width == 0 {
        return translation.to_string();
    }
    if let Some((speaker, body)) = split_speaker_line(source, translation) {
        let source_body = source.split_once('\n').map_or("", |(_, rest)| rest);
        return format!("{speaker}\n{}", rewrap_lines(source_body, body, width));
    }
    rewrap_lines(source, translation, width)
}

/// The translation of a row with the line width of its source.
pub(crate) fn rewrap_row(entry: &StringEntry, translation: &str) -> String {
    if entry
        .tags
        .iter()
        .any(|tag| tag == "description" || tag == "plugin_cmd")
    {
        rewrap_description(&entry.source, translation)
    } else {
        rewrap_to_source_width(&entry.source, translation)
    }
}

/// [`rewrap_to_source_width`] for a description. The game does not show more lines
/// than the source has, and its window is wider than a source with short lines.
fn rewrap_description(source: &str, translation: &str) -> String {
    let usual = rewrap_to_source_width(source, translation);
    let count = source.lines().count();
    if count < 2 || usual.lines().count() <= count {
        return usual;
    }
    let measure = line_measure(translation);
    let written = translation.lines();
    if written.clone().count() <= count && written.clone().all(|line| measure(line) <= MIN_WIDTH) {
        return translation.to_string();
    }
    let wide = wrap_message(&one_line(translation), MIN_WIDTH);
    if wide.len() < usual.lines().count() {
        wide.join("\n")
    } else {
        usual
    }
}

/// Re-wrap `translation` to `width` unless it already fits, keeping the
/// source's blank-line paragraph layout when both sides have it.
fn rewrap_lines(source: &str, translation: &str, width: usize) -> String {
    let measure = line_measure(translation);
    if let Some(lines) = preserve_blank_line_layout(source, translation, |paragraph| {
        if paragraph.lines().all(|l| measure(l) <= width) {
            paragraph.split('\n').map(str::to_string).collect()
        } else {
            wrap_message(&one_line(paragraph), width)
        }
    }) {
        return lines.join("\n");
    }
    if translation.lines().all(|l| measure(l) <= width) {
        return translation.to_string();
    }
    wrap_message(&one_line(translation), width).join("\n")
}

/// Games without a name-box plugin write the speaker alone on the first
/// message line ("Karen", then "\"Hello\""). When the translation kept that
/// line too, return it, with the source's leading capital, and the dialogue
/// below it, so wrapping never glues the name into the dialogue.
pub(crate) fn split_speaker_line<'a>(
    source: &str,
    translation: &'a str,
) -> Option<(String, &'a str)> {
    if !locust_core::message_layout::has_speaker_line(source) {
        return None;
    }
    let (label, body) = translation.split_once('\n')?;
    if !locust_core::message_layout::is_speaker_label(label) || body.trim().is_empty() {
        return None;
    }
    let source_label = source.split('\n').next().unwrap_or_default();
    Some((match_leading_case(source_label, label.trim()), body))
}

/// Machine translators lowercase names they see as fragments ("karen").
/// Restore an uppercase first visible letter when the source label had one.
fn match_leading_case(source_label: &str, label: &str) -> String {
    match (first_visible_char(source_label), first_visible_char(label)) {
        (Some((_, source_first)), Some((at, first)))
            if source_first.is_uppercase() && first.is_lowercase() =>
        {
            let mut out = String::with_capacity(label.len() + 2);
            out.push_str(&label[..at]);
            out.extend(first.to_uppercase());
            out.push_str(&label[at + first.len_utf8()..]);
            out
        }
        _ => label.to_string(),
    }
}

/// Byte offset and value of the first character `visible_len` would count.
fn first_visible_char(s: &str) -> Option<(usize, char)> {
    let mut chars = s.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if c != '\\' {
            return Some((at, c));
        }
        let mut had_letters = false;
        while chars.peek().is_some_and(|(_, c)| c.is_ascii_alphabetic()) {
            chars.next();
            had_letters = true;
        }
        if chars.peek().is_some_and(|(_, c)| *c == '[') {
            for (_, c) in chars.by_ref() {
                if c == ']' {
                    break;
                }
            }
        } else if had_letters && chars.peek().is_some_and(|(_, c)| *c == '<') {
            for (_, c) in chars.by_ref() {
                if c == '>' {
                    break;
                }
            }
        } else if !had_letters
            && chars
                .peek()
                .is_some_and(|(_, c)| "{}$.|!><^\\".contains(*c))
        {
            chars.next();
        }
    }
    None
}

/// Empty (including whitespace-only) lines separate nonempty paragraphs; a
/// single newline inside a paragraph is just a hand-wrapped display line.
/// Record leading/trailing blanks too, using split rather than lines so a
/// final empty command is retained.
fn message_paragraphs(text: &str) -> (Vec<String>, Vec<usize>) {
    let mut paragraphs = Vec::new();
    let mut blanks = vec![0];
    let mut paragraph = String::new();
    for line in text.split('\n') {
        if line.trim().is_empty() {
            if !paragraph.is_empty() {
                paragraphs.push(std::mem::take(&mut paragraph));
                blanks.push(0);
            }
            *blanks.last_mut().unwrap() += 1;
        } else {
            if !paragraph.is_empty() {
                paragraph.push('\n');
            }
            paragraph.push_str(line);
        }
    }
    if !paragraph.is_empty() {
        paragraphs.push(paragraph);
        blanks.push(0);
    }
    (paragraphs, blanks)
}

/// Match translated paragraphs to source paragraphs in order, restoring the
/// source's exact counts of blank lines around them. Provider blank-line
/// counts are separators, not extra display rows. If paragraph counts differ,
/// the mapping is ambiguous: callers keep the previous wrapping behaviour on
/// the entire translation, never discarding unmatched text or adding blanks.
pub(crate) fn preserve_blank_line_layout(
    source: &str,
    translation: &str,
    mut wrap: impl FnMut(&str) -> Vec<String>,
) -> Option<Vec<String>> {
    let (source_paragraphs, blanks) = message_paragraphs(source);
    if !blanks.iter().any(|&n| n > 0) {
        return None;
    }
    let (paragraphs, _) = message_paragraphs(translation);
    if paragraphs.is_empty() || paragraphs.len() != source_paragraphs.len() {
        return None;
    }
    let mut lines = vec![String::new(); blanks[0]];
    for (paragraph, &blank_count) in paragraphs.iter().zip(&blanks[1..]) {
        lines.extend(wrap(paragraph));
        lines.extend(std::iter::repeat_with(String::new).take(blank_count));
    }
    Some(lines)
}

/// List markers (`・`, `■`, ...) that open a line of the source block, after
/// its leading blanks and any name tag. Providers flatten such lists into one
/// paragraph; these markers say where the game's own items began. A run of
/// markers is not one (see `in_marker_run`).
fn source_line_markers(source_lines: &[&str]) -> Vec<char> {
    const MARKERS: &str = "・■□●○◆◇★☆※▶▷•";
    let mut found = Vec::new();
    for line in source_lines {
        let (_, body) = split_name_tag(line);
        let body = body.trim_start();
        if let Some(first) = body.chars().next() {
            if MARKERS.contains(first) && !in_marker_run(body, 0, first) && !found.contains(&first)
            {
                found.push(first);
            }
        }
    }
    found
}

/// Whether the marker `c` at byte `i` of `text` belongs to a run of the same
/// marker, which is not a list item: touching (`・・・` ellipsis, `○○` blanked
/// number) or spaced (`・ ・ ・`). A marker across spaces counts only when it
/// is not itself part of a touching run, so in `uno・・・ ・dos` the second
/// `・` still opens an item.
fn in_marker_run(text: &str, i: usize, c: char) -> bool {
    let before = &text[..i];
    let after = &text[i + c.len_utf8()..];
    if before.ends_with(c) || after.starts_with(c) {
        return true;
    }
    let spaced_before = before.trim_end();
    if spaced_before.len() < before.len() {
        let mut left = spaced_before.chars().rev();
        if left.next() == Some(c) && left.next() != Some(c) {
            return true;
        }
    }
    let spaced_after = after.trim_start();
    if spaced_after.len() < after.len() {
        let mut right = spaced_after.chars();
        if right.next() == Some(c) && right.next() != Some(c) {
            return true;
        }
    }
    false
}

/// Split before each marker that is not part of a run (never at the start),
/// trimming the pieces, so each list item wraps on its own lines.
fn split_before_markers<'a>(text: &'a str, markers: &[char]) -> Vec<&'a str> {
    if markers.is_empty() {
        return vec![text];
    }
    let mut items = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if i <= start || !markers.contains(&c) {
            continue;
        }
        if !in_marker_run(text, i, c) {
            let item = text[start..i].trim();
            if !item.is_empty() {
                items.push(item);
            }
            start = i;
        }
    }
    items.push(text[start..].trim());
    items
}

pub(crate) fn wrap_message(text: &str, width: usize) -> Vec<String> {
    let measure = line_measure(text);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        for (index, unit) in line_units(word).into_iter().enumerate() {
            let space = if index == 0 { " " } else { "" };
            if current.is_empty() {
                current = unit.to_string();
            } else if measure(&current) + space.len() + measure(unit) <= width {
                current.push_str(space);
                current.push_str(unit);
            } else {
                lines.push(std::mem::take(&mut current));
                current = unit.to_string();
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// The lines of a scrolling text such as the credits: those of the translation when
/// there are as many as in the source, only cut where they are too long.
pub(crate) fn scrolling_lines(source: &[String], translation: &str, width: usize) -> Vec<String> {
    let measure = line_measure(translation);
    let wrap = |text: &str| wrap_message(&one_line(text), width);
    let translation = &translation.replace('\r', "");
    if translation.split('\n').count() == source.len() {
        let fit = |line: &str| {
            if measure(line) <= width {
                vec![line.to_string()]
            } else {
                wrap(line)
            }
        };
        return translation.split('\n').flat_map(fit).collect();
    }
    preserve_blank_line_layout(&source.join("\n"), translation, wrap)
        .unwrap_or_else(|| wrap(translation))
}

/// Split a leading YEP-style name tag (`\n<Name>`) off a message, returning
/// (tag, rest). Returns an empty tag when the message doesn't start with one.
fn split_name_tag(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'\\') {
        return ("", text);
    }
    let mut i = 1;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == 1 || bytes.get(i) != Some(&b'<') {
        return ("", text);
    }
    match text[i..].find('>') {
        Some(end) => {
            let split = i + end + 1;
            (&text[..split], text[split..].trim_start())
        }
        None => ("", text),
    }
}

/// Highest cmd_ index embedded in an entry id, used to order injection.
fn last_cmd_index(id: &str) -> usize {
    id.rsplit('#')
        .find_map(|p| p.strip_prefix("cmd_").and_then(|s| s.parse().ok()))
        .unwrap_or(0)
}

impl Default for RpgMakerMvPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatPlugin for RpgMakerMvPlugin {
    fn id(&self) -> &str {
        "rpgmaker-mv"
    }

    fn name(&self) -> &str {
        "RPG Maker MV/MZ"
    }

    fn description(&self) -> &str {
        "RPG Maker MV and MZ JSON data files"
    }

    fn supported_extensions(&self) -> &[&str] {
        &[".json", ".jsono"]
    }

    fn supported_modes(&self) -> Vec<OutputMode> {
        vec![OutputMode::Replace, OutputMode::Add]
    }

    fn detect(&self, path: &Path) -> bool {
        if path.is_dir() {
            // Strong MZ/MV signals even when only POR .jsono + Iavra packs exist
            // (NW.js deploy has Chromium .pak files that must not steal detect).
            let has_rm_js = path.join("js").join("rmmz_core.js").exists()
                || path.join("js").join("rpg_core.js").exists()
                || path.join("www").join("js").join("rpg_core.js").exists();
            if let Some(data_dir) = Self::find_data_dir(path) {
                if Self::has_rpgmaker_json(&data_dir) {
                    return true;
                }
                if has_rm_js && (data_dir.exists()) {
                    // data/ present with engine JS — still RM even if empty markers
                    return Self::dir_has_iavra_lang_pack(&data_dir)
                        || Self::dir_has_map_data(&data_dir);
                }
            }
            return false;
        }
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                return Self::is_known_data_file(name) || Self::is_iavra_lang_pack_name(name);
            }
        }
        false
    }

    fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
        Ok(self.extract_with_diagnostics(path)?.entries)
    }

    fn extract_with_diagnostics(&self, path: &Path) -> Result<Extraction> {
        if path.is_file() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let entries = if Self::is_iavra_lang_pack_name(name) {
                Self::extract_iavra_pack_file(path)?
            } else {
                Self::extract_file(path)?
            };
            return Ok(Extraction {
                complete: true,
                entries,
                warnings: Vec::new(),
            });
        }

        let data_dir = Self::find_data_dir(path).ok_or_else(|| LocustError::ParseError {
            file: path.display().to_string(),
            message: "could not find data directory".to_string(),
        })?;

        // Fail loudly on encrypted games instead of silently extracting 0
        // strings. Protection plugins (common on DLsite) replace each data
        // file's contents with a wrapper: {"uid", "bid", "data": "<encoded>"}.
        if Self::is_encrypted(&data_dir) {
            return Err(LocustError::ParseError {
                file: data_dir.join("System.json").display().to_string(),
                message: "game data is encrypted (uid/bid/data wrapper) — decrypt it first \
                    (e.g. with an RPG Maker MV/MZ decrypter) and then extract the decrypted copy"
                    .to_string(),
            });
        }

        let mut all_entries = Vec::new();
        let mut warnings = Vec::new();

        // Iavra multi-pack first: these hold the real player-facing strings when
        // maps only store {{keys}}. Prefer source lang `en`, else first available.
        match Self::extract_iavra_packs(path, &data_dir, &mut warnings) {
            Ok(entries) => all_entries.extend(entries),
            Err(e) => {
                tracing::warn!("Iavra pack extract skipped: {}", e);
                warnings.push(format!(
                    "skipped Iavra packs in {}: {e}",
                    data_dir.strip_prefix(path).unwrap_or(&data_dir).display()
                ));
            }
        }

        if crate::file_workers::worker_count() == 1 || !Self::has_parallel_file_count(&data_dir) {
            for dir_entry in std::fs::read_dir(&data_dir)? {
                let dir_entry = dir_entry?;
                let file_path = dir_entry.path();
                if let Some(name) = file_path.file_name().and_then(|n| n.to_str()) {
                    if Self::is_known_data_file(name) {
                        match Self::extract_file(&file_path) {
                            Ok(entries) => all_entries.extend(entries),
                            Err(e) => {
                                tracing::warn!("Failed to extract {}: {}", file_path.display(), e);
                                warnings.push(format!(
                                    "skipped database file {}: {e}",
                                    file_path.strip_prefix(path).unwrap_or(&file_path).display()
                                ));
                            }
                        }
                    }
                }
            }
        } else {
            // Preserve directory encounter order when merging entries and warnings.
            let mut files = Vec::new();
            let mut discovery_error = None;
            for entry in std::fs::read_dir(&data_dir)? {
                match entry {
                    Ok(entry) => files.push(entry.path()),
                    Err(error) => {
                        discovery_error = Some(error);
                        break;
                    }
                }
            }
            if crate::file_workers::parallel(
                crate::file_workers::Phase::RpgExtract,
                files.len(),
                || {
                    let (min_files, min_bytes, _) =
                        crate::file_workers::thresholds(crate::file_workers::Phase::RpgExtract);
                    files
                        .iter()
                        .filter(|file| {
                            file.file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(Self::is_known_data_file)
                                && file
                                    .metadata()
                                    .is_ok_and(|metadata| metadata.len() >= min_bytes)
                        })
                        .take(min_files)
                        .count()
                        == min_files
                },
            ) {
                crate::file_workers::ordered(
                    &files,
                    |file_path| {
                        file_path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .filter(|name| Self::is_known_data_file(name))
                            .map(|_| Self::extract_file(file_path))
                    },
                    |file_path, result| -> Result<()> {
                        match result {
                            Some(Ok(entries)) => all_entries.extend(entries),
                            Some(Err(error)) => {
                                tracing::warn!(
                                    "Failed to extract {}: {}",
                                    file_path.display(),
                                    error
                                );
                                warnings.push(format!(
                                    "skipped database file {}: {error}",
                                    file_path.strip_prefix(path).unwrap_or(file_path).display()
                                ));
                            }
                            None => {}
                        }
                        Ok(())
                    },
                )?;
            } else {
                for file_path in &files {
                    if let Some(name) = file_path.file_name().and_then(|name| name.to_str()) {
                        if Self::is_known_data_file(name) {
                            match Self::extract_file(file_path) {
                                Ok(entries) => all_entries.extend(entries),
                                Err(error) => {
                                    tracing::warn!(
                                        "Failed to extract {}: {}",
                                        file_path.display(),
                                        error
                                    );
                                    warnings.push(format!(
                                        "skipped database file {}: {error}",
                                        file_path.strip_prefix(path).unwrap_or(file_path).display()
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            // Emit preceding diagnostics before surfacing a directory iterator error.
            if let Some(error) = discovery_error {
                return Err(error.into());
            }
        }

        match rpgmaker_plugins::extract(&rpgmaker_plugins::file_beside(&data_dir)) {
            Ok(entries) => all_entries.extend(entries),
            Err(error) => warnings.push(format!("skipped js/plugins.js: {error}")),
        }

        Ok(Extraction {
            complete: warnings.is_empty(),
            entries: all_entries,
            warnings,
        })
    }

    fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
        self.inject_with_originals(path, entries, &HashMap::new())
    }

    fn inject_revision(
        &self,
        path: &Path,
        entries: &mut [StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<InjectionReport> {
        self.inject_with_originals(path, entries, originals)
    }

    fn inject_add(
        &self,
        path: &Path,
        lang: &str,
        entries: &[StringEntry],
    ) -> Result<InjectionReport> {
        self.inject_add_again(path, lang, entries, &HashSet::new(), &HashSet::new())
    }

    fn inject_add_again(
        &self,
        path: &Path,
        lang: &str,
        entries: &[StringEntry],
        cleared: &HashSet<String>,
        created: &HashSet<PathBuf>,
    ) -> Result<InjectionReport> {
        let game_root = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let data_dir = Self::find_data_dir(game_root).unwrap_or_else(|| game_root.join("data"));

        // Multi-pack Iavra: write data/lang_{pack}_{lang}.jsono (not Languages/{lang}.json)
        let has_iavra = entries.iter().any(|e| {
            e.file_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(Self::is_iavra_lang_pack_name)
                || e.tags.iter().any(|t| t == "iavra")
        }) || Self::dir_has_iavra_lang_pack(&data_dir);

        if has_iavra {
            return Self::inject_add_iavra_packs(&data_dir, lang, entries, (cleared, created));
        }

        // No language plugin reads the parameters of the other plugins.
        let (plugin_rows, entries): (Vec<&StringEntry>, Vec<&StringEntry>) = entries
            .iter()
            .partition(|entry| rpgmaker_plugins::is_plugin_row(entry));
        let version = Self::detect_version(game_root);
        let mut strings_written = 0;
        let lost = (plugin_rows.iter())
            .filter(|row| added_translation(row).is_some())
            .count();
        let mut untranslated = plugin_rows.len() - lost;
        let mut files_written: Vec<PathBuf> = Vec::new();
        let mut warnings = Vec::new();
        if lost > 0 {
            warnings.push(
                "The texts of js/plugins.js are not in the added language. Replace and Direct mode \
                 translate them."
                    .to_string(),
            );
        }

        match version {
            MvMzVersion::Mz | MvMzVersion::Unknown => {
                // MZ format: data/Languages/{lang}.json
                let lang_dir = game_root.join("data").join("Languages");
                std::fs::create_dir_all(&lang_dir)?;
                let lang_file = lang_dir.join(format!("{}.json", lang));

                let mut map = serde_json::Map::new();
                for entry in entries {
                    if let Some(translation) = added_translation(entry) {
                        // Language files are shown as written, like Iavra packs:
                        // restore the source's line width and speaker line.
                        map.insert(
                            entry.id.clone(),
                            serde_json::Value::String(rewrap_row(entry, translation)),
                        );
                        strings_written += 1;
                    } else {
                        untranslated += 1;
                    }
                }
                let output = serde_json::to_string_pretty(&serde_json::Value::Object(map))?;
                std::fs::write(&lang_file, output)?;
                files_written.push(lang_file);
            }
            MvMzVersion::Mv => {
                // MV Iavra format: <data>/i18n/{lang}.json, next to the game's
                // own data (www/data on deployed games, data/ on root layouts).
                // With no data folder on disk, a deployed game (www/js) still
                // gets www/data, never a new top-level data/ outside www/.
                let i18n_dir = match Self::find_data_dir(game_root) {
                    Some(dir) => dir,
                    None if game_root
                        .join("www")
                        .join("js")
                        .join("rpg_core.js")
                        .is_file() =>
                    {
                        game_root.join("www").join("data")
                    }
                    None => data_dir.clone(),
                }
                .join("i18n");
                std::fs::create_dir_all(&i18n_dir)?;
                let lang_file = i18n_dir.join(format!("{}.json", lang));

                let mut strings_map = serde_json::Map::new();
                for entry in entries {
                    if let Some(translation) = added_translation(entry) {
                        strings_map.insert(
                            entry.source.clone(),
                            serde_json::Value::String(rewrap_row(entry, translation)),
                        );
                        strings_written += 1;
                    } else {
                        untranslated += 1;
                    }
                }
                let mut root = serde_json::Map::new();
                root.insert(
                    "strings".to_string(),
                    serde_json::Value::Object(strings_map),
                );
                let output = serde_json::to_string_pretty(&serde_json::Value::Object(root))?;
                std::fs::write(&lang_file, output)?;
                files_written.push(lang_file);
            }
        }
        for file in &files_written {
            let shown = file.strip_prefix(game_root).unwrap_or(file);
            warnings.push(format!(
                "The translation shows only if a language plugin of the game reads {}. If there is \
                 none, use Replace or Direct mode.",
                shown.to_string_lossy().replace('\\', "/")
            ));
        }

        Ok(InjectionReport {
            files_modified: 1,
            strings_written,
            warnings,
            files_written,
            ..add_report(untranslated, lost)
        })
    }
}

impl RpgMakerMvPlugin {
    fn inject_with_originals(
        &self,
        path: &Path,
        entries: &[StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<InjectionReport> {
        let mut files_modified = 0;
        let mut strings_written = 0;
        let mut strings_skipped = 0;
        let mut skip_reasons = std::collections::BTreeMap::new();
        let warnings = Vec::new();
        let mut files_written: Vec<PathBuf> = Vec::new();

        let (plugin_rows, entries): (Vec<&StringEntry>, Vec<&StringEntry>) = entries
            .iter()
            .partition(|entry| rpgmaker_plugins::is_plugin_row(entry));

        // First-seen file order governs reports, errors and coordinator writes;
        // the HashMap is only a lookup, never an iteration order.
        let mut by_file: HashMap<String, Vec<&StringEntry>> = HashMap::new();
        let mut file_order = Vec::new();
        for entry in entries {
            let filename = entry
                .file_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            match by_file.entry(filename) {
                std::collections::hash_map::Entry::Vacant(group) => {
                    file_order.push(group.key().clone());
                    group.insert(Vec::new()).push(entry);
                }
                std::collections::hash_map::Entry::Occupied(mut group) => {
                    group.get_mut().push(entry);
                }
            }
        }

        let data_dir = if path.is_dir() {
            Self::find_data_dir(path).unwrap_or_else(|| path.to_path_buf())
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };

        if crate::file_workers::parallel(
            crate::file_workers::Phase::RpgInject,
            file_order.len(),
            || {
                let (min_files, _, min_entries) =
                    crate::file_workers::thresholds(crate::file_workers::Phase::RpgInject);
                by_file
                    .values()
                    .filter(|entries| entries.len() >= min_entries)
                    .take(min_files)
                    .count()
                    == min_files
            },
        ) && crate::file_workers::independent_files(
            file_order.iter().map(|filename| data_dir.join(filename)),
        ) {
            crate::file_workers::ordered(
                &file_order,
                |filename| {
                    Self::prepare_data_file(
                        &data_dir.join(filename),
                        filename,
                        &by_file[filename],
                        originals,
                    )
                },
                |filename, prepared| -> Result<()> {
                    let file_path = data_dir.join(filename);
                    // A speculative read can overlap a preceding aliased write.
                    // Retry errors at the serial position, after that write ends.
                    let mut prepared = prepared.or_else(|_| {
                        Self::prepare_data_file(&file_path, filename, &by_file[filename], originals)
                    })?;
                    // A revision proof can itself alias a preceding live target.
                    // Verify it at the serial position, after preceding writes.
                    if let Some(original) = originals.get(&file_path) {
                        if file_path.exists() {
                            original.read_bytes()?;
                        }
                    }
                    // Distinct names can alias the same physical file. Serial reads
                    // would observe the preceding write, so discard stale preparation.
                    if let Some(source) = &prepared.source {
                        if std::fs::read(&file_path)? != *source {
                            prepared = Self::prepare_data_file(
                                &file_path,
                                filename,
                                &by_file[filename],
                                originals,
                            )?;
                        }
                    }
                    match prepared.output {
                        Some(DataOutput::Pristine(bytes)) => std::fs::write(&file_path, bytes)?,
                        Some(DataOutput::Encoded(text)) => {
                            EncodingDetector::write_file_encoded(&file_path, &text, "UTF-8")?
                        }
                        None => {}
                    }
                    files_modified += prepared.report.files_modified;
                    strings_written += prepared.report.strings_written;
                    strings_skipped += prepared.report.strings_skipped;
                    files_written.extend(prepared.report.files_written);
                    for (reason, count) in prepared.report.skip_reasons {
                        *skip_reasons.entry(reason).or_default() += count;
                    }
                    Ok(())
                },
            )?;
        } else {
            for filename in &file_order {
                let file_entries = &by_file[filename];
                let file_path = data_dir.join(filename);
                if !file_path.exists() {
                    strings_skipped += file_entries.len();
                    *skip_reasons.entry("missing_target".into()).or_default() += file_entries.len();
                    continue;
                }

                // Core supplies originals only for verified prior Direct outputs.
                // Rebuild in memory from the exact checked bytes so event indices,
                // source widths and untranslated fields never depend on prior runs.
                let original = originals
                    .get(&file_path)
                    .map(RevisionOriginal::read_bytes)
                    .transpose()?;
                let mut json = if let Some(bytes) = &original {
                    Self::parse_data_json(&file_path, bytes)?
                } else {
                    Self::read_data_json(&file_path)?
                };
                // Validate sources/tags against the same baseline before any splice.
                // Files without revision proof retain the normal live-source checks.
                let current_entries = if Self::is_iavra_lang_pack_name(filename) {
                    Self::extract_iavra_pack_json(&file_path, &json)?
                } else {
                    Self::extract_file_json(&file_path, &json)?
                };
                let current_by_id: HashMap<String, (String, Vec<String>)> = current_entries
                    .into_iter()
                    .map(|entry| (entry.id, (entry.source, entry.tags)))
                    .collect();
                let mut file_changed = false;
                let mut json_changed = false;

                // Message-block splices change command counts, so apply from the
                // bottom of each event list up: earlier indices stay valid.
                let mut ordered = file_entries.clone();
                ordered.sort_by_key(|e| std::cmp::Reverse(last_cmd_index(&e.id)));

                for entry in ordered {
                    if let Some(ref translation) = entry.translation {
                        let Some((current, current_tags)) = current_by_id.get(&entry.id) else {
                            strings_skipped += 1;
                            *skip_reasons.entry("missing_target".into()).or_default() += 1;
                            continue;
                        };
                        if current != &entry.source
                            || (entry.tags.iter().any(|t| t == "d_text")
                                && !current_tags.iter().any(|t| t == "d_text"))
                        {
                            strings_skipped += 1;
                            *skip_reasons.entry("source_changed".into()).or_default() += 1;
                            continue;
                        }
                        // On revision, restoring the original text is also an edit.
                        if translation == &entry.source {
                            if original.is_some() {
                                strings_written += 1;
                                file_changed = true;
                            } else {
                                strings_skipped += 1;
                                *skip_reasons.entry("unchanged".into()).or_default() += 1;
                            }
                            // Keep original line breaks, just like a fresh injection.
                            continue;
                        }
                        let Some(translation) = Self::prepared_translation(entry, translation)
                        else {
                            strings_skipped += 1;
                            *skip_reasons.entry("unsafe_controls".into()).or_default() += 1;
                            // On revision the file is rebuilt from the original, which
                            // puts the game's own text back in place of an older output.
                            file_changed |= original.is_some();
                            continue;
                        };
                        Self::apply_translation(&mut json, filename, &entry.id, &translation);
                        strings_written += 1;
                        file_changed = true;
                        json_changed = true;
                    } else {
                        strings_skipped += 1;
                        *skip_reasons.entry("untranslated".into()).or_default() += 1;
                    }
                }

                if file_changed {
                    match &original {
                        // Restoring only source-valued translations is a pristine
                        // no-op oracle: preserve its exact serialization and BOM.
                        Some(bytes) if !json_changed => std::fs::write(&file_path, bytes)?,
                        _ => Self::write_data_file(&file_path, &json)?,
                    }
                    files_modified += 1;
                    files_written.push(file_path.clone());
                }
            }
        }

        if !plugin_rows.is_empty() {
            let file = rpgmaker_plugins::file_beside(&data_dir);
            let report = rpgmaker_plugins::inject(&file, &plugin_rows, originals.get(&file))?;
            files_modified += report.files_modified;
            strings_written += report.strings_written;
            strings_skipped += report.strings_skipped;
            files_written.extend(report.files_written);
            for (reason, count) in report.skip_reasons {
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

    /// The text injection writes for a translated row, or `None` to skip it.
    /// Replace mode reaches Iavra packs and multi-line database `description`
    /// fields too, so every row gets its source's line width back (message
    /// blocks then wrap each paragraph at their width floor). Show Choices
    /// options keep their MPP_ChoiceEX conditions; one whose translation would
    /// break or add a condition is skipped.
    fn prepared_translation(entry: &StringEntry, translation: &str) -> Option<String> {
        // Lines of these languages cannot be joined again: `apply_message_block` wraps them.
        if entry.id.ends_with("#msg") && translation.contains(is_cjk_letter) {
            return Some(translation.to_string());
        }
        if !is_show_choices_row(&entry.id) {
            return Some(rewrap_row(entry, translation));
        }
        let kept = choice_translation_keeping_conditions(&entry.source, translation)?;
        let wrapped = rewrap_to_source_width(&entry.source, &kept);
        // Re-wrapping joins lines, which can complete a condition the check
        // above saw as broken: check the text that is actually written.
        has_choice_conditions(&choice_conditions(&entry.source), &wrapped).then_some(wrapped)
    }

    fn prepare_data_file(
        file_path: &Path,
        filename: &str,
        file_entries: &[&StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<PreparedDataFile> {
        let mut report = InjectionReport {
            skip_reasons: Default::default(),
            files_modified: 0,
            strings_written: 0,
            strings_skipped: 0,
            warnings: Vec::new(),
            files_written: Vec::new(),
        };
        if !file_path.exists() {
            report.strings_skipped = file_entries.len();
            report
                .skip_reasons
                .insert("missing_target".into(), file_entries.len());
            return Ok(PreparedDataFile {
                source: None,
                output: None,
                report,
            });
        }
        let mut strings_written = 0;
        let mut strings_skipped = 0;
        let mut skip_reasons = std::collections::BTreeMap::new();
        let source = if originals.contains_key(file_path) {
            None
        } else {
            Some(std::fs::read(file_path)?)
        };
        // Core supplies originals only for verified prior Direct outputs.
        // Rebuild in memory from the exact checked bytes so event indices,
        // source widths and untranslated fields never depend on prior runs.
        let original = originals
            .get(file_path)
            .map(RevisionOriginal::read_bytes)
            .transpose()?;
        let mut json = if let Some(bytes) = &original {
            Self::parse_data_json(file_path, bytes)?
        } else {
            Self::parse_data_json(file_path, source.as_ref().unwrap())?
        };
        // Validate sources/tags against the same baseline before any splice.
        // Files without revision proof retain the normal live-source checks.
        let current_entries = if Self::is_iavra_lang_pack_name(filename) {
            Self::extract_iavra_pack_json(file_path, &json)?
        } else {
            Self::extract_file_json(file_path, &json)?
        };
        let current_by_id: HashMap<String, (String, Vec<String>)> = current_entries
            .into_iter()
            .map(|entry| (entry.id, (entry.source, entry.tags)))
            .collect();
        let mut file_changed = false;
        let mut json_changed = false;

        // Message-block splices change command counts, so apply from the
        // bottom of each event list up: earlier indices stay valid.
        let mut ordered = file_entries.to_vec();
        ordered.sort_by_key(|e| std::cmp::Reverse(last_cmd_index(&e.id)));

        for entry in ordered {
            if let Some(ref translation) = entry.translation {
                let Some((current, current_tags)) = current_by_id.get(&entry.id) else {
                    strings_skipped += 1;
                    *skip_reasons.entry("missing_target".into()).or_default() += 1;
                    continue;
                };
                if current != &entry.source
                    || (entry.tags.iter().any(|t| t == "d_text")
                        && !current_tags.iter().any(|t| t == "d_text"))
                {
                    strings_skipped += 1;
                    *skip_reasons.entry("source_changed".into()).or_default() += 1;
                    continue;
                }
                // On revision, restoring the original text is also an edit.
                if translation == &entry.source {
                    if original.is_some() {
                        strings_written += 1;
                        file_changed = true;
                    } else {
                        strings_skipped += 1;
                        *skip_reasons.entry("unchanged".into()).or_default() += 1;
                    }
                    // Keep original line breaks, just like a fresh injection.
                    continue;
                }
                let Some(translation) = Self::prepared_translation(entry, translation) else {
                    strings_skipped += 1;
                    *skip_reasons.entry("unsafe_controls".into()).or_default() += 1;
                    // On revision the file is rebuilt from the original, which
                    // puts the game's own text back in place of an older output.
                    file_changed |= original.is_some();
                    continue;
                };
                Self::apply_translation(&mut json, filename, &entry.id, &translation);
                strings_written += 1;
                file_changed = true;
                json_changed = true;
            } else {
                strings_skipped += 1;
                *skip_reasons.entry("untranslated".into()).or_default() += 1;
            }
        }

        let output = if file_changed {
            report.files_modified = 1;
            report.files_written.push(file_path.to_path_buf());
            Some(match original {
                Some(bytes) if !json_changed => DataOutput::Pristine(bytes),
                _ => DataOutput::Encoded(Self::serialize_data_file(file_path, &json)?),
            })
        } else {
            None
        };
        report.strings_written = strings_written;
        report.strings_skipped = strings_skipped;
        report.skip_reasons = skip_reasons;
        Ok(PreparedDataFile {
            source,
            output,
            report,
        })
    }

    /// Write JSON (pretty for .json, LZString base64 for .jsono).
    fn write_data_file(file_path: &Path, json: &serde_json::Value) -> Result<()> {
        let text = Self::serialize_data_file(file_path, json)?;
        EncodingDetector::write_file_encoded(file_path, &text, "UTF-8")
    }

    fn serialize_data_file(file_path: &Path, json: &serde_json::Value) -> Result<String> {
        let is_jsono = file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsono"));
        if is_jsono {
            Ok(lz_str::compress_to_base64(&serde_json::to_string(json)?))
        } else {
            Ok(serde_json::to_string_pretty(json)?)
        }
    }

    fn read_data_json(file_path: &Path) -> Result<serde_json::Value> {
        Self::parse_data_json(file_path, &std::fs::read(file_path)?)
    }

    fn parse_data_json(file_path: &Path, bytes: &[u8]) -> Result<serde_json::Value> {
        let (raw, _enc) = EncodingDetector::detect_and_decode(bytes)?;
        let content = Self::decode_data_file_text(file_path, &raw)?;
        Ok(serde_json::from_str(&content)?)
    }

    /// Remap `lang_{pack}_{srcLang}.jsono` → `lang_{pack}_{targetLang}.jsono`.
    fn iavra_target_filename(source_filename: &str, target_lang: &str) -> Option<String> {
        if !Self::is_iavra_lang_pack_name(source_filename) {
            return None;
        }
        let stem = Self::strip_data_ext(source_filename);
        let (pack, _src) = Self::parse_iavra_pack_stem(stem)?;
        let ext = if source_filename.ends_with(".jsono") {
            "jsono"
        } else {
            "json"
        };
        Some(format!("lang_{pack}_{target_lang}.{ext}"))
    }

    /// Write/merge Iavra multi-packs for `target_lang` from extracted source-pack entries.
    fn inject_add_iavra_packs(
        data_dir: &Path,
        target_lang: &str,
        entries: &[StringEntry],
        (cleared, created): (&HashSet<String>, &HashSet<PathBuf>),
    ) -> Result<InjectionReport> {
        let mut kept = 0;
        let mut originals: HashMap<String, Vec<(String, &StringEntry)>> = HashMap::new();
        let mut by_pack: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut pack_source_file: HashMap<String, String> = HashMap::new();
        let mut strings_written = 0usize;
        let (mut untranslated, mut lost) = (0, 0);

        for entry in entries {
            let translation = added_translation(entry);
            let filename = entry
                .file_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let stem = Self::strip_data_ext(filename);
            let pack = Self::is_iavra_lang_pack_name(filename)
                .then(|| Self::parse_iavra_pack_stem(stem))
                .flatten();
            let Some((pack, _src_lang)) = pack else {
                match translation {
                    Some(_) => lost += 1,
                    None => untranslated += 1,
                }
                continue;
            };
            pack_source_file
                .entry(pack.to_string())
                .or_insert_with(|| filename.to_string());

            let key = entry
                .id
                .strip_prefix(&format!("{filename}#"))
                .unwrap_or(entry.id.as_str());
            if let Some(translation) = translation {
                by_pack.entry(pack.to_string()).or_default().insert(
                    key.to_string(),
                    rewrap_to_source_width(&entry.source, translation),
                );
                strings_written += 1;
            } else {
                untranslated += 1;
                let rows = originals.entry(pack.to_string()).or_default();
                rows.push((key.to_string(), entry));
                // A pack without any translation left is not new.
                if cleared.contains(&entry.id) {
                    by_pack.entry(pack.to_string()).or_default();
                }
            }
        }

        let mut files_written = Vec::new();
        let mut files_modified = 0usize;

        for (pack, translations) in by_pack {
            let src_name = pack_source_file
                .get(&pack)
                .cloned()
                .unwrap_or_else(|| format!("lang_{pack}_en.jsono"));
            let Some(target_name) = Self::iavra_target_filename(&src_name, target_lang) else {
                continue;
            };
            let target_path = data_dir.join(&target_name);
            let src_path = data_dir.join(&src_name);
            let added_before = target_path.exists();
            // An added pack has the texts of translations that the project has no more.
            let ours = target_path
                .canonicalize()
                .is_ok_and(|path| created.contains(&path));
            let rows = originals.remove(&pack).unwrap_or_default();
            if added_before && !ours {
                kept += rows.iter().filter(|(_, e)| cleared.contains(&e.id)).count();
            }
            if translations.is_empty() && !ours {
                continue;
            }

            let mut obj: serde_json::Map<String, serde_json::Value> = if added_before {
                Self::read_data_json(&target_path)?
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
            } else if src_path.exists() {
                Self::read_data_json(&src_path)?
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
            } else {
                serde_json::Map::new()
            };

            // The pack of the game may have the texts of a Direct injection.
            for (key, entry) in rows {
                if !added_before || (ours && cleared.contains(&entry.id)) {
                    obj.insert(key, serde_json::Value::String(entry.source.clone()));
                }
            }
            for (k, v) in translations {
                obj.insert(k, serde_json::Value::String(v));
            }

            Self::write_data_file(&target_path, &serde_json::Value::Object(obj))?;
            files_modified += 1;
            files_written.push(target_path);
        }

        let mut warnings = Vec::new();
        if kept > 0 {
            warnings.push(format!(
                "{kept} texts without a translation in this project keep what the language packs \
                 of the game say, which can be a translation that was removed. To be sure, \
                 restore the original game and inject again."
            ));
        }
        if lost > 0 {
            warnings.push(format!(
                "{lost} translations are not in the added language, because the language packs of \
                 the game do not hold their texts. Replace and Direct mode translate them."
            ));
        }
        Ok(InjectionReport {
            files_modified,
            strings_written,
            warnings,
            files_written,
            ..add_report(untranslated, lost)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("rpgmaker_mv")
    }

    fn temp_game_dir() -> tempfile::TempDir {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_rpg_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let src = fixture_dir();
        copy_dir(&src, &dir);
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
    fn the_name_of_the_currency_is_offered() {
        let dir = temp_game_dir();
        let data = RpgMakerMvPlugin::find_data_dir(dir.path()).unwrap();
        let file = data.join("System.json");
        for (name, offered) in [
            ("ゴールド", true),
            ("円", true),
            ("Coins", true),
            ("G", false),
        ] {
            let system = serde_json::json!({"gameTitle": "Game", "currencyUnit": name});
            fs::write(&file, system.to_string()).unwrap();
            let mut rows = RpgMakerMvPlugin::extract_file(&file).unwrap();
            rows.retain(|row| row.id == "System.json#currencyUnit");
            assert_eq!(rows.len(), usize::from(offered), "{name}");
            for row in &mut rows {
                row.translation = Some("Monedas".into());
            }
            RpgMakerMvPlugin::new().inject(dir.path(), &rows).unwrap();
            let written = RpgMakerMvPlugin::read_data_json(&file).unwrap();
            let expected = if offered { "Monedas" } else { name };
            assert_eq!(written["currencyUnit"], expected);
            assert_eq!(written["gameTitle"], "Game");
        }
    }

    fn mv_plugin_fixture(filename: &str, command: &str) -> (serde_json::Value, String) {
        let list = serde_json::json!([
            {"code": 356, "indent": 1, "parameters": [command]},
            {"code": 250, "indent": 1, "parameters": [{"name": "Sound", "volume": 90}]},
            {"code": 0, "indent": 0, "parameters": []}
        ]);
        let (json, prefix) = match filename {
            "Map001.json" => (
                serde_json::json!({"displayName": "Room", "events": [null,
                    {"name": "Event", "pages": [{"list": list}]}]}),
                "0#event_1#page_0",
            ),
            "CommonEvents.json" => (
                serde_json::json!([null, {"name": "Common", "trigger": 0, "list": list}]),
                "1",
            ),
            "Troops.json" => (
                serde_json::json!([null, {"name": "Troop", "members": [],
                    "pages": [{"list": list}]}]),
                "1#page_0",
            ),
            _ => panic!("unexpected plugin fixture: {filename}"),
        };
        (json, format!("{filename}#{prefix}#cmd_0"))
    }

    fn mv_plugin_command_mut<'a>(
        filename: &str,
        json: &'a mut serde_json::Value,
    ) -> &'a mut serde_json::Value {
        match filename {
            "Map001.json" => &mut json["events"][1]["pages"][0]["list"][0],
            "CommonEvents.json" => &mut json[1]["list"][0],
            "Troops.json" => &mut json[1]["pages"][0]["list"][0],
            _ => panic!("unexpected plugin fixture: {filename}"),
        }
    }

    fn assert_mv_plugin_roundtrip(
        filename: &str,
        command: &str,
        source: &str,
        translation: &str,
        rebuilt: &str,
        tags: &[&str],
    ) {
        let game = tempfile::tempdir().unwrap();
        let file = game.path().join(filename);
        let (original, id) = mv_plugin_fixture(filename, command);
        let bytes = serde_json::to_vec(&original).unwrap();
        fs::write(&file, &bytes).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&file).unwrap();
        let row = entries.iter_mut().find(|e| e.id == id).expect("356 row");
        assert_eq!(row.source, source);
        assert_eq!(row.tags, tags);
        row.translation = Some(translation.into());
        let report = plugin.inject(&file, &entries).unwrap();
        assert_eq!(report.strings_written, 1);
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let mut expected = original;
        mv_plugin_command_mut(filename, &mut expected)["parameters"][0] =
            serde_json::json!(rebuilt);
        assert_eq!(written, expected, "only the command body may change");
        let again = plugin.extract(&file).unwrap();
        assert_eq!(
            again.iter().find(|e| e.id == id).unwrap().source,
            translation
        );
    }

    #[test]
    fn test_mv_actor_nickname_roundtrip() {
        let game = temp_game_dir();
        let file = game.path().join("data/Actors.json");
        let original = serde_json::json!([null, {
            "id": 1, "name": "Hero", "nickname": "The Wanderer",
            "profile": "A former knight.\nNow a wanderer.", "classId": 2
        }]);
        fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(game.path()).unwrap();
        let id = "Actors.json#1#nickname";
        let row = entries
            .iter_mut()
            .find(|e| e.id == id)
            .expect("nickname row");
        assert_eq!(row.source, "The Wanderer");
        assert_eq!(row.tags, ["actor_nickname"]);
        assert_eq!(row.context, None);
        assert_eq!(row.metadata["format_id"], "rpgmaker-mv");
        row.translation = Some("El viajero".into());
        let report = plugin.inject(game.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 1);
        assert_eq!(report.files_modified, 1);
        let mut expected = original;
        expected[1]["nickname"] = serde_json::json!("El viajero");
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(written, expected);
        let again = plugin.extract(game.path()).unwrap();
        let row = again.iter().find(|e| e.id == id).unwrap();
        assert_eq!(row.source, "El viajero");
        assert_eq!(row.tags, ["actor_nickname"]);
    }

    fn assert_mv_actor_text_roundtrip(filename: &str, code: i64, source: &str, translation: &str) {
        let game = tempfile::tempdir().unwrap();
        let file = game.path().join(filename);
        let (mut original, id) = mv_plugin_fixture(filename, "D_TEXT Placeholder");
        let command = mv_plugin_command_mut(filename, &mut original);
        command["code"] = serde_json::json!(code);
        command["parameters"] = serde_json::json!([1, source]);
        fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&file).unwrap();
        assert_eq!(entries.iter().filter(|e| e.id == id).count(), 1);
        assert_eq!(entries.iter().filter(|e| e.source == source).count(), 1);
        let row = entries.iter_mut().find(|e| e.id == id).unwrap();
        assert_eq!(row.source, source);
        assert_eq!(
            row.tags,
            [if code == 324 {
                "actor_nickname"
            } else {
                "description"
            }]
        );
        assert_eq!(row.context, None);
        assert_eq!(row.metadata["format_id"], "rpgmaker-mv");
        row.translation = Some(translation.into());
        let report = plugin.inject(&file, &entries).unwrap();
        assert_eq!(report.strings_written, 1);
        assert_eq!(report.files_modified, 1);
        let mut expected = original;
        mv_plugin_command_mut(filename, &mut expected)["parameters"][1] =
            serde_json::json!(translation);
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(written, expected, "only the text parameter may change");
        let again = plugin.extract(&file).unwrap();
        let row = again.iter().find(|e| e.id == id).unwrap();
        assert_eq!(row.source, translation);
        assert_eq!(row.tags, entries.iter().find(|e| e.id == id).unwrap().tags);
    }

    #[test]
    fn test_mv_actor_text_nickname_map_roundtrip() {
        assert_mv_actor_text_roundtrip("Map001.json", 324, "The Wanderer", "El viajero");
    }

    #[test]
    fn test_mv_actor_text_nickname_common_event_roundtrip() {
        assert_mv_actor_text_roundtrip("CommonEvents.json", 324, "The Wanderer", "El viajero");
    }

    #[test]
    fn test_mv_actor_text_nickname_troop_roundtrip() {
        assert_mv_actor_text_roundtrip("Troops.json", 324, "The Wanderer", "El viajero");
    }

    #[test]
    fn test_mv_actor_text_profile_map_roundtrip() {
        assert_mv_actor_text_roundtrip(
            "Map001.json",
            325,
            "A former knight.\nNow a wanderer.",
            "Fue caballero.\nHoy, viajero.",
        );
    }

    #[test]
    fn test_mv_actor_text_profile_common_event_roundtrip() {
        assert_mv_actor_text_roundtrip(
            "CommonEvents.json",
            325,
            "A former knight.\nNow a wanderer.",
            "Fue caballero.\nHoy, viajero.",
        );
    }

    #[test]
    fn test_mv_actor_text_profile_troop_roundtrip() {
        assert_mv_actor_text_roundtrip(
            "Troops.json",
            325,
            "A former knight.\nNow a wanderer.",
            "Fue caballero.\nHoy, viajero.",
        );
    }

    #[test]
    fn test_mv_actor_text_writers_only_change_text_parameter() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for code in [320, 324, 325] {
                let (mut json, id) = mv_plugin_fixture(filename, "D_TEXT Placeholder");
                let command = mv_plugin_command_mut(filename, &mut json);
                command["code"] = serde_json::json!(code);
                command["parameters"] = serde_json::json!([
                    7, "Original", {"untouched": [1, false, "asset"]}, null, 42
                ]);
                let mut expected = json.clone();
                mv_plugin_command_mut(filename, &mut expected)["parameters"][1] =
                    serde_json::json!("Translated\nprofile");
                RpgMakerMvPlugin::apply_translation(
                    &mut json,
                    filename,
                    &id,
                    "Translated\nprofile",
                );
                assert_eq!(json, expected, "{filename}, code {code}");
            }
        }
    }

    #[test]
    fn test_mv_actor_text_profiles_follow_the_width_rules() {
        let source = "A former knight.\nNow a wanderer.";
        let translation = "Un antiguo caballero que ahora recorre todos los caminos del mundo.";
        let mut written_profiles = Vec::new();
        for filename in [
            "Actors.json",
            "Map001.json",
            "CommonEvents.json",
            "Troops.json",
        ] {
            let game = tempfile::tempdir().unwrap();
            let file = game.path().join(filename);
            let (mut original, id) = if filename == "Actors.json" {
                (
                    serde_json::json!([null, {"profile": source}]),
                    "Actors.json#1#profile".into(),
                )
            } else {
                let (mut json, id) = mv_plugin_fixture(filename, "D_TEXT Placeholder");
                let command = mv_plugin_command_mut(filename, &mut json);
                command["code"] = serde_json::json!(325);
                command["parameters"] = serde_json::json!([1, source]);
                (json, id)
            };
            fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
            let plugin = RpgMakerMvPlugin::new();
            let mut entries = plugin.extract(&file).unwrap();
            entries
                .iter_mut()
                .find(|e| e.id == id)
                .expect("profile row")
                .translation = Some(translation.into());
            assert_eq!(plugin.inject(&file, &entries).unwrap().strings_written, 1);
            let written: serde_json::Value =
                serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            let again = plugin.extract(&file).unwrap();
            let profile = &again.iter().find(|e| e.id == id).unwrap().source;
            assert_eq!(profile.lines().count(), 2);
            assert!(profile.lines().all(|line| visible_len(line) <= 40));
            assert_eq!(
                profile.split_whitespace().collect::<Vec<_>>(),
                translation.split_whitespace().collect::<Vec<_>>()
            );
            if filename == "Actors.json" {
                original[1]["profile"] = serde_json::json!(profile);
            } else {
                mv_plugin_command_mut(filename, &mut original)["parameters"][1] =
                    serde_json::json!(profile);
            }
            assert_eq!(written, original);
            written_profiles.push(profile.clone());
        }
        assert!(written_profiles.windows(2).all(|pair| pair[0] == pair[1]));
    }

    #[test]
    fn test_mv_actor_text_existing_ids_are_stable() {
        let plugin = RpgMakerMvPlugin::new();
        let rows = |entries: Vec<StringEntry>| -> HashMap<String, String> {
            entries
                .into_iter()
                .map(|entry| (entry.id, entry.source))
                .collect()
        };
        let game = temp_game_dir();
        let file = game.path().join("data/Actors.json");
        let with_nicknames: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let mut without_nicknames = with_nicknames.clone();
        for actor in without_nicknames.as_array_mut().unwrap().iter_mut().skip(1) {
            actor.as_object_mut().unwrap().remove("nickname");
        }
        fs::write(&file, serde_json::to_vec(&without_nicknames).unwrap()).unwrap();
        let before = rows(plugin.extract(&file).unwrap());
        let expected = HashMap::from([
            ("Actors.json#1#name".into(), "Hero".into()),
            ("Actors.json#1#description".into(), "The protagonist".into()),
            ("Actors.json#1#profile".into(), "A brave hero.".into()),
            ("Actors.json#2#name".into(), "Mage".into()),
            ("Actors.json#2#description".into(), "A powerful mage".into()),
        ]);
        assert_eq!(before, expected);
        fs::write(&file, serde_json::to_vec(&with_nicknames).unwrap()).unwrap();
        let mut after = rows(plugin.extract(&file).unwrap());
        after.retain(|id, _| !id.ends_with("#nickname"));
        assert_eq!(after, before);

        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            let (mut json, id) = mv_plugin_fixture(filename, "D_TEXT Placeholder");
            let prefix = id.strip_suffix("#cmd_0").unwrap();
            *speaker_list_mut(filename, &mut json) = serde_json::json!([
                {"code": 101, "parameters": ["", 0, 0, 2, "Alice"]},
                {"code": 401, "parameters": ["Hello!"]},
                {"code": 324, "parameters": [1, ""]},
                {"code": 320, "parameters": [1, "Hero"]},
                {"code": 325, "parameters": [1, ""]},
                {"code": 102, "parameters": [["Leave"], 0, 0, 2, 0]},
                {"code": 401, "parameters": ["Goodbye!"]}
            ]);
            let file = game.path().join("data").join(filename);
            fs::write(&file, serde_json::to_vec(&json).unwrap()).unwrap();
            let before = rows(plugin.extract(&file).unwrap());
            let expected = HashMap::from([
                (format!("{prefix}#cmd_0#speaker"), "Alice".into()),
                (format!("{prefix}#cmd_1#msg"), "Hello!".into()),
                (format!("{prefix}#cmd_3"), "Hero".into()),
                (format!("{prefix}#cmd_5#choice_0"), "Leave".into()),
                (format!("{prefix}#cmd_6#msg"), "Goodbye!".into()),
            ]);
            let mut baseline = expected.clone();
            // The plugin fixture also has a map display name or troop name.
            match filename {
                "Map001.json" => {
                    baseline.insert("Map001.json#displayName".into(), "Room".into());
                }
                "Troops.json" => {
                    baseline.insert("Troops.json#1#name".into(), "Troop".into());
                }
                _ => {}
            }
            assert_eq!(before, baseline);
            let list = speaker_list_mut(filename, &mut json);
            list[2]["parameters"][1] = serde_json::json!("The Wanderer");
            list[4]["parameters"][1] = serde_json::json!("A former knight.\nNow a wanderer.");
            fs::write(&file, serde_json::to_vec(&json).unwrap()).unwrap();
            let mut after = rows(plugin.extract(&file).unwrap());
            after.remove(&format!("{prefix}#cmd_2"));
            after.remove(&format!("{prefix}#cmd_4"));
            assert_eq!(after, before, "{filename}");
        }
    }

    #[test]
    fn test_mv_actor_text_skips_empty_or_missing_text() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for code in [320, 324, 325] {
                for params in [
                    serde_json::json!([1, " \n\t"]),
                    serde_json::json!([1]),
                    serde_json::json!([1, null]),
                    serde_json::json!([1, 42]),
                ] {
                    let (mut json, id) = mv_plugin_fixture(filename, "D_TEXT Placeholder");
                    let command = mv_plugin_command_mut(filename, &mut json);
                    command["code"] = serde_json::json!(code);
                    command["parameters"] = params;
                    let entries =
                        RpgMakerMvPlugin::extract_file_json(Path::new(filename), &json).unwrap();
                    assert!(
                        entries.iter().all(|e| e.id != id),
                        "{filename}, code {code}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_mv_d_text_map_roundtrip() {
        assert_mv_plugin_roundtrip(
            "Map001.json",
            "D_TEXT テスト 32",
            "テスト",
            "Prueba",
            "D_TEXT Prueba 32",
            &["plugin_cmd", "d_text"],
        );
    }

    #[test]
    fn test_mv_d_text_common_event_roundtrip() {
        assert_mv_plugin_roundtrip(
            "CommonEvents.json",
            "D_TEXT テスト 32",
            "テスト",
            "Prueba",
            "D_TEXT Prueba 32",
            &["plugin_cmd", "d_text"],
        );
    }

    #[test]
    fn test_mv_d_text_troop_roundtrip() {
        assert_mv_plugin_roundtrip(
            "Troops.json",
            "D_TEXT テスト 32",
            "テスト",
            "Prueba",
            "D_TEXT Prueba 32",
            &["plugin_cmd", "d_text"],
        );
    }

    #[test]
    fn test_mv_d_text_without_size_roundtrip() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            assert_mv_plugin_roundtrip(
                filename,
                "D_TEXT Hello",
                "Hello",
                "Hola",
                "D_TEXT Hola",
                &["plugin_cmd", "d_text"],
            );
        }
    }

    /// DTextPicture takes a last word that is a number, or a variable that holds
    /// one, as the font size. Only an ordinary space separates words.
    #[test]
    fn test_mv_d_text_without_size_keeps_a_final_number_in_the_text() {
        for (translation, text) in [
            ("Capítulo 2", "Capítulo\u{a0}2"),
            ("Quedan \\V[1]", "Quedan\u{a0}\\V[1]"),
            ("Sala 2 ", "Sala\u{a0}2"),
            ("2", "2"),
            ("Sala 2 norte", "Sala 2 norte"),
        ] {
            let (mut json, id) = mv_plugin_fixture("Map001.json", "D_TEXT Chapter two");
            RpgMakerMvPlugin::apply_translation(&mut json, "Map001.json", &id, translation);
            let command = &mv_plugin_command_mut("Map001.json", &mut json)["parameters"][0];
            assert_eq!(*command, serde_json::json!(format!("D_TEXT {text}")));
            let (body, size) = parse_d_text_command(command.as_str().unwrap()).unwrap();
            assert_eq!((body, size), (text, None));
        }
    }

    /// A size can also be a variable, or follow a wide space (`Number` ignores
    /// it). The row holds both as text, and the translation repeats them.
    #[test]
    fn test_mv_d_text_size_that_the_row_holds_stays_a_size() {
        for size in ["\\V[2]", "\u{3000}32"] {
            let command = format!("D_TEXT テスト {size}");
            assert_eq!(parse_d_text_command(&command).unwrap().1, None);
            for (translation, expected) in [
                (format!("Prueba {size}"), format!("D_TEXT Prueba {size}")),
                (format!("Sala 2 {size}"), format!("D_TEXT Sala 2 {size}")),
                (
                    format!("Prueba {}", size.trim()),
                    format!("D_TEXT Prueba {}", size.trim()),
                ),
                ("Sala 2".into(), "D_TEXT Sala\u{a0}2".to_string()),
            ] {
                let (mut json, id) = mv_plugin_fixture("Map001.json", &command);
                RpgMakerMvPlugin::apply_translation(&mut json, "Map001.json", &id, &translation);
                let command = &mv_plugin_command_mut("Map001.json", &mut json)["parameters"][0];
                assert_eq!(*command, serde_json::json!(expected));
            }
        }
    }

    #[test]
    fn test_mv_d_text_multiline_numeric_translation_keeps_size_last() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for size in ["32", "0032", "+32", "-32"] {
                for translation in ["Prueba\nsegunda 99", "\nPrueba 99\n"] {
                    assert_mv_plugin_roundtrip(
                        filename,
                        &format!("D_TEXT テスト {size}"),
                        "テスト",
                        translation,
                        &format!("D_TEXT {translation} {size}"),
                        &["plugin_cmd", "d_text"],
                    );
                }
            }
        }
    }

    #[test]
    fn test_mv_plugin_display_body_preserves_numeric_text() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for dispatcher in ["SHOW_TEXT", "T_TEXT", "GN_TEXT"] {
                assert_mv_plugin_roundtrip(
                    filename,
                    &format!("{dispatcher} テスト 32"),
                    "テスト 32",
                    "Prueba 32",
                    &format!("{dispatcher} Prueba 32"),
                    &["plugin_cmd"],
                );
            }
        }
    }

    fn assert_mv_display_dispatcher_roundtrips(filename: &str) {
        for dispatcher in ["SHOW_TEXT", "T_TEXT", "GN_TEXT"] {
            for separator in [" ", "  ", "\t", " \t ", "\u{3000}"] {
                assert_mv_plugin_roundtrip(
                    filename,
                    &format!("{dispatcher}{separator}Hello traveler"),
                    "Hello traveler",
                    "Hola viajero",
                    &format!("{dispatcher}{separator}Hola viajero"),
                    &["plugin_cmd"],
                );
            }
        }
    }

    #[test]
    fn test_mv_display_dispatchers_map_roundtrip() {
        assert_mv_display_dispatcher_roundtrips("Map001.json");
    }

    #[test]
    fn test_mv_display_dispatchers_common_event_roundtrip() {
        assert_mv_display_dispatcher_roundtrips("CommonEvents.json");
    }

    #[test]
    fn test_mv_display_dispatchers_troop_roundtrip() {
        assert_mv_display_dispatcher_roundtrips("Troops.json");
    }

    #[test]
    fn test_mv_display_dispatchers_writers_keep_prefix() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for dispatcher in ["SHOW_TEXT", "T_TEXT", "GN_TEXT"] {
                for prefix in [format!("{dispatcher} "), format!("  {dispatcher} \t ")] {
                    let (mut json, id) =
                        mv_plugin_fixture(filename, &format!("{prefix}Hello traveler"));
                    let mut expected = json.clone();
                    mv_plugin_command_mut(filename, &mut expected)["parameters"][0] =
                        serde_json::json!(format!("{prefix}Hola viajero"));
                    RpgMakerMvPlugin::apply_translation(&mut json, filename, &id, "Hola viajero");
                    assert_eq!(json, expected, "{filename}: {prefix:?}");
                }
            }
        }
    }

    #[test]
    fn test_mv_display_dispatchers_legacy_translation_roundtrip() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for dispatcher in ["SHOW_TEXT", "T_TEXT", "GN_TEXT"] {
                for separator in [" ", " \t "] {
                    for legacy_separator in [" ", "\t", " \t "] {
                        let game = tempfile::tempdir().unwrap();
                        let file = game.path().join(filename);
                        let (original, id) = mv_plugin_fixture(
                            filename,
                            &format!("{dispatcher}{separator}Hello traveler"),
                        );
                        fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
                        let plugin = RpgMakerMvPlugin::new();
                        // A project merge refreshes the source but retains this old translation.
                        let mut entries: Vec<_> = plugin
                            .extract(&file)
                            .unwrap()
                            .into_iter()
                            .filter(|e| e.id == id)
                            .collect();
                        let row = entries.iter_mut().find(|e| e.id == id).unwrap();
                        row.translation =
                            Some(format!("{dispatcher}{legacy_separator}Hola viajero"));
                        let report = plugin.inject(&file, &entries).unwrap();
                        assert_eq!(report.strings_written, 1);
                        assert_eq!(report.strings_skipped, 0);
                        let written: serde_json::Value =
                            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                        let mut expected = original;
                        mv_plugin_command_mut(filename, &mut expected)["parameters"][0] =
                            serde_json::json!(format!("{dispatcher}{separator}Hola viajero"));
                        assert_eq!(written, expected);
                        let again = plugin.extract(&file).unwrap();
                        assert_eq!(
                            again.iter().find(|e| e.id == id).unwrap().source,
                            "Hola viajero"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_mv_display_dispatchers_unrefreshed_legacy_source_is_skipped() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for dispatcher in ["SHOW_TEXT", "T_TEXT", "GN_TEXT"] {
                let game = tempfile::tempdir().unwrap();
                let file = game.path().join(filename);
                let command = format!("{dispatcher} Hello traveler");
                let (original, id) = mv_plugin_fixture(filename, &command);
                let bytes = serde_json::to_vec(&original).unwrap();
                fs::write(&file, &bytes).unwrap();
                let mut legacy = StringEntry::new(&id, &command, file.clone());
                legacy.tags = vec!["plugin_cmd".into()];
                legacy.translation = Some(format!("{dispatcher} Hola viajero"));
                let report = RpgMakerMvPlugin::new().inject(&file, &[legacy]).unwrap();
                assert_eq!(report.strings_written, 0);
                assert_eq!(report.skip_reasons.get("source_changed"), Some(&1));
                assert_eq!(fs::read(&file).unwrap(), bytes);
            }
        }
    }

    #[test]
    fn test_mv_display_dispatchers_only_strip_own_legacy_token() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for dispatcher in ["SHOW_TEXT", "T_TEXT", "GN_TEXT"] {
                let other = if dispatcher == "SHOW_TEXT" {
                    "T_TEXT"
                } else {
                    "SHOW_TEXT"
                };
                for translation in [
                    dispatcher.to_string(),
                    format!("{dispatcher}_EXTRA Hola viajero"),
                    format!("{other} Hola viajero"),
                    format!("{} Hola viajero", dispatcher.to_ascii_lowercase()),
                    "D_TEXT Hola viajero".to_string(),
                ] {
                    let (mut json, id) =
                        mv_plugin_fixture(filename, &format!("{dispatcher}\tHello traveler"));
                    let mut expected = json.clone();
                    mv_plugin_command_mut(filename, &mut expected)["parameters"][0] =
                        serde_json::json!(format!("{dispatcher}\t{translation}"));
                    RpgMakerMvPlugin::apply_translation(&mut json, filename, &id, &translation);
                    assert_eq!(json, expected, "{filename}: {translation:?}");
                }
            }
        }
    }

    #[test]
    fn test_mv_display_dispatchers_unknown_commands_are_excluded() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for dispatcher in [
                "SHOW_TEXT_SETTINGS",
                "D_TEXT_OTHER",
                "PLAY_SOUND",
                "show_text",
            ] {
                let game = tempfile::tempdir().unwrap();
                let file = game.path().join(filename);
                let (original, id) =
                    mv_plugin_fixture(filename, &format!("{dispatcher} Hello traveler"));
                let bytes = serde_json::to_vec(&original).unwrap();
                fs::write(&file, &bytes).unwrap();
                let plugin = RpgMakerMvPlugin::new();
                let entries = plugin.extract(&file).unwrap();
                assert!(
                    !entries.iter().any(|e| e.id == id),
                    "{filename}: {dispatcher}"
                );
                assert_eq!(plugin.inject(&file, &entries).unwrap().files_modified, 0);
                assert_eq!(fs::read(&file).unwrap(), bytes);
            }
        }
    }

    #[test]
    fn test_cycle104_mz_latin_display_roundtrip() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            let game = tempfile::tempdir().unwrap();
            let file = game.path().join(filename);
            let (mut original, id) = mv_plugin_fixture(filename, "unused");
            let choices = serde_json::json!([
                {"label": "Open the door.", "value": "door_id", "switch": "12"},
                serde_json::json!({"label": "Wait here.", "value": "wait_id"}).to_string(),
                {"label": "\\V[1]", "value": "dynamic"}
            ]);
            let command = mv_plugin_command_mut(filename, &mut original);
            command["code"] = serde_json::json!(357);
            command["parameters"] = serde_json::json!([
                "QuestPlugin", "showQuest", "Editor description", {
                    "description": "Meet Jade at the market at night.",
                    "text": "\\C[2]Go to the market.",
                    "choices": choices.to_string(),
                    "filename": "title.png", "eval": "show_text", "id": "quest_1"
                }
            ]);
            fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
            let plugin = RpgMakerMvPlugin::new();
            let mut entries: Vec<_> = plugin
                .extract(&file)
                .unwrap()
                .into_iter()
                .filter(|e| e.tags.iter().any(|t| t == "plugin_cmd"))
                .collect();
            assert_eq!(entries.len(), 4, "{filename}");
            let translations = [
                ("text", "\\C[2]Ve al mercado."),
                (
                    "description",
                    "Encuentra a Jade en el mercado por la noche.",
                ),
                ("choices#0#label", "Abre la puerta."),
                ("choices#1#label", "Espera aquí."),
            ];
            for (key, translation) in translations {
                let row = entries
                    .iter_mut()
                    .find(|e| e.id == format!("{id}#arg_{key}"))
                    .expect("allow-listed English argument");
                row.translation = Some(translation.into());
            }
            let report = plugin.inject(&file, &entries).unwrap();
            assert_eq!(report.strings_written, 4);
            assert_eq!(report.strings_skipped, 0);
            assert!(report.skip_reasons.is_empty());
            let mut expected = original;
            let args = &mut mv_plugin_command_mut(filename, &mut expected)["parameters"][3];
            args["text"] = serde_json::json!(translations[0].1);
            args["description"] = serde_json::json!(translations[1].1);
            let mut expected_choices = choices;
            expected_choices[0]["label"] = serde_json::json!(translations[2].1);
            let mut encoded: serde_json::Value =
                serde_json::from_str(expected_choices[1].as_str().unwrap()).unwrap();
            encoded["label"] = serde_json::json!(translations[3].1);
            expected_choices[1] = serde_json::json!(encoded.to_string());
            args["choices"] = serde_json::json!(expected_choices.to_string());
            let written: serde_json::Value =
                serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            assert_eq!(written, expected, "all other fields must be unchanged");
            let again = plugin.extract(&file).unwrap();
            for row in entries {
                assert_eq!(
                    again.iter().find(|e| e.id == row.id).unwrap().source,
                    row.translation.unwrap()
                );
            }
        }
    }

    #[test]
    fn mv_pop_up_and_destination_commands_roundtrip() {
        for (prefix, english, spanish) in [
            (
                "GabText ",
                "- Party healed for \\V[2] HP!",
                "- ¡El grupo cura \\V[2] PV!",
            ),
            ("DW_SET_DESTINATION ", "Go home", "Ve a casa"),
            (
                "DW_アイコン付き目標設定 89 ",
                "山へ\\n行こう",
                "Ve al\\nmonte",
            ),
            ("DW_SET_DESTINATION_WITH_ICON 89 ", "2 mushrooms", "2 setas"),
            (
                "SlidingText_unit move ",
                "She waits\nfor him.",
                "Ella lo\nespera aquí.",
            ),
        ] {
            for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
                assert_mv_plugin_roundtrip(
                    filename,
                    &format!("{prefix}{english}"),
                    english,
                    spanish,
                    &format!("{prefix}{spanish}"),
                    &["plugin_cmd"],
                );
            }
        }
        for command in [
            "GabFaceName Yoshiko_Faces",
            "SlidingText_unit Init",
            "SlidingText_unit moveTo Hello",
            "DW_SET_DESTINATION_WITH_ICON home sweet home",
            "DW_SET_DESTINATION_WITH_ICON 89",
        ] {
            assert_eq!(extract_plugin_command_text(command), None, "{command:?}");
        }
    }

    #[test]
    fn the_help_text_in_a_note_roundtrip() {
        let game = tempfile::tempdir().unwrap();
        let file = game.path().join("States.json");
        let note = |text: &str| {
            format!("<Icon: 4>\n<Help Description>\n{text}\n</Help Description>\n<Turns: 3>")
        };
        let states = |first: &str| {
            serde_json::json!([
                null,
                {"id": 1, "name": "Poison", "note": note(first)},
                {"id": 2, "name": "Rage", "note": "<Help Description>\n</Help Description>"},
                {"id": 3, "name": "Calm", "note": "<Help Description>\nNo end"},
                {"id": 4, "name": "Fear", "note": "<help description>Shaking</help description>"}
            ])
        };
        let english = states("Lose \\c[6]HP\\c[0].\nEach turn.");
        fs::write(&file, english.to_string()).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&file).unwrap();
        entries.retain(|entry| entry.id.contains("note"));
        let found: Vec<_> = entries.iter().map(|e| (&*e.id, &*e.source)).collect();
        assert_eq!(
            found,
            [
                (
                    "States.json#1#note_help",
                    "Lose \\c[6]HP\\c[0].\nEach turn."
                ),
                ("States.json#4#note_help", "Shaking"),
            ]
        );
        assert_eq!(entries[0].tags, ["description"]);
        let spanish = "Pierde \\c[6]PV\\c[0].\nCada turno.";
        entries[0].translation = Some(spanish.into());
        assert_eq!(plugin.inject(&file, &entries).unwrap().strings_written, 1);
        let written = fs::read(&file).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(written, states(spanish));
    }

    #[test]
    fn mz_pop_up_help_and_quest_texts_roundtrip() {
        let encoded = |text: &str| serde_json::json!(text).to_string();
        let help = |first: &str, second: &str| {
            serde_json::json!([
                serde_json::json!({"text": first, "switch": "4"}).to_string(),
                serde_json::json!({"text": second}).to_string(),
                serde_json::json!({"text": ""}).to_string()
            ])
            .to_string()
        };
        // The plugin parses a `note` value, so its quotes and line breaks are escaped.
        let args = |spanish: bool| {
            let say = |english: &'static str, other: &'static str| {
                if spanish {
                    other
                } else {
                    english
                }
            };
            serde_json::json!({
                "Text:json": encoded(say("A \"new\" scene.\nLook!", "Una escena \"nueva\".\n¡Mira!")),
                "text:json": encoded(say("Catch the bug.", "Atrapa el \"bicho\".")),
                "text": say("\"\\n[1], stop!\"", "\"\\n[1], ¡para!\""),
                "MessageText:json": encoded(say("You got it", "Lo tienes")),
                "DetailNote": encoded(say("Talk to her.", "Habla con ella.")),
                "Text:str": say("Chapter 3", "Capítulo 3"),
                "messageText": say("Which one?", "¿Cuál?"),
                "newDescription": say("Bring wood.", "Trae madera."),
                "helpText": help(say("It is red.", "Es \"rojo\"."), say("It is blue.", "Es azul.")),
                "Override:struct": "{\"Text:str\":\"no\"}", "Keys:arraystr": "[\"Main Quest\"]"
            })
        };
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            let game = tempfile::tempdir().unwrap();
            let file = game.path().join(filename);
            let (mut original, _) = mv_plugin_fixture(filename, "unused");
            let command = mv_plugin_command_mut(filename, &mut original);
            command["code"] = serde_json::json!(357);
            command["parameters"] = serde_json::json!(["Gab", "show", "", args(false)]);
            fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
            let plugin = RpgMakerMvPlugin::new();
            let mut entries = plugin.extract(&file).unwrap();
            entries.retain(|e| e.tags.iter().any(|t| t == "plugin_cmd"));
            assert_eq!(entries.len(), 10, "{filename}");
            for (english, spanish) in [
                ("A \"new\" scene.\nLook!", "Una escena \"nueva\".\n¡Mira!"),
                ("Catch the bug.", "Atrapa el \"bicho\"."),
                ("\"\\n[1], stop!\"", "\"\\n[1], ¡para!\""),
                ("You got it", "Lo tienes"),
                ("Talk to her.", "Habla con ella."),
                ("Chapter 3", "Capítulo 3"),
                ("Which one?", "¿Cuál?"),
                ("Bring wood.", "Trae madera."),
                ("It is red.", "Es \"rojo\"."),
                ("It is blue.", "Es azul."),
            ] {
                let row = entries.iter_mut().find(|e| e.source == english);
                row.expect(english).translation = Some(spanish.into());
            }
            assert_eq!(plugin.inject(&file, &entries).unwrap().strings_written, 10);
            let mut written: serde_json::Value =
                serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            let written = &mut mv_plugin_command_mut(filename, &mut written)["parameters"][3];
            // The items of a list are JSON inside JSON: compare them as values.
            let mut expected = args(true);
            for value in [&mut *written, &mut expected] {
                let list = value["helpText"].take();
                let list: Vec<String> = serde_json::from_str(list.as_str().unwrap()).unwrap();
                let list: Vec<serde_json::Value> = list
                    .iter()
                    .map(|item| serde_json::from_str(item).unwrap())
                    .collect();
                value["helpText"] = list.into();
            }
            assert_eq!(*written, expected, "{filename}");
        }
    }

    #[test]
    fn test_cycle104_mv_latin_display_roundtrip() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for dispatcher in ["SHOW_TEXT", "T_TEXT", "GN_TEXT"] {
                let command = format!("{dispatcher} Meet Jade at the market.");
                let translation = "Encuentra a Jade en el mercado.";
                assert_mv_plugin_roundtrip(
                    filename,
                    &command,
                    "Meet Jade at the market.",
                    translation,
                    &format!("{dispatcher} {translation}"),
                    &["plugin_cmd"],
                );
            }
        }
    }

    #[test]
    fn test_cycle104_plugin_display_rejects_technical_values() {
        for text in [
            "\\V[1]",
            "\\N[2]",
            "123",
            "#ff00ff",
            "true",
            "false",
            "null",
            "title.png",
            "Picture.PNG",
            "audio/theme.ogg",
            "Face.rpgmvp",
            "Font.woff2",
            "",
            "  ",
            "\\C[2]\\I[3]\\{\\}\\!",
            "\\tl{A0026}",
            "{{quest_title}}",
            "<b></b>",
            "switch[1]",
            "variable:2",
            "v[3]",
            "s[4]",
            "$gameVariables.value(1)",
            "$gameSwitches.value(2)",
            "quest_id",
            "\\C[2]true",
            "\\C[2]#ff00ff",
            "\\C[2]title.png",
        ] {
            let mut args = serde_json::Map::new();
            for &key in MZ_TRANSLATABLE_ARG_KEYS {
                if !MZ_LIST_ARGS.iter().any(|(list, _)| *list == key) {
                    args.insert(key.into(), serde_json::json!(text));
                }
            }
            args.insert(
                "choices".into(),
                serde_json::json!(serde_json::json!([
                    {"label": text, "value": "1"},
                    serde_json::json!({"label": text, "value": "2"}).to_string()
                ])
                .to_string()),
            );
            let params = serde_json::json!(["Plugin", "display", "Description", args]);
            assert!(
                extract_mz_plugin_command(params.as_array().unwrap()).is_empty(),
                "{text:?}"
            );
            for dispatcher in TEXT_DISPLAY_PLUGINS {
                let command = format!("{dispatcher} {text}");
                assert_eq!(extract_plugin_command_text(&command), None, "{command:?}");
            }
        }
        for command in [
            "SHOW_TEXT_SETTINGS Hello",
            "D_TEXT_OTHER Hello",
            "PLAY_SOUND Hello",
            "SHOW_PICTURE Hello",
            "CHANGE_SWITCH Hello",
            "SHOW_TEXT",
            "GN_TEXT",
        ] {
            assert_eq!(extract_plugin_command_text(command), None, "{command:?}");
        }
        let params = serde_json::json!(["Plugin", "display", "Visible editor text", {
            "asset": "Hello", "name": "Hello", "eval": "Hello", "value": "Hello"
        }]);
        assert!(extract_mz_plugin_command(params.as_array().unwrap()).is_empty());
    }

    #[test]
    fn test_cycle104_plugin_display_keeps_cjk_and_other_languages() {
        for text in [
            "テスト",
            "選択肢",
            "\\C[2]こんにちは",
            "你好",
            "안녕하세요",
            "Привет",
            "Hola",
            "8m",
        ] {
            let params = serde_json::json!(["Plugin", "display", "Description", {
                "text": text, "description": text,
                "choices": serde_json::json!([
                    {"label": text}, serde_json::json!({"label": text}).to_string()
                ]).to_string()
            }]);
            assert_eq!(
                extract_mz_plugin_command(params.as_array().unwrap()),
                vec![
                    ("text".into(), text.into()),
                    ("description".into(), text.into()),
                    ("choices#0#label".into(), text.into()),
                    ("choices#1#label".into(), text.into()),
                ]
            );
            for dispatcher in ["SHOW_TEXT", "T_TEXT", "GN_TEXT"] {
                let command = format!("{dispatcher} {text}");
                assert_eq!(extract_plugin_command_text(&command), Some(text.into()));
            }
            assert_eq!(
                extract_plugin_command_text(&format!("D_TEXT {text} 32")),
                Some(text.into())
            );
        }
    }

    #[test]
    fn test_cycle104_mz_changed_source_is_skipped() {
        let game = tempfile::tempdir().unwrap();
        let file = game.path().join("Map001.json");
        let (mut original, _) = mv_plugin_fixture("Map001.json", "unused");
        let command = mv_plugin_command_mut("Map001.json", &mut original);
        command["code"] = serde_json::json!(357);
        command["parameters"] = serde_json::json!(["Plugin", "display", "", {"text": "Hello"}]);
        fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries: Vec<_> = plugin
            .extract(&file)
            .unwrap()
            .into_iter()
            .filter(|e| e.tags.iter().any(|t| t == "plugin_cmd"))
            .collect();
        assert_eq!(entries.len(), 1);
        entries[0].translation = Some("Hola".into());
        mv_plugin_command_mut("Map001.json", &mut original)["parameters"][3]["text"] =
            serde_json::json!("Goodbye");
        let bytes = serde_json::to_vec(&original).unwrap();
        fs::write(&file, &bytes).unwrap();
        let report = plugin.inject(&file, &entries).unwrap();
        assert_eq!(report.strings_written, 0);
        assert_eq!(report.skip_reasons.get("source_changed"), Some(&1));
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }

    #[test]
    fn test_mv_d_text_malformed_or_stale_command_is_untouched() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for command in ["D_TEXT", "D_TEXT ", "D_TEXT\tテスト 32"] {
                let game = tempfile::tempdir().unwrap();
                let file = game.path().join(filename);
                let (original, id) = mv_plugin_fixture(filename, command);
                let bytes = serde_json::to_vec(&original).unwrap();
                fs::write(&file, &bytes).unwrap();
                let plugin = RpgMakerMvPlugin::new();
                let mut entries = plugin.extract(&file).unwrap();
                assert!(!entries.iter().any(|e| e.id == id), "{command:?}");
                // A row extracted before the command changed must also be skipped.
                let mut stale = StringEntry::new(&id, "テスト", file.clone());
                stale.tags = vec!["plugin_cmd".into(), "d_text".into()];
                stale.translation = Some("Prueba".into());
                entries.push(stale);
                assert_eq!(plugin.inject(&file, &entries).unwrap().files_modified, 0);
                assert_eq!(fs::read(&file).unwrap(), bytes);
                let mut direct = original.clone();
                RpgMakerMvPlugin::apply_translation(&mut direct, filename, &id, "Prueba");
                assert_eq!(direct, original);
            }
        }
    }

    #[test]
    fn test_mv_d_text_writers_rebuild_only_the_body() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            let (mut json, id) = mv_plugin_fixture(filename, "D_TEXT テスト 32");
            let mut expected = json.clone();
            mv_plugin_command_mut(filename, &mut expected)["parameters"][0] =
                serde_json::json!("D_TEXT Prueba\n99 32");
            RpgMakerMvPlugin::apply_translation(&mut json, filename, &id, "Prueba\n99");
            assert_eq!(json, expected);
        }
    }

    #[test]
    fn test_mv_d_text_changed_dispatcher_with_matching_source_is_untouched() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            let game = tempfile::tempdir().unwrap();
            let file = game.path().join(filename);
            let (original, id) = mv_plugin_fixture(filename, "D_TEXT SHOW_TEXT テスト 32 48");
            fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
            let plugin = RpgMakerMvPlugin::new();
            let mut entries = plugin.extract(&file).unwrap();
            let row = entries.iter_mut().find(|e| e.id == id).unwrap();
            assert_eq!(row.source, "SHOW_TEXT テスト 32");
            row.translation = Some("Prueba".into());
            let (changed, _) = mv_plugin_fixture(filename, "SHOW_TEXT テスト 32");
            let bytes = serde_json::to_vec(&changed).unwrap();
            fs::write(&file, &bytes).unwrap();
            assert_eq!(plugin.inject(&file, &entries).unwrap().files_modified, 0);
            assert_eq!(fs::read(&file).unwrap(), bytes);
        }
    }

    fn speaker_fixture(filename: &str, params: serde_json::Value) -> serde_json::Value {
        let list = serde_json::json!([
            {"code": 101, "indent": 0, "parameters": params},
            {"code": 401, "indent": 0, "parameters": ["Hello!"]},
            {"code": 0, "indent": 0, "parameters": []}
        ]);
        match filename {
            "Map001.json" => serde_json::json!({
                "events": [null, {"pages": [{"list": list}]}]
            }),
            "CommonEvents.json" => serde_json::json!([null, {"list": list}]),
            "Troops.json" => serde_json::json!([null, {"pages": [{"list": list}]}]),
            _ => panic!("unexpected speaker fixture: {filename}"),
        }
    }

    fn speaker_list_mut<'a>(
        filename: &str,
        json: &'a mut serde_json::Value,
    ) -> &'a mut serde_json::Value {
        match filename {
            "Map001.json" => &mut json["events"][1]["pages"][0]["list"],
            "CommonEvents.json" => &mut json[1]["list"],
            "Troops.json" => &mut json[1]["pages"][0]["list"],
            _ => panic!("unexpected speaker fixture: {filename}"),
        }
    }

    fn speaker_id(filename: &str) -> String {
        let prefix = match filename {
            "Map001.json" => "0#event_1#page_0",
            "CommonEvents.json" => "1",
            "Troops.json" => "1#page_0",
            _ => panic!("unexpected speaker fixture: {filename}"),
        };
        format!("{filename}#{prefix}#cmd_0#speaker")
    }

    fn assert_mz_speaker_roundtrip(filename: &str) {
        let game = tempfile::tempdir().unwrap();
        let data = game.path().join("data");
        fs::create_dir(&data).unwrap();
        fs::write(
            data.join("System.json"),
            r#"{"gameTitle":"Test","terms":{}}"#,
        )
        .unwrap();
        let file = data.join(filename);
        let original = speaker_fixture(filename, serde_json::json!(["", 0, 0, 2, "Alice"]));
        let bytes = serde_json::to_vec(&original).unwrap();
        fs::write(&file, &bytes).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(game.path()).unwrap();
        let id = speaker_id(filename);
        let name = entries.iter().find(|e| e.id == id).expect("speaker row");
        assert_eq!(name.source, "Alice");
        assert_eq!(name.tags, ["actor_name", "speaker"]);
        let dialogue = entries.iter().find(|e| e.source == "Hello!").unwrap();
        assert_eq!(dialogue.context.as_deref(), Some("Alice"));

        // An absent translation must not even rewrite the file.
        let report = plugin.inject(game.path(), &entries).unwrap();
        assert_eq!(report.files_modified, 0);
        assert_eq!(fs::read(&file).unwrap(), bytes);
        entries.iter_mut().find(|e| e.id == id).unwrap().translation = Some("Alicia".into());
        let report = plugin.inject(game.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 1);
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let mut expected = original;
        speaker_list_mut(filename, &mut expected)[0]["parameters"][4] = serde_json::json!("Alicia");
        // Full document equality covers face, numbers, dialogue and command metadata.
        assert_eq!(written, expected);
        let again = plugin.extract(game.path()).unwrap();
        assert_eq!(again.iter().find(|e| e.id == id).unwrap().source, "Alicia");
        assert_eq!(
            again
                .iter()
                .find(|e| e.source == "Hello!")
                .unwrap()
                .context
                .as_deref(),
            Some("Alicia")
        );
    }

    #[test]
    fn test_mz_speaker_map_roundtrip() {
        assert_mz_speaker_roundtrip("Map001.json");
    }

    #[test]
    fn test_mz_speaker_common_event_roundtrip() {
        assert_mz_speaker_roundtrip("CommonEvents.json");
    }

    #[test]
    fn test_mz_speaker_troop_roundtrip() {
        assert_mz_speaker_roundtrip("Troops.json");
    }

    #[test]
    fn test_mz_speaker_writers_only_change_name_slot() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            let mut json =
                speaker_fixture(filename, serde_json::json!(["FaceAsset", 3, 1, 2, "Alice"]));
            let mut expected = json.clone();
            speaker_list_mut(filename, &mut expected)[0]["parameters"][4] =
                serde_json::json!("Alicia");
            RpgMakerMvPlugin::apply_translation(
                &mut json,
                filename,
                &speaker_id(filename),
                "Alicia",
            );
            assert_eq!(json, expected, "{filename}");
        }
    }

    #[test]
    fn test_mz_speaker_skips_control_only_and_mv_headers() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for params in [
                serde_json::json!(["FaceAsset", 3, 1, 2, "\\N[1]"]),
                serde_json::json!(["FaceAsset", 3, 1, 2, " \\N[1] \\V[2]\\C[3]\\G\\. "]),
                serde_json::json!(["FaceAsset", 3, 1, 2, "\\tl{A0026}"]),
                serde_json::json!([
                    "FaceAsset",
                    3,
                    1,
                    2,
                    "<Center>\\C[4]<b>\\{♦ \\N[1] ♦\\}</b></Center>"
                ]),
                serde_json::json!(["FaceAsset", 3, 1, 2, "{{actor_name}}"]),
                serde_json::json!(["FaceAsset", 3, 1, 2, ""]),
                serde_json::json!(["FaceAsset", 3, 1, 2]),
            ] {
                let game = tempfile::tempdir().unwrap();
                let file = game.path().join(filename);
                let mut json = speaker_fixture(filename, params.clone());
                let bytes = serde_json::to_vec(&json).unwrap();
                fs::write(&file, &bytes).unwrap();
                let plugin = RpgMakerMvPlugin::new();
                let entries = plugin.extract(&file).unwrap();
                assert!(entries.iter().all(|e| !e.id.ends_with("#speaker")));
                let context = params
                    .get(4)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty());
                assert_eq!(
                    entries
                        .iter()
                        .find(|e| e.source == "Hello!")
                        .unwrap()
                        .context
                        .as_deref(),
                    context
                );
                assert_eq!(plugin.inject(&file, &entries).unwrap().files_modified, 0);
                assert_eq!(fs::read(&file).unwrap(), bytes);
                // Even a direct speaker-slot write must leave these headers untouched.
                let before = json.clone();
                RpgMakerMvPlugin::apply_translation(
                    &mut json,
                    filename,
                    &speaker_id(filename),
                    "Alicia",
                );
                assert_eq!(json, before, "{filename}: {params}");
            }
            let mut json =
                speaker_fixture(filename, serde_json::json!(["FaceAsset", 3, 1, 2, "Alice"]));
            speaker_list_mut(filename, &mut json)[0]["code"] = serde_json::json!(401);
            let before = json.clone();
            RpgMakerMvPlugin::apply_translation(
                &mut json,
                filename,
                &speaker_id(filename),
                "Alicia",
            );
            assert_eq!(json, before);
        }
    }

    #[test]
    fn test_mz_speaker_keeps_literal_names_with_controls() {
        let list = serde_json::json!([
            {"code": 101, "parameters": ["", 0, 0, 2, "<b>\\C[2]Alice\\C[0]</b> \\N[1]\\tl{A0026}"]},
            {"code": 401, "parameters": ["Hello!"]},
            {"code": 101, "parameters": ["", 0, 0, 2]},
            {"code": 401, "parameters": ["Goodbye!"]}
        ]);
        let mut entries = Vec::new();
        RpgMakerMvPlugin::extract_event_commands(
            &mut entries,
            list.as_array().unwrap(),
            Path::new("Map001.json"),
            "test",
        );
        let name = entries.iter().find(|e| e.id.ends_with("#speaker")).unwrap();
        assert_eq!(name.source, "<b>\\C[2]Alice\\C[0]</b> \\N[1]\\tl{A0026}");
        assert_eq!(
            entries
                .iter()
                .find(|e| e.source == "Hello!")
                .unwrap()
                .context
                .as_deref(),
            Some(name.source.as_str())
        );
        assert_eq!(
            entries
                .iter()
                .find(|e| e.source == "Goodbye!")
                .unwrap()
                .context,
            None
        );
    }

    #[test]
    fn test_detect_mv_directory() {
        let dir = fixture_dir();
        let plugin = RpgMakerMvPlugin::new();
        assert!(plugin.detect(&dir));
    }

    #[test]
    fn test_detect_mv_file() {
        let file = fixture_dir().join("data").join("Actors.json");
        let plugin = RpgMakerMvPlugin::new();
        assert!(plugin.detect(&file));
    }

    #[test]
    fn test_detect_non_rpgmaker() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_notrpg_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RpgMakerMvPlugin::new();
        assert!(!plugin.detect(&dir));
    }

    #[test]
    fn test_encrypted_game_errors_clearly() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_enc_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        // Encryption-plugin wrapper, not a real System.json
        fs::write(
            data.join("System.json"),
            r#"{"uid":"abc","bid":"MV.1.6.2","data":"VQxPSlhP"}"#,
        )
        .unwrap();

        let plugin = RpgMakerMvPlugin::new();
        let err = plugin.extract(&dir).unwrap_err().to_string();
        assert!(err.contains("encrypted"), "got: {}", err);
        assert!(err.contains("decrypt"), "got: {}", err);
    }

    #[test]
    fn test_extract_actors_names() {
        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let hero = entries.iter().find(|e| e.id == "Actors.json#1#name");
        assert!(hero.is_some());
        assert_eq!(hero.unwrap().source, "Hero");
    }

    #[test]
    fn test_extract_actors_description() {
        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let desc = entries.iter().find(|e| e.id == "Actors.json#1#description");
        assert!(desc.is_some());
        assert_eq!(desc.unwrap().source, "The protagonist");
    }

    #[test]
    fn test_extract_system_game_title() {
        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let title = entries.iter().find(|e| e.id == "System.json#gameTitle");
        assert!(title.is_some());
        assert_eq!(title.unwrap().source, "My RPG Game");
    }

    #[test]
    fn test_extract_system_terms() {
        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let fight = entries
            .iter()
            .find(|e| e.id == "System.json#terms#commands#0");
        assert!(fight.is_some());
        assert_eq!(fight.unwrap().source, "Fight");

        let escape = entries
            .iter()
            .find(|e| e.id == "System.json#terms#commands#1");
        assert!(escape.is_some());
        assert_eq!(escape.unwrap().source, "Escape");
    }

    #[test]
    fn test_extract_map_dialogue_merges_message_block() {
        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        // Two consecutive 401 lines form one message block
        let hello = entries
            .iter()
            .find(|e| e.source == "Hello, traveler!\nWelcome to our town.");
        assert!(
            hello.is_some(),
            "block entry missing: {:?}",
            entries.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        let hello = hello.unwrap();
        assert!(hello.tags.contains(&"dialogue".to_string()));
        assert!(hello.id.ends_with("#msg"));
    }

    #[test]
    fn test_visible_len_ignores_control_codes() {
        assert_eq!(visible_len("Hello"), 5);
        assert_eq!(visible_len("\\C[6]Hello\\C[0]"), 5);
        assert_eq!(visible_len("\\N[1] says hi"), 8);
        assert_eq!(visible_len("wait\\."), 4);
        // YEP name tags render in their own box — zero visible width
        assert_eq!(visible_len("\\n<Demon Girl>Hello"), 5);
    }

    #[test]
    fn test_split_name_tag() {
        assert_eq!(
            split_name_tag("\\n<Demon Girl>Hola"),
            ("\\n<Demon Girl>", "Hola")
        );
        assert_eq!(split_name_tag("Hola"), ("", "Hola"));
        assert_eq!(split_name_tag("\\C[6]Hola"), ("", "\\C[6]Hola"));
    }

    #[test]
    fn test_inject_block_preserves_name_tag() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();

        for entry in &mut entries {
            if entry.id.ends_with("#msg") {
                entry.translation = Some(
                    "\\n<Chica Demonio>No es de extrañar que tus amigos te miren por encima del hombro todo el tiempo, de verdad."
                        .to_string(),
                );
            }
        }
        plugin.inject(&game_dir, &entries).unwrap();

        let content = fs::read_to_string(game_dir.join("data").join("Map001.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        let list = json["events"][1]["pages"][0]["list"].as_array().unwrap();
        let first_line = list[1]["parameters"][0].as_str().unwrap();
        // Tag intact at the start of the first line despite containing a space
        assert!(
            first_line.starts_with("\\n<Chica Demonio>"),
            "{}",
            first_line
        );
        // No other line contains a fragment of the tag
        let mut i = 2;
        while list[i]["code"].as_i64() == Some(401) {
            let l = list[i]["parameters"][0].as_str().unwrap();
            assert!(!l.contains('<') && !l.contains('>'), "{}", l);
            assert!(visible_len(l) <= 40, "{}", l);
            i += 1;
        }
    }

    /// A message is wrapped once: joining its lines again cannot tell which spaces it had.
    #[test]
    fn spaces_and_codes_of_chinese_messages_are_kept() {
        for text in [
            "你现在使用 Unity 做游戏吗？",
            "他走了……\\C[2]莉迪亚\\C[0]还在。",
        ] {
            let mut list = vec![
                serde_json::json!({"code": 401, "parameters": ["Goodbye,"]}),
                serde_json::json!({"code": 401, "parameters": ["Bob."]}),
            ];
            let id = "Map001.json#0#event_1#page_0#cmd_0#msg";
            let entry = StringEntry::new(id, "Goodbye,\nBob.", "Map001.json".into());
            let prepared = RpgMakerMvPlugin::prepared_translation(&entry, text).unwrap();
            RpgMakerMvPlugin::apply_message_block(&mut list, 0, &prepared);
            assert_eq!(list.len(), 1);
            assert_eq!(list[0]["parameters"][0], text);
        }
    }

    /// These languages have no spaces, and a character takes two columns.
    #[test]
    fn chinese_and_japanese_messages_fit_the_source_width() {
        let chinese =
            "你终于醒了，我还以为你会一直睡到明天早上呢。\n快起来吧，大家都在城门口等着我们出发！";
        let japanese = "やっと起きたね。「もう朝だよ」とお母さんが言っていたよ。\\C[2]リディア\\C[0]も広場で待っている。";
        let source = "You finally woke up, I thought you would sleep\nuntil tomorrow morning. Everybody waits.";
        for text in [chinese, japanese] {
            let mut list: Vec<serde_json::Value> = source
                .lines()
                .map(|line| serde_json::json!({"code": 401, "parameters": [line]}))
                .collect();
            list.push(serde_json::json!({"code": 0, "parameters": []}));
            RpgMakerMvPlugin::apply_message_block(&mut list, 0, text);
            let lines: Vec<&str> = list[..list.len() - 1]
                .iter()
                .map(|command| command["parameters"][0].as_str().unwrap())
                .collect();
            assert!(lines.len() > 1, "{lines:?}");
            for line in &lines {
                assert!(display_width(line) <= 46, "{line}");
                assert!(!line.starts_with(NOT_FIRST), "{line}");
                assert!(!line.ends_with('「'), "{line}");
            }
            assert_eq!(lines.concat(), text.replace('\n', ""));

            let rewrapped = rewrap_to_source_width(source, text);
            assert!(rewrapped.lines().all(|line| display_width(line) <= 46));
            assert_eq!(rewrapped.replace('\n', ""), text.replace('\n', ""));
        }
        // Lines that fit stay as they are.
        let short = "早上好。\n走吧！";
        assert_eq!(rewrap_to_source_width(source, short), short);
        // Korean has spaces, and Latin text is measured as before.
        let korean = "드디어 일어났구나 내일 아침까지 잘 줄 알았어";
        let wrapped = wrap_message(korean, 20);
        assert!(wrapped.iter().all(|line| display_width(line) <= 20));
        assert_eq!(wrapped.join(" "), korean);
        assert_eq!(wrap_message("uno ・ dos", 9), ["uno ・ dos"]);
        assert_eq!(one_line("Hola リディア\ny Karen"), "Hola リディア y Karen");
        assert_eq!(one_line("早上好。\n走吧"), "早上好。走吧");
    }

    #[test]
    fn test_wrap_message_respects_width() {
        let lines = wrap_message("uno dos tres cuatro cinco seis", 12);
        assert!(lines.iter().all(|l| visible_len(l) <= 12), "{:?}", lines);
        assert_eq!(lines.join(" "), "uno dos tres cuatro cinco seis");
    }

    fn assert_message_layout_roundtrip(
        filename: &str,
        code: i64,
        source: &[&str],
        translation: &str,
        expected_lines: &[&str],
    ) {
        let game = tempfile::tempdir().unwrap();
        let file = game.path().join(filename);
        let mut original = speaker_fixture(filename, serde_json::json!(["Face", 2, 1, 0]));
        let mut list = vec![serde_json::json!({
            "code": if code == 405 { 105 } else { 101 },
            "indent": 1,
            "parameters": if code == 405 { serde_json::json!([2, false]) }
                          else { serde_json::json!(["Face", 2, 1, 0]) }
        })];
        for line in source {
            list.push(serde_json::json!({"code": code, "indent": 1, "parameters": [line]}));
        }
        // Later commands and every header/line's metadata must survive splicing.
        list.push(serde_json::json!({"code": 250, "indent": 1, "parameters": ["Sound"]}));
        list.push(serde_json::json!({"code": 0, "indent": 0, "parameters": []}));
        *speaker_list_mut(filename, &mut original) = serde_json::json!(list);
        fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&file).unwrap();
        let row = entries.iter_mut().find(|e| e.id.ends_with("#msg")).unwrap();
        assert_eq!(row.source, source.join("\n"));
        let id = row.id.clone();
        row.translation = Some(translation.into());
        assert_eq!(plugin.inject(&file, &entries).unwrap().strings_written, 1);

        let written: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let template = list[1].clone();
        let commands = expected_lines.iter().map(|line| {
            let mut cmd = template.clone();
            cmd["parameters"][0] = serde_json::json!(line);
            cmd
        });
        list.splice(1..1 + source.len(), commands);
        *speaker_list_mut(filename, &mut original) = serde_json::json!(list);
        assert_eq!(
            written, original,
            "{filename}: exact raw layout and metadata"
        );
        let again = plugin.extract(&file).unwrap();
        assert_eq!(
            again
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .source
                .split_whitespace()
                .collect::<Vec<_>>(),
            translation.split_whitespace().collect::<Vec<_>>(),
            "normalized re-extraction must equal the complete translation"
        );
    }

    #[test]
    fn test_cycle105_map_blank_line_roundtrip() {
        assert_message_layout_roundtrip(
            "Map001.json",
            401,
            &["Hello", "", "-Hizor"],
            "Hola\n\n-Hizor",
            &["Hola", "", "-Hizor"],
        );
    }

    #[test]
    fn test_cycle105_common_event_blank_line_roundtrip() {
        assert_message_layout_roundtrip(
            "CommonEvents.json",
            401,
            &["Hello", "", "-Hizor"],
            "Hola\n\n-Hizor",
            &["Hola", "", "-Hizor"],
        );
    }

    #[test]
    fn test_cycle105_troop_blank_line_roundtrip() {
        assert_message_layout_roundtrip(
            "Troops.json",
            401,
            &["Hello", "", "-Hizor"],
            "Hola\n\n-Hizor",
            &["Hola", "", "-Hizor"],
        );
    }

    #[test]
    fn test_cycle105_scroll_blank_line_roundtrip() {
        assert_message_layout_roundtrip(
            "Map001.json",
            405,
            &["Hello", "", "-Hizor"],
            "Hola\n\n-Hizor",
            &["Hola", "", "-Hizor"],
        );
    }

    #[test]
    fn test_cycle105_blank_line_counts_and_name_tag() {
        assert_message_layout_roundtrip(
            "CommonEvents.json",
            401,
            &["", "\\n<Demon Girl>Hello", "", " \t ", "-Hizor", ""],
            "\\n<Chica Demonio>Hola\r\n \t\r\n-Hizor",
            &["", "\\n<Chica Demonio>Hola", "", "", "-Hizor", ""],
        );
    }

    #[test]
    fn message_bullets_from_the_source_start_their_own_lines() {
        // Real game: providers flatten a bullet list into one paragraph and the
        // width wrap then split items mid-way ("... 15 o / superior ...").
        assert_message_layout_roundtrip(
            "Map001.json",
            401,
            &[
                "\\n<【貴族】リディア視点>　■解放条件　",
                "　・好感度１４以上",
                "　・「精力を集める」を選択",
            ],
            "\\n<[Noble] Lydia>■Condiciones de desbloqueo ・Favorabilidad 14 o superior ・Selecciona \"Reunir energía\"",
            &[
                "\\n<[Noble] Lydia>■Condiciones de desbloqueo",
                "・Favorabilidad 14 o superior",
                "・Selecciona \"Reunir energía\"",
            ],
        );
        // Markers the source never starts a line with stay inline.
        assert_message_layout_roundtrip(
            "Map001.json",
            401,
            &["こんにちは", "元気？"],
            "Hola ・ amigo ■ ¿qué tal?",
            &["Hola ・ amigo ■ ¿qué tal?"],
        );
    }

    #[test]
    fn marker_runs_are_ellipses_not_list_items() {
        // Real game (Roseliam): `・・・・・・・` is an ellipsis. Treating each dot
        // as a list item turned one line into seven, one dot per line.
        assert_message_layout_roundtrip(
            "Map001.json",
            401,
            &["\\n<主人公>・・・・・・・Hm?, Am I... seeing things,,,,?"],
            "\\n<主人公>・・・・・・・¿Hm?, ¿estoy... viendo cosas,,,,?",
            &["\\n<主人公>・・・・・・・¿Hm?, ¿estoy... viendo cosas,,,,?"],
        );
        // `○○` stands for a number the game leaves blank, not two items.
        assert_message_layout_roundtrip(
            "Map001.json",
            401,
            &["○○ days later, the upper-class district"],
            "○○ días después, el barrio alto",
            &["○○ días después, el barrio alto"],
        );
        // Real game (Karen): an ellipsis spelled with spaces is still a run.
        assert_message_layout_roundtrip(
            "Map001.json",
            401,
            &["・ ・ ・ ・ ・ ・ ・ ・ ・ Hm?"],
            "・ ・ ・ ・ ・ ・ ・ ・ ・ ¿Hm?",
            &["・ ・ ・ ・ ・ ・ ・ ・ ・ ¿Hm?"],
        );
        // An item that ends in an ellipsis or in another marker is still
        // followed by a new item.
        assert_message_layout_roundtrip(
            "Map001.json",
            401,
            &["・Option one・・・", "・Easy ★", "・Normal ★★"],
            "・Opción uno・・・ ・Fácil ★ ・Normal ★★",
            &["・Opción uno・・・", "・Fácil ★", "・Normal ★★"],
        );
        // A single marker still opens an item, beside an ellipsis.
        assert_message_layout_roundtrip(
            "Map001.json",
            401,
            &["・Option one", "・Option two・・・"],
            "・Opción uno ・Opción dos・・・",
            &["・Opción uno", "・Opción dos・・・"],
        );
    }

    #[test]
    fn test_cycle105_paragraph_width_and_blank_lines() {
        let source = "Hello there\n\n\n-Hizor\n";
        let translation = "Hola a todos mis amigos\n\n-Hizor";
        assert_eq!(
            rewrap_to_source_width(source, translation),
            "Hola a\ntodos mis\namigos\n\n\n-Hizor\n"
        );
        assert_message_layout_roundtrip(
            "Troops.json",
            401,
            &["Hello", "", "-Hizor"],
            "Hola a todos mis amigos y a cada visitante de este lugar\n\n-Hizor",
            &[
                "Hola a todos mis amigos y a cada",
                "visitante de este lugar",
                "",
                "-Hizor",
            ],
        );
        // Even when width already fits, source blank counts remain authoritative.
        assert_eq!(
            rewrap_to_source_width(source, "Hola\n\n-Hizor"),
            "Hola\n\n\n-Hizor\n"
        );
    }

    #[test]
    fn test_cycle105_paragraph_mismatch_fallback_keeps_all_text() {
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            for code in [401, 405] {
                for translation in [
                    "Hola -Hizor",
                    "Hola a todos -Hizor",
                    "Hola\n\nOtra\n\n-Hizor",
                    "Hola a todos\n\nOtra visita\n\n-Hizor",
                ] {
                    let flat = translation.split_whitespace().collect::<Vec<_>>().join(" ");
                    assert_message_layout_roundtrip(
                        filename,
                        code,
                        &["Hello", "", "-Hizor"],
                        translation,
                        &[&flat],
                    );
                    // Width overflow still uses the previous whole-text fallback.
                    let expected = if translation.lines().all(|l| visible_len(l) <= 6) {
                        translation.to_string()
                    } else {
                        wrap_message(&flat, 6).join("\n")
                    };
                    assert_eq!(
                        rewrap_to_source_width("Hello\n\n-Hizor", translation),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn test_rewrap_to_source_width_restores_source_line_width() {
        // Provider flattened a hand-wrapped message: re-wrap to the source width.
        let src = "Hey, I heard your little brother\nand sister have no food to eat?";
        let flat =
            "Oye, escuché que tu hermanito y tu hermanita no tienen nada de comida, ¿verdad?";
        let out = rewrap_to_source_width(src, flat);
        let width = src.lines().map(visible_len).max().unwrap();
        assert!(out.contains('\n'), "should have been re-wrapped: {out:?}");
        for line in out.lines() {
            assert!(visible_len(line) <= width, "line over budget: {line:?}");
        }
        assert_eq!(
            out.split_whitespace().collect::<Vec<_>>(),
            flat.split_whitespace().collect::<Vec<_>>(),
            "re-wrapping must not change wording"
        );

        // Single-line source is a name/label slot: never gains a break.
        let name = rewrap_to_source_width("Dragon Flail", "Mayal de dragón");
        assert_eq!(name, "Mayal de dragón");

        // A translation that already fits is left exactly as the translator wrote it.
        let kept = rewrap_to_source_width(src, "Corto\ny cabe");
        assert_eq!(kept, "Corto\ny cabe");
    }

    #[test]
    fn a_japanese_line_is_two_columns_wide_for_each_letter() {
        // 20 letters, so 40 columns.
        let source = "この剣はとても古くて重い剣です。本当に。\n売れない。";
        let spanish = "Esta espada es muy vieja y pesa mucho. No se puede vender.";
        let wrapped = "Esta espada es muy vieja y pesa mucho.\nNo se puede vender.";
        assert_eq!(rewrap_to_source_width(source, spanish), wrapped);
        // Short lines, and no space in the box for a third one.
        for (source, spanish, wrapped) in [
            (
                "HPを少し回復。\n飲み薬。",
                "Recupera algunos PV. Una poción que se bebe.",
                "Recupera algunos PV. Una poción que se\nbebe.",
            ),
            (
                "Heals.\nA drink.",
                "Recupera PV.\nUna bebida dulce.",
                "Recupera PV.\nUna bebida dulce.",
            ),
            ("Heals\na lot.", "Cura\nmucho.", "Cura\nmucho."),
            // Not a name: it had one line and keeps it.
            ("HP回復", "Recupera algunos PV", "Recupera algunos PV"),
            // Too long for the box: as few lines as possible.
            (
                "Heals.\nOk.",
                LONG,
                wrap_message(LONG, 40).join("\n").as_str(),
            ),
        ] {
            assert_eq!(rewrap_description(source, spanish), wrapped);
        }
        // Lines within the width of the source do not change.
        let source = "A long first line for the wide window of this game.\nAnother.";
        let same = "Una primera línea larga para la ventana ancha.\nOtra.";
        assert_eq!(rewrap_description(source, same), same);
    }

    const LONG: &str = "Una bebida dulce que recupera algunos puntos de vida, \
        quita el veneno y además da fuerza durante tres turnos de combate.";

    #[test]
    fn a_message_of_a_japanese_game_uses_the_width_of_its_box() {
        let line = |text: &str| serde_json::json!({"code": 401, "parameters": [text]});
        let source = "昨日の夜、村の近くの森で大きな狼を見たんだ。"; // 22 letters
        let end = serde_json::json!({"code": 0, "parameters": []});
        let mut list = vec![line(source), end];
        let spanish = "Anoche vi un lobo enorme en el bosque, cerca del pueblo.";
        RpgMakerMvPlugin::apply_message_block(&mut list, 0, spanish);
        let first = "Anoche vi un lobo enorme en el bosque, cerca";
        assert_eq!(list[..2], [line(first), line("del pueblo.")]);
    }

    #[test]
    fn test_rewrap_keeps_speaker_line_and_restores_its_capital() {
        let src =
            "Karen\n\"Hello. If there are little trailing edge,\nYou are here to work today.\"";
        let width = src.lines().map(visible_len).max().unwrap();
        let body =
            "\"Hola. Si hay poco borde de salida, estás aquí para trabajar hoy, ¿verdad que sí?\"";
        let out = rewrap_to_source_width(src, &format!("karen\n{body}"));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "Karen", "{out:?}");
        assert!(lines.len() > 2, "dialogue should be re-wrapped: {out:?}");
        for line in &lines[1..] {
            assert!(visible_len(line) <= width, "line over budget: {line:?}");
        }
        assert_eq!(lines[1..].join(" "), body);

        // A fitting translation keeps its layout; only the name's capital returns.
        assert_eq!(
            rewrap_to_source_width("Jenny\n\"Huh, again?\"", "jenny\n\"¿Otra vez?\""),
            "Jenny\n\"¿Otra vez?\""
        );
        assert_eq!(
            rewrap_to_source_width("\\C[6]Karen\\C[0]\n\"Hi.\"", "\\C[6]karen\\C[0]\n\"Hola.\""),
            "\\C[6]Karen\\C[0]\n\"Hola.\""
        );
        // A lowercase source label keeps the translator's case.
        assert_eq!(
            rewrap_to_source_width("girl\n\"Hi.\"", "niña\n\"Hola.\""),
            "niña\n\"Hola.\""
        );
    }

    #[test]
    fn test_message_block_keeps_speaker_line_apart_from_dialogue() {
        let line = |text: &str| serde_json::json!({"code": 401, "indent": 0, "parameters": [text]});
        let lines_of = |list: &[serde_json::Value]| -> Vec<String> {
            list.iter()
                .take_while(|c| c["code"] == 401)
                .map(|c| c["parameters"][0].as_str().unwrap().to_string())
                .collect()
        };
        let end = serde_json::json!({"code": 0, "indent": 0, "parameters": []});
        let body = "\"Bueno, bien. Vine aquí para quedar embarazada. Otra cuestión es si eres hijo de tu marido.\"";
        let mut list = vec![
            line("Man"),
            line("\"Well, good. I came here to be pregnant."),
            line("It's another matter whether you're your husband's child.\""),
            end.clone(),
        ];
        RpgMakerMvPlugin::apply_message_block(&mut list, 0, &format!("hombre\n{body}"));
        let lines = lines_of(&list);
        assert_eq!(lines[0], "Hombre", "{lines:?}");
        assert!(lines.len() > 2, "{lines:?}");
        assert_eq!(lines[1..].join(" "), body);
        assert_eq!(list.last(), Some(&end));

        // Without a speaker line the whole box still flows as one paragraph.
        let mut list = vec![line("Hello there,"), line("my friend."), end.clone()];
        RpgMakerMvPlugin::apply_message_block(&mut list, 0, "Hola\nallí, amigo mío.");
        assert_eq!(lines_of(&list), vec!["Hola allí, amigo mío."]);

        // A translator that merged the name into the dialogue is wrapped as before.
        let mut list = vec![line("Karen"), line("\"Hi.\""), end];
        RpgMakerMvPlugin::apply_message_block(&mut list, 0, "Karen: \"Hola, ¿cómo estás?\"");
        assert_eq!(lines_of(&list), vec!["Karen: \"Hola, ¿cómo estás?\""]);
    }

    #[test]
    fn test_replace_inject_rewraps_multiline_description() {
        // Replace mode writes database fields verbatim, so a flat provider
        // reply used to ship a single overlong line into a wrapped field.
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        let actors = game_dir.join("data").join("Actors.json");
        let src_profile = "A brave hero from the\nnorthern mountain village.";
        let mut json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&actors).unwrap()).unwrap();
        json[1]["profile"] = serde_json::Value::String(src_profile.to_string());
        fs::write(&actors, serde_json::to_string(&json).unwrap()).unwrap();

        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();
        let flat = "Un héroe valiente de la aldea de montaña del norte lejano.";
        let mut hit = false;
        for e in &mut entries {
            if e.source == src_profile {
                e.translation = Some(flat.to_string());
                hit = true;
            }
        }
        assert!(hit, "multi-line profile should have been extracted");

        plugin.inject(&game_dir, &entries).unwrap();

        let out: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&actors).unwrap()).unwrap();
        let written = out[1]["profile"].as_str().unwrap();
        assert_eq!(written.lines().count(), 2, "{written:?}");
        for line in written.lines() {
            assert!(visible_len(line) <= 40, "line over budget: {line:?}");
        }
        assert_eq!(
            written.split_whitespace().collect::<Vec<_>>(),
            flat.split_whitespace().collect::<Vec<_>>(),
            "re-wrapping must not change wording"
        );
    }

    #[test]
    fn test_inject_message_block_rewraps_lines() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();

        // Spanish translation longer than the original two lines
        for entry in &mut entries {
            if entry.id.ends_with("#msg") {
                entry.translation = Some(
                    "¡Hola, viajero cansado de tantos caminos! Bienvenido a nuestro humilde pueblo, espero que disfrutes tu estadía aquí."
                        .to_string(),
                );
            }
        }

        plugin.inject(&game_dir, &entries).unwrap();

        let content = fs::read_to_string(game_dir.join("data").join("Map001.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        let list = json["events"][1]["pages"][0]["list"].as_array().unwrap();

        // First command is still the 101 header
        assert_eq!(list[0]["code"].as_i64().unwrap(), 101);
        // Message lines follow, all 401, all within wrap width
        let mut msg_lines = Vec::new();
        let mut i = 1;
        while list[i]["code"].as_i64() == Some(401) {
            msg_lines.push(list[i]["parameters"][0].as_str().unwrap().to_string());
            i += 1;
        }
        assert!(
            msg_lines.len() >= 2,
            "expected rewrapped lines: {:?}",
            msg_lines
        );
        assert!(
            msg_lines.iter().all(|l| visible_len(l) <= 40),
            "{:?}",
            msg_lines
        );
        assert_eq!(
            msg_lines.join(" "),
            "¡Hola, viajero cansado de tantos caminos! Bienvenido a nuestro humilde pueblo, espero que disfrutes tu estadía aquí."
        );
        // The end-of-list command (code 0) survived the splice
        assert_eq!(list[i]["code"].as_i64().unwrap(), 0);
        assert_eq!(list.len(), i + 1);
    }

    #[test]
    fn test_extract_skips_empty() {
        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        // Actor 1 "note" is empty string, should not be extracted
        let empty_note = entries.iter().find(|e| e.id == "Actors.json#1#note");
        assert!(empty_note.is_none());
    }

    #[test]
    fn test_extract_skips_null() {
        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        // Index 0 in Actors.json is null, should not generate entries
        let null_entry = entries.iter().find(|e| e.id.starts_with("Actors.json#0#"));
        assert!(null_entry.is_none());
    }

    #[test]
    fn test_inject_replace_roundtrip() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();

        for entry in &mut entries {
            if entry.id == "Actors.json#1#name" {
                entry.translation = Some("Héroe".to_string());
            }
        }

        plugin.inject(&game_dir, &entries).unwrap();

        let content = fs::read_to_string(game_dir.join("data").join("Actors.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        let name = json[1]["name"].as_str().unwrap();
        assert_eq!(name, "Héroe");
    }

    #[test]
    fn test_inject_replace_rejects_stale_id_without_rewriting_file() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();
        let selected = entries
            .iter_mut()
            .find(|entry| entry.id == "Actors.json#1#name")
            .unwrap();
        selected.translation = Some("Héroe".into());

        let actors = game_dir.join("data").join("Actors.json");
        let mut json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&actors).unwrap()).unwrap();
        json[1]["name"] = serde_json::json!("Changed after extraction");
        let stale_bytes = serde_json::to_vec_pretty(&json).unwrap();
        fs::write(&actors, &stale_bytes).unwrap();

        let report = plugin.inject(&game_dir, &entries).unwrap();
        assert_eq!(report.strings_written, 0);
        assert_eq!(report.files_modified, 0);
        assert_eq!(report.skip_reasons.get("source_changed"), Some(&1));
        assert_eq!(fs::read(&actors).unwrap(), stale_bytes);
    }

    #[test]
    fn test_inject_replace_identity_is_not_counted_as_write() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();
        let selected = entries
            .iter_mut()
            .find(|entry| entry.id == "Actors.json#1#name")
            .unwrap();
        selected.translation = Some(selected.source.clone());
        let report = plugin.inject(&game_dir, &entries).unwrap();
        assert_eq!(report.strings_written, 0);
        assert_eq!(report.files_modified, 0);
        assert_eq!(report.skip_reasons.get("unchanged"), Some(&1));
    }

    #[test]
    fn test_inject_preserves_other_fields() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();

        for entry in &mut entries {
            if entry.id == "Actors.json#1#name" {
                entry.translation = Some("Héroe".to_string());
            }
        }

        plugin.inject(&game_dir, &entries).unwrap();

        let content = fs::read_to_string(game_dir.join("data").join("Actors.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(json[1]["characterIndex"].as_i64().unwrap(), 0);
        assert_eq!(json[1]["classId"].as_i64().unwrap(), 1);
    }

    fn assert_utf8_map_roundtrip(annotation: bool, bom: bool) {
        for source in [
            "Ice Ⅰ",
            "Wait…",
            "I didn’t expect help from a human!",
            "Hello\u{3000}world",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            fs::create_dir(&data).unwrap();
            fs::write(data.join("System.json"), r#"{"gameTitle":"Test"}"#).unwrap();
            let path = data.join("Map001.json");
            let dialogue = if annotation {
                "Hello, traveler!"
            } else {
                source
            };
            let note = if annotation {
                source
            } else {
                "Untouched annotation"
            };
            let mut expected = serde_json::json!({
                "displayName": "Town",
                "note": "Keep this map metadata",
                "events": [null, {"id": 1, "pages": [{"list": [
                    {"code": 101, "indent": 0, "parameters": ["", 0, 0, 2, ""]},
                    {"code": 401, "indent": 0, "parameters": [dialogue]},
                    {"code": 657, "indent": 0, "parameters": [note]},
                    {"code": 0, "indent": 0, "parameters": []}
                ]}]}]
            });
            let mut bytes = if bom { vec![0xEF, 0xBB, 0xBF] } else { vec![] };
            bytes.extend(serde_json::to_vec(&expected).unwrap());
            fs::write(&path, &bytes).unwrap();

            let plugin = RpgMakerMvPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            let message = entries.iter().find(|e| e.id.ends_with("#msg")).unwrap();
            assert_eq!(message.source, dialogue);
            assert!(!entries.iter().any(|e| e.source == note));
            let selected = entries
                .iter_mut()
                .find(|e| e.id == "Map001.json#displayName")
                .unwrap();
            selected.translation = Some("Village".into());
            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(report.strings_written, 1);
            assert_eq!(report.files_modified, 1);

            let written = fs::read(&path).unwrap();
            assert_eq!(written.starts_with(&[0xEF, 0xBB, 0xBF]), bom);
            let content = if bom { &written[3..] } else { &written[..] };
            let actual: serde_json::Value = serde_json::from_slice(content).unwrap();
            let list = &actual["events"][1]["pages"][0]["list"];
            assert_eq!(
                list[1]["parameters"][0].as_str().unwrap().as_bytes(),
                dialogue.as_bytes()
            );
            assert_eq!(
                list[2]["parameters"][0].as_str().unwrap().as_bytes(),
                note.as_bytes()
            );
            // The serialized untouched string values must also retain their exact bytes.
            for text in [dialogue, note] {
                let original = serde_json::to_vec(text).unwrap();
                assert!(content.windows(original.len()).any(|w| w == original));
            }
            expected["displayName"] = serde_json::json!("Village");
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn test_utf8_map_extract_and_inject_preserves_untouched_dialogue() {
        assert_utf8_map_roundtrip(false, false);
    }

    #[test]
    fn test_utf8_map_inject_preserves_untouched_annotations() {
        assert_utf8_map_roundtrip(true, false);
    }

    #[test]
    fn test_utf8_map_extract_and_inject_preserves_bom() {
        assert_utf8_map_roundtrip(false, true);
        assert_utf8_map_roundtrip(true, true);
    }

    #[test]
    fn test_inject_add_mz_creates_file() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }

        plugin.inject_add(&game_dir, "es", &entries).unwrap();

        let lang_file = game_dir.join("data").join("Languages").join("es.json");
        assert!(lang_file.exists());
        let content = fs::read_to_string(&lang_file).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert!(!json.as_object().unwrap().is_empty());
    }

    #[test]
    fn add_mode_says_that_no_known_plugin_reads_the_language_file() {
        for (marker, file) in [
            (None, "data/Languages/es.json"),
            (Some("rpg_core.js"), "data/i18n/es.json"),
        ] {
            let game = temp_game_dir();
            if let Some(marker) = marker {
                fs::create_dir_all(game.path().join("js")).unwrap();
                fs::write(game.path().join("js").join(marker), "").unwrap();
            }
            let plugin = RpgMakerMvPlugin::new();
            let mut entries = plugin.extract(game.path()).unwrap();
            for entry in &mut entries {
                entry.translation = Some(format!("[es] {}", entry.source));
            }
            let report = plugin.inject_add(game.path(), "es", &entries).unwrap();
            assert!(game.path().join(file).is_file());
            assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
            assert!(report.warnings[0].contains(file), "{:?}", report.warnings);
        }
    }

    #[test]
    fn inject_add_language_files_rewrap_messages_to_source_width() {
        let source =
            "Karen\n\"The old man who lived next to the river\nwas very kind to everyone.\"";
        let width = source.lines().map(visible_len).max().unwrap();
        let translation = "karen\n\"El anciano que vivía al lado del río era muy amable con todos y siempre nos ayudaba.\"";
        let plugin = RpgMakerMvPlugin::new();
        for mv in [false, true] {
            let game_dir_guard = temp_game_dir();
            let game_dir = game_dir_guard.path().to_path_buf();
            if mv {
                fs::create_dir_all(game_dir.join("js")).unwrap();
                fs::write(game_dir.join("js").join("rpg_core.js"), "").unwrap();
            }
            let mut entry = StringEntry::new(
                "Map001.json#0#event_1#page_0#cmd_3#msg",
                source,
                game_dir.join("data").join("Map001.json"),
            );
            entry.translation = Some(translation.into());
            plugin
                .inject_add(&game_dir, "es", std::slice::from_ref(&entry))
                .unwrap();
            let (lang_file, key) = if mv {
                let file = game_dir.join("data").join("i18n").join("es.json");
                (
                    file,
                    format!("/strings/{}", source.replace('~', "~0").replace('/', "~1")),
                )
            } else {
                let file = game_dir.join("data").join("Languages").join("es.json");
                (file, format!("/{}", entry.id))
            };
            let json: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&lang_file).unwrap()).unwrap();
            let value = json.pointer(&key).and_then(|v| v.as_str()).unwrap();
            let lines: Vec<&str> = value.lines().collect();
            assert_eq!(lines[0], "Karen", "mv={mv}: {value:?}");
            assert!(lines.len() > 2, "mv={mv}: {value:?}");
            for line in &lines[1..] {
                assert!(visible_len(line) <= width, "mv={mv}: {line:?}");
            }
        }
    }

    #[test]
    fn inject_add_leaves_out_blank_translations_and_says_why() {
        for engine in ["rpg_core.js", "rmmz_core.js"] {
            let game = tempfile::tempdir().unwrap();
            fs::create_dir_all(game.path().join("js")).unwrap();
            fs::create_dir_all(game.path().join("data")).unwrap();
            fs::write(game.path().join("js").join(engine), "").unwrap();
            let file = game.path().join("data").join("Items.json");
            let entries = [("1", Some("Espada")), ("2", Some("")), ("3", None)].map(
                |(index, translation)| {
                    let id = format!("Items.json#{index}#name");
                    let mut entry = StringEntry::new(id, format!("Item {index}"), file.clone());
                    entry.translation = translation.map(Into::into);
                    entry
                },
            );
            let plugin = RpgMakerMvPlugin::new();
            let report = plugin.inject_add(game.path(), "es", &entries).unwrap();
            assert_eq!((report.strings_written, report.strings_skipped), (1, 2));
            assert_eq!(report.skip_reasons["untranslated"], 2);
            let written = fs::read_to_string(&report.files_written[0]).unwrap();
            assert!(written.contains("Espada"), "{written}");
            assert!(!written.contains("\"\""), "{written}");
        }
    }

    #[test]
    fn inject_add_root_layout_mv_writes_next_to_root_data() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        // MV with js/ and data/ at the root (no www/): the language file
        // belongs next to the game's own data, not in a new www/ tree.
        fs::create_dir_all(game_dir.join("js")).unwrap();
        fs::write(game_dir.join("js").join("rpg_core.js"), "").unwrap();

        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();
        assert!(!entries.is_empty());
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }

        let report = plugin.inject_add(&game_dir, "es", &entries).unwrap();

        let lang_file = game_dir.join("data").join("i18n").join("es.json");
        assert!(lang_file.exists());
        assert_eq!(report.files_modified, 1);
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&lang_file).unwrap()).unwrap();
        assert!(json.get("strings").is_some());
        assert!(
            !game_dir.join("www").exists(),
            "Add must not create a www/ tree for a root-layout MV game"
        );
    }

    #[test]
    fn inject_add_deployed_mv_without_data_folder_stays_inside_www() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        fs::create_dir_all(game_dir.join("www").join("js")).unwrap();
        fs::write(game_dir.join("www").join("js").join("rpg_core.js"), "").unwrap();
        fs::remove_dir_all(game_dir.join("data")).unwrap();
        let mut entry = StringEntry::new(
            "Map001.json#0#event_1#page_0#cmd_3#msg",
            "Hello there.",
            game_dir.join("www").join("data").join("Map001.json"),
        );
        entry.translation = Some("Hola.".into());

        let plugin = RpgMakerMvPlugin::new();
        plugin
            .inject_add(&game_dir, "es", std::slice::from_ref(&entry))
            .unwrap();

        assert!(game_dir
            .join("www")
            .join("data")
            .join("i18n")
            .join("es.json")
            .is_file());
        assert!(!game_dir.join("data").exists());
    }

    #[test]
    fn inject_add_deployed_mv_writes_inside_www_data() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        // Standard deployed MV layout: everything lives under www/.
        fs::create_dir_all(game_dir.join("www").join("js")).unwrap();
        fs::write(game_dir.join("www").join("js").join("rpg_core.js"), "").unwrap();
        fs::rename(game_dir.join("data"), game_dir.join("www").join("data")).unwrap();

        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();
        assert!(!entries.is_empty());
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }

        let report = plugin.inject_add(&game_dir, "es", &entries).unwrap();

        let lang_file = game_dir
            .join("www")
            .join("data")
            .join("i18n")
            .join("es.json");
        assert!(lang_file.exists());
        assert_eq!(report.files_modified, 1);
        assert!(
            !game_dir.join("data").exists(),
            "Add must not create a data tree outside www/"
        );
    }

    #[test]
    fn test_inject_add_mv_creates_file() {
        let game_dir_guard = temp_game_dir();
        let game_dir = game_dir_guard.path().to_path_buf();
        // Create MV marker
        fs::create_dir_all(game_dir.join("js")).unwrap();
        fs::write(game_dir.join("js").join("rpg_core.js"), "").unwrap();
        // An empty www/data must not win over the root data/ holding the game.
        fs::create_dir_all(game_dir.join("www").join("data")).unwrap();

        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&game_dir).unwrap();
        for entry in &mut entries {
            entry.translation = Some(format!("[es] {}", entry.source));
        }

        plugin.inject_add(&game_dir, "es", &entries).unwrap();

        let lang_file = game_dir.join("data").join("i18n").join("es.json");
        assert!(lang_file.exists());
        assert!(!game_dir.join("www").join("data").join("i18n").exists());
        let content = fs::read_to_string(&lang_file).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert!(json.get("strings").is_some());
    }

    #[test]
    fn test_extract_handles_system_messages() {
        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&fixture_dir()).unwrap();
        let damage = entries
            .iter()
            .find(|e| e.id == "System.json#terms#messages#actorDamage");
        assert!(damage.is_some());
        assert_eq!(damage.unwrap().source, "%1 took %2 damage!");
    }

    fn write_jsono(path: &Path, json: &str) {
        let compressed = lz_str::compress_to_base64(json);
        fs::write(path, compressed).unwrap();
    }

    #[test]
    fn test_detect_por_jsono_only_deploy() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_por_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(dir.join("js")).unwrap();
        fs::write(dir.join("js").join("rmmz_core.js"), "// mz").unwrap();
        write_jsono(
            &data.join("System.jsono"),
            r#"{"gameTitle":"POR Game","terms":{"commands":["Fight"]}}"#,
        );
        write_jsono(
            &data.join("Map001.jsono"),
            r#"{"displayName":"Town","events":[]}"#,
        );

        let plugin = RpgMakerMvPlugin::new();
        assert!(plugin.detect(&dir), "should detect POR-only MZ deploy");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_extract_system_jsono() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_por_ex_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        write_jsono(
            &data.join("System.jsono"),
            r#"{"gameTitle":"LZ Title","terms":{"basic":["Level"],"commands":["Fight","Escape"],"params":[],"messages":{}}}"#,
        );

        let plugin = RpgMakerMvPlugin::new();
        let entries = plugin.extract(&dir).unwrap();
        let title = entries
            .iter()
            .find(|e| e.id == "System.jsono#gameTitle")
            .expect("gameTitle from jsono");
        assert_eq!(title.source, "LZ Title");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_utf8_jsono_inject_preserves_bom() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        fs::create_dir(&data).unwrap();
        let path = data.join("System.jsono");
        let expected = serde_json::json!({"gameTitle": "Ice Ⅰ", "note": "Wait…"});
        let compressed = lz_str::compress_to_base64(&expected.to_string());
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(compressed.as_bytes());
        fs::write(&path, bytes).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        let title = entries
            .iter_mut()
            .find(|e| e.id == "System.jsono#gameTitle")
            .unwrap();
        assert_eq!(title.source, "Ice Ⅰ");
        title.translation = Some("Glace Ⅰ".into());
        assert_eq!(
            plugin.inject(dir.path(), &entries).unwrap().strings_written,
            1
        );
        assert!(fs::read(&path).unwrap().starts_with(&[0xEF, 0xBB, 0xBF]));
        let actual = RpgMakerMvPlugin::read_data_json(&path).unwrap();
        assert_eq!(
            actual,
            serde_json::json!({"gameTitle": "Glace Ⅰ", "note": "Wait…"})
        );
    }

    #[test]
    fn test_extract_iavra_packs_prefer_en() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_iavra_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(dir.join("js")).unwrap();
        fs::write(dir.join("js").join("rmmz_core.js"), "// mz").unwrap();
        // Minimal system so known-data walk is happy
        write_jsono(
            &data.join("System.jsono"),
            r#"{"gameTitle":"Iavra Title","terms":{"basic":[],"commands":[],"params":[],"messages":{}}}"#,
        );
        write_jsono(
            &data.join("lang_g_jp.jsono"),
            r#"{"yes":"はい","no":"いいえ"}"#,
        );
        write_jsono(
            &data.join("lang_g_en.jsono"),
            r#"{"yes":"Yes","no":"No","title":"United Front"}"#,
        );
        write_jsono(
            &data.join("lang_h_en.jsono"),
            r#"{"Map001_0":"Hello hero.","Map001_1":"{cm1}"}"#,
        );

        let plugin = RpgMakerMvPlugin::new();
        assert!(plugin.detect(&dir));
        let entries = plugin.extract(&dir).unwrap();

        let yes = entries
            .iter()
            .find(|e| e.id == "lang_g_en.jsono#yes")
            .expect("en pack preferred");
        assert_eq!(yes.source, "Yes");
        assert!(yes.tags.iter().any(|t| t == "iavra"));

        // jp pack must NOT be extracted when en exists
        assert!(
            entries.iter().all(|e| !e.id.contains("lang_g_jp")),
            "should not extract non-source lang packs"
        );

        let dialogue = entries
            .iter()
            .find(|e| e.id == "lang_h_en.jsono#Map001_0")
            .expect("h pack");
        assert_eq!(dialogue.source, "Hello hero.");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_extract_diagnostics_warns_on_iavra_and_database_failures() {
        let dir = temp_game_dir();
        let data = dir.path().join("data");
        write_jsono(&data.join("lang_g_en.jsono"), r#"{"yes":"Yes"}"#);
        // Unknown databases and non-source languages are intentionally skipped.
        fs::write(data.join("Unknown.json"), "not JSON").unwrap();
        fs::write(data.join("lang_g_jp.jsono"), "not a pack").unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let clean = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert!(clean.complete);
        assert!(clean.warnings.is_empty());
        assert!(clean
            .entries
            .iter()
            .any(|e| e.id.starts_with("Actors.json#")));
        assert!(clean.entries.iter().any(|e| e.id == "lang_g_en.jsono#yes"));

        let corrupt_pack = data.join("lang_h_en.jsono");
        write_jsono(&corrupt_pack, "[");
        assert!(plugin.extract_with_diagnostics(&corrupt_pack).is_err());
        let partial = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert_eq!(
            partial
                .entries
                .iter()
                .map(|e| (&e.id, &e.source))
                .collect::<Vec<_>>(),
            clean
                .entries
                .iter()
                .map(|e| (&e.id, &e.source))
                .collect::<Vec<_>>()
        );
        assert!(!partial.complete);
        assert_eq!(partial.warnings.len(), 1);
        assert!(partial.warnings[0].contains("lang_h_en.jsono"));

        fs::write(data.join("Map999.json"), "not JSON").unwrap();
        fs::create_dir(data.join("Map998.json")).unwrap();
        let partial = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert_eq!(
            partial
                .entries
                .iter()
                .map(|e| (&e.id, &e.source))
                .collect::<Vec<_>>(),
            clean
                .entries
                .iter()
                .map(|e| (&e.id, &e.source))
                .collect::<Vec<_>>()
        );
        assert!(!partial.complete);
        assert_eq!(partial.warnings.len(), 3);
        for name in ["lang_h_en.jsono", "Map999.json", "Map998.json"] {
            assert!(partial.warnings.iter().any(|w| w.contains(name)), "{name}");
        }
    }

    #[test]
    fn test_pick_iavra_source_lang_order() {
        assert_eq!(
            RpgMakerMvPlugin::pick_iavra_source_lang(&["zh".into(), "jp".into(), "en".into()]),
            Some("en".into())
        );
        assert_eq!(
            RpgMakerMvPlugin::pick_iavra_source_lang(&["zh".into(), "jp".into()]),
            Some("jp".into())
        );
        assert_eq!(
            RpgMakerMvPlugin::pick_iavra_source_lang(&["zh".into(), "ko".into()]),
            Some("zh".into()) // zh is in the preference list before free-form sort
        );
        assert_eq!(
            RpgMakerMvPlugin::pick_iavra_source_lang(&["ko".into(), "de".into()]),
            Some("de".into()) // neither preferred → alphabetical first
        );
    }

    #[test]
    fn test_inject_add_iavra_writes_target_jsono() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_iavra_inj_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(dir.join("js")).unwrap();
        fs::write(dir.join("js").join("rmmz_core.js"), "// mz").unwrap();
        write_jsono(
            &data.join("System.jsono"),
            r#"{"gameTitle":"T","terms":{"basic":[],"commands":[],"params":[],"messages":{}}}"#,
        );
        write_jsono(
            &data.join("lang_g_en.jsono"),
            r#"{"yes":"Yes","no":"No","title":"Front"}"#,
        );
        write_jsono(
            &data.join("lang_h_en.jsono"),
            r#"{"Map001_0":"Hello","Map001_1":"World"}"#,
        );

        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        for e in &mut entries {
            if e.id.starts_with("lang_") {
                e.translation = Some(format!("[es] {}", e.source));
            }
            if e.id.ends_with("#no") {
                e.translation = Some(" ".into());
            }
        }
        // A row of the database, which the packs do not hold.
        let mut outside = StringEntry::new("Items.json#1#name", "Sword", data.join("Items.json"));
        outside.translation = Some("Espada".into());
        entries.push(outside);

        let report = plugin.inject_add(&dir, "es", &entries).unwrap();
        assert_eq!(report.strings_written, 4);
        assert_eq!(report.skip_reasons["unsupported"], 1);
        assert_eq!(
            report.skip_reasons.values().sum::<usize>(),
            report.strings_skipped
        );
        // `no` and the title of the game.
        assert_eq!(report.skip_reasons["untranslated"], 2);
        assert_eq!(report.warnings.len(), 1);
        assert!(
            report.warnings[0].starts_with("1 translations are not in the added language"),
            "{:?}",
            report.warnings
        );
        assert!(report.files_modified >= 2, "got {:?}", report.files_written);
        assert!(data.join("lang_g_es.jsono").exists());
        assert!(data.join("lang_h_es.jsono").exists());
        // Source EN packs untouched
        let en = RpgMakerMvPlugin::read_data_json(&data.join("lang_g_en.jsono")).unwrap();
        assert_eq!(en["yes"], "Yes");

        let es = RpgMakerMvPlugin::read_data_json(&data.join("lang_g_es.jsono")).unwrap();
        assert_eq!(es["yes"], "[es] Yes");
        assert_eq!(es["title"], "[es] Front");
        // The game shows the original instead of an empty line.
        assert_eq!(es["no"], "No");

        let es_h = RpgMakerMvPlugin::read_data_json(&data.join("lang_h_es.jsono")).unwrap();
        assert_eq!(es_h["Map001_0"], "[es] Hello");

        // Round-trip still LZString
        let raw = fs::read_to_string(data.join("lang_g_es.jsono")).unwrap();
        assert!(
            !raw.trim_start().starts_with('{'),
            "should stay encoded jsono"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_inject_replace_jsono_in_place() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_por_inj_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        write_jsono(
            &data.join("System.jsono"),
            r#"{"gameTitle":"Old","terms":{"basic":[],"commands":[],"params":[],"messages":{}}}"#,
        );

        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        for e in &mut entries {
            if e.id == "System.jsono#gameTitle" {
                e.translation = Some("Nuevo Título".into());
            }
        }
        plugin.inject(&dir, &entries).unwrap();

        let json = RpgMakerMvPlugin::read_data_json(&data.join("System.jsono")).unwrap();
        assert_eq!(json["gameTitle"], "Nuevo Título");
        let raw = fs::read_to_string(data.join("System.jsono")).unwrap();
        assert!(!raw.trim_start().starts_with('{'));

        let _ = fs::remove_dir_all(&dir);
    }

    fn choice_fixture(filename: &str, choices: &[&str]) -> (serde_json::Value, String) {
        let list = serde_json::json!([
            {"code": 102, "indent": 0, "parameters": [choices, -1, 0, 2, 0]},
            {"code": 0, "indent": 0, "parameters": []}
        ]);
        let (json, prefix) = match filename {
            "Map001.json" => (
                serde_json::json!({"displayName": "Room", "events": [null,
                    {"name": "Event", "pages": [{"list": list}]}]}),
                "0#event_1#page_0",
            ),
            "CommonEvents.json" => (
                serde_json::json!([null, {"name": "Common", "trigger": 0, "list": list}]),
                "1",
            ),
            "Troops.json" => (
                serde_json::json!([null, {"name": "Troop", "members": [],
                    "pages": [{"list": list}]}]),
                "1#page_0",
            ),
            _ => panic!("unexpected choice fixture: {filename}"),
        };
        (json, format!("{filename}#{prefix}#cmd_0"))
    }

    fn injected_choices(filename: &str, json: &serde_json::Value) -> Vec<String> {
        let command = match filename {
            "Map001.json" => &json["events"][1]["pages"][0]["list"][0],
            "CommonEvents.json" => &json[1]["list"][0],
            _ => &json[1]["pages"][0]["list"][0],
        };
        command["parameters"][0]
            .as_array()
            .unwrap()
            .iter()
            .map(|choice| choice.as_str().unwrap().to_string())
            .collect()
    }

    /// MPP_ChoiceEX reads `if(cond)` / `en(cond)` in Show Choices text and runs
    /// `cond` as code. Machine translation turned them into `si(` / `es(` in a
    /// real Spanish output (139 of 158 options of one game), which shows every
    /// hidden option. Injection must put the conditions back or keep the source.
    #[test]
    fn test_inject_keeps_mpp_choice_conditions_working() {
        let choices = [
            "if(s[110])Give a Blank Card♥",
            "en(v[29]!==1)Traditional outfit",
            "if(s[1])en(v[5]>0) Ask her",
            "Talk if(s[2])",
            "Leave",
            "if(v[3]>1)Wait",
            "Keep going",
            "情報 en(s[12])",
        ];
        let translations = [
            // Keyword translated: the source prefix comes back.
            "si(s[110])Dale una tarjeta en blanco♥",
            // Keyword translated to the target language code.
            "es(v[29]!==1)Traje tradicional",
            // Two conditions, both renamed; the space after them is the source's.
            "si(s[1])es(v[5]>0)Pregúntale",
            // A condition that does not lead the option is kept when intact.
            "Hablar if(s[2])",
            // No condition anywhere: written as is.
            "Salir",
            // Condition dropped entirely: it cannot be restored, the source stays.
            "Esperar",
            // A translation must not add code the plugin would run.
            "if(require('child_process'))Seguir",
            // A renamed trailing condition is restored after the text.
            "Información es(s[12])",
        ];
        let expected = [
            "if(s[110])Dale una tarjeta en blanco♥",
            "en(v[29]!==1)Traje tradicional",
            "if(s[1])en(v[5]>0) Pregúntale",
            "Hablar if(s[2])",
            "Salir",
            "if(v[3]>1)Wait",
            "Keep going",
            "Información en(s[12])",
        ];
        for filename in ["Map001.json", "CommonEvents.json", "Troops.json"] {
            let game = tempfile::tempdir().unwrap();
            let file = game.path().join(filename);
            let (original, prefix) = choice_fixture(filename, &choices);
            fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
            let plugin = RpgMakerMvPlugin::new();
            let mut entries = plugin.extract(&file).unwrap();
            for (index, translation) in translations.iter().enumerate() {
                let id = format!("{prefix}#choice_{index}");
                let row = entries
                    .iter_mut()
                    .find(|e| e.id == id)
                    .unwrap_or_else(|| panic!("{id}"));
                assert_eq!(row.source, choices[index]);
                row.translation = Some(translation.to_string());
            }
            let report = plugin.inject(&file, &entries).unwrap();
            let json: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
            assert_eq!(injected_choices(filename, &json), expected, "{filename}");
            assert_eq!(report.strings_written, 6, "{filename}");
            assert_eq!(
                report.skip_reasons.get("unsafe_controls"),
                Some(&2),
                "{filename}"
            );
        }
    }

    #[test]
    fn test_choice_conditions_match_mpp_choice_ex() {
        let found = |text: &'static str| {
            choice_conditions(text)
                .into_iter()
                .map(|c| (&text[c.start..c.end], c.keyword, c.condition))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            found("if(s[1])en(v[5]>0) Ask"),
            [("if(s[1])", "if", "s[1]"), ("en(v[5]>0)", "en", "v[5]>0")]
        );
        // `\s?` takes one whitespace before the keyword; there is no word boundary.
        assert_eq!(found("Talk if(s[2])"), [(" if(s[2])", "if", "s[2]")]);
        assert_eq!(found("Tarif(1)"), [("if(1)", "if", "1")]);
        // `.+?\)`: at least one character, up to the first `)` on the line.
        assert_eq!(found("if()x)y"), [("if()x)", "if", ")x")]);
        assert_eq!(found("en((a)b)"), [("en((a)", "en", "(a")]);
        assert!(found("if()").is_empty());
        assert!(found("if(a\nb)").is_empty());
        assert!(found("If(s[1]) EN(x)").is_empty());
        assert!(found("Leave").is_empty());
    }

    #[test]
    fn test_choice_condition_repair_refuses_what_it_cannot_place() {
        let keep = |source: &str, translation: &str| {
            choice_translation_keeping_conditions(source, translation).map(|t| t.into_owned())
        };
        // Only a short word leading the option is taken as the keyword.
        assert_eq!(keep("if(s[1])Give", "Darlesi(s[1])Ir"), None);
        assert_eq!(keep("if(s[1])Give", "1si(s[1])Ir"), None);
        // A condition moved into the text is not guessed at, so no word is lost.
        assert_eq!(keep("if(s[1])Go now", "Ir si(s[1]) ya"), None);
        assert_eq!(keep("if(s[1])Go now", "Ir ahora(s[1])"), None);
        // Conditions out of order, or a changed condition: refuse.
        assert_eq!(keep("if(s[1])en(s[2])Go", "es(s[2])si(s[1])Ir"), None);
        assert_eq!(keep("if(s[1])Go", "si(s[2])Ir"), None);
        // A repaired option still may not gain a condition.
        assert_eq!(keep("if(s[1])Go", "si(s[1])Ir if(x)"), None);
        // Nothing left after the prefix while the source has text: refuse.
        assert_eq!(keep("if(s[1])Go", "si(s[1])"), None);
        // A space between the renamed keyword and its condition goes too.
        assert_eq!(
            keep("if(s[1]) Go", "si (s[1]) Ir"),
            Some("if(s[1]) Ir".into())
        );
        assert_eq!(
            keep("if(s[1])en(v[2]>0)Go", " Si(s[1]) es (v[2]>0)  Ir"),
            Some("if(s[1])en(v[2]>0)Ir".into())
        );
        // Options without conditions are untouched.
        assert_eq!(keep("Go", "Ir"), Some("Ir".into()));
    }

    #[test]
    fn test_choice_condition_repair_restores_trailing_conditions() {
        // Real games also put the condition after the option's text:
        // `情報 en(s[12])` (RJ01624729, four pages) and `English if(v[72]>=1)`
        // (Haramase Island). A renamed keyword there gets the source's
        // conditions back, after the translated text.
        let keep = |source: &str, translation: &str| {
            choice_translation_keeping_conditions(source, translation).map(|t| t.into_owned())
        };
        assert_eq!(
            keep("情報 en(s[12])", "Información es(s[12])"),
            Some("Información en(s[12])".into())
        );
        assert_eq!(
            keep("English if(v[72]>=1)", "Inglés wenn(v[72]>=1) "),
            Some("Inglés if(v[72]>=1)".into())
        );
        assert_eq!(
            keep("Go if(s[1])en(s[2])", "Ir si(s[1]) es(s[2])"),
            Some("Ir if(s[1])en(s[2])".into())
        );
        assert_eq!(
            keep("Go if(s[1])en(s[2])", "Ir si(s[1])es(s[2])"),
            Some("Ir if(s[1])en(s[2])".into())
        );
        // A dropped keyword loses no word, and a word followed by a space is
        // never taken for one: it stays text.
        assert_eq!(
            keep("Talk to her if(s[2])", "Hablar con ella (s[2])"),
            Some("Hablar con ella if(s[2])".into())
        );
        assert_eq!(
            keep("English if(v[72]>=1)", "Inglés si (v[72]>=1)"),
            Some("Inglés si if(v[72]>=1)".into())
        );
        // The documented limit: a short word glued to `(` is taken for the
        // keyword, because it has the shape of `es(` above.
        assert_eq!(
            keep("Talk to her if(s[2])", "Hablar con ella(s[2])"),
            Some("Hablar con if(s[2])".into())
        );
        // The same refusals as for leading conditions.
        assert_eq!(keep("Talk if(s[2])", "Hablar si(s[3])"), None);
        assert_eq!(keep("Talk if(s[2])", "Hablarsi(s[2])"), None);
        assert_eq!(keep("Talk if(s[2])", "si(s[2])"), None);
        assert_eq!(keep("Talk if(s[2])", "if(x) Hablar si(s[2])"), None);
        assert_eq!(keep("Go if(s[1])en(s[2])", "Ir es(s[2])si(s[1])"), None);
        assert_eq!(keep("Talk if(s[2])", "Hablar si(s[2])."), None);
        // A keyword that does not start a word, or is not ASCII, cannot be
        // told apart from the word before it: refuse rather than cut it.
        assert_eq!(keep("情報 en(s[12])", "Informaciónes(s[12])"), None);
        assert_eq!(keep("Lv.2 Skill if(s[3])", "Lv.2 技能如果(s[3])"), None);
        assert_eq!(keep("Talk if(s[2])", "พูด ถ้า(s[2])"), None);
        // Conditions on both sides of the text, inside it, or followed by
        // anything in the source are not guessed at.
        assert_eq!(
            keep("if(s[1])Talk en(s[2])", "si(s[1])Hablar es(s[2])"),
            None
        );
        assert_eq!(keep("Talk if(s[2]) now", "Hablar si(s[2]) ya"), None);
        assert_eq!(keep("Talk if(s[2]) ", "Hablar si(s[2])"), None);
    }

    #[test]
    fn test_choice_conditions_scan_long_text_in_one_pass() {
        // Each `if(` without a `)` used to rescan to the end of the line.
        assert!(choice_conditions(&"if(".repeat(400_000)).is_empty());
        let many = "if(a)".repeat(100_000) + "en(b)";
        let found = choice_conditions(&many);
        assert_eq!(found.len(), 100_001);
        assert_eq!(
            (found[100_000].keyword, found[100_000].condition),
            ("en", "b")
        );
    }

    #[test]
    fn test_choice_rewrap_cannot_complete_a_condition() {
        // A multi-line option is re-wrapped to its width, which joins lines:
        // `if(x` and `)` would meet on one line and the plugin would run `x`.
        let source = "Open the\nsecret door";
        let translation = "Abrir la puerta secreta if(x\n)";
        assert!(rewrap_to_source_width(source, translation).contains("if(x )"));
        let mut entry = StringEntry::new(
            "Map001.json#0#event_1#page_0#cmd_0#choice_0",
            source,
            "Map001.json".into(),
        );
        assert_eq!(
            RpgMakerMvPlugin::prepared_translation(&entry, translation),
            None
        );
        // Rows that are not options are re-wrapped as before.
        entry.id = "Map001.json#0#event_1#page_0#cmd_0".into();
        assert_eq!(
            RpgMakerMvPlugin::prepared_translation(&entry, translation),
            Some(rewrap_to_source_width(source, translation))
        );
    }

    /// A Direct revision rebuilds files from the originals: a refused option
    /// gets the game's own text back, not the previous run's broken one.
    #[test]
    fn test_revision_restores_the_game_option_when_a_choice_is_refused() {
        let game = tempfile::tempdir().unwrap();
        let backup = tempfile::tempdir().unwrap();
        let file = game.path().join("Map001.json");
        let saved = backup.path().join("Map001.json");
        let (original, prefix) = choice_fixture("Map001.json", &["if(s[1])Go", "Stay"]);
        fs::write(&saved, serde_json::to_vec(&original).unwrap()).unwrap();
        // The previous run wrote a renamed keyword: the option always shows.
        let (broken, _) = choice_fixture("Map001.json", &["si(s[1])Ir", "Stay"]);
        fs::write(&file, serde_json::to_vec(&broken).unwrap()).unwrap();
        let plugin = RpgMakerMvPlugin::new();
        let mut entries = plugin.extract(&saved).unwrap();
        for entry in &mut entries {
            entry.file_path = file.clone();
            if entry.id == format!("{prefix}#choice_0") {
                // Adds a condition: refused.
                entry.translation = Some("Ir if(x)".into());
            }
        }
        let originals = HashMap::from([(file.clone(), RevisionOriginal::capture(&saved).unwrap())]);
        let report = plugin
            .inject_revision(&file, &mut entries, &originals)
            .unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            injected_choices("Map001.json", &json),
            ["if(s[1])Go", "Stay"]
        );
        assert_eq!(report.skip_reasons.get("unsafe_controls"), Some(&1));
    }
}
