//! Neighbouring script lines for instruction-capable providers.
//!
//! A visual-novel line translated alone loses its speaker, gender and tone.
//! The window is read from the project database, so lines that are already
//! translated carry their translation and a resumed run stays consistent.
//! It is request-only data: nothing here is persisted or written to a game.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::database::{Database, EntryFilter};
use crate::models::{StringEntry, StringStatus, FORMAT_ID_METADATA_KEY};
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
pub(crate) fn natural_cmp(a: &str, b: &str) -> Ordering {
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

/// Rows of one file that are not one conversation: the event pages of an RPG Maker
/// map (its databases have none at all), the scripts of an archive, and the passages
/// of a SugarCube story, which are numbered as they were made and not as they are read.
fn scene(row: &StringEntry) -> &str {
    let format = row.metadata.get(FORMAT_ID_METADATA_KEY);
    match row.id.find("#cmd_") {
        Some(end) => &row.id[..end],
        None if format
            .and_then(|format| format.as_str())
            .is_some_and(|format| format.starts_with("rpgmaker-")) =>
        {
            &row.id
        }
        // A compiled Ren'Py script comes after the name of its archive.
        None if row.file_path.extension().is_some_and(|ext| ext == "rpa") => {
            row.id.rsplit_once('#').map_or("", |(script, _)| script)
        }
        None => row.id.split_once('#').map_or("", |(script, _)| script),
    }
}

/// Original name to translated name, from the name rows of a pivot project. One
/// name row can serve many lines, and a script can store all its names together.
fn pivot_names(rows: &[StringEntry]) -> HashMap<&str, &str> {
    let mut names = HashMap::new();
    for row in rows.iter().filter(|row| has_tag(row, SPEAKER_TAG)) {
        match row.injection_source() {
            Ok(original) if original != row.source => {
                names
                    .entry(original.trim())
                    .or_insert_with(|| row.source.trim());
            }
            _ => {}
        }
    }
    names
}

/// Who says the line: the name that its row carries, or the name row before it.
/// The rows of a pivot project carry the original name.
fn speaker_of(rows: &[StringEntry], names: &HashMap<&str, &str>, index: usize) -> Option<String> {
    if let Some(speaker) = resolve_speaker(&rows[index], "") {
        let name = speaker.name.as_str();
        return Some(clip(names.get(name).copied().unwrap_or(name)));
    }
    index
        .checked_sub(1)
        .map(|previous| &rows[previous])
        .filter(|previous| has_tag(previous, SPEAKER_TAG) && scene(previous) == scene(&rows[index]))
        .map(|name| clip(&name.source))
}

fn describe(
    row: &StringEntry,
    speaker: Option<String>,
    with_translation: bool,
) -> serde_json::Value {
    let mut line = describe_text(row, with_translation);
    if let Some(speaker) = speaker {
        line["speaker"] = speaker.into();
    }
    line
}

fn describe_text(row: &StringEntry, with_translation: bool) -> serde_json::Value {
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
        let names = pivot_names(&rows);
        let positions: HashMap<_, _> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| (row.id.as_str(), index))
            .collect();
        for record in records {
            let Some(&position) = positions.get(record.id.as_str()) else {
                continue;
            };
            let same_scene = |index: &usize| scene(&rows[*index]) == scene(record);
            let is_name = |index: usize| has_tag(&rows[index], SPEAKER_TAG);
            // Names are listed with their lines and do not count. A script can also
            // store all its names in one place.
            let mut first = position;
            let mut lines = 0;
            while let Some(index) = first.checked_sub(1).filter(same_scene) {
                if position - first > 2 * previous_lines {
                    break;
                }
                if !is_name(index) {
                    if lines == previous_lines {
                        break;
                    }
                    lines += 1;
                }
                first = index;
            }
            let before = first..position;
            let after: Vec<_> = (position + 1..rows.len())
                .take_while(same_scene)
                .filter(|index| !is_name(*index))
                .take(NEXT_LINES)
                .collect();
            let speaker = speaker_of(&rows, &names, position);
            if speaker.is_none() && before.is_empty() && after.is_empty() {
                continue;
            }
            let mut window = serde_json::Map::new();
            if let Some(speaker) = speaker {
                window.insert("speaker".into(), speaker.into());
            }
            if !before.is_empty() {
                let lines: Vec<_> = before
                    .map(|index| {
                        let listed = index > first && is_name(index - 1) || is_name(index);
                        let speaker = speaker_of(&rows, &names, index).filter(|_| !listed);
                        describe(&rows[index], speaker, true)
                    })
                    .collect();
                window.insert("before".into(), lines.into());
            }
            if !after.is_empty() {
                let lines: Vec<_> = after
                    .iter()
                    .map(|&index| describe(&rows[index], speaker_of(&rows, &names, index), false))
                    .collect();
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

    /// The window of one row, as the provider gets it.
    fn window(rows: &[StringEntry], id: &str) -> serde_json::Value {
        let db = Database::open_in_memory().unwrap();
        db.save_entries(rows).unwrap();
        let hints = build(&db, rows, DEFAULT_PREVIOUS_LINES);
        hints.get(id).map_or(serde_json::Value::Null, |hint| {
            serde_json::from_str(hint.split_once("continuity): ").unwrap().1).unwrap()
        })
    }

    fn row(id: &str, source: &str, tag: &str) -> StringEntry {
        let file = id.split('#').next().unwrap();
        let mut row = StringEntry::new(id, source, file.into());
        row.tags = vec![tag.into()];
        row
    }

    #[test]
    fn name_rows_do_not_use_up_the_previous_lines() {
        let mut rows = Vec::new();
        for (line, (name, text)) in [
            ("Ken", "Zero"),
            ("Akane", "One"),
            ("Ken", "Two"),
            ("Akane", "Three"),
            ("Ken", "Four"),
            ("Akane", "Five"),
        ]
        .iter()
        .enumerate()
        {
            rows.push(row(
                &format!("a.ks#kag:{line}:attr:0:text"),
                name,
                SPEAKER_TAG,
            ));
            rows.push(row(&format!("a.ks#kag:{line}"), text, DIALOGUE_TAG));
        }
        assert_eq!(
            window(&rows, "a.ks#kag:4"),
            serde_json::json!({
                "speaker": "Ken",
                "before": [
                    {"speaker": "Akane"}, {"source": "One"},
                    {"speaker": "Ken"}, {"source": "Two"},
                    {"speaker": "Akane"}, {"source": "Three"},
                    {"speaker": "Ken"},
                ],
                "after": [{"speaker": "Akane", "source": "Five"}],
            })
        );
    }

    #[test]
    fn neighbours_name_the_speaker_of_their_own_row() {
        let mut rows = ["One", "Two", "Three"].map(|text| {
            let line = text.len(); // 3, 3, 5
            row(&format!("a.scn#0:{line}:{text}"), text, DIALOGUE_TAG)
        });
        for (row, name) in rows.iter_mut().zip(["Runa", "", "Keigo"]) {
            if !name.is_empty() {
                row.metadata.insert("speaker".into(), name.into());
            }
        }
        assert_eq!(
            window(&rows, &rows[1].id),
            serde_json::json!({
                "before": [{"speaker": "Runa", "source": "One"}],
                "after": [{"speaker": "Keigo", "source": "Three"}],
            })
        );
    }

    #[test]
    fn a_pivot_names_the_speaker_in_its_own_language() {
        let mut rows = [
            ("a.ks#1:name", "Akane", "茜", SPEAKER_TAG),
            ("a.ks#1:text", "Good evening.", "今晩は。", DIALOGUE_TAG),
            ("a.ks#2:text", "It is late.", "遅いね。", DIALOGUE_TAG),
            ("a.ks#3:name", "Ken", "健", SPEAKER_TAG),
            ("a.ks#4:text", "Is it?", "そう？", DIALOGUE_TAG),
        ]
        .map(|(id, source, original, tag)| {
            let mut row = row(id, source, tag);
            row.metadata.insert(
                crate::models::INJECTION_SOURCE_METADATA_KEY.into(),
                original.into(),
            );
            row
        });
        // One name row serves two lines. The last name was never translated.
        for (line, name) in [(1, "茜"), (2, "茜"), (4, "幸")] {
            rows[line].metadata.insert("speaker".into(), name.into());
        }
        assert_eq!(
            window(&rows, "a.ks#1:text"),
            serde_json::json!({
                "speaker": "Akane",
                "before": [{"speaker": "Akane"}],
                "after": [{"speaker": "Akane", "source": "It is late."}],
            })
        );
        assert_eq!(window(&rows, "a.ks#2:text")["speaker"], "Akane");
        assert_eq!(window(&rows, "a.ks#4:text")["speaker"], "幸");
    }

    #[test]
    fn a_window_stays_in_its_sugarcube_passage() {
        let rows = [
            ("passage_11#Cellar#0", "Rats"),
            ("passage_12#Tower#0", "Wind"),
            ("passage_12#Tower#1#f0", "Stairs"),
            ("passage_13#Pier#0", "Boats"),
        ]
        .map(|(id, text)| {
            let mut row = row(id, text, DIALOGUE_TAG);
            row.file_path = "story.html".into(); // One file holds every passage.
            row
        });
        assert_eq!(
            window(&rows, &rows[1].id),
            serde_json::json!({ "after": [{"source": "Stairs"}] })
        );
        assert_eq!(
            window(&rows, &rows[2].id),
            serde_json::json!({ "before": [{"source": "Wind"}] })
        );
        assert_eq!(window(&rows, &rows[0].id), serde_json::Value::Null);
    }

    #[test]
    fn a_window_stays_in_its_script_of_an_archive() {
        for (archive, ids) in [
            ("scripts.rpa", ["a.rpy#8", "a.rpy#9", "b.rpy#2"]),
            (
                "scripts.rpa",
                [
                    "scripts.rpa#a.rpyc#s1",
                    "scripts.rpa#a.rpyc#s2",
                    "scripts.rpa#b.rpyc#s0",
                ],
            ),
            ("data.xp3", ["a.ks#kag:8", "a.ks#kag:9", "b.ks#kag:2"]),
        ] {
            let rows = ids.map(|id| {
                let mut row = row(id, id, DIALOGUE_TAG);
                row.file_path = archive.into();
                row
            });
            assert_eq!(
                window(&rows, ids[1]),
                serde_json::json!({ "before": [{"source": ids[0]}] })
            );
            assert_eq!(window(&rows, ids[2]), serde_json::Value::Null);
        }
    }

    #[test]
    fn a_window_stays_in_its_rpg_maker_event_page() {
        let mut rows = vec![
            row(
                "Map001.json#0#event_1#page_0#cmd_1#msg",
                "Girl",
                DIALOGUE_TAG,
            ),
            row(
                "Map001.json#0#event_2#page_0#cmd_0#msg",
                "Guard",
                DIALOGUE_TAG,
            ),
            row(
                "Map001.json#0#event_2#page_0#cmd_4#msg",
                "Halt",
                DIALOGUE_TAG,
            ),
            row(
                "Map001.json#0#event_2#page_1#cmd_0#msg",
                "Pass",
                DIALOGUE_TAG,
            ),
            row("Skills.json#1#message1", "attacks", DIALOGUE_TAG),
            row("Skills.json#2#message1", "guards", DIALOGUE_TAG),
        ];
        for row in &mut rows {
            *row = row.clone().with_format_id("rpgmaker-mv");
        }
        assert_eq!(
            window(&rows, &rows[1].id),
            serde_json::json!({ "after": [{"source": "Halt"}] })
        );
        assert_eq!(
            window(&rows, &rows[2].id),
            serde_json::json!({ "before": [{"source": "Guard"}] })
        );
        for alone in [0, 3, 4, 5] {
            assert!(window(&rows, &rows[alone].id).is_null(), "{alone}");
        }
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
