//! HTML row ids must not depend on where the game folder is.

use std::fs;
use std::path::Path;

use locust_core::database::{Database, EntryFilter, GuardedMerge};
use locust_core::extraction::{FormatPlugin, FormatRegistry};
use locust_core::models::{StringEntry, StringStatus};
use locust_core::project::open_project;
use locust_formats::html_game::HtmlGamePlugin;

const INDEX: &str = "<html><body><p>Welcome home</p><p>Second line</p></body></html>";
const CHAPTER: &str = "<html><body><p>Chapter text</p></body></html>";

fn write_game(root: &Path) {
    fs::create_dir_all(root.join("pages")).unwrap();
    fs::write(root.join("index.html"), INDEX).unwrap();
    fs::write(root.join("pages/index.html"), CHAPTER).unwrap();
}

fn extract(root: &Path) -> Vec<StringEntry> {
    HtmlGamePlugin::new().extract(root).unwrap()
}

/// Rows as versions up to 0.3.0 saved them: the id starts with the file's path.
fn saved_by_an_older_version(root: &Path) -> Vec<StringEntry> {
    extract(root)
        .into_iter()
        .map(|mut entry| {
            let start = entry.metadata["html_start"].as_u64().unwrap();
            entry.id = format!("{}#html:{start}", entry.file_path.display());
            entry
        })
        .collect()
}

fn id_of(entries: &[StringEntry], source: &str) -> String {
    let mut ids = entries
        .iter()
        .filter(|entry| entry.source == source)
        .map(|entry| entry.id.clone());
    let id = ids.next().unwrap();
    assert!(ids.next().is_none(), "{source} is not unique");
    id
}

#[test]
fn ids_are_relative_to_the_game_folder() {
    let temp = tempfile::tempdir().unwrap();
    let (first, second) = (temp.path().join("first"), temp.path().join("second"));
    write_game(&first);
    write_game(&second);
    let ids = |root: &Path| {
        let mut ids: Vec<_> = extract(root).into_iter().map(|entry| entry.id).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&first), ids(&second));
    assert!(id_of(&extract(&first), "Chapter text").starts_with("pages/index.html#html:"));
    // Opening the page itself names it the same way as opening its folder.
    assert_eq!(
        id_of(&extract(&first.join("index.html")), "Welcome home"),
        id_of(&extract(&first), "Welcome home")
    );
}

#[tokio::test]
async fn a_project_saved_with_absolute_ids_survives_moving_the_game() {
    let temp = tempfile::tempdir().unwrap();
    let (old, moved) = (temp.path().join("old place"), temp.path().join("moved"));
    write_game(&old);
    let db = Database::open(&temp.path().join("project.db")).unwrap();
    let saved = saved_by_an_older_version(&old);
    db.save_entries(&saved).unwrap();
    for (source, translation) in [
        ("Welcome home", "Bienvenido a casa"),
        ("Chapter text", "Texto del capitulo"),
    ] {
        assert!(db
            .save_translation(&id_of(&saved, source), translation, "manual")
            .await
            .unwrap());
    }

    // First in the same place, then moved, then again at the new place.
    let refresh = |root: &Path| {
        let stats = db.merge_entries(&extract(root)).unwrap();
        assert_eq!((stats.added, stats.removed), (0, 0), "{}", root.display());
        assert_eq!(stats.preserved_translations, 2, "{}", root.display());
    };
    refresh(&old);
    fs::rename(&old, &moved).unwrap();
    refresh(&moved);
    refresh(&moved);

    // Same rows, same ids, and the two index.html files never swap text.
    let rows = db.get_entries(&EntryFilter::default()).unwrap();
    assert_eq!(rows.len(), saved.len());
    for (source, translation, file) in [
        ("Welcome home", "Bienvenido a casa", "index.html"),
        ("Chapter text", "Texto del capitulo", "pages/index.html"),
    ] {
        let row = db.get_entry(&id_of(&saved, source)).unwrap().unwrap();
        assert_eq!(row.source, source);
        assert_eq!(row.translation.as_deref(), Some(translation));
        assert_eq!(row.file_path, moved.join(file));
    }

    // The refreshed rows inject into the game at its new place.
    let report = HtmlGamePlugin::new().inject(&moved, &rows).unwrap();
    assert_eq!(report.strings_written, 2);
    assert!(fs::read_to_string(moved.join("index.html"))
        .unwrap()
        .contains("Bienvenido a casa"));
}

/// A page with the same name has a text at the same place in many games.
#[tokio::test]
async fn another_game_does_not_replace_the_saved_one() {
    let temp = tempfile::tempdir().unwrap();
    let (root, other) = (temp.path().join("game"), temp.path().join("other"));
    write_game(&root);
    fs::create_dir_all(&other).unwrap();
    fs::write(
        other.join("index.html"),
        INDEX.replace("Welcome home", "Other game"),
    )
    .unwrap();
    let db = Database::open(&temp.path().join("project.db")).unwrap();
    let saved = saved_by_an_older_version(&root);
    db.save_entries(&saved).unwrap();
    for source in ["Welcome home", "Chapter text"] {
        let id = id_of(&saved, source);
        assert!(db.save_translation(&id, "Texto", "manual").await.unwrap());
    }
    let mut rows = extract(&other);
    rows.retain(|entry| entry.source == "Other game");
    let merge = db
        .merge_extraction("html-game", &rows, true, false)
        .unwrap();
    assert!(
        matches!(
            merge,
            GuardedMerge::Refused {
                translations: 2,
                ..
            }
        ),
        "{merge:?}"
    );
}

/// A changed text keeps its old translation for review while the page is known.
#[tokio::test]
async fn a_text_that_changes_in_place_keeps_its_old_translation() {
    for relative in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Game");
        write_game(&root);
        let mut saved = saved_by_an_older_version(&root);
        if relative {
            for entry in &mut saved {
                let start = entry.metadata["html_start"].as_u64().unwrap();
                let page = entry.file_path.strip_prefix(&root).unwrap();
                entry.id = format!("{}#html:{start}", Path::new("Game").join(page).display());
            }
        }
        let db = Database::open(&temp.path().join("project.db")).unwrap();
        db.save_entries(&saved).unwrap();
        let id = id_of(&saved, "Chapter text");
        assert!(db.save_translation(&id, "Texto", "manual").await.unwrap());
        let changed = CHAPTER.replace("Chapter text", "Chapter one");
        fs::write(root.join("pages/index.html"), changed).unwrap();
        let stats = db.merge_entries(&extract(&root)).unwrap();
        assert_eq!((stats.added, stats.removed), (0, 0), "{relative}");
        let row = db.get_entry(&id).unwrap().unwrap();
        assert_eq!(
            (row.source.as_str(), row.status),
            ("Chapter one", StringStatus::Pending)
        );
        assert_eq!(row.translation.as_deref(), Some("Texto"));
    }
}

/// The lines of a removed page are not those of another page with the same file name.
#[tokio::test]
async fn a_removed_page_does_not_lend_equal_lines_to_another_page() {
    for older_version in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        fs::create_dir_all(root.join("pages")).unwrap();
        for (page, line) in [("index.html", "Hi"), ("pages/index.html", "Chapter")] {
            let text = format!("<html><body><p>{line}</p><p>Back</p></body></html>");
            fs::write(root.join(page), text).unwrap();
        }
        let mut saved = if older_version {
            saved_by_an_older_version(&root)
        } else {
            extract(&root)
        };
        for entry in &mut saved {
            if entry.file_path.display().to_string().contains("pages") {
                entry.translation = Some("es".into());
                entry.status = StringStatus::Approved;
            }
        }
        let db = Database::open_in_memory().unwrap();
        db.save_entries(&saved).unwrap();

        fs::remove_file(root.join("pages/index.html")).unwrap();
        let moved = temp.path().join("moved");
        fs::rename(&root, &moved).unwrap();
        let stats = db.merge_entries(&extract(&moved)).unwrap();
        assert_eq!((stats.added, stats.removed), (0, 2), "{older_version}");
        for (text, translation, _) in page_rows(&db) {
            assert_eq!(translation, None, "{text} {older_version}");
        }
    }
}

const LINES: &str =
    "<html><body><p>One</p><p>Yes</p><p>Two</p><p>Yes</p><p>Three</p></body></html>";

/// A project with every line of `LINES` translated and approved, each with its number.
fn translated_page(root: &Path, page: &str, older_version: bool) -> Database {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join(page), LINES).unwrap();
    let mut saved = if older_version {
        saved_by_an_older_version(root)
    } else {
        extract(root)
    };
    assert_eq!(saved.len(), 5);
    for (number, entry) in saved.iter_mut().enumerate() {
        entry.translation = Some(format!("es {number}"));
        entry.status = StringStatus::Approved;
    }
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&saved).unwrap();
    db
}

/// Text, translation and status in the order of the page.
fn page_rows(db: &Database) -> Vec<(String, Option<String>, StringStatus)> {
    let mut rows = db.get_entries(&EntryFilter::default()).unwrap();
    rows.sort_by_key(|row| row.metadata["html_start"].as_u64().unwrap());
    let row = |row: StringEntry| (row.source, row.translation, row.status);
    rows.into_iter().map(row).collect()
}

fn page_with_a_new_line() -> (String, Vec<(String, Option<String>, StringStatus)>) {
    let kept = |text: &str, number: usize| {
        let translation = Some(format!("es {number}"));
        (text.to_string(), translation, StringStatus::Approved)
    };
    let rows = vec![
        kept("One", 0),
        ("New line".to_string(), None, StringStatus::Pending),
        kept("Yes", 1),
        kept("Two", 2),
        kept("Yes", 3),
        kept("Three", 4),
    ];
    let page = LINES.replacen("<p>Yes", "<p>New line</p><p>Yes", 1);
    (page, rows)
}

#[test]
fn a_new_line_in_a_page_leaves_the_others_with_their_translation() {
    for older_version in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let db = translated_page(&root, "game.html", older_version);
        let (page, rows) = page_with_a_new_line();
        fs::write(root.join("game.html"), page).unwrap();
        for added in [1, 0] {
            let stats = db.merge_entries(&extract(&root)).unwrap();
            assert_eq!((stats.added, stats.removed), (added, 0), "{older_version}");
            assert_eq!(page_rows(&db), rows, "{older_version}");
        }
    }
}

/// "Two" takes the place of "One", and a page that is not UTF-8 is left out.
#[test]
fn an_update_with_an_unread_page_keeps_a_copy_of_the_lines_that_are_gone() {
    for older_version in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        fs::create_dir_all(root.join("pages")).unwrap();
        let page = |lines: &str| format!("<html><body>{lines}</body></html>");
        fs::write(root.join("index.html"), page("<p>One</p><p>Two</p>")).unwrap();
        let mut saved = if older_version {
            saved_by_an_older_version(&root)
        } else {
            extract(&root)
        };
        for entry in &mut saved {
            entry.translation = Some(format!("es {}", entry.source));
        }
        let project = Database::open(&temp.path().join("game.locust.db")).unwrap();
        project.save_entries(&saved).unwrap();
        drop(project);

        fs::write(root.join("index.html"), page("<p>Two</p>")).unwrap();
        fs::write(root.join("pages/index.html"), b"<html><p>\x83\x65</p>").unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(HtmlGamePlugin::new()));
        let live = Database::open_in_memory().unwrap();
        let opened = open_project(&live, &registry, &root, None).unwrap();
        assert_eq!(opened.extraction_warnings.len(), 1, "{older_version}");
        assert_eq!(opened.removed, 1, "{older_version}");
        let copy = opened
            .project_copy
            .expect("the text of \"One\" is only there");
        let copy = Database::open(&copy).unwrap();
        let kept = copy.get_entries(&EntryFilter::default()).unwrap();
        let kept: Vec<_> = kept.into_iter().map(|row| row.translation).collect();
        assert!(kept.contains(&Some("es One".into())), "{older_version}");
    }
}

#[test]
fn the_only_page_of_a_game_can_have_another_name() {
    for older_version in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let db = translated_page(&root, "game-1.0.html", older_version);
        let (page, rows) = page_with_a_new_line();
        fs::remove_file(root.join("game-1.0.html")).unwrap();
        fs::write(root.join("game-1.1.html"), page).unwrap();
        let stats = db.merge_entries(&extract(&root)).unwrap();
        assert_eq!((stats.added, stats.removed), (1, 0), "{older_version}");
        assert_eq!(page_rows(&db), rows, "{older_version}");
    }
}

/// The command line saved the path as it was typed, so `locust extract Game`
/// made ids that start with `Game`. The desktop opens the same game by its full
/// path.
#[tokio::test]
async fn a_project_saved_with_a_relative_path_opens_by_the_full_one() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Game");
    write_game(&root);
    let db = Database::open(&temp.path().join("project.db")).unwrap();
    let mut saved = extract(&root);
    for entry in &mut saved {
        let start = entry.metadata["html_start"].as_u64().unwrap();
        entry.file_path = Path::new("Game").join(entry.file_path.strip_prefix(&root).unwrap());
        entry.id = format!("{}#html:{start}", entry.file_path.display());
    }
    db.save_entries(&saved).unwrap();
    let chapter = id_of(&saved, "Chapter text");
    assert!(db
        .save_translation(&chapter, "Texto del capitulo", "manual")
        .await
        .unwrap());
    // The first time replaces the saved file path, so the second one cannot use it.
    for _ in 0..2 {
        let stats = db.merge_entries(&extract(&root)).unwrap();
        assert_eq!((stats.added, stats.removed), (0, 0));
        assert_eq!(stats.preserved_translations, 1);
    }
    let row = db.get_entry(&chapter).unwrap().unwrap();
    assert_eq!(row.source, "Chapter text");
    assert_eq!(row.translation.as_deref(), Some("Texto del capitulo"));
}

/// An extraction that could not read every page kept the rows of an old path
/// beside new ones for the same page.
#[tokio::test]
async fn of_two_rows_for_one_text_the_translated_one_is_kept() {
    for translated in [0, 1] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        write_game(&root);
        let entry = extract(&root)
            .into_iter()
            .find(|entry| entry.source == "Welcome home")
            .unwrap();
        let start = entry.metadata["html_start"].as_u64().unwrap();
        let rows: Vec<_> = ["/", "\\"]
            .iter()
            .map(|slash| {
                let mut row = entry.clone();
                row.id = format!("{}{slash}index.html#html:{start}", root.display());
                row
            })
            .collect();
        let db = Database::open(&temp.path().join("project.db")).unwrap();
        db.save_entries(&rows).unwrap();
        assert!(db
            .save_translation(&rows[translated].id, "Bienvenido a casa", "manual")
            .await
            .unwrap());
        let stats = db.merge_entries(&extract(&root)).unwrap();
        assert_eq!(stats.lost_translations, 0, "{translated}");
        let row = db.get_entry(&rows[translated].id).unwrap().unwrap();
        assert_eq!(row.translation.as_deref(), Some("Bienvenido a casa"));
    }
}

#[tokio::test]
async fn a_page_removed_from_the_game_does_not_lend_its_rows_to_another_page() {
    for (older_version, moved) in [(true, false), (true, true), (false, false), (false, true)] {
        removed_page(older_version, moved).await;
    }
}

async fn removed_page(older_version: bool, moved: bool) {
    let temp = tempfile::tempdir().unwrap();
    let mut root = temp.path().join("game");
    write_game(&root);
    let db = Database::open(&temp.path().join("project.db")).unwrap();
    let mut saved = if older_version {
        saved_by_an_older_version(&root)
    } else {
        extract(&root)
    };
    // The other page has rows that the project does not know yet.
    saved.retain(|entry| entry.source != "Welcome home");
    db.save_entries(&saved).unwrap();
    let chapter = id_of(&saved, "Chapter text");
    assert!(db
        .save_translation(&chapter, "Texto del capitulo", "manual")
        .await
        .unwrap());

    fs::remove_file(root.join("pages/index.html")).unwrap();
    if moved {
        let place = temp.path().join("moved");
        fs::rename(&root, &place).unwrap();
        root = place;
    }
    let stats = db.merge_entries(&extract(&root)).unwrap();
    assert_eq!((stats.added, stats.removed), (1, 1));
    assert!(db.get_entry(&chapter).unwrap().is_none());
    assert!(db
        .get_entries(&EntryFilter::default())
        .unwrap()
        .iter()
        .all(|row| row.translation.is_none()));
}
