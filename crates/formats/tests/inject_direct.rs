//! Opt-in injection checks against real games. Each test copies the game
//! files it needs and the project database into temporary folders first.
//! Run one with, for example:
//! LOCUST_REAL_SUGARCUBE_COPY=<copy of the game> LOCUST_REAL_SUGARCUBE_DB=<its project database> cargo test -p locust-formats --test inject_direct test_inject_sugarcube_direct -- --ignored --nocapture
use locust_core::database::Database;
use locust_core::extraction::FormatPlugin;
use std::path::{Path, PathBuf};

#[test]
#[ignore = "requires LOCUST_REAL_SUGARCUBE_COPY pointing to an explicit game copy and LOCUST_REAL_SUGARCUBE_DB pointing to its translated database"]
fn test_inject_sugarcube_direct() {
    let game_dir = env_dir("LOCUST_REAL_SUGARCUBE_COPY");
    let scratch = tempfile::tempdir().unwrap();
    let db = open_db_copy("LOCUST_REAL_SUGARCUBE_DB", scratch.path());

    // Make a copy of just the HTML file to avoid modifying original
    let fixture = tempfile::tempdir().unwrap();
    let output_dir = fixture.path();
    std::fs::copy(
        game_dir.join("The SUP.html"),
        output_dir.join("The SUP.html"),
    )
    .unwrap();

    let mut entries = db
        .get_entries(&locust_core::database::EntryFilter::default())
        .unwrap();
    let translated = entries.iter().filter(|e| e.translation.is_some()).count();
    println!(
        "SugarCube: {} entries, {} translated",
        entries.len(),
        translated
    );

    // Rewrite file_path to the copy
    for entry in &mut entries {
        entry.file_path = output_dir.join("The SUP.html");
    }

    let plugin = locust_formats::sugarcube::SugarCubePlugin::new();
    let report = plugin.inject(output_dir, &entries).unwrap();

    println!("Files modified: {}", report.files_modified);
    println!("Strings written: {}", report.strings_written);
    println!("Strings skipped: {}", report.strings_skipped);

    println!("Output at: {}", output_dir.display());
}

#[test]
#[ignore = "requires LOCUST_REAL_RPGMAKER_XP_COPY pointing to an explicit game copy and LOCUST_REAL_RPGMAKER_XP_DB pointing to its translated database"]
fn test_inject_rpgmaker_xp_direct() {
    let game_dir = env_dir("LOCUST_REAL_RPGMAKER_XP_COPY");
    let scratch = tempfile::tempdir().unwrap();
    let db = open_db_copy("LOCUST_REAL_RPGMAKER_XP_DB", scratch.path());

    // Copy only the Data directory
    let fixture = tempfile::tempdir().unwrap();
    let output_dir = fixture.path();
    copy_dir_recursive(&game_dir.join("Data"), &output_dir.join("Data")).unwrap();

    let mut entries = db
        .get_entries(&locust_core::database::EntryFilter::default())
        .unwrap();
    let translated = entries.iter().filter(|e| e.translation.is_some()).count();
    println!(
        "RPG Maker XP: {} entries, {} translated",
        entries.len(),
        translated
    );

    // Rewrite file_paths to the copy
    for entry in &mut entries {
        let fname = entry
            .file_path
            .file_name()
            .unwrap_or_default()
            .to_os_string();
        entry.file_path = output_dir.join("Data").join(fname);
    }

    let plugin = locust_formats::rpgmaker_vxa::RpgMakerVxaPlugin::new();
    let report = plugin.inject(output_dir, &entries).unwrap();

    println!("Files modified: {}", report.files_modified);
    println!("Strings written: {}", report.strings_written);
    println!("Strings skipped: {}", report.strings_skipped);
    println!("Output at: {}", output_dir.display());
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn env_dir(name: &str) -> PathBuf {
    let path = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| {
        panic!("Set {name} to a copy of the game before running this ignored test")
    }));
    assert!(
        path.is_dir(),
        "{name} is not a directory: {}",
        path.display()
    );
    path
}

/// Opens a copy of the project database named by `name`, made in `scratch`.
/// Opening a database can write to it (write-ahead log, schema upgrades), so
/// the user's own file is never opened.
fn open_db_copy(name: &str, scratch: &Path) -> Database {
    let original = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| {
        panic!("Set {name} to the game's project database before running this ignored test")
    }));
    assert!(
        original.is_file(),
        "{name} is not a file: {}",
        original.display()
    );
    let copy = scratch.join("project.db");
    std::fs::copy(&original, &copy).unwrap();
    // Committed rows can still be in the write-ahead log.
    let mut wal = original.into_os_string();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    if wal.is_file() {
        std::fs::copy(&wal, scratch.join("project.db-wal")).unwrap();
    }
    Database::open(&copy).unwrap()
}
