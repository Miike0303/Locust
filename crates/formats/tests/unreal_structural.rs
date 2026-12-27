//! Structural Unreal LocRes identity, conventional PAK priority, and
//! seek-based classic index reads. Tests are not executed in this snapshot.

use locust_core::extraction::FormatPlugin;
use locust_core::models::StringEntry;
use locust_formats::unreal::UnrealPlugin;
use locust_formats::unreal_locres::{
    str_crc32_ue, LocresFile, LocresNamespace, LocresString, LocresVersion,
};
use locust_formats::unreal_pak::{
    payload_offset, read_footer, read_index, read_index_from_reader, read_uncompressed_payload,
    write_pak, write_pak_marked_compressed, PakWriteFile, DEFAULT_MOUNT_POINT, PAK_MAGIC,
};
use std::fs::{self, File};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn locres(ns: &str, pairs: &[(&str, &str)]) -> LocresFile {
    LocresFile {
        version: LocresVersion::Compact,
        namespaces: vec![LocresNamespace {
            name: ns.into(),
            name_hash: 0,
            strings: pairs
                .iter()
                .map(|(key, value)| LocresString {
                    key: (*key).into(),
                    value: (*value).into(),
                    source_string_hash: str_crc32_ue(value),
                    key_hash: 0,
                })
                .collect(),
        }],
    }
}

fn inner(culture: &str, target: &str) -> String {
    format!("TestGame/Content/Localization/{target}/{culture}/{target}.locres")
}

fn write_pak_named(dir: &Path, file_name: &str, files: &[(&str, LocresFile)]) -> PathBuf {
    write_pak_named_with(dir, file_name, DEFAULT_MOUNT_POINT, files, false)
}

fn write_pak_named_with(
    dir: &Path,
    file_name: &str,
    mount: &str,
    files: &[(&str, LocresFile)],
    compressed: bool,
) -> PathBuf {
    let paks = dir.join("TestGame").join("Content").join("Paks");
    fs::create_dir_all(&paks).unwrap();
    let write_files: Vec<PakWriteFile> = files
        .iter()
        .map(|(name, file)| PakWriteFile {
            name: (*name).into(),
            data: file.serialize().unwrap(),
        })
        .collect();
    let bytes = if compressed {
        write_pak_marked_compressed(mount, 8, &write_files, file_name).unwrap()
    } else {
        write_pak(mount, 8, &write_files, file_name).unwrap()
    };
    let path = paks.join(file_name);
    fs::write(&path, bytes).unwrap();
    path
}

fn greeting_of(entries: &[StringEntry]) -> Vec<String> {
    let mut hits: Vec<String> = entries
        .iter()
        .filter(|e| e.metadata.get("locres_key").and_then(|v| v.as_str()) == Some("Greeting"))
        .map(|e| e.source.clone())
        .collect();
    hits.sort();
    hits
}

fn ids_for_key(entries: &[StringEntry], key: &str) -> Vec<String> {
    let mut ids: Vec<String> = entries
        .iter()
        .filter(|e| e.metadata.get("locres_key").and_then(|v| v.as_str()) == Some(key))
        .map(|e| e.id.clone())
        .collect();
    ids.sort();
    ids
}

struct ReadCounter<R> {
    inner: R,
    bytes_read: usize,
}

impl<R: Read> Read for ReadCounter<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read += n;
        Ok(n)
    }
}

impl<R: Seek> Seek for ReadCounter<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn write_gapped_pak(path: &Path, gap: u64, files: &[PakWriteFile]) -> u64 {
    let compact = write_pak(DEFAULT_MOUNT_POINT, 8, files, "gapped.pak").unwrap();
    let footer = read_footer(&compact, "gapped.pak").unwrap();
    let data_end = footer.index_offset;
    let mut tail = compact[data_end as usize..].to_vec();
    let new_index = data_end + gap;
    let magic = PAK_MAGIC.to_le_bytes();
    let magic_pos = tail.windows(4).rposition(|w| w == magic).unwrap();
    tail[magic_pos + 8..magic_pos + 16].copy_from_slice(&new_index.to_le_bytes());
    let mut f = File::create(path).unwrap();
    f.write_all(&compact[..data_end as usize]).unwrap();
    f.seek(SeekFrom::Start(new_index)).unwrap();
    f.write_all(&tail).unwrap();
    f.metadata().unwrap().len()
}

#[test]
fn base_patch_and_generated_override_by_resource() {
    let dir = tempfile::tempdir().unwrap();
    let en = inner("en", "Game");
    write_pak_named(
        dir.path(),
        "Game.pak",
        &[(
            en.as_str(),
            locres("Dialog", &[("Greeting", "Hello"), ("Farewell", "Bye")]),
        )],
    );
    write_pak_named(
        dir.path(),
        "Game_P.pak",
        &[(
            en.as_str(),
            locres("Dialog", &[("Greeting", "Hello patch")]),
        )],
    );
    write_pak_named(
        dir.path(),
        "Game_zLOCUST_9999_P.pak",
        &[(
            en.as_str(),
            locres("Dialog", &[("Greeting", "Hola generado")]),
        )],
    );

    let plugin = UnrealPlugin::new();
    let entries = plugin.extract(dir.path()).unwrap();
    assert_eq!(
        greeting_of(&entries),
        vec!["Hola generado".to_string()],
        "LOCUST patch must replace the whole resource, got {:?}",
        entries
            .iter()
            .map(|e| (e.id.as_str(), e.source.as_str()))
            .collect::<Vec<_>>()
    );
    assert!(
        entries
            .iter()
            .all(|e| e.source != "Bye" && e.source != "Hello" && e.source != "Hello patch"),
        "superseded resource keys must not mix into the winner"
    );
}

#[test]
fn one_unreadable_resource_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let (game, menu) = (inner("en", "Game"), inner("en", "Menu"));
    let pak = |name: &str, files: &[(&str, &str)]| {
        let files: Vec<_> = files
            .iter()
            .map(|(name, greeting)| PakWriteFile {
                name: name.to_string(),
                data: if greeting.is_empty() {
                    b"not a locres".to_vec()
                } else {
                    let file = locres("Dialog", &[("Greeting", greeting)]);
                    file.serialize().unwrap()
                },
            })
            .collect();
        let bytes = write_pak(DEFAULT_MOUNT_POINT, 8, &files, name).unwrap();
        fs::write(dir.path().join(name), bytes).unwrap();
    };
    let plugin = UnrealPlugin::new();
    pak("Game.pak", &[(&game, ""), (&menu, "Hello")]);
    let found = plugin.extract_with_diagnostics(dir.path()).unwrap();
    assert_eq!(greeting_of(&found.entries), ["Hello"]);
    assert!(!found.complete, "saved rows of the unread file must stay");
    assert_eq!(found.warnings.len(), 1, "{:?}", found.warnings);
    assert!(found.warnings[0].contains("Game.locres"));

    // The texts of an older copy could be written over an unread update.
    pak("Game.pak", &[(&game, "Old"), (&menu, "Hello")]);
    pak("Game_P.pak", &[(&game, "")]);
    let error = plugin.extract(dir.path()).unwrap_err().to_string();
    assert!(error.contains("superseded"), "{error}");

    fs::remove_file(dir.path().join("Game.pak")).unwrap();
    let error = plugin.extract(dir.path()).unwrap_err().to_string();
    assert!(error.contains("Game.locres"), "{error}");
}

#[test]
fn one_unreadable_file_does_not_hide_the_texts_of_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let (game, menu) = (inner("en", "Game"), inner("en", "Menu"));
    let greeting = |text: &str| locres("Dialog", &[("Greeting", text)]);
    write_pak_named(dir.path(), "Game.pak", &[(&game, greeting("Hello"))]);
    let locked = write_pak_named(dir.path(), "Locked.pak", &[(&menu, greeting("Secret"))]);
    let mut bytes = fs::read(&locked).unwrap();
    let footer = read_footer(&bytes, "Locked.pak").unwrap();
    bytes[footer.magic_offset - 1] = 1;
    fs::write(&locked, &bytes).unwrap();
    bytes.truncate(bytes.len() / 2);
    fs::write(locked.with_file_name("Cut.pak"), &bytes).unwrap();
    let loose = dir.path().join(inner("en", "Extra"));
    fs::create_dir_all(loose.parent().unwrap()).unwrap();
    let extra = greeting("Half of this file is missing")
        .serialize()
        .unwrap();
    fs::write(&loose, &extra[..extra.len() / 2]).unwrap();

    let plugin = UnrealPlugin::new();
    let found = plugin.extract_with_diagnostics(dir.path()).unwrap();
    assert_eq!(greeting_of(&found.entries), ["Hello"]);
    assert!(!found.complete, "saved rows of the unread files must stay");
    let warnings = found.warnings.join("\n");
    for name in ["Locked.pak", "Cut.pak", "Extra.locres"] {
        assert!(warnings.contains(name), "{warnings}");
    }
    assert!(plugin.extract(&loose).is_err(), "nothing else was selected");
}

#[test]
fn an_unreadable_update_does_not_offer_the_older_texts_instead_of_the_others() {
    let game = inner("en", "Game");
    let greeting = |text: &str| locres("Dialog", &[("Greeting", text)]);
    for (change, reason) in [(-1isize, "encrypted"), (24, "SHA-1")] {
        let dir = tempfile::tempdir().unwrap();
        write_pak_named(dir.path(), "Game.pak", &[(&game, greeting("Old"))]);
        let update = write_pak_named(dir.path(), "Game_P.pak", &[(&game, greeting("New"))]);
        let mut bytes = fs::read(&update).unwrap();
        let footer = read_footer(&bytes, "Game_P.pak").unwrap();
        bytes[footer.magic_offset.checked_add_signed(change).unwrap()] ^= 1;
        fs::write(&update, &bytes).unwrap();
        let error = UnrealPlugin::new().extract(dir.path()).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn a_damaged_culture_does_not_give_its_rows_to_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for culture in ["de", "en", "ja"] {
        let path = dir.path().join(inner(culture, "Game"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = locres("Dialog", &[("Greeting", culture)]);
        fs::write(&path, file.serialize().unwrap()).unwrap();
        paths.push(path);
    }
    let plugin = UnrealPlugin::new();
    let ids = |rows: &[StringEntry]| -> Vec<_> {
        rows.iter()
            .map(|row| (row.id.clone(), row.source.clone()))
            .collect()
    };
    let before = ids(&plugin.extract(dir.path()).unwrap());
    let whole: Vec<_> = paths.iter().map(|path| fs::read(path).unwrap()).collect();

    // The plain ids belong to the last culture.
    fs::write(&paths[2], &whole[2][..whole[2].len() / 2]).unwrap();
    assert!(plugin.extract_with_diagnostics(dir.path()).is_err());
    fs::write(&paths[2], &whole[2]).unwrap();

    fs::write(&paths[0], &whole[0][..whole[0].len() / 2]).unwrap();
    let found = plugin.extract_with_diagnostics(dir.path()).unwrap();
    assert!(!found.complete);
    let after = ids(&found.entries);
    assert_eq!(after.len(), 2);
    assert!(after.iter().all(|row| before.contains(row)), "{after:?}");
}

#[test]
fn archives_without_localization_say_so() {
    let dir = tempfile::tempdir().unwrap();
    write_pak_named(
        dir.path(),
        "Game.pak",
        &[("TestGame/Content/Text.bin", locres("Dialog", &[]))],
    );
    let error = UnrealPlugin::new().extract(dir.path()).unwrap_err();
    assert!(error.to_string().contains("no .locres"), "{error}");
}

/// The paths of a patch pak as the engine resolves them.
fn pak_paths(path: &Path) -> Vec<String> {
    let index = read_index(&fs::read(path).unwrap(), "patch.pak").unwrap();
    index
        .records
        .iter()
        .map(|record| format!("{}{}", index.mount_point, record.name))
        .collect()
}

fn translate_all(plugin: &UnrealPlugin, root: &Path) -> Vec<StringEntry> {
    let mut entries = plugin.extract(root).unwrap();
    for entry in &mut entries {
        entry.translation = Some(format!("ES {}", entry.source));
    }
    entries
}

/// UnrealPak mounts a pak at the deepest folder that all its files share.
#[test]
fn a_patch_for_a_deep_mount_point_overrides_the_same_path() {
    for (mount, name) in [
        (
            "../../../",
            "TestGame/Content/Localization/Game/en/Game.locres",
        ),
        (
            "../../../TestGame/Content/",
            "Localization/Game/en/Game.locres",
        ),
        (
            "../../../TestGame/Content/Localization/Game/en/",
            "Game.locres",
        ),
        (
            "../../",
            "../TestGame/Content/Localization/Game/en/Game.locres",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let base = write_pak_named_with(
            dir.path(),
            "Game.pak",
            mount,
            &[(name, locres("Dialog", &[("Greeting", "Hello")]))],
            false,
        );
        let plugin = UnrealPlugin::new();
        let entries = translate_all(&plugin, dir.path());
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!(report.strings_written, 1);
        assert_eq!(pak_paths(&report.files_written[0]), pak_paths(&base));
        let shown = plugin.extract(dir.path()).unwrap();
        assert_eq!(greeting_of(&shown), ["ES Hello"], "{mount}");
    }
}

/// `Game.pak` and `Game_P.pak` are both overridden by `Game_zLOCUST_9999_P.pak`.
#[test]
fn base_and_patch_paks_share_one_translated_patch() {
    let dir = tempfile::tempdir().unwrap();
    write_pak_named(
        dir.path(),
        "Game.pak",
        &[
            (
                inner("en", "Game").as_str(),
                locres("Dialog", &[("Greeting", "Hello")]),
            ),
            (
                inner("en", "Menu").as_str(),
                locres("Menu", &[("Greeting", "Welcome")]),
            ),
        ],
    );
    write_pak_named_with(
        dir.path(),
        "Game_P.pak",
        "../../../TestGame/Content/Localization/",
        &[
            (
                "Game/en/Game.locres",
                locres("Dialog", &[("Greeting", "Hello patch")]),
            ),
            (
                "Extra/en/Extra.locres",
                locres("Extra", &[("Greeting", "New quest")]),
            ),
        ],
        false,
    );
    let plugin = UnrealPlugin::new();
    let mut entries = translate_all(&plugin, dir.path());
    let report = plugin.inject(dir.path(), &entries).unwrap();
    assert_eq!((report.strings_written, report.files_modified), (3, 1));
    assert_eq!(report.files_written.len(), 1);
    assert_eq!(
        greeting_of(&plugin.extract(dir.path()).unwrap()),
        ["ES Hello patch", "ES New quest", "ES Welcome"]
    );

    // The shared patch goes away only when no source pak needs it any more.
    entries.sort_by(|a, b| a.source.cmp(&b.source));
    entries[0].translation = Some(entries[0].source.clone());
    entries[1].translation = Some(entries[1].source.clone());
    plugin.inject(dir.path(), &entries).unwrap();
    assert_eq!(
        greeting_of(&plugin.extract(dir.path()).unwrap()),
        ["ES Welcome", "Hello patch", "New quest"]
    );
    entries[2].translation = Some(entries[2].source.clone());
    plugin.inject(dir.path(), &entries).unwrap();
    assert!(!report.files_written[0].exists());
}

#[test]
fn shuffled_creation_order_does_not_change_winner() {
    let dir = tempfile::tempdir().unwrap();
    let en = inner("en", "Game");
    write_pak_named(
        dir.path(),
        "Game_zLOCUST_9999_P.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "Hola")]))],
    );
    write_pak_named(
        dir.path(),
        "Game.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "Hello")]))],
    );
    write_pak_named(
        dir.path(),
        "Game_P.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "Patched")]))],
    );

    let plugin = UnrealPlugin::new();
    let entries = plugin.extract(dir.path()).unwrap();
    assert_eq!(greeting_of(&entries), vec!["Hola".to_string()]);
}

#[test]
fn two_cultures_same_key_stay_separate() {
    let dir = tempfile::tempdir().unwrap();
    write_pak_named(
        dir.path(),
        "Game.pak",
        &[
            (
                inner("en", "Game").as_str(),
                locres("Dialog", &[("Greeting", "Hello")]),
            ),
            (
                inner("es", "Game").as_str(),
                locres("Dialog", &[("Greeting", "Hola")]),
            ),
        ],
    );
    let plugin = UnrealPlugin::new();
    let entries = plugin.extract(dir.path()).unwrap();
    let ids = ids_for_key(&entries, "Greeting");
    assert_eq!(ids.len(), 2, "ids={ids:?}");
    assert!(ids.iter().any(|id| id.contains("/en/")), "{ids:?}");
    assert!(ids.iter().any(|id| id.contains("/es/")), "{ids:?}");
    assert_ne!(ids[0], ids[1]);
    let cultures: Vec<_> = entries
        .iter()
        .filter_map(|e| {
            e.metadata
                .get("locres_culture")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .collect();
    assert!(cultures.contains(&"en".to_string()));
    assert!(cultures.contains(&"es".to_string()));
}

#[test]
fn same_key_different_resource_is_not_deduped() {
    let dir = tempfile::tempdir().unwrap();
    write_pak_named(
        dir.path(),
        "Game.pak",
        &[
            (
                inner("en", "Game").as_str(),
                locres("Dialog", &[("Greeting", "Hello")]),
            ),
            (
                inner("en", "Engine").as_str(),
                locres("Dialog", &[("Greeting", "Hello")]),
            ),
        ],
    );
    let plugin = UnrealPlugin::new();
    let entries = plugin.extract(dir.path()).unwrap();
    let ids = ids_for_key(&entries, "Greeting");
    assert_eq!(
        ids.len(),
        2,
        "same text must stay distinct by virtual path: {ids:?}"
    );
    assert!(ids.iter().any(|id| id.contains("/Game/")));
    assert!(ids.iter().any(|id| id.contains("/Engine/")));
}

#[test]
fn extract_rejects_encrypted_index_and_sha1_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_pak_named(
        dir.path(),
        "Game.pak",
        &[(
            inner("en", "Game").as_str(),
            locres("Dialog", &[("Greeting", "Hello")]),
        )],
    );
    let plugin = UnrealPlugin::new();

    let mut encrypted = fs::read(&path).unwrap();
    let footer = read_footer(&encrypted, "Game.pak").unwrap();
    encrypted[footer.magic_offset - 1] = 1;
    fs::write(&path, &encrypted).unwrap();
    let err = plugin.extract(dir.path()).unwrap_err();
    assert!(err.to_string().contains("encrypted"), "{err}");

    fs::write(
        &path,
        write_pak(
            DEFAULT_MOUNT_POINT,
            8,
            &[PakWriteFile {
                name: inner("en", "Game"),
                data: locres("Dialog", &[("Greeting", "Hello")])
                    .serialize()
                    .unwrap(),
            }],
            "Game.pak",
        )
        .unwrap(),
    )
    .unwrap();
    let mut bad_hash = fs::read(&path).unwrap();
    let footer = read_footer(&bad_hash, "Game.pak").unwrap();
    bad_hash[footer.magic_offset + 24] ^= 0xFF;
    fs::write(&path, &bad_hash).unwrap();
    let err = plugin.extract(dir.path()).unwrap_err();
    assert!(err.to_string().contains("SHA-1"), "{err}");
}

#[test]
fn extract_rejects_index_offset_past_eof() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_pak_named(
        dir.path(),
        "Game.pak",
        &[(
            inner("en", "Game").as_str(),
            locres("Dialog", &[("Greeting", "Hello")]),
        )],
    );
    let mut bytes = fs::read(&path).unwrap();
    let footer = read_footer(&bytes, "Game.pak").unwrap();
    let huge = (bytes.len() as u64 + 1_000_000).to_le_bytes();
    bytes[footer.magic_offset + 8..footer.magic_offset + 16].copy_from_slice(&huge);
    fs::write(&path, &bytes).unwrap();
    let plugin = UnrealPlugin::new();
    let err = plugin.extract(dir.path()).unwrap_err();
    assert!(
        err.to_string().contains("past EOF") || err.to_string().contains("index"),
        "{err}"
    );
}

#[test]
fn extract_rejects_forged_v9_footer_without_heuristic_slurp() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_pak_named(
        dir.path(),
        "Game.pak",
        &[(
            inner("en", "Game").as_str(),
            locres("Dialog", &[("Greeting", "Hello")]),
        )],
    );
    let mut bytes = fs::read(&path).unwrap();
    let footer = read_footer(&bytes, "Game.pak").unwrap();
    bytes[footer.magic_offset + 4..footer.magic_offset + 8].copy_from_slice(&9u32.to_le_bytes());
    fs::write(&path, &bytes).unwrap();
    let plugin = UnrealPlugin::new();
    let err = plugin.extract(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("invalid frozen-index flag") || msg.contains("unsupported"),
        "{msg}"
    );
}

#[test]
fn bounded_sparse_index_read_does_not_slurp_the_gap() {
    let dir = tempfile::tempdir().unwrap();
    let paks = dir.path().join("TestGame").join("Content").join("Paks");
    fs::create_dir_all(&paks).unwrap();
    let loc = locres("Dialog", &[("Greeting", "Sparse hello")]);
    let files = [PakWriteFile {
        name: inner("en", "Game"),
        data: loc.serialize().unwrap(),
    }];
    let pak_path = paks.join("Game.pak");
    let gap = 4 * 1024 * 1024;
    let file_len = write_gapped_pak(&pak_path, gap, &files);
    assert!(file_len > gap);

    let file = File::open(&pak_path).unwrap();
    let mut reader = ReadCounter {
        inner: file,
        bytes_read: 0,
    };
    let index = read_index_from_reader(&mut reader, file_len, "gapped.pak").unwrap();
    assert_eq!(index.records.len(), 1);
    let rec = &index.records[0];
    let payload = read_uncompressed_payload(
        &mut reader,
        rec,
        index.footer.version,
        file_len,
        "gapped.pak",
    )
    .unwrap();
    let parsed = LocresFile::parse(&payload, "sparse").unwrap();
    assert!(parsed
        .iter_entries()
        .any(|(_, _, v, _)| v == "Sparse hello"));
    assert!(
        reader.bytes_read as u64 + 64 * 1024 < file_len,
        "expected a sparse index/payload read, read {} of {file_len}",
        reader.bytes_read
    );

    let plugin = UnrealPlugin::new();
    let entries = plugin.extract(dir.path()).unwrap();
    assert_eq!(greeting_of(&entries), vec!["Sparse hello".to_string()]);
}

#[test]
fn inject_roundtrip_combined_extract_shows_translated_values() {
    let dir = tempfile::tempdir().unwrap();
    let en = inner("en", "Game");
    let base = write_pak_named(
        dir.path(),
        "Game.pak",
        &[(
            en.as_str(),
            locres("Dialog", &[("Greeting", "Hello traveler")]),
        )],
    );

    let plugin = UnrealPlugin::new();
    let mut entries = plugin.extract(dir.path()).unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.id.contains("Game.locres#Dialog/Greeting")),
        "virtual path identity, got {:?}",
        entries.iter().map(|e| &e.id).collect::<Vec<_>>()
    );
    for e in &mut entries {
        if e.source == "Hello traveler" {
            e.translation = Some("Hola viajero".into());
        }
    }
    let report = plugin.inject(dir.path(), &entries).unwrap();
    assert!(report.strings_written >= 1, "{report:?}");
    let patch = dir
        .path()
        .join("TestGame")
        .join("Content")
        .join("Paks")
        .join("Game_zLOCUST_9999_P.pak");
    assert!(patch.is_file(), "missing {}", patch.display());
    assert!(!fs::read(&base).unwrap().is_empty());

    let again = plugin.extract(dir.path()).unwrap();
    assert_eq!(
        greeting_of(&again),
        vec!["Hola viajero".to_string()],
        "combined reextract must expose the generated translation"
    );

    let patch_bytes = fs::read(&patch).unwrap();
    let idx = read_index(&patch_bytes, "patch").unwrap();
    assert_eq!(idx.records.len(), 1);
    let rec = &idx.records[0];
    let poff = payload_offset(rec, idx.footer.version) as usize;
    let payload = &patch_bytes[poff..poff + rec.size as usize];
    let parsed = LocresFile::parse(payload, "patch-locres").unwrap();
    assert!(parsed
        .iter_entries()
        .any(|(_, _, v, _)| v.contains("Hola viajero")));
}

#[test]
fn numbered_patch_suffix_beats_bare_p() {
    let dir = tempfile::tempdir().unwrap();
    let en = inner("en", "Game");
    write_pak_named(
        dir.path(),
        "Game_P.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "P0")]))],
    );
    write_pak_named(
        dir.path(),
        "Game_P2.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "P2")]))],
    );
    let plugin = UnrealPlugin::new();
    let entries = plugin.extract(dir.path()).unwrap();
    assert_eq!(greeting_of(&entries), vec!["P2".to_string()]);
}

#[test]
fn seek_index_matches_slice_on_cursor() {
    let files = [PakWriteFile {
        name: inner("en", "Game"),
        data: locres("Dialog", &[("Greeting", "Hello")])
            .serialize()
            .unwrap(),
    }];
    let bytes = write_pak(DEFAULT_MOUNT_POINT, 3, &files, "t.pak").unwrap();
    let mut cursor = Cursor::new(bytes.as_slice());
    let from_reader = read_index_from_reader(&mut cursor, bytes.len() as u64, "t.pak").unwrap();
    let from_slice = read_index(&bytes, "t.pak").unwrap();
    assert_eq!(from_reader.records.len(), from_slice.records.len());
    assert_eq!(from_reader.records[0].name, from_slice.records[0].name);
}

#[test]
fn conventional_n_p_suffix_is_numeric_not_lexical() {
    let dir = tempfile::tempdir().unwrap();
    let en = inner("en", "Game");
    write_pak_named(
        dir.path(),
        "Game_2_P.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "from-2")]))],
    );
    write_pak_named(
        dir.path(),
        "Game_10_P.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "from-10")]))],
    );
    write_pak_named(
        dir.path(),
        "Game_1_P.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "from-1")]))],
    );
    let plugin = UnrealPlugin::new();
    let entries = plugin.extract(dir.path()).unwrap();
    assert_eq!(
        greeting_of(&entries),
        vec!["from-10".to_string()],
        "Game_10_P must beat Game_2_P; lexical 10<2 would pick from-2"
    );
}

#[test]
fn compressed_overlay_does_not_return_stale_base() {
    let dir = tempfile::tempdir().unwrap();
    let en = inner("en", "Game");
    write_pak_named(
        dir.path(),
        "Game.pak",
        &[(en.as_str(), locres("Dialog", &[("Greeting", "Hello base")]))],
    );
    write_pak_named_with(
        dir.path(),
        "Game_P.pak",
        DEFAULT_MOUNT_POINT,
        &[(
            en.as_str(),
            locres("Dialog", &[("Greeting", "Hello compressed overlay")]),
        )],
        true,
    );
    let plugin = UnrealPlugin::new();
    let err = plugin.extract(dir.path()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("compressed") || msg.contains("unreadable"),
        "{msg}"
    );
    assert!(!msg.is_empty(), "must not succeed with stale base Greeting");
}

#[test]
fn uncompressed_overlay_still_wins_over_compressed_base() {
    let dir = tempfile::tempdir().unwrap();
    let en = inner("en", "Game");
    write_pak_named_with(
        dir.path(),
        "Game.pak",
        DEFAULT_MOUNT_POINT,
        &[(en.as_str(), locres("Dialog", &[("Greeting", "Hello base")]))],
        true,
    );
    write_pak_named(
        dir.path(),
        "Game_P.pak",
        &[(
            en.as_str(),
            locres("Dialog", &[("Greeting", "Hello patch")]),
        )],
    );
    let plugin = UnrealPlugin::new();
    let entries = plugin.extract(dir.path()).unwrap();
    assert_eq!(greeting_of(&entries), vec!["Hello patch".to_string()]);
}

#[test]
fn alias_mount_name_splits_dedupe_to_one_resource() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = UnrealPlugin::new();
    write_pak_named_with(
        dir.path(),
        "Game.pak",
        "../../../",
        &[(
            "TestGame/Content/Localization/Game/en/Game.locres",
            locres("Dialog", &[("Greeting", "Hello")]),
        )],
        false,
    );
    write_pak_named_with(
        dir.path(),
        "Game_P.pak",
        "../../",
        &[(
            "../TestGame/Content/./Localization/Game/en/Game.locres",
            locres("Dialog", &[("Greeting", "Hello patch")]),
        )],
        false,
    );
    let entries = plugin.extract(dir.path()).unwrap();
    let greetings = greeting_of(&entries);
    assert_eq!(
        greetings,
        vec!["Hello patch".to_string()],
        "aliases must be one resource, overlay wins: {greetings:?}"
    );
    let ids: Vec<_> = entries.iter().map(|entry| &entry.id).collect();
    assert_eq!(ids.len(), 1, "alias split must not duplicate ids: {ids:?}");
}

/// An index of 36 MiB: about 200,000 files with paths of usual length.
#[test]
fn the_index_of_a_big_game_is_read() {
    let files: Vec<_> = (0..9_500)
        .map(|i| PakWriteFile {
            name: format!("Game/{i}{}.uasset", "x".repeat(4_000)),
            data: Vec::new(),
        })
        .collect();
    let pak = write_pak("../../../", 8, &files, "big.pak").unwrap();
    let mut reader = Cursor::new(&pak);
    let index = read_index_from_reader(&mut reader, pak.len() as u64, "big.pak");
    assert_eq!(index.unwrap().records.len(), files.len());
}
