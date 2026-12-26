//! NScripter / ONScripter script plugin — Experimental (synthetic fixtures).
//!
//! # Spec sources (do not invent transforms)
//! - Container open order + XOR decrypt:
//!   https://github.com/ogapee/onscripter/blob/master/ScriptHandler.cpp
//!   (`ScriptHandler::readScript`, `ScriptHandler::readScriptSub`)
//!   Priority: `0.txt` → `00.txt` → `nscr_sec.dat` → `nscript.___` → `nscript.dat`
//!   (also `pscript.dat` UTF-8 path exists in ONScripter — out of scope here).
//!   - `encrypt_mode == 1` (`nscript.dat`): every byte `ch ^= 0x84`.
//!   - `encrypt_mode == 2` (`nscr_sec.dat`): rotating XOR
//!     `ch ^= magic[i % 5]` with `magic = {0x79, 0x57, 0x0D, 0x80, 0x04}`;
//!     counter resets at file start (self-inverse).
//! - Token classes (`readToken`): high-bit first char (`ch & 0x80`) and backtick
//!   `` ` `` start dialogue; ASCII-letter lines are commands; `*` labels; `;` comments.
//!
//! # Dialogue and literal command fields
//! After Shift-JIS decode, a line is dialogue if the first non-space char is
//! non-ASCII (SJIS lead ≥ 0x80 after decode) or a backtick. Inline wait markers
//! (`@`, `\`, `/` at EOL) and furigana stay inside the extracted string.
//! Leading `caption` and `rmenu` commands also expose their quoted display
//! values. `captionCommand` reads one string; `rmenuCommand` alternates strings
//! and dispatch labels. Expressions and malformed argument lists are excluded.
//! Injection splices only the selected byte ranges before reapplying container
//! XOR, preserving separators, dispatch names, and original newline bytes.
//!
//! # Numbered plain scripts
//! Selecting `0.txt` also extracts `1.txt`…`99.txt`; `00.txt` uses
//! `01.txt`…`99.txt`. Files are visited in numeric order, skipping missing numbers
//! through 99, as in `ScriptHandler::readScript`. The selected entry script fixes
//! the numbering family here (upstream also permits unpadded/padded fallback).
//! Each file retains its own line numbers and filename-qualified ids, including
//! the existing `0.txt#N` / `0.txt#N:command:argument` locators. Injection preserves
//! each file's Shift-JIS bytes and newline styles outside replaced ranges and
//! writes only files with changed translations. Encrypted containers remain a
//! single selected script and never append numbered plain files.
//!
//! Out of scope: `nscript.___` (mode-3 key table from EXE / `--key-exe`),
//! `pscript.dat` UTF-8, `arc.nsa` / `.sar` archive unpack, real commercial fixtures.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use locust_core::backup::RevisionOriginal;
use locust_core::error::Result;
use locust_core::extraction::{Extraction, FormatPlugin, InjectionReport};
use locust_core::models::{OutputMode, StringEntry};

use crate::util::parse_err;

/// ONScripter `nscript.dat` / encrypt_mode 1 XOR constant (`readScriptSub`).
const NSCRIPT_DAT_XOR: u8 = 0x84;

/// ONScripter `nscr_sec.dat` / encrypt_mode 2 rotating XOR key (`readScriptSub`).
const NSCR_SEC_MAGIC: [u8; 5] = [0x79, 0x57, 0x0D, 0x80, 0x04];

/// Entry containers, highest priority first (engine `readScript` order).
/// Numbered continuations are selected only after choosing a plain entry script.
const SUPPORTED_CONTAINERS: &[&str] = &["0.txt", "00.txt", "nscr_sec.dat", "nscript.dat"];

/// Present in engine priority but not implemented in this cut.
const UNSUPPORTED_CONTAINERS: &[&str] = &["nscript.___"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerKind {
    /// Plain Shift-JIS text (`0.txt` / `00.txt` and numbered continuations).
    Plain,
    /// Byte-wise XOR 0x84 then Shift-JIS (`nscript.dat`).
    Xor84,
    /// Rotating 5-byte XOR then Shift-JIS (`nscr_sec.dat`).
    XorRot5,
}

impl ContainerKind {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "nscript.dat" => Some(Self::Xor84),
            "nscr_sec.dat" => Some(Self::XorRot5),
            name if name.strip_suffix(".txt").is_some_and(|number| {
                (1..=2).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit())
            }) =>
            {
                Some(Self::Plain)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
struct SelectedContainer {
    /// On-disk file name used in ids (`0.txt`, `nscript.dat`, …).
    name: String,
    path: PathBuf,
    kind: ContainerKind,
}

pub struct NScripterPlugin;

impl NScripterPlugin {
    pub fn new() -> Self {
        Self
    }

    fn is_nsa(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("nsa"))
            .unwrap_or(false)
    }

    fn root_dir(path: &Path) -> PathBuf {
        if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        }
    }

    fn file_in_root(root: &Path, name: &str) -> Option<PathBuf> {
        let p = root.join(name);
        if p.is_file() {
            return Some(p);
        }
        // Case-insensitive fallback (Windows ships mixed case rarely).
        if let Ok(entries) = std::fs::read_dir(root) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file() {
                    if let Some(fname) = p.file_name().and_then(|n| n.to_str()) {
                        if fname.eq_ignore_ascii_case(name) {
                            return Some(p);
                        }
                    }
                }
            }
        }
        None
    }

    fn has_nsa(root: &Path) -> bool {
        if root.is_file() {
            return Self::is_nsa(root);
        }
        if !root.is_dir() {
            return false;
        }
        std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().is_file() && Self::is_nsa(&e.path()))
    }

    /// True when the container the ENGINE would load is one we don't support.
    /// `nscript.___` outranks `nscript.dat` in readScript order, so its mere
    /// presence must not be masked by a lower-priority `nscript.dat`.
    fn engine_picks_unsupported(root: &Path) -> bool {
        let has_unsupported = UNSUPPORTED_CONTAINERS
            .iter()
            .any(|n| Self::file_in_root(root, n).is_some());
        // Only containers that outrank nscript.___ in engine order suppress it.
        let higher_supported = ["0.txt", "00.txt", "nscr_sec.dat"]
            .iter()
            .any(|n| Self::file_in_root(root, n).is_some());
        has_unsupported && !higher_supported
    }

    /// Pick the highest-priority supported container (engine order).
    fn select_container(path: &Path) -> Option<SelectedContainer> {
        if path.is_file() {
            // Normalize to canonical lower names we use in ids, including
            // directly selected continuations such as 1.TXT.
            let name = path.file_name()?.to_str()?.to_ascii_lowercase();
            let kind = ContainerKind::from_name(&name)?;
            return Some(SelectedContainer {
                name,
                path: path.to_path_buf(),
                kind,
            });
        }
        let root = path;
        for name in SUPPORTED_CONTAINERS {
            if let Some(p) = Self::file_in_root(root, name) {
                let kind = ContainerKind::from_name(name)?;
                return Some(SelectedContainer {
                    name: (*name).to_string(),
                    path: p,
                    kind,
                });
            }
        }
        None
    }

    /// Expand a plain entry script into its numbered files. An explicitly
    /// selected continuation or encrypted container is still a single file.
    fn select_containers(path: &Path) -> Option<Vec<SelectedContainer>> {
        let selected = Self::select_container(path)?;
        let padded = match selected.name.as_str() {
            "0.txt" => false,
            "00.txt" => true,
            _ => return Some(vec![selected]),
        };
        let root = Self::root_dir(&selected.path);
        let mut containers = vec![selected];
        // Gap rule: readScript checks every i < 100 and reads only if fp exists;
        // a missing number does not break the loop. Engine source:
        // https://github.com/ogapee/onscripter/blob/a4fb132abd7fc01f058f383391cf3a9298bc5e6a/ScriptHandler.cpp#L1087-L1097
        // Keep the selected family's spelling: 0 -> 1, 00 -> 01.
        for number in 1..100 {
            let name = if padded {
                format!("{number:02}.txt")
            } else {
                format!("{number}.txt")
            };
            if let Some(path) = Self::file_in_root(&root, &name) {
                containers.push(SelectedContainer {
                    name,
                    path,
                    kind: ContainerKind::Plain,
                });
            }
        }
        Some(containers)
    }

    fn detect_path(path: &Path) -> bool {
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if ContainerKind::from_name(&name.to_ascii_lowercase()).is_some()
                    || UNSUPPORTED_CONTAINERS
                        .iter()
                        .any(|n| name.eq_ignore_ascii_case(n))
                    || Self::is_nsa(path)
                {
                    return true;
                }
            }
            return false;
        }
        if !path.is_dir() {
            return false;
        }
        SUPPORTED_CONTAINERS
            .iter()
            .any(|n| Self::file_in_root(path, n).is_some())
            || UNSUPPORTED_CONTAINERS
                .iter()
                .any(|n| Self::file_in_root(path, n).is_some())
            || Self::has_nsa(path)
    }
}

impl Default for NScripterPlugin {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Decode / encode ───────────────────────────────────────────────────────

fn xor_bytes(data: &[u8], key: u8) -> Vec<u8> {
    data.iter().map(|b| b ^ key).collect()
}

/// ONScripter encrypt_mode 2: `ch ^= magic[i % 5]` (self-inverse).
fn xor_rot5_bytes(data: &[u8]) -> Vec<u8> {
    data.iter()
        .enumerate()
        .map(|(i, b)| b ^ NSCR_SEC_MAGIC[i % 5])
        .collect()
}

fn decode_container(bytes: &[u8], kind: ContainerKind, file_label: &str) -> Result<(String, bool)> {
    let decoded_owned;
    let plain: &[u8] = match kind {
        ContainerKind::Plain => bytes,
        ContainerKind::Xor84 => {
            decoded_owned = xor_bytes(bytes, NSCRIPT_DAT_XOR);
            &decoded_owned
        }
        ContainerKind::XorRot5 => {
            decoded_owned = xor_rot5_bytes(bytes);
            &decoded_owned
        }
    };
    let (cow, _, had_errors) = encoding_rs::SHIFT_JIS.decode(plain);
    if had_errors {
        return Err(parse_err(
            file_label,
            "could not decode NScripter script as Shift-JIS",
        ));
    }
    let text = cow.into_owned();
    let crlf = text.contains("\r\n");
    Ok((text, crlf))
}

/// Both supported XOR transforms are self-inverse. Work on the original plain
/// bytes so untouched CP932 aliases and mixed newline styles survive injection.
fn transform_container(bytes: &[u8], kind: ContainerKind) -> Vec<u8> {
    match kind {
        ContainerKind::Plain => bytes.to_vec(),
        ContainerKind::Xor84 => xor_bytes(bytes, NSCRIPT_DAT_XOR),
        ContainerKind::XorRot5 => xor_rot5_bytes(bytes),
    }
}

// ─── Line classification ───────────────────────────────────────────────────

/// First non-space byte ≥ 0x80 (SJIS lead) or backtick → player text.
/// Operates on decoded Unicode: non-ASCII first char covers SJIS lead bytes.
/// Text may also start with a sign, such as a color. Then it needs non-ASCII
/// characters, a backtick, or a variable and a word (a translation such as
/// `%12 left`), because waits such as `!w500` are lines as well.
fn is_player_text_line(line: &str) -> bool {
    let t = line.trim_start_matches([' ', '\t']);
    match t.chars().next() {
        Some('`') => true,
        Some(c) if starts_text(c) => {
            let (_, text) = split_name_tag(t);
            let text = text.split(';').next().unwrap_or_default();
            let word = |w: &str| w.starts_with(|c: char| c.is_ascii_alphabetic());
            let has_words = !text.contains('"') && text.split(' ').skip(1).any(word);
            !text.starts_with('[')
                && (text.contains('`') || !text.is_ascii() || has_words && shows_a_variable(text))
        }
        Some(c) => !c.is_ascii(),
        None => false,
    }
}

/// The ASCII signs that start a line of text in ONScripter's `readToken`, without
/// the backtick, and without the quote and comma that continue a list of choices.
fn starts_text(c: char) -> bool {
    c.is_ascii_digit() || "#![(<%?$@\\/".contains(c)
}

/// Split `[name]`, which the game reads at the start of a line, from the text.
fn split_name_tag(text: &str) -> (&str, &str) {
    let end = text.starts_with('[').then(|| text.find(']')).flatten();
    text.split_at(end.map_or(0, |end| end + 1))
}

/// True when the engine replaces part of this line with a variable, such as
/// `%12`, `?3[1]` or `$name`. A line that starts with a backtick never does.
fn shows_a_variable(line: &str) -> bool {
    let line = line.trim_start_matches([' ', '\t']);
    let mut after_sigil = false;
    !line.starts_with('`')
        && line.chars().any(|c| {
            let variable = after_sigil && (c.is_ascii_alphanumeric() || c == '_');
            after_sigil = matches!(c, '%' | '?' | '$');
            variable
        })
}

/// Start ASCII translations with the backtick of dialogue mode, without changing
/// their indentation. Later text needs it too: without the backtick the engine
/// reads `%`, `?` and `$` as variables and drops the spaces. Translations with
/// backticks of their own already choose the mode of each part. In a line with a
/// variable the text cannot start with an ASCII letter: the engine would read it as
/// a command, or show the name of the variable after a backtick.
fn normalize_dialogue_translation<'a>(
    source: &str,
    text: &'a str,
) -> std::result::Result<Cow<'a, str>, &'static str> {
    let mut trimmed = text.trim_start_matches([' ', '\t']);
    let (tag, original) = split_name_tag(source.trim_start_matches([' ', '\t']));
    if !tag.is_empty() {
        trimmed = split_name_tag(trimmed).1;
    }
    let with_variable = shows_a_variable(original);
    let needs_dialogue_mode =
        !text.contains('`') && trimmed.contains([' ', '%', '?', '$']) && !with_variable;
    match trimmed.chars().next() {
        Some(c) if c.is_ascii() && c != '`' && with_variable && shows_a_variable(trimmed) => {
            // The line must stay recognizable, or a later revision could not change it.
            if starts_text(c) && is_player_text_line(text) {
                Ok(Cow::Borrowed(text))
            } else {
                Err("text_before_variable")
            }
        }
        Some(c) if (c.is_ascii() || needs_dialogue_mode) && c != '`' => {
            let mut normalized = text.to_owned();
            normalized.insert(text.len() - trimmed.len(), '`');
            Ok(Cow::Owned(normalized))
        }
        None if !text.trim().is_empty() => Err("not_dialogue"),
        _ => Ok(Cow::Borrowed(text)),
    }
}

/// Ordered inline engine controls, including parameters. Scan decoded text so
/// CP932 multibyte trail bytes cannot masquerade as ASCII controls. The leading
/// backtick is the dialogue-mode prefix handled by normalize_dialogue_translation;
/// every subsequent backtick is an inline half-width toggle and must survive.
/// A name tag is a control too: scripts compare the name in it.
fn dialogue_controls(text: &str) -> Vec<&str> {
    let (tag, text) = split_name_tag(text.trim_start_matches([' ', '\t']));
    let text = text.strip_prefix('`').unwrap_or(text);
    let bytes = text.as_bytes();
    let mut controls = Vec::from_iter(Some(tag).filter(|tag| !tag.is_empty()));
    let mut p = 0;
    while p < bytes.len() {
        let start = p;
        let end = match bytes[p] {
            b'@' | b'\\' | b'`' => p + 1,
            b'/' if p + 1 == bytes.len() => p + 1,
            b'!' if matches!(bytes.get(p + 1), Some(b'w' | b's' | b'd')) => {
                p += 2;
                if bytes[start + 1] == b's' && bytes.get(p) == Some(&b'd') {
                    p += 1; // !sd restores the default text speed.
                } else {
                    while bytes.get(p).is_some_and(u8::is_ascii_digit) {
                        p += 1;
                    }
                }
                p
            }
            b'#' if bytes
                .get(p + 1..p + 7)
                .is_some_and(|color| color.iter().all(u8::is_ascii_hexdigit)) =>
            {
                p + 7
            }
            _ => {
                p += 1;
                continue;
            }
        };
        controls.push(&text[start..end]);
        p = end;
    }
    controls
}

#[derive(Debug)]
struct DisplayField {
    command: &'static str,
    argument: usize,
    range: Range<usize>,
}

/// Scan a leading literal caption or an entire literal rmenu or choice argument list.
/// Engine authority: readToken, readStr/parseStr, readLabel and checkComma.
/// Quotes have no backslash escape. Expressions/aliases and malformed lists
/// are deliberately excluded, rather than exposing partial runtime values.
/// All syntax bytes are below 0x40 (or outside quoted strings), so this also
/// works on original Shift-JIS bytes without confusing multibyte trail bytes.
fn display_fields(line: &[u8]) -> Vec<DisplayField> {
    fn space(line: &[u8], p: &mut usize) {
        while matches!(line.get(*p), Some(b' ' | b'\t')) {
            *p += 1;
        }
    }
    fn end(line: &[u8], p: usize) -> bool {
        matches!(line.get(p), None | Some(b';' | b':'))
    }
    fn quoted(line: &[u8], p: &mut usize) -> Option<Range<usize>> {
        if line.get(*p) != Some(&b'"') {
            return None;
        }
        *p += 1;
        let start = *p;
        while !matches!(line.get(*p), None | Some(b'"' | b'\r' | b'\n' | 0)) {
            *p += 1;
        }
        if line.get(*p) != Some(&b'"') {
            return None;
        }
        let range = start..*p;
        *p += 1;
        space(line, p);
        Some(range)
    }
    /// The texts of `select "Yes",*yes,"No",*no` or `selnum %choice,"Yes","No"`. A line
    /// that starts with a quote, or a comma and a quote, continues the list before it.
    fn choices(line: &[u8], mut p: usize, name: &[u8]) -> Option<Vec<DisplayField>> {
        let comma = |p: &mut usize| {
            let found = line.get(*p) == Some(&b',');
            *p += usize::from(found);
            space(line, p);
            found
        };
        let word = |p: &mut usize| {
            let rest = line.get(*p..).unwrap_or_default();
            let is_word = |b: &&u8| b.is_ascii_alphanumeric() || **b == b'_';
            let length = rest.iter().take_while(is_word).count();
            *p += length;
            space(line, p);
            length > 0
        };
        let labels = match name.to_ascii_lowercase().as_slice() {
            b"select" | b"selgosub" | b"csel" => Some(true),
            b"selnum" => Some(false),
            b"" => None,
            _ => return None,
        };
        if labels == Some(false) {
            if line.get(p) != Some(&b'%') {
                return None;
            }
            p += 1;
            if !(word(&mut p) && comma(&mut p)) {
                return None;
            }
        } else if labels.is_none() {
            comma(&mut p);
        }
        let mut fields = Vec::new();
        let mut argument = 0;
        loop {
            fields.push(DisplayField {
                command: "choice",
                argument,
                range: quoted(line, &mut p)?,
            });
            argument += 1;
            let mut more = comma(&mut p);
            let label = line.get(p) == Some(&b'*');
            if label != labels.unwrap_or(label) {
                return None;
            }
            if label {
                p += 1;
                if !(more && word(&mut p)) {
                    return None;
                }
                argument += 1;
                more = comma(&mut p);
            }
            if end(line, p) {
                return Some(fields);
            }
            if !more {
                return None;
            }
        }
    }
    let mut p = 0;
    space(line, &mut p);
    let start = p;
    while line
        .get(p)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        p += 1;
    }
    let command = if line[start..p].eq_ignore_ascii_case(b"caption") {
        "caption"
    } else if line[start..p].eq_ignore_ascii_case(b"rmenu") {
        "rmenu"
    } else {
        let name = &line[start..p];
        space(line, &mut p);
        return choices(line, p, name).unwrap_or_default();
    };
    space(line, &mut p);
    let mut fields = Vec::new();
    loop {
        let Some(range) = quoted(line, &mut p) else {
            return Vec::new();
        };
        fields.push(DisplayField {
            command,
            argument: fields.len() * 2,
            range,
        });
        if command == "caption" {
            return if end(line, p) { fields } else { Vec::new() };
        }
        if line.get(p) != Some(&b',') {
            return Vec::new();
        }
        p += 1;
        space(line, &mut p);
        // readLabel: dispatch identifiers, never display strings.
        if line.get(p) == Some(&b'*') {
            p += 1;
            space(line, &mut p);
        }
        if !line
            .get(p)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            return Vec::new();
        }
        while line
            .get(p)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            p += 1;
        }
        space(line, &mut p);
        if end(line, p) {
            return fields;
        }
        if line.get(p) != Some(&b',') {
            return Vec::new();
        }
        p += 1;
        space(line, &mut p);
    }
}

fn field_locator(field: &DisplayField) -> String {
    format!("{}:{}", field.command, field.argument)
}

fn entry_locator<'a>(id: &'a str, name: &str) -> Option<(usize, Option<&'a str>)> {
    let (file, locator) = id.split_once('#')?;
    if !file.eq_ignore_ascii_case(name) {
        return None;
    }
    let (line, field) = match locator.split_once(':') {
        Some((line, field)) => (line, Some(field)),
        None => (locator, None),
    };
    Some((line.parse::<usize>().ok()?.checked_sub(1)?, field))
}

fn line_skeleton<'a>(line: &'a [u8], fields: &[DisplayField]) -> Vec<&'a [u8]> {
    let mut start = 0;
    let mut parts = Vec::new();
    for field in fields {
        parts.push(&line[start..field.range.start]);
        start = field.range.end;
    }
    parts.push(&line[start..]);
    parts
}

// ─── Plugin ────────────────────────────────────────────────────────────────

impl FormatPlugin for NScripterPlugin {
    fn id(&self) -> &str {
        "nscripter"
    }

    fn name(&self) -> &str {
        "NScripter / ONScripter"
    }

    fn description(&self) -> &str {
        "NScripter scripts (0.txt / 00.txt + numbered continuations; nscr_sec.dat rot5 XOR; nscript.dat XOR 0x84) — synthetic"
    }

    fn stability(&self) -> locust_core::extraction::FormatStability {
        locust_core::extraction::FormatStability::Experimental
    }

    fn supported_extensions(&self) -> &[&str] {
        &[".txt", ".dat", ".nsa"]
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

    fn extract_with_diagnostics(&self, path: &Path) -> Result<Extraction> {
        let root = Self::root_dir(path);
        let label = path.display().to_string();

        // Engine priority: nscript.___ outranks nscript.dat. If the engine would
        // load the unsupported container, extracting nscript.dat would translate
        // a file the game never reads — error loudly instead.
        if Self::engine_picks_unsupported(&root) {
            return Err(parse_err(
                &label,
                "engine would load nscript.___ (unsupported mode-3 key table); \
                 this Experimental cut supports 0.txt, 00.txt, nscr_sec.dat, and nscript.dat \
                 (nscript.___ needs --key-exe / key table)",
            ));
        }
        let Some(containers) = Self::select_containers(path) else {
            if Self::has_nsa(&root) {
                return Err(parse_err(
                    &label,
                    "arc.nsa / .nsa archive present but no supported script container \
                     (0.txt / 00.txt / nscr_sec.dat / nscript.dat); archive unpack is out of scope",
                ));
            }
            return Err(parse_err(
                &label,
                "no NScripter script container found \
                 (expected 0.txt, 00.txt, nscr_sec.dat, or nscript.dat)",
            ));
        };

        let mut all = Vec::new();
        let mut warnings = Vec::new();
        let count = containers.len();
        for selected in containers {
            let bytes = std::fs::read(&selected.path)?;
            let text = match decode_container(&bytes, selected.kind, &selected.name) {
                Ok((text, _crlf)) => text,
                // No script is left to offer.
                Err(error) if warnings.len() + 1 == count => return Err(error),
                Err(error) => {
                    warnings.push(format!("skipped {}: {error}", selected.name));
                    continue;
                }
            };

            for (idx, line) in text.split('\n').enumerate() {
                let line = line.strip_suffix('\r').unwrap_or(line);
                let line_no = idx + 1;
                if !is_player_text_line(line) {
                    for field in display_fields(line.as_bytes()) {
                        let id = format!("{}#{}:{}", selected.name, line_no, field_locator(&field));
                        let mut entry =
                            StringEntry::new(id, &line[field.range.clone()], selected.path.clone())
                                .with_format_id("nscripter");
                        entry.tags = vec![field.command.into()];
                        entry
                            .metadata
                            .insert("nscripter_line".into(), serde_json::json!(line));
                        all.push(entry);
                    }
                    continue;
                }
                let id = format!("{}#{}", selected.name, line_no);
                let mut entry =
                    StringEntry::new(id, line, selected.path.clone()).with_format_id("nscripter");
                entry.tags = vec!["dialogue".into()];
                all.push(entry);
            }
        }
        Ok(Extraction {
            complete: warnings.is_empty(),
            entries: all,
            warnings,
        })
    }

    fn keeps_cleared_texts(&self) -> bool {
        true
    }

    fn prepare_revision_entries(
        &self,
        entries: &mut [StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<()> {
        // Core supplies these keys only for a verified prior Direct output with
        // a verified pristine backup. RevisionOriginal's text reader is UTF-8
        // only, so decode verified original bytes for dialogue source identity.
        // Display fields also validate the extraction snapshot and all non-value
        // bytes on the line. Never relax normal inject checks.
        for (current_path, original) in originals {
            let Some(name) = current_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(kind) = ContainerKind::from_name(&name.to_ascii_lowercase()) else {
                continue;
            };
            let bytes = std::fs::read(current_path)?;
            let (current, _) = decode_container(&bytes, kind, name)?;
            let lines: Vec<_> = current
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .collect();
            let (pristine, _) = decode_container(&original.read_bytes()?, kind, name)?;
            let original_lines: Vec<_> = pristine
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .collect();
            for entry in entries.iter_mut().filter(|e| e.file_path == *current_path) {
                let Some((line_no, locator)) = entry_locator(&entry.id, name) else {
                    continue;
                };
                let Some(locator) = locator else {
                    if let (Some(old), Some(new)) =
                        (original_lines.get(line_no), lines.get(line_no))
                    {
                        if *old == entry.source
                            && is_player_text_line(old)
                            && is_player_text_line(new)
                        {
                            entry.source = (*new).to_owned();
                        }
                    }
                    continue;
                };
                let Some(old) = entry
                    .metadata
                    .get("nscripter_line")
                    .and_then(|v| v.as_str())
                else {
                    continue;
                };
                let Some(new) = lines.get(line_no) else {
                    continue;
                };
                let old_fields = display_fields(old.as_bytes());
                let new_fields = display_fields(new.as_bytes());
                if old_fields.len() != new_fields.len()
                    || line_skeleton(old.as_bytes(), &old_fields)
                        != line_skeleton(new.as_bytes(), &new_fields)
                {
                    continue;
                }
                for (a, b) in old_fields.iter().zip(&new_fields) {
                    if field_locator(a) == locator && entry.source == old[a.range.clone()] {
                        entry.source = new[b.range.clone()].to_owned();
                        entry
                            .metadata
                            .insert("nscripter_line".into(), serde_json::json!(new));
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
        let mut report = InjectionReport {
            skip_reasons: Default::default(),
            files_modified: 0,
            strings_written: 0,
            strings_skipped: 0,
            warnings: Vec::new(),
            files_written: Vec::new(),
        };
        let mut by_file: HashMap<PathBuf, Vec<&StringEntry>> = HashMap::new();
        for e in entries {
            by_file.entry(e.file_path.clone()).or_default().push(e);
        }
        let search_root = Self::root_dir(path);
        for (file_path, file_entries) in by_file {
            let actual = if file_path.exists() {
                file_path.clone()
            } else {
                search_root.join(file_path.file_name().unwrap_or_default())
            };
            let name = actual
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("script");
            let Some(kind) = ContainerKind::from_name(&name.to_ascii_lowercase()) else {
                report.skip("unsupported_container", file_entries.len());
                report.warnings.push(format!(
                    "unsupported container for inject: {}",
                    actual.display()
                ));
                continue;
            };
            let bytes = match std::fs::read(&actual) {
                Ok(bytes) => bytes,
                Err(error) => {
                    report.skip("read_error", file_entries.len());
                    report
                        .warnings
                        .push(format!("read {}: {error}", actual.display()));
                    continue;
                }
            };
            if let Err(error) = decode_container(&bytes, kind, name) {
                report.skip("decode_error", file_entries.len());
                report
                    .warnings
                    .push(format!("cannot decode {}: {error}", actual.display()));
                continue;
            }
            let plain = transform_container(&bytes, kind);
            let mut start = 0;
            let lines: Vec<_> = plain
                .split(|b| *b == b'\n')
                .map(|line| {
                    let offset = start;
                    start += line.len() + 1;
                    (offset, line.strip_suffix(b"\r").unwrap_or(line))
                })
                .collect();
            let mut counts = HashMap::new();
            for e in &file_entries {
                if e.translation.is_some() {
                    *counts.entry(e.id.as_str()).or_insert(0usize) += 1;
                }
            }
            let mut edits: Vec<(Range<usize>, Vec<u8>)> = Vec::new();
            for entry in file_entries {
                let Some(translation) = entry.translation.as_deref() else {
                    report.skip("missing_translation", 1);
                    continue;
                };
                // Resolve every row against the unmodified file, before changing
                // any lengths. Multiple equal labels therefore cannot drift.
                let replacement = (|| -> std::result::Result<_, &'static str> {
                    if counts.get(entry.id.as_str()).copied().unwrap_or(0) != 1 {
                        return Err("ambiguous_locator");
                    }
                    let (line_no, locator) =
                        entry_locator(&entry.id, name).ok_or("invalid_locator")?;
                    let (offset, raw) = lines.get(line_no).ok_or("invalid_locator")?;
                    let (line, _, _) = encoding_rs::SHIFT_JIS.decode(raw);
                    let (range, value) = if let Some(locator) = locator {
                        let fields = display_fields(raw);
                        let field = fields
                            .iter()
                            .find(|f| field_locator(f) == locator)
                            .ok_or("invalid_locator")?;
                        let (source, _, _) =
                            encoding_rs::SHIFT_JIS.decode(&raw[field.range.clone()]);
                        if source != entry.source {
                            return Err("source_mismatch");
                        }
                        if entry
                            .metadata
                            .get("nscripter_line")
                            .and_then(|v| v.as_str())
                            != Some(line.as_ref())
                        {
                            return Err("line_mismatch");
                        }
                        // parseStr terminates at the first quote, with no escape.
                        if translation.contains(['"', '\r', '\n', '\0']) {
                            return Err("unsafe_quoted_value");
                        }
                        (field.range.clone(), Cow::Borrowed(translation))
                    } else {
                        if line != entry.source {
                            return Err("source_changed");
                        }
                        if !is_player_text_line(&line) {
                            return Err("not_dialogue");
                        }
                        // Inventory scanning assumes one engine-visible line.
                        // A NUL terminates engine input before later controls.
                        if translation.contains(['\r', '\n']) {
                            return Err("embedded_line_break");
                        }
                        if translation.contains('\0') {
                            return Err("embedded_control_char");
                        }
                        (
                            0..raw.len(),
                            normalize_dialogue_translation(&line, translation)?,
                        )
                    };
                    // Identity translations must retain the original CP932 aliases,
                    // even when encoding the same Unicode would choose other bytes.
                    if value == entry.source {
                        return Err("unchanged");
                    }
                    let (encoded, _, errors) = encoding_rs::SHIFT_JIS.encode(&value);
                    if errors {
                        return Err("not_encodable_as_Shift-JIS");
                    }
                    if locator.is_none() {
                        // Validate the engine-visible form: CP932 also encodes the
                        // Unicode yen sign as an ASCII backslash (page wait).
                        let (engine_value, _, _) = encoding_rs::SHIFT_JIS.decode(&encoded);
                        if dialogue_controls(&line) != dialogue_controls(&engine_value) {
                            return Err("control_inventory_mismatch");
                        }
                    }
                    if raw[range.clone()] == *encoded {
                        return Err("unchanged");
                    }
                    Ok((
                        offset + range.start..offset + range.end,
                        encoded.into_owned(),
                    ))
                })();
                match replacement {
                    Ok(edit) => edits.push(edit),
                    Err(reason) => {
                        report.skip(reason, 1);
                        if reason != "unchanged" {
                            report
                                .warnings
                                .push(format!("{}: {reason}; skipped", entry.id));
                        }
                    }
                }
            }
            if edits.is_empty() {
                continue;
            }
            edits.sort_by_key(|(range, _)| range.start);
            if edits.windows(2).any(|w| w[0].0.end > w[1].0.start) {
                report.skip("overlapping_locators", edits.len());
                report
                    .warnings
                    .push(format!("{name}: overlapping locators; skipped"));
                continue;
            }
            let mut out = Vec::new();
            let mut cursor = 0;
            for (range, replacement) in &edits {
                out.extend_from_slice(&plain[cursor..range.start]);
                out.extend_from_slice(replacement);
                cursor = range.end;
            }
            out.extend_from_slice(&plain[cursor..]);
            std::fs::write(&actual, transform_container(&out, kind))?;
            report.files_modified += 1;
            report.files_written.push(actual);
            report.strings_written += edits.len();
        }
        Ok(report)
    }
}

// ─── Tests (synthetic fixtures only) ───────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use locust_core::{models::ValidationKind, validation::Validator};
    use std::fs;

    fn tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("locust_nscr_")
            .tempdir()
            .unwrap()
    }

    /// Minimal NScripter-ish script with code + JP dialogue + English backtick + waits.
    fn sample_script() -> &'static str {
        "; comment line\r\n\
*start\r\n\
bg black,0\r\n\
wait 30\r\n\
`Hello, world!`\r\n\
こんにちは。@\r\n\
ナレーションです\\\r\n\
goto *end\r\n\
*end\r\n\
click"
    }

    fn encode_sjis_fixture(text: &str) -> Vec<u8> {
        let (bytes, _, err) = encoding_rs::SHIFT_JIS.encode(text);
        assert!(!err, "fixture must encode as Shift-JIS");
        bytes.into_owned()
    }

    fn write_0_txt(dir: &Path, text: &str) {
        fs::write(dir.join("0.txt"), encode_sjis_fixture(text)).unwrap();
    }

    fn write_nscript_dat(dir: &Path, text: &str) {
        let plain = encode_sjis_fixture(text);
        let xored = xor_bytes(&plain, NSCRIPT_DAT_XOR);
        fs::write(dir.join("nscript.dat"), xored).unwrap();
    }

    fn write_nscr_sec(dir: &Path, text: &str) {
        let plain = encode_sjis_fixture(text);
        let xored = xor_rot5_bytes(&plain);
        fs::write(dir.join("nscr_sec.dat"), xored).unwrap();
    }

    #[test]
    fn a_damaged_script_does_not_hide_the_others() {
        let dir = tempdir();
        write_0_txt(dir.path(), "`Opening\\\r\n");
        fs::write(dir.path().join("1.txt"), b"`Broken \xFF\xFF\\\n").unwrap();
        fs::write(dir.path().join("2.txt"), b"`Later chapter\\\n").unwrap();
        let plugin = NScripterPlugin::new();
        let found = plugin.extract_with_diagnostics(dir.path()).unwrap();
        let texts: Vec<_> = found
            .entries
            .iter()
            .map(|row| row.source.as_str())
            .collect();
        assert_eq!(texts, ["`Opening\\", "`Later chapter\\"]);
        assert!(!found.complete, "its saved rows must stay");
        assert_eq!(found.warnings.len(), 1, "{:?}", found.warnings);
        assert!(found.warnings[0].contains("1.txt"), "{:?}", found.warnings);

        for name in ["0.txt", "2.txt"] {
            fs::write(dir.path().join(name), b"`Broken \xFF\xFF\\\n").unwrap();
        }
        assert!(plugin.extract(dir.path()).is_err(), "no script is readable");
    }

    #[test]
    fn w7_numbered_extract_and_inject_roundtrip() {
        let dir = tempdir();
        write_0_txt(dir.path(), "`Opening\\\r\n");
        fs::write(dir.path().join("1.txt"), b"`Later chapter\\\n").unwrap();
        let plugin = NScripterPlugin::new();
        // Selecting the entry script directly must include its continuations too.
        for input in [dir.path().to_path_buf(), dir.path().join("0.txt")] {
            let entries = plugin.extract(&input).unwrap();
            assert_eq!(
                entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
                ["0.txt#1", "1.txt#1"]
            );
            assert_eq!(
                entries
                    .iter()
                    .map(|e| e.source.as_str())
                    .collect::<Vec<_>>(),
                ["`Opening\\", "`Later chapter\\"]
            );
            for (entry, name) in entries.iter().zip(["0.txt", "1.txt"]) {
                assert_eq!(entry.file_path, dir.path().join(name));
            }
        }
        let mut entries = plugin.extract(dir.path()).unwrap();
        entries[0].translation = Some("Inicio\\".into());
        entries[1].translation = Some("Capitulo posterior\\".into());
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!((report.files_modified, report.strings_written), (2, 2));
        assert_eq!(report.strings_skipped, 0, "{report:?}");
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(
            fs::read(dir.path().join("0.txt")).unwrap(),
            b"`Inicio\\\r\n"
        );
        assert_eq!(
            fs::read(dir.path().join("1.txt")).unwrap(),
            b"`Capitulo posterior\\\n"
        );
        let again = plugin.extract(dir.path()).unwrap();
        assert_eq!(
            again
                .iter()
                .map(|e| (e.id.as_str(), e.source.as_str()))
                .collect::<Vec<_>>(),
            [
                ("0.txt#1", "`Inicio\\"),
                ("1.txt#1", "`Capitulo posterior\\")
            ]
        );
    }

    #[test]
    fn w7_numbered_keeps_existing_zero_ids() {
        let dir = tempdir();
        write_0_txt(
            dir.path(),
            "; header\r\ncaption \"Title\"\n`Opening\\\r\nrmenu \"Skip\",skip\n",
        );
        let plugin = NScripterPlugin::new();
        let before = plugin.extract(dir.path()).unwrap();
        assert_eq!(
            before.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["0.txt#2:caption:0", "0.txt#3", "0.txt#4:rmenu:0"]
        );
        fs::write(dir.path().join("1.txt"), b"`Later chapter\\\n").unwrap();
        let after = plugin.extract(dir.path()).unwrap();
        assert_eq!(after.len(), before.len() + 1);
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(
                (&old.id, &old.source, &old.file_path),
                (&new.id, &new.source, &new.file_path)
            );
        }
        assert_eq!(after.last().unwrap().id, "1.txt#1");
    }

    #[test]
    fn w7_numbered_inject_changes_only_translated_file_and_ranges() {
        for translated_name in ["0.txt", "1.txt"] {
            let dir = tempdir();
            // Preserve a non-canonical CP932 alias, mixed newlines, command
            // fields, Japanese bytes and a final line without a newline.
            let prefix = [b";".as_slice(), &[0xed, 0x40], b"\r\ncaption \"Keep\"\n"].concat();
            let tail = encode_sjis_fixture("\r\n; 終わり");
            let originals: Vec<_> = ["Opening", "Later chapter"]
                .iter()
                .map(|text| {
                    [
                        prefix.as_slice(),
                        format!("`{text}\\").as_bytes(),
                        tail.as_slice(),
                    ]
                    .concat()
                })
                .collect();
            for (name, bytes) in ["0.txt", "1.txt"].iter().zip(&originals) {
                fs::write(dir.path().join(name), bytes).unwrap();
            }
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 4);
            let target = entries
                .iter_mut()
                .find(|e| e.id == format!("{translated_name}#3"))
                .unwrap();
            target.translation = Some("翻訳済み\\".into());
            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(
                (
                    report.files_modified,
                    report.strings_written,
                    report.strings_skipped
                ),
                (1, 1, 3),
                "{report:?}"
            );
            assert_eq!(report.files_written, [dir.path().join(translated_name)]);
            assert!(report.warnings.is_empty(), "{report:?}");
            for (name, original) in ["0.txt", "1.txt"].iter().zip(&originals) {
                let expected = if *name == translated_name {
                    [
                        prefix.as_slice(),
                        encode_sjis_fixture("翻訳済み\\").as_slice(),
                        tail.as_slice(),
                    ]
                    .concat()
                } else {
                    original.clone()
                };
                assert_eq!(fs::read(dir.path().join(name)).unwrap(), expected, "{name}");
            }
            let again = plugin.extract(dir.path()).unwrap();
            assert_eq!(
                again
                    .iter()
                    .find(|e| e.id == format!("{translated_name}#3"))
                    .unwrap()
                    .source,
                "翻訳済み\\"
            );
        }
    }

    #[test]
    fn w7_numbered_continuation_identity_and_missing_rows_do_not_write() {
        let dir = tempdir();
        write_0_txt(dir.path(), "`Opening\\\n");
        let original = [b";".as_slice(), &[0xed, 0x40], b"\r\n`Later chapter\\\n"].concat();
        let path = dir.path().join("1.txt");
        fs::write(&path, &original).unwrap();
        for translation in [None, Some("`Later chapter\\".into())] {
            // Construct this locator independently to exercise inject recognition.
            let reason = if translation.is_some() {
                "unchanged"
            } else {
                "missing_translation"
            };
            let mut entry = StringEntry::new("1.txt#2", "`Later chapter\\", path.clone());
            entry.translation = translation;
            let report = NScripterPlugin::new().inject(dir.path(), &[entry]).unwrap();
            assert_eq!(
                (
                    report.files_modified,
                    report.strings_written,
                    report.strings_skipped
                ),
                (0, 0, 1)
            );
            assert!(report.files_written.is_empty());
            assert_eq!(report.skip_reasons.get(reason), Some(&1));
            assert!(report.warnings.is_empty(), "{report:?}");
            assert_eq!(fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn w7_numbered_skips_gaps_in_numeric_order_through_99() {
        let dir = tempdir();
        // ScriptHandler::readScript loops i = 0..99 and reads only when fp is
        // non-null; no break on missing 2.txt. Source: ogapee/onscripter,
        // ScriptHandler.cpp, a4fb132abd7fc01f058f383391cf3a9298bc5e6a, lines 1087-1097.
        for name in [
            "99.txt", "3.txt", "0.txt", "10.txt", "1.txt", "100.txt", "000.txt",
        ] {
            fs::write(dir.path().join(name), format!("`{name}\\\n")).unwrap();
        }
        let entries = NScripterPlugin::new().extract(dir.path()).unwrap();
        assert_eq!(
            entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["0.txt#1", "1.txt#1", "3.txt#1", "10.txt#1", "99.txt#1"]
        );
    }

    #[test]
    fn w7_numbered_encrypted_selection_never_appends_plain_scripts() {
        for selected_name in ["nscript.dat", "nscr_sec.dat"] {
            let dir = tempdir();
            write_nscript_dat(dir.path(), "`Encrypted dat\\\n");
            if selected_name == "nscr_sec.dat" {
                write_nscr_sec(dir.path(), "`Encrypted sec\\\r\n");
            }
            let plain = b"`Plain continuation\\\r\n";
            for name in ["1.txt", "01.txt", "3.txt", "99.txt"] {
                fs::write(dir.path().join(name), plain).unwrap();
            }
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, format!("{selected_name}#1"));
            let unselected_dat = fs::read(dir.path().join("nscript.dat")).unwrap();
            entries[0].translation = Some("Encrypted translation\\".into());
            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!((report.files_modified, report.strings_written), (1, 1));
            assert_eq!(report.files_written, [dir.path().join(selected_name)]);
            assert_eq!(
                plugin.extract(dir.path()).unwrap()[0].source,
                "`Encrypted translation\\"
            );
            for name in ["1.txt", "01.txt", "3.txt", "99.txt"] {
                assert_eq!(fs::read(dir.path().join(name)).unwrap(), plain);
            }
            if selected_name == "nscr_sec.dat" {
                assert_eq!(
                    fs::read(dir.path().join("nscript.dat")).unwrap(),
                    unselected_dat
                );
            }
        }
    }

    #[test]
    fn w7_numbered_plain_selection_keeps_encrypted_bytes_untouched() {
        let dir = tempdir();
        write_0_txt(dir.path(), "`Opening\\\n");
        fs::write(dir.path().join("1.txt"), b"`Later chapter\\\n").unwrap();
        write_nscript_dat(dir.path(), "`Encrypted dat\\\n");
        write_nscr_sec(dir.path(), "`Encrypted sec\\\n");
        let encrypted: Vec<_> = ["nscript.dat", "nscr_sec.dat"]
            .iter()
            .map(|name| fs::read(dir.path().join(name)).unwrap())
            .collect();
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 2);
        for entry in &mut entries {
            entry.translation = Some("Plain translation\\".into());
        }
        assert_eq!(
            plugin.inject(dir.path(), &entries).unwrap().files_modified,
            2
        );
        for (name, bytes) in ["nscript.dat", "nscr_sec.dat"].iter().zip(encrypted) {
            assert_eq!(fs::read(dir.path().join(name)).unwrap(), bytes);
        }
    }

    #[test]
    fn w7_numbered_direct_continuation_uses_its_own_locator() {
        for name in ["1.TXT", "01.txt", "9.txt", "09.txt", "10.txt", "99.txt"] {
            let dir = tempdir();
            let path = dir.path().join(name);
            fs::write(&path, b"`Later chapter\\\r\n").unwrap();
            let plugin = NScripterPlugin::new();
            assert!(plugin.detect(&path), "{name}");
            let mut entries = plugin.extract(&path).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, format!("{}#1", name.to_ascii_lowercase()));
            entries[0].translation = Some("Later translation\\".into());
            assert_eq!(plugin.inject(&path, &entries).unwrap().strings_written, 1);
            assert_eq!(fs::read(&path).unwrap(), b"`Later translation\\\r\n");
        }
        for name in ["100.txt", "000.txt", "-1.txt", "chapter.txt"] {
            let dir = tempdir();
            let path = dir.path().join(name);
            fs::write(&path, b"`Not a numbered script\\\n").unwrap();
            let plugin = NScripterPlugin::new();
            assert!(!plugin.detect(&path), "{name}");
            let entry = StringEntry::new(
                format!("{name}#1"),
                "`Not a numbered script\\",
                path.clone(),
            );
            assert!(plugin.extract(&path).is_err(), "{name}");
            assert_eq!(
                plugin
                    .inject(&path, &[entry])
                    .unwrap()
                    .skip_reasons
                    .get("unsupported_container"),
                Some(&1)
            );
        }
    }

    #[test]
    fn w7_numbered_double_zero_family_uses_padded_continuations() {
        let dir = tempdir();
        for name in [
            "00.txt", "01.txt", "03.txt", "10.txt", "99.txt", "1.txt", "3.txt",
        ] {
            fs::write(dir.path().join(name), format!("`{name}\\\n")).unwrap();
        }
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        assert_eq!(
            entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["00.txt#1", "01.txt#1", "03.txt#1", "10.txt#1", "99.txt#1"]
        );
        for entry in &mut entries {
            entry.translation = Some("Padded translation\\".into());
        }
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!(
            (
                report.files_modified,
                report.strings_written,
                report.strings_skipped
            ),
            (5, 5, 0),
            "{report:?}"
        );
        assert!(plugin
            .extract(dir.path())
            .unwrap()
            .iter()
            .all(|e| e.source == "`Padded translation\\"));
        for name in ["1.txt", "3.txt"] {
            assert_eq!(
                fs::read(dir.path().join(name)).unwrap(),
                format!("`{name}\\\n").as_bytes()
            );
        }
        // The existing entry-script priority still selects 0.txt over 00.txt.
        write_0_txt(dir.path(), "`Opening\\\n");
        assert_eq!(
            plugin
                .extract(dir.path())
                .unwrap()
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["0.txt#1", "1.txt#1", "3.txt#1", "10.txt#1", "99.txt#1"]
        );
    }

    #[test]
    fn w7_numbered_verified_revision_handles_continuation_fields_and_dialogue() {
        for (base, continuation) in [("0.txt", "1.txt"), ("00.txt", "01.txt")] {
            let dir = tempdir();
            fs::write(dir.path().join(base), b"; entry script\n").unwrap();
            let path = dir.path().join(continuation);
            fs::write(
                &path,
                encode_sjis_fixture("caption \"Title\"\r\nこんにちは。@\n"),
            )
            .unwrap();
            let saved = dir.path().join("original.bin");
            fs::copy(&path, &saved).unwrap();
            let originals =
                HashMap::from([(path.clone(), RevisionOriginal::capture(&saved).unwrap())]);
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].id, format!("{continuation}#1:caption:0"));
            assert_eq!(entries[1].id, format!("{continuation}#2"));
            entries[0].translation = Some("First title".into());
            entries[1].translation = Some("First dialogue@".into());
            assert_eq!(
                plugin.inject(dir.path(), &entries).unwrap().strings_written,
                2
            );
            plugin
                .prepare_revision_entries(&mut entries, &originals)
                .unwrap();
            assert_eq!(entries[0].source, "First title");
            assert_eq!(entries[1].source, "`First dialogue@");
            entries[0].translation = Some("Second title".into());
            entries[1].translation = Some("Second dialogue@".into());
            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(
                (
                    report.files_modified,
                    report.strings_written,
                    report.strings_skipped
                ),
                (1, 2, 0),
                "{report:?}"
            );
            assert_eq!(
                fs::read(&path).unwrap(),
                b"caption \"Second title\"\r\n`Second dialogue@\n"
            );
            assert_eq!(
                fs::read(dir.path().join(base)).unwrap(),
                b"; entry script\n"
            );
        }
    }

    #[test]
    fn test_xor84_self_inverse() {
        let data = b"hello nscript";
        let once = xor_bytes(data, NSCRIPT_DAT_XOR);
        assert_ne!(once.as_slice(), data.as_slice());
        let twice = xor_bytes(&once, NSCRIPT_DAT_XOR);
        assert_eq!(twice.as_slice(), data.as_slice());
        // Spot-check constant matches ONScripter ScriptHandler.cpp readScriptSub.
        assert_eq!(NSCRIPT_DAT_XOR, 0x84);
    }

    #[test]
    fn test_xor_rot5_self_inverse_and_magic() {
        assert_eq!(NSCR_SEC_MAGIC, [0x79, 0x57, 0x0D, 0x80, 0x04]);
        let data = b"hello nscr_sec rotating key!!";
        let once = xor_rot5_bytes(data);
        assert_ne!(once.as_slice(), data.as_slice());
        // First five bytes use distinct key bytes.
        assert_eq!(once[0], data[0] ^ 0x79);
        assert_eq!(once[1], data[1] ^ 0x57);
        assert_eq!(once[5], data[5] ^ 0x79);
        let twice = xor_rot5_bytes(&once);
        assert_eq!(twice.as_slice(), data.as_slice());
    }

    #[test]
    fn test_is_player_text_line() {
        assert!(is_player_text_line("`English`"));
        assert!(is_player_text_line("  `padded`"));
        assert!(is_player_text_line("こんにちは。@"));
        assert!(is_player_text_line("「台詞」/"));
        assert!(!is_player_text_line("; comment"));
        assert!(!is_player_text_line("*start"));
        assert!(!is_player_text_line("bg black,0"));
        assert!(!is_player_text_line("wait 30"));
        assert!(!is_player_text_line("goto *end"));
        assert!(!is_player_text_line(""));
        assert!(!is_player_text_line("   "));
    }

    #[test]
    fn test_detect_0_txt_dir() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(&dir, sample_script());
        assert!(NScripterPlugin::new().detect(&dir));
    }

    #[test]
    fn test_detect_nscript_dat_dir() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_nscript_dat(&dir, sample_script());
        assert!(NScripterPlugin::new().detect(&dir));
    }

    #[test]
    fn test_detect_arc_nsa_only_still_true() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::write(dir.join("arc.nsa"), b"NSA\0fake").unwrap();
        assert!(NScripterPlugin::new().detect(&dir));
    }

    #[test]
    fn test_detect_non_nscripter() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::write(dir.join("readme.md"), b"nope").unwrap();
        assert!(!NScripterPlugin::new().detect(&dir));
    }

    #[test]
    fn test_extract_0_txt_filters_and_ids() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(&dir, sample_script());
        let plugin = NScripterPlugin::new();
        let entries = plugin.extract(&dir).unwrap();
        let sources: Vec<&str> = entries.iter().map(|e| e.source.as_str()).collect();

        assert!(
            sources.iter().any(|s| s.contains("Hello, world")),
            "missing backtick dialogue: {sources:?}"
        );
        assert!(
            sources.iter().any(|s| s.contains("こんにちは")),
            "missing JP dialogue: {sources:?}"
        );
        assert!(
            sources.iter().any(|s| s.contains("ナレーション")),
            "missing narration with wait marker: {sources:?}"
        );
        // Wait markers stay inside the string
        assert!(
            sources
                .iter()
                .any(|s| s.ends_with('@') || s.contains("。@")),
            "expected @ wait marker kept: {sources:?}"
        );
        assert!(
            sources.iter().any(|s| s.contains('\\')),
            "expected \\ wait marker kept: {sources:?}"
        );

        // Code lines must not leak
        assert!(
            sources.iter().all(|s| !s.starts_with(';')
                && !s.starts_with('*')
                && !s.starts_with("bg ")
                && !s.starts_with("wait ")
                && !s.starts_with("goto ")
                && *s != "click"),
            "non-text leaked: {sources:?}"
        );

        assert!(
            entries.iter().all(|e| e.id.starts_with("0.txt#")),
            "ids: {:?}",
            entries.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
        for e in &entries {
            assert!(!e.metadata.contains_key("binary_slot"));
            // Injection leaves out what Shift-JIS lacks, so validation says it before.
            let refused = |translation: &str| {
                let mut row = e.clone();
                row.translation = Some(translation.into());
                Validator::validate_entry(&row).iter().any(|issue| {
                    matches!(issue.kind, ValidationKind::UnencodableTranslation { .. })
                })
            };
            assert!(refused("¿Vamos?") && !refused("Vamos"), "{}", e.id);
        }
    }

    #[test]
    fn test_extract_nscript_dat() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_nscript_dat(&dir, sample_script());
        let entries = NScripterPlugin::new().extract(&dir).unwrap();
        assert!(
            entries.iter().any(|e| e.source.contains("こんにちは")),
            "xor-decoded extract failed: {:?}",
            entries.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(entries.iter().all(|e| e.id.starts_with("nscript.dat#")));
    }

    #[test]
    fn test_priority_prefers_0_txt_over_nscript_dat() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(&dir, "`from zero`\r\n");
        write_nscript_dat(&dir, "`from dat`\r\n");
        let entries = NScripterPlugin::new().extract(&dir).unwrap();
        assert!(
            entries.iter().any(|e| e.source.contains("from zero")),
            "expected 0.txt win: {:?}",
            entries.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(entries.iter().all(|e| !e.source.contains("from dat")));
    }

    #[test]
    fn test_inject_roundtrip_0_txt() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(&dir, sample_script());
        roundtrip_translate(&dir, "`Hola, mundo!`");
    }

    fn assert_japanese_to_ascii_stays_dialogue(dir: &Path) {
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(dir).unwrap();
        assert_eq!(entries.len(), 1);
        entries[0].translation = Some("Hello.@".into());

        let report = plugin.inject(dir, &entries).unwrap();
        assert_eq!(report.files_modified, 1, "{report:?}");
        assert_eq!(report.strings_written, 1, "{report:?}");
        assert_eq!(report.strings_skipped, 0, "{report:?}");
        assert!(report.warnings.is_empty(), "{report:?}");

        let again = plugin.extract(dir).unwrap();
        assert_eq!(again.len(), 1, "ASCII translation must remain dialogue");
        assert_eq!(again[0].source, "`Hello.@");
        assert_eq!(again[0].id, entries[0].id);
    }

    #[test]
    fn japanese_to_ascii_stays_dialogue() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(&dir, "こんにちは。@\n");
        assert_japanese_to_ascii_stays_dialogue(&dir);
        assert_eq!(fs::read(dir.join("0.txt")).unwrap(), b"`Hello.@\n");
    }

    #[test]
    fn japanese_to_ascii_stays_dialogue_nscr_sec() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_nscr_sec(&dir, "こんにちは。@\n");
        assert_japanese_to_ascii_stays_dialogue(&dir);
        assert_eq!(
            fs::read(dir.join("nscr_sec.dat")).unwrap(),
            xor_rot5_bytes(b"`Hello.@\n")
        );
    }

    #[test]
    fn japanese_to_ascii_stays_dialogue_nscript_dat() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_nscript_dat(&dir, "こんにちは。@\n");
        assert_japanese_to_ascii_stays_dialogue(&dir);
        assert_eq!(
            fs::read(dir.join("nscript.dat")).unwrap(),
            xor_bytes(b"`Hello.@\n", NSCRIPT_DAT_XOR)
        );
    }

    #[test]
    fn test_inject_preserves_dialogue_prefixes_and_indentation() {
        for (translation, expected) in [
            ("`Hi", "`Hi"),
            ("  Hi", "  `Hi"),
            (" \t Hi", " \t `Hi"),
            (" \t `Hi", " \t `Hi"),
            ("123", "`123"),
            (";Hi", "`;Hi"),
            ("`Hi@", "`Hi@"),
            ("さようなら。@", "さようなら。@"),
            ("  Hi@", "  `Hi@"),
            (" \t Hi@", " \t `Hi@"),
            (" \t `Hi@", " \t `Hi@"),
            (" \t さようなら。@", " \t さようなら。@"),
            ("123@", "`123@"),
            (";Hi@", "`;Hi@"),
        ] {
            let dir_guard = tempdir();
            let dir = dir_guard.path().to_path_buf();
            write_0_txt(&dir, "こんにちは。@\n");
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(&dir).unwrap();
            entries[0].translation = Some(translation.into());

            let report = plugin.inject(&dir, &entries).unwrap();
            if !translation.ends_with('@') {
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (0, 1),
                    "{translation:?}: {report:?}"
                );
                assert_eq!(
                    report.skip_reasons.get("control_inventory_mismatch"),
                    Some(&1)
                );
                assert_eq!(
                    fs::read(dir.join("0.txt")).unwrap(),
                    encode_sjis_fixture("こんにちは。@\n")
                );
                continue;
            }
            assert_eq!(report.strings_written, 1, "{translation:?}: {report:?}");
            assert_eq!(report.strings_skipped, 0, "{translation:?}: {report:?}");
            assert!(report.warnings.is_empty(), "{report:?}");
            assert_eq!(
                fs::read(dir.join("0.txt")).unwrap(),
                encode_sjis_fixture(&format!("{expected}\n")),
                "{translation:?}"
            );
            let again = plugin.extract(&dir).unwrap();
            assert_eq!(again.len(), 1, "{translation:?}");
            assert_eq!(again[0].source, expected, "{translation:?}");
        }
    }

    /// Without the leading backtick the engine reads `%`, `?` and `$` as
    /// variables and drops every ordinary space.
    #[test]
    fn test_inject_marks_ascii_text_after_a_japanese_first_character() {
        for (source, translation, expected) in [
            (
                "「本当に？」@",
                "「Are you 100% sure?」@",
                "`「Are you 100% sure?」@",
            ),
            ("　はい@", "　It costs $5@", "`　It costs $5@"),
            ("`「はい」@", "「Yes, sir」@", "`「Yes, sir」@"),
            ("「はい」@", "「Yes」@", "「Yes」@"),
            ("「`A`か」@", "「`A B`?」@", "「`A B`?」@"),
            // A line that shows a variable must stay out of that mode.
            ("残り%12個。@", "《%12》 left.@", "《%12》 left.@"),
            ("「$name」@", "「Mr. $name」@", "「Mr. $name」@"),
        ] {
            let dir = tempdir();
            write_0_txt(dir.path(), &format!("「前」@\n{source}\n"));
            let plugin = NScripterPlugin::new();
            let mut row = StringEntry::new("0.txt#1", source, dir.path().join("0.txt"));
            row.id = plugin
                .extract(dir.path())
                .unwrap()
                .into_iter()
                .find(|entry| entry.source == source)
                .map_or(row.id, |entry| entry.id);
            row.translation = Some(translation.into());
            let report = plugin.inject(dir.path(), &[row]).unwrap();
            assert_eq!(report.strings_written, 1, "{translation}: {report:?}");
            assert_eq!(
                fs::read(dir.path().join("0.txt")).unwrap(),
                encode_sjis_fixture(&format!("「前」@\n{expected}\n")),
                "{translation}"
            );
        }
    }

    #[test]
    fn test_inject_refuses_empty_and_whitespace_translations_dropping_wait() {
        for translation in ["", "   ", "\t", " \t ", " \t\n"] {
            let dir_guard = tempdir();
            let dir = dir_guard.path().to_path_buf();
            write_0_txt(&dir, "こんにちは。@\n");
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(&dir).unwrap();
            entries[0].translation = Some(translation.into());

            let report = plugin.inject(&dir, &entries).unwrap();
            assert_eq!(report.strings_written, 0, "{translation:?}: {report:?}");
            assert_eq!(report.strings_skipped, 1, "{translation:?}: {report:?}");
            let reason = if translation.contains('\n') {
                "embedded_line_break"
            } else {
                "control_inventory_mismatch"
            };
            assert_eq!(report.skip_reasons.get(reason), Some(&1));
            assert_eq!(
                fs::read(dir.join("0.txt")).unwrap(),
                encode_sjis_fixture("こんにちは。@\n"),
                "{translation:?}"
            );
        }
    }

    #[test]
    fn fmt4_stale_dialogue_is_skipped_without_changing_bytes() {
        for name in SUPPORTED_CONTAINERS {
            for changed in ["変更した台詞。@", "caption \"Now a command\""] {
                let dir = tempdir();
                let path = dir.path().join(name);
                let kind = ContainerKind::from_name(name).unwrap();
                fs::write(&path, fixture_container("こんにちは。@\r\n; tail\n", kind)).unwrap();
                let plugin = NScripterPlugin::new();
                let mut entries = plugin.extract(dir.path()).unwrap();
                entries[0].translation = Some("Hello.@".into());
                let before = fixture_container(&format!("{changed}\r\n; tail\n"), kind);
                fs::write(&path, &before).unwrap();

                let report = plugin.inject(dir.path(), &entries).unwrap();
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (0, 1),
                    "{name}: {report:?}"
                );
                assert_eq!(
                    report.skip_reasons.get("source_changed"),
                    Some(&1),
                    "{name}: {report:?}"
                );
                assert_eq!(report.files_modified, 0);
                assert!(report.files_written.is_empty());
                assert_eq!(fs::read(&path).unwrap(), before);
            }
        }
    }

    fn assert_embedded_dialogue_control_is_refused(source: &str, translation: &str, reason: &str) {
        for name in SUPPORTED_CONTAINERS {
            let dir = tempdir();
            let path = dir.path().join(name);
            let kind = ContainerKind::from_name(name).unwrap();
            let before = fixture_container(&format!("{source}\r\n; tail\n"), kind);
            fs::write(&path, &before).unwrap();
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 1);
            entries[0].translation = Some(translation.into());

            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(
                (report.strings_written, report.strings_skipped),
                (0, 1),
                "{name}, {translation:?}: {report:?}"
            );
            assert_eq!(report.skip_reasons.get(reason), Some(&1), "{report:?}");
            assert_eq!(report.skip_reasons.values().sum::<usize>(), 1);
            assert!(report.warnings.iter().any(|w| w.contains(reason)));
            assert_eq!(report.files_modified, 0);
            assert!(report.files_written.is_empty());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn fmt4_embedded_lf_dialogue_is_refused_in_all_containers() {
        for translation in ["?/\n??/", "?/\r\n??/"] {
            assert_embedded_dialogue_control_is_refused(
                "台詞/",
                translation,
                "embedded_line_break",
            );
        }
    }

    #[test]
    fn fmt4_embedded_cr_dialogue_is_refused_in_all_containers() {
        assert_embedded_dialogue_control_is_refused("台詞/", "?/\r??/", "embedded_line_break");
    }

    #[test]
    fn fmt4_embedded_nul_dialogue_is_refused_in_all_containers() {
        assert_embedded_dialogue_control_is_refused("台詞@", "Hello\0@", "embedded_control_char");
    }

    #[test]
    fn fmt4_extracted_other_c0_controls_remain_supported() {
        // Extraction preserves these bytes inside dialogue, including TAB.
        let controls: String = (1u8..=0x1f)
            .filter(|b| !matches!(b, b'\r' | b'\n'))
            .map(char::from)
            .collect();
        for name in SUPPORTED_CONTAINERS {
            let dir = tempdir();
            let path = dir.path().join(name);
            let kind = ContainerKind::from_name(name).unwrap();
            let source = format!("台詞{controls}@");
            fs::write(&path, fixture_container(&format!("{source}\r\n"), kind)).unwrap();
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].source, source);
            let translation = format!("Hello{controls}@");
            entries[0].translation = Some(translation.clone());

            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(
                (report.strings_written, report.strings_skipped),
                (1, 0),
                "{name}: {report:?}"
            );
            assert!(report.warnings.is_empty(), "{report:?}");
            assert_eq!(
                fs::read(&path).unwrap(),
                fixture_container(&format!("`{translation}\r\n"), kind)
            );
        }
    }

    #[test]
    fn fmt4_dialogue_control_inventory_mismatches_are_refused() {
        for name in SUPPORTED_CONTAINERS {
            for (source, translation) in [
                ("台詞@", "Hello"),
                ("台詞\\", "Hello"),
                ("台詞/", "Hello"),
                ("台詞!w10", "Hello"),
                ("台詞!s20", "Hello"),
                ("台詞!sd", "Hello"),
                ("台詞!d30", "Hello"),
                ("台詞#123aBC", "Hello"),
                ("台詞`ABC`@", "Hello@"),
                ("台詞@\\", "Hello\\@"),
                ("台詞!w10!s20", "Hello!s20!w10"),
                ("台詞#123456#abcdef", "Hello#abcdef#123456"),
                ("台詞!w10", "Hello!w11"),
                ("台詞#123456", "Hello#123457"),
                ("台詞@", "Hello@@"),
                ("台詞@", "Hello!d30@"),
                ("台詞@", "Hello#123456@"),
                ("台詞@", "Hello`ABC`@"),
                ("台詞@/", "Hello/@"), // EOL continuation moved into ordinary text.
                ("台詞@", "Hello¥@"),  // CP932 encodes U+00A5 as a page wait.
                ("`Text`@", "`Hello@"), // Keep inline half-width toggles after the prefix.
            ] {
                let dir = tempdir();
                let path = dir.path().join(name);
                let kind = ContainerKind::from_name(name).unwrap();
                let before = fixture_container(&format!("{source}\r\n; tail\n"), kind);
                fs::write(&path, &before).unwrap();
                let plugin = NScripterPlugin::new();
                let mut entries = plugin.extract(dir.path()).unwrap();
                entries[0].translation = Some(translation.into());

                let report = plugin.inject(dir.path(), &entries).unwrap();
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (0, 1),
                    "{name}, {source:?} -> {translation:?}: {report:?}"
                );
                assert_eq!(
                    report.skip_reasons.get("control_inventory_mismatch"),
                    Some(&1),
                    "{report:?}"
                );
                assert!(report
                    .warnings
                    .iter()
                    .any(|w| w.contains("control_inventory_mismatch")));
                assert_eq!(report.files_modified, 0);
                assert_eq!(fs::read(&path).unwrap(), before);
            }
        }
    }

    #[test]
    fn fmt4_matching_dialogue_controls_are_written_with_raw_splicing() {
        for name in SUPPORTED_CONTAINERS {
            for (source, translation) in [
                ("台詞@\\", "Hello@\\"),
                (
                    "台詞!w10!s20!sd!d30#123aBC`ABC`@/",
                    "Hello!w10!s20!sd!d30#123aBC`DEF`@/",
                ),
                ("台詞/続き#no-color!wow@", "Hello/there#not-hex!wow@"),
                ("台詞\\", "Hello¥"),
                ("`Text`@", "`Hello`@"),
            ] {
                let dir = tempdir();
                let path = dir.path().join(name);
                let kind = ContainerKind::from_name(name).unwrap();
                // A non-canonical CP932 alias in an untouched comment plus mixed newlines.
                let prefix = [b";".as_slice(), &[0xed, 0x40], b"\r\n"].concat();
                let original = [
                    prefix.clone(),
                    encode_sjis_fixture(&format!("{source}\n; tail\r\n")),
                ]
                .concat();
                fs::write(&path, transform_container(&original, kind)).unwrap();
                let plugin = NScripterPlugin::new();
                let mut entries = plugin.extract(dir.path()).unwrap();
                assert_eq!(entries.len(), 1);
                entries[0].translation = Some(translation.into());

                let report = plugin.inject(dir.path(), &entries).unwrap();
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (1, 0),
                    "{name}, {translation:?}: {report:?}"
                );
                assert!(report.warnings.is_empty(), "{report:?}");
                let expected = [
                    prefix,
                    encode_sjis_fixture(&format!(
                        "{}\n; tail\r\n",
                        normalize_dialogue_translation(source, translation).unwrap()
                    )),
                ]
                .concat();
                assert_eq!(
                    fs::read(&path).unwrap(),
                    transform_container(&expected, kind)
                );
            }
        }
    }

    #[test]
    fn fmt4_identity_injection_is_byte_identical_for_all_containers() {
        for name in SUPPORTED_CONTAINERS {
            let dir = tempdir();
            let path = dir.path().join(name);
            let kind = ContainerKind::from_name(name).unwrap();
            let plain = [
                b";".as_slice(),
                &[0xed, 0x40],
                b"\r\n",
                &[0xed, 0x40],
                b"@\ncaption \"",
                &[0xed, 0x40],
                b"\"\r\n",
                &encode_sjis_fixture("台詞!w10!s20!d30#123aBC`ABC`@/\n`Text`\\"),
            ]
            .concat();
            let before = transform_container(&plain, kind);
            fs::write(&path, &before).unwrap();
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            assert_eq!(entries.len(), 4);
            for entry in &mut entries {
                entry.translation = Some(entry.source.clone());
            }

            let report = plugin.inject(dir.path(), &entries).unwrap();
            assert_eq!(
                (report.strings_written, report.strings_skipped),
                (0, 4),
                "{name}: {report:?}"
            );
            assert_eq!(report.skip_reasons.get("unchanged"), Some(&4));
            assert_eq!(report.files_modified, 0);
            assert!(report.files_written.is_empty());
            assert!(report.warnings.is_empty());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn test_inject_normalized_translation_is_skipped() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let original = " \t `Hello.@\n";
        write_0_txt(&dir, original);
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        entries[0].translation = Some(" \t Hello.@".into());

        let report = plugin.inject(&dir, &entries).unwrap();
        assert_eq!(report.files_modified, 0, "{report:?}");
        assert_eq!(report.strings_written, 0, "{report:?}");
        assert_eq!(report.strings_skipped, 1, "{report:?}");
        assert!(report.files_written.is_empty(), "{report:?}");
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(fs::read(dir.join("0.txt")).unwrap(), original.as_bytes());
    }

    #[test]
    fn test_inject_normalized_translation_is_skipped_in_changed_file() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(&dir, "`Hello.@\nこんにちは。@\n");
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        entries[0].translation = Some("Hello.@".into());
        entries[1].translation = Some("Hi.@".into());

        let report = plugin.inject(&dir, &entries).unwrap();
        assert_eq!(report.files_modified, 1, "{report:?}");
        assert_eq!(report.strings_written, 1, "{report:?}");
        assert_eq!(report.strings_skipped, 1, "{report:?}");
        assert_eq!(report.files_written, vec![dir.join("0.txt")]);
        assert!(report.warnings.is_empty(), "{report:?}");
        assert_eq!(fs::read(dir.join("0.txt")).unwrap(), b"`Hello.@\n`Hi.@\n");
    }

    #[test]
    fn test_inject_roundtrip_nscript_dat() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_nscript_dat(&dir, sample_script());
        roundtrip_translate(&dir, "`Hola, mundo!`");
        // Cipher still applied after inject
        let bytes = fs::read(dir.join("nscript.dat")).unwrap();
        let plain = xor_bytes(&bytes, NSCRIPT_DAT_XOR);
        let (text, _, _) = encoding_rs::SHIFT_JIS.decode(&plain);
        assert!(text.contains("Hola, mundo"));
        // Not plaintext on disk
        assert!(!String::from_utf8_lossy(&bytes).contains("Hola"));
    }

    #[test]
    fn test_extract_nscr_sec() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_nscr_sec(&dir, sample_script());
        let entries = NScripterPlugin::new().extract(&dir).unwrap();
        assert!(
            entries.iter().any(|e| e.source.contains("こんにちは")),
            "rot5-decoded extract failed: {:?}",
            entries.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(entries.iter().all(|e| e.id.starts_with("nscr_sec.dat#")));
    }

    #[test]
    fn test_inject_roundtrip_nscr_sec() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_nscr_sec(&dir, sample_script());
        roundtrip_translate(&dir, "`Hola, mundo!`");
        let bytes = fs::read(dir.join("nscr_sec.dat")).unwrap();
        let plain = xor_rot5_bytes(&bytes);
        let (text, _, _) = encoding_rs::SHIFT_JIS.decode(&plain);
        assert!(text.contains("Hola, mundo"));
        assert!(!String::from_utf8_lossy(&bytes).contains("Hola"));
    }

    #[test]
    fn test_priority_prefers_0_txt_over_nscr_sec() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(&dir, "`from zero`\r\n");
        write_nscr_sec(&dir, "`from sec`\r\n");
        let entries = NScripterPlugin::new().extract(&dir).unwrap();
        assert!(
            entries.iter().any(|e| e.source.contains("from zero")),
            "expected 0.txt win: {:?}",
            entries.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(entries.iter().all(|e| !e.source.contains("from sec")));
        assert!(entries.iter().all(|e| e.id.starts_with("0.txt#")));
    }

    #[test]
    fn test_priority_prefers_nscr_sec_over_nscript_dat() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_nscr_sec(&dir, "`from sec`\r\n");
        write_nscript_dat(&dir, "`from dat`\r\n");
        let entries = NScripterPlugin::new().extract(&dir).unwrap();
        assert!(
            entries.iter().any(|e| e.source.contains("from sec")),
            "expected nscr_sec.dat before nscript.dat: {:?}",
            entries.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(entries.iter().all(|e| !e.source.contains("from dat")));
    }

    fn roundtrip_translate(dir: &Path, new_en: &str) {
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(dir).unwrap();
        assert!(!entries.is_empty());
        for e in &mut entries {
            if e.source.contains("Hello, world") {
                e.translation = Some(new_en.to_string());
            }
        }
        let report = plugin.inject(dir, &entries).unwrap();
        assert!(report.files_modified >= 1, "{report:?}");
        let again = plugin.extract(dir).unwrap();
        assert!(
            again.iter().any(|e| e.source.contains("Hola")),
            "re-extract missing translation: {:?}",
            again.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        // Code still excluded
        assert!(again.iter().all(|e| is_player_text_line(&e.source)));
        // JP lines preserved
        assert!(again.iter().any(|e| e.source.contains("こんにちは")));
    }

    #[test]
    fn test_unsupported_only_nscript_underscore_errors_loudly() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::write(dir.join("nscript.___"), b"\0\0\0").unwrap();
        let err = NScripterPlugin::new()
            .extract(&dir)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("nscript.___") || err.contains("unsupported"),
            "expected unsupported container message, got: {err}"
        );
    }

    #[test]
    fn test_nscript_underscore_outranks_nscript_dat_errors_loudly() {
        // Engine readScript order: nscript.___ (mode 3) beats nscript.dat (mode 1).
        // Extracting nscript.dat here would translate a file the game never loads.
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::write(dir.join("nscript.___"), b"\0\0\0").unwrap();
        write_nscript_dat(&dir, "`ignored by engine\n");
        let err = NScripterPlugin::new()
            .extract(&dir)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("nscript.___"),
            "expected engine-priority unsupported error, got: {err}"
        );
        // A higher-priority supported container suppresses the error again.
        fs::write(dir.join("0.txt"), encode_sjis_fixture("`hello line\n")).unwrap();
        let entries = NScripterPlugin::new().extract(&dir).unwrap();
        assert!(!entries.is_empty());
    }

    #[test]
    fn test_nsa_only_extract_reports_loudly() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::write(dir.join("arc.nsa"), b"NSA\0fake").unwrap();
        let err = NScripterPlugin::new()
            .extract(&dir)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("nsa") || err.contains("archive"),
            "expected nsa-only message, got: {err}"
        );
    }

    #[test]
    fn test_sjis_unencodable_translation_warns_and_skips() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(&dir, sample_script());
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        let target = entries
            .iter_mut()
            .find(|e| e.source.contains("Hello, world"))
            .expect("dialogue line");
        // Emoji is not in Shift-JIS code page.
        target.translation = Some("`Hello \u{1F600}`".into());
        let original_id = target.id.clone();
        let report = plugin.inject(&dir, &entries).unwrap();
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("Shift-JIS") || w.contains("encodable")),
            "expected SJIS warning: {:?}",
            report.warnings
        );
        assert!(report.strings_skipped >= 1, "{report:?}");
        // Original line must remain
        let again = plugin.extract(&dir).unwrap();
        assert!(
            again
                .iter()
                .any(|e| e.id == original_id && e.source.contains("Hello, world")),
            "original corrupted: {:?}",
            again.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        assert!(!again.iter().any(|e| e.source.contains('\u{1F600}')));
    }

    #[test]
    fn test_00_txt_supported() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        fs::write(dir.join("00.txt"), encode_sjis_fixture("`from 00`\r\n")).unwrap();
        let plugin = NScripterPlugin::new();
        assert!(plugin.detect(&dir));
        let entries = plugin.extract(&dir).unwrap();
        assert!(entries.iter().any(|e| e.source.contains("from 00")));
        assert!(entries.iter().all(|e| e.id.starts_with("00.txt#")));
    }
    #[test]
    fn c120_rmenu_fields_all_containers_and_newlines() {
        for name in SUPPORTED_CONTAINERS {
            for newline in ["\n", "\r\n"] {
                let dir_guard = tempdir();
                let dir = dir_guard.path().to_path_buf();
                let path = dir.join(name);
                let kind = ContainerKind::from_name(name).unwrap();
                let text = format!("; untouched{newline}caption \"題名\"{newline}rmenu \"Skip\",skip,\"Hide\",windowerase,\"Restart\",reset{newline}こんにちは。@{newline}bg \"image.bmp\",0{newline}");
                fs::write(&path, fixture_container(&text, kind)).unwrap();
                let plugin = NScripterPlugin::new();
                let mut entries = plugin.extract(&dir).unwrap();
                assert_eq!(entries.len(), 5, "{name} {newline:?}");
                assert_eq!(
                    entries
                        .iter()
                        .map(|e| e.source.as_str())
                        .collect::<Vec<_>>(),
                    ["題名", "Skip", "Hide", "Restart", "こんにちは。@"]
                );
                assert_eq!(
                    entries
                        .iter()
                        .map(|e| e.id.as_str())
                        .collect::<std::collections::HashSet<_>>()
                        .len(),
                    5
                );
                for e in &mut entries {
                    e.translation = Some(format!("TL {}", e.source));
                }
                let report = plugin.inject(&dir, &entries).unwrap();
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (5, 0),
                    "{report:?}"
                );
                let expected = text
                    .replace("\"題名\"", "\"TL 題名\"")
                    .replace("\"Skip\"", "\"TL Skip\"")
                    .replace("\"Hide\"", "\"TL Hide\"")
                    .replace("\"Restart\"", "\"TL Restart\"")
                    .replace("こんにちは。@", "`TL こんにちは。@");
                assert_eq!(fs::read(&path).unwrap(), fixture_container(&expected, kind));
                let again = plugin.extract(&dir).unwrap();
                assert_eq!(again.len(), 5);
                assert_eq!(
                    again.iter().map(|e| &e.id).collect::<Vec<_>>(),
                    entries.iter().map(|e| &e.id).collect::<Vec<_>>()
                );
                assert!(again
                    .iter()
                    .all(|e| e.source.trim_start_matches('`').starts_with("TL ")));
            }
        }
    }

    fn sources(script: &str) -> Vec<String> {
        let dir = tempdir();
        write_0_txt(dir.path(), script);
        let entries = NScripterPlugin::new().extract(dir.path()).unwrap();
        entries.into_iter().map(|entry| entry.source).collect()
    }

    /// Syntax of `selectCommand` in ONScripter: a comma at the end of a line, or at the
    /// start of the next one, continues the list.
    #[test]
    fn choices_are_offered_and_written_without_their_labels() {
        let original = concat!(
            "select \"はい\",*yes,\"いいえ\", *no_2 ; note\n",
            "SelGosub \"左\",*left,\n",
            "\t\"右\",*1right\n",
            "  , \"戻る\",*back\n",
            "csel\n",
            "\"続ける\",*go,\"やめる\",*stop\n",
            "selnum %choice,\"一\",\"二\",\n",
            "\"三\",\"四\"\n",
        );
        let texts: Vec<_> = "はい いいえ 左 右 戻る 続ける やめる 一 二 三 四"
            .split(' ')
            .collect();
        let dir = tempdir();
        write_0_txt(dir.path(), original);
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(dir.path()).unwrap();
        let found: Vec<_> = entries.iter().map(|entry| entry.source.as_str()).collect();
        assert_eq!(found, texts);
        assert!(entries.iter().all(|entry| entry.tags == ["choice"]));
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.translation = Some(format!("Choice {index}"));
        }
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!(report.strings_written, texts.len(), "{report:?}");
        let mut expected = original.to_string();
        for (index, text) in texts.iter().enumerate() {
            expected = expected.replace(&format!("\"{text}\""), &format!("\"Choice {index}\""));
        }
        assert_eq!(
            fs::read(dir.path().join("0.txt")).unwrap(),
            encode_sjis_fixture(&expected)
        );

        for computed in [
            "select \"A\"+$0,*yes",
            "select $0,*yes,\"B\",*no",
            "select \"A\",$label",
            "select \"A\"",
            "selnum \"A\",\"B\"",
            "selectwindow \"A\",*yes",
        ] {
            assert!(sources(&format!("{computed}\n")).is_empty(), "{computed}");
        }
    }

    #[test]
    fn text_that_starts_with_a_sign_is_offered() {
        let text = [
            "#FF0000赤い文字@",
            "!s100ゆっくり@",
            "%12個ある@",
            "$nameさん@",
            "3年後@",
            "(漢字/かんじ)@",
            "[雪乃]おはよう@",
        ];
        assert_eq!(sources(&text.join("\n")), text);
        for code in [
            "!w500",
            "!w500 ; 待つ",
            "@",
            "[雪乃]",
            "[雪乃/VO01]@",
            "[雪乃",
            "123",
            "~ 上へ",
            "; 注釈",
            "*ラベル",
        ] {
            assert!(sources(&format!("{code}\n")).is_empty(), "{code}");
        }
    }

    #[test]
    fn a_name_tag_and_a_variable_keep_working() {
        for (source, translation, expected) in [
            // The engine reads the tag only at the start of the line.
            ("[雪乃]おはよう@", "[雪乃]Good day@", Ok("[雪乃]`Good day@")),
            (
                "[雪乃]おはよう@",
                "[Yukino]Good day@",
                Err("control_inventory_mismatch"),
            ),
            ("おはよう@", "[A] Good day@", Ok("`[A] Good day@")),
            // Text that starts with a letter needs the backtick, which shows `%12`.
            ("残り%12個@", "Only %12 left@", Err("text_before_variable")),
            ("残り%12個@", "%12 left@", Ok("%12 left@")),
            ("残り%12個@", "Some left@", Ok("`Some left@")),
            ("残り%12個@", "%12left@", Err("text_before_variable")),
            (
                "残り%12個@",
                "%12` left@",
                Err("control_inventory_mismatch"),
            ),
            ("[雪乃]%12個@", "[雪乃]%12 left@", Ok("[雪乃]%12 left@")),
            ("#FF0000赤@", "#FF0000Red one@", Ok("`#FF0000Red one@")),
            // ONScripter reads two bytes at a time after a sign, so the backtick is first.
            (
                "!s100ゆっくり@",
                "!s100Slowly now@",
                Ok("`!s100Slowly now@"),
            ),
            ("[雪乃]五", "[雪乃]", Err("not_dialogue")),
            ("【%12】個@", "[%12] left@", Err("text_before_variable")),
            // The `$5` that an earlier translation wrote is no variable.
            ("[雪乃]`It costs $5@", "[雪乃]Now $5@", Ok("[雪乃]`Now $5@")),
        ] {
            let dir = tempdir();
            write_0_txt(dir.path(), &format!("{source}\n"));
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(dir.path()).unwrap();
            entries[0].translation = Some(translation.into());
            let report = plugin.inject(dir.path(), &entries).unwrap();
            let written = match expected {
                Ok(line) => line,
                Err(reason) => {
                    assert_eq!(report.skip_reasons.get(reason), Some(&1), "{report:?}");
                    source
                }
            };
            assert_eq!(
                fs::read(dir.path().join("0.txt")).unwrap(),
                encode_sjis_fixture(&format!("{written}\n")),
                "{translation}: {report:?}"
            );
            // What was written is still a line of text, so it can be revised.
            let again = plugin.extract(dir.path()).unwrap();
            assert_eq!(again.len(), 1, "{translation}");
            assert_eq!(again[0].source, written);
        }
    }

    fn fixture_container(text: &str, kind: ContainerKind) -> Vec<u8> {
        let bytes = encode_sjis_fixture(text);
        match kind {
            ContainerKind::Plain => bytes,
            ContainerKind::Xor84 => xor_bytes(&bytes, NSCRIPT_DAT_XOR),
            ContainerKind::XorRot5 => xor_rot5_bytes(&bytes),
        }
    }

    #[test]
    fn c120_caption_japanese_and_syntax_rejections() {
        for translation in [
            "新しい題名",
            "New title",
            "comma,colon:;backslash\\",
            "bad\"quote",
            "bad\nline",
            "bad\rline",
            "bad\0nul",
            "bad😀",
        ] {
            let dir_guard = tempdir();
            let dir = dir_guard.path().to_path_buf();
            let original = " \tCaPtIoN \"Title\" ; comment\r\n";
            write_0_txt(&dir, original);
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(&dir).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].source, "Title");
            entries[0].translation = Some(translation.into());
            let report = plugin.inject(&dir, &entries).unwrap();
            if translation.starts_with("bad") {
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (0, 1),
                    "{report:?}"
                );
                assert_eq!(report.skip_reasons.values().sum::<usize>(), 1);
                assert!(!report.warnings.is_empty());
                assert_eq!(
                    fs::read(dir.join("0.txt")).unwrap(),
                    encode_sjis_fixture(original)
                );
            } else {
                assert_eq!(
                    (report.strings_written, report.strings_skipped),
                    (1, 0),
                    "{report:?}"
                );
                assert_eq!(
                    fs::read(dir.join("0.txt")).unwrap(),
                    encode_sjis_fixture(&original.replace("Title", translation))
                );
                assert_eq!(plugin.extract(&dir).unwrap()[0].source, translation);
            }
        }
    }

    #[test]
    fn c120_duplicate_labels_keep_physical_positions() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let original = "caption\t\"First\"\n\trmenu\t\"Same\" , skip , \"Same\" , reset\r\ncaption \"Last\"\n rmenu \"Other\",windowerase";
        write_0_txt(&dir, original);
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        assert_eq!(entries.len(), 5);
        assert_ne!(entries[1].id, entries[2].id);
        entries[2].translation = Some("Only second label".into());
        let report = plugin.inject(&dir, &entries).unwrap();
        assert_eq!(report.strings_written, 1, "{report:?}");
        assert_eq!(
            fs::read(dir.join("0.txt")).unwrap(),
            encode_sjis_fixture(
                &original.replace("\"Same\" , reset", "\"Only second label\" , reset")
            )
        );
    }

    #[test]
    fn c120_token_scanner_excludes_technical_and_expression_arguments() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        write_0_txt(
            &dir,
            concat!(
                "bg \"caption.bmp\",0\n; caption \"Comment\"\n*caption\n",
                "caption_extra \"Not caption\"\nmov $0,\"Not text\"\n",
                "caption \"prefix\"+$0\ncaption $0\ncaption \"unterminated\n",
                "rmenu \"Broken\",\"skip\"\nrmenu \"Partial\",skip,\"Missing dispatch\"\n",
                "rmenu \"Expression\"+alias,skip\n",
                "caption\"Literal\\\" ; backslash does not escape the quote\n",
                "rmenu \"Comma, colon: semicolon;\",skip, \"OK\",reset : bg \"path.bmp\",0\n"
            ),
        );
        let entries = NScripterPlugin::new().extract(&dir).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|e| e.source.as_str())
                .collect::<Vec<_>>(),
            ["Literal\\", "Comma, colon: semicolon;", "OK"]
        );
    }

    #[test]
    fn c120_inject_rejects_stale_or_ambiguous_fields() {
        for change in ["source", "dispatch", "command", "locator", "duplicate"] {
            let dir_guard = tempdir();
            let dir = dir_guard.path().to_path_buf();
            write_0_txt(&dir, "rmenu \"Old\",skip,\"Other\",reset\n");
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(&dir).unwrap();
            assert_eq!(entries.len(), 2);
            entries.truncate(1);
            entries[0].translation = Some("Replacement".into());
            match change {
                "source" => write_0_txt(&dir, "rmenu \"Changed\",skip,\"Other\",reset\n"),
                "dispatch" => write_0_txt(&dir, "rmenu \"Old\",windowerase,\"Other\",reset\n"),
                "command" => write_0_txt(&dir, "other \"Old\",skip,\"Other\",reset\n"),
                "locator" => entries[0].id.push_str(":invalid"),
                "duplicate" => entries.push(entries[0].clone()),
                _ => unreachable!(),
            }
            let before = fs::read(dir.join("0.txt")).unwrap();
            let report = plugin.inject(&dir, &entries).unwrap();
            assert_eq!(report.strings_written, 0, "{change}: {report:?}");
            assert_eq!(
                report.strings_skipped,
                entries.len(),
                "{change}: {report:?}"
            );
            assert_eq!(report.skip_reasons.values().sum::<usize>(), entries.len());
            assert!(!report.warnings.is_empty());
            assert_eq!(fs::read(dir.join("0.txt")).unwrap(), before);
        }
    }

    #[test]
    fn c120_preserves_unmodified_sjis_bytes_and_mixed_newlines() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        // ED40 is a valid non-canonical encoding of a CP932 character. Re-encoding
        // the whole script would change it to FA5C, even in an untouched comment.
        let original = [
            b";".as_slice(),
            &[0xed, 0x40],
            b"\r\ncaption \"Title\"\n; tail\r\n",
        ]
        .concat();
        fs::write(dir.join("0.txt"), &original).unwrap();
        let plugin = NScripterPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        assert_eq!(entries.len(), 1);
        entries[0].translation = Some("New title".into());
        assert_eq!(plugin.inject(&dir, &entries).unwrap().strings_written, 1);
        assert_eq!(
            fs::read(dir.join("0.txt")).unwrap(),
            [
                b";".as_slice(),
                &[0xed, 0x40],
                b"\r\ncaption \"New title\"\n; tail\r\n"
            ]
            .concat()
        );
    }

    #[test]
    fn c120_verified_revision_retargets_changed_length_fields() {
        for name in SUPPORTED_CONTAINERS {
            let dir_guard = tempdir();
            let dir = dir_guard.path().to_path_buf();
            let path = dir.join(name);
            let kind = ContainerKind::from_name(name).unwrap();
            let text = "caption \"題名\"\nrmenu \"同じ\",skip,\"同じ\",reset\nこんにちは。@\n";
            fs::write(&path, fixture_container(text, kind)).unwrap();
            let saved = dir.join("original.bin");
            fs::copy(&path, &saved).unwrap();
            let originals = HashMap::from([(
                path.clone(),
                locust_core::backup::RevisionOriginal::capture(&saved).unwrap(),
            )]);
            let plugin = NScripterPlugin::new();
            let mut entries = plugin.extract(&dir).unwrap();
            assert_eq!(entries.len(), 4);
            for e in &mut entries {
                e.translation = Some(format!("TL {}", e.source));
            }
            assert_eq!(plugin.inject(&dir, &entries).unwrap().strings_written, 4);
            for e in &mut entries {
                e.translation = Some(format!("R2 {}", e.translation.as_ref().unwrap()));
            }
            let mut unverified = entries.clone();
            plugin
                .prepare_revision_entries(&mut unverified, &HashMap::new())
                .unwrap();
            assert_eq!(unverified[0].source, entries[0].source);
            assert_eq!(unverified[3].source, entries[3].source);
            let mut stale = entries.clone();
            stale[0].source = "wrong source".into();
            stale[3].source = "wrong dialogue".into();
            plugin
                .prepare_revision_entries(&mut stale, &originals)
                .unwrap();
            assert_eq!(stale[0].source, "wrong source");
            assert_eq!(stale[3].source, "wrong dialogue");
            plugin
                .prepare_revision_entries(&mut entries, &originals)
                .unwrap();
            assert_eq!(entries[0].source, "TL 題名");
            assert_eq!(entries[3].source, "`TL こんにちは。@");
            let report = plugin.inject(&dir, &entries).unwrap();
            assert_eq!(
                (report.strings_written, report.strings_skipped),
                (4, 0),
                "{name}: {report:?}"
            );
            let expected = text
                .replace("\"題名\"", "\"R2 TL 題名\"")
                .replace("\"同じ\"", "\"R2 TL 同じ\"")
                .replace("こんにちは。@", "`R2 TL こんにちは。@");
            assert_eq!(fs::read(&path).unwrap(), fixture_container(&expected, kind));
            assert!(plugin
                .extract(&dir)
                .unwrap()
                .iter()
                .all(|e| e.source.trim_start_matches('`').starts_with("R2 ")));
        }
    }
}
