use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::database::Database;
use crate::error::{InjectionProvenanceError, LocustError, Result};
use crate::models::{
    InjectionProvenanceReason, StringEntry, StringStatus, ValidationIssue, ValidationKind,
};

pub struct Validator;

/// Filters for persisted QA issues. `resolved` in SQLite means user-ignored.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct ValidationIssueFilter {
    pub kind: Option<String>,
    pub include_ignored: bool,
    pub offset: usize,
    pub limit: usize,
}

impl Default for ValidationIssueFilter {
    fn default() -> Self {
        Self {
            kind: None,
            include_ignored: false,
            offset: 0,
            limit: 50,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StoredValidationIssue {
    pub id: i64,
    pub entry_id: String,
    /// The enum discriminant, shared by summary chips and kind filters.
    pub kind: String,
    /// Original externally tagged kind, including details for UI localization.
    #[serde(default)]
    pub kind_data: serde_json::Value,
    pub message: String,
    pub ignored: bool,
    pub source: Option<String>,
    pub translation: Option<String>,
    pub file_path: Option<String>,
    /// The row does not have this issue any more; it changed after the check.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub solved: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ValidationIssuesPage {
    pub issues: Vec<StoredValidationIssue>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ValidationKindCounts {
    pub open: usize,
    pub ignored: usize,
}

pub type ValidationSummary = BTreeMap<String, ValidationKindCounts>;

#[derive(Debug, thiserror::Error)]
pub enum ValidationIssueUpdateError {
    #[error("validation issue not found")]
    NotFound,
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
}

/// UTF-16 byte length of `text`, with no implicit BOM or terminator.
pub fn utf16_byte_len(text: &str) -> usize {
    text.encode_utf16().count() * 2
}

/// Byte length of `text` under a binary inject encoding.
/// Returns `None` if the text cannot be encoded (e.g. unmappable Shift-JIS).
pub fn encoded_byte_len(encoding: &str, text: &str) -> Option<usize> {
    match encoding {
        "utf8" => Some(text.len()),
        "utf16le" => Some(utf16_byte_len(text)),
        "sjis" | "shift_jis" | "shift-jis" => {
            let (bytes, _, had_errors) = encoding_rs::SHIFT_JIS.encode(text);
            if had_errors {
                None
            } else {
                Some(bytes.len())
            }
        }
        _ => None,
    }
}

/// Passive representability diagnosis for the exact extractor-owned YU-RIS
/// quoted literal contract. No path/role inference, byte budget or text fitting.
/// The serializer's light escaping adds/removes only encodable ASCII (LF, TAB,
/// CR, backslash, delimiters), so testing the semantic text is equivalent for
/// representability. Raw/caption/unknown representations remain unsupported.
pub fn unencodable_translation_issue(entry: &StringEntry) -> Option<ValidationIssue> {
    if entry.placeholder_profile() != crate::placeholder::PlaceholderProfile::YurisQuotedLiteral {
        return None;
    }
    let translation = entry.translation.as_deref()?;
    if encoded_byte_len("shift_jis", translation).is_some() {
        return None;
    }
    Some(ValidationIssue {
        entry_id: entry.id.clone(),
        kind: ValidationKind::UnencodableTranslation {
            encoding: "Shift-JIS".into(),
        },
        message: "translation cannot be encoded as Shift-JIS for the declared YU-RIS quoted literal; injection is refused before backup or output; the original game and saved translation remain unchanged".into(),
        source: None,
    })
}

/// The same diagnosis for the engines that leave out the texts that Shift-JIS lacks
/// (no ñ, á, ¿) and write the others: Wolf RPG, GsWin and NScripter.
fn shift_jis_skip_issue(entry: &StringEntry) -> Option<ValidationIssue> {
    let translation = entry.translation.as_deref()?;
    let is =
        |key: &str, value: &str| entry.metadata.get(key).and_then(|v| v.as_str()) == Some(value);
    let slot = is("binary_slot", "sjis");
    if !slot && !is("format_id", "gswin") && !is("format_id", "nscripter") {
        return None;
    }
    let (bytes, _, unmappable) = encoding_rs::SHIFT_JIS.encode(translation);
    // Wolf RPG also refuses what would come back as another character.
    let changed = slot && encoding_rs::SHIFT_JIS.decode(&bytes).0 != translation;
    (unmappable || changed).then(|| ValidationIssue {
        entry_id: entry.id.clone(),
        kind: ValidationKind::UnencodableTranslation {
            encoding: "Shift-JIS".into(),
        },
        message: "the game stores its text as Shift-JIS, which lacks a character of this translation; injection leaves the text out".into(),
        source: None,
    })
}

/// Effective per-entry binary capacity. A pivot records an explicit immutable
/// value; older/non-pivot rows derive it from the physical injection source.
/// Grouped Unity locale/CSV rows intentionally have no per-cell capacity
/// because injection validates and pads their rebuilt blob as one unit.
/// Whole-blob capacity lives in `textasset_group_*` metadata, never here.
pub fn binary_slot_budget(entry: &StringEntry) -> Result<Option<(String, usize)>> {
    let source = entry.injection_source_checked()?;
    let grouped = crate::textasset_group::is_grouped_entry(entry);
    let explicit_capacity = entry.injection_capacity_checked()?;
    if let Some((encoding, bytes)) = explicit_capacity {
        if bytes == 0 || encoded_byte_len(encoding, "").is_none() {
            return Err(InjectionProvenanceError::new(
                InjectionProvenanceReason::InvalidCapacity {
                    encoding: encoding.into(),
                    capacity: bytes,
                },
                format!("entry '{}' has invalid immutable binary capacity", entry.id),
            )
            .into());
        }
        if let Some(slot) = entry
            .metadata
            .get("binary_slot")
            .and_then(|v| v.as_str())
            .filter(|slot| *slot != encoding)
        {
            return Err(InjectionProvenanceError::new(
                InjectionProvenanceReason::ConflictingEncodings {
                    slot_encoding: slot.into(),
                    capacity_encoding: encoding.into(),
                },
                format!("entry '{}' has conflicting binary slot encodings", entry.id),
            )
            .into());
        }
        if grouped {
            return Ok(None);
        }
        if encoded_byte_len(encoding, source) != Some(bytes) {
            return Err(InjectionProvenanceError::new(
                InjectionProvenanceReason::CapacitySourceMismatch {
                    encoding: encoding.into(),
                    capacity: bytes,
                },
                format!(
                    "entry '{}' has binary capacity inconsistent with its physical source",
                    entry.id
                ),
            )
            .into());
        }
        let capacity = if encoding == "utf8" {
            crate::textasset_group::structural_textasset_capacity(entry).unwrap_or(bytes)
        } else {
            bytes
        };
        return Ok(Some((encoding.to_string(), capacity)));
    }
    if grouped {
        return Ok(None);
    }
    if let Some(capacity) = crate::textasset_group::structural_textasset_capacity(entry) {
        return Ok(Some(("utf8".to_owned(), capacity)));
    }
    let Some(encoding) = entry.metadata.get("binary_slot").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let bytes = encoded_byte_len(encoding, source).ok_or_else(|| {
        InjectionProvenanceError::new(
            InjectionProvenanceReason::UnencodableSource {
                encoding: encoding.into(),
            },
            format!(
                "entry '{}' binary source cannot be encoded as {encoding}",
                entry.id
            ),
        )
    })?;
    Ok(Some((encoding.to_string(), bytes)))
}

/// Issues where translation exceeds a tagged binary inject slot
/// (`metadata.binary_slot` = utf8 / utf16le / sjis). Shared by CLI inject
/// preflight and [`crate::extraction::MultiLangInjector`] so every inject seam
/// surfaces the same problem.
pub fn binary_slot_oversize_issues(entries: &[StringEntry]) -> Vec<ValidationIssue> {
    Validator::validate_all(entries)
        .into_iter()
        .filter(|i| matches!(i.kind, ValidationKind::ExceedsBinarySlot { .. }))
        .collect()
}

pub fn count_binary_slot_oversize(entries: &[StringEntry]) -> usize {
    binary_slot_oversize_issues(entries).len()
}

/// Deterministic last-resort shrink after provider length-retries still oversize.
/// Tries (in order of preference for content): already-fits, accent-fold, despace,
/// multi-word first/initials, vowel-compress, then encoding-aware truncate.
/// Returns `Some` only when the result fits `budget` and still has at least one
/// alphanumeric character.
///
/// Aimed at tight UI labels (e.g. EN→ES `Opciones` on a 7-byte utf8 slot → fold
/// accents / drop spaces / drop inner vowels / truncate) so inject skips fewer slots.
///
/// Preference: longest **non-truncated** fit first (vowel-compress beats mid-word
/// chop: `Opciones`→`Opcns` over `Opcione`; multi-word `Cargar Juego`@6 → `Cargar`);
/// only then longest truncated fit.
pub fn mechanical_fit_binary_slot(encoding: &str, budget: usize, text: &str) -> Option<String> {
    if budget == 0 || text.is_empty() {
        return None;
    }
    if encoded_byte_len(encoding, text)
        .map(|n| n <= budget)
        .unwrap_or(false)
    {
        return Some(text.to_string());
    }

    let mut soft: Vec<String> = Vec::new();
    let push_unique = |v: &mut Vec<String>, s: String| {
        if !s.is_empty() && !v.iter().any(|x| x == &s) {
            v.push(s);
        }
    };

    let trimmed = text.trim();
    push_unique(&mut soft, trimmed.to_string());
    let folded = fold_latin_accents(trimmed);
    push_unique(&mut soft, folded.clone());
    let despaced: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    push_unique(&mut soft, despaced);
    let fold_despaced: String = folded.chars().filter(|c| !c.is_whitespace()).collect();
    push_unique(&mut soft, fold_despaced);

    // Multi-word UI labels: first word, first+initials, pure initials.
    // e.g. "Cargar Juego"@6 → "Cargar"; "Nueva Partida"@7 → "Nueva P".
    for base in [trimmed, folded.as_str()] {
        for cand in multiword_soft_candidates(base) {
            push_unique(&mut soft, cand);
        }
    }

    // Inner-vowel drop on each soft base (Latin UI abbreviation style).
    let soft_bases: Vec<String> = soft.clone();
    for c in &soft_bases {
        push_unique(&mut soft, drop_inner_vowels(c));
        let d: String = drop_inner_vowels(c)
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        push_unique(&mut soft, d);
    }

    if let Some(best) = pick_longest_fit(encoding, budget, &soft) {
        return Some(best);
    }

    // Last resort: truncate soft candidates on encoding boundaries.
    let mut hard: Vec<String> = Vec::new();
    for c in &soft {
        if let Some(t) = truncate_to_encoded_budget(encoding, budget, c) {
            push_unique(&mut hard, t);
        }
    }
    pick_longest_fit(encoding, budget, &hard)
}

/// Soft shrink candidates for multi-word UI (`Cargar Juego`, `Nueva Partida`).
/// Returns first word, `First I…` (rest initials, spaced), `FirstI…` (no space),
/// and pure initials (`NP`).
fn multiword_soft_candidates(s: &str) -> Vec<String> {
    let words: Vec<&str> = s.split_whitespace().filter(|w| !w.is_empty()).collect();
    if words.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    out.push(words[0].to_string());

    let mut initials: Vec<char> = Vec::new();
    for w in &words {
        if let Some(c) = w.chars().find(|ch| ch.is_alphabetic()) {
            initials.push(c);
        }
    }
    if initials.len() >= 2 {
        out.push(initials.iter().collect::<String>());
    }

    // First word + first letter of each subsequent word (spaced and joined).
    if words.len() >= 2 {
        let mut spaced = words[0].to_string();
        let mut joined = words[0].to_string();
        for w in &words[1..] {
            if let Some(c) = w.chars().find(|ch| ch.is_alphabetic()) {
                spaced.push(' ');
                spaced.push(c);
                joined.push(c);
            }
        }
        if spaced != words[0] {
            out.push(spaced);
        }
        if joined != words[0] {
            out.push(joined);
        }
    }
    out
}

/// Prefer the longest candidate that encodes within `budget` and keeps alnum.
fn pick_longest_fit(encoding: &str, budget: usize, candidates: &[String]) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for c in candidates {
        if !c.chars().any(|ch| ch.is_alphanumeric()) {
            continue;
        }
        let Some(n) = encoded_byte_len(encoding, c) else {
            continue;
        };
        if n > budget {
            continue;
        }
        match &best {
            Some((bn, _)) if n <= *bn => {}
            _ => best = Some((n, c.clone())),
        }
    }
    best.map(|(_, s)| s)
}

/// Keep the first letter of each word; drop subsequent Latin vowels (a e i o u).
/// `Opciones` → `Opcns`, `Nueva Partida` → `Nv Prtd`.
fn drop_inner_vowels(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at_word_start = true;
    for c in s.chars() {
        if c.is_whitespace() {
            out.push(c);
            at_word_start = true;
            continue;
        }
        if !c.is_alphabetic() {
            out.push(c);
            // Digits / punctuation start a new "word" for the next letter.
            at_word_start = true;
            continue;
        }
        let is_vowel = matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u');
        if at_word_start || !is_vowel {
            out.push(c);
        }
        at_word_start = false;
    }
    out
}

/// Map common Latin accented letters to ASCII (Spanish/French/German UI).
fn fold_latin_accents(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let r = match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' | 'ā' => 'a',
            'Á' | 'À' | 'Ä' | 'Â' | 'Ã' | 'Å' | 'Ā' => 'A',
            'é' | 'è' | 'ë' | 'ê' | 'ē' => 'e',
            'É' | 'È' | 'Ë' | 'Ê' | 'Ē' => 'E',
            'í' | 'ì' | 'ï' | 'î' | 'ī' => 'i',
            'Í' | 'Ì' | 'Ï' | 'Î' | 'Ī' => 'I',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' | 'ø' | 'ō' => 'o',
            'Ó' | 'Ò' | 'Ö' | 'Ô' | 'Õ' | 'Ø' | 'Ō' => 'O',
            'ú' | 'ù' | 'ü' | 'û' | 'ū' => 'u',
            'Ú' | 'Ù' | 'Ü' | 'Û' | 'Ū' => 'U',
            'ý' | 'ÿ' => 'y',
            'Ý' => 'Y',
            'ñ' => 'n',
            'Ñ' => 'N',
            'ç' => 'c',
            'Ç' => 'C',
            'ß' => {
                out.push('s');
                out.push('s');
                continue;
            }
            other => other,
        };
        out.push(r);
    }
    out
}

/// Truncate `text` so encoded length ≤ `budget` (char-boundary for utf8;
/// UTF-16 code-unit pairs for utf16le; byte-greedy re-encode check for sjis).
fn truncate_to_encoded_budget(encoding: &str, budget: usize, text: &str) -> Option<String> {
    if budget == 0 || text.is_empty() {
        return None;
    }
    if encoded_byte_len(encoding, text)
        .map(|n| n <= budget)
        .unwrap_or(false)
    {
        return Some(text.to_string());
    }
    match encoding {
        "utf8" => {
            let mut end = budget.min(text.len());
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            if end == 0 {
                return None;
            }
            let s = text[..end].to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
        "utf16le" => {
            // budget is in bytes; each code unit is 2 bytes.
            let max_units = budget / 2;
            if max_units == 0 {
                return None;
            }
            let units: Vec<u16> = text.encode_utf16().take(max_units).collect();
            // Drop trailing unpaired high surrogate.
            let mut units = units;
            if let Some(&last) = units.last() {
                if (0xD800..=0xDBFF).contains(&last) {
                    units.pop();
                }
            }
            if units.is_empty() {
                return None;
            }
            String::from_utf16(&units).ok()
        }
        "sjis" | "shift_jis" | "shift-jis" => {
            // Walk chars; keep prefix while SJIS encoding fits.
            let mut out = String::new();
            for ch in text.chars() {
                let mut trial = out.clone();
                trial.push(ch);
                match encoded_byte_len(encoding, &trial) {
                    Some(n) if n <= budget => out = trial,
                    _ => break,
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
        _ => None,
    }
}

fn invalid_provenance_issue(entry: &StringEntry, error: &LocustError) -> ValidationIssue {
    ValidationIssue {
        entry_id: entry.id.clone(),
        kind: ValidationKind::InvalidInjectionProvenance {
            reason: match error {
                LocustError::InjectionProvenance(error) => Some(error.reason.clone()),
                _ => None,
            },
        },
        message: error.to_string(),
        source: None,
    }
}

/// The ASCII digit for a decimal digit of the scripts that translations use.
fn ascii_digit(c: char) -> char {
    // Fullwidth, Arabic, Persian and Urdu, Devanagari, Bengali, Thai.
    ['０', '٠', '۰', '०', '০', '๐']
        .into_iter()
        .find_map(|zero| char::from_digit((c as u32).checked_sub(zero as u32)?, 10))
        .unwrap_or(c)
}

/// The value of a run of digits and Japanese numerals such as `二十五` or `10万`.
fn kanji_value(run: &[char]) -> u64 {
    let (mut total, mut section, mut digits) = (0u64, 0u64, None::<u64>);
    for &c in run {
        let unit = match c {
            '十' => 10,
            '百' => 100,
            '千' => 1_000,
            '万' => 10_000,
            '億' => 100_000_000,
            digit => {
                let digit = kanji_digit(digit).unwrap_or_default();
                digits = Some(digits.unwrap_or(0).saturating_mul(10).saturating_add(digit));
                continue;
            }
        };
        if unit < 10_000 {
            let count = digits.take().unwrap_or(1);
            section = section.saturating_add(count.saturating_mul(unit));
        } else {
            section = section.saturating_add(digits.take().unwrap_or(0)).max(1);
            total = total.saturating_add(section.saturating_mul(unit));
            section = 0;
        }
    }
    total
        .saturating_add(section)
        .saturating_add(digits.unwrap_or(0))
}

fn kanji_digit(c: char) -> Option<u64> {
    let kanji = "〇一二三四五六七八九".chars().position(|digit| digit == c);
    kanji
        .map(|digit| digit as u64)
        .or_else(|| c.to_digit(10).map(u64::from))
}

/// The text without its controls and placeholders. It has no word boundaries
/// in their place, which could turn a formatted HP50 into a standalone integer.
fn visible_text(text: &str) -> String {
    let (masked, placeholders) = crate::placeholder::PlaceholderProcessor::extract(text);
    let mut visible = String::new();
    let mut tail = masked.as_str();
    for placeholder in &placeholders {
        let (before, after) = tail
            .split_once(&placeholder.token)
            .expect("extracted placeholders retain their minted order");
        visible.push_str(before);
        tail = after;
    }
    visible.push_str(tail);
    visible
}

/// A part of a Japanese source that its translation still has. Only kana tell
/// Japanese from Chinese, and a single one can be an ornament or part of a face.
fn japanese_left(source: &str, translation: &str) -> Option<String> {
    let kana = |c: char| matches!(c, 'ぁ'..='ゖ' | 'ァ'..='ヺ' | 'ｦ'..='ｯ' | 'ｱ'..='ﾝ');
    let japanese =
        |c: char| kana(c) || matches!(c, 'ー' | 'ｰ' | 'ﾞ' | 'ﾟ' | '々' | '\u{3400}'..='\u{9fff}');
    if source.trim() == translation.trim() || !visible_text(source).contains(kana) {
        return None;
    }
    // Also without tags such as `[ruby text=かな]`, which are not placeholders.
    let mut visible = String::new();
    for (i, part) in visible_text(translation).split('[').enumerate() {
        let tag = i > 0 && part.starts_with(|c: char| c.is_ascii_alphabetic());
        let text = part.split_once(']').filter(|_| tag);
        visible.push('[');
        visible.push_str(text.map_or(part, |(_, text)| text));
    }
    visible
        .split(|c| !japanese(c))
        .find(|run| run.chars().filter(|&c| kana(c)).count() > 1)
        .map(|run| run.chars().take(40).collect())
}

/// The integers of the visible text, and the ones that cannot be read for certain.
fn visible_integers(text: &str) -> (BTreeMap<String, usize>, BTreeSet<String>) {
    let chars: Vec<_> = visible_text(text).chars().map(ascii_digit).collect();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if !chars[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        spans.push((start, index));
    }

    let mut uncertain = BTreeSet::new();
    let numeral = |c: &char| kanji_digit(*c).is_some() || "十百千万億".contains(*c);
    for run in chars.split(|c| !numeral(c)) {
        if run.iter().any(|c| !c.is_ascii_digit()) {
            uncertain.insert(kanji_value(run).to_string());
        }
    }
    let mut ambiguous = vec![false; spans.len()];
    // `10.000` is also 10000 in another language.
    let mut joined = String::new();
    for (i, &(start, end)) in spans.iter().enumerate() {
        let word_char = |c: &char| c.is_alphanumeric() || *c == '_';
        ambiguous[i] = start.checked_sub(1).is_some_and(|p| word_char(&chars[p]))
            || chars.get(end).is_some_and(word_char)
            // A leading decimal point/comma (including .5) is ambiguous too.
            || start
                .checked_sub(1)
                .is_some_and(|p| matches!(chars[p], '.' | ',' | '．' | '，' | '٫' | '٬'));
        let mut thousands = false;
        if i > 0 {
            let previous_end = spans[i - 1].1;
            let gap = &chars[previous_end..start];
            let horizontal_space = |c: &char| c.is_whitespace() && !matches!(c, '\r' | '\n');
            let grouping = end - start == 3 && !gap.is_empty() && gap.iter().all(horizontal_space);
            let punctuation = |c: &char| {
                matches!(
                    c,
                    '.' | ','
                        | '．'
                        | '，'
                        | '٫'
                        | '٬'
                        | '-'
                        | '–'
                        | '—'
                        | '−'
                        | '…'
                        | '~'
                        | '～'
                        | '〜'
                        | '/'
                        | ':'
                )
            };
            let connected = gap.iter().any(punctuation)
                && gap.iter().all(|c| horizontal_space(c) || punctuation(c));
            if grouping || connected {
                ambiguous[i - 1] = true;
                ambiguous[i] = true;
                thousands = end - start == 3;
            }
        }
        if !thousands {
            joined.clear();
        }
        joined.extend(&chars[start..end]);
        if thousands {
            uncertain.insert(joined.clone());
        }
    }
    let mut counts = BTreeMap::new();
    for ((start, end), skip) in spans.into_iter().zip(ambiguous) {
        let number = chars[start..end].iter().collect();
        if skip {
            uncertain.insert(number);
        } else {
            *counts.entry(number).or_default() += 1;
        }
    }
    (counts, uncertain)
}

fn number_mismatch(source: &str, translation: &str) -> Option<(Vec<String>, Vec<String>)> {
    if source.trim().is_empty() || translation.trim().is_empty() {
        return None;
    }
    let (mut source, mut uncertain) = visible_integers(source);
    let (mut translation, target_uncertain) = visible_integers(translation);
    // A skipped token must not reappear as a spurious extra/missing value when
    // the other language separates it from letters (e.g. 好感度１４以上 / Affection 14).
    // Exclude matching uncertain digit runs on both sides without interpreting
    // their value or discarding comparisons of other, unambiguous integers.
    uncertain.extend(target_uncertain);
    source.retain(|number, _| !uncertain.contains(number));
    translation.retain(|number, _| !uncertain.contains(number));
    // Sorted multiset differences keep persisted ignored-issue JSON stable
    // across number reordering, without imposing a machine integer size limit.
    let difference = |left: &BTreeMap<String, usize>, right: &BTreeMap<String, usize>| {
        left.iter()
            .flat_map(|(number, count)| {
                std::iter::repeat_n(
                    number.clone(),
                    count.saturating_sub(*right.get(number).unwrap_or(&0)),
                )
            })
            .collect::<Vec<_>>()
    };
    let missing = difference(&source, &translation);
    let extra = difference(&translation, &source);
    (!missing.is_empty() || !extra.is_empty()).then_some((missing, extra))
}

/// Whether `entry` no longer has the `stored` kind of issue. False without a translation,
/// when only the check of the whole project can tell, or for an unknown kind.
pub(crate) fn is_solved(stored: &serde_json::Value, entry: &StringEntry) -> bool {
    if entry.translation.as_deref().unwrap_or("").trim().is_empty() {
        return false;
    }
    let kind = match serde_json::from_value::<ValidationKind>(stored.clone()) {
        Err(_)
        | Ok(
            ValidationKind::InconsistentTranslation { .. }
            | ValidationKind::InvalidInjectionProvenance { .. },
        ) => return false,
        Ok(ValidationKind::ExceedsBinarySlot { .. })
            if entry
                .metadata
                .contains_key(crate::textasset_group::GROUP_ID_KEY) =>
        {
            return false
        }
        Ok(kind) => kind,
    };
    let one_of_many = matches!(
        kind,
        ValidationKind::MissingPlaceholder { .. }
            | ValidationKind::ExtraPlaceholder { .. }
            | ValidationKind::EngineCode { .. }
    );
    let same = |issue: &ValidationIssue| {
        if one_of_many {
            serde_json::to_value(&issue.kind).is_ok_and(|kind| kind == *stored)
        } else {
            std::mem::discriminant(&issue.kind) == std::mem::discriminant(&kind)
        }
    };
    // With these, other checks did not run.
    let invalid = |issue: &ValidationIssue| {
        matches!(
            issue.kind,
            ValidationKind::InvalidInjectionProvenance { .. } | ValidationKind::StaleTranslation
        )
    };
    !Validator::validate_entry(entry)
        .iter()
        .any(|issue| same(issue) || invalid(issue))
}

/// What Ren'Py reads as code: `[...]`, `{...}`, or an opening bracket without its end.
/// A doubled or escaped opening bracket is text, and so is a `{#comment}`, which is not shown.
fn renpy_marks(text: &str) -> BTreeSet<&str> {
    let bytes = text.as_bytes();
    let mut marks = BTreeSet::new();
    let mut at = 0;
    while at < bytes.len() {
        let open = bytes[at];
        // Rows keep the escapes of the script: `\\[` is a bracket as well.
        if open == b'\\' {
            at += 2;
            continue;
        }
        if !matches!(open, b'[' | b'{') {
            at += 1;
            continue;
        }
        if bytes.get(at + 1) == Some(&open) {
            at += 2;
            continue;
        }
        let mut depth = 0;
        let end = text[at..].bytes().position(|byte| {
            match byte {
                b'[' if open == b'[' => depth += 1,
                b']' if open == b'[' => depth -= 1,
                b'}' if open == b'{' => return true,
                _ => {}
            }
            open == b'[' && depth == 0
        });
        let Some(end) = end else {
            marks.insert(&text[at..=at]);
            break;
        };
        let mark = &text[at..=at + end];
        if !mark.starts_with("{#") {
            marks.insert(mark);
        }
        at += end + 1;
    }
    marks
}

/// The C# number formats of a text, such as `{0:N0}` and `{1,5}`.
fn number_formats(text: &str) -> BTreeSet<&str> {
    let inside = |part: &str| {
        let end = part.find(['{', '}'])?;
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        let (width, format) = part[digits..end]
            .split_once(':')
            .unwrap_or((&part[digits..end], ""));
        let width = width.strip_prefix(',').map_or(width.is_empty(), |width| {
            width.trim_start_matches('-').parse::<u8>().is_ok()
        });
        // `N0`, `D2` or `#,##0.00`. A date or a plural rule can change with the language.
        let letter = format.trim_start_matches(|c: char| "cCdDeEfFgGnNpPrRxX".contains(c));
        let number = (format.len() - letter.len() <= 1
            && letter.bytes().all(|byte| byte.is_ascii_digit()))
            || format.bytes().all(|byte| b"0#.,%".contains(&byte));
        let known = digits > 0 && digits < end && width && number;
        (known && part[end..].starts_with('}')).then_some(end)
    };
    text.match_indices('{')
        .filter_map(|(at, _)| Some(&text[at..at + inside(&text[at + 1..])? + 2]))
        .collect()
}

/// Codes of the engine that the scanner of placeholders does not know, and that
/// the source does not have (true) or has alone (false).
fn changed_codes(entry: &StringEntry, translation: &str) -> Vec<(String, bool)> {
    let format = match entry.metadata.get(crate::models::FORMAT_ID_METADATA_KEY) {
        Some(id) => id.as_str(),
        // Ren'Py rows do not name their format.
        None => {
            let extension = entry.file_path.extension().and_then(|text| text.to_str());
            let scripts = ["rpy", "rpym", "rpyc", "rpymc", "rpa"];
            let renpy = extension.is_some_and(|text| {
                scripts
                    .iter()
                    .any(|script| text.eq_ignore_ascii_case(script))
            });
            renpy.then_some("renpy")
        }
    };
    let physical = entry.injection_source().unwrap_or(&entry.source);
    match format {
        Some("renpy") => {
            let mut known = renpy_marks(&entry.source);
            known.extend(renpy_marks(physical));
            // The game shows such a source as it is, without reading codes in it.
            if known.contains("[") || known.contains("{") {
                return Vec::new();
            }
            let marks = renpy_marks(translation);
            let extra = marks.difference(&known);
            extra.map(|mark| (mark.to_string(), true)).collect()
        }
        Some("unity") => {
            let (source, translated) = (number_formats(physical), number_formats(translation));
            let missing = source
                .difference(&translated)
                .map(|f| (f.to_string(), false));
            let extra = translated
                .difference(&source)
                .map(|f| (f.to_string(), true));
            missing.chain(extra).collect()
        }
        _ => Vec::new(),
    }
}

impl Validator {
    pub fn validate_entry(entry: &StringEntry) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        if let Err(message) = entry.require_current_translation() {
            issues.push(ValidationIssue {
                entry_id: entry.id.clone(),
                kind: ValidationKind::StaleTranslation,
                message,
                source: None,
            });
        }
        let translation = entry.translation.as_deref().unwrap_or("");
        let slot_budget = binary_slot_budget(entry);
        if let Err(error) = &slot_budget {
            issues.push(invalid_provenance_issue(entry, error));
        }
        if let Err(error) = crate::textasset_group::require_valid_metadata(entry) {
            issues.push(invalid_provenance_issue(entry, &error));
        }

        // Check 1 — EmptyTranslation
        if translation.trim().is_empty()
            && matches!(
                entry.status,
                StringStatus::Translated | StringStatus::Reviewed | StringStatus::Approved
            )
        {
            issues.push(ValidationIssue {
                entry_id: entry.id.clone(),
                kind: ValidationKind::EmptyTranslation,
                message: "translation is empty".to_string(),
                source: None,
            });
        }

        // Check 2 — IdenticalToSource
        if !translation.is_empty() && translation.trim() == entry.source.trim() {
            issues.push(ValidationIssue {
                entry_id: entry.id.clone(),
                kind: ValidationKind::IdenticalToSource,
                message: "translation is identical to source".to_string(),
                source: None,
            });
        }

        if let Some(text) = japanese_left(&entry.source, translation) {
            issues.push(ValidationIssue {
                entry_id: entry.id.clone(),
                message: format!("Japanese text left: {text}"),
                kind: ValidationKind::JapaneseLeft { text },
                source: None,
            });
        }

        // Advisory only; injection safety checks do not use this inventory.
        if let Some((missing, extra)) = number_mismatch(&entry.source, translation) {
            issues.push(ValidationIssue {
                entry_id: entry.id.clone(),
                message: format!(
                    "visible integers differ; missing: {}; extra: {}",
                    missing.join(", "),
                    extra.join(", ")
                ),
                kind: ValidationKind::NumberMismatch { missing, extra },
                source: None,
            });
        }

        // Check 3 — ExceedsCharLimit
        if let Some(limit) = entry.char_limit {
            let actual = translation.chars().count();
            if actual > limit {
                issues.push(ValidationIssue {
                    entry_id: entry.id.clone(),
                    kind: ValidationKind::ExceedsCharLimit { limit, actual },
                    message: format!("translation exceeds char limit: {} > {}", actual, limit),
                    source: None,
                });
            }
        }

        // Check 4 — Controls must agree with semantic AND physical sources.
        match entry.translation_control_mismatches_checked() {
            Ok(mismatches) => {
                for m in mismatches {
                    let kind = match m.kind {
                        crate::placeholder::MismatchKind::Missing
                        | crate::placeholder::MismatchKind::Unbalanced => {
                            ValidationKind::MissingPlaceholder {
                                placeholder: m.placeholder.clone(),
                            }
                        }
                        crate::placeholder::MismatchKind::Extra => {
                            ValidationKind::ExtraPlaceholder {
                                placeholder: m.placeholder.clone(),
                            }
                        }
                    };
                    let message = if m.kind == crate::placeholder::MismatchKind::Unbalanced {
                        format!("unbalanced control structure: {}", m.placeholder)
                    } else {
                        format!(
                            "placeholder mismatch against semantic or physical source: {}",
                            m.placeholder
                        )
                    };
                    issues.push(ValidationIssue {
                        entry_id: entry.id.clone(),
                        kind,
                        message,
                        source: None,
                    });
                }
            }
            Err(error) => issues.push(invalid_provenance_issue(entry, &error.into())),
        }

        if !translation.trim().is_empty() {
            for (placeholder, extra) in changed_codes(entry, translation) {
                let message = if extra {
                    format!("the game reads {placeholder} as code, and the source does not have it")
                } else {
                    format!("the translation lost {placeholder}")
                };
                let reported = |issue: &ValidationIssue| match &issue.kind {
                    ValidationKind::ExtraPlaceholder { placeholder: known }
                    | ValidationKind::MissingPlaceholder { placeholder: known } => {
                        *known == placeholder
                    }
                    _ => false,
                };
                if !issues.iter().any(reported) {
                    issues.push(ValidationIssue {
                        entry_id: entry.id.clone(),
                        kind: ValidationKind::EngineCode {
                            code: placeholder.clone(),
                            missing: !extra,
                        },
                        message,
                        source: None,
                    });
                }
            }
        }

        // Representability is independent of binary-slot capacity and never
        // changes the semantic translation or its immutable pivot provenance.
        issues.extend(unencodable_translation_issue(entry).or_else(|| shift_jis_skip_issue(entry)));

        // Check 5 — Binary inject slot (Unity UTF-8 / Unreal UTF-16LE / Wolf SJIS)
        if !translation.is_empty() {
            if let Ok(Some((enc, src_len))) = slot_budget {
                if let Some(tr_len) = encoded_byte_len(&enc, translation) {
                    if tr_len > src_len {
                        issues.push(ValidationIssue {
                            entry_id: entry.id.clone(),
                            kind: ValidationKind::ExceedsBinarySlot {
                                encoding: enc.clone(),
                                limit: src_len,
                                actual: tr_len,
                            },
                            message: format!(
                                "translation exceeds binary inject slot ({enc}): {tr_len} > {src_len} bytes"
                            ),
                            source: None,
                        });
                    }
                }
            }
        }

        issues
    }

    pub fn validate_all(entries: &[StringEntry]) -> Vec<ValidationIssue> {
        let mut issues: Vec<ValidationIssue> =
            entries.iter().flat_map(Self::validate_entry).collect();
        issues.extend(crate::textasset_group::group_validation_issues(entries));
        issues.extend(crate::consistency::translation_consistency_issues(entries));
        issues
    }

    pub async fn validate_and_save(
        entries: &[StringEntry],
        db: &Database,
    ) -> Result<ValidationReport> {
        let mut issues = Self::validate_all(entries);

        db.save_validation_issues(&issues).await?;
        let ignored = db.ignored_validation_issues(&issues)?;

        // Attach source snippets for UI (not stored in the validation table).
        let source_by_id: HashMap<&str, &str> = entries
            .iter()
            .map(|e| (e.id.as_str(), e.source.as_str()))
            .collect();
        for issue in &mut issues {
            // Encoding guidance needs no private source excerpt.
            if !matches!(issue.kind, ValidationKind::UnencodableTranslation { .. }) {
                if let Some(src) = source_by_id.get(issue.entry_id.as_str()) {
                    issue.source = Some(truncate_snippet(src, 100));
                }
            }
        }

        let mut entries_with_issues = std::collections::HashSet::new();
        let mut by_kind: HashMap<String, usize> = HashMap::new();
        for issue in &issues {
            entries_with_issues.insert(&issue.entry_id);
            let kind_name = match &issue.kind {
                ValidationKind::MissingPlaceholder { .. } => "MissingPlaceholder",
                ValidationKind::ExtraPlaceholder { .. } => "ExtraPlaceholder",
                ValidationKind::ExceedsCharLimit { .. } => "ExceedsCharLimit",
                ValidationKind::ExceedsBinarySlot { .. } => "ExceedsBinarySlot",
                ValidationKind::UnencodableTranslation { .. } => "UnencodableTranslation",
                ValidationKind::EmptyTranslation => "EmptyTranslation",
                ValidationKind::IdenticalToSource => "IdenticalToSource",
                ValidationKind::InconsistentTranslation { .. } => "InconsistentTranslation",
                ValidationKind::NumberMismatch { .. } => "NumberMismatch",
                ValidationKind::JapaneseLeft { .. } => "JapaneseLeft",
                ValidationKind::EngineCode { .. } => "EngineCode",
                ValidationKind::InvalidInjectionProvenance { .. } => "InvalidInjectionProvenance",
                ValidationKind::StaleTranslation => "StaleTranslation",
            };
            *by_kind.entry(kind_name.to_string()).or_insert(0) += 1;
        }

        Ok(ValidationReport {
            total_checked: entries.len(),
            issues_found: issues.len(),
            entries_with_issues: entries_with_issues.len(),
            by_kind,
            issues,
            ignored,
        })
    }
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

#[derive(Debug, Serialize)]
pub struct ValidationReport {
    pub total_checked: usize,
    pub issues_found: usize,
    pub entries_with_issues: usize,
    pub by_kind: HashMap<String, usize>,
    /// Per-entry issues with optional source snippets for the desktop UI.
    pub issues: Vec<ValidationIssue>,
    /// Positions in `issues` of the ones that the user ignored. The counts above
    /// include them: ignoring an issue does not make the text fit in the game.
    pub ignored: Vec<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn make_entry(id: &str, source: &str, translation: Option<&str>) -> StringEntry {
        let mut e = StringEntry::new(id, source, PathBuf::from("test.json"));
        if let Some(t) = translation {
            e.translation = Some(t.to_string());
            e.status = StringStatus::Translated;
        }
        e
    }

    #[test]
    fn brackets_that_the_engine_cannot_read_are_reported() {
        let report = |format: &str, source: &str, translation: &str| {
            let mut entry = make_entry("e1", source, Some(translation));
            let key = crate::models::FORMAT_ID_METADATA_KEY;
            entry.metadata.insert(key.into(), format.into());
            let mut codes = Vec::new();
            for issue in Validator::validate_entry(&entry) {
                match issue.kind {
                    ValidationKind::EngineCode { code, missing } => {
                        codes.push(format!("{}{code}", if missing { '-' } else { '+' }))
                    }
                    ValidationKind::ExtraPlaceholder { placeholder } => {
                        codes.push(format!("known {placeholder}"))
                    }
                    _ => {}
                }
            }
            codes
        };
        for (source, translation, expected) in [
            ("(laughs)", "[se ríe]", vec!["+[se ríe]"]),
            ("(laughs)", "{se ríe} Hola", vec!["+{se ríe}"]),
            ("Hello", "Hola [", vec!["+["]),
            ("Hello", "Hola {b", vec!["+{"]),
            ("Hello", "Hola [risas]", vec!["known [risas]"]),
            ("Hello", "[[se ríe] y {{canta}", vec![]),
            ("Hello", "Hola{#nota de voz}", vec![]),
            ("Hello", r"\[se ríe] \{canta ya}", vec![]),
            ("Hello", r"\\[se ríe]\", vec!["+[se ríe]"]),
            ("Pay [price(2)[0]]", "Paga [price(2)[0]]", vec![]),
            ("Pay [price(2)]", "Paga [precio(2)]", vec!["+[precio(2)]"]),
            ("Press [ now", "Pulsa [ ya [de una vez]", vec![]),
        ] {
            assert_eq!(
                report("renpy", source, translation),
                expected,
                "{translation}"
            );
        }
        for (source, translation, expected) in [
            ("Gold {0:N0}", "Oro", vec!["-{0:N0}"]),
            ("Gold {0:N0}", "Oro {0:N0", vec!["-{0:N0}"]),
            ("{0:N0} gold, {1,5}", "{1,5}: {0:N0} de oro", vec![]),
            ("Gold", "Oro {0:D2}", vec!["+{0:D2}"]),
            (
                "{0:#,##0.0} {1,-5:F1}",
                "Oro",
                vec!["-{0:#,##0.0}", "-{1,-5:F1}"],
            ),
            ("{0:MM/dd}", "{0:dd/MM}", vec![]),
            ("{0:plural:coin|coins}", "{0:plural:moneda|monedas}", vec![]),
            ("(laughs)", "[se ríe] {a: b}", vec![]),
        ] {
            assert_eq!(
                report("unity", source, translation),
                expected,
                "{translation}"
            );
        }
        assert!(report("rpgmaker-mv", "(laughs)", "[se ríe] {0:N0").is_empty());
        // As the extraction leaves them, without a format.
        for (file, reports) in [("game/script.rpy", 1), ("game/archive.RPA", 1), ("a.ks", 0)] {
            let mut entry = make_entry("e1", "(laughs)", Some("[se ríe]"));
            entry.file_path = file.into();
            assert_eq!(Validator::validate_entry(&entry).len(), reports, "{file}");
        }
    }

    #[test]
    fn test_validate_empty_translation() {
        let entry = make_entry("e1", "Hello", Some(""));
        let issues = Validator::validate_entry(&entry);
        assert!(issues
            .iter()
            .any(|i| matches!(i.kind, ValidationKind::EmptyTranslation)));
    }

    #[test]
    fn test_validate_identical_to_source() {
        let entry = make_entry("e1", "Hello", Some("Hello"));
        let issues = Validator::validate_entry(&entry);
        assert!(issues
            .iter()
            .any(|i| matches!(i.kind, ValidationKind::IdenticalToSource)));
    }

    #[test]
    fn test_validate_exceeds_char_limit() {
        let mut entry = make_entry("e1", "Hi", Some("This is a long translation"));
        entry.char_limit = Some(10);
        let issues = Validator::validate_entry(&entry);
        assert!(issues
            .iter()
            .any(|i| matches!(i.kind, ValidationKind::ExceedsCharLimit { .. })));
    }

    #[test]
    fn test_validate_missing_placeholder() {
        let entry = make_entry("e1", r"\c[2]Hello", Some("Hola"));
        let issues = Validator::validate_entry(&entry);
        assert!(issues
            .iter()
            .any(|i| matches!(i.kind, ValidationKind::MissingPlaceholder { .. })));
    }

    #[test]
    fn test_validate_clean_entry() {
        let entry = make_entry("e1", "Hello", Some("Hola"));
        let issues = Validator::validate_entry(&entry);
        assert!(issues.is_empty());
    }

    #[test]
    fn test_validate_exceeds_binary_slot_utf8() {
        let mut entry = make_entry("e1", "Hi", Some("Hola amigos"));
        entry.metadata.insert(
            "binary_slot".to_string(),
            serde_json::Value::String("utf8".to_string()),
        );
        let issues = Validator::validate_entry(&entry);
        assert!(
            issues
                .iter()
                .any(|i| matches!(i.kind, ValidationKind::ExceedsBinarySlot { .. })),
            "expected ExceedsBinarySlot, got {issues:?}"
        );
    }

    #[test]
    fn test_validate_binary_slot_utf16_ok_when_fits() {
        // Same char count → same UTF-16LE length for BMP.
        let mut entry = make_entry("e1", "Hero", Some("oreH"));
        entry.metadata.insert(
            "binary_slot".to_string(),
            serde_json::Value::String("utf16le".to_string()),
        );
        let issues = Validator::validate_entry(&entry);
        assert!(
            !issues
                .iter()
                .any(|i| matches!(i.kind, ValidationKind::ExceedsBinarySlot { .. })),
            "unexpected binary slot issues: {issues:?}"
        );
    }

    #[test]
    fn pivot_capacity_remains_anchored_to_physical_source() {
        let mut entry = make_entry("e1", "English", Some("Ten bytes!"));
        entry.metadata.insert(
            crate::models::INJECTION_SOURCE_METADATA_KEY.into(),
            serde_json::json!("日本語文"),
        );
        entry.metadata.insert(
            crate::models::INJECTION_CAPACITY_METADATA_KEY.into(),
            serde_json::json!({"encoding": "utf8", "bytes": 12}),
        );
        entry
            .metadata
            .insert("binary_slot".into(), serde_json::json!("utf8"));
        assert_eq!(
            binary_slot_budget(&entry).unwrap(),
            Some(("utf8".into(), 12))
        );
        assert!(!Validator::validate_entry(&entry)
            .iter()
            .any(|i| matches!(i.kind, ValidationKind::ExceedsBinarySlot { .. })));
    }

    #[test]
    fn grouped_unity_rows_have_no_phantom_cell_budget() {
        let original = "ID,NAME\n1,A\n2,B\n                    ";
        let mut entry = make_entry("cell", "A", Some("Longer localized cell"));
        entry
            .metadata
            .insert("binary_slot".into(), serde_json::json!("utf8"));
        entry.metadata.insert(
            "extraction_method".into(),
            serde_json::json!("textasset_csv_cell"),
        );
        entry
            .metadata
            .insert("csv_row".into(), serde_json::json!(1));
        entry
            .metadata
            .insert("csv_col".into(), serde_json::json!(1));
        entry
            .metadata
            .insert("csv_header".into(), serde_json::json!("NAME"));
        crate::textasset_group::attach_to_entries(
            std::slice::from_mut(&mut entry),
            crate::textasset_group::GroupKind::Csv,
            original,
            original.len(),
            "g-csv-budget",
        );
        assert_eq!(binary_slot_budget(&entry).unwrap(), None);
        assert!(!Validator::validate_entry(&entry).iter().any(|i| matches!(
            i.kind,
            ValidationKind::ExceedsBinarySlot { .. }
                | ValidationKind::InvalidInjectionProvenance { .. }
        )));
    }

    #[test]
    fn grouped_textasset_validate_all_flags_shared_oversize() {
        let original = "Menu.A: Hi\nMenu.B: Go\n";
        let mut a = make_entry("a", "Hi", Some("Hola!!!!"));
        let mut b = make_entry("b", "Go", Some("Vamos"));
        for (entry, key, index) in [(&mut a, "Menu.A", 0usize), (&mut b, "Menu.B", 1usize)] {
            entry.metadata.insert(
                "extraction_method".into(),
                serde_json::json!("textasset_loc_line"),
            );
            entry
                .metadata
                .insert("loc_key".into(), serde_json::json!(key));
            entry
                .metadata
                .insert("line_index".into(), serde_json::json!(index));
            entry
                .metadata
                .insert("binary_slot".into(), serde_json::json!("utf8"));
        }
        let mut members = vec![a, b];
        crate::textasset_group::attach_to_entries(
            &mut members,
            crate::textasset_group::GroupKind::LocLine,
            original,
            original.len(),
            "g-oversize",
        );
        let issues = Validator::validate_all(&members);
        assert!(
            issues
                .iter()
                .any(|i| matches!(i.kind, ValidationKind::ExceedsBinarySlot { .. })),
            "{issues:?}"
        );
    }

    #[test]
    fn grouped_malformed_metadata_is_provenance_error() {
        let mut entry = make_entry("cell", "A", Some("Bee"));
        entry.metadata.insert(
            "extraction_method".into(),
            serde_json::json!("textasset_loc_line"),
        );
        assert!(binary_slot_budget(&entry).unwrap().is_none());
        assert!(Validator::validate_entry(&entry)
            .iter()
            .any(|i| matches!(i.kind, ValidationKind::InvalidInjectionProvenance { .. })));
    }

    #[test]
    fn test_encoded_byte_len_utf16le_literal_lengths() {
        let cases = [
            ("", 0),
            ("A", 2),
            ("漢", 2),
            ("😀", 4),
            ("e\u{301}", 4),
            ("\0", 2),
            ("\r\n", 4),
            ("\u{feff}", 2),
            ("A漢😀e\u{301}\0\r\n\u{feff}", 20),
        ];
        for (text, expected) in cases {
            assert_eq!(
                encoded_byte_len("utf16le", text),
                Some(expected),
                "{text:?}"
            );
            assert_eq!(utf16_byte_len(text), expected, "{text:?}");
        }
    }

    #[test]
    fn text_that_a_shift_jis_game_cannot_hold_is_an_issue() {
        let issues = |format: &str, slot: Option<&str>, translation: &str| {
            let mut row = StringEntry::new("row", "はい、行きましょう。", "Data.dat".into())
                .with_format_id(format);
            if let Some(slot) = slot {
                row.metadata
                    .insert("binary_slot".into(), serde_json::json!(slot));
            }
            row.translation = Some(translation.into());
            Validator::validate_entry(&row)
                .into_iter()
                .filter(|issue| {
                    matches!(&issue.kind, ValidationKind::UnencodableTranslation { encoding }
                        if encoding == "Shift-JIS")
                })
                .count()
        };
        assert_eq!(issues("wolf-rpg", Some("sjis"), "¿Vamos?"), 1);
        assert_eq!(issues("wolf-rpg", Some("sjis"), "Vamos"), 0);
        // Shift-JIS turns the yen sign into a backslash.
        assert_eq!(issues("wolf-rpg", Some("sjis"), "100¥"), 1);
        assert_eq!(issues("gswin", None, "Buenos días"), 1);
        assert_eq!(issues("gswin", None, "はい"), 0);
        assert_eq!(issues("nscripter", None, "¿Vamos?"), 1);
        assert_eq!(issues("nscripter", None, "Vamos"), 0);
        assert_eq!(issues("unity", Some("utf8"), "¿Vamos?"), 0);
        assert_eq!(issues("renpy", None, "¿Vamos?"), 0);
    }

    #[test]
    fn test_encoded_byte_len_sjis() {
        let n = encoded_byte_len("sjis", "テスト").unwrap();
        assert_eq!(n, 6); // 3 CJK × 2 SJIS
        assert!(encoded_byte_len("utf16le", "テスト").unwrap() == 6);
        assert!(encoded_byte_len("utf8", "テスト").unwrap() == 9);
    }

    #[test]
    fn malformed_pivot_provenance_is_reported_even_without_binary_slots() {
        let mut entry = make_entry("html", "English", Some("Español"));
        entry.metadata.insert(
            crate::models::INJECTION_SOURCE_METADATA_KEY.into(),
            serde_json::json!(42),
        );
        assert!(binary_slot_budget(&entry).is_err());
        assert!(Validator::validate_entry(&entry)
            .iter()
            .any(|issue| matches!(
                issue.kind,
                ValidationKind::InvalidInjectionProvenance { .. }
            )));

        entry.metadata.insert(
            crate::models::INJECTION_SOURCE_METADATA_KEY.into(),
            serde_json::json!("日本語文"),
        );
        entry.metadata.insert(
            crate::models::INJECTION_CAPACITY_METADATA_KEY.into(),
            serde_json::json!({"encoding":"utf8", "bytes":100}),
        );
        assert!(binary_slot_budget(&entry).is_err());
    }

    #[test]
    fn test_mechanical_fit_folds_accents_for_utf8_ui_slot() {
        // "Opciones" is 8 ASCII bytes; with accent "Opciónes" style:
        // "Nueva" fits; "Canción" (8 utf8: C-a-n-c-i-ó(2)-n = 8) on budget 7 → "Cancion" (7).
        let src = "Canción"; // C a n c i ó n = 1*5 + 2 + 1 = 8
        assert_eq!(encoded_byte_len("utf8", src).unwrap(), 8);
        let fit = mechanical_fit_binary_slot("utf8", 7, src).unwrap();
        assert!(encoded_byte_len("utf8", &fit).unwrap() <= 7, "fit={fit:?}");
        assert_eq!(fit, "Cancion");
    }

    #[test]
    fn test_mechanical_fit_despaces_and_truncates() {
        // "New Game" budget 7: despace "NewGame" is 7 — fits.
        let fit = mechanical_fit_binary_slot("utf8", 7, "New Game").unwrap();
        assert_eq!(fit, "NewGame");
        // Truncate when still over.
        let fit2 = mechanical_fit_binary_slot("utf8", 4, "Options").unwrap();
        assert_eq!(fit2, "Opti");
        assert!(encoded_byte_len("utf8", &fit2).unwrap() <= 4);
    }

    #[test]
    fn test_mechanical_fit_prefers_vowel_compress_over_midword_truncate() {
        // ES UI: "Opciones" (8) on 7-byte utf8 slot.
        // Naive truncate → "Opcione"; inner-vowel drop → "Opcns" (matches real ES E2E style).
        assert_eq!(encoded_byte_len("utf8", "Opciones").unwrap(), 8);
        let fit = mechanical_fit_binary_slot("utf8", 7, "Opciones").unwrap();
        assert!(encoded_byte_len("utf8", &fit).unwrap() <= 7, "fit={fit:?}");
        assert_eq!(fit, "Opcns");
        // Accented: drop_inner_vowels keeps non-ASCII vowels (ó) so "Canción"→"Cncón"
        // (6 utf8 bytes) fits budget 6 without mid-word chop; preferred over shorter
        // fold+compress "Cncn".
        let fit2 = mechanical_fit_binary_slot("utf8", 6, "Canción").unwrap();
        assert!(
            encoded_byte_len("utf8", &fit2).unwrap() <= 6,
            "fit2={fit2:?}"
        );
        assert_eq!(fit2, "Cncón");
    }

    #[test]
    fn test_mechanical_fit_multiword_prefers_first_word_over_truncate() {
        // ES "Cargar Juego" (12) on 6-byte slot: first word "Cargar" fits cleanly.
        // Without multi-word soft candidates, despace+vowel/"CargarJuego" truncates mid-token.
        assert_eq!(encoded_byte_len("utf8", "Cargar Juego").unwrap(), 12);
        let fit = mechanical_fit_binary_slot("utf8", 6, "Cargar Juego").unwrap();
        assert_eq!(fit, "Cargar");
        assert!(encoded_byte_len("utf8", &fit).unwrap() <= 6);

        // "Nueva Partida" (13) budget 7 → "Nueva P" (7) beats bare "Nueva" (5).
        let fit2 = mechanical_fit_binary_slot("utf8", 7, "Nueva Partida").unwrap();
        assert_eq!(fit2, "Nueva P");
        assert!(encoded_byte_len("utf8", &fit2).unwrap() <= 7);

        // Tiny budget: initials only.
        let fit3 = mechanical_fit_binary_slot("utf8", 2, "Nueva Partida").unwrap();
        assert_eq!(fit3, "NP");
    }

    #[test]
    fn test_mechanical_fit_utf16le_truncate() {
        // 4 BMP chars = 8 bytes; budget 6 → 3 code units.
        let fit = mechanical_fit_binary_slot("utf16le", 6, "ABCD").unwrap();
        assert_eq!(fit, "ABC");
        assert_eq!(encoded_byte_len("utf16le", &fit).unwrap(), 6);
    }

    #[test]
    fn test_count_binary_slot_oversize() {
        let mut over = make_entry("e1", "Hi", Some("Hola amigos"));
        over.metadata.insert(
            "binary_slot".to_string(),
            serde_json::Value::String("utf8".to_string()),
        );
        let mut ok = make_entry("e2", "Hello", Some("Hola!"));
        ok.metadata.insert(
            "binary_slot".to_string(),
            serde_json::Value::String("utf8".to_string()),
        );
        assert_eq!(count_binary_slot_oversize(&[over, ok]), 1);
    }

    #[test]
    fn test_validate_all_aggregates() {
        let entries = vec![
            make_entry("e1", "Hello", Some("")),      // EmptyTranslation
            make_entry("e2", "World", Some("World")), // IdenticalToSource
            {
                let mut e = make_entry("e3", "Hi", Some("Very long translation here!"));
                e.char_limit = Some(5);
                e
            }, // ExceedsCharLimit
        ];
        let issues = Validator::validate_all(&entries);
        assert_eq!(issues.len(), 3);
    }

    #[tokio::test]
    async fn test_validation_report_counts() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let entries = vec![
            make_entry("e1", "Hello", Some("")),
            make_entry("e2", "World", Some("Mundo")),
        ];
        db.save_entries(&entries).unwrap();

        let report = Validator::validate_and_save(&entries, &db).await.unwrap();

        assert_eq!(report.total_checked, 2);
        assert_eq!(report.issues_found, 1);
        assert_eq!(report.entries_with_issues, 1);
    }
    #[test]
    fn control_repro_validation_checks_physical_source_even_when_english_lost_control() {
        let mut entry = make_entry("line", "Hello", Some("Hola"));
        entry.metadata.insert(
            crate::models::INJECTION_SOURCE_METADATA_KEY.into(),
            serde_json::json!("JA {name}"),
        );
        assert!(Validator::validate_entry(&entry)
            .iter()
            .any(|i| matches!(i.kind, ValidationKind::MissingPlaceholder { .. })));
        entry.translation = Some(String::new());
        assert!(Validator::validate_entry(&entry)
            .iter()
            .any(|i| matches!(i.kind, ValidationKind::MissingPlaceholder { .. })));
    }
}
