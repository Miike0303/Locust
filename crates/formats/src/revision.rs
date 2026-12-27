//! Repeated Direct injections, for plugins that write a row only where the file
//! still has the text of that row.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use locust_core::backup::RevisionOriginal;
use locust_core::error::Result;
use locust_core::extraction::{FormatPlugin, InjectionReport};
use locust_core::models::StringEntry;

/// Write every translation into the original files, not over the previous
/// translations: an edited, shortened or cleared one leaves nothing behind.
/// Core verified that the game still is the output of that injection.
pub(crate) fn inject_into_originals(
    plugin: &dyn FormatPlugin,
    path: &Path,
    entries: &[StringEntry],
    originals: &HashMap<PathBuf, RevisionOriginal>,
) -> Result<InjectionReport> {
    if originals.is_empty() {
        return plugin.inject(path, entries);
    }
    let sources = || -> Result<HashMap<String, String>> {
        let rows = plugin.extract(path)?;
        Ok(rows.into_iter().map(|row| (row.id, row.source)).collect())
    };
    let in_translated = sources().unwrap_or_default();
    let mut restored = Vec::new();
    for (file, original) in originals {
        let (original, translated) = (original.read_bytes()?, std::fs::read(file)?);
        if original != translated {
            std::fs::write(file, original)?;
            restored.push((file.clone(), translated));
        }
    }
    let in_original = sources()?;
    // Rows that were read from a translated file do not fit the original. After
    // another injection they fit neither, and the file has to stay as it is.
    let keep_translated: HashSet<PathBuf> = entries
        .iter()
        .filter(|entry| {
            let source = Some(&entry.source);
            let original = in_original.get(&entry.id);
            original != source && (original.is_some() || in_translated.get(&entry.id) == source)
        })
        .map(|entry| plugin.revision_original_path(&entry.file_path))
        .collect();
    let mut changed = Vec::new();
    for (file, translated) in restored {
        if keep_translated.contains(&file) {
            std::fs::write(file, translated)?;
        } else {
            changed.push(file);
        }
    }
    let mut report = plugin.inject(path, entries)?;
    let mut written = HashSet::new();
    for file in &report.files_written {
        written.insert(file.canonicalize()?);
    }
    // Files that no row changes any more did change back to their original.
    for file in changed {
        if !written.contains(&file.canonicalize()?) {
            report.files_modified += 1;
            report.files_written.push(file);
        }
    }
    Ok(report)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        html_game::HtmlGamePlugin, kirikiri::KirikiriPlugin, nscripter::NScripterPlugin,
        renpy::RenPyPlugin, sugarcube::SugarCubePlugin, tyrano::TyranoPlugin,
    };
    use locust_core::{
        backup::BackupManager,
        database::Database,
        extraction::{inject_direct, FormatRegistry},
    };
    use std::{collections::BTreeMap, fs};

    /// Save a translation as the editor does; an empty one clears the row.
    fn edit(db: &Database, id: &str, text: &str) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(runtime
            .block_on(db.save_translation(id, text, "manual"))
            .unwrap());
    }

    /// Edit, clear and undo translations over three Direct injections. `edits`
    /// holds the first and the second text of each row, in extraction order; an
    /// empty one clears the row. Each time, the game must be what a single
    /// injection writes into a game that was never translated.
    pub(crate) fn assert_edits_are_written<P: FormatPlugin + 'static>(
        plugin: fn() -> P,
        game: &Path,
        edits: &[[&str; 2]],
    ) {
        let original: BTreeMap<PathBuf, Vec<u8>> = walkdir::WalkDir::new(game)
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .filter(|path| path.is_file())
            .map(|path| {
                let bytes = fs::read(&path).unwrap();
                (path.strip_prefix(game).unwrap().to_path_buf(), bytes)
            })
            .collect();
        let temp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(plugin()));
        let mut rows = plugin().extract(game).unwrap();
        assert!(rows.len() >= edits.len());
        db.save_entries(&rows).unwrap();
        for pass in 0..3 {
            for (row, texts) in rows.iter_mut().zip(edits) {
                let text = texts.get(pass).map_or(row.source.as_str(), |text| text);
                row.translation = (!text.is_empty()).then(|| text.to_string());
                edit(&db, &row.id, text);
            }
            inject_direct(
                &registry,
                &db,
                &BackupManager::new(temp.path().join("backups")),
                game,
                plugin().id(),
                &["es".into()],
            )
            .unwrap();

            let fresh = temp.path().join(format!("fresh{pass}"));
            for (path, bytes) in &original {
                fs::create_dir_all(fresh.join(path).parent().unwrap()).unwrap();
                fs::write(fresh.join(path), bytes).unwrap();
            }
            let mut fresh_rows = plugin().extract(&fresh).unwrap();
            for (fresh_row, row) in fresh_rows.iter_mut().zip(&rows) {
                assert_eq!(fresh_row.id, row.id);
                fresh_row.translation.clone_from(&row.translation);
            }
            plugin().inject(&fresh, &fresh_rows).unwrap();
            let is_original = |root: &Path| {
                original
                    .iter()
                    .all(|(path, bytes)| fs::read(root.join(path)).unwrap() == *bytes)
            };
            assert_eq!(is_original(&fresh), pass == 2, "pass {pass}");
            for path in original.keys() {
                assert!(
                    fs::read(game.join(path)).unwrap() == fs::read(fresh.join(path)).unwrap(),
                    "pass {pass}: {}",
                    path.display()
                );
            }
        }
    }

    const STORY: &str = r#"<tw-passagedata pid="1" name="Start" tags="">Good morning.
It isn&#39;t late.
Take [[the road|Road]] home.</tw-passagedata>"#;

    #[test]
    fn edits_are_written_to_sugarcube_stories() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("game.html"), STORY).unwrap();
        assert_edits_are_written(
            SugarCubePlugin::new,
            dir.path(),
            &[
                ["Buenos días.", "¡Buenas!"],
                ["No es tarde.", ""],
                ["Toma ", "Toma "],
                ["el camino", "la carretera"],
                [" a casa.", " a casa."],
            ],
        );
    }

    #[test]
    fn a_cleared_translation_gives_the_original_text_back() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let file = dir.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        let edits = &[["Uno.", ""], ["Dos.", "Dos dos."], ["Tres.", ""]];
        let story = "label start:\n    \"Good morning.\"\n    \"It is late.\"\n";
        write("renpy/game/script.rpy", story);
        let ending = "label ending:\n    \"The end.\"\n";
        write("renpy/game/z_ending.rpy", ending);
        assert_edits_are_written(RenPyPlugin::new, &dir.path().join("renpy"), edits);

        write(
            "tyrano/data/scenario/first.ks",
            "Good morning.[p]\nIt is late.[p]\n",
        );
        write("tyrano/data/scenario/last.ks", "The end.[p]\n");
        let tagged = &[
            ["Uno.[p]", ""],
            ["Dos.[p]", "Dos dos.[p]"],
            ["Tres.[p]", ""],
        ];
        assert_edits_are_written(TyranoPlugin::new, &dir.path().join("tyrano"), tagged);

        let page = "<html><body><p>Good morning.</p><p>It is late.</p><p>Bye.</p></body></html>";
        write("html/index.html", page);
        assert_edits_are_written(HtmlGamePlugin::new, &dir.path().join("html"), edits);

        let script = "*define\ngame\n*start\nおはよう。\\\nもう遅い。\\\nさようなら。\\\nend\n";
        let (script, _, _) = encoding_rs::SHIFT_JIS.encode(script);
        fs::create_dir(dir.path().join("nscripter")).unwrap();
        fs::write(dir.path().join("nscripter/0.txt"), script).unwrap();
        let edits = &[["一。\\", ""], ["二。\\", "二二。\\"], ["三。\\", ""]];
        assert_edits_are_written(NScripterPlugin::new, &dir.path().join("nscripter"), edits);
    }

    /// The file stays when its original is not the one in the backup, or when a row of
    /// the project was read from the translated game.
    #[test]
    fn a_cleared_translation_never_undoes_other_changes_of_the_file() {
        for extract_again in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = tempfile::tempdir().unwrap();
            let game = dir.path().join("game");
            fs::create_dir(&game).unwrap();
            let first = "label start:\n    \"Good morning.\"\n";
            fs::write(game.join("a.rpy"), first).unwrap();
            let second = "label two:\n    \"It is late.\"\n    \"The end.\"\n";
            fs::write(game.join("b.rpy"), second).unwrap();
            let db = Database::open_in_memory().unwrap();
            let mut registry = FormatRegistry::new();
            registry.register(Box::new(RenPyPlugin::new()));
            let backups = BackupManager::new(store.path().to_path_buf());
            let inject = || {
                let languages = ["es".to_string()];
                inject_direct(&registry, &db, &backups, dir.path(), "renpy", &languages).unwrap()
            };
            let id = |source: &str| {
                let rows = db.get_entries(&Default::default()).unwrap();
                rows.into_iter()
                    .find(|row| row.source == source)
                    .unwrap()
                    .id
            };
            db.save_entries(&RenPyPlugin::new().extract(dir.path()).unwrap())
                .unwrap();
            edit(&db, &id("Good morning."), "Uno.");
            if extract_again {
                edit(&db, &id("It is late."), "Dos.");
            }
            inject();
            if extract_again {
                db.save_entries(&RenPyPlugin::new().extract(dir.path()).unwrap())
                    .unwrap();
            } else {
                let changed = format!("{second}    $ money = 1000\n");
                fs::write(game.join("b.rpy"), changed).unwrap();
                edit(&db, &id("It is late."), "Dos.");
            }
            edit(&db, &id("The end."), "Tres.");
            inject();
            let translated = fs::read_to_string(game.join("b.rpy")).unwrap();
            assert!(translated.contains("Dos.") && translated.contains("Tres."));

            edit(&db, &id("The end."), "");
            let report = inject();
            assert_eq!(
                fs::read_to_string(game.join("b.rpy")).unwrap(),
                translated,
                "{extract_again}"
            );
            let warned = |text: &String| text.starts_with("b.rpy may still have the text");
            assert!(report.warnings.iter().any(warned), "{:?}", report.warnings);
        }
    }

    /// A file that no row changes any more is reported, so that it is recorded.
    #[test]
    fn edits_are_written_when_one_of_two_files_goes_back_to_its_original() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("one.ks"), "Good morning.\nIt is late.\n").unwrap();
        fs::write(dir.path().join("two.ks"), "Good night.\nIt is early.\n").unwrap();
        assert_edits_are_written(
            KirikiriPlugin::new,
            dir.path(),
            &[
                ["Uno", "Uno dos"],
                ["", ""],
                ["Dos", "Good night."],
                ["", ""],
            ],
        );
    }

    /// Rows of a project made from the translated game do not fit the original.
    #[test]
    fn rows_read_from_the_translated_game_are_written_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let (original, story) = (dir.path().join("original"), dir.path().join("game.html"));
        fs::write(&original, STORY).unwrap();
        let translated = STORY.replace("Good morning.", "Buenos días.");
        let originals =
            HashMap::from([(story.clone(), RevisionOriginal::capture(&original).unwrap())]);
        let plugin = SugarCubePlugin::new();
        for (index, translation, expected) in [
            (
                0,
                "¡Buenas!",
                translated.replace("Buenos días.", "¡Buenas!"),
            ),
            // This row reads the same in both, so the original is the base.
            (
                1,
                "No es tarde.",
                STORY.replace("It isn&#39;t late.", "No es tarde."),
            ),
        ] {
            fs::write(&story, &translated).unwrap();
            let mut row = plugin.extract(&story).unwrap().remove(index);
            row.translation = Some(translation.into());
            let report = plugin
                .inject_revision(&story, &mut [row], &originals)
                .unwrap();
            assert_eq!(report.strings_written, 1);
            assert_eq!(fs::read_to_string(&story).unwrap(), expected);
        }

        // Once more: the text of this row is in neither file now.
        fs::write(&story, &translated).unwrap();
        let mut row = plugin.extract(&story).unwrap().remove(0);
        for translation in ["¡Buenas!", "Hola."] {
            row.translation = Some(translation.into());
            let rows = &mut [row.clone()];
            plugin.inject_revision(&story, rows, &originals).unwrap();
            let expected = translated.replace("Buenos días.", "¡Buenas!");
            assert_eq!(fs::read_to_string(&story).unwrap(), expected);
        }
    }
}
