use locust_core::{
    database::Database,
    export::{
        export_po, export_tmx, export_xliff, import_counts_after_batch, import_po, import_tmx,
        import_xliff, po_entries_for_batch, tmx_units_for_batch, xliff_units_for_batch,
        ImportedTranslation,
    },
    models::{StringEntry, StringStatus, STALE_TRANSLATION_METADATA_KEY},
};

#[derive(Clone, Copy)]
enum Catalog {
    Po,
    Xliff,
}

impl Catalog {
    fn export(self, entries: &[StringEntry]) -> String {
        match self {
            Self::Po => export_po(entries, "en", "es"),
            Self::Xliff => export_xliff(entries, "en", "es"),
        }
    }

    fn parse(self, content: &str) -> (Vec<ImportedTranslation>, usize) {
        match self {
            Self::Po => po_entries_for_batch(&import_po(content).unwrap()),
            Self::Xliff => xliff_units_for_batch(&import_xliff(content).unwrap()),
        }
    }

    fn clear_review(self, content: &str) -> String {
        match self {
            Self::Po => content.replace("#, fuzzy\n", ""),
            Self::Xliff => content.replace(" state=\"needs-review-translation\"", ""),
        }
    }
}

async fn catalog_line_endings_keep_source_matching_exact(format: Catalog) {
    for file_ending in ["\n", "\r\n", "\r"] {
        let db = Database::open_in_memory().unwrap();
        let entries: Vec<_> = [
            ("lf", "  First\nsecond\t "),
            ("crlf", "First\r\nsecond"),
            ("cr", "First\rsecond"),
            ("changed", "Old\nsource"),
            ("whitespace", "  Same\nsource\t "),
            ("content-ending", "Same\nsource"),
        ]
        .into_iter()
        .map(|(id, source)| {
            let mut entry = StringEntry::new(id, source, "story.json".into());
            entry.translation = Some("  Uno\r\ndos\rtres\ncuatro\t ".into());
            entry.status = StringStatus::Approved;
            entry
        })
        .collect();
        let catalog = format.export(&entries).replace('\n', file_ending);
        db.save_entries(&entries).unwrap();
        for (id, source) in [
            ("changed", "Current\nsource"),
            ("whitespace", "  Same\nsource "),
            ("content-ending", "Same\r\nsource"),
        ] {
            let mut entry = db.get_entry(id).unwrap().unwrap();
            entry.source = source.into();
            db.save_entries(&[entry]).unwrap();
        }
        let before: Vec<_> = entries
            .iter()
            .map(|entry| db.get_entry(&entry.id).unwrap().unwrap())
            .collect();
        let (updates, skipped) = format.parse(&catalog);
        assert_eq!(skipped, 0);
        assert_eq!(updates.len(), 6);
        let report = db.save_imported_translations_batch(updates).await.unwrap();
        assert_eq!(report.imported, 3, "file ending: {file_ending:?}");
        assert_eq!(report.unchanged, 3);
        assert_eq!(report.stale_sources, 3);
        assert_eq!(report.unknown_ids, 0);
        for expected in before {
            assert_eq!(
                serde_json::to_value(db.get_entry(&expected.id).unwrap().unwrap()).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }
}

#[tokio::test]
async fn xliff_line_endings_keep_source_matching_exact() {
    catalog_line_endings_keep_source_matching_exact(Catalog::Xliff).await;
}

#[tokio::test]
async fn po_line_endings_keep_source_matching_exact() {
    catalog_line_endings_keep_source_matching_exact(Catalog::Po).await;
}

fn stale_row() -> (Database, StringEntry) {
    let db = Database::open_in_memory().unwrap();
    let mut entry = StringEntry::new("story#0#message", "Hello", "story.json".into());
    entry.translation = Some("Hola".into());
    entry.status = StringStatus::Approved;
    entry.provider_used = Some("original-provider".into());
    entry.translated_at = Some("2025-01-01T00:00:00Z".parse().unwrap());
    entry.reviewed_at = Some("2025-01-02T00:00:00Z".parse().unwrap());
    entry
        .metadata
        .insert("custom".into(), serde_json::json!(42));
    db.save_entries(&[entry]).unwrap();
    let mut extracted = StringEntry::new("story#0#message", "Hello again", "story.json".into());
    extracted
        .metadata
        .insert("custom".into(), serde_json::json!(42));
    assert_eq!(
        db.merge_entries(&[extracted]).unwrap().stale_source_reset,
        1
    );
    let stale = db.get_entry("story#0#message").unwrap().unwrap();
    assert_eq!(stale.status, StringStatus::Pending);
    assert_eq!(stale.translation.as_deref(), Some("Hola"));
    assert!(stale.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
    (db, stale)
}

async fn untouched_roundtrip(format: Catalog) {
    let (db, before) = stale_row();
    let catalog = format.export(std::slice::from_ref(&before));
    let (updates, skipped) = format.parse(&catalog);
    assert!(updates.is_empty());
    let attempted = updates.len();
    let report = db.save_imported_translations_batch(updates).await.unwrap();
    let after = db.get_entry(&before.id).unwrap().unwrap();
    assert_eq!(after.status, StringStatus::Pending);
    assert_eq!(after.translation, before.translation);
    assert_eq!(after.metadata, before.metadata);
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert_eq!(skipped, 1);
    assert_eq!(
        import_counts_after_batch(skipped, attempted, report.imported),
        (0, 1)
    );
}

#[tokio::test]
async fn untouched_po_keeps_stale_translation_pending() {
    untouched_roundtrip(Catalog::Po).await;
}

#[tokio::test]
async fn untouched_xliff_keeps_stale_translation_pending() {
    untouched_roundtrip(Catalog::Xliff).await;
}

#[test]
fn stale_exports_retain_text_and_use_standard_review_markers() {
    let (_, stale) = stale_row();
    let po = export_po(std::slice::from_ref(&stale), "en", "es");
    assert!(po.contains("#, fuzzy\n"));
    let entries = import_po(&po).unwrap();
    assert!(entries[0].fuzzy);
    assert_eq!(entries[0].source, "Hello again");
    assert_eq!(entries[0].translation, "Hola");
    let xliff = export_xliff(&[stale], "en", "es");
    assert!(xliff.contains("<target state=\"needs-review-translation\">Hola</target>"));
    let units = import_xliff(&xliff).unwrap();
    assert_eq!(units[0].source, "Hello again");
    assert_eq!(units[0].target, "Hola");
}

/// The outdated text is no work to preserve: `keep_existing` accepts its correction.
async fn edited_roundtrip(format: Catalog, keep_existing: bool) {
    let (db, before) = stale_row();
    let catalog = format
        .export(std::slice::from_ref(&before))
        .replace("Hola", "Hola de nuevo");
    let (updates, skipped) = format.parse(&format.clear_review(&catalog));
    assert_eq!(skipped, 0);
    let preview = db
        .preview_imported_translations(&updates, keep_existing)
        .unwrap();
    assert_eq!(preview.replacements.len(), 1);
    let report = db
        .save_imported_translations_batch_with(updates, keep_existing)
        .await
        .unwrap();
    assert_eq!((report.imported, report.kept_existing), (1, 0));
    let after = db.get_entry(&before.id).unwrap().unwrap();
    assert_eq!(after.status, StringStatus::Translated);
    assert_eq!(after.translation.as_deref(), Some("Hola de nuevo"));
    assert_eq!(after.provider_used.as_deref(), Some("import"));
    assert!(!after.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
    assert_eq!(after.metadata.get("custom"), before.metadata.get("custom"));
    assert!(after.require_current_translation().is_ok());
}

#[tokio::test]
async fn edited_unflagged_po_accepts_current_translation() {
    edited_roundtrip(Catalog::Po, false).await;
    edited_roundtrip(Catalog::Po, true).await;
}

#[tokio::test]
async fn edited_unflagged_xliff_accepts_current_translation() {
    edited_roundtrip(Catalog::Xliff, false).await;
    edited_roundtrip(Catalog::Xliff, true).await;
}

async fn reviewed_same_text_roundtrip(format: Catalog) {
    for keep_existing in [false, true] {
        let (db, before) = stale_row();
        let catalog = format.clear_review(&format.export(std::slice::from_ref(&before)));
        let (updates, skipped) = format.parse(&catalog);
        assert_eq!(updates.len(), 1);
        assert_eq!(skipped, 0);
        let preview = db
            .preview_imported_translations(&updates, keep_existing)
            .unwrap();
        assert_eq!(preview.confirmations.len(), 1);
        let confirmation = &preview.confirmations[0];
        assert_eq!(confirmation.id, before.id);
        assert_eq!(confirmation.previous, "Hola");
        assert_eq!(confirmation.previous_status, "pending");
        assert_eq!(confirmation.new_text, "Hola");
        assert!(preview.replacements.is_empty());
        assert!(preview.kept_ids.is_empty());
        let report = db
            .save_imported_translations_batch_with(updates, keep_existing)
            .await
            .unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.unchanged, 0);
        assert_eq!(report.kept_existing, 0);
        assert_eq!(report.stale_sources, 0);
        assert_eq!(report.unknown_ids, 0);
        assert_eq!(
            import_counts_after_batch(skipped, 1, report.imported),
            (1, 0)
        );
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            serde_json::to_value(preview.report).unwrap()
        );
        let after = db.get_entry(&before.id).unwrap().unwrap();
        assert_eq!(after.translation, before.translation);
        assert_eq!(after.status, StringStatus::Translated);
        assert_eq!(after.provider_used.as_deref(), Some("import"));
        assert!(after.translated_at.unwrap() > before.translated_at.unwrap());
        assert!(!after.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
        assert_eq!(after.metadata.get("custom"), before.metadata.get("custom"));
        assert!(after.require_current_translation().is_ok());
    }
}

#[tokio::test]
async fn reviewed_same_text_po_confirms_stale_translation() {
    reviewed_same_text_roundtrip(Catalog::Po).await;
}

#[tokio::test]
async fn reviewed_same_text_xliff_confirms_stale_translation() {
    reviewed_same_text_roundtrip(Catalog::Xliff).await;
}

#[test]
fn xliff_unfinished_targets_are_skipped_without_leaking_state() {
    for state in [
        // Tools that fill an untranslated target with the source text mark it so.
        "new",
        "needs-translation",
        "needs-adaptation",
        "needs-l10n",
        "needs-review-translation",
        "needs-review-adaptation",
        "needs-review-l10n",
    ] {
        for prefix in ["", "x:"] {
            let catalog = format!(
                r#"<{prefix}xliff xmlns:x="urn:oasis:names:tc:xliff:document:1.2" version="1.2"><{prefix}file><{prefix}body>
                <{prefix}trans-unit id="review"><{prefix}source>Hello again</{prefix}source><{prefix}target state="{state}">Hola de nuevo</{prefix}target></{prefix}trans-unit>
                <{prefix}trans-unit id="clear"><{prefix}source>Hello</{prefix}source><{prefix}target>Hola</{prefix}target></{prefix}trans-unit>
                <{prefix}trans-unit id="final"><{prefix}source>Hello</{prefix}source><{prefix}target state="final">Hola</{prefix}target></{prefix}trans-unit>
                <{prefix}trans-unit id="empty"><{prefix}source>Hello</{prefix}source><{prefix}target state="{state}"/></{prefix}trans-unit>
                </{prefix}body></{prefix}file></{prefix}xliff>"#
            );
            let units = import_xliff(&catalog).unwrap();
            assert_eq!(units[0].target, "Hola de nuevo");
            let (updates, skipped) = xliff_units_for_batch(&units);
            assert_eq!(skipped, 2, "state={state}, prefix={prefix}");
            assert_eq!(
                updates
                    .iter()
                    .map(|entry| entry.id.as_str())
                    .collect::<Vec<_>>(),
                ["clear", "final"]
            );
        }
    }
}

/// "Pending" keeps the text of a translation that somebody rejected. The file must
/// not bring it back as finished when nobody touched that row.
#[tokio::test]
async fn a_row_set_back_to_pending_is_not_confirmed_by_its_own_export() {
    let db = Database::open_in_memory().unwrap();
    let mut entry = StringEntry::new("a", "Hello", "story.json".into());
    entry.translation = Some("Hola".into());
    entry.status = StringStatus::Translated;
    db.save_entries(&[entry]).unwrap();
    db.update_entry_status("a", StringStatus::Pending)
        .await
        .unwrap();
    let rejected = [db.get_entry("a").unwrap().unwrap()];
    assert_eq!(rejected[0].translation.as_deref(), Some("Hola"));

    let tmx = export_tmx(&rejected, "en", "es").unwrap();
    let units = import_tmx(&tmx, "en", "es").unwrap();
    for (updates, skipped) in [
        Catalog::Po.parse(&Catalog::Po.export(&rejected)),
        Catalog::Xliff.parse(&Catalog::Xliff.export(&rejected)),
        tmx_units_for_batch(&units),
    ] {
        assert_eq!((updates.len(), skipped), (0, 1));
    }
    let po = Catalog::Po.export(&rejected);
    assert!(po.contains("msgstr \"Hola\""), "{po}");
}

fn non_stale_fixture() -> Vec<StringEntry> {
    let mut translated =
        StringEntry::new("story#0#message", "Hello & \"world\"", "story.json".into());
    translated.context = Some("greeting".into());
    translated.translation = Some("Hola <mundo>\n".into());
    translated.status = StringStatus::Translated;
    translated
        .metadata
        .insert("custom".into(), serde_json::json!(true));
    vec![
        translated,
        StringEntry::new("empty", "Goodbye", "story.json".into()),
    ]
}

// Golden bytes from the serializer before stale catalog handling was added.
#[test]
fn non_stale_po_matches_previous_serializer_bytes() {
    let expected = concat!(
        "# Project Locust export\n# Source: en, Target: es\n\n",
        "msgid \"\"\nmsgstr \"\"\n",
        "\"Content-Type: text/plain; charset=UTF-8\\n\"\n",
        "\"Content-Transfer-Encoding: 8bit\\n\"\n\"Language: es\\n\"\n\n",
        "#. greeting\n#: story.json\nmsgctxt \"story#0#message\"\n",
        "msgid \"Hello & \\\"world\\\"\"\nmsgstr \"Hola <mundo>\\n\"\n\n",
        "#: story.json\nmsgctxt \"empty\"\nmsgid \"Goodbye\"\nmsgstr \"\"\n",
    );
    assert_eq!(
        export_po(&non_stale_fixture(), "en", "es").as_bytes(),
        expected.as_bytes()
    );
}

#[test]
fn non_stale_xliff_matches_previous_serializer_bytes() {
    let expected = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<xliff version=\"1.2\" xmlns=\"urn:oasis:names:tc:xliff:document:1.2\">\n",
        "  <file source-language=\"en\" target-language=\"es\" datatype=\"plaintext\">\n    <body>\n",
        "      <trans-unit id=\"story#0#message\" xml:space=\"preserve\">\n",
        "        <source>Hello &amp; &quot;world&quot;</source>\n",
        "        <target>Hola &lt;mundo&gt;\n</target>\n      </trans-unit>\n",
        "      <trans-unit id=\"empty\" xml:space=\"preserve\">\n        <source>Goodbye</source>\n",
        "        <target></target>\n      </trans-unit>\n    </body>\n  </file>\n</xliff>\n",
    );
    assert_eq!(
        export_xliff(&non_stale_fixture(), "en", "es").as_bytes(),
        expected.as_bytes()
    );
}

#[tokio::test]
async fn po_saved_by_gettext_tools_still_matches_sources_with_tabs() {
    // GNU msgcat 0.22.5 rewrites a Locust export's raw tabs as `\t` (this is
    // its output). The row still matches its source and id, so the
    // translation is imported instead of being skipped as outdated.
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[StringEntry::new(
        "story\t1",
        "Tab\there",
        "story.json".into(),
    )])
    .unwrap();
    let msgcat = concat!(
        "msgid \"\"\n",
        "msgstr \"Content-Type: text/plain; charset=UTF-8\\n\"\n",
        "\n",
        "msgctxt \"story\\t1\"\n",
        "msgid \"Tab\\there\"\n",
        "msgstr \"Tab\\taquí\"\n",
    );
    let (updates, skipped) = po_entries_for_batch(&import_po(msgcat).unwrap());
    assert_eq!(skipped, 0);
    let report = db.save_imported_translations_batch(updates).await.unwrap();
    assert_eq!(
        (report.imported, report.stale_sources, report.unknown_ids),
        (1, 0, 0)
    );
    let row = db.get_entry("story\t1").unwrap().unwrap();
    assert_eq!(row.translation.as_deref(), Some("Tab\taquí"));
}
