//! Unity text scripts and VNTextPatch files name the speaker of a line. Character
//! notes need that name, with and without the format of the project.
use std::fs;
use std::path::Path;

use locust_core::extraction::FormatPlugin;
use locust_core::models::StringEntry;
use locust_core::speakers::{group_speakers, SpeakerNotes};
use locust_formats::unity::UnityPlugin;
use locust_formats::vntextpatch::VnTextPatchPlugin;

fn said(rows: &[StringEntry], format: &str) -> Vec<(String, String)> {
    let grouped = group_speakers(rows, format, &SpeakerNotes::new());
    let mut said: Vec<_> = grouped
        .groups
        .iter()
        .flat_map(|group| {
            group.entry_ids.iter().map(|id| {
                let row = rows.iter().find(|row| &row.id == id).unwrap();
                (group.name.clone(), row.source.clone())
            })
        })
        .collect();
    assert_eq!(said.len() + grouped.unassigned_entry_ids.len(), rows.len());
    said.sort_unstable();
    said
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(name, text)| (name.to_string(), text.to_string()))
        .collect()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn unity_script_lines_belong_to_their_character() {
    let temp = tempfile::tempdir().unwrap();
    write(
        &temp.path().join("Test_Data/SCRIPTS~/pier.txt"),
        "MIRA The lighthouse is dark.\nTOBIN Then we climb.\nMIRA Did you hear that?\nbutton 1 \"Knock\"\n",
    );
    let mut rows = UnityPlugin::new().extract(temp.path()).unwrap();
    assert!(rows.iter().any(|row| row.source == "Knock"));
    let expected = pairs(&[
        ("MIRA", "Did you hear that?"),
        ("MIRA", "The lighthouse is dark."),
        ("TOBIN", "Then we climb."),
    ]);
    for format in ["unity", ""] {
        assert_eq!(said(&rows, format), expected);
    }
    // Rows saved by old versions do not say their format.
    for row in &mut rows {
        row.metadata.remove("format_id");
    }
    assert_eq!(said(&rows, ""), expected);
}

#[test]
fn vntextpatch_messages_belong_to_the_name_of_their_record() {
    let temp = tempfile::tempdir().unwrap();
    write(
        &temp.path().join("pier.json"),
        r#"[{"name":"Mira","message":"The lighthouse is dark."},{"message":"The door is locked."},{"name":"  ","message":"A long night."}]"#,
    );
    let rows = VnTextPatchPlugin::new().extract(temp.path()).unwrap();
    let expected = pairs(&[("Mira", "The lighthouse is dark.")]);
    for format in ["vntextpatch", ""] {
        assert_eq!(said(&rows, format), expected);
    }
}
