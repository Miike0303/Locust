use locust_core::database::Database;
use locust_core::models::{StringEntry, StringStatus};
use rusqlite::Connection;

mod common;
use common::locust;

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, Database, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("project.db");
    let db = Database::open(&path).unwrap();
    let rows: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .map(|id| {
            let mut row = StringEntry::new(id, "Source", "story.html".into());
            row.translation = Some("old text".into());
            row
        })
        .collect();
    db.save_entries(&rows).unwrap();
    let conn = Connection::open(&path).unwrap();
    (dir, path, db, conn)
}

/// Its source changed after it was translated: rewriting a word does not make it current.
#[test]
fn replace_leaves_outdated_translations_for_review() {
    let (_dir, path, db, conn) = fixture();
    let hash = db.get_entry("b").unwrap().unwrap().source_hash();
    conn.execute(
        "UPDATE strings SET status = 'pending', metadata = json_object('locust_stale_translation',
            json_object('version', 1, 'translated_source_sha256', ?1, 'current_source_sha256', ?1))
         WHERE id = 'b'",
        [&hash],
    )
    .unwrap();
    let before = serde_json::to_value(db.get_entry("b").unwrap()).unwrap();
    let replace = |args: &[&str]| {
        let assertion = locust()
            .arg("replace")
            .arg(&path)
            .args(["--find", "old", "--replace", "new"])
            .args(args)
            .assert()
            .success();
        String::from_utf8_lossy(&assertion.get_output().stdout).into_owned()
    };
    for (args, expected) in [
        (&["--dry-run"][..], "would update 2 string(s)"),
        (&[][..], "Updated 2 string(s)"),
        (&[][..], "No matching translations"),
    ] {
        let output = replace(args);
        assert!(output.contains(expected), "{output}");
        assert!(output.contains("1 outdated"), "{output}");
    }
    assert_eq!(
        serde_json::to_value(db.get_entry("b").unwrap()).unwrap(),
        before
    );
}

#[test]
fn replace_leaves_tags_and_variables_as_they_are() {
    let (_dir, path, db, _conn) = fixture();
    let row = |id: &str, source: &str, translation: &str, status| {
        let mut row = StringEntry::new(id, source, "script.rpy".into());
        row.translation = Some(translation.into());
        row.status = status;
        row
    };
    db.save_entries(&[
        row("a", "Your name", "Tu name", StringStatus::Approved),
        row(
            "b",
            "[name], your name",
            "[name], tu name",
            StringStatus::Reviewed,
        ),
        row("c", "Hello [name]", "Hola [name]", StringStatus::Approved),
    ])
    .unwrap();
    let replace = |find: &str, with: &str, args: &[&str]| {
        let assertion = locust()
            .arg("replace")
            .arg(&path)
            .args(["--find", find, "--replace", with])
            .args(args)
            .assert()
            .success();
        String::from_utf8_lossy(&assertion.get_output().stdout).into_owned()
    };
    let output = replace("name", "nombre", &["--dry-run"]);
    assert!(
        output.contains("would update 2 string(s), 2 occurrence(s)"),
        "{output}"
    );
    assert!(output.contains("2 reviewed or approved"), "{output}");
    let output = replace("name", "nombre", &[]);
    assert!(output.contains("tags or variables of 2"), "{output}");
    let text = |id: &str| db.get_entry(id).unwrap().unwrap().translation.unwrap();
    assert_eq!(text("a"), "Tu nombre");
    assert_eq!(text("b"), "[name], tu nombre");
    assert_eq!(text("c"), "Hola [name]");
    assert_eq!(
        db.get_entry("c").unwrap().unwrap().status,
        StringStatus::Approved
    );

    // Neither does a replacement add a tag that the source lacks.
    let output = replace("Hola", "{b}Hola{/b}", &[]);
    assert!(output.contains("tags or variables of 1"), "{output}");
    assert!(!output.contains("No matching"), "{output}");
    assert_eq!(text("c"), "Hola [name]");

    // A tag that is already broken can be repaired.
    db.save_entries(&[row(
        "c",
        "Hello [name]",
        "Hola [nombre]",
        StringStatus::Translated,
    )])
    .unwrap();
    replace("[nombre]", "[name]", &[]);
    assert_eq!(text("c"), "Hola [name]");
}

#[test]
fn replace_preserves_an_edit_after_read_and_reports_conflicts() {
    let (_dir, path, db, conn) = fixture();
    // Deterministic interleaving: after the CLI reads all rows, its first write
    // simulates a desktop edit to the next row. No timing-dependent sleeps.
    conn.execute_batch("CREATE TRIGGER intervening_edit AFTER UPDATE OF translation ON strings
        WHEN NEW.id = 'a' BEGIN
        UPDATE strings SET translation = 'desktop edit', status = 'approved', provider_used = 'manual' WHERE id = 'b';
        END;").unwrap();
    let assertion = locust()
        .arg("replace")
        .arg(&path)
        .args(["--find", "old", "--replace", "new"])
        .assert()
        .success();
    let output = String::from_utf8_lossy(&assertion.get_output().stdout);
    assert_eq!(
        db.get_entry("b").unwrap().unwrap().translation.as_deref(),
        Some("desktop edit")
    );
    assert_eq!(
        db.get_entry("b").unwrap().unwrap().provider_used.as_deref(),
        Some("manual")
    );
    for id in ["a", "c"] {
        assert_eq!(
            db.get_entry(id).unwrap().unwrap().translation.as_deref(),
            Some("new text")
        );
    }
    assert!(output.contains("Updated 2 string(s)"), "{output}");
    assert!(output.contains("1 conflict(s)"), "{output}");
    assert!(
        output.contains("translation changed since it was loaded"),
        "{output}"
    );
    assert!(
        !output.contains("3 occurrence(s)"),
        "must not count skipped occurrences: {output}"
    );
}

#[test]
fn replace_reads_every_row_of_a_big_project() {
    let (_dir, path, db, conn) = fixture();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
         INSERT INTO strings (id, source, status, file_path, tags, metadata, created_at)
         SELECT printf('0%06d', n.i), 'Source', 'pending', s.file_path, s.tags, s.metadata,
                s.created_at
         FROM n, (SELECT * FROM strings WHERE id = 'a') s",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE strings SET translation = 'ÁVILA' WHERE id = 'c'",
        [],
    )
    .unwrap();
    // Letters outside ASCII are matched in Rust, over every row.
    locust()
        .arg("replace")
        .arg(&path)
        .args(["--find", "ávila", "--replace", "Toledo"])
        .assert()
        .success();
    assert_eq!(
        db.get_entry("c").unwrap().unwrap().translation.as_deref(),
        Some("Toledo")
    );
}

#[test]
fn replace_rolls_back_the_whole_batch_on_database_error() {
    let (_dir, path, db, conn) = fixture();
    conn.execute_batch(
        "CREATE TRIGGER fail_second BEFORE UPDATE OF translation ON strings
        WHEN NEW.id = 'b' BEGIN SELECT RAISE(ABORT, 'fixture failure'); END;",
    )
    .unwrap();
    locust()
        .arg("replace")
        .arg(&path)
        .args(["--find", "old", "--replace", "new"])
        .assert()
        .failure();
    for id in ["a", "b", "c"] {
        assert_eq!(
            db.get_entry(id).unwrap().unwrap().translation.as_deref(),
            Some("old text")
        );
    }
}
