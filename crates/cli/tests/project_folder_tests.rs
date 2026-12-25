//! A project knows its folder, its format and its language.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;
use locust_core::database::{Database, EntryFilter};

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new(file: &str, text: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("games/Hero").join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn cli_in(&self, folder: &str, args: &[&str]) -> Output {
        Command::cargo_bin("locust")
            .unwrap()
            .current_dir(self.path(folder))
            .env("LOCUST_DATA_DIR", self.path("profile"))
            .env("LOCUST_BACKUP_ROOT", self.path("backups"))
            .args(args)
            .output()
            .unwrap()
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.cli_in(".", args)
    }

    fn translate(&self, project: &str, target: &str) -> Output {
        self.cli(&["translate", project, "-p", "mock", "-s", "en", "-t", target])
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn succeeds(output: Output) -> Output {
    assert!(output.status.success(), "{}", stderr(&output));
    output
}

fn translations(project: &Path) -> Vec<Option<String>> {
    let db = Database::open(project).unwrap();
    let rows = db.get_entries(&EntryFilter::default()).unwrap();
    rows.into_iter().map(|row| row.translation).collect()
}

const SCRIPT: &str = "label start:\n    e \"Hello there!\"\n    e \"See you soon.\"\n";

#[test]
fn a_project_extracted_with_a_relative_path_is_injected_from_any_folder() {
    let fixture = Fixture::new("game/script.rpy", SCRIPT);
    succeeds(fixture.cli_in("games", &["extract", "Hero", "-o", "hero.db"]));
    let project = ["hero.db", "-p", "mock", "-s", "en", "-t", "es"];
    let file = ["--file", "Hero/game/script.rpy"];
    succeeds(fixture.cli_in("games", &[&["translate"], &project[..], &file].concat()));
    let export = ["export", "hero.db", "-f", "po", "-l", "es", "-o", "es.po"];
    succeeds(fixture.cli_in("games", &[&export[..], &file].concat()));
    succeeds(fixture.cli(&[
        "inject",
        "games/Hero",
        "-P",
        "games/hero.db",
        "--direct",
        "-l",
        "es",
    ]));
    let script = fs::read_to_string(fixture.path("games/Hero/game/script.rpy")).unwrap();
    assert_eq!(script.matches("[MOCK:es]").count(), 2, "{script}");
}

/// Older versions saved the path as it was typed, and Unity finds its rows by it.
#[test]
fn a_unity_project_with_relative_paths_keeps_its_translations() {
    for (typed, identified) in [
        ("resources.assets", true),
        ("../Hero_Data/resources.assets", true),
        // Projects of 0.2.0.
        ("resources.assets", false),
    ] {
        let fixture = Fixture::new("Hero_Data/level0", "");
        let folder = "games/Hero/Hero_Data";
        let asset = include_bytes!("fixtures/textmesh.assets");
        fs::write(fixture.path(folder).join("resources.assets"), asset).unwrap();
        let project = fixture.path("games/Hero/hero.db");
        let extract = || succeeds(fixture.cli_in(folder, &["extract", typed, "-o", "../hero.db"]));
        let rows = || {
            let db = Database::open(&project).unwrap();
            db.get_entries(&EntryFilter::default()).unwrap()
        };
        extract();
        let mut saved = rows();
        assert_eq!(saved.len(), 1);
        // As if the folder had another name, which hides that both are one file.
        let short = typed.replace("_Data", "");
        assert!(saved[0].file_path.is_absolute());
        saved[0].file_path = typed.into();
        let identity = saved[0].metadata.get_mut("unity_identity").unwrap();
        identity["physical_path"] = short.into();
        if !identified {
            saved[0].metadata.remove("unity_identity");
        }
        saved[0].translation = Some("Bienvenido".into());
        let db = Database::open(&project).unwrap();
        db.save_entries(&saved).unwrap();
        drop(db);

        extract();
        let updated = rows();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].translation.as_deref(), Some("Bienvenido"));
        assert!(updated[0].file_path.is_absolute());
    }
}

/// Pages are found by their folder, also from inside the game.
#[test]
fn an_html_project_extracted_from_the_folder_above_keeps_its_translations() {
    let page = |text: &str| format!("<html><body><p>{text}</p></body></html>");
    let fixture = Fixture::new("index.html", &page("Hello there!"));
    let second = fixture.path("games/Hero/second.html");
    fs::write(second, page("See you soon.")).unwrap();
    succeeds(fixture.cli_in("games", &["extract", "Hero", "-o", "hero.db"]));
    let project = fixture.path("games/hero.db");
    // Older versions had the page as it was typed in both.
    let db = rusqlite::Connection::open(&project).unwrap();
    let changed = db.execute(
        "UPDATE strings SET id = 'Hero/' || id,
             file_path = 'Hero/' || substr(id, 1, instr(id, '#') - 1)",
        [],
    );
    assert_eq!(changed.unwrap(), 2);
    drop(db);
    succeeds(fixture.translate("games/hero.db", "es"));

    succeeds(fixture.cli_in("games/Hero", &["extract", ".", "-o", "../hero.db"]));
    let texts = translations(&project);
    assert_eq!(texts.len(), 2);
    assert!(texts.iter().all(Option::is_some), "{texts:?}");
}

/// The folder looks like a TyranoBuilder game, whose detection comes first.
#[test]
fn injection_uses_the_format_of_the_extraction() {
    for direct in [true, false] {
        let fixture = Fixture::new(
            "data/scenario/first.ks",
            "*start\nHello there, traveller.\nSee you soon, my friend.\n",
        );
        succeeds(fixture.cli(&["extract", "games/Hero", "-f", "kirikiri", "-o", "hero.db"]));
        succeeds(fixture.translate("hero.db", "es"));
        // The mark that the mock provider writes, [MOCK:es], is a tag for this engine.
        let db = rusqlite::Connection::open(fixture.path("hero.db")).unwrap();
        db.execute("UPDATE strings SET translation = 'Hola.'", [])
            .unwrap();
        drop(db);
        let output = if direct {
            &["--direct", "-l", "es"][..]
        } else {
            &["-l", "es", "-o", "copies"]
        };
        succeeds(fixture.cli(&[&["inject", "games/Hero", "-P", "hero.db"], output].concat()));
        let project = Database::open(&fixture.path("hero.db")).unwrap();
        let recording = project.get_injection(Some("es")).unwrap().unwrap();
        assert!(!recording.files.is_empty(), "direct {direct}");
    }
}

#[test]
fn a_moved_game_with_a_direct_injection_is_injected_and_packed_again() {
    let fixture = Fixture::new("game/script.rpy", SCRIPT);
    succeeds(fixture.cli(&["extract", "games/Hero", "-o", "hero.db"]));
    succeeds(fixture.translate("hero.db", "es"));
    let inject = |game: &str| {
        succeeds(fixture.cli(&["inject", game, "-P", "hero.db", "--direct", "-l", "es"]))
    };
    inject("games/Hero");
    fs::rename(fixture.path("games/Hero"), fixture.path("Hero moved")).unwrap();

    inject("Hero moved");
    succeeds(fixture.cli(&[
        "patch",
        "Hero moved",
        "-P",
        "hero.db",
        "-l",
        "es",
        "-o",
        "es.zip",
    ]));
    assert!(fixture.path("es.zip").is_file());
}

#[test]
fn a_run_into_another_language_is_refused_before_it_mixes_both() {
    let fixture = Fixture::new("game/script.rpy", SCRIPT);
    succeeds(fixture.cli(&["extract", "games/Hero", "-o", "hero.db"]));
    succeeds(fixture.translate("hero.db", "es"));
    let project = fixture.path("hero.db");
    // The new version of the game has one more text.
    let script = format!("{SCRIPT}    e \"Good night.\"\n");
    fs::write(fixture.path("games/Hero/game/script.rpy"), script).unwrap();
    succeeds(fixture.cli(&["extract", "games/Hero", "-o", "hero.db"]));
    let before = translations(&project);

    // Without `-t`, the target is English.
    for args in [&["-s", "ja"][..], &["-s", "en", "-t", "fr"]] {
        let refused = fixture.cli(&[&["translate", "hero.db", "-p", "mock"], args].concat());
        assert!(!refused.status.success());
        let message = stderr(&refused);
        assert!(message.contains("is translated into es"), "{message}");
        assert!(message.contains("-t es"), "{message}");
        assert_eq!(translations(&project), before);
    }
    // A short run into another language does not decide alone.
    let db = Database::open(&project).unwrap();
    let run = locust_core::database::TranslationRun {
        source_lang: "en".into(),
        target_lang: "fr".into(),
        strings_translated: 1,
        ..Default::default()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(db.record_translation_run(&run)).unwrap();
    drop(db);
    succeeds(fixture.translate("hero.db", "es-MX"));

    let labelled = succeeds(fixture.cli(&[
        "inject",
        "games/Hero",
        "-P",
        "hero.db",
        "-l",
        "fr",
        "-o",
        "copies",
    ]));
    assert!(stderr(&labelled).contains("translated into es-MX, not fr"));
}

#[cfg(windows)]
#[test]
fn a_game_file_open_in_another_program_is_named() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new("game/script.rpy", SCRIPT);
    fs::write(fixture.path("games/Hero/game/save.dat"), "save").unwrap();
    succeeds(fixture.cli(&["extract", "games/Hero", "-o", "hero.db"]));
    succeeds(fixture.translate("hero.db", "es"));
    let open = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(fixture.path("games/Hero/game/save.dat"))
        .unwrap();
    for output in [&["--direct"][..], &["-o", "copies"]] {
        let command = ["inject", "games/Hero", "-P", "hero.db", "-l", "es"];
        let refused = fixture.cli(&[&command[..], output].concat());
        let message = stderr(&refused);
        assert!(!refused.status.success());
        assert!(message.contains("save.dat"), "{message}");
        assert!(message.contains("Close the programs"), "{message}");
    }
    drop(open);
}

#[test]
fn a_patched_game_is_not_extracted_over_its_translations() {
    let fixture = Fixture::new("game/script.rpy", SCRIPT);
    let author = fixture.path("author/game");
    fs::create_dir_all(&author).unwrap();
    fs::write(author.join("script.rpy"), SCRIPT).unwrap();
    for (game, project) in [("author", "a.db"), ("games/Hero", "hero.db")] {
        succeeds(fixture.cli(&["extract", game, "-o", project]));
        succeeds(fixture.translate(project, "es"));
    }
    let inject = ["inject", "author", "-P", "a.db", "--direct", "-l", "es"];
    succeeds(fixture.cli(&inject));
    let pack = ["patch", "author", "-P", "a.db", "-l", "es", "-o", "es.zip"];
    succeeds(fixture.cli(&pack));
    succeeds(fixture.cli(&["apply", "games/Hero", "es.zip"]));

    let before = translations(&fixture.path("hero.db"));
    assert!(before.iter().all(Option::is_some), "{before:?}");
    let extract = ["extract", "games/Hero", "-o", "hero.db"];
    let refused = fixture.cli(&extract);
    assert!(!refused.status.success());
    let advice = stderr(&refused);
    assert!(advice.contains("patch is installed"), "{advice}");
    assert!(advice.contains("locust patch-rollback"), "{advice}");
    let preview = succeeds(fixture.cli(&[&extract[..], &["--dry-run"]].concat()));
    assert!(stderr(&preview).contains("patch is installed"));
    assert_eq!(translations(&fixture.path("hero.db")), before);

    succeeds(fixture.cli(&["patch-rollback", "games/Hero"]));
    succeeds(fixture.cli(&extract));
    assert_eq!(translations(&fixture.path("hero.db")), before);
}
