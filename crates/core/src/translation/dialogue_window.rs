//! Neighbouring script lines for instruction-capable providers.
//!
//! A visual-novel line translated alone loses its speaker, gender and tone.
//! The window is read from the project database, so lines that are already
//! translated carry their translation and a resumed run stays consistent.
//! It is request-only data: nothing here is persisted or written to a game.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::database::{Database, EntryFilter};
use crate::models::{StringEntry, StringStatus};
use crate::speakers::resolve_speaker;

/// Lines before the record. Zero disables the window.
pub const DEFAULT_PREVIOUS_LINES: usize = 3;
const NEXT_LINES: usize = 1;
/// A neighbour is reference material; a long one is cut, never the record.
const MAX_LINE_CHARS: usize = 200;
pub(super) const MARKER: &str = "RECORD-LOCAL DIALOGUE WINDOW";

const DIALOGUE_TAG: &str = "dialogue";
const SPEAKER_TAG: &str = "speaker";

fn has_tag(entry: &StringEntry, tag: &str) -> bool {
    entry.tags.iter().any(|t| t == tag)
}

/// Ids embed script positions as decimal numbers (`a.ks#kag:10`), which the
/// database sorts as text. Compare digit runs by value instead.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let (run_a, rest_a) = split_digits(a);
                let (run_b, rest_b) = split_digits(b);
                let (value_a, value_b) = (trim_zeros(run_a), trim_zeros(run_b));
                let order = value_a
                    .len()
                    .cmp(&value_b.len())
                    .then_with(|| value_a.cmp(value_b))
                    .then_with(|| run_a.len().cmp(&run_b.len()));
                if order != Ordering::Equal {
                    return order;
                }
                (a, b) = (rest_a, rest_b);
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(y);
                }
                (a, b) = (&a[1..], &b[1..]);
            }
        }
    }
}

fn split_digits(bytes: &[u8]) -> (&[u8], &[u8]) {
    let end = bytes
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(bytes.len());
    bytes.split_at(end)
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let start = digits
        .iter()
        .position(|b| *b != b'0')
        .unwrap_or(digits.len());
    &digits[start..]
}

/// A speaker attribute shares its script line with the dialogue it names
/// (`a.ks#kag:5:attr:0:text` and `a.ks#kag:5`); it is read first.
fn script_order(a: &StringEntry, b: &StringEntry) -> Ordering {
    fn key(entry: &StringEntry) -> (&str, bool) {
        if has_tag(entry, SPEAKER_TAG) {
            if let Some(index) = entry.id.find(":attr:") {
                return (&entry.id[..index], false);
            }
        }
        (&entry.id, true)
    }
    let (line_a, dialogue_a) = key(a);
    let (line_b, dialogue_b) = key(b);
    natural_cmp(line_a, line_b)
        .then_with(|| dialogue_a.cmp(&dialogue_b))
        .then_with(|| natural_cmp(&a.id, &b.id))
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_LINE_CHARS) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_owned(),
    }
}

fn describe(row: &StringEntry, with_translation: bool) -> serde_json::Value {
    if has_tag(row, SPEAKER_TAG) {
        return serde_json::json!({ "speaker": clip(&row.source) });
    }
    let translation = row
        .translation
        .as_deref()
        .filter(|text| {
            with_translation
                && !text.trim().is_empty()
                && !matches!(row.status, StringStatus::Pending | StringStatus::Error)
        })
        .map(clip);
    match translation {
        Some(translation) => {
            serde_json::json!({ "source": clip(&row.source), "translation": translation })
        }
        None => serde_json::json!({ "source": clip(&row.source) }),
    }
}

/// One hint per dialogue record that has a speaker or a neighbour. Rows whose
/// plugin does not tag dialogue get nothing: an id order that is not a script
/// order would be noise, not context.
pub(super) fn build(
    db: &Database,
    records: &[StringEntry],
    previous_lines: usize,
) -> HashMap<String, String> {
    let mut hints = HashMap::new();
    if previous_lines == 0 {
        return hints;
    }
    for (file, records) in dialogue_by_file(records) {
        let filter = EntryFilter {
            file_path: Some(file),
            ..Default::default()
        };
        // Context is an improvement, never a precondition of the run.
        let Ok(mut rows) = db.get_entries(&filter) else {
            continue;
        };
        rows.retain(|row| has_tag(row, DIALOGUE_TAG) || has_tag(row, SPEAKER_TAG));
        rows.sort_by(script_order);
        let positions: HashMap<_, _> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| (row.id.as_str(), index))
            .collect();
        for record in records {
            let Some(&position) = positions.get(record.id.as_str()) else {
                continue;
            };
            let before = &rows[position.saturating_sub(previous_lines)..position];
            let after: Vec<_> = rows[position + 1..]
                .iter()
                .filter(|row| has_tag(row, DIALOGUE_TAG))
                .take(NEXT_LINES)
                .collect();
            let speaker = before
                .last()
                .filter(|row| has_tag(row, SPEAKER_TAG))
                .map(|row| clip(&row.source))
                .or_else(|| resolve_speaker(record, "").map(|speaker| speaker.name));
            if speaker.is_none() && before.is_empty() && after.is_empty() {
                continue;
            }
            let mut window = serde_json::Map::new();
            if let Some(speaker) = speaker {
                window.insert("speaker".into(), speaker.into());
            }
            if !before.is_empty() {
                let lines: Vec<_> = before.iter().map(|row| describe(row, true)).collect();
                window.insert("before".into(), lines.into());
            }
            if !after.is_empty() {
                let lines: Vec<_> = after.iter().map(|row| describe(row, false)).collect();
                window.insert("after".into(), lines.into());
            }
            hints.insert(
                record.id.clone(),
                format!(
                    "{MARKER} (reference only: never translate, copy or return these lines; use them for speaker, gender, tone and continuity): {}",
                    serde_json::Value::Object(window)
                ),
            );
        }
    }
    hints
}

fn dialogue_by_file(records: &[StringEntry]) -> HashMap<String, Vec<&StringEntry>> {
    let mut files: HashMap<_, Vec<_>> = HashMap::new();
    for entry in records {
        if has_tag(entry, DIALOGUE_TAG) {
            let file = entry.file_path.to_string_lossy().into_owned();
            files.entry(file).or_default().push(entry);
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_grouped_by_file_in_their_order() {
        let row = |id: &str, file: &str, tag: &str| {
            let mut entry = StringEntry::new(id, "text", file.into());
            entry.tags.push(tag.to_string());
            entry
        };
        let records = [
            row("a1", "a.ks", DIALOGUE_TAG),
            row("b1", "b.ks", DIALOGUE_TAG),
            row("a2", "a.ks", DIALOGUE_TAG),
            row("menu", "c.ks", "choice"),
        ];
        let files = dialogue_by_file(&records);
        let ids = |file: &str| -> Vec<&str> { files[file].iter().map(|e| e.id.as_str()).collect() };
        assert_eq!(files.len(), 2);
        assert_eq!((ids("a.ks"), ids("b.ks")), (vec!["a1", "a2"], vec!["b1"]));
    }

    #[test]
    fn digit_runs_compare_by_value() {
        let mut ids = vec!["a.ks#kag:10", "a.ks#kag:2", "a.ks#kag:2:x", "a.ks#kag:02"];
        ids.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            ids,
            ["a.ks#kag:2", "a.ks#kag:2:x", "a.ks#kag:02", "a.ks#kag:10"]
        );
    }

    #[test]
    fn a_lone_line_still_names_its_extracted_speaker() {
        let db = Database::open_in_memory().unwrap();
        let mut row = StringEntry::new("scene.ks#4", "Hello.", "scene.ks".into());
        row.tags = vec![DIALOGUE_TAG.into()];
        row.metadata
            .insert("speaker".into(), serde_json::json!("akane"));
        db.save_entries(std::slice::from_ref(&row)).unwrap();
        let hints = build(&db, std::slice::from_ref(&row), DEFAULT_PREVIOUS_LINES);
        assert!(
            hints["scene.ks#4"].ends_with(r#"{"speaker":"akane"}"#),
            "{hints:?}"
        );
        assert!(build(&db, &[row], 0).is_empty());
    }

    #[test]
    fn long_neighbours_are_cut_on_a_character_boundary() {
        let clipped = clip(&"あ".repeat(MAX_LINE_CHARS + 5));
        assert_eq!(clipped.chars().count(), MAX_LINE_CHARS + 1);
        assert!(clipped.ends_with('…'));
    }
}
