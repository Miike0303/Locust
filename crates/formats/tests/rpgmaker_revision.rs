use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use locust_core::backup::{BackupManager, RevisionOriginal};
use locust_core::database::{Database, EntryFilter};
use locust_core::error::Result;
use locust_core::extraction::{
    inject_direct, DirectInjectReport, FormatPlugin, FormatRegistry, MultiLangInjector,
};
use locust_core::models::{OutputMode, StringEntry};
use locust_formats::rpgmaker_lang::register_language_with_db;
use locust_formats::rpgmaker_mv::RpgMakerMvPlugin;
use serde_json::json;

struct Fixture {
    _temp: tempfile::TempDir,
    game: PathBuf,
    files: Vec<(PathBuf, Vec<u8>)>,
    db: Database,
    store: BackupManager,
    registry: FormatRegistry,
    rows: Vec<StringEntry>,
}

impl Fixture {
    fn new(www: bool, encoded: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let game = temp.path().join("game");
        let data = game.join(if www { "www/data" } else { "data" });
        fs::create_dir_all(&data).unwrap();
        // Growing the first message moves every subsequent command's locator.
        let list = json!([
            {"code":101,"indent":0,"parameters":["",0,0,2,"Alice"]},
            {"code":401,"indent":0,"parameters":["First small line"]},
            {"code":401,"indent":0,"parameters":["Second line"]},
            {"code":101,"indent":0,"parameters":["",0,0,2]},
            {"code":401,"indent":0,"parameters":["Later message"]},
            {"code":102,"indent":0,"parameters":[["Yes","No"],0,0,2,0]},
            {"code":356,"indent":0,"parameters":["D_TEXT Floating words 24"]},
            {"code":357,"indent":0,"parameters":["DTextPicture","dText","",{"text":"Plugin words"}]},
            {"code":0,"indent":0,"parameters":[]}
        ]);
        let fixtures = [
            (
                "Actors",
                json!([null,{"id":1,"name":"Hero","profile":"Small profile\nSecond line","classId":1}]),
            ),
            (
                "System",
                json!({"gameTitle":"Revision game","terms":{"commands":["Fight"]},"elements":["","Fire"]}),
            ),
            (
                "Map001",
                json!({"displayName":"Garden","events":[null,{"pages":[{"list":list}]}]}),
            ),
            ("CommonEvents", json!([null,{"list":list}])),
            (
                "Troops",
                json!([null,{"name":"Enemies","pages":[{"list":list}]}]),
            ),
            (
                "lang_g_en",
                json!({"hello":"Pack greeting","wrapped":"Short pack line\nSecond line"}),
            ),
        ];
        let files = fixtures
            .into_iter()
            .enumerate()
            .map(|(i, (stem, value))| {
                let text = value.to_string();
                let payload = if encoded {
                    lz_str::compress_to_base64(&text)
                } else {
                    text
                };
                // Exercise both BOM and BOM-free files, including compressed packs.
                let mut bytes = if i % 2 == 0 {
                    vec![0xef, 0xbb, 0xbf]
                } else {
                    Vec::new()
                };
                bytes.extend(payload.as_bytes());
                let path = data.join(format!("{stem}.{}", if encoded { "jsono" } else { "json" }));
                fs::write(&path, &bytes).unwrap();
                (path, bytes)
            })
            .collect();
        let plugin = RpgMakerMvPlugin::new();
        let rows = plugin.extract(&game).unwrap();
        assert_eq!(rows.len(), 30, "fixture extraction changed: {rows:?}");
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(plugin));
        Self {
            game,
            files,
            rows,
            registry,
            db: Database::open_in_memory().unwrap(),
            store: BackupManager::new(temp.path().join("backups")),
            _temp: temp,
        }
    }

    fn translate(&mut self, pass: usize) {
        for row in &mut self.rows {
            row.translation = Some(format!(
                "Pass {pass} {} translation of {}",
                "many extra words ".repeat(pass + 3),
                row.source.replace('\n', " ")
            ));
        }
        self.db.save_entries(&self.rows).unwrap();
    }

    fn inject(&self) -> Result<DirectInjectReport> {
        inject_direct(
            &self.registry,
            &self.db,
            &self.store,
            &self.game,
            "rpgmaker-mv",
            &["es".into()],
        )
    }

    fn bytes(&self) -> Vec<Vec<u8>> {
        self.files
            .iter()
            .map(|(path, _)| fs::read(path).unwrap())
            .collect()
    }
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn repeated_direct(www: bool, encoded: bool) {
    let mut f = Fixture::new(www, encoded);
    f.translate(1);
    let first = f.inject().unwrap();
    assert_eq!(first.strings_written, f.rows.len(), "pass 1: {first:?}");
    f.translate(2);
    let second = f.inject().unwrap();
    assert_eq!(second.strings_written, f.rows.len(), "pass 2: {second:?}");
    assert!(second.reports["es"].skip_reasons.is_empty());
    let extracted = RpgMakerMvPlugin::new().extract(&f.game).unwrap();
    assert_eq!(extracted.len(), f.rows.len());
    for row in &f.rows {
        // Wrapping intentionally inserts newlines; command IDs can move.
        let text = extracted
            .iter()
            .find(|new| {
                new.file_path == row.file_path
                    && words(&new.source) == words(row.translation.as_deref().unwrap())
            })
            .unwrap_or_else(|| panic!("pass 2 missing {}", row.id));
        if row.source.contains('\n') {
            let width = row.source.lines().map(str::len).max().unwrap();
            // Event messages and descriptions have a 40-column minimum.
            let wide = row.id.ends_with("#msg") || row.tags.iter().any(|tag| tag == "description");
            let width = if wide { width.max(40) } else { width };
            assert!(text.source.contains('\n'));
            assert!(text.source.lines().all(|line| line.len() <= width));
        }
    }
    assert!(
        extracted
            .iter()
            .any(|new| f.rows.iter().any(|old| new.file_path == old.file_path
                && new.id != old.id
                && words(&new.source) == words(old.translation.as_deref().unwrap()))),
        "fixture must move later command locators"
    );
    let pass2 = f.bytes();
    let modified: Vec<_> = f
        .files
        .iter()
        .map(|(p, _)| fs::metadata(p).unwrap().modified().unwrap())
        .collect();
    let third = f.inject().unwrap();
    assert_eq!(third.files_modified, 0, "third pass: {third:?}");
    assert!(third.files_written.is_empty());
    assert_eq!(f.bytes(), pass2);
    for ((path, _), before) in f.files.iter().zip(modified) {
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), before);
    }
    for (path, original) in &f.files {
        fs::write(path, original).unwrap();
    }
    RpgMakerMvPlugin::new().inject(&f.game, &f.rows).unwrap();
    assert_eq!(
        f.bytes(),
        pass2,
        "two passes must equal a pristine one-shot oracle"
    );
}

#[test]
fn direct_revision_mv_www_json() {
    repeated_direct(true, false);
}
#[test]
fn direct_revision_mz_data_json() {
    repeated_direct(false, false);
}
#[test]
fn direct_revision_por_iavra_www_jsono() {
    repeated_direct(true, true);
}
#[test]
fn direct_revision_por_iavra_data_jsono() {
    repeated_direct(false, true);
}

#[tokio::test]
async fn direct_injections_keep_a_language_registered_after_adding_it() {
    let f = Fixture::new(false, false);
    let js = f.game.join("js");
    fs::create_dir_all(&js).unwrap();
    let file = js.join("plugins.js");
    let plugins = r#"var $plugins = [
{"name":"Iavra","status":true,"parameters":{"Languages":"jp, en","Language Labels":"en:English, jp:日本語"}},
{"name":"YEP_SaveCore","status":true,"parameters":{"Save Command":"Save"}}
];
"#;
    fs::write(&file, plugins).unwrap();
    let (db, store, registry) = (Arc::new(f.db), Arc::new(f.store), Arc::new(f.registry));
    let translate = |pass: &str| {
        let mut rows = RpgMakerMvPlugin::new().extract(&f.game).unwrap();
        rows.retain(|row| row.source == "Save" || row.source == "Pack greeting");
        assert_eq!(rows.len(), 2);
        for row in &mut rows {
            row.translation = Some(format!("{pass} {}", row.source));
        }
        db.save_entries(&rows).unwrap();
    };
    translate("First");
    let (sender, _receiver) = tokio::sync::mpsc::channel(100);
    let added = MultiLangInjector::new(registry.clone(), db.clone(), store.clone())
        .inject(
            &f.game,
            "rpgmaker-mv",
            OutputMode::Add,
            vec!["es".into()],
            None,
            sender,
        )
        .await
        .unwrap();
    assert_eq!(added.languages_processed, ["es"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), plugins);
    register_language_with_db(&f.game, "es", "Español", Some(&db)).unwrap();
    for pass in ["Second", "Third"] {
        let mut rows = db.get_entries(&EntryFilter::default()).unwrap();
        for row in &mut rows {
            row.translation = Some(format!("{pass} {}", row.source));
        }
        db.save_entries(&rows).unwrap();
        let langs = ["es".to_string()];
        inject_direct(&registry, &db, &store, &f.game, "rpgmaker-mv", &langs).unwrap();
        let live = fs::read_to_string(&file).unwrap();
        for expected in [
            r#""Languages":"jp, en, es""#,
            "es:Español",
            format!(r#""Save Command":"{pass} Save""#).as_str(),
        ] {
            assert!(live.contains(expected), "{expected}\n{live}");
        }
    }
}

#[test]
fn direct_revision_of_plugin_texts_starts_from_the_original() {
    for www in [false, true] {
        let mut f = Fixture::new(www, false);
        let js = f.files[0].0.parent().unwrap().with_file_name("js");
        fs::create_dir_all(&js).unwrap();
        let file = js.join("plugins.js");
        let original = r#"var $plugins = [
{"name":"YEP_SaveCore","status":true,"parameters":{"Load Command":"Load","Save Command":"Save","Local Save":"file%1"}}
];
"#;
        fs::write(&file, original).unwrap();
        let extraction = RpgMakerMvPlugin::new()
            .extract_with_diagnostics(&f.game)
            .unwrap();
        assert!(extraction.complete, "{:?}", extraction.warnings);
        assert_eq!(extraction.entries.len(), 32);
        f.rows = extraction.entries;
        f.translate(1);
        // This text looks like one that is not offered. It must not get stuck.
        let load = f.rows.iter().position(|row| row.source == "Load").unwrap();
        f.rows[load].translation = Some("Untitled".into());
        f.db.save_entries(&f.rows).unwrap();
        f.inject().unwrap();
        let first = fs::read_to_string(&file).unwrap();
        assert!(first.contains(r#""Load Command":"Untitled","Save Command":"Pass 1 "#));
        assert!(first.contains(r#""Local Save":"file%1""#), "{first}");
        for row in &mut f.rows {
            row.translation = Some(row.source.clone());
        }
        f.rows[load].translation = Some("Cargar".into());
        f.db.save_entries(&f.rows).unwrap();
        let second = f.inject().unwrap();
        assert_eq!(second.strings_written, f.rows.len(), "{second:?}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            original.replace(r#""Load""#, r#""Cargar""#)
        );
    }
}

#[test]
fn direct_revision_game_update_refused() {
    for encoded in [false, true] {
        let mut f = Fixture::new(true, encoded);
        f.translate(1);
        f.inject().unwrap();
        // Even replacement with a valid pristine game file is external drift.
        let replacement = f.files[0].1.clone();
        fs::write(&f.files[0].0, &replacement).unwrap();
        let live = f.bytes();
        f.translate(2);
        let error = f.inject().unwrap_err().to_string();
        assert!(
            error.contains("source_changed") && error.contains("Actors"),
            "{error}"
        );
        assert_eq!(f.bytes(), live, "game update must not be overwritten");
    }
}

#[test]
fn direct_revision_restore_source_and_keep_unedited_rows() {
    let mut f = Fixture::new(false, false);
    f.translate(1);
    f.inject().unwrap();
    // Only one row edited; every other current translation must be replayed.
    let changed = f
        .rows
        .iter_mut()
        .find(|row| row.id.ends_with("#1#name"))
        .unwrap();
    changed.translation = Some(changed.source.clone());
    let id = changed.id.clone();
    let source = changed.source.clone();
    f.db.save_entries(&f.rows).unwrap();
    f.inject().unwrap();
    let extracted = RpgMakerMvPlugin::new().extract(&f.game).unwrap();
    assert_eq!(
        extracted.iter().find(|r| r.id == id).unwrap().source,
        source
    );
    let revised = f.bytes();
    for (path, original) in &f.files {
        fs::write(path, original).unwrap();
    }
    RpgMakerMvPlugin::new().inject(&f.game, &f.rows).unwrap();
    assert_eq!(f.bytes(), revised);
}

#[test]
fn direct_revision_restore_all_sources_matches_pristine_oracle() {
    for encoded in [false, true] {
        let mut f = Fixture::new(false, encoded);
        f.translate(1);
        f.inject().unwrap();
        for row in &mut f.rows {
            row.translation = Some(row.source.clone());
        }
        f.db.save_entries(&f.rows).unwrap();
        let restored = f.inject().unwrap();
        assert_eq!(restored.strings_written, f.rows.len());
        assert_eq!(
            f.bytes(),
            f.files.iter().map(|(_, b)| b.clone()).collect::<Vec<_>>()
        );
    }
}

#[test]
fn direct_revision_stale_database_source_refused() {
    let mut f = Fixture::new(false, false);
    f.translate(1);
    f.inject().unwrap();
    let live = f.bytes();
    for row in &mut f.rows {
        row.source = "Stale database source".into();
    }
    f.db.save_entries(&f.rows).unwrap();
    let report = f.inject().unwrap();
    assert_eq!(report.strings_written, 0);
    assert_eq!(
        report.reports["es"].skip_reasons.get("source_changed"),
        Some(&f.rows.len())
    );
    assert_eq!(f.bytes(), live);
}

#[test]
fn direct_revision_corrupt_original_refused() {
    let mut f = Fixture::new(false, true);
    f.translate(1);
    let first = f.inject().unwrap();
    let live = f.bytes();
    let original = PathBuf::from(first.backup_path.unwrap())
        .join("payload")
        .join(f.files[0].0.strip_prefix(&f.game).unwrap());
    fs::write(original, b"tampered backup").unwrap();
    f.translate(2);
    let error = f.inject().unwrap_err().to_string();
    assert!(
        error.contains("pristine") || error.contains("hash") || error.contains("digest"),
        "{error}"
    );
    assert_eq!(f.bytes(), live);
}

#[test]
fn direct_revision_reader_checks_consumed_original() {
    let mut f = Fixture::new(false, false);
    f.translate(1);
    let path = &f.files[0].0;
    let original = RevisionOriginal::capture(path).unwrap();
    // Core's contract: a supplied reader must verify the bytes actually read.
    fs::write(path, b"changed after capture").unwrap();
    let originals = HashMap::from([(path.clone(), original)]);
    let error = RpgMakerMvPlugin::new()
        .inject_revision(&f.game, &mut f.rows, &originals)
        .unwrap_err()
        .to_string();
    assert!(error.contains("revision original"), "{error}");
}

#[test]
fn direct_revision_selected_file() {
    let mut f = Fixture::new(true, false);
    f.game = f.files[0].0.clone();
    f.rows.retain(|r| r.file_path == f.game);
    f.translate(1);
    f.inject().unwrap();
    f.translate(2);
    let second = f.inject().unwrap();
    assert_eq!(second.strings_written, f.rows.len(), "{second:?}");
    let extracted = RpgMakerMvPlugin::new().extract(&f.game).unwrap();
    for row in &f.rows {
        assert!(extracted
            .iter()
            .any(|new| words(&new.source) == words(row.translation.as_deref().unwrap())));
    }
}

/// A pack that Add makes starts from the pack in the game, which a Direct injection
/// may have changed, or is the one of the last Add.
#[tokio::test]
async fn an_added_pack_has_the_original_of_the_texts_without_a_translation() {
    let f = Fixture::new(false, false);
    let data = f.game.join("data");
    let pack = r#"{"yes":"Yes","no":"No","bye":"Good night","blank":""}"#;
    fs::write(data.join("lang_g_en.json"), pack).unwrap();
    // A language that came with the game.
    let shipped = r#"{"yes":"Ja","no":"Nein","bye":"Gute Nacht"}"#;
    fs::write(data.join("lang_g_de.json"), shipped).unwrap();
    let mut rows = RpgMakerMvPlugin::new().extract(&f.game).unwrap();
    rows.retain(|row| row.id.starts_with("lang_g_en"));
    assert_eq!(rows.len(), 3);
    let project = || {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.save_entries(&rows).unwrap();
        db
    };
    let save = |db: Arc<Database>, texts: Vec<(&'static str, &'static str)>| async move {
        for (key, text) in texts {
            let id = format!("lang_g_en.json#{key}");
            assert!(db.save_translation(&id, text, "manual").await.unwrap());
        }
    };
    let (registry, store) = (Arc::new(f.registry), Arc::new(f.store));
    let add = |db: &Arc<Database>, language: &str| {
        let injector = MultiLangInjector::new(registry.clone(), db.clone(), store.clone());
        let (game, languages) = (f.game.clone(), vec![language.to_string()]);
        async move {
            let (sender, _receiver) = tokio::sync::mpsc::channel(100);
            let report = injector
                .inject(
                    &game,
                    "rpgmaker-mv",
                    OutputMode::Add,
                    languages,
                    None,
                    sender,
                )
                .await
                .unwrap();
            assert_eq!(report.languages_failed, []);
            let mut warnings = report.reports[&report.languages_processed[0]]
                .warnings
                .clone();
            warnings.retain(|text| text.contains("without a translation"));
            warnings
        }
    };
    let written = |language: &str| -> serde_json::Value {
        let file = data.join(format!("lang_g_{language}.json"));
        serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
    };

    let spanish = project();
    save(
        spanish.clone(),
        vec![("yes", "Sí"), ("bye", "Buenas noches")],
    )
    .await;
    let languages = ["es".to_string()];
    inject_direct(
        &registry,
        &spanish,
        &store,
        &f.game,
        "rpgmaker-mv",
        &languages,
    )
    .unwrap();
    assert_eq!(written("en")["bye"], "Buenas noches");

    let french = project();
    save(french.clone(), vec![("yes", "Oui"), ("no", "Non")]).await;
    assert_eq!(add(&french, "fr").await, Vec::<String>::new());
    let expected = json!({"yes":"Oui","no":"Non","bye":"Good night","blank":""});
    assert_eq!(written("fr"), expected);

    save(french.clone(), vec![("yes", "")]).await;
    assert_eq!(add(&french, "fr").await, Vec::<String>::new());
    let expected = json!({"yes":"Yes","no":"Non","bye":"Good night","blank":""});
    assert_eq!(written("fr"), expected);
    // The project can give every text back.
    save(french.clone(), vec![("no", "")]).await;
    add(&french, "fr").await;
    assert_eq!(
        written("fr"),
        serde_json::from_str::<serde_json::Value>(pack).unwrap()
    );

    // The texts of the game stay where the project never had a translation.
    let german = project();
    save(german.clone(), vec![("yes", "Jawohl")]).await;
    add(&german, "de").await;
    let expected = json!({"yes":"Jawohl","no":"Nein","bye":"Gute Nacht"});
    assert_eq!(written("de"), expected);
    let shipped = fs::read(data.join("lang_g_de.json")).unwrap();
    // Its own text is not known any more.
    save(german.clone(), vec![("yes", "")]).await;
    let warnings = add(&german, "de").await;
    assert_eq!(fs::read(data.join("lang_g_de.json")).unwrap(), shipped);
    assert!(
        warnings[0].starts_with("1 texts without a translation"),
        "{warnings:?}"
    );
}

/// `en` goes before `jp` when both came with the game.
#[tokio::test]
async fn an_added_language_does_not_become_the_source_of_the_language_packs() {
    let f = Fixture::new(false, false);
    let data = f.game.join("data");
    fs::remove_file(data.join("lang_g_en.json")).unwrap();
    fs::write(data.join("lang_g_jp.json"), r#"{"yes":"はい"}"#).unwrap();
    let packs = || -> Vec<(String, String)> {
        let rows = RpgMakerMvPlugin::new().extract(&f.game).unwrap();
        rows.into_iter()
            .filter(|row| row.id.starts_with("lang_"))
            .map(|row| (row.id, row.source))
            .collect()
    };
    let original = [("lang_g_jp.json#yes".to_string(), "はい".to_string())];
    assert_eq!(packs(), original);

    let mut rows = RpgMakerMvPlugin::new().extract(&f.game).unwrap();
    rows.retain(|row| row.id.starts_with("lang_"));
    rows[0].translation = Some("Yes".into());
    let db = Arc::new(Database::open_in_memory().unwrap());
    db.save_entries(&rows).unwrap();
    let (sender, _receiver) = tokio::sync::mpsc::channel(100);
    let added = MultiLangInjector::new(Arc::new(f.registry), db, Arc::new(f.store))
        .inject(
            &f.game,
            "rpgmaker-mv",
            OutputMode::Add,
            vec!["en".into()],
            None,
            sender,
        )
        .await
        .unwrap();
    assert_eq!(added.languages_processed, ["en"]);
    let written = fs::read_to_string(data.join("lang_g_en.json")).unwrap();
    assert!(written.contains("Yes"), "{written}");
    assert_eq!(packs(), original);
}
