//! TyranoBuilder / TyranoScript scenario plugin — Experimental (synthetic fixtures).
//!
//! # Spec sources (do not invent transforms)
//! - Scenario parser (`parseScenario`, `makeTag`):
//!   https://raw.githubusercontent.com/ShikemokuMK/tyranoscript/master/tyrano/plugins/kag/kag.parser.js
//!   Line classes (after trim): `;` comment, `/*`/`*/` block comment (whole-line only),
//!   `#name` / `#name:face` → chara_ptext (speaker), `*label` / `*label|val` labels,
//!   `@tag …` full-line commands, else character-scan for inline `[tag]` + player text.
//! - Game layout (TyranoBuilder shipping tree; not re-fetched here):
//!   `data/scenario/*.ks` UTF-8 scenario scripts; engine assets under `tyrano/`.
//!   Desktop Electron packs use `app.asar` (see [`crate::tyrano_asar`]); inject rebuilds
//!   the asar in place with an exclusively owned backup and staged replacement.
//!   NW.js desktop packs use `package.nw` or a self-extracting `*.exe` with an
//!   appended ZIP (see [`crate::tyrano_nw`]).
//!
//! # Payload extraction
//! - Track comments and script/HTML bodies; scan quoted and nested tag brackets.
//! - Ordinary rich dialogue keeps protected inline controls. Known display
//!   attributes (`glink.text`, `chara_new.jname`, `ruby.text`) have separate
//!   value locators; text around those tags has independent span locators.
//!   On lines without dialogue, `ptext`/`mtext`/`tb_ptext_show` `text` and
//!   `dialog` `text`/`label_ok`/`label_cancel` are display attributes too, when
//!   they hold a letter (all of them are inserted as HTML).
//! - `#name` bare ASCII identifiers are emitted only with a capital, and only when
//!   no character of the game can have that id; non-identifier display names
//!   (e.g. `#表示名`) are emitted with tag `"speaker"` (name segment only; face after
//!   `:` is preserved on inject). A speaker whose name is a literal
//!   `[chara_new name=…]` id anywhere in the game (TyranoBuilder writes
//!   `name` == `jname`) is marked `tyrano_character_id` and keeps the id on
//!   injection: the engine shows the character's translated `jname` for it.
//!   A speaker the game computes (`#&f.name`, a macro's `#%who`) is offered
//!   with a note and kept as written on injection.
//! - Encoding: UTF-8 only; preserve BOM if the source file had one.
//!
//! Out of scope: `Config.tjs` string tables, dynamic parameter expressions,
//! JS/HTML translation, and real commercial game fixtures.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::archive_replace::{guard_target, note_backups, replace_files};
use crate::rpgmaker_mv::{is_hangul, is_wide};
use locust_core::backup::RevisionOriginal;
use locust_core::error::Result;
use locust_core::extraction::{Extraction, FormatPlugin, InjectionReport};
use locust_core::models::{OutputMode, StringEntry};
use locust_core::patch::GameLock;
use tracing::warn;

use crate::tyrano_asar::{self, AsarArchive};
use crate::tyrano_nw::{self, NwArchive};
use crate::util::parse_err;

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

pub struct TyranoPlugin;

impl TyranoPlugin {
    pub fn new() -> Self {
        Self
    }

    fn is_ks(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ks"))
            .unwrap_or(false)
    }

    fn root_dir(path: &Path) -> PathBuf {
        if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        }
    }

    /// Tyrano-like tree: `tyrano/` engine folder and/or `data/scenario/` layout.
    fn looks_like_tyrano(root: &Path) -> bool {
        root.join("tyrano").is_dir() || root.join("data").join("scenario").is_dir()
    }

    /// KAG3 also keeps its scripts in `data/scenario/`. Tyrano has none of these
    /// start files, and reads only UTF-8.
    fn is_unpacked_kirikiri(root: &Path) -> bool {
        let data = root.join("data");
        !root.join("tyrano").is_dir()
            && [root, data.as_path()].iter().any(|dir| {
                dir.join("startup.tjs").is_file()
                    || dir.join("system").join("Initialize.tjs").is_file()
            })
            && Self::find_scenario_ks(root).iter().any(|script| {
                std::fs::read(script).is_ok_and(|bytes| std::str::from_utf8(&bytes).is_err())
            })
    }

    fn scenario_dir(root: &Path) -> PathBuf {
        root.join("data").join("scenario")
    }

    /// Collect loose `.ks` under `data/scenario/` (preferred), else any `.ks` when
    /// a `tyrano/` engine folder marks the tree as Tyrano.
    fn find_scenario_ks(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let scenario = Self::scenario_dir(root);
        if scenario.is_dir() {
            collect_ks_under(&scenario, &mut out);
            return out;
        }
        if root.join("tyrano").is_dir() {
            // Engine present but no standard scenario dir — still search for loose .ks.
            collect_ks_under(root, &mut out);
            // Avoid pulling engine samples under tyrano/ if any; keep only non-tyrano paths.
            out.retain(|p| {
                p.strip_prefix(root)
                    .map(|rel| {
                        let s = rel.to_string_lossy().replace('\\', "/");
                        !s.starts_with("tyrano/")
                    })
                    .unwrap_or(true)
            });
        }
        out
    }

    /// `app.asar` at game root or under `resources/`.
    fn find_app_asars(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if root.is_file() {
            if is_app_asar(root) {
                out.push(root.to_path_buf());
            }
            return out;
        }
        if !root.is_dir() {
            return out;
        }
        for candidate in [
            root.join("app.asar"),
            root.join("resources").join("app.asar"),
        ] {
            if candidate.is_file() {
                out.push(candidate);
            }
        }
        out
    }

    fn has_app_asar(root: &Path) -> bool {
        !Self::find_app_asars(root).is_empty()
    }

    fn find_nw_containers(root: &Path) -> Vec<PathBuf> {
        tyrano_nw::find_nw_containers(root)
    }

    fn has_nw_container(root: &Path) -> bool {
        !Self::find_nw_containers(root).is_empty()
    }

    fn detect_path(path: &Path) -> bool {
        if path.is_file() {
            if is_app_asar(path) {
                return true;
            }
            if tyrano_nw::is_package_nw_name(path) && tyrano_nw::probe_eocd_present(path) {
                return true;
            }
            if tyrano_nw::is_exe_name(path) && tyrano_nw::probe_scenario_in_zip_tail(path) {
                return true;
            }
            // Single .ks only if it lives under …/data/scenario/
            if !Self::is_ks(path) {
                return false;
            }
            let parent = path.parent().unwrap_or(path);
            let is_scenario = parent
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("scenario"))
                .unwrap_or(false);
            if !is_scenario {
                return false;
            }
            // parent is scenario; grandparent should be data
            let data = parent.parent().unwrap_or(parent);
            return data
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("data"))
                .unwrap_or(false)
                && !data.parent().is_some_and(Self::is_unpacked_kirikiri);
        }
        if !path.is_dir() {
            return false;
        }
        if Self::is_unpacked_kirikiri(path) {
            return false;
        }
        // Prefer positive scenario .ks; also claim empty Tyrano trees so extract can
        // error loudly (and so KiriKiri never steals a bare tyrano/ shell).
        if !Self::find_scenario_ks(path).is_empty() {
            return true;
        }
        if Self::looks_like_tyrano(path) {
            return true;
        }
        // Electron pack: app.asar with scenario paths (and optional tyrano marker).
        if Self::has_app_asar(path) {
            for p in Self::find_app_asars(path) {
                if AsarArchive::peek_header_mentions_scenario(&p) {
                    return true;
                }
            }
            // Asar present + no header peek: still claim if tyrano/ exists beside it
            // (common desktop layout: resources/app.asar + resources/app.asar.unpacked/tyrano).
            if path.join("tyrano").is_dir()
                || path
                    .join("resources")
                    .join("app.asar.unpacked")
                    .join("tyrano")
                    .is_dir()
            {
                return true;
            }
        }
        // NW.js: package.nw or top-level exe with appended scenario ZIP.
        if Self::has_nw_container(path) {
            return true;
        }
        false
    }
}

fn is_app_asar(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.eq_ignore_ascii_case("app.asar"))
        .unwrap_or(false)
}

impl Default for TyranoPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn collect_ks_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in walkdir::WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(crate::discovery::is_game_entry)
        .filter_map(|e| e.ok())
    {
        let p = entry.path();
        if p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("ks"))
                .unwrap_or(false)
        {
            out.push(p.to_path_buf());
        }
    }
    out.sort();
}

// ─── Decode / encode (UTF-8, optional BOM) ─────────────────────────────────

#[derive(Clone, Debug)]
struct DecodedKs {
    text: String,
    had_bom: bool,
}

fn decode_ks_utf8(bytes: &[u8], file_label: &str) -> Result<DecodedKs> {
    let (had_bom, body) = if bytes.starts_with(UTF8_BOM) {
        (true, &bytes[UTF8_BOM.len()..])
    } else {
        (false, bytes)
    };
    let text = std::str::from_utf8(body).map_err(|_| {
        parse_err(
            file_label,
            "scenario .ks is not valid UTF-8 (TyranoBuilder ships UTF-8; re-export or unpack first)",
        )
    })?;
    Ok(DecodedKs {
        text: text.to_string(),
        had_bom,
    })
}

fn encode_ks_utf8(decoded: &DecodedKs) -> Vec<u8> {
    let mut out = Vec::with_capacity(decoded.text.len() + 3);
    if decoded.had_bom {
        out.extend_from_slice(UTF8_BOM);
    }
    out.extend_from_slice(decoded.text.as_bytes());
    out
}

// ─── Line classification (kag.parser.js parseScenario) ─────────────────────

/// Bare Tyrano chara id: ASCII identifier used as `#akane` / `#akane:happy`.
fn is_bare_identifier(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `#name` / `#name:face` → display name to extract, or None if bare id / empty.
fn speaker_display_name(line: &str) -> Option<&str> {
    let t = line.trim();
    if !t.starts_with('#') {
        return None;
    }
    let rest = t[1..].trim();
    if rest.is_empty() {
        return None;
    }
    let name = rest.split(':').next().unwrap_or("").trim();
    if name.is_empty() || is_bare_identifier(name) {
        return None;
    }
    Some(name)
}

/// `#Alice`: may be the id of a character, or a name that the game shows as it
/// is. Ids are lower case in the templates, so only a capital makes it a name.
fn is_plain_name(name: &str) -> bool {
    is_bare_identifier(name) && name.starts_with(|c: char| c.is_ascii_uppercase())
}

/// Lines with such a speaker, by number.
fn plain_name_lines(text: &str) -> HashSet<usize> {
    text.split('\n')
        .enumerate()
        .filter(|(_, line)| speaker_range(line).is_some_and(|range| is_plain_name(&line[range])))
        .map(|(index, _)| index + 1)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineKind {
    Skip,
    Text,
    Speaker,
}

#[derive(Debug)]
struct KsTag<'a> {
    range: Range<usize>,
    name: &'a str,
    body: Range<usize>,
}

/// parseScenario counts nested brackets and all three quote styles. Its tag
/// scanner does NOT treat backslashes inside quotes as quote escapes.
fn tag_end(line: &str, start: usize) -> Option<usize> {
    let mut depth = 0;
    let mut quote = None;
    for (offset, c) in line[start..].char_indices() {
        match c {
            '\'' | '"' | '`' if quote == Some(c) => quote = None,
            '\'' | '"' | '`' if quote.is_none() => quote = Some(c),
            '[' if quote.is_none() => depth += 1,
            ']' if quote.is_none() => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn ks_tag(line: &str, range: Range<usize>, body: Range<usize>) -> KsTag<'_> {
    // makeTag delimits the tag name with a literal space (not arbitrary WS).
    let name = line[body.clone()]
        .trim_start_matches(' ')
        .split(' ')
        .next()
        .unwrap_or("");
    KsTag { range, name, body }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ScanState {
    comment: bool,
    script: bool,
    html: bool,
}

struct KsLine<'a> {
    kind: LineKind,
    tags: Vec<KsTag<'a>>,
    text: Vec<Range<usize>>,
    split: bool,
}

fn scan_line<'a>(line: &'a str, state: &mut ScanState) -> KsLine<'a> {
    let t = line.trim();
    let start = line.len() - line.trim_start().len();
    let end = line.trim_end().len();
    let mut out = KsLine {
        kind: LineKind::Skip,
        tags: Vec::new(),
        text: Vec::new(),
        split: false,
    };
    // This deliberately mirrors the runtime's substring reset, before comments
    // or line-prefix dispatch, rather than inventing a JavaScript parser.
    if t.contains("endscript") {
        state.script = false;
    }
    if state.comment {
        if t == "*/" {
            state.comment = false;
        }
        return out;
    }
    if t == "/*" {
        state.comment = true;
        return out;
    }
    if t.is_empty() || t.starts_with(';') || t.starts_with('*') || t == "*/" {
        return out;
    }
    if t.starts_with('#') {
        if !state.script && !state.html && speaker_display_name(line).is_some() {
            out.kind = LineKind::Speaker;
        }
        return out;
    }
    if t.starts_with('@') {
        let tag = ks_tag(line, start..end, start + 1..end);
        match tag.name {
            "iscript" => state.script = true,
            "endscript" => state.script = false,
            "html" => state.html = true,
            "endhtml" => state.html = false,
            _ if !state.script && !state.html => out.tags.push(tag),
            _ => {}
        }
        return out;
    }
    if state.script {
        return out;
    }
    let mut pos = start;
    let mut text_start = start;
    while pos < end {
        match line.as_bytes()[pos] {
            b'\\' => {
                pos += 1;
                if pos < end {
                    pos += line[pos..].chars().next().unwrap().len_utf8();
                }
            }
            b'[' => {
                if !state.html && text_start < pos {
                    out.text.push(text_start..pos);
                }
                let Some(close) = tag_end(line, pos) else {
                    // The runtime compensates malformed tags; they are never
                    // safe translation targets. Keep only earlier free text.
                    out.split = true;
                    break;
                };
                let tag = ks_tag(line, pos..close, pos + 1..close - 1);
                match tag.name {
                    "iscript" if !state.html => {
                        state.script = true;
                        out.split = true;
                        break;
                    }
                    "html" => {
                        state.html = true;
                        out.split = true;
                    }
                    "endhtml" => {
                        state.html = false;
                        out.split = true;
                    }
                    _ if !state.html => out.tags.push(tag),
                    _ => {}
                }
                pos = close;
                text_start = pos;
            }
            _ => pos += line[pos..].chars().next().unwrap().len_utf8(),
        }
    }
    if pos >= end && !state.html && text_start < end {
        out.text.push(text_start..end);
    }
    out.text.retain(|r| !line[r.clone()].trim().is_empty());
    if !out.text.is_empty() {
        out.kind = LineKind::Text;
    }
    out
}

#[cfg(test)]
fn classify_lines(text: &str) -> Vec<LineKind> {
    let mut state = ScanState::default();
    text.split('\n')
        .map(|line| scan_line(line, &mut state).kind)
        .collect()
}

fn speaker_range(line: &str) -> Option<Range<usize>> {
    let t = line.trim_start().strip_prefix('#')?;
    let name = t.split(':').next()?.trim();
    if name.is_empty() {
        return None;
    }
    let start = name.as_ptr() as usize - line.as_ptr() as usize;
    Some(start..start + name.len())
}

#[cfg(test)]
fn rebuild_speaker_line(original: &str, new_name: &str) -> String {
    let mut out = original.to_string();
    out.replace_range(speaker_range(original).unwrap(), new_name);
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SlotKind {
    Dialogue,
    Text,
    Speaker,
    Attribute(Option<char>),
}

#[derive(Debug)]
struct KsSlot {
    locator: String,
    range: Range<usize>,
    kind: SlotKind,
    // A fragment can change line-prefix dispatch or consume an adjacent tag.
    // Keep its original line and incoming scanner state for contextual checks.
    line_range: Range<usize>,
    scan_state: ScanState,
    // Every byte outside the selected values on this line, including controls,
    // spacing, targets, storage and quotes. Independent of value lengths.
    guard: Vec<String>,
    // A visible text value (see `display_attributes`): offered for translation
    // only when it holds a letter. The slot exists either way, so a
    // translation without letters keeps a Direct revision aligned.
    letters_only: bool,
    // The `#name` in force on this line. A bare character id is not display
    // text, so it has no row of its own; it still says who is speaking.
    speaker: Option<String>,
}

/// Only these runtime handlers expose the named parameters as display text.
/// Dynamic entities, escapes, duplicate parameters and malformed values are
/// deliberately not writable literal slots.
/// The display attributes of `tag`, with whether each is one of the visible
/// text keys (`ptext`/`mtext`/`tb_ptext_show` text, `dialog` text and labels).
fn display_attributes<'t>(
    line: &'t str,
    tag: &'t KsTag<'_>,
) -> impl Iterator<Item = (Range<usize>, Option<char>, &'static str, bool)> + 't {
    let (keys, visible_text): (&'static [&'static str], bool) = match tag.name {
        "glink" | "ruby" => (&["text"], false),
        "chara_new" => (&["jname"], false),
        // TyranoBuilder's `tb_ptext_show` macro forwards `text` to them.
        "ptext" | "mtext" | "tb_ptext_show" => (&["text"], true),
        "dialog" => (&["text", "label_ok", "label_cancel"], true),
        _ => (&[], false),
    };
    keys.iter().filter_map(move |&key| {
        let (range, quote) = tag_attribute(line, tag, key)?;
        Some((range, quote, key, visible_text))
    })
}

/// Whether `value` has a letter outside HTML entities (`&nbsp;`) and tags
/// (`<b>`): these parameters are inserted as HTML.
fn has_letters(value: &str) -> bool {
    let mut rest = value;
    while let Some(start) = rest.find(|c: char| c.is_alphabetic() || c == '&' || c == '<') {
        let tail = &rest[start..];
        let markup = if let Some(body) = tail.strip_prefix('&') {
            body.find(';')
                .filter(|&end| {
                    body[..end]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '#')
                })
                .map(|end| end + 2)
        } else if let Some(body) = tail.strip_prefix('<') {
            // `<` opens a tag only before a letter, `/` or `!`, as in HTML.
            body.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!')
                .then(|| tail.find('>').map(|end| end + 1))
                .flatten()
        } else {
            return true;
        };
        rest = &tail[markup.unwrap_or(1)..];
    }
    false
}

/// The literal value of `key` in `tag`: `None` when it is missing, given
/// twice, dynamic (`&…`, `%…`) or malformed.
fn tag_attribute(line: &str, tag: &KsTag<'_>, key: &str) -> Option<(Range<usize>, Option<char>)> {
    let bytes = line.as_bytes();
    let mut pos = tag.body.start;
    while pos < tag.body.end && bytes[pos] == b' ' {
        pos += 1;
    }
    pos += tag.name.len();
    let mut found = None;
    while pos < tag.body.end {
        while pos < tag.body.end && bytes[pos] == b' ' {
            pos += 1;
        }
        let begin = pos;
        while pos < tag.body.end && !matches!(bytes[pos], b' ' | b'=') {
            pos += 1;
        }
        let name = &line[begin..pos];
        while pos < tag.body.end && bytes[pos] == b' ' {
            pos += 1;
        }
        if pos == tag.body.end {
            break;
        }
        if bytes[pos] != b'=' {
            continue;
        }
        pos += 1;
        while pos < tag.body.end && bytes[pos] == b' ' {
            pos += 1;
        }
        if pos == tag.body.end {
            break;
        }
        let quote = match bytes[pos] {
            b'\'' | b'"' | b'`' => {
                let q = bytes[pos] as char;
                pos += 1;
                Some(q)
            }
            _ => None,
        };
        let begin = pos;
        let stop = quote.unwrap_or(' ') as u8;
        while pos < tag.body.end && bytes[pos] != stop {
            pos += 1;
        }
        if quote.is_some() && pos == tag.body.end {
            return None;
        }
        let range = begin..pos;
        if name == key {
            if found.is_some() {
                return None;
            }
            let value = &line[range.clone()];
            if !literal_attribute(value) {
                return None;
            }
            found = Some((range, quote));
        }
        if quote.is_some() {
            pos += 1;
        }
    }
    found
}

fn literal_attribute(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && !value.starts_with(['&', '%'])
        && value != "undefined"
        && !value.contains(['\\', '\r', '\n', '\t'])
}

fn scenario_slots_with_state(text: &str, state: ScanState) -> Vec<KsSlot> {
    scenario_slots_keeping_speakers(text, state, &HashSet::new())
}

/// Line numbers named by speaker-row locators (the part of a row id after
/// `#`: `12` -> 12).
fn speaker_line_numbers<'a>(locators: impl Iterator<Item = &'a str>) -> HashSet<usize> {
    locators
        .filter_map(|locator| locator.parse().ok())
        .collect()
}

/// [`scenario_slots_with_state`], where a `#name` line at one of
/// `speaker_lines` stays a speaker slot even when its name now reads like a
/// character id: an earlier injection may have written one (`#あかね` became
/// `#Akane`), and later injections must still find it.
fn scenario_slots_keeping_speakers(
    text: &str,
    mut state: ScanState,
    speaker_lines: &HashSet<usize>,
) -> Vec<KsSlot> {
    let mut slots = Vec::new();
    let mut offset = 0;
    let mut speaker: Option<String> = None;
    for (idx, physical) in text.split_inclusive('\n').enumerate() {
        let line = physical.strip_suffix('\n').unwrap_or(physical);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let scan_state = state.clone();
        if scan_state == ScanState::default() {
            // `#` alone returns to narration; `#name:face` keeps the name.
            if let Some(rest) = line.trim().strip_prefix('#') {
                let name = rest.split(':').next().unwrap_or("").trim();
                speaker = (!name.is_empty()).then(|| name.to_owned());
            }
        }
        let scan = scan_line(line, &mut state);
        let line_no = idx + 1;
        let first_slot = slots.len();
        let kept_speaker = scan.kind == LineKind::Skip
            && scan_state == ScanState::default()
            && speaker_lines.contains(&line_no)
            && line.trim_start().starts_with('#')
            && speaker_range(line).is_some();
        if scan.kind == LineKind::Speaker || kept_speaker {
            slots.push(KsSlot {
                locator: line_no.to_string(),
                range: speaker_range(line).unwrap(),
                kind: SlotKind::Speaker,
                line_range: offset..offset + line.len(),
                scan_state: scan_state.clone(),
                guard: Vec::new(),
                speaker: speaker.clone(),
                letters_only: false,
            });
        } else {
            let mut attributes = Vec::new();
            let found: Vec<_> = scan
                .tags
                .iter()
                .enumerate()
                .flat_map(|(tag_no, tag)| display_attributes(line, tag).map(move |a| (tag_no, a)))
                .collect();
            // Visible text keys only join lines that had no slot before: on a
            // dialogue line one would split it into text parts, and next to
            // another attribute it would change that row's guard. Either way
            // rows saved by earlier versions would stop matching.
            let alone = scan.kind != LineKind::Text && found.iter().all(|(_, a)| a.3);
            for (tag_no, (range, quote, name, visible_text)) in found {
                if visible_text && !alone {
                    continue;
                }
                attributes.push(KsSlot {
                    locator: format!("{line_no}:attr:{tag_no}:{name}"),
                    range,
                    kind: SlotKind::Attribute(quote),
                    line_range: offset..offset + line.len(),
                    scan_state: scan_state.clone(),
                    guard: Vec::new(),
                    speaker: speaker.clone(),
                    letters_only: visible_text,
                });
            }
            if scan.kind == LineKind::Text {
                if attributes.is_empty() && !scan.split {
                    slots.push(KsSlot {
                        locator: line_no.to_string(),
                        range: 0..line.len(),
                        kind: SlotKind::Dialogue,
                        line_range: offset..offset + line.len(),
                        scan_state: scan_state.clone(),
                        guard: Vec::new(),
                        speaker: speaker.clone(),
                        letters_only: false,
                    });
                } else {
                    for (part, range) in scan.text.into_iter().enumerate() {
                        slots.push(KsSlot {
                            locator: format!("{line_no}:text:{part}"),
                            range,
                            kind: SlotKind::Text,
                            line_range: offset..offset + line.len(),
                            scan_state: scan_state.clone(),
                            guard: Vec::new(),
                            speaker: speaker.clone(),
                            letters_only: false,
                        });
                    }
                }
            }
            slots.extend(attributes);
        }
        let line_slots = &mut slots[first_slot..];
        line_slots.sort_by_key(|s| s.range.start);
        let mut guard = Vec::new();
        let mut end = 0;
        for slot in line_slots.iter() {
            guard.push(line[end..slot.range.start].to_string());
            end = slot.range.end;
        }
        guard.push(line[end..].to_string());
        for slot in line_slots {
            slot.range.start += offset;
            slot.range.end += offset;
            slot.guard = guard.clone();
        }
        offset += physical.len();
    }
    slots
}

/// Metadata on a speaker row whose name is a `[chara_new name=…]` id: the
/// line keeps that id on injection (see [`apply_ks_translations_with_report`]).
const CHARACTER_ID_METADATA: &str = "tyrano_character_id";

/// A `#&f.name` speaker is evaluated as script and a `#%name` one, inside a
/// macro, is the macro's parameter: the game computes the name. A `%` name
/// counts everywhere on purpose: engines before master read it literally
/// outside a macro, but such a name is unlikely and keeping it is safe, as
/// [`literal_attribute`] does for attributes.
fn dynamic_speaker(name: &str) -> bool {
    name.trim_start().starts_with(['&', '%'])
}

/// Shown with a dynamic speaker row in the editor.
const DYNAMIC_SPEAKER_CONTEXT: &str = "Expression: the game computes this speaker name \
    (for example one the player chose), so injection keeps it as written.";

/// Shown with such a row in the editor.
const CHARACTER_ID_CONTEXT: &str = "Character id: once the character is defined, the game \
    shows its [chara_new] jname for this speaker, so injection normally keeps the id. \
    Translate the jname.";

/// Stands for the ids that the game computes (`[chara_new name=%name]`), and
/// before a name marks one that has a voice, which need not be a character.
const COMPUTED_ID: &str = "%";

/// The literal `[chara_new name=…]` ids a scenario defines.
fn character_ids(bytes: &[u8], rel: &str) -> Vec<String> {
    let Ok(decoded) = decode_ks_utf8(bytes, rel) else {
        return Vec::new();
    };
    let mut state = ScanState::default();
    let mut ids = Vec::new();
    for physical in decoded.text.split('\n') {
        let line = physical.strip_suffix('\r').unwrap_or(physical);
        for tag in scan_line(line, &mut state).tags {
            // Voices go by the name in the line, with a character or without.
            if tag.name == "voconfig" {
                let name = tag_attribute(line, &tag, "name");
                ids.extend(name.map(|(range, _)| format!("{COMPUTED_ID}{}", &line[range])));
            }
            if tag.name == "chara_new" {
                ids.push(match tag_attribute(line, &tag, "name") {
                    Some((range, _)) => line[range].to_string(),
                    None => COMPUTED_ID.to_string(),
                });
            }
        }
    }
    ids
}

/// Marks the speaker rows injection keeps as written. A dynamic speaker (see
/// [`dynamic_speaker`]) gets a note, and that wins over a character id.
/// A `#name` speaker that is a character id resolves through it, and the
/// engine shows that character's `jname` rather than the line's text
/// (`kag.tag_ext.js` chara_ptext: `jcharas[name]`, then `charas[name]`, then
/// `updatePText(cpm.jname)`). TyranoBuilder writes `name` == `jname`.
fn mark_kept_speakers(entries: &mut [StringEntry], ids: &HashSet<String>) {
    for entry in entries {
        if entry.tags.iter().any(|tag| tag == "speaker") && dynamic_speaker(&entry.source) {
            entry.context = Some(DYNAMIC_SPEAKER_CONTEXT.into());
        } else if entry.tags.iter().any(|tag| tag == "speaker") && ids.contains(&entry.source) {
            let id = serde_json::json!(entry.source);
            entry.metadata.insert(CHARACTER_ID_METADATA.into(), id);
            entry.context = Some(CHARACTER_ID_CONTEXT.into());
        }
    }
}

/// Drops the speaker rows with a plain English name that is the id of a
/// character: the engine shows the `jname` of the character, and a translated
/// line would no longer find it.
fn drop_character_names(entries: &mut Vec<StringEntry>, ids: &HashSet<String>) {
    let is_speaker = |entry: &StringEntry| entry.tags.iter().any(|tag| tag == "speaker");
    if !entries
        .iter()
        .any(|entry| is_speaker(entry) && is_plain_name(&entry.source))
    {
        return;
    }
    let known: HashSet<String> = ids
        .iter()
        .map(|id| id.trim_start_matches(COMPUTED_ID).to_lowercase())
        .collect();
    let computed = ids.contains(COMPUTED_ID);
    entries.retain(|entry| {
        !is_speaker(entry)
            || !is_plain_name(&entry.source)
            || !(computed || known.contains(&entry.source.to_lowercase()))
    });
}

fn entries_from_ks_bytes(bytes: &[u8], rel: &str, file_path: PathBuf) -> Result<Vec<StringEntry>> {
    let decoded = decode_ks_utf8(bytes, rel)?;
    let names = plain_name_lines(&decoded.text);
    let slots = scenario_slots_keeping_speakers(&decoded.text, ScanState::default(), &names);
    Ok(slots
        .into_iter()
        // Counters and positions (`overwrite=true` scores) are not text.
        .filter(|slot| !slot.letters_only || has_letters(&decoded.text[slot.range.clone()]))
        .map(|slot| {
            let mut entry = StringEntry::new(
                format!("{rel}#{}", slot.locator),
                &decoded.text[slot.range],
                file_path.clone(),
            );
            entry.tags.push(
                match slot.kind {
                    SlotKind::Speaker => "speaker",
                    SlotKind::Attribute(_) => "display_attribute",
                    _ => "dialogue",
                }
                .into(),
            );
            entry
                .metadata
                .insert("tyrano_guard".into(), serde_json::json!(slot.guard));
            if let (SlotKind::Dialogue | SlotKind::Text, Some(speaker)) = (slot.kind, slot.speaker)
            {
                entry
                    .metadata
                    .insert("speaker".into(), serde_json::json!(speaker));
            }
            entry
        })
        .collect())
}

fn slot_matches(entry: &StringEntry, slot: &KsSlot, text: &str) -> bool {
    entry.source == text[slot.range.clone()]
        && entry.metadata.get("tyrano_guard").is_none_or(|guard| *guard == serde_json::json!(slot.guard))
        // Legacy whole-line rows are supported only where the parser still
        // finds one unambiguous whole-line dialogue or literal speaker.
        && (entry.metadata.contains_key("tyrano_guard") || !slot.locator.contains(':'))
}

/// True when `new` differs from `old` only inside slot values, plus quotes a
/// previous injection wrapped around bare attribute values.
fn revision_aligned(old: &str, old_slots: &[KsSlot], new: &str, new_slots: &[KsSlot]) -> bool {
    if old_slots.len() != new_slots.len() {
        return false;
    }
    let (mut old_end, mut new_end) = (0, 0);
    let mut opened: Option<char> = None;
    for (a, b) in old_slots.iter().zip(new_slots) {
        let added = match (&a.kind, &b.kind) {
            (SlotKind::Attribute(None), SlotKind::Attribute(Some(q))) => Some(*q),
            (x, y) if x == y => None,
            _ => return false,
        };
        let mut between = &new[new_end..b.range.start];
        if let Some(q) = opened.take() {
            let Some(rest) = between.strip_prefix(q) else {
                return false;
            };
            between = rest;
        }
        if let Some(q) = added {
            let Some(rest) = between.strip_suffix(q) else {
                return false;
            };
            between = rest;
        }
        if a.locator != b.locator
            || old[old_end..a.range.start] != *between
            || (a.kind == SlotKind::Dialogue
                && !preserved_tags(&old[a.range.clone()], &new[b.range.clone()]))
        {
            return false;
        }
        opened = added;
        old_end = a.range.end;
        new_end = b.range.end;
    }
    let mut tail = &new[new_end..];
    if let Some(q) = opened {
        let Some(rest) = tail.strip_prefix(q) else {
            return false;
        };
        tail = rest;
    }
    old[old_end..] == *tail
}

fn prepare_ks_revision<'a>(
    original: &[u8],
    current: &[u8],
    label: &str,
    entries: impl Iterator<Item = &'a mut StringEntry>,
) -> Result<()> {
    let old = decode_ks_utf8(original, label)?;
    let new = decode_ks_utf8(current, label)?;
    let mut names = plain_name_lines(&old.text);
    names.extend(plain_name_lines(&new.text));
    let old_slots = scenario_slots_keeping_speakers(&old.text, ScanState::default(), &names);
    let kept = speaker_line_numbers(
        old_slots
            .iter()
            .filter(|slot| slot.kind == SlotKind::Speaker)
            .map(|slot| slot.locator.as_str()),
    );
    let new_slots = scenario_slots_keeping_speakers(&new.text, ScanState::default(), &kept);
    if old.had_bom != new.had_bom || !revision_aligned(&old.text, &old_slots, &new.text, &new_slots)
    {
        return Ok(());
    }
    let index: HashMap<_, _> = old_slots
        .iter()
        .zip(&new_slots)
        .map(|(a, b)| (a.locator.as_str(), (a, b)))
        .collect();
    for entry in entries {
        let Some((_, locator)) = entry.id.rsplit_once('#') else {
            continue;
        };
        let Some((a, b)) = index.get(locator) else {
            continue;
        };
        if !slot_matches(entry, b, &new.text) && slot_matches(entry, a, &old.text) {
            entry.source = new.text[b.range.clone()].to_string();
            // Bare attributes may have gained quotes. Alignment proved that
            // nothing else changed in the guards or between scenario slots.
            if entry.metadata.contains_key("tyrano_guard") {
                entry
                    .metadata
                    .insert("tyrano_guard".into(), serde_json::json!(b.guard));
            }
        }
    }
    Ok(())
}

/// Tags after which the text goes on in the same place. A game can define others,
/// and most of the rest start a new line or page.
const TAGS_INSIDE_TEXT: [&str; 7] = [
    "l",
    "font",
    "resetfont",
    "delay",
    "resetdelay",
    "wait",
    "playse",
];

fn has_word_spaces(c: char) -> bool {
    let without =
        matches!(c, '\u{0e00}'..='\u{0eff}' | '\u{1000}'..='\u{109f}' | '\u{1780}'..='\u{17ff}');
    c.is_alphanumeric() && !without && (is_hangul(c) || !is_wide(c))
}

/// The engine trims each line and shows the next one after it without a space.
/// Japanese needs none. In other languages the last word of a line and the first
/// of the next one would be one word, so the lines in `edited` get the `_` that
/// tells the engine to keep the space after it.
fn keep_spaces_between_lines(text: &str, edited: &HashSet<usize>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut state = ScanState::default();
    let mut previous: Option<char> = None;
    for (index, physical) in text.split_inclusive('\n').enumerate() {
        let line = physical.trim_end_matches(['\r', '\n']);
        let shown = line.trim();
        let ignored = state == ScanState::default() && (shown.is_empty() || shown.starts_with(';'));
        let scan = scan_line(line, &mut state);
        if ignored {
            out.push_str(physical);
            continue;
        }
        let start = line.len() - line.trim_start().len();
        let joins = previous.is_some_and(|c| has_word_spaces(c) || ".,;:!?…)»”’\"'".contains(c))
            && scan.text.first().is_some_and(|range| range.start == start)
            && shown.starts_with(|c: char| has_word_spaces(c) || "¿¡(«“‘\"'".contains(c))
            && (shown.chars().find(|c| c.is_alphabetic())).is_none_or(has_word_spaces);
        if joins && edited.contains(&(index + 1)) {
            out.push_str(&line[..start]);
            out.push_str("_ ");
            out.push_str(&physical[start..]);
        } else {
            out.push_str(physical);
        }
        previous = scan
            .text
            .last()
            .filter(|range| {
                let mut after = scan.tags.iter().filter(|tag| tag.range.start >= range.end);
                !scan.split && after.all(|tag| TAGS_INSIDE_TEXT.contains(&tag.name))
            })
            .and_then(|range| line[range.clone()].trim_end().chars().next_back());
    }
    out
}

fn preserved_tags(source: &str, translation: &str) -> bool {
    let old = scan_line(source, &mut ScanState::default());
    let new = scan_line(translation, &mut ScanState::default());
    !new.split
        && old
            .tags
            .iter()
            .map(|t| &source[t.range.clone()])
            .eq(new.tags.iter().map(|t| &translation[t.range.clone()]))
}

/// The quote an unquoted attribute value must gain so the engine reads the
/// whole translation as one value: `Ok(None)` when it can stay bare, `Err`
/// when no quote style can hold it. Backticks are avoided because engines
/// older than V515 do not parse them; `"`/`'` keep inner spaces under the
/// default `KeepSpaceInParameterValue = 2`.
fn bare_attribute_quote(translation: &str) -> std::result::Result<Option<char>, ()> {
    if !translation
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '[' | ']' | '\'' | '"' | '`' | '='))
    {
        return Ok(None);
    }
    ['"', '\'']
        .into_iter()
        .find(|q| !translation.contains(*q))
        .map(Some)
        .ok_or(())
}

/// `quote` ends the value of an attribute, and the engine knows no escape for
/// it: the typographic one reads the same.
fn typographic_quotes(translation: &str, quote: char) -> String {
    let (opening, closing) = match quote {
        '"' => ('“', '”'),
        _ => ('‘', '’'),
    };
    let mut before = None;
    let mut out = String::with_capacity(translation.len());
    for c in translation.chars() {
        let opens = before.is_none_or(|b: char| b.is_whitespace() || "([{¿¡—«“‘\"'".contains(b));
        out.push(match c == quote {
            true if opens => opening,
            true => closing,
            false => c,
        });
        before = Some(c);
    }
    out
}

/// Re-scan the complete line from its original state: checking the translated
/// fragment alone misses prefix dispatch, whitespace-only text and escaped tags.
fn fragment_structure_preserved(text: &str, slot: &KsSlot, translation: &str) -> bool {
    let line = &text[slot.line_range.clone()];
    let mut rebuilt = line.to_string();
    rebuilt.replace_range(
        slot.range.start - slot.line_range.start..slot.range.end - slot.line_range.start,
        translation,
    );
    let mut old_state = slot.scan_state.clone();
    let mut new_state = slot.scan_state.clone();
    let old = scan_line(line, &mut old_state);
    let new = scan_line(&rebuilt, &mut new_state);
    old.kind == new.kind
        && old.split == new.split
        && old_state == new_state
        && revision_aligned(
            line,
            &scenario_slots_with_state(line, slot.scan_state.clone()),
            &rebuilt,
            &scenario_slots_with_state(&rebuilt, slot.scan_state.clone()),
        )
}

fn safe_replacement(slot: &KsSlot, text: &str, translation: &str) -> bool {
    if translation.is_empty() || translation.contains(['\r', '\n', '\0']) {
        return false;
    }
    match slot.kind {
        SlotKind::Attribute(quote) => {
            literal_attribute(translation)
                && match quote {
                    Some(q) => !translation.contains(q),
                    None => bare_attribute_quote(translation).is_ok(),
                }
        }
        // `&…` is evaluated as script and `%…` read as a macro parameter.
        SlotKind::Speaker => {
            !translation.contains(':')
                && !translation.trim().is_empty()
                && !translation.trim_start().starts_with(['&', '%'])
        }
        SlotKind::Text => {
            !translation.contains('[') && fragment_structure_preserved(text, slot, translation)
        }
        SlotKind::Dialogue => {
            scan_line(translation, &mut ScanState::default()).kind == LineKind::Text
                && preserved_tags(&text[slot.range.clone()], translation)
        }
    }
}

fn empty_injection_report() -> InjectionReport {
    InjectionReport {
        skip_reasons: Default::default(),
        files_modified: 0,
        strings_written: 0,
        strings_skipped: 0,
        warnings: Vec::new(),
        files_written: Vec::new(),
    }
}

#[cfg(test)]
fn apply_ks_translations(
    bytes: &[u8],
    label: &str,
    file_entries: &[&StringEntry],
) -> Result<Option<(Vec<u8>, usize, usize)>> {
    apply_ks_translations_with_report(
        bytes,
        label,
        file_entries,
        false,
        &mut empty_injection_report(),
    )
}

const KAG_PARSER_JS: &str = "tyrano/plugins/kag/kag.parser.js";
const KAG_JS: &str = "tyrano/plugins/kag/kag.js";
const CONFIG_TJS: &str = "data/system/Config.tjs";

/// Whether the game's engine deletes the spaces inside a quoted tag
/// parameter. Engines before V515 delete every one (`kag.parser.js` makeTag:
/// `//空白削除。カンマの中の場合 if(c ==" "){ c =""; }`), so a translated
/// `[glink text="Yes, I'll go"]` reads `Yes,I'llgo`. V515+ keeps them unless
/// `Config.tjs` sets `KeepSpaceInParameterValue = 1`.
///
/// The parser that keeps them is the one that reads that setting, so its name
/// in `kag.parser.js` (a property access, kept by minifiers) decides first.
/// Without that file the version in `kag.js` decides
/// (`tyrano.plugin.kag = { version: 520,`; the v514 tag still says 500), and
/// without either, a `KeepSpaceInParameterValue` line in `Config.tjs`, which
/// only V515+ templates ship. When none of them can be read the engine is
/// taken to delete them: the `&nbsp;` written then reads as a space on every
/// version, except in a V515+ text area drawn one character at a time (a
/// stroke edge), which shows the entity as typed.
fn engine_strips_parameter_spaces(
    parser_js: Option<&[u8]>,
    kag_js: Option<&[u8]>,
    config_tjs: Option<&[u8]>,
) -> bool {
    let level = config_tjs.and_then(|c| config_value(c, "KeepSpaceInParameterValue"));
    let keeps_spaces_by_default = match (parser_js, kag_js.and_then(kag_version)) {
        (Some(parser), _) => String::from_utf8_lossy(parser).contains("KeepSpaceInParameterValue"),
        (None, Some(version)) => version >= 515,
        (None, None) => level.is_some(),
    };
    !keeps_spaces_by_default || level.as_deref() == Some("1")
}

/// `version: NNN` of the `tyrano.plugin.kag` object (`version:450` in v460),
/// never `game_version`.
fn kag_version(kag_js: &[u8]) -> Option<u32> {
    let text = String::from_utf8_lossy(kag_js);
    let object = text.find("tyrano.plugin.kag")?;
    let body = &text[object..];
    let (at, _) = body
        .match_indices("version")
        .find(|(at, _)| !body[..*at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))?;
    let digits = body[at + "version".len()..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse().ok()
}

/// A `Config.tjs` value read the way the engine's `compileConfig` reads it:
/// only lines starting with `;`, `//` comments cut, every `;` and `"`
/// removed, split at `=`, the last line wins.
fn config_value(config_tjs: &[u8], key: &str) -> Option<String> {
    let text = String::from_utf8_lossy(config_tjs);
    let mut value = None;
    for line in text.split('\n') {
        let line = line.trim();
        if !line.starts_with(';') {
            continue;
        }
        let line = line.split("//").next().unwrap_or("").trim();
        let line: String = line.chars().filter(|c| !matches!(c, ';' | '"')).collect();
        let mut parts = line.split('=');
        if parts.next().unwrap_or("").trim() == key {
            value = Some(parts.next().unwrap_or("").trim().to_string());
        }
    }
    value
}

/// Where the engine sits for a loose scenario file: the folder holding the
/// `data/scenario` it lives in, else the selected game folder.
fn scenario_engine_root(file: &Path, search_root: &Path) -> PathBuf {
    file.ancestors()
        .find(|dir| dir.ends_with("data/scenario"))
        .and_then(|dir| dir.parent()?.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| search_root.to_path_buf())
}

/// The same for a scenario stored in an archive: the member path before
/// `data/scenario/`.
fn archive_engine_prefix(inner: &str) -> String {
    let inner = inner.replace('\\', "/");
    inner
        .find("data/scenario/")
        .map_or_else(String::new, |at| inner[..at].to_string())
}

fn archive_strips_parameter_spaces(prefix: &str, read: impl Fn(&str) -> Option<Vec<u8>>) -> bool {
    engine_strips_parameter_spaces(
        read(&format!("{prefix}{KAG_PARSER_JS}")).as_deref(),
        read(&format!("{prefix}{KAG_JS}")).as_deref(),
        read(&format!("{prefix}{CONFIG_TJS}")).as_deref(),
    )
}

/// All offsets refer to the original UTF-8 buffer. Replacing in reverse order
/// retains untouched bytes, mixed delimiters, BOM and the exact final newline.
///
/// `strip_spaces` says the engine deletes spaces inside quoted parameters
/// ([`engine_strips_parameter_spaces`]): attribute values and speaker names
/// are then written with `&nbsp;` for each space, the way TyranoBuilder
/// writes them. Speaker lines keep their spaces on every engine, but a
/// `#Mary&nbsp;Jane` line must spell the name exactly as the
/// `jname="Mary&nbsp;Jane"` it resolves to. The engine renders both as HTML.
fn apply_ks_translations_with_report(
    bytes: &[u8],
    label: &str,
    file_entries: &[&StringEntry],
    strip_spaces: bool,
    report: &mut InjectionReport,
) -> Result<Option<(Vec<u8>, usize, usize)>> {
    let mut decoded = decode_ks_utf8(bytes, label)?;
    // Speaker rows find their line again after an earlier injection wrote a
    // name that reads like a character id.
    let kept = speaker_line_numbers(
        file_entries
            .iter()
            .filter(|entry| entry.tags.iter().any(|tag| tag == "speaker"))
            .filter_map(|entry| entry.id.rsplit_once('#').map(|(_, locator)| locator)),
    );
    let slots = scenario_slots_keeping_speakers(&decoded.text, ScanState::default(), &kept);
    let by_locator: HashMap<_, _> = slots.iter().map(|s| (s.locator.as_str(), s)).collect();
    let mut counts = HashMap::new();
    for entry in file_entries {
        if let Some((_, locator)) = entry.id.rsplit_once('#') {
            *counts.entry(locator).or_insert(0) += 1;
        }
    }
    let mut edits = Vec::new();
    let mut edited_lines = HashSet::new();
    for entry in file_entries {
        let Some(translation) = entry.translation.as_deref() else {
            report.skip("untranslated", 1);
            continue;
        };
        let Some((_, locator)) = entry.id.rsplit_once('#') else {
            report.skip("invalid_locator", 1);
            continue;
        };
        let Some(slot) = by_locator.get(locator) else {
            report.skip("target_missing", 1);
            continue;
        };
        // The engine trims a speaker name: write it trimmed, so the line keeps
        // the original's layout and later Direct injections still align.
        let translation = if slot.kind == SlotKind::Speaker {
            translation.trim()
        } else {
            translation
        };
        let quoted;
        let translation = match slot.kind {
            SlotKind::Attribute(Some(q)) if translation.contains(q) => {
                quoted = typographic_quotes(translation, q);
                quoted.as_str()
            }
            SlotKind::Attribute(None) if bare_attribute_quote(translation).is_err() => {
                quoted = typographic_quotes(translation, '"');
                quoted.as_str()
            }
            _ => translation,
        };
        // Trimmed first: a value starting with `&` is evaluated as script.
        let encoded;
        let translation = if strip_spaces
            && matches!(slot.kind, SlotKind::Speaker | SlotKind::Attribute(_))
            && translation.contains(' ')
        {
            encoded = translation.trim().replace(' ', "&nbsp;");
            encoded.as_str()
        } else {
            translation
        };
        // A speaker named by a character id keeps the id: the engine shows
        // the character's `jname` for it. One overwritten earlier gets it back.
        // An engine that deletes spaces in parameters registered a spaced id
        // without them, so that id never resolves: its translation is written.
        let translation = match entry.metadata.get(CHARACTER_ID_METADATA) {
            Some(serde_json::Value::String(id))
                if slot.kind == SlotKind::Speaker && !(strip_spaces && id.contains(' ')) =>
            {
                id.as_str()
            }
            _ => translation,
        };
        let reason = if counts[locator] != 1 {
            Some("duplicate")
        } else if !slot_matches(entry, slot, &decoded.text) {
            Some("source_changed")
        } else if slot.kind == SlotKind::Speaker
            && dynamic_speaker(&decoded.text[slot.range.clone()])
        {
            // The game computes this name, often one the player chose.
            Some("unchanged")
        } else if entry.require_current_translation().is_err() {
            Some("stale_translation")
        } else if entry.require_preserved_translation_controls().is_err() {
            Some("invalid_placeholders")
        } else if !safe_replacement(slot, &decoded.text, translation) {
            Some("invalid_translation")
        } else if entry.source.strip_prefix("_ ").unwrap_or(&entry.source) == translation {
            Some("unchanged")
        } else {
            None
        };
        // A translation from an earlier injection counts too: the line before it can
        // be new.
        if matches!(slot.kind, SlotKind::Dialogue | SlotKind::Text)
            && reason.is_none_or(|reason| reason == "unchanged")
        {
            let line = locator.split(':').next().unwrap_or_default();
            edited_lines.extend(line.parse::<usize>());
        }
        if let Some(reason) = reason {
            report.skip(reason, 1);
            continue;
        }
        let value = match (&slot.kind, bare_attribute_quote(translation)) {
            (SlotKind::Attribute(None), Ok(Some(q))) => format!("{q}{translation}{q}"),
            _ => translation.to_string(),
        };
        edits.push((slot.range.clone(), value));
    }
    if edits.is_empty() {
        return Ok(None);
    }
    edits.sort_by_key(|(range, _)| range.start);
    for (range, value) in edits.iter().rev() {
        decoded.text.replace_range(range.clone(), value);
    }
    decoded.text = keep_spaces_between_lines(&decoded.text, &edited_lines);
    Ok(Some((
        encode_ks_utf8(&decoded),
        edits.len(),
        file_entries.len() - edits.len(),
    )))
}

/// Split `resources/app.asar/data/scenario/a.ks` → (`resources/app.asar`, `data/scenario/a.ks`).
fn split_asar_virtual_path(path: &Path) -> Option<(String, String)> {
    let s = path.to_string_lossy().replace('\\', "/");
    let lower = s.to_ascii_lowercase();
    let needle = "app.asar/";
    let idx = lower.find(needle)?;
    let archive = s[..idx + "app.asar".len()].to_string();
    let inner = s[idx + needle.len()..].to_string();
    if inner.is_empty() {
        return None;
    }
    Some((archive, inner))
}

/// Split `package.nw/data/scenario/a.ks` or `data.exe/data/scenario/a.ks`.
fn split_nw_virtual_path(path: &Path) -> Option<(String, String)> {
    let s = path.to_string_lossy().replace('\\', "/");
    let lower = s.to_ascii_lowercase();
    // Prefer package.nw (fixed name).
    if let Some(idx) = lower.find("package.nw/") {
        let archive = s[..idx + "package.nw".len()].to_string();
        let inner = s[idx + "package.nw/".len()..].to_string();
        if !inner.is_empty() {
            return Some((archive, inner));
        }
    }
    // Any `something.exe/` segment (case-insensitive).
    let parts: Vec<&str> = s.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if part.len() >= 4 && part.to_ascii_lowercase().ends_with(".exe") {
            let archive = parts[..=i].join("/");
            let inner = parts[i + 1..].join("/");
            if !inner.is_empty() {
                return Some((archive, inner));
            }
        }
    }
    None
}

// ─── Plugin ────────────────────────────────────────────────────────────────

impl FormatPlugin for TyranoPlugin {
    fn id(&self) -> &str {
        "tyrano"
    }

    fn name(&self) -> &str {
        "TyranoBuilder / TyranoScript"
    }

    fn description(&self) -> &str {
        "TyranoBuilder data/scenario *.ks loose + app.asar + NW.js package.nw/data.exe (UTF-8)"
    }

    fn stability(&self) -> locust_core::extraction::FormatStability {
        locust_core::extraction::FormatStability::Experimental
    }

    fn supported_extensions(&self) -> &[&str] {
        &[".ks", ".asar", ".nw", ".exe"]
    }

    fn supported_modes(&self) -> Vec<OutputMode> {
        vec![OutputMode::Replace]
    }

    fn detect(&self, path: &Path) -> bool {
        Self::detect_path(path)
    }

    fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
        Ok(self.extract_with_diagnostics(path)?.entries)
    }

    /// A container or member that cannot be read makes the extraction
    /// incomplete, so saved rows from it survive the next project open.
    fn extract_with_diagnostics(&self, path: &Path) -> Result<Extraction> {
        let root = Self::root_dir(path);
        let label = path.display().to_string();
        let mut warnings = Vec::new();

        let one_script = path.is_file() && Self::is_ks(path) && Self::detect_path(path);
        let ks_files = if one_script {
            vec![path.to_path_buf()]
        } else {
            Self::find_scenario_ks(&root)
        };
        let asars = Self::find_app_asars(&root);
        let nw_containers = if path.is_file()
            && (tyrano_nw::is_package_nw_name(path) || tyrano_nw::is_exe_name(path))
            && Self::detect_path(path)
        {
            vec![path.to_path_buf()]
        } else {
            Self::find_nw_containers(&root)
        };

        if ks_files.is_empty() && asars.is_empty() && nw_containers.is_empty() {
            if Self::looks_like_tyrano(&root) {
                return Err(parse_err(
                    &label,
                    "TyranoBuilder layout detected (tyrano/ and/or data/scenario/) but no loose \
                     scenario .ks, no app.asar, and no package.nw / scenario-bearing .exe",
                ));
            }
            return Err(parse_err(
                &label,
                "no TyranoBuilder scenario .ks files found (expected data/scenario/*.ks, \
                 app.asar, package.nw, or NW.js data.exe)",
            ));
        }

        let mut all = Vec::new();
        let mut character_id_set = HashSet::new();

        let mut unreadable = None;
        for fpath in &ks_files {
            let bytes = std::fs::read(fpath)?;
            let rel = fpath
                .strip_prefix(&root)
                .unwrap_or(fpath.as_path())
                .to_string_lossy()
                .replace('\\', "/");
            match entries_from_ks_bytes(&bytes, &rel, fpath.clone()) {
                Ok(entries) => all.extend(entries),
                Err(error) => {
                    warnings.push(format!("{rel}: scenario script was skipped ({error})"));
                    unreadable = Some(error);
                    continue;
                }
            }
            character_id_set.extend(character_ids(&bytes, &rel));
        }
        if let Some(error) = unreadable {
            if all.is_empty() && asars.is_empty() && nw_containers.is_empty() {
                return Err(error);
            }
        }

        let mut asar_errors = 0usize;
        let mut last_asar_err = String::new();
        let mut nw_errors = 0usize;
        let mut last_nw_err = String::new();
        let mut ks_seen = 0usize;
        let mut ks_skipped = 0usize;

        for asar_path in &asars {
            let asar_rel = asar_path
                .strip_prefix(&root)
                .unwrap_or(asar_path.as_path())
                .to_string_lossy()
                .replace('\\', "/");
            let archive = match AsarArchive::open(asar_path) {
                Ok(a) => a,
                Err(e) => {
                    asar_errors += 1;
                    last_asar_err = e.to_string();
                    warn!(archive = %asar_rel, error = %e, "failed to open app.asar");
                    warnings.push(format!(
                        "{asar_rel}: could not be opened ({e}); its scenario text was not extracted"
                    ));
                    continue;
                }
            };
            for entry in archive.scenario_ks_entries() {
                ks_seen += 1;
                let payload = match archive.read_entry(entry) {
                    Ok(p) => p,
                    Err(e) => {
                        warn!(
                            archive = %asar_rel,
                            entry = %entry.path,
                            error = %e,
                            "asar .ks read failed; skipped"
                        );
                        warnings.push(format!(
                            "{asar_rel}/{}: scenario script was skipped ({e})",
                            entry.path
                        ));
                        ks_skipped += 1;
                        continue;
                    }
                };
                let rel = format!("{asar_rel}/{}", entry.path.replace('\\', "/"));
                let virtual_path = PathBuf::from(&rel);
                character_id_set.extend(character_ids(&payload, &rel));
                match entries_from_ks_bytes(&payload, &rel, virtual_path) {
                    Ok(entries) => all.extend(entries),
                    Err(e) => {
                        warn!(
                            archive = %asar_rel,
                            entry = %entry.path,
                            error = %e,
                            "asar .ks is not valid UTF-8 text; skipped"
                        );
                        warnings.push(format!(
                            "{asar_rel}/{}: scenario script was skipped ({e})",
                            entry.path
                        ));
                        ks_skipped += 1;
                    }
                }
            }
        }

        for nw_path in &nw_containers {
            let nw_rel = nw_path
                .strip_prefix(&root)
                .unwrap_or(nw_path.as_path())
                .to_string_lossy()
                .replace('\\', "/");
            let archive = match NwArchive::open(nw_path) {
                Ok(a) => a,
                Err(e) => {
                    nw_errors += 1;
                    last_nw_err = e.to_string();
                    warn!(archive = %nw_rel, error = %e, "failed to open NW.js package");
                    warnings.push(format!(
                        "{nw_rel}: could not be opened ({e}); its scenario text was not extracted"
                    ));
                    continue;
                }
            };
            for entry in archive.scenario_ks_entries() {
                ks_seen += 1;
                let payload = match archive.read_entry(entry) {
                    Ok(p) => p,
                    Err(e) => {
                        warn!(
                            archive = %nw_rel,
                            entry = %entry.path,
                            error = %e,
                            "NW.js .ks read failed; skipped"
                        );
                        warnings.push(format!(
                            "{nw_rel}/{}: scenario script was skipped ({e})",
                            entry.path
                        ));
                        ks_skipped += 1;
                        continue;
                    }
                };
                let rel = format!("{nw_rel}/{}", entry.path.replace('\\', "/"));
                let virtual_path = PathBuf::from(&rel);
                character_id_set.extend(character_ids(&payload, &rel));
                match entries_from_ks_bytes(&payload, &rel, virtual_path) {
                    Ok(entries) => all.extend(entries),
                    Err(e) => {
                        warn!(
                            archive = %nw_rel,
                            entry = %entry.path,
                            error = %e,
                            "NW.js .ks is not valid UTF-8 text; skipped"
                        );
                        warnings.push(format!(
                            "{nw_rel}/{}: scenario script was skipped ({e})",
                            entry.path
                        ));
                        ks_skipped += 1;
                    }
                }
            }
        }

        if all.is_empty() && ks_files.is_empty() {
            if asar_errors > 0 && nw_errors == 0 && ks_seen == 0 {
                return Err(parse_err(
                    &label,
                    format!("failed to parse app.asar: {last_asar_err}"),
                ));
            }
            if nw_errors > 0 && asar_errors == 0 && ks_seen == 0 {
                return Err(parse_err(
                    &label,
                    format!("failed to parse NW.js package: {last_nw_err}"),
                ));
            }
            if asar_errors > 0 && nw_errors > 0 && ks_seen == 0 {
                return Err(parse_err(
                    &label,
                    format!(
                        "failed to parse containers (asar: {last_asar_err}; nw: {last_nw_err})"
                    ),
                ));
            }
            if ks_seen == 0 {
                return Err(parse_err(
                    &label,
                    "no data/scenario/*.ks found in app.asar or NW.js package",
                ));
            }
            if ks_skipped > 0 {
                warn!(
                    skipped = ks_skipped,
                    "all container scenario .ks entries were skipped"
                );
            }
        }

        if one_script || !warnings.is_empty() {
            // Scripts that were not read may create characters.
            character_id_set.insert(COMPUTED_ID.to_string());
        }
        drop_character_names(&mut all, &character_id_set);
        mark_kept_speakers(&mut all, &character_id_set);
        let mut warnings_from_rows = locust_core::project::extraction_warnings(&all);
        warnings_from_rows.append(&mut warnings);
        Ok(Extraction {
            complete: warnings_from_rows.is_empty(),
            entries: all,
            warnings: warnings_from_rows,
        })
    }

    fn revision_original_path(&self, file_path: &Path) -> PathBuf {
        file_path
            .ancestors()
            .find(|path| {
                is_app_asar(path)
                    || tyrano_nw::is_package_nw_name(path)
                    || tyrano_nw::is_exe_name(path)
            })
            .unwrap_or(file_path)
            .to_path_buf()
    }

    fn keeps_cleared_texts(&self) -> bool {
        true
    }

    fn prepare_revision_entries(
        &self,
        entries: &mut [StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<()> {
        // Core verified both the previous Direct output and pristine provenance.
        // Read the exact verified bytes, then prove alignment separately for each
        // scenario. A failed proof leaves source/guards and strict writes alone.
        for (current_path, original) in originals {
            let label = current_path.to_string_lossy();
            if Self::is_ks(current_path) {
                prepare_ks_revision(
                    original.read_text()?.as_bytes(),
                    &std::fs::read(current_path)?,
                    &label,
                    entries.iter_mut().filter(|e| e.file_path == *current_path),
                )?;
                continue;
            }
            let mut members: HashMap<String, Vec<&mut StringEntry>> = HashMap::new();
            for entry in entries.iter_mut() {
                if let Ok(member) = entry.file_path.strip_prefix(current_path) {
                    members
                        .entry(member.to_string_lossy().replace('\\', "/"))
                        .or_default()
                        .push(entry);
                }
            }
            if members.is_empty() {
                continue;
            }
            if is_app_asar(current_path) {
                let old = AsarArchive::from_bytes(current_path.clone(), original.read_bytes()?)
                    .map_err(|e| parse_err(&label, e.to_string()))?;
                let new = AsarArchive::open(current_path)
                    .map_err(|e| parse_err(&label, e.to_string()))?;
                for (member, rows) in members {
                    let old_bytes = old
                        .revision_scenario_bytes(&member)
                        .map_err(|e| parse_err(&label, e.to_string()))?;
                    let new_bytes = new
                        .revision_scenario_bytes(&member)
                        .map_err(|e| parse_err(&label, e.to_string()))?;
                    if let (Some(a), Some(b)) = (old_bytes, new_bytes) {
                        prepare_ks_revision(
                            &a,
                            &b,
                            &format!("{label}/{member}"),
                            rows.into_iter(),
                        )?;
                    }
                }
            } else if tyrano_nw::is_package_nw_name(current_path)
                || tyrano_nw::is_exe_name(current_path)
            {
                let old = NwArchive::from_bytes(current_path.clone(), original.read_bytes()?)
                    .map_err(|e| parse_err(&label, e.to_string()))?;
                let new =
                    NwArchive::open(current_path).map_err(|e| parse_err(&label, e.to_string()))?;
                for (member, rows) in members {
                    let old_bytes = old
                        .revision_scenario_bytes(&member)
                        .map_err(|e| parse_err(&label, e.to_string()))?;
                    let new_bytes = new
                        .revision_scenario_bytes(&member)
                        .map_err(|e| parse_err(&label, e.to_string()))?;
                    if let (Some(a), Some(b)) = (old_bytes, new_bytes) {
                        prepare_ks_revision(
                            &a,
                            &b,
                            &format!("{label}/{member}"),
                            rows.into_iter(),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
        let search_root = Self::root_dir(path);
        let game_lock = GameLock::acquire(if search_root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &search_root
        })?;
        self.inject_under_lock(path, entries, &game_lock)
    }

    fn inject_under_lock(
        &self,
        path: &Path,
        entries: &[StringEntry],
        game_lock: &GameLock,
    ) -> Result<InjectionReport> {
        game_lock.validate_selection(path)?;
        let mut report = empty_injection_report();

        let mut by_file: HashMap<PathBuf, Vec<&StringEntry>> = HashMap::new();
        for e in entries {
            by_file.entry(e.file_path.clone()).or_default().push(e);
        }

        let search_root = Self::root_dir(path);

        let mut asar_groups: HashMap<String, Vec<(String, Vec<&StringEntry>)>> = HashMap::new();
        let mut nw_groups: HashMap<String, Vec<(String, Vec<&StringEntry>)>> = HashMap::new();
        let mut loose: Vec<(PathBuf, Vec<&StringEntry>)> = Vec::new();

        for (file_path, file_entries) in by_file {
            if let Some((archive, inner)) = split_asar_virtual_path(&file_path) {
                asar_groups
                    .entry(archive)
                    .or_default()
                    .push((inner, file_entries));
            } else if let Some((archive, inner)) = split_nw_virtual_path(&file_path) {
                nw_groups
                    .entry(archive)
                    .or_default()
                    .push((inner, file_entries));
            } else {
                loose.push((file_path, file_entries));
            }
        }

        // Loose .ks
        let mut loose_engines: HashMap<PathBuf, bool> = HashMap::new();
        for (file_path, file_entries) in loose {
            let actual = if file_path.exists() {
                file_path.clone()
            } else {
                search_root.join(&file_path)
            };
            if !actual.exists() {
                report
                    .warnings
                    .push(format!("missing script {}", file_path.display()));
                report.skip("target_missing", file_entries.len());
                continue;
            }
            guard_target(game_lock, &actual)?;
            let bytes = match std::fs::read(&actual) {
                Ok(b) => b,
                Err(e) => {
                    report
                        .warnings
                        .push(format!("read {}: {e}", actual.display()));
                    report.skip("read_error", file_entries.len());
                    continue;
                }
            };
            let label = actual.display().to_string();
            let engine_root = scenario_engine_root(&actual, &search_root);
            let strip_spaces = *loose_engines.entry(engine_root.clone()).or_insert_with(|| {
                let read = |rel: &str| std::fs::read(engine_root.join(rel)).ok();
                engine_strips_parameter_spaces(
                    read(KAG_PARSER_JS).as_deref(),
                    read(KAG_JS).as_deref(),
                    read(CONFIG_TJS).as_deref(),
                )
            });
            match apply_ks_translations_with_report(
                &bytes,
                &label,
                &file_entries,
                strip_spaces,
                &mut report,
            ) {
                Ok(Some((encoded, written, _))) => {
                    std::fs::write(&actual, &encoded)?;
                    report.files_modified += 1;
                    report.files_written.push(actual);
                    report.strings_written += written;
                }
                Ok(None) => {}
                Err(e) => {
                    report
                        .warnings
                        .push(format!("cannot re-encode {label}: {e}"));
                    report.skip("decode_error", file_entries.len());
                }
            }
        }

        // app.asar groups
        for (archive_rel, inners) in asar_groups {
            let arch_path = {
                let p = search_root.join(&archive_rel);
                if p.exists() {
                    p
                } else {
                    search_root.join(Path::new(&archive_rel).file_name().unwrap_or_default())
                }
            };
            if !arch_path.exists() {
                report
                    .warnings
                    .push(format!("missing archive {archive_rel}"));
                for (_, fe) in &inners {
                    report.skip("target_missing", fe.len());
                }
                continue;
            }

            guard_target(game_lock, &arch_path)?;
            let archive = match AsarArchive::open(&arch_path) {
                Ok(a) => a,
                Err(e) => {
                    report
                        .warnings
                        .push(format!("cannot open {archive_rel}: {e}"));
                    for (_, fe) in &inners {
                        report.skip("archive_error", fe.len());
                    }
                    continue;
                }
            };

            let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
            let mut archive_engines: HashMap<String, bool> = HashMap::new();
            let mut unpacked_writes: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
            let mut arch_written = 0usize;

            for (inner, file_entries) in inners {
                let entry = match archive
                    .entries
                    .iter()
                    .find(|e| e.path.replace('\\', "/") == inner.replace('\\', "/"))
                {
                    Some(e) => e,
                    None => {
                        report
                            .warnings
                            .push(format!("entry {inner} not in {archive_rel}"));
                        report.skip("target_missing", file_entries.len());
                        continue;
                    }
                };
                let unpacked_disk = if entry.unpacked {
                    let disk = match archive.unpacked_entry_path(entry) {
                        Ok(disk) => disk,
                        Err(e) => {
                            report
                                .warnings
                                .push(format!("read {archive_rel}/{inner}: {e}"));
                            report.skip("read_error", file_entries.len());
                            continue;
                        }
                    };
                    guard_target(game_lock, &disk)?;
                    Some(disk)
                } else {
                    None
                };
                let bytes = match archive.read_entry(entry) {
                    Ok(b) => b,
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("read {archive_rel}/{inner}: {e}"));
                        report.skip("read_error", file_entries.len());
                        continue;
                    }
                };
                let label = format!("{archive_rel}/{inner}");
                let prefix = archive_engine_prefix(&inner);
                let strip_spaces = *archive_engines.entry(prefix.clone()).or_insert_with(|| {
                    archive_strips_parameter_spaces(&prefix, |path| {
                        let entry = archive
                            .entries
                            .iter()
                            .find(|e| e.path.replace('\\', "/") == path)?;
                        archive.read_entry(entry).ok()
                    })
                });
                match apply_ks_translations_with_report(
                    &bytes,
                    &label,
                    &file_entries,
                    strip_spaces,
                    &mut report,
                ) {
                    Ok(Some((encoded, written, _))) => {
                        arch_written += written;
                        let key = inner.replace('\\', "/");
                        if let Some(disk) = unpacked_disk {
                            // Also update size in asar header via replacements map path
                            replacements.insert(key.clone(), encoded.clone());
                            unpacked_writes.push((key, disk, encoded));
                        } else {
                            replacements.insert(key, encoded);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("cannot translate {label}: {e}"));
                        report.skip("decode_error", file_entries.len());
                    }
                }
            }

            // Prepare the archive and all unpacked payloads together. A later
            // installation failure must restore earlier payloads and header.
            if !replacements.is_empty() {
                let rebuilt = tyrano_asar::rebuild_asar(&archive, &replacements);
                // An open file cannot be replaced on every version of Windows.
                drop(archive);
                match rebuilt {
                    Ok(new_arch) => {
                        let mut outputs: Vec<(PathBuf, Vec<u8>)> = unpacked_writes
                            .into_iter()
                            .map(|(_, disk, data)| (disk, data))
                            .collect();
                        outputs.push((arch_path.clone(), new_arch));
                        match replace_files(game_lock, &outputs) {
                            Ok(backups) => {
                                note_backups(backups, &mut report.warnings);
                                report.files_modified += outputs.len();
                                report
                                    .files_written
                                    .extend(outputs.into_iter().map(|(path, _)| path));
                                report.strings_written += arch_written;
                            }
                            Err(e) => {
                                report
                                    .warnings
                                    .push(format!("safe-replace {archive_rel}: {e}"));
                                report.skip("write_error", arch_written);
                            }
                        }
                    }
                    Err(e) => {
                        report.warnings.push(format!("rebuild {archive_rel}: {e}"));
                        report.skip("rebuild_error", arch_written);
                    }
                }
            }
        }

        // NW.js package.nw / data.exe groups
        for (archive_rel, inners) in nw_groups {
            let arch_path = {
                let p = search_root.join(&archive_rel);
                if p.exists() {
                    p
                } else {
                    search_root.join(Path::new(&archive_rel).file_name().unwrap_or_default())
                }
            };
            if !arch_path.exists() {
                report
                    .warnings
                    .push(format!("missing NW.js package {archive_rel}"));
                for (_, fe) in &inners {
                    report.skip("target_missing", fe.len());
                }
                continue;
            }

            guard_target(game_lock, &arch_path)?;
            let archive = match NwArchive::open(&arch_path) {
                Ok(a) => a,
                Err(e) => {
                    report
                        .warnings
                        .push(format!("cannot open {archive_rel}: {e}"));
                    for (_, fe) in &inners {
                        report.skip("archive_error", fe.len());
                    }
                    continue;
                }
            };

            let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
            let mut archive_engines: HashMap<String, bool> = HashMap::new();
            let mut arch_written = 0usize;

            for (inner, file_entries) in inners {
                let entry = match archive
                    .entries
                    .iter()
                    .find(|e| e.path.replace('\\', "/") == inner.replace('\\', "/"))
                {
                    Some(e) => e,
                    None => {
                        report
                            .warnings
                            .push(format!("entry {inner} not in {archive_rel}"));
                        report.skip("target_missing", file_entries.len());
                        continue;
                    }
                };
                let bytes = match archive.read_entry(entry) {
                    Ok(b) => b,
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("read {archive_rel}/{inner}: {e}"));
                        report.skip("read_error", file_entries.len());
                        continue;
                    }
                };
                let label = format!("{archive_rel}/{inner}");
                let prefix = archive_engine_prefix(&inner);
                let strip_spaces = *archive_engines.entry(prefix.clone()).or_insert_with(|| {
                    archive_strips_parameter_spaces(&prefix, |path| {
                        let entry = archive
                            .entries
                            .iter()
                            .find(|e| e.path.replace('\\', "/") == path)?;
                        archive.read_entry(entry).ok()
                    })
                });
                match apply_ks_translations_with_report(
                    &bytes,
                    &label,
                    &file_entries,
                    strip_spaces,
                    &mut report,
                ) {
                    Ok(Some((encoded, written, _))) => {
                        arch_written += written;
                        replacements.insert(inner.replace('\\', "/"), encoded);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("cannot translate {label}: {e}"));
                        report.skip("decode_error", file_entries.len());
                    }
                }
            }

            if !replacements.is_empty() {
                match tyrano_nw::rebuild_nw_zip(&archive, &replacements) {
                    Ok(new_pkg) => {
                        match replace_files(game_lock, &[(arch_path.clone(), new_pkg)]) {
                            Ok(backups) => {
                                note_backups(backups, &mut report.warnings);
                                report.files_modified += 1;
                                report.files_written.push(arch_path.clone());
                                report.strings_written += arch_written;
                            }
                            Err(e) => {
                                report
                                    .warnings
                                    .push(format!("safe-replace {archive_rel}: {e}"));
                                report.skip("write_error", arch_written);
                            }
                        }
                    }
                    Err(e) => {
                        report.warnings.push(format!("rebuild {archive_rel}: {e}"));
                        report.skip("rebuild_error", arch_written);
                    }
                }
            }
        }

        Ok(report)
    }
}

// ─── Tests (synthetic fixtures only) ───────────────────────────────────────

#[cfg(test)]
mod tests {
    const C122_SCENARIO: &str = "\u{feff}; keep comment\r\n#表示名:face\r\nHello.[p]\n[glink text=Continue target=*next]\r\n@jump target=*done\n";

    const C122_NEW_PARSER: &[u8] = b"that.kag.config.KeepSpaceInParameterValue";
    const C122_OLD_PARSER: &[u8] = b"if(c ==\" \"){ c =\"\"; }";

    fn c122_archive(kind: &str, scenario: &str) -> Vec<u8> {
        c122_archive_with(kind, scenario, C122_NEW_PARSER)
    }

    fn c122_archive_with(kind: &str, scenario: &str, parser: &[u8]) -> Vec<u8> {
        let members = [
            ("data/scenario/main.ks".into(), scenario.as_bytes().to_vec()),
            (
                "data/scenario/untouched.ks".into(),
                b"; no dialogue\r\n@jump target=*keep\n".to_vec(),
            ),
            ("data/keep.bin".into(), vec![0, 255, 128, 42]),
            // A V515+ engine keeps the spaces typed in quoted parameters.
            (KAG_PARSER_JS.into(), parser.to_vec()),
        ];
        if kind == "asar" {
            return tyrano_asar::write_asar(&members).unwrap();
        }
        use std::io::{Cursor, Write};
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in &members {
            writer
                .start_file(
                    name,
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated),
                )
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        let mut bytes = if kind == "exe" {
            b"MZ\x90\0UNRELATED_EXE_STUB".to_vec()
        } else {
            Vec::new()
        };
        bytes.extend(writer.finish().unwrap().into_inner());
        bytes
    }

    fn c122_path(root: &Path, kind: &str) -> PathBuf {
        root.join(match kind {
            "asar" => "resources/app.asar",
            "nw" => "package.nw",
            "exe" => "data.exe",
            "loose" => "data/scenario/main.ks",
            _ => unreachable!(),
        })
    }

    fn c122_write(path: &Path, kind: &str, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            if kind == "loose" {
                text.as_bytes().to_vec()
            } else {
                c122_archive(kind, text)
            },
        )
        .unwrap();
    }

    fn c122_members(path: &Path, kind: &str) -> HashMap<String, Vec<u8>> {
        if kind == "asar" {
            let archive = AsarArchive::open(path).unwrap();
            archive
                .entries
                .iter()
                .map(|e| (e.path.clone(), archive.read_entry(e).unwrap()))
                .collect()
        } else {
            let archive = NwArchive::open(path).unwrap();
            if kind == "exe" {
                assert_eq!(archive.exe_prefix(), b"MZ\x90\0UNRELATED_EXE_STUB");
            }
            archive
                .entries
                .iter()
                .map(|e| (e.path.clone(), archive.read_entry(e).unwrap()))
                .collect()
        }
    }

    fn c122_direct_revisions(kind: &str) {
        c122_direct_revisions_on(kind, false);
    }

    /// `strips`: the archive's engine deletes spaces inside quoted parameters,
    /// so speaker and parameter values are written with `&nbsp;`.
    fn c122_direct_revisions_on(kind: &str, strips: bool) {
        use locust_core::{
            backup::BackupManager,
            database::{Database, EntryFilter},
            extraction::inject_direct,
        };
        for select_file in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let game = dir.path().join("game");
            let archive = c122_path(&game, kind);
            fs::create_dir_all(archive.parent().unwrap()).unwrap();
            let parser = if strips {
                C122_OLD_PARSER
            } else {
                C122_NEW_PARSER
            };
            fs::write(&archive, c122_archive_with(kind, C122_SCENARIO, parser)).unwrap();
            fs::write(game.join("unrelated.bin"), b"outside archive\0\xff").unwrap();
            let original = fs::read(&archive).unwrap();
            let members = c122_members(&archive, kind);
            let selection = if select_file { &archive } else { &game };
            let registry = crate::default_registry();
            let plugin = registry.get("tyrano").unwrap();
            let db = Database::open_in_memory().unwrap();
            let manager = BackupManager::new(dir.path().join("backups"));
            let mut entries = plugin.extract(selection).unwrap();
            assert_eq!(entries.len(), 3);
            let mut pristine = None;
            for (generation, prefix) in ["TL ", "R2 TL ", "R3 TL "].into_iter().enumerate() {
                for entry in &mut entries {
                    entry.translation = Some(format!("{prefix}{}", entry.source));
                }
                // Save only translation edits; never extract/refresh the original rows.
                db.save_entries(&entries).unwrap();
                let report = inject_direct(
                    &registry,
                    &db,
                    &manager,
                    selection,
                    "tyrano",
                    &["en".into()],
                )
                .unwrap();
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (3, 0),
                    "{kind}, file={select_file}, generation {}: {report:?}",
                    generation + 1
                );
                assert!(report.reports["en"].skip_reasons.is_empty());
                // The archive that the plugin kept was in the private copy, now gone.
                let kept = |w: &String| w.starts_with("previous archive retained at ");
                assert!(!report.warnings.iter().any(kept), "{:?}", report.warnings);
                let id = report.pristine_backup_id.unwrap();
                if let Some(first) = &pristine {
                    assert_eq!(&id, first);
                } else {
                    pristine = Some(id);
                }
                let extracted = plugin.extract(selection).unwrap();
                assert_eq!(extracted.len(), entries.len());
                let name = if strips {
                    prefix.replace(' ', "&nbsp;")
                } else {
                    prefix.to_string()
                };
                assert!(extracted
                    .iter()
                    .all(|e| e.source.starts_with(prefix) || e.source.starts_with(&name)));
                let after = c122_members(&archive, kind);
                for (name, bytes) in &members {
                    if name != "data/scenario/main.ks" {
                        assert_eq!(&after[name], bytes);
                    }
                }
                // A value without spaces stays unquoted.
                let glink = if strips {
                    format!("text={name}Continue")
                } else {
                    format!("text=\"{prefix}Continue\"")
                };
                let expected = C122_SCENARIO
                    .replace("表示名", &format!("{name}表示名"))
                    .replace("Hello.", &format!("{prefix}Hello."))
                    .replace("text=Continue", &glink);
                assert_eq!(after["data/scenario/main.ks"], expected.as_bytes());
                assert_eq!(
                    fs::read(game.join("unrelated.bin")).unwrap(),
                    b"outside archive\0\xff"
                );
                let saved = db.get_entries(&EntryFilter::default()).unwrap();
                for entry in &entries {
                    assert_eq!(
                        saved.iter().find(|e| e.id == entry.id).unwrap().source,
                        entry.source
                    );
                }
            }
            manager.restore(&pristine.unwrap()).unwrap();
            assert_eq!(fs::read(&archive).unwrap(), original);
        }
    }

    #[test]
    fn c122_asar_direct_revision_without_refresh() {
        c122_direct_revisions("asar");
    }

    #[test]
    fn c122_nw_direct_revision_without_refresh() {
        c122_direct_revisions("nw");
    }

    #[test]
    fn c122_exe_direct_revision_without_refresh() {
        c122_direct_revisions("exe");
    }

    #[test]
    fn c122_direct_revisions_on_engines_that_delete_parameter_spaces() {
        for kind in ["asar", "nw", "exe"] {
            c122_direct_revisions_on(kind, true);
        }
    }

    #[test]
    fn c122_revision_alignment_is_per_member_and_requires_original_match() {
        for kind in ["asar", "nw", "exe"] {
            for drift in [
                "none",
                "target",
                "command",
                "comment",
                "stale",
                "unverified",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let path = c122_path(dir.path(), kind);
                c122_write(&path, kind, C122_SCENARIO);
                let plugin = TyranoPlugin::new();
                let mut entries = plugin.extract(dir.path()).unwrap();
                for entry in &mut entries {
                    entry.file_path = dir.path().join(&entry.file_path);
                    entry.translation = Some(format!("R2 TL {}", entry.source));
                }
                let original_path = dir.path().join("original.bin");
                fs::copy(&path, &original_path).unwrap();
                let mut originals = HashMap::from([(
                    path.clone(),
                    RevisionOriginal::capture(&original_path).unwrap(),
                )]);
                let mut current = C122_SCENARIO
                    .replace("表示名", "TL 表示名")
                    .replace("Hello.", "TL Hello.")
                    .replace("text=Continue", "text=\"TL Continue\"");
                match drift {
                    "target" => current = current.replace("*next", "*other"),
                    "command" => current = current.replace("@jump", "@call"),
                    "comment" => current = current.replace("keep comment", "changed comment"),
                    "stale" => {
                        for entry in &mut entries {
                            entry.source = "Unrelated stale source".into();
                        }
                    }
                    "unverified" => originals.clear(),
                    _ => {}
                }
                c122_write(&path, kind, &current);
                let before = fs::read(&path).unwrap();
                let sources: Vec<_> = entries.iter().map(|e| e.source.clone()).collect();
                plugin
                    .prepare_revision_entries(&mut entries, &originals)
                    .unwrap();
                if drift == "none" {
                    assert!(
                        entries.iter().all(|e| e.source.starts_with("TL ")),
                        "{kind}: verified payload did not retarget"
                    );
                } else {
                    assert_eq!(
                        entries.iter().map(|e| e.source.clone()).collect::<Vec<_>>(),
                        sources,
                        "{kind}/{drift}"
                    );
                }
                let report = plugin.inject(dir.path(), &entries).unwrap();
                if drift == "none" {
                    assert_eq!((report.strings_written, report.strings_skipped), (3, 0));
                } else {
                    assert_eq!(
                        (report.strings_written, report.strings_skipped),
                        (0, 3),
                        "{kind}/{drift}"
                    );
                    assert_eq!(fs::read(&path).unwrap(), before);
                    assert_eq!(
                        report.skip_reasons.get("source_changed"),
                        Some(&3),
                        "{kind}/{drift}: {report:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn c122_archive_and_loose_skips_are_classified() {
        for kind in ["asar", "nw", "exe", "loose"] {
            for reason in [
                "source_changed",
                "untranslated",
                "unchanged",
                "invalid_translation",
                "invalid_locator",
                "target_missing",
                "duplicate",
                "stale_translation",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let path = c122_path(dir.path(), kind);
                c122_write(&path, kind, "Hello.[p]\n");
                let plugin = TyranoPlugin::new();
                let mut entries = plugin.extract(dir.path()).unwrap();
                entries[0].translation = Some("Translated.[p]".into());
                match reason {
                    "source_changed" => entries[0].source = "Stale.[p]".into(),
                    "untranslated" => entries[0].translation = None,
                    "unchanged" => entries[0].translation = Some(entries[0].source.clone()),
                    "invalid_translation" => entries[0].translation = Some("bad\n[p]".into()),
                    "invalid_locator" => entries[0].id = "no-locator".into(),
                    "target_missing" => entries[0].id = "scene#9999".into(),
                    "duplicate" => entries.push(entries[0].clone()),
                    "stale_translation" => {
                        entries[0]
                            .metadata
                            .insert("locust_stale_translation".into(), serde_json::json!({}));
                    }
                    _ => unreachable!(),
                }
                let before = fs::read(&path).unwrap();
                let report = plugin.inject(dir.path(), &entries).unwrap();
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (0, entries.len()),
                    "{kind}/{reason}: {report:?}"
                );
                assert_eq!(
                    report.skip_reasons.get(reason),
                    Some(&entries.len()),
                    "{kind}/{reason}: {report:?}"
                );
                assert_eq!(
                    report.skip_reasons.values().sum::<usize>(),
                    report.strings_skipped
                );
                assert_eq!(fs::read(&path).unwrap(), before);
            }
        }
    }

    fn c122_replace_members(path: &Path, kind: &str, replacements: HashMap<String, Vec<u8>>) {
        let bytes = if kind == "asar" {
            tyrano_asar::rebuild_asar(&AsarArchive::open(path).unwrap(), &replacements).unwrap()
        } else {
            tyrano_nw::rebuild_nw_zip(&NwArchive::open(path).unwrap(), &replacements).unwrap()
        };
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn c122_only_aligned_archive_members_retarget() {
        for kind in ["asar", "nw", "exe"] {
            let dir = tempfile::tempdir().unwrap();
            let path = c122_path(dir.path(), kind);
            c122_write(&path, kind, C122_SCENARIO);
            let sibling = "data/scenario/untouched.ks";
            c122_replace_members(
                &path,
                kind,
                HashMap::from([(sibling.into(), b"Other.[p]\n".to_vec())]),
            );
            let plugin = TyranoPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 4);
            for entry in &mut entries {
                entry.file_path = dir.path().join(&entry.file_path);
                entry.translation = Some(format!("R2 TL {}", entry.source));
            }
            let original = dir.path().join("original.bin");
            fs::copy(&path, &original).unwrap();
            let originals =
                HashMap::from([(path.clone(), RevisionOriginal::capture(&original).unwrap())]);
            let drifted = C122_SCENARIO
                .replace("表示名", "TL 表示名")
                .replace("Hello.", "TL Hello.")
                .replace("text=Continue", "text=\"TL Continue\"")
                .replace("*next", "*different");
            c122_replace_members(
                &path,
                kind,
                HashMap::from([
                    ("data/scenario/main.ks".into(), drifted.as_bytes().to_vec()),
                    (sibling.into(), b"TL Other.[p]\n".to_vec()),
                ]),
            );
            let before = c122_members(&path, kind);
            plugin
                .prepare_revision_entries(&mut entries, &originals)
                .unwrap();
            assert_eq!(
                entries
                    .iter()
                    .find(|e| e.id.contains("untouched.ks#"))
                    .unwrap()
                    .source,
                "TL Other.[p]"
            );
            assert!(entries
                .iter()
                .filter(|e| e.id.contains("main.ks#"))
                .all(|e| !e.source.starts_with("TL ")));
            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!((report.strings_written, report.strings_skipped), (1, 3));
            assert_eq!(report.skip_reasons.get("source_changed"), Some(&3));
            let after = c122_members(&path, kind);
            assert_eq!(after[sibling], b"R2 TL Other.[p]\n");
            for (member, bytes) in before {
                if member != sibling {
                    assert_eq!(after[&member], bytes);
                }
            }
        }
    }

    #[test]
    fn c122_changed_archive_original_is_rejected_before_retargeting() {
        for kind in ["asar", "nw", "exe"] {
            let dir = tempfile::tempdir().unwrap();
            let path = c122_path(dir.path(), kind);
            c122_write(&path, kind, C122_SCENARIO);
            let plugin = TyranoPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            for entry in &mut entries {
                entry.file_path = dir.path().join(&entry.file_path);
            }
            let original = dir.path().join("original.bin");
            fs::copy(&path, &original).unwrap();
            let originals =
                HashMap::from([(path.clone(), RevisionOriginal::capture(&original).unwrap())]);
            let mut damaged = fs::read(&original).unwrap();
            let last = damaged.len() - 1;
            damaged[last] ^= 1;
            fs::write(&original, damaged).unwrap();
            c122_write(&path, kind, &C122_SCENARIO.replace("Hello.", "TL Hello."));
            let before = fs::read(&path).unwrap();
            let sources: Vec<_> = entries.iter().map(|e| e.source.clone()).collect();
            assert!(plugin
                .prepare_revision_entries(&mut entries, &originals)
                .unwrap_err()
                .to_string()
                .contains("changed since verification"));
            assert_eq!(
                entries.iter().map(|e| e.source.clone()).collect::<Vec<_>>(),
                sources
            );
            assert_eq!(fs::read(path).unwrap(), before);
        }
    }

    fn c119_entries(text: &str) -> Vec<StringEntry> {
        entries_from_ks_bytes(text.as_bytes(), "scene.ks", PathBuf::from("scene.ks")).unwrap()
    }

    fn c119_apply(text: &str, entries: &[StringEntry]) -> Option<(Vec<u8>, usize, usize)> {
        apply_ks_translations(
            text.as_bytes(),
            "scene.ks",
            &entries.iter().collect::<Vec<_>>(),
        )
        .unwrap()
    }

    fn w7_a7_reject_leading_fragment(prefix: char) {
        for leading in ["", " \t", "\u{2003}"] {
            for whitespace in ["", " \t", "\u{2003}"] {
                let text = format!("{leading}Hello[glink text=Go]\r\n");
                let dir = tempdir();
                let path = write_tyrano_layout(dir.path(), "scene.ks", &text, true);
                let plugin = TyranoPlugin::new();
                let mut entries = plugin.extract(dir.path()).unwrap();
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].id, "data/scenario/scene.ks#1:text:0");
                assert_eq!(entries[0].source, "Hello");
                assert_eq!(entries[1].id, "data/scenario/scene.ks#1:attr:0:text");
                assert_eq!(entries[1].source, "Go");
                entries.truncate(1);
                entries[0].translation = Some(format!("{whitespace}{prefix}Hola"));
                let before = fs::read(&path).unwrap();
                let report = plugin.inject(dir.path(), &entries).unwrap();
                assert_eq!(
                    (
                        report.strings_written,
                        report.strings_skipped,
                        report.files_modified
                    ),
                    (0, 1, 0),
                    "{prefix:?}, leading={leading:?}, whitespace={whitespace:?}: {report:?}"
                );
                assert_eq!(report.skip_reasons.get("invalid_translation"), Some(&1));
                assert!(report.files_written.is_empty());
                assert_eq!(fs::read(&path).unwrap(), before);
                let again = plugin.extract(dir.path()).unwrap();
                assert_eq!(again[0].id, entries[0].id);
                assert_eq!(again[0].source, entries[0].source);
                assert_eq!(again[1].source, "Go");
            }
        }
    }

    #[test]
    fn w7_a7_leading_fragment_cannot_become_comment() {
        w7_a7_reject_leading_fragment(';');
    }

    #[test]
    fn w7_a7_leading_fragment_cannot_become_label() {
        w7_a7_reject_leading_fragment('*');
    }

    #[test]
    fn w7_a7_leading_fragment_cannot_become_speaker() {
        w7_a7_reject_leading_fragment('#');
    }

    #[test]
    fn w7_a7_leading_fragment_cannot_become_command() {
        w7_a7_reject_leading_fragment('@');
    }

    #[test]
    fn w7_a7_fragment_cannot_remove_or_swallow_slots() {
        for (text, translation) in [
            ("Hello[glink text=Go]\r\n", " "),
            ("Hello[glink text=Go]\r\n", "\\"),
            ("Hello[glink text=Go]\r\n", "Hola\\"),
            // The runtime's substring reset makes this line visible despite
            // incoming script mode. Removing it must not hide this or later rows.
            ("@iscript\r\nendscript Hello[glink text=Go]\r\n", "Hola"),
        ] {
            let mut entries = c119_entries(text);
            entries.truncate(1);
            entries[0].translation = Some(translation.into());
            let mut report = empty_injection_report();
            let out = apply_ks_translations_with_report(
                text.as_bytes(),
                "scene.ks",
                &entries.iter().collect::<Vec<_>>(),
                false,
                &mut report,
            )
            .unwrap();
            assert!(out.is_none(), "unsafe fragment {translation:?}: {report:?}");
            assert_eq!(report.strings_skipped, 1);
            assert_eq!(report.skip_reasons.get("invalid_translation"), Some(&1));
        }
    }

    #[test]
    fn w7_a7_fragments_and_attributes_roundtrip_in_line_context() {
        for (prefix, translation) in [
            ("", "Hola"),
            (" \t", "Hola"),
            ("; keep\r\n \t", "Hola"),
            ("[wait time=1]", ";Hola"),
            ("[wait time=1]", "*Hola"),
            ("[wait time=1]", "#Hola"),
            ("[wait time=1]", "@Hola"),
        ] {
            let text = format!("{prefix}Hello[glink text=Go] tail\r\n");
            let expected =
                format!("{prefix}{translation}[glink text=\"Seguir adelante\"] final\r\n");
            let mut entries = c119_entries(&text);
            let original: Vec<_> = entries
                .iter()
                .map(|e| (e.id.clone(), e.source.clone()))
                .collect();
            assert_eq!(original.len(), 3);
            for (entry, value) in entries
                .iter_mut()
                .zip([translation, "Seguir adelante", " final"])
            {
                entry.translation = Some(value.into());
            }
            let (out, written, skipped) = c119_apply(&text, &entries).unwrap();
            assert_eq!((written, skipped), (3, 0));
            assert_eq!(out, expected.as_bytes());
            assert_eq!(classify_lines(&text), classify_lines(&expected));
            let again = c119_entries(&expected);
            assert_eq!(
                again.iter().map(|e| &e.id).collect::<Vec<_>>(),
                entries.iter().map(|e| &e.id).collect::<Vec<_>>()
            );
            assert_eq!(
                again.iter().map(|e| e.source.as_str()).collect::<Vec<_>>(),
                [translation, "Seguir adelante", " final"]
            );
            assert_eq!(
                entries
                    .iter()
                    .map(|e| (e.id.clone(), e.source.clone()))
                    .collect::<Vec<_>>(),
                original
            );
        }
    }

    #[test]
    fn w7_a7_missing_loose_path_never_uses_matching_basename() {
        for absolute in [false, true] {
            let dir = tempdir();
            let relative = PathBuf::from("data/scenario/chapter/a.ks");
            let missing = dir.path().join(&relative);
            c122_write(&missing, "loose", "\u{feff}Hello.[p]\r\n");
            let plugin = TyranoPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, "data/scenario/chapter/a.ks#1");
            assert_eq!(entries[0].source, "Hello.[p]");
            entries[0].translation = Some("Hola.[p]".into());
            if !absolute {
                entries[0].file_path = relative;
            }
            let unrelated = dir.path().join("a.ks");
            fs::rename(&missing, &unrelated).unwrap();
            let before = fs::read(&unrelated).unwrap();
            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(
                (
                    report.strings_written,
                    report.strings_skipped,
                    report.files_modified
                ),
                (0, 1, 0),
                "absolute={absolute}: {report:?}"
            );
            assert_eq!(report.skip_reasons.get("target_missing"), Some(&1));
            assert!(report.files_written.is_empty());
            assert!(!report.warnings.is_empty());
            assert_eq!(fs::read(&unrelated).unwrap(), before);
            assert!(!missing.exists());
            assert_eq!(entries[0].id, "data/scenario/chapter/a.ks#1");
            assert_eq!(entries[0].source, "Hello.[p]");
        }
    }

    #[test]
    fn w7_a7_loose_exact_and_game_relative_paths_work_in_output_copy() {
        for relative in [false, true] {
            for copied in [false, true] {
                let dir = tempdir();
                let game = dir.path().join("game");
                let rel = PathBuf::from("data/scenario/chapter/a.ks");
                let source = game.join(&rel);
                let text = "\u{feff}Hello.[p]\r\n";
                c122_write(&source, "loose", text);
                let plugin = TyranoPlugin::new();
                let mut entries = plugin.extract(&game).unwrap();
                entries[0].translation = Some("Hola.[p]".into());
                let destination = if copied {
                    dir.path().join("output")
                } else {
                    game.clone()
                };
                let target = destination.join(&rel);
                if copied {
                    c122_write(&target, "loose", text);
                }
                entries[0].file_path = if relative { rel } else { target.clone() };
                let unrelated = destination.join("a.ks");
                fs::write(&unrelated, text).unwrap();
                let report = plugin.inject(&destination, &entries).unwrap();
                assert_eq!(
                    (
                        report.strings_written,
                        report.strings_skipped,
                        report.files_modified
                    ),
                    (1, 0, 1),
                    "relative={relative}, copied={copied}: {report:?}"
                );
                assert_eq!(report.files_written, std::slice::from_ref(&target));
                assert_eq!(
                    fs::read(&target).unwrap(),
                    text.replace("Hello", "Hola").as_bytes()
                );
                assert_eq!(fs::read(&unrelated).unwrap(), text.as_bytes());
                if copied {
                    assert_eq!(fs::read(&source).unwrap(), text.as_bytes());
                }
                assert_eq!(entries[0].id, "data/scenario/chapter/a.ks#1");
                assert_eq!(entries[0].source, "Hello.[p]");
            }
        }
    }

    #[test]
    fn c119_script_state_and_choice_value_only() {
        let text =
            "[iscript]\nwindow.flag=1;\n[endscript]\n[glink text=\"Continue\" target=\"*next\"]\n";
        let mut entries = c119_entries(text);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["Continue"]
        );
        entries[0].translation = Some("Continuar".into());
        let (out, written, skipped) = c119_apply(text, &entries).unwrap();
        assert_eq!((written, skipped), (1, 0));
        assert_eq!(out, text.replace("Continue", "Continuar").as_bytes());
        let text = "@iscript\nwindow.x='[glink text=secret]';\n@endscript\n[html]\n<div>hidden</div>\n[endhtml]\nVisible.[p]\n";
        assert_eq!(
            c119_entries(text)
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["Visible.[p]"]
        );
    }

    #[test]
    fn c119_quoted_brackets_adjacent_tags_and_escaped_text() {
        let text = concat!(
            "[eval exp=\"f.x[0]=1\"]\n",
            "[eval exp='f.x[0]=1'][wait time=2]\n",
            "[eval exp=`f.x[0]=1`] [eval exp=f.x[0]]\n",
            "@eval exp=\"f.x[0]=1\"\n",
            "Hello.[p]\n",
            "\\[literal] text[p]\n",
            "[eval exp=\"f.x[0]=1\"]Visible.[p]\n",
        );
        let entries = c119_entries(text);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            [
                "Hello.[p]",
                "\\[literal] text[p]",
                "[eval exp=\"f.x[0]=1\"]Visible.[p]"
            ]
        );
    }

    #[test]
    fn c119_display_names_preserve_references_faces_and_spacing() {
        let text = "[chara_new name=\"akane\" jname=\"あかね\" storage=\"face.png\"]\r\n#akane:happy\n  #  ??? :happy  \r\n";
        let mut entries = c119_entries(text);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["あかね", "???"]
        );
        entries[0].translation = Some("Akane".into());
        entries[1].translation = Some("Desconocida".into());
        let (out, written, _) = c119_apply(text, &entries).unwrap();
        assert_eq!(written, 2);
        assert_eq!(
            out,
            text.replace("あかね", "Akane")
                .replace("???", "Desconocida")
                .as_bytes()
        );
    }

    #[test]
    fn c119_ruby_readings_and_base_spans_are_independent() {
        let text = "[ruby text=\"かん\" name=keep]漢[ruby text=じ]字[l]\n";
        let mut entries = c119_entries(text);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["かん", "漢", "じ", "字"]
        );
        for (entry, replacement) in entries.iter_mut().zip(["kan", "Kan", "ji", "ji"]) {
            entry.translation = Some(replacement.into());
        }
        let (out, written, skipped) = c119_apply(text, &entries).unwrap();
        assert_eq!((written, skipped), (4, 0));
        assert_eq!(
            out,
            b"[ruby text=\"kan\" name=keep]Kan[ruby text=ji]ji[l]\n"
        );
        assert_eq!(
            c119_entries(std::str::from_utf8(&out).unwrap())
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["kan", "Kan", "ji", "ji"]
        );
    }

    #[test]
    fn c119_unquoted_attribute_gains_quotes_when_translation_needs_them() {
        use locust_core::backup::RevisionOriginal;
        let text = "[ruby text=かん]簡[l]\n[glink text=はい target=*yes]\n[glink text=いいえ target=*no]\n";
        let mut entries = c119_entries(text);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["かん", "簡", "はい", "いいえ"]
        );
        for (entry, replacement) in
            entries
                .iter_mut()
                .zip(["kan ji", "Kan", "Seguir adelante", "No \"ahora\""])
        {
            entry.translation = Some(replacement.into());
        }
        let (out, written, skipped) = c119_apply(text, &entries).unwrap();
        assert_eq!((written, skipped), (4, 0));
        let expected = "[ruby text=\"kan ji\"]Kan[l]\n[glink text=\"Seguir adelante\" target=*yes]\n[glink text='No \"ahora\"' target=*no]\n";
        assert_eq!(std::str::from_utf8(&out).unwrap(), expected);
        assert_eq!(
            c119_entries(expected)
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["kan ji", "Kan", "Seguir adelante", "No \"ahora\""]
        );
        // A value that no single quote style can hold as it is.
        let mut both = entries[2].clone();
        both.translation = Some("a \"b\" 'c'".into());
        let (out, written, _) = c119_apply(text, &[both]).unwrap();
        assert_eq!(written, 1);
        assert!(std::str::from_utf8(&out)
            .unwrap()
            .contains("[glink text=\"a “b” 'c'\" target=*yes]"));

        // The next Direct injection retargets the now-quoted slots.
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.ks");
        let current = dir.path().join("scene.ks");
        fs::write(&original, text).unwrap();
        fs::write(&current, expected).unwrap();
        let mut entries =
            entries_from_ks_bytes(text.as_bytes(), "scene.ks", current.clone()).unwrap();
        for (entry, replacement) in entries
            .iter_mut()
            .zip(["kan ji 2", "Kan 2", "Seguir 2", "Ahora no"])
        {
            entry.translation = Some(replacement.into());
        }
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        TyranoPlugin::new()
            .prepare_revision_entries(&mut entries, &originals)
            .unwrap();
        let (out, written, skipped) = apply_ks_translations(
            expected.as_bytes(),
            "scene.ks",
            &entries.iter().collect::<Vec<_>>(),
        )
        .unwrap()
        .unwrap();
        assert_eq!((written, skipped), (4, 0));
        assert_eq!(
            std::str::from_utf8(&out).unwrap(),
            "[ruby text=\"kan ji 2\"]Kan 2[l]\n[glink text=\"Seguir 2\" target=*yes]\n[glink text='Ahora no' target=*no]\n"
        );
    }

    /// A speaker translated to one ASCII word (`#あかね` -> `#Akane`) reads like
    /// a character id, which extraction does not offer. The next Direct
    /// injection must still find it, or every row of the scenario is skipped
    /// (`target_missing` / `source_changed`).
    #[test]
    fn direct_revision_keeps_a_speaker_translated_to_one_ascii_word() {
        use locust_core::backup::RevisionOriginal;
        let text = "#あかね\nこんにちは。[p]\n#あかね:smile\nまたね。[p]\n";
        let mut entries = c119_entries(text);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["あかね", "こんにちは。[p]", "あかね", "またね。[p]"]
        );
        for (entry, translation) in
            entries
                .iter_mut()
                .zip(["Akane", "Hello.[p]", "Akane", "See you.[p]"])
        {
            entry.translation = Some(translation.into());
        }
        let (out, written, skipped) = c119_apply(text, &entries).unwrap();
        assert_eq!((written, skipped), (4, 0));
        let first = "#Akane\nHello.[p]\n#Akane:smile\nSee you.[p]\n";
        assert_eq!(std::str::from_utf8(&out).unwrap(), first);

        // The next Direct injection retargets and rewrites every row.
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.ks");
        let current = dir.path().join("scene.ks");
        fs::write(&original, text).unwrap();
        fs::write(&current, first).unwrap();
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        let revise = |current_text: &str, translations: [&str; 4]| {
            fs::write(&current, current_text).unwrap();
            let mut entries =
                entries_from_ks_bytes(text.as_bytes(), "scene.ks", current.clone()).unwrap();
            for (entry, translation) in entries.iter_mut().zip(translations) {
                entry.translation = Some(translation.into());
            }
            TyranoPlugin::new()
                .prepare_revision_entries(&mut entries, &originals)
                .unwrap();
            let (out, written, skipped) = apply_ks_translations(
                current_text.as_bytes(),
                "scene.ks",
                &entries.iter().collect::<Vec<_>>(),
            )
            .unwrap()
            .unwrap();
            (String::from_utf8(out).unwrap(), written, skipped)
        };
        let second = "#Akari\nHi.[p]\n#Akari:smile\nBye.[p]\n";
        assert_eq!(
            revise(first, ["Akari", "Hi.[p]", "Akari", "Bye.[p]"]),
            (second.to_string(), 4, 0)
        );
        // And again: an unchanged row is skipped, a name with a space is
        // a speaker extraction offers.
        assert_eq!(
            revise(second, ["Akane-san", "Hi.[p]", "Akane san", "Bye![p]"]),
            (
                "#Akane-san\nHi.[p]\n#Akane san:smile\nBye![p]\n".to_string(),
                3,
                1
            )
        );
    }

    /// `#Alice` shows "Alice" unless a character has that id or name.
    #[test]
    fn plain_english_speaker_names_are_offered_unless_a_character_has_them() {
        let speakers = |cast: &str| {
            let dir = tempdir();
            let text = "#Alice\nHello.[p]\n#bob\nHi.[p]\n#Carol:smile\nHey.[p]\n#ALICE\nBye.[p]\n";
            write_tyrano_layout(dir.path(), "scene.ks", text, true);
            write_tyrano_layout(dir.path(), "cast.ks", cast, true);
            let entries = TyranoPlugin::new().extract(dir.path()).unwrap();
            entries
                .into_iter()
                .filter(|entry| entry.tags == ["speaker"])
                .map(|entry| entry.id.rsplit('/').next().unwrap().to_owned() + " " + &entry.source)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            speakers("*start\n"),
            ["scene.ks#1 Alice", "scene.ks#5 Carol", "scene.ks#7 ALICE"]
        );
        assert_eq!(
            speakers("[chara_new name=alice jname=\"Miss A\"]\n"),
            ["scene.ks#5 Carol"]
        );
        assert_eq!(
            speakers("[chara_new name=c1 jname=Carol]\n[voconfig name=Alice sebuf=1]\n"),
            ["scene.ks#5 Carol"]
        );
        // The game computes its ids: any name may be one of them.
        assert!(speakers("[macro name=add]\n[chara_new name=%id]\n[endmacro]\n").is_empty());

        // A voice alone does not make a character of a speaker.
        let dir = tempdir();
        let text = "[voconfig name=店員 sebuf=1]\n#店員\nこんにちは。[p]\n";
        write_tyrano_layout(dir.path(), "scene.ks", text, true);
        let entries = TyranoPlugin::new().extract(dir.path()).unwrap();
        assert_eq!(entries[0].source, "店員");
        assert!(!entries[0].metadata.contains_key(CHARACTER_ID_METADATA));

        // Scripts that were not read may define them as well.
        let speakers = |path: &Path| {
            let entries = TyranoPlugin::new().extract(path).unwrap();
            entries
                .iter()
                .filter(|entry| entry.tags == ["speaker"])
                .count()
        };
        let dir = tempdir();
        let scene = write_tyrano_layout(dir.path(), "scene.ks", "#Alice\nHello.[p]\n", true);
        assert_eq!(speakers(dir.path()), 1);
        assert_eq!(speakers(&scene), 0);
        fs::write(scene.with_file_name("cast.ks"), [0xff, 0xff, 0xff]).unwrap();
        assert_eq!(speakers(dir.path()), 0);
    }

    #[test]
    fn direct_revision_finds_a_plain_english_speaker_again() {
        use locust_core::backup::RevisionOriginal;
        let text = "#Alice\nHello.[p]\n";
        let mut entries = c119_entries(text);
        assert_eq!(entries[0].source, "Alice");
        entries[0].translation = Some("Alicia".into());
        entries[1].translation = Some("Hola.[p]".into());
        let (out, written, _) = c119_apply(text, &entries).unwrap();
        assert_eq!(written, 2);
        assert_eq!(out, b"#Alicia\nHola.[p]\n");
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.ks");
        let current = dir.path().join("scene.ks");
        fs::write(&original, text).unwrap();
        fs::write(&current, &out).unwrap();
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        let mut entries =
            entries_from_ks_bytes(text.as_bytes(), "scene.ks", current.clone()).unwrap();
        entries[0].translation = Some("Ali".into());
        entries[1].translation = Some("Buenas.[p]".into());
        TyranoPlugin::new()
            .prepare_revision_entries(&mut entries, &originals)
            .unwrap();
        let entries: Vec<_> = entries.iter().collect();
        let (out, written, _) = apply_ks_translations(&out, "scene.ks", &entries)
            .unwrap()
            .unwrap();
        assert_eq!(written, 2);
        assert_eq!(out, b"#Ali\nBuenas.[p]\n");
    }

    #[test]
    fn quotes_in_a_translated_choice_become_typographic() {
        for (text, translation, expected) in [
            (
                "[glink text=\"Go\" target=*a]\n",
                "Say \"I'll go\" (\"now\")",
                "[glink text=\"Say “I'll go” (“now”)\" target=*a]\n",
            ),
            (
                "[glink text='Go' target=*a]\n",
                "I'll say \"go\"",
                "[glink text='I’ll say \"go\"' target=*a]\n",
            ),
            (
                "[glink text=Go target=*a]\n",
                "I'll say \"go\"",
                "[glink text=\"I'll say “go”\" target=*a]\n",
            ),
            (
                "[glink text=Go target=*a]\n",
                "I'll go",
                "[glink text=\"I'll go\" target=*a]\n",
            ),
        ] {
            let mut entries = c119_entries(text);
            entries[0].translation = Some(translation.into());
            let (out, written, _) = c119_apply(text, &entries).unwrap();
            assert_eq!(written, 1);
            assert_eq!(std::str::from_utf8(&out).unwrap(), expected);
        }
    }

    /// The game's own character ids (`#akane`) stay out of reach: only lines
    /// that were speaker rows are kept, a stale row naming such a line is
    /// refused, and a padded speaker translation is written trimmed so the
    /// next Direct injection still aligns.
    #[test]
    fn kept_speaker_lines_leave_the_games_own_character_ids_alone() {
        use locust_core::backup::RevisionOriginal;
        let text = "#akane\nこんにちは。[p]\n#あかね\nまたね。[p]\n";
        let mut entries = c119_entries(text);
        assert_eq!(
            entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["scene.ks#2", "scene.ks#3", "scene.ks#4"]
        );
        for (entry, translation) in entries
            .iter_mut()
            .zip(["Hello.[p]", " Akane ", "See you.[p]"])
        {
            entry.translation = Some(translation.into());
        }
        let (out, written, _) = c119_apply(text, &entries).unwrap();
        assert_eq!(written, 3);
        let first = "#akane\nHello.[p]\n#Akane\nSee you.[p]\n";
        assert_eq!(std::str::from_utf8(&out).unwrap(), first);

        // A speaker row naming the game's own id line is refused.
        let mut stale = entries[1].clone();
        stale.id = "scene.ks#1".into();
        stale.translation = Some("Intruder".into());
        let mut report = empty_injection_report();
        assert!(apply_ks_translations_with_report(
            first.as_bytes(),
            "scene.ks",
            &[&stale],
            false,
            &mut report
        )
        .unwrap()
        .is_none());
        assert_eq!(report.skip_reasons.get("source_changed"), Some(&1));

        // The next Direct injection rewrites every row and only them.
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.ks");
        let current = dir.path().join("scene.ks");
        fs::write(&original, text).unwrap();
        fs::write(&current, first).unwrap();
        let mut entries =
            entries_from_ks_bytes(text.as_bytes(), "scene.ks", current.clone()).unwrap();
        for (entry, translation) in entries.iter_mut().zip(["Hi.[p]", "Akari", "Bye.[p]"]) {
            entry.translation = Some(translation.into());
        }
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        TyranoPlugin::new()
            .prepare_revision_entries(&mut entries, &originals)
            .unwrap();
        let (out, written, skipped) = apply_ks_translations(
            first.as_bytes(),
            "scene.ks",
            &entries.iter().collect::<Vec<_>>(),
        )
        .unwrap()
        .unwrap();
        assert_eq!((written, skipped), (3, 0));
        assert_eq!(
            std::str::from_utf8(&out).unwrap(),
            "#akane\nHi.[p]\n#Akari\nBye.[p]\n"
        );
    }

    #[test]
    fn engine_space_detection_reads_the_parser_then_the_version_then_the_config() {
        let old_parser: &[u8] =
            b"//\xe7\xa9\xba\xe7\x99\xbd\xe5\x89\x8a\xe9\x99\xa4 if(c ==\" \"){ c =\"\"; }";
        let new_parser: &[u8] = b"var keepSpaceConfig = that.kag.config.KeepSpaceInParameterValue;";
        let v460: &[u8] = b"tyrano.plugin.kag ={\n\n    version:450,\n";
        let builder: &[u8] = b"tyrano.plugin.kag={version:500,tyrano:null,";
        let master: &[u8] = b"tyrano.plugin.kag = {\n    version: 520,\n    game_version: \"0.0\",";
        let game_version_first: &[u8] =
            b"tyrano.plugin.kag = { game_version: \"0.0\", version: 520,";
        let level = |n: &str| format!(";KeepSpaceInParameterValue = {n}; // note\r\n").into_bytes();
        let strips = engine_strips_parameter_spaces;
        // The parser decides first, then the version.
        assert!(strips(Some(old_parser), Some(master), None));
        assert!(!strips(Some(new_parser), Some(v460), None));
        assert!(strips(Some(new_parser), None, Some(&level("1"))));
        assert!(!strips(Some(new_parser), None, Some(&level("2"))));
        assert!(strips(None, Some(v460), None));
        assert!(strips(None, Some(builder), None));
        assert!(!strips(None, Some(master), None));
        assert!(!strips(None, Some(game_version_first), None));
        assert!(strips(None, Some(master), Some(&level("1"))));
        // Without either file, a V515+ template's `Config.tjs` line decides.
        assert!(!strips(None, None, Some(&level("2"))));
        assert!(strips(None, None, Some(&level("1"))));
        // An engine that cannot be read is taken to delete them.
        assert!(strips(None, None, None));
        assert!(strips(None, Some(b"var version = 520;"), None));
        // `Config.tjs` is read the way the engine's compileConfig reads it.
        let config = b"// ;KeepSpaceInParameterValue = 1;\r\n;KeepSpaceInParameterValue = \"1\";\r\n  ;KeepSpaceInParameterValue = 3; // last wins\r\n";
        assert_eq!(
            config_value(config, "KeepSpaceInParameterValue").as_deref(),
            Some("3")
        );
        assert_eq!(
            config_value(&config[..72], "KeepSpaceInParameterValue").as_deref(),
            Some("1")
        );
        assert_eq!(
            config_value(
                b"KeepSpaceInParameterValue = 1",
                "KeepSpaceInParameterValue"
            ),
            None
        );
        // Where the engine sits next to a scenario.
        assert_eq!(archive_engine_prefix("app/data/scenario/first.ks"), "app/");
        assert_eq!(archive_engine_prefix("data\\scenario\\sub\\first.ks"), "");
        assert_eq!(
            scenario_engine_root(Path::new("g/data/scenario/sub/a.ks"), Path::new("x")),
            PathBuf::from("g")
        );
        assert_eq!(
            scenario_engine_root(Path::new("g/other/a.ks"), Path::new("x")),
            PathBuf::from("x")
        );
    }

    /// Engines before V515 delete every space inside a quoted parameter, so
    /// translated parameters and the speaker names that must match a `jname`
    /// spell each space `&nbsp;`. Dialogue keeps its spaces.
    #[test]
    fn spaces_in_parameters_are_written_as_nbsp_when_the_engine_deletes_them() {
        let text = "[chara_new name=mj jname=\"メアリー\"]\n#メアリー:smile\nこんにちは。[p]\n[glink text=\"はい\" target=*a][ruby text=かな]仮[l]\n[glink text=\"New&nbsp;Game\" target=*b]\n";
        let mut entries = c119_entries(text);
        let translations = HashMap::from([
            ("1:attr:0:jname", "Mary Jane"),
            ("2", " Mary Jane "),
            ("3", "Hello there.[p]"),
            ("4:attr:0:text", " Yes, I'll go"),
            ("4:attr:1:text", "ka na"),
            ("4:text:0", "Ka na"),
            ("5:attr:0:text", "New Game"),
        ]);
        for entry in &mut entries {
            let locator = entry.id.rsplit_once('#').unwrap().1;
            entry.translation = Some(translations[locator].into());
        }
        assert_eq!(entries.len(), translations.len());
        let apply = |strip_spaces| {
            let mut report = empty_injection_report();
            let out = apply_ks_translations_with_report(
                text.as_bytes(),
                "scene.ks",
                &entries.iter().collect::<Vec<_>>(),
                strip_spaces,
                &mut report,
            )
            .unwrap()
            .unwrap();
            (
                String::from_utf8(out.0).unwrap(),
                out.1,
                report.skip_reasons,
            )
        };
        let (out, written, skipped) = apply(true);
        assert_eq!(
            out,
            "[chara_new name=mj jname=\"Mary&nbsp;Jane\"]\n#Mary&nbsp;Jane:smile\nHello there.[p]\n[glink text=\"Yes,&nbsp;I'll&nbsp;go\" target=*a][ruby text=ka&nbsp;na]Ka na[l]\n[glink text=\"New&nbsp;Game\" target=*b]\n"
        );
        // `New Game` is what the source already says.
        assert_eq!((written, skipped.get("unchanged")), (6, Some(&1)));
        // The speaker still names the character, and re-extraction offers both.
        assert_eq!(
            c119_entries(&out)
                .iter()
                .filter(|e| e.source == "Mary&nbsp;Jane")
                .count(),
            2
        );
        // Engines that keep the spaces get the text as typed.
        let (out, written, _) = apply(false);
        assert_eq!(
            out,
            "[chara_new name=mj jname=\"Mary Jane\"]\n#Mary Jane:smile\nHello there.[p]\n[glink text=\" Yes, I'll go\" target=*a][ruby text=\"ka na\"]Ka na[l]\n[glink text=\"New Game\" target=*b]\n"
        );
        assert_eq!(written, 7);
        // A speaker name is never written as script or a macro parameter.
        for evaluated in ["&f.name", " %name"] {
            let mut speaker = entries[1].clone();
            speaker.translation = Some(evaluated.into());
            let mut report = empty_injection_report();
            assert!(apply_ks_translations_with_report(
                text.as_bytes(),
                "scene.ks",
                &[&speaker],
                true,
                &mut report,
            )
            .unwrap()
            .is_none());
            assert_eq!(report.skip_reasons.get("invalid_translation"), Some(&1));
        }
    }

    #[test]
    fn injection_reads_each_games_engine_before_writing_spaces() {
        const OLD_PARSER: &str = "if(c ==\" \"){ c =\"\"; }";
        const NEW_PARSER: &str = "that.kag.config.KeepSpaceInParameterValue";
        let scenario = "[glink text=\"はい\" target=*a]\n";
        let encoded = "[glink text=\"Yes&nbsp;sir\" target=*a]\n";
        let spaced = "[glink text=\"Yes sir\" target=*a]\n";
        for kind in ["loose", "asar", "nw"] {
            for (parser, kag, config, expected) in [
                (Some(OLD_PARSER), None, None, encoded),
                (Some(NEW_PARSER), None, None, spaced),
                (
                    Some(NEW_PARSER),
                    None,
                    Some(";KeepSpaceInParameterValue = 1;\n"),
                    encoded,
                ),
                (
                    None,
                    Some("tyrano.plugin.kag ={\n    version:450,"),
                    None,
                    encoded,
                ),
                (
                    None,
                    Some("tyrano.plugin.kag = {\n    version: 520,"),
                    None,
                    spaced,
                ),
                (
                    None,
                    None,
                    Some(";KeepSpaceInParameterValue = 2;\n"),
                    spaced,
                ),
                (None, None, None, encoded),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let game = dir.path().join("game");
                let mut files = vec![("data/scenario/main.ks", scenario)];
                files.extend(parser.map(|p| (KAG_PARSER_JS, p)));
                files.extend(kag.map(|k| (KAG_JS, k)));
                files.extend(config.map(|c| (CONFIG_TJS, c)));
                let archive = match kind {
                    "loose" => {
                        for (rel, text) in &files {
                            let path = game.join(rel);
                            fs::create_dir_all(path.parent().unwrap()).unwrap();
                            fs::write(path, text).unwrap();
                        }
                        game.join("data/scenario/main.ks")
                    }
                    _ => {
                        let members: Vec<(String, Vec<u8>)> = files
                            .iter()
                            .map(|(rel, text)| ((*rel).into(), text.as_bytes().to_vec()))
                            .collect();
                        let path = c122_path(&game, kind);
                        fs::create_dir_all(path.parent().unwrap()).unwrap();
                        let bytes = if kind == "asar" {
                            tyrano_asar::write_asar(&members).unwrap()
                        } else {
                            use std::io::{Cursor, Write};
                            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
                            for (name, bytes) in &members {
                                writer
                                    .start_file(name, zip::write::SimpleFileOptions::default())
                                    .unwrap();
                                writer.write_all(bytes).unwrap();
                            }
                            writer.finish().unwrap().into_inner()
                        };
                        fs::write(&path, bytes).unwrap();
                        path
                    }
                };
                let plugin = TyranoPlugin::new();
                let mut entries = plugin.extract(&game).unwrap();
                assert_eq!(entries.len(), 1, "{kind} {parser:?} {kag:?}");
                entries[0].translation = Some("Yes sir".into());
                let report = plugin.inject(&game, &entries).unwrap();
                assert_eq!(report.strings_written, 1, "{kind} {kag:?}: {report:?}");
                let written = if kind == "loose" {
                    fs::read(&archive).unwrap()
                } else {
                    c122_members(&archive, kind)["data/scenario/main.ks"].clone()
                };
                assert_eq!(
                    String::from_utf8(written).unwrap(),
                    expected,
                    "{kind} {parser:?} {kag:?} {config:?}"
                );
            }
        }
    }

    /// The next Direct injection finds the `&nbsp;` values it wrote, and a
    /// translation that only differs by them is already in place.
    #[test]
    fn direct_revision_retargets_values_written_with_nbsp() {
        use locust_core::backup::RevisionOriginal;
        let text =
            "[chara_new name=mj jname=\"メアリー\"]\n#メアリー\n[glink text=\"はい\" target=*a]\n";
        let first = "[chara_new name=mj jname=\"Mary&nbsp;Jane\"]\n#Mary&nbsp;Jane\n[glink text=\"Yes&nbsp;sir\" target=*a]\n";
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.ks");
        let current = dir.path().join("scene.ks");
        fs::write(&original, text).unwrap();
        fs::write(&current, first).unwrap();
        let mut entries =
            entries_from_ks_bytes(text.as_bytes(), "scene.ks", current.clone()).unwrap();
        for (entry, translation) in entries.iter_mut().zip(["Mary Jane", "Mary Ann", "Yes sir"]) {
            entry.translation = Some(translation.into());
        }
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        TyranoPlugin::new()
            .prepare_revision_entries(&mut entries, &originals)
            .unwrap();
        let mut report = empty_injection_report();
        let (out, written, _) = apply_ks_translations_with_report(
            first.as_bytes(),
            "scene.ks",
            &entries.iter().collect::<Vec<_>>(),
            true,
            &mut report,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (written, report.skip_reasons.get("unchanged")),
            (1, Some(&2))
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            first.replace("#Mary&nbsp;Jane", "#Mary&nbsp;Ann")
        );
    }

    /// TyranoBuilder writes `[chara_new name="アキラ" jname="アキラ"]` and
    /// `#アキラ` speakers. A speaker named by a character id resolves through
    /// it and the engine shows the character's (translated) `jname`, so the
    /// line keeps the id. Writing the translation instead breaks the lookup
    /// whenever it differs from the final `jname`: focus, voice and faces are
    /// lost, and `#アキラ:smile` stalls the scenario.
    #[test]
    fn speakers_named_by_a_character_id_keep_the_id() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path();
        let scenario = game.join("data/scenario");
        fs::create_dir_all(scenario.join("system")).unwrap();
        let define = scenario.join("system/chara_define.ks");
        fs::write(
            &define,
            "[chara_new  name=\"アキラ\"  jname=\"アキラ\"  storage=\"chara/1/akira1.png\"  ]\n",
        )
        .unwrap();
        let scene = scenario.join("scene1.ks");
        fs::write(
            &scene,
            "#アキラ:smile\nこんにちは。[p]\n#店員\nいらっしゃい。[p]\n",
        )
        .unwrap();
        let plugin = TyranoPlugin::new();
        let mut entries = plugin.extract(game).unwrap();
        let mut speakers: Vec<_> = entries
            .iter()
            .filter(|e| e.tags.iter().any(|t| t == "speaker"))
            .map(|e| {
                (
                    e.source.clone(),
                    e.metadata.get("tyrano_character_id").cloned(),
                )
            })
            .collect();
        speakers.sort_by(|a, b| a.0.cmp(&b.0));
        assert!(entries
            .iter()
            .any(|e| e.context.as_deref() == Some(CHARACTER_ID_CONTEXT)));
        assert_eq!(
            speakers,
            [
                ("アキラ".to_string(), Some(serde_json::json!("アキラ"))),
                ("店員".to_string(), None)
            ]
        );
        let translations = HashMap::from([
            ("アキラ", "Akira-kun"),
            ("こんにちは。[p]", "Hello.[p]"),
            ("店員", "Clerk"),
            ("いらっしゃい。[p]", "Welcome.[p]"),
        ]);
        for entry in &mut entries {
            entry.translation = Some(translations[entry.source.as_str()].into());
        }
        // The jname row says "Akira": the speaker row's own translation differs.
        entries
            .iter_mut()
            .find(|e| e.id.contains(":attr:"))
            .unwrap()
            .translation = Some("Akira".into());
        let report = plugin.inject(game, &entries).unwrap();
        assert_eq!(
            fs::read_to_string(&scene).unwrap(),
            "#アキラ:smile\nHello.[p]\n#Clerk\nWelcome.[p]\n"
        );
        assert_eq!(
            fs::read_to_string(&define).unwrap(),
            "[chara_new  name=\"アキラ\"  jname=\"Akira\"  storage=\"chara/1/akira1.png\"  ]\n"
        );
        assert_eq!(
            (report.strings_written, report.skip_reasons.get("unchanged")),
            (4, Some(&1))
        );
    }

    /// Archives mark and keep the id the same way, whichever loop reads them.
    #[test]
    fn character_id_speakers_keep_the_id_in_archives() {
        let scenario =
            "[chara_new name=\"アキラ\" jname=\"アキラ\"]\n#アキラ:smile\nこんにちは。[p]\n";
        for kind in ["asar", "nw", "exe"] {
            let dir = tempfile::tempdir().unwrap();
            let archive = c122_path(dir.path(), kind);
            fs::create_dir_all(archive.parent().unwrap()).unwrap();
            fs::write(&archive, c122_archive_with(kind, scenario, C122_NEW_PARSER)).unwrap();
            let plugin = TyranoPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            for entry in &mut entries {
                let marked = entry.metadata.contains_key(CHARACTER_ID_METADATA);
                assert_eq!(marked, entry.tags.iter().any(|t| t == "speaker"), "{kind}");
                entry.translation = Some(
                    match entry.source.as_str() {
                        "アキラ" if marked => "Akira-kun",
                        "アキラ" => "Akira",
                        _ => "Hello.[p]",
                    }
                    .into(),
                );
            }
            assert_eq!(entries.len(), 3, "{kind}");
            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(report.strings_written, 2, "{kind}");
            assert_eq!(
                String::from_utf8(
                    c122_members(&archive, kind)
                        .remove("data/scenario/main.ks")
                        .unwrap()
                )
                .unwrap(),
                "[chara_new name=\"アキラ\" jname=\"Akira\"]\n#アキラ:smile\nHello.[p]\n",
                "{kind}"
            );
        }
    }

    /// An engine that deletes spaces inside parameters registered
    /// `name="Mary Jane"` as `MaryJane`: `#Mary Jane` never resolves there,
    /// so it is written as translated. Other engines keep the id.
    #[test]
    fn spaced_character_ids_keep_the_id_only_where_the_engine_keeps_spaces() {
        let text = "[chara_new name=\"Mary Jane\" jname=\"Mary Jane\"]\n#Mary Jane\nHi.[p]\n";
        let mut entries =
            entries_from_ks_bytes(text.as_bytes(), "scene.ks", "scene.ks".into()).unwrap();
        mark_kept_speakers(
            &mut entries,
            &character_ids(text.as_bytes(), "scene.ks")
                .into_iter()
                .collect(),
        );
        for entry in &mut entries {
            entry.translation = Some(
                if entry.source == "Hi.[p]" {
                    "Hola.[p]"
                } else {
                    "Mary"
                }
                .into(),
            );
        }
        let rows: Vec<_> = entries.iter().collect();
        for (strip, speaker) in [(false, "Mary Jane"), (true, "Mary")] {
            let mut report = empty_injection_report();
            let (out, _, _) = apply_ks_translations_with_report(
                text.as_bytes(),
                "scene.ks",
                &rows,
                strip,
                &mut report,
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("[chara_new name=\"Mary Jane\" jname=\"Mary\"]\n#{speaker}\nHola.[p]\n")
            );
        }
    }

    /// An earlier injection may have written a translation over the id. The
    /// next Direct injection puts the id back.
    #[test]
    fn direct_revision_restores_a_character_id_speaker() {
        use locust_core::backup::RevisionOriginal;
        let text = "#アキラ:smile\nこんにちは。[p]\n";
        let earlier = "#Akira:smile\nHello.[p]\n";
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.ks");
        let current = dir.path().join("scene.ks");
        fs::write(&original, text).unwrap();
        fs::write(&current, earlier).unwrap();
        let mut entries =
            entries_from_ks_bytes(text.as_bytes(), "scene.ks", current.clone()).unwrap();
        // Only the speaker slot reads the marker.
        for entry in &mut entries {
            entry
                .metadata
                .insert("tyrano_character_id".into(), serde_json::json!("アキラ"));
        }
        for (entry, translation) in entries.iter_mut().zip(["Akira", "Hi.[p]"]) {
            entry.translation = Some(translation.into());
        }
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        TyranoPlugin::new()
            .prepare_revision_entries(&mut entries, &originals)
            .unwrap();
        let (out, written, skipped) = apply_ks_translations(
            earlier.as_bytes(),
            "scene.ks",
            &entries.iter().collect::<Vec<_>>(),
        )
        .unwrap()
        .unwrap();
        assert_eq!((written, skipped), (2, 0));
        assert_eq!(String::from_utf8(out).unwrap(), "#アキラ:smile\nHi.[p]\n");
    }

    /// Visible text set by `ptext`, `mtext`, TyranoBuilder's `tb_ptext_show`
    /// macro and `[dialog]` is offered for translation. Only lines that had no
    /// slot before gain these, so no saved row id or guard changes, and values
    /// with no letter (counters) are not offered.
    #[test]
    fn visible_text_tags_are_extracted_on_lines_without_dialogue() {
        let text = concat!(
            "[tb_ptext_show  x=\"1\"  y=\"1\"  text=\"Day&nbsp;1&nbsp;06:00\"  edge=\"0x0313fa\"  ]\n",
            "[ptext layer=0 x=10 y=10 text=\"第一章\"]\n",
            "[mtext text=終わり]\n",
            "[dialog type=confirm text=\"セーブしますか？\" label_ok=\"はい\" label_cancel=\"いいえ\"]\n",
            "[ptext name=score overwrite=true text=\"100\"][ptext text=\"1&nbsp;-&nbsp;<b>2</b>\"]\n",
            "[dialog_config_ok text=\"決定\"][button graphic=a.png hint=\"戻る\"]\n",
            "こんにちは[ptext text=\"看板\"]。[p]\n",
            "[glink text=\"はい\" target=*a][ptext text=\"選んで\"]\n",
            "@ptext layer=0 text=\"幕間\"\n",
        );
        let entries =
            entries_from_ks_bytes(text.as_bytes(), "scene.ks", "scene.ks".into()).unwrap();
        let rows: Vec<_> = entries
            .iter()
            .map(|e| (e.id.as_str(), e.source.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("scene.ks#1:attr:0:text", "Day&nbsp;1&nbsp;06:00"),
                ("scene.ks#2:attr:0:text", "第一章"),
                ("scene.ks#3:attr:0:text", "終わり"),
                ("scene.ks#4:attr:0:text", "セーブしますか？"),
                ("scene.ks#4:attr:0:label_ok", "はい"),
                ("scene.ks#4:attr:0:label_cancel", "いいえ"),
                ("scene.ks#7", "こんにちは[ptext text=\"看板\"]。[p]"),
                ("scene.ks#8:attr:0:text", "はい"),
                ("scene.ks#9:attr:0:text", "幕間"),
            ]
        );
        // The glink keeps the guard earlier versions saved for it.
        assert_eq!(
            entries[7].metadata["tyrano_guard"],
            serde_json::json!(["[glink text=\"", "\" target=*a][ptext text=\"選んで\"]"])
        );

        let translations = HashMap::from([
            ("Day&nbsp;1&nbsp;06:00", "Day 1, 6:00"),
            ("第一章", "Chapter One"),
            ("終わり", "The End"),
            ("セーブしますか？", "Save now?"),
            ("はい", "Yes"),
            ("いいえ", "No"),
            (
                "こんにちは[ptext text=\"看板\"]。[p]",
                "Hello[ptext text=\"看板\"].[p]",
            ),
            ("幕間", "Interlude"),
        ]);
        let mut entries = entries;
        for entry in &mut entries {
            entry.translation = Some(translations[entry.source.as_str()].into());
        }
        let rows: Vec<_> = entries.iter().collect();
        let middle = "[ptext name=score overwrite=true text=\"100\"][ptext text=\"1&nbsp;-&nbsp;<b>2</b>\"]\n\
            [dialog_config_ok text=\"決定\"][button graphic=a.png hint=\"戻る\"]\n\
            Hello[ptext text=\"看板\"].[p]\n\
            [glink text=\"Yes\" target=*a][ptext text=\"選んで\"]\n";
        for (strip, space) in [(false, " "), (true, "&nbsp;")] {
            let mut report = empty_injection_report();
            let (out, written, skipped) = apply_ks_translations_with_report(
                text.as_bytes(),
                "scene.ks",
                &rows,
                strip,
                &mut report,
            )
            .unwrap()
            .unwrap();
            assert_eq!((written, skipped), (9, 0), "{:?}", report.skip_reasons);
            let quoted = |value: &str| value.replace(' ', space);
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!(
                    "[tb_ptext_show  x=\"1\"  y=\"1\"  text=\"{}\"  edge=\"0x0313fa\"  ]\n\
                     [ptext layer=0 x=10 y=10 text=\"{}\"]\n\
                     [mtext text={}]\n\
                     [dialog type=confirm text=\"{}\" label_ok=\"Yes\" label_cancel=\"No\"]\n\
                     {middle}@ptext layer=0 text=\"Interlude\"\n",
                    quoted("Day 1, 6:00"),
                    quoted("Chapter One"),
                    if strip {
                        "The&nbsp;End".to_string()
                    } else {
                        "\"The End\"".to_string()
                    },
                    quoted("Save now?"),
                )
            );
        }
    }

    /// A translation with no letter (`第一章` -> `1`) keeps its slot, so the
    /// next Direct revision still aligns the file and rewrites every row.
    #[test]
    fn letterless_translations_keep_direct_revisions_aligned() {
        use locust_core::backup::RevisionOriginal;
        let text = "[ptext text=\"第一章\"]\n#店員\nいらっしゃい。[p]\n";
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.ks");
        let current = dir.path().join("scene.ks");
        fs::write(&original, text).unwrap();
        let generation = |translations: [&str; 3]| {
            let mut entries =
                entries_from_ks_bytes(text.as_bytes(), "scene.ks", current.clone()).unwrap();
            for (entry, translation) in entries.iter_mut().zip(translations) {
                entry.translation = Some(translation.into());
            }
            entries
        };
        let first = generation(["1", "Clerk", "Welcome.[p]"]);
        let (first, written, _) = apply_ks_translations(
            text.as_bytes(),
            "scene.ks",
            &first.iter().collect::<Vec<_>>(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(written, 3);
        fs::write(&current, &first).unwrap();

        let mut second = generation(["2", "Clerk!", "Welcome![p]"]);
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        TyranoPlugin::new()
            .prepare_revision_entries(&mut second, &originals)
            .unwrap();
        let (out, written, skipped) =
            apply_ks_translations(&first, "scene.ks", &second.iter().collect::<Vec<_>>())
                .unwrap()
                .unwrap();
        assert_eq!((written, skipped), (3, 0));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[ptext text=\"2\"]\n#Clerk!\nWelcome![p]\n"
        );
    }

    #[test]
    fn letters_are_counted_outside_html_entities() {
        for (value, expected) in [
            ("Day&nbsp;1", true),
            ("&nbsp;", false),
            ("&#12354;", false),
            ("100", false),
            ("A&B", true),
            ("&amp", true),
            ("第一章", true),
            ("1&nbsp;-&nbsp;2", false),
            ("<b>100</b>", false),
            ("<b>Hi</b>", true),
            ("1 < 2", false),
            ("a<b", true),
            ("3<5 and 7>2", true),
            ("<!-- x --> 1", false),
        ] {
            assert_eq!(has_letters(value), expected, "{value}");
        }
    }

    /// A speaker the game computes (`#&f.name`, a macro's `#%who`) keeps its
    /// expression: a translation would replace the computed name, often one
    /// the player chose, with fixed text or break the expression.
    #[test]
    fn dynamic_speakers_keep_their_expression() {
        let dir = tempfile::tempdir().unwrap();
        let scenario = dir.path().join("data/scenario");
        fs::create_dir_all(&scenario).unwrap();
        let file = scenario.join("scene.ks");
        // `# &f.name`: the engine trims the name. `%who|名無し` shows its
        // default when the macro gets no `who`.
        let text = "#&f.name:smile\nこんにちは。[p]\n[macro name=say]\n#%who\n[endmacro]\n[macro name=ask]\n#%who|名無し\n[endmacro]\n# &f.name\nまたね。[p]\n#店員\nいらっしゃい。[p]\n";
        fs::write(&file, text).unwrap();
        let plugin = TyranoPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        let mut speakers: Vec<_> = entries
            .iter()
            .filter(|e| e.tags.iter().any(|t| t == "speaker"))
            .map(|e| {
                (
                    e.source.as_str(),
                    e.context.as_deref() == Some(DYNAMIC_SPEAKER_CONTEXT),
                )
            })
            .collect();
        speakers.sort();
        assert_eq!(
            speakers,
            [
                ("%who", true),
                ("%who|名無し", true),
                ("&f.name", true),
                ("&f.name", true),
                ("店員", false)
            ]
        );
        for entry in &mut entries {
            entry.translation = Some(
                match entry.source.as_str() {
                    "&f.name" => "Alice",
                    "%who" => "Who",
                    "%who|名無し" => "Who|Nameless",
                    "またね。[p]" => "Bye.[p]",
                    "店員" => "Clerk",
                    "こんにちは。[p]" => "Hello.[p]",
                    _ => "Welcome.[p]",
                }
                .into(),
            );
        }
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "#&f.name:smile\nHello.[p]\n[macro name=say]\n#%who\n[endmacro]\n[macro name=ask]\n#%who|名無し\n[endmacro]\n# &f.name\nBye.[p]\n#Clerk\nWelcome.[p]\n"
        );
        assert_eq!(
            (report.strings_written, report.skip_reasons.get("unchanged")),
            (4, Some(&4))
        );
    }

    #[test]
    fn c119_attribute_allowlist_and_literal_syntax() {
        let text = concat!(
            "@glink text='Continue' target=*next\n",
            "[glink text=`Next` target=*last]\n",
            "[glink text=&f.choice][glink text=%label][chara_new jname=&f.name]\n",
            "[eval text=secret exp='f.x[0]'][button text=technical]\n",
        );
        let mut entries = c119_entries(text);
        assert_eq!(
            entries
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["Continue", "Next"]
        );
        entries[0].translation = Some("Seguir".into());
        entries[1].translation = Some("Después".into());
        assert_eq!(
            c119_apply(text, &entries).unwrap().0,
            text.replace("Continue", "Seguir")
                .replace("Next", "Después")
                .as_bytes()
        );
        // A quote of the translation never ends the value.
        entries[0].translation = Some("bad' target=*oops".into());
        assert_eq!(
            c119_apply(text, &entries[..1]).unwrap().0,
            text.replace("Continue", "bad’ target=*oops").as_bytes()
        );
        for replacement in ["&f.code", "line\nbreak"] {
            entries[0].translation = Some(replacement.into());
            assert!(
                c119_apply(text, &entries[..1]).is_none(),
                "unsafe attribute {replacement:?}"
            );
        }
    }

    #[test]
    fn c119_stale_legacy_and_duplicate_locators_are_rejected() {
        let text = "Actual.[p]\n[eval exp=\"f.x[0]=1\"]\n[iscript]\nwindow.x=1;\n[endscript]\n";
        for (id, source) in [
            ("scene.ks#1", "Old.[p]"),
            ("scene.ks#2", "[eval exp=\"f.x[0]=1\"]"),
            ("scene.ks#4", "window.x=1;"),
        ] {
            let mut entry = StringEntry::new(id, source, PathBuf::from("scene.ks"));
            entry.translation = Some(format!("Translated {source}"));
            assert!(c119_apply(text, &[entry]).is_none(), "unsafe old row {id}");
        }
        let mut entries = c119_entries("Actual.[p]\n");
        entries[0].translation = Some("First.[p]".into());
        let mut duplicate = entries[0].clone();
        duplicate.translation = Some("Second.[p]".into());
        entries.push(duplicate);
        assert!(c119_apply("Actual.[p]\n", &entries).is_none());
    }

    #[test]
    fn c119_missing_or_changed_controls_never_write() {
        let text = "Hello.[p]\n";
        let mut entries = c119_entries(text);
        for replacement in [
            "Hola.",
            "Hola.[r]",
            "[eval exp=evil]Hola.[p]",
            "Hola.[p]\nNew line",
        ] {
            entries[0].translation = Some(replacement.into());
            assert!(
                c119_apply(text, &entries).is_none(),
                "unsafe dialogue {replacement:?}"
            );
        }
    }

    #[test]
    fn c119_preserves_bom_mixed_delimiters_and_no_final_newline() {
        let text = "\u{feff}; keep\r\nHello.[p]\n; bare\r; still here\r\nLast.[l]";
        let mut entries = c119_entries(text);
        let entry = entries
            .iter_mut()
            .find(|e| e.source == "Hello.[p]")
            .unwrap();
        entry.translation = Some("Hola.[p]".into());
        assert_eq!(
            c119_apply(text, &entries).unwrap().0,
            text.replace("Hello", "Hola").as_bytes()
        );
    }

    #[test]
    fn c119_verified_revision_retargets_only_matching_original_slots() {
        use locust_core::backup::RevisionOriginal;
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.ks");
        let current = dir.path().join("scene.ks");
        let source = "Hello.[p]\n[glink text=\"Continue\" target=*next]\n";
        fs::write(&original, source).unwrap();
        fs::write(
            &current,
            "First.[p]\n[glink text=\"First choice\" target=*next]\n",
        )
        .unwrap();
        let mut entries =
            entries_from_ks_bytes(source.as_bytes(), "scene.ks", current.clone()).unwrap();
        for entry in &mut entries {
            entry.translation = Some(
                entry
                    .source
                    .replace("Hello", "Second")
                    .replace("Continue", "Second choice"),
            );
        }
        let originals = HashMap::from([(
            current.clone(),
            RevisionOriginal::capture(&original).unwrap(),
        )]);
        TyranoPlugin::new()
            .prepare_revision_entries(&mut entries, &originals)
            .unwrap();
        assert_eq!(entries[0].source, "First.[p]");
        let bytes = fs::read(&current).unwrap();
        let (out, written, skipped) =
            apply_ks_translations(&bytes, "scene.ks", &entries.iter().collect::<Vec<_>>())
                .unwrap()
                .unwrap();
        assert_eq!((written, skipped), (2, 0));
        assert_eq!(
            out,
            b"Second.[p]\n[glink text=\"Second choice\" target=*next]\n"
        );
        // Unverified rows cannot acquire a new source from the current file.
        let mut stale =
            entries_from_ks_bytes(source.as_bytes(), "scene.ks", current.clone()).unwrap();
        stale[0].source = "Unrelated.[p]".into();
        TyranoPlugin::new()
            .prepare_revision_entries(&mut stale, &originals)
            .unwrap();
        assert_eq!(stale[0].source, "Unrelated.[p]");
        // A changed command target prevents retargeting the old attributes.
        fs::write(
            &current,
            "First.[p]\n[glink text=\"First choice\" target=*other]\n",
        )
        .unwrap();
        let mut drifted = entries_from_ks_bytes(source.as_bytes(), "scene.ks", current).unwrap();
        TyranoPlugin::new()
            .prepare_revision_entries(&mut drifted, &originals)
            .unwrap();
        assert_eq!(drifted[1].source, "Continue");
    }

    #[test]
    fn held_lock_injects_loose_and_archive_without_releasing_exclusion() {
        for packed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            let path = if packed {
                let path = root.path().join("package.nw");
                fs::write(&path, build_nw_zip_bytes(sample_scenario())).unwrap();
                path
            } else {
                write_tyrano_layout(root.path(), "scene.ks", sample_scenario(), false)
            };
            let original = fs::read(&path).unwrap();
            let plugin = TyranoPlugin::new();
            let mut entries = plugin.extract(root.path()).unwrap();
            entries.retain(|e| e.source == "This is narration.");
            assert_eq!(entries.len(), 1);
            entries[0].translation = Some("Texto traducido.".into());
            let wrong = GameLock::acquire(other.path()).unwrap();
            assert!(plugin
                .inject_under_lock(root.path(), &entries, &wrong)
                .is_err());
            assert_eq!(fs::read(&path).unwrap(), original);
            let lock = GameLock::acquire(root.path()).unwrap();
            assert!(plugin.inject(root.path(), &entries).is_err());
            assert_eq!(fs::read(&path).unwrap(), original);
            let report = plugin
                .inject_under_lock(root.path(), &entries, &lock)
                .unwrap();
            assert_eq!(report.strings_written, 1, "{report:?}");
            assert!(plugin
                .extract(root.path())
                .unwrap()
                .iter()
                .any(|e| e.source == "Texto traducido."));
            assert!(GameLock::acquire(root.path()).is_err());
            drop(lock);
            assert!(GameLock::acquire(root.path()).is_ok());
        }
    }

    #[test]
    fn all_packed_formats_roundtrip_quoted_text_and_preserve_unrelated_sidecars() {
        for kind in ["asar", "nw", "exe"] {
            let dir = tempfile::tempdir().unwrap();
            let (path, bytes) = match kind {
                "asar" => (
                    dir.path().join("app.asar"),
                    crate::tyrano_asar::write_asar(&[(
                        "data/scenario/scene1.ks".into(),
                        sample_scenario().as_bytes().to_vec(),
                    )])
                    .unwrap(),
                ),
                "nw" => (
                    dir.path().join("package.nw"),
                    build_nw_zip_bytes(sample_scenario()),
                ),
                _ => {
                    let mut bytes = b"MZ\x90\x00NEUTRAL_STUB".to_vec();
                    bytes.extend(build_nw_zip_bytes(sample_scenario()));
                    (dir.path().join("data.exe"), bytes)
                }
            };
            fs::write(&path, &bytes).unwrap();
            let sidecar = std::path::PathBuf::from(format!("{}.locust-old", path.display()));
            fs::create_dir(&sidecar).unwrap();
            fs::write(sidecar.join("sentinel"), b"recursive exact bytes").unwrap();
            let plugin = TyranoPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            let translated = "He said \"hello\"; it's C:\\folder.";
            for e in &mut entries {
                if e.source == "This is narration." {
                    e.translation = Some(translated.into());
                }
            }
            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(report.strings_written, 1, "{kind}: {report:?}");
            assert_eq!(fs::read(backup_path(&report)).unwrap(), bytes);
            assert_eq!(
                fs::read(sidecar.join("sentinel")).unwrap(),
                b"recursive exact bytes"
            );
            assert_eq!(report.files_written, vec![path]);
            let again = plugin.extract(dir.path()).unwrap();
            assert!(
                again.iter().any(|e| e.source == translated),
                "{kind}: {again:?}"
            );
            assert_eq!(again.len(), entries.len());
        }
    }

    fn unpacked_scenario_asar(original: &[u8]) -> Vec<u8> {
        let json=serde_json::json!({"files":{"data":{"files":{"scenario":{"files":{"scene.ks":{"size":original.len(),"unpacked":true}}}}}}}).to_string();
        let pad = (4 - json.len() % 4) % 4;
        let mut bytes = Vec::new();
        for n in [
            4u32,
            (8 + json.len() + pad) as u32,
            (4 + json.len() + pad) as u32,
            json.len() as u32,
        ] {
            bytes.extend(n.to_le_bytes());
        }
        bytes.extend(json.as_bytes());
        bytes.resize(bytes.len() + pad, 0);
        bytes
    }

    #[test]
    fn w607_unpacked_link_cannot_extract_or_inject_outside() {
        let dir = tempfile::tempdir().unwrap();
        let arch_path = dir.path().join("app.asar");
        let unpacked = dir.path().join("app.asar.unpacked");
        let disk = unpacked.join("data/scenario/scene.ks");
        let original = b"Outside narration.\n";
        let bytes = unpacked_scenario_asar(original);
        fs::create_dir_all(disk.parent().unwrap()).unwrap();
        fs::write(&disk, original).unwrap();
        fs::write(&arch_path, &bytes).unwrap();
        let plugin = TyranoPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 1);
        entries[0].translation = Some("Must not be written outside unpacked.".into());
        // The destination stays inside the selected game, but outside unpacked.
        // A game-root-only check cannot enforce the ASAR member boundary.
        let outside = dir.path().join("app.asar.unpacked-other");
        fs::rename(unpacked.join("data"), &outside).unwrap();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, unpacked.join("data"));
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, unpacked.join("data"));
        #[cfg(not(any(windows, unix)))]
        let linked = Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "directory links unavailable",
        ));
        if let Err(error) = linked {
            eprintln!("SKIP w607_unpacked_link_cannot_extract_or_inject_outside: cannot create directory link: {error}");
            return;
        }
        let extracted = plugin.extract(dir.path());
        let injected = plugin.inject(dir.path(), &entries);
        assert_eq!(
            fs::read(outside.join("scenario/scene.ks")).unwrap(),
            original
        );
        assert_eq!(fs::read(&arch_path).unwrap(), bytes);
        assert!(
            extracted.as_ref().map_or(true, |rows| rows.is_empty()),
            "outside rows: {extracted:?}"
        );
        if let Ok(report) = injected {
            assert_eq!(report.strings_written, 0, "{report:?}");
            assert_eq!(report.files_modified, 0, "{report:?}");
            assert!(
                !report.warnings.is_empty(),
                "missing refusal warning: {report:?}"
            );
        }
    }

    #[test]
    fn unpacked_payload_and_archive_header_are_committed_with_exact_backups() {
        let dir = tempfile::tempdir().unwrap();
        let arch_path = dir.path().join("app.asar");
        let disk = dir.path().join("app.asar.unpacked/data/scenario/scene.ks");
        fs::create_dir_all(disk.parent().unwrap()).unwrap();
        let original = b"Original narration.\n";
        fs::write(&disk, original).unwrap();
        let bytes = unpacked_scenario_asar(original);
        fs::write(&arch_path, &bytes).unwrap();
        let plugin = TyranoPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 1);
        entries[0].translation = Some("A much longer \"quoted\" narration.".into());
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!(report.files_modified, 2, "{report:?}");
        assert_eq!(report.strings_written, 1);
        let backups: Vec<_> = report
            .warnings
            .iter()
            .filter_map(|w| w.strip_prefix("previous archive retained at "))
            .map(|p| fs::read(p).unwrap())
            .collect();
        assert!(backups.contains(&bytes));
        assert!(backups.contains(&original.to_vec()));
        let archive = AsarArchive::open(&arch_path).unwrap();
        assert_eq!(archive.entries[0].size, fs::metadata(&disk).unwrap().len());
        assert_eq!(
            plugin.extract(dir.path()).unwrap()[0].source,
            "A much longer \"quoted\" narration."
        );
        assert_eq!(report.files_written, vec![disk, arch_path]);
    }

    #[test]
    fn archive_basename_fallback_is_confined_to_selected_game() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.nw");
        fs::write(&path, build_nw_zip_bytes(sample_scenario())).unwrap();
        let plugin = TyranoPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        for e in &mut entries {
            e.file_path = PathBuf::from("obsolete/location").join(&e.file_path);
            if e.source == "This is narration." {
                e.translation = Some("Fallback translation.".into());
            }
        }
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 1, "{report:?}");
        assert_eq!(report.files_written, vec![path]);
        assert!(plugin
            .extract(dir.path())
            .unwrap()
            .iter()
            .any(|e| e.source == "Fallback translation."));
    }
    fn backup_path(report: &locust_core::extraction::InjectionReport) -> std::path::PathBuf {
        report
            .warnings
            .iter()
            .find_map(|w| w.strip_prefix("previous archive retained at "))
            .map(std::path::PathBuf::from)
            .expect("reported owned backup")
    }

    #[test]
    fn unrelated_backup_sentinel_survives_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.nw");
        std::fs::write(&path, b"original archive").unwrap();
        let sidecar = dir.path().join("package.nw.locust-old");
        std::fs::write(&sidecar, b"unrelated exact bytes").unwrap();
        let lock = locust_core::patch::GameLock::acquire(dir.path()).unwrap();
        crate::archive_replace::replace_files(&lock, &[(path, b"new archive".to_vec())]).unwrap();
        assert_eq!(std::fs::read(sidecar).unwrap(), b"unrelated exact bytes");
    }
    use super::*;
    use std::fs;

    fn tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("locust_tyrano_")
            .tempdir()
            .unwrap()
    }

    /// Minimal TyranoScript-ish scenario (grammar shapes from kag.parser.js).
    fn sample_scenario() -> &'static str {
        "; comment line\r\n\
*start\r\n\
@wait time=100\r\n\
[wait time=50]\r\n\
#akane\r\n\
こんにちは。[r]\r\n\
#表示名\r\n\
This is narration.\r\n\
#表示名:happy\r\n\
[chara_show name=\"akane\"]\r\n\
_  leading underscore text\r\n\
/*\r\n\
block comment body\r\n\
*/\r\n\
@jump target=*end\r\n"
    }

    fn write_tyrano_layout(root: &Path, filename: &str, text: &str, bom: bool) -> PathBuf {
        let scenario = root.join("data").join("scenario");
        fs::create_dir_all(&scenario).unwrap();
        // Engine folder marker (empty is enough for detect).
        fs::create_dir_all(root.join("tyrano")).unwrap();
        let path = scenario.join(filename);
        let mut bytes = Vec::new();
        if bom {
            bytes.extend_from_slice(UTF8_BOM);
        }
        bytes.extend_from_slice(text.as_bytes());
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn lines_that_the_engine_joins_keep_a_space() {
        let inject = |scenario: &str, texts: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            let file = write_tyrano_layout(dir.path(), "a.ks", scenario, false);
            let plugin = TyranoPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            for entry in &mut entries {
                let found = texts.iter().find(|(source, _)| *source == entry.source);
                entry.translation = found.map(|(_, text)| text.to_string());
            }
            plugin.inject(dir.path(), &entries).unwrap();
            fs::read_to_string(file).unwrap()
        };
        let joined = |between: &str| {
            let texts = [("今日は", "Hoy hace"), ("いい天気。[p]", "buen tiempo.[p]")];
            inject(&format!("今日は{between}いい天気。[p]\r\n"), &texts)
        };
        // The engine trims each line; a `_` before the text keeps its space.
        for between in ["\r\n", "\n", "\r\n\r\n", "\r\n; note\r\n"] {
            let expected = format!("Hoy hace{between}_ buen tiempo.[p]\r\n");
            assert_eq!(joined(between), expected);
        }
        // Another line, page or speaker.
        for between in ["\r\n[r]\r\n", "\r\n#\r\n", "\r\n*label\r\n", "\r\n@p\r\n"] {
            let expected = format!("Hoy hace{between}buen tiempo.[p]\r\n");
            assert_eq!(joined(between), expected);
        }
        let texts = [
            ("一。[l]", "Uno.[l]"),
            ("二。[l][r]", "Dos.[l][r]"),
            ("三。", "«Tres»"),
            ("四。", "四"),
            ("五。", "¿Cinco"),
            ("六。", "?"),
            ("七。", "是…"),
            ("八。", "“好”"),
        ];
        let written = inject(
            "一。[l]\n二。[l][r]\n三。\n四。\n五。\n六。\n七。\n八。\n",
            &texts,
        );
        assert_eq!(
            written,
            "Uno.[l]\n_ Dos.[l][r]\n«Tres»\n四\n¿Cinco\n?\n是…\n“好”\n"
        );
        // Only lines with a new translation change.
        let written = inject("One\ntwo\n三。\nfour\n", &[("三。", "tres")]);
        assert_eq!(written, "One\ntwo\n_ tres\nfour\n");
        // The second line was translated in an earlier injection.
        let texts = [("今日は", "Hoy hace"), ("buen tiempo.", "buen tiempo.")];
        let written = inject("今日は\nbuen tiempo.\n", &texts);
        assert_eq!(written, "Hoy hace\n_ buen tiempo.\n");
        let texts = [("今日は", "Hoy"), ("_ hace", "hace")];
        assert_eq!(inject("今日は\n_ hace\n", &texts), "Hoy\n_ hace\n");
        // A second injection reads the line with its `_`.
        let written = inject("Hoy\n_ hace\n", &[("_ hace", "llueve")]);
        assert_eq!(written, "Hoy\n_ llueve\n");
        let again = inject("Hoy\n_ hace\n", &[("_ hace", "_ llueve")]);
        assert_eq!(again, written);
    }

    #[test]
    fn test_is_bare_identifier() {
        assert!(is_bare_identifier("akane"));
        assert!(is_bare_identifier("chara_01"));
        assert!(is_bare_identifier("Hero-2"));
        assert!(!is_bare_identifier("表示名"));
        assert!(!is_bare_identifier("Alice Smith"));
        assert!(!is_bare_identifier(""));
        assert!(!is_bare_identifier("1hero"));
    }

    #[test]
    fn test_speaker_display_name() {
        assert_eq!(speaker_display_name("#表示名"), Some("表示名"));
        assert_eq!(speaker_display_name("#表示名:happy"), Some("表示名"));
        assert_eq!(speaker_display_name("  #表示名  "), Some("表示名"));
        assert_eq!(speaker_display_name("#akane"), None);
        assert_eq!(speaker_display_name("#akane:happy"), None);
        assert_eq!(speaker_display_name("not a speaker"), None);
    }

    #[test]
    fn test_classify_filters_structural() {
        let text = sample_scenario();
        let kinds = classify_lines(text);
        let lines: Vec<&str> = text
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        assert_eq!(lines.len(), kinds.len());
        for (line, kind) in lines.iter().zip(kinds.iter()) {
            let t = line.trim();
            if t.starts_with(';')
                || t.starts_with('*')
                || t.starts_with('@')
                || t == "[wait time=50]"
                || t == "[chara_show name=\"akane\"]"
                || t == "/*"
                || t == "*/"
                || t == "block comment body"
                || t == "#akane"
                || t.is_empty()
            {
                assert_eq!(*kind, LineKind::Skip, "expected skip for {line:?}");
            }
        }
        assert!(kinds.contains(&LineKind::Text));
        assert!(kinds.contains(&LineKind::Speaker));
    }

    #[test]
    fn test_detect_scenario_layout() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_tyrano_layout(&dir, "scene1.ks", sample_scenario(), false);
        assert!(TyranoPlugin::new().detect(&dir));
    }

    #[test]
    fn test_detect_tyrano_dir_without_ks_still_true() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::create_dir_all(dir.join("tyrano")).unwrap();
        fs::create_dir_all(dir.join("data").join("scenario")).unwrap();
        assert!(TyranoPlugin::new().detect(&dir));
    }

    #[test]
    fn test_detect_bare_ks_dir_is_not_tyrano() {
        // Loose .ks without tyrano/ or data/scenario/ → KiriKiri territory.
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::write(dir.join("scenario.ks"), sample_scenario().as_bytes()).unwrap();
        assert!(!TyranoPlugin::new().detect(&dir));
    }

    #[test]
    fn an_unpacked_kirikiri_game_is_not_tyrano() {
        let (shift_jis, _, _) = encoding_rs::SHIFT_JIS.encode("こんにちは。[l][r]\n");
        for start in ["data/startup.tjs", "data/system/Initialize.tjs"] {
            let game = tempdir();
            let scenario = game.path().join("data").join("scenario");
            fs::create_dir_all(&scenario).unwrap();
            fs::create_dir_all(game.path().join("data").join("system")).unwrap();
            fs::write(game.path().join(start), "// start").unwrap();
            fs::write(scenario.join("ascii.ks"), "[wait time=100]\n").unwrap();
            fs::write(scenario.join("first.ks"), &shift_jis).unwrap();
            assert!(!TyranoPlugin::new().detect(&scenario.join("first.ks")));
            let registry = crate::default_registry();
            let format = registry.detect(game.path()).unwrap();
            assert_eq!(format.id(), "kirikiri", "{start}");
            assert_eq!(format.extract(game.path()).unwrap().len(), 1);
            // The folder of the engine decides.
            fs::create_dir(game.path().join("tyrano")).unwrap();
            assert!(TyranoPlugin::new().detect(game.path()));
        }
    }

    #[test]
    fn test_detect_non_tyrano() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::write(dir.join("readme.md"), b"nope").unwrap();
        assert!(!TyranoPlugin::new().detect(&dir));
    }

    #[test]
    fn test_registry_tyrano_before_kirikiri() {
        use crate::kirikiri::KirikiriPlugin;
        use locust_core::extraction::FormatRegistry;

        // Tyrano layout with .ks must not be claimed by KiriKiri.
        let tyrano_dir_guard = tempdir();
        let tyrano_dir = tyrano_dir_guard.path().to_path_buf();
        write_tyrano_layout(&tyrano_dir, "scene1.ks", sample_scenario(), false);

        let bare_ks_guard = tempdir();
        let bare_ks = bare_ks_guard.path().to_path_buf();
        fs::write(bare_ks.join("scenario.ks"), sample_scenario().as_bytes()).unwrap();

        // Mimic default_registry order: tyrano then kirikiri.
        let mut reg = FormatRegistry::new();
        reg.register(Box::new(TyranoPlugin::new()));
        reg.register(Box::new(KirikiriPlugin::new()));

        let t = reg.detect(&tyrano_dir).expect("tyrano layout");
        assert_eq!(t.id(), "tyrano", "tyrano-layout must win over kirikiri");

        let k = reg.detect(&bare_ks).expect("bare .ks");
        assert_eq!(k.id(), "kirikiri", "bare .ks must still go to kirikiri");

        // default_registry must also order tyrano before kirikiri.
        let def = crate::default_registry();
        assert_eq!(def.detect(&tyrano_dir).map(|p| p.id()), Some("tyrano"));
        assert_eq!(def.detect(&bare_ks).map(|p| p.id()), Some("kirikiri"));
    }

    #[test]
    fn test_extract_known_lines_and_ids() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_tyrano_layout(&dir, "scene1.ks", sample_scenario(), false);
        let plugin = TyranoPlugin::new();
        let entries = plugin.extract(&dir).unwrap();
        let sources: Vec<&str> = entries.iter().map(|e| e.source.as_str()).collect();

        assert!(
            sources.iter().any(|s| s.contains("こんにちは")),
            "missing JP dialogue: {sources:?}"
        );
        assert!(
            sources.iter().any(|s| s.contains("[r]")),
            "inline tags must stay in string: {sources:?}"
        );
        assert!(
            sources.contains(&"This is narration."),
            "missing narration: {sources:?}"
        );
        assert!(
            sources.iter().any(|s| s.contains("leading underscore")),
            "underscore text: {sources:?}"
        );

        // Speakers
        let speakers: Vec<&StringEntry> = entries
            .iter()
            .filter(|e| e.tags.iter().any(|t| t == "speaker"))
            .collect();
        assert!(
            speakers.iter().any(|e| e.source == "表示名"),
            "display name speaker: {:?}",
            speakers.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(
            !sources.contains(&"akane"),
            "bare identifier must not be extracted: {sources:?}"
        );

        // Structural excluded
        assert!(
            sources.iter().all(|s| {
                let t = s.trim();
                !t.starts_with(';')
                    && !t.starts_with('*')
                    && !t.starts_with('@')
                    && *s != "[wait time=50]"
                    && *s != "block comment body"
            }),
            "non-text leaked: {sources:?}"
        );

        assert!(
            entries
                .iter()
                .all(|e| e.id.starts_with("data/scenario/scene1.ks#")),
            "ids: {:?}",
            entries.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
        for e in &entries {
            assert!(!e.metadata.contains_key("binary_slot"));
        }
    }

    #[test]
    fn test_inject_roundtrip_no_bom() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_tyrano_layout(&dir, "scene1.ks", sample_scenario(), false);
        roundtrip_translate(&dir, "Hola, mundo!", false);
    }

    #[test]
    fn test_inject_roundtrip_with_bom() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_tyrano_layout(&dir, "scene1.ks", sample_scenario(), true);
        roundtrip_translate(&dir, "Hola, mundo!", true);
        let bytes = fs::read(dir.join("data/scenario/scene1.ks")).unwrap();
        assert!(
            bytes.starts_with(UTF8_BOM),
            "BOM must be preserved after inject"
        );
    }

    #[test]
    fn dialogue_rows_carry_the_speaker_in_force() {
        let rows = entries_from_ks_bytes(
            "#akane
Hello.
#Display Name:happy
Second line.
#
Narration.
[iscript]
#notaspeaker
[endscript]
Still narration.
"
            .as_bytes(),
            "scene1.ks",
            PathBuf::from("scene1.ks"),
        )
        .unwrap();
        let speakers: Vec<_> = rows
            .iter()
            .filter(|row| row.tags.iter().any(|tag| tag == "dialogue"))
            .map(|row| {
                (
                    row.source.as_str(),
                    row.metadata.get("speaker").and_then(|name| name.as_str()),
                )
            })
            .collect();
        assert_eq!(
            speakers,
            [
                ("Hello.", Some("akane")),
                ("Second line.", Some("Display Name")),
                ("Narration.", None),
                ("Still narration.", None),
            ],
            "a bare id still names the speaker; `#` alone and script blocks do not"
        );
    }

    #[test]
    fn test_inject_speaker_display_name() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_tyrano_layout(&dir, "scene1.ks", sample_scenario(), false);
        let plugin = TyranoPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        let mut speaker_count = 0usize;
        for e in &mut entries {
            if e.tags.iter().any(|t| t == "speaker") && e.source == "表示名" {
                e.translation = Some("Nombre".into());
                speaker_count += 1;
            }
        }
        assert!(speaker_count >= 2, "expected #表示名 and #表示名:happy");
        let report = plugin.inject(&dir, &entries).unwrap();
        assert!(report.files_modified >= 1, "{report:?}");
        let text = fs::read_to_string(dir.join("data/scenario/scene1.ks")).unwrap();
        assert!(
            text.contains("#Nombre\r\n") || text.contains("#Nombre\n"),
            "rewritten speaker: {text}"
        );
        assert!(
            text.contains("#Nombre:happy"),
            "face suffix preserved: {text}"
        );
        // Bare id unchanged
        assert!(text.contains("#akane"));
        assert!(!text.contains("#表示名"));
    }

    fn roundtrip_translate(dir: &Path, new_narration: &str, expect_bom: bool) {
        let plugin = TyranoPlugin::new();
        let mut entries = plugin.extract(dir).unwrap();
        assert!(!entries.is_empty());
        for e in &mut entries {
            if e.source.contains("This is narration") {
                e.translation = Some(new_narration.to_string());
            }
        }
        let report = plugin.inject(dir, &entries).unwrap();
        assert!(report.files_modified >= 1, "{report:?}");

        let path = dir.join("data/scenario/scene1.ks");
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.starts_with(UTF8_BOM), expect_bom);

        let again = plugin.extract(dir).unwrap();
        assert!(
            again.iter().any(|e| e.source.contains(new_narration)),
            "re-extract missing translation: {:?}",
            again.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        // JP dialogue preserved
        assert!(again.iter().any(|e| e.source.contains("こんにちは")));
        // Structural still excluded
        assert!(again.iter().all(|e| {
            let t = e.source.trim();
            !t.starts_with(';') && !t.starts_with('*') && !t.starts_with('@')
        }));
    }

    #[test]
    fn a_loose_script_that_is_not_utf8_does_not_stop_the_others() {
        let dir = tempdir();
        let scenario = dir.path().join("data").join("scenario");
        fs::create_dir_all(&scenario).unwrap();
        fs::write(scenario.join("a.ks"), b"\x82\xb1\x82\xf1[p]\n").unwrap();
        let error = TyranoPlugin::new().extract(dir.path()).unwrap_err();
        assert!(error.to_string().contains("UTF-8"), "{error}");

        fs::write(scenario.join("b.ks"), "Good morning.[p]\n").unwrap();
        let extraction = TyranoPlugin::new()
            .extract_with_diagnostics(dir.path())
            .unwrap();
        assert_eq!(extraction.entries.len(), 1);
        assert!(!extraction.complete);
        assert!(extraction.warnings.iter().any(|w| w.contains("a.ks")));
    }

    #[test]
    fn test_tyrano_layout_without_scenario_errors_loudly() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::create_dir_all(dir.join("tyrano")).unwrap();
        fs::create_dir_all(dir.join("data").join("scenario")).unwrap();
        // No .ks files
        let err = TyranoPlugin::new().extract(&dir).unwrap_err().to_string();
        assert!(
            err.contains("asar")
                || err.contains("loose")
                || err.contains("no loose")
                || err.contains("out of scope")
                || err.contains("data.exe")
                || err.contains("no TyranoBuilder"),
            "expected loud archive/missing-scenario message, got: {err}"
        );
    }

    #[test]
    fn test_asar_e2e_extract_inject_with_locust_old() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let resources = dir.join("resources");
        fs::create_dir_all(&resources).unwrap();
        // Optional tyrano marker for detect fallback
        fs::create_dir_all(resources.join("app.asar.unpacked").join("tyrano")).unwrap();

        let asar_bytes = crate::tyrano_asar::write_asar(&[(
            "data/scenario/scene1.ks".into(),
            sample_scenario().as_bytes().to_vec(),
        )])
        .unwrap();
        let asar_path = resources.join("app.asar");
        fs::write(&asar_path, &asar_bytes).unwrap();

        let plugin = TyranoPlugin::new();
        assert!(plugin.detect(&dir));
        let mut entries = plugin.extract(&dir).unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.source.contains("This is narration")),
            "missing dialogue: {:?}",
            entries.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(
            entries.iter().any(|e| e
                .id
                .starts_with("resources/app.asar/data/scenario/scene1.ks#")),
            "ids: {:?}",
            entries.iter().map(|e| &e.id).collect::<Vec<_>>()
        );

        for e in &mut entries {
            if e.source.contains("This is narration") {
                e.translation = Some("Esta es narracion.".into());
            }
        }
        let report = plugin.inject(&dir, &entries).unwrap();
        assert!(report.files_modified >= 1, "{report:?}");

        let backup = backup_path(&report);
        assert!(backup.is_file(), "expected .locust-old at {backup:?}");
        assert!(asar_path.is_file());

        let again = plugin.extract(&dir).unwrap();
        assert!(
            again.iter().any(|e| e.source.contains("narracion")),
            "re-extract missing translation: {:?}",
            again.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(again.iter().any(|e| e.source.contains("こんにちは")));
    }

    fn build_nw_zip_bytes(scenario: &str) -> Vec<u8> {
        use std::io::{Cursor, Write as _};
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};
        let mut buf = Cursor::new(Vec::new());
        {
            let mut z = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            z.start_file("package.json", opts).unwrap();
            z.write_all(br#"{"name":"t","main":"index.html"}"#).unwrap();
            z.start_file("data/scenario/scene1.ks", opts).unwrap();
            z.write_all(scenario.as_bytes()).unwrap();
            z.start_file("data/other/keep.bin", opts).unwrap();
            z.write_all(b"UNTOUCHED_PAYLOAD_99").unwrap();
            z.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn test_package_nw_e2e_extract_inject_locust_old() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let nw_path = dir.join("package.nw");
        fs::write(&nw_path, build_nw_zip_bytes(sample_scenario())).unwrap();

        let plugin = TyranoPlugin::new();
        assert!(plugin.detect(&dir));
        let mut entries = plugin.extract(&dir).unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.id.starts_with("package.nw/data/scenario/scene1.ks#")),
            "ids: {:?}",
            entries.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
        for e in &mut entries {
            if e.source.contains("This is narration") {
                e.translation = Some("Esta es narracion NW.".into());
            }
        }
        let report = plugin.inject(&dir, &entries).unwrap();
        assert!(report.files_modified >= 1, "{report:?}");
        let backup = backup_path(&report);
        assert!(backup.is_file(), "expected .locust-old");

        // Untouched asset still present after inject.
        let arch = NwArchive::open(&nw_path).unwrap();
        let asset = arch
            .entries
            .iter()
            .find(|e| e.path == "data/other/keep.bin")
            .unwrap();
        assert_eq!(arch.read_entry(asset).unwrap(), b"UNTOUCHED_PAYLOAD_99");

        let again = plugin.extract(&dir).unwrap();
        assert!(again.iter().any(|e| e.source.contains("narracion NW")));
    }

    #[test]
    fn test_data_exe_e2e_extract_inject() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let mut exe = b"MZ\x90\x00FAKE_NW_STUB!!!!".to_vec();
        let prefix = exe.clone();
        exe.extend_from_slice(&build_nw_zip_bytes(sample_scenario()));
        let exe_path = dir.join("data.exe");
        fs::write(&exe_path, &exe).unwrap();

        let plugin = TyranoPlugin::new();
        assert!(plugin.detect(&dir));
        let mut entries = plugin.extract(&dir).unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.id.contains("data.exe/data/scenario/scene1.ks")),
            "ids: {:?}",
            entries.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
        for e in &mut entries {
            if e.source.contains("This is narration") {
                e.translation = Some("Narracion en exe.".into());
            }
        }
        let report = plugin.inject(&dir, &entries).unwrap();
        let out = fs::read(&exe_path).unwrap();
        assert!(
            out.starts_with(&prefix),
            "exe prefix must be preserved after inject"
        );
        let backup = backup_path(&report);
        assert!(backup.is_file());
        let again = plugin.extract(&dir).unwrap();
        assert!(again.iter().any(|e| e.source.contains("Narracion en exe")));
    }

    #[test]
    fn repeated_injection_keeps_every_prior_backup() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let path = dir.join("package.nw");
        let original = build_nw_zip_bytes(sample_scenario());
        fs::write(&path, &original).unwrap();
        let plugin = TyranoPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        for e in &mut entries {
            if e.source.contains("This is narration") {
                e.translation = Some("First replacement".into());
            }
        }
        let first = plugin.inject(&dir, &entries).unwrap();
        let backup = backup_path(&first);
        let first_bytes = fs::read(&path).unwrap();
        let mut entries = plugin.extract(&dir).unwrap();
        for e in &mut entries {
            if e.source.contains("First replacement") {
                e.translation = Some("Second replacement".into());
            }
        }
        let second = plugin.inject(&dir, &entries).unwrap();
        let second_backup = backup_path(&second);
        assert_ne!(backup, second_backup);
        assert_eq!(fs::read(backup).unwrap(), original);
        assert_eq!(fs::read(second_backup).unwrap(), first_bytes);
        assert!(plugin
            .extract(&dir)
            .unwrap()
            .iter()
            .any(|e| e.source == "Second replacement"));
    }

    #[test]
    fn test_stability_experimental() {
        assert_eq!(
            TyranoPlugin::new().stability(),
            locust_core::extraction::FormatStability::Experimental
        );
    }

    #[test]
    fn test_rebuild_speaker_line() {
        assert_eq!(rebuild_speaker_line("#表示名", "Name"), "#Name");
        assert_eq!(rebuild_speaker_line("#表示名:happy", "Name"), "#Name:happy");
        assert_eq!(
            rebuild_speaker_line("  #表示名:happy", "Name"),
            "  #Name:happy"
        );
    }

    #[test]
    fn unreadable_container_marks_extraction_incomplete() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let scenario = dir.join("data").join("scenario");
        fs::create_dir_all(&scenario).unwrap();
        fs::write(scenario.join("loose.ks"), sample_scenario()).unwrap();
        let resources = dir.join("resources");
        fs::create_dir_all(&resources).unwrap();
        fs::write(resources.join("app.asar"), b"not an asar archive").unwrap();

        let extraction = TyranoPlugin::new().extract_with_diagnostics(&dir).unwrap();

        // Loose rows are still returned, but saved rows from the unreadable
        // container must not be treated as removed from the game.
        assert!(!extraction.entries.is_empty());
        assert!(!extraction.complete);
        assert_eq!(extraction.warnings.len(), 1, "{:?}", extraction.warnings);
        assert!(
            extraction.warnings[0].contains("resources/app.asar"),
            "{:?}",
            extraction.warnings
        );
    }

    #[test]
    fn readable_containers_keep_extraction_complete() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let scenario = dir.join("data").join("scenario");
        fs::create_dir_all(&scenario).unwrap();
        fs::write(scenario.join("loose.ks"), sample_scenario()).unwrap();
        let resources = dir.join("resources");
        fs::create_dir_all(&resources).unwrap();
        let asar = crate::tyrano_asar::write_asar(&[(
            "data/scenario/scene1.ks".into(),
            sample_scenario().as_bytes().to_vec(),
        )])
        .unwrap();
        fs::write(resources.join("app.asar"), asar).unwrap();

        let plugin = TyranoPlugin::new();
        let extraction = plugin.extract_with_diagnostics(&dir).unwrap();

        assert!(extraction.complete, "{:?}", extraction.warnings);
        assert!(extraction.warnings.is_empty());
        assert_eq!(
            extraction.entries.len(),
            plugin.extract(&dir).unwrap().len()
        );
    }
}
