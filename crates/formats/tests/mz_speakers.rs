//! The name box of an RPG Maker MZ message says who speaks. Character notes need
//! that name on the rows of the message, so the extractor and the resolver must agree.
use std::fs;

use locust_core::extraction::FormatPlugin;
use locust_core::speakers::{group_speakers, resolve_speaker, SpeakerNotes};
use locust_formats::rpgmaker_mv::RpgMakerMvPlugin;
use serde_json::json;

#[test]
fn messages_belong_to_the_name_in_their_box() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let list = json!([
        {"code":101,"indent":0,"parameters":["",0,0,2,"Mira"]},
        {"code":401,"indent":0,"parameters":["The lighthouse is dark."]},
        {"code":401,"indent":0,"parameters":["Three nights now."]},
        {"code":101,"indent":0,"parameters":["",0,0,2,"Tobin"]},
        {"code":401,"indent":0,"parameters":["Then we climb."]},
        {"code":101,"indent":0,"parameters":["",0,0,2,""]},
        {"code":401,"indent":0,"parameters":["The door is locked."]},
        {"code":102,"indent":0,"parameters":[["Knock","Leave"],0,0,2,0]},
        {"code":105,"indent":0,"parameters":[2,false]},
        {"code":405,"indent":0,"parameters":["Many years ago"]},
        {"code":101,"indent":0,"parameters":["",0,0,2,"Mira"]},
        {"code":401,"indent":0,"parameters":["Did you hear that?"]},
        {"code":0,"indent":0,"parameters":[]}
    ]);
    fs::write(
        data.join("Map001.json"),
        json!({"displayName":"Pier","events":[null,{"pages":[{"list":list}]}]}).to_string(),
    )
    .unwrap();
    fs::write(
        data.join("System.json"),
        json!({"gameTitle":"Pier","terms":{"messages":{"victory":"%1 won!"}}}).to_string(),
    )
    .unwrap();

    let rows = RpgMakerMvPlugin::new().extract(temp.path()).unwrap();
    // Translation runs do not know the format of the project; the rows say it.
    for format in ["rpgmaker-mv", ""] {
        let grouped = group_speakers(&rows, format, &SpeakerNotes::new());
        let mut said: Vec<_> = grouped
            .groups
            .iter()
            .map(|group| {
                let mut lines: Vec<_> = rows
                    .iter()
                    .filter(|row| group.entry_ids.contains(&row.id))
                    .map(|row| row.source.as_str())
                    .collect();
                lines.sort_unstable();
                (group.name.as_str(), lines)
            })
            .collect();
        said.sort_unstable();
        assert_eq!(
            said,
            [
                (
                    "Mira",
                    vec![
                        "Did you hear that?",
                        "The lighthouse is dark.\nThree nights now."
                    ]
                ),
                ("Tobin", vec!["Then we climb."]),
            ]
        );
        assert_eq!(
            grouped.unassigned_entry_ids.len(),
            rows.len() - 3,
            "names, choices, scrolling text, narration and system texts stay out"
        );
    }
    // A row of another format does not become dialogue by the look of its fields.
    let mut row = rows
        .iter()
        .find(|row| row.source == "Then we climb.")
        .unwrap()
        .clone();
    row.metadata.insert("format_id".into(), json!("html"));
    assert_eq!(resolve_speaker(&row, "rpgmaker-mv"), None);
}
