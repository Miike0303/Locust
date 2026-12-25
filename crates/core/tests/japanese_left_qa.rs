use std::path::PathBuf;

use locust_core::models::{StringEntry, StringStatus};
use locust_core::validation::Validator;
use serde_json::{json, Value};

fn left(source: &str, translation: &str) -> Vec<Value> {
    let mut entry = StringEntry::new("line", source, PathBuf::from("dialogue.txt"));
    entry.translation = Some(translation.into());
    entry.status = StringStatus::Translated;
    Validator::validate_entry(&entry)
        .iter()
        .map(|issue| serde_json::to_value(&issue.kind).unwrap())
        .filter(|kind| kind.get("JapaneseLeft").is_some())
        .collect()
}

#[test]
fn japanese_text_left_in_a_translation_is_noticed() {
    for (source, translation, text) in [
        ("剣を手に入れた！", "You got 剣を手に!", "剣を手に"),
        ("ポーションを使う", "Usar ポーション", "ポーション"),
        ("こんにちは。元気？", "Hola. こんにちは", "こんにちは"),
        ("ﾊﾟﾜｰを上げる", "Sube ﾊﾟﾜｰ", "ﾊﾟﾜｰ"),
        ("ゲームを始める", "Start the ゲーム", "ゲーム"),
        ("[カタカナ]です", "It is [カタカナ]", "カタカナ"),
    ] {
        assert_eq!(
            left(source, translation),
            vec![json!({ "JapaneseLeft": { "text": text } })],
            "{translation}"
        );
    }
    let long = left(&"あ".repeat(500), &format!("Ah {}", "あ".repeat(400)));
    assert_eq!(long[0]["JapaneseLeft"]["text"], "あ".repeat(40));
}

#[test]
fn other_texts_are_not_noticed() {
    for (source, translation) in [
        ("剣を手に入れた！", "You got the sword!"),
        // Chinese has the same letters, and uses one kana as an ornament.
        ("剣を手に入れた！", "获得了剣！"),
        ("花の店です", "花の店"),
        // Faces are drawn with single kana.
        ("やった！", "Yay! ヽ(´ー`)ノ (ツ) (ﾉﾟ∀ﾟ)ﾉ"),
        // The game needs its codes as they are.
        (
            "<font face=\"ゴシック\">こんにちは</font>",
            "<font face=\"ゴシック\">Hola</font>",
        ),
        ("[ruby text=かんじ]漢字だ", "[ruby text=かんじ]Kanji"),
        // Another notice says that nothing was translated.
        ("こんにちは", "こんにちは"),
        // To Japanese.
        ("Hello", "こんにちは"),
    ] {
        assert!(left(source, translation).is_empty(), "{translation}");
    }
}
