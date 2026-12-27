use std::collections::HashMap;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::fuzzy::{candidate_length_bounds, MAX_CHARS};

use super::strings::case_folding_glob;
use super::{lock_connection, sha256_hex, Database, MemoryEntry};
#[cfg(test)]
use super::{MEMORY_LOOKUP_QUERIES, MEMORY_TRANSACTIONS};

/// Give the memory the text that the user put in the place of `previous`, where it
/// holds exactly that text for the language of the last run. An emptied one is
/// forgotten.
pub(super) fn correct_memory(
    conn: &Connection,
    source: &str,
    previous: Option<&str>,
    corrected: &str,
) -> Result<()> {
    let Some(previous) = previous.filter(|previous| *previous != corrected) else {
        return Ok(());
    };
    // The rows hold the language of the last run that translated something. Names
    // can be equal in two languages.
    let target: Option<String> = conn
        .prepare_cached(
            "SELECT '-' || target_lang FROM translation_runs
             WHERE strings_translated > 0
             ORDER BY started_at DESC, id DESC LIMIT 1",
        )?
        .query_row([], |row| row.get(0))
        .optional()?;
    let hash = sha256_hex(source.as_bytes());
    if corrected.trim().is_empty() {
        conn.prepare_cached(
            "DELETE FROM translation_memory WHERE source_hash = ?1 AND translation = ?2
             AND (?3 IS NULL OR substr(lang_pair, -length(?3)) = ?3)",
        )?
        .execute(params![hash, previous, target])?;
    } else {
        conn.prepare_cached(
            "UPDATE translation_memory SET translation = ?4
             WHERE source_hash = ?1 AND translation = ?2
             AND (?3 IS NULL OR substr(lang_pair, -length(?3)) = ?3)",
        )?
        .execute(params![hash, previous, target, corrected])?;
    }
    Ok(())
}

impl Database {
    /// Bounded, threshold-derived candidates for fuzzy TM suggestions.
    pub fn memory_candidates(
        &self,
        lang_pair: &str,
        source: &str,
        threshold: f64,
        max_rows: usize,
    ) -> Result<Vec<MemoryEntry>> {
        let Some((lower, upper)) = candidate_length_bounds(source, threshold) else {
            return Ok(Vec::new());
        };
        if max_rows == 0 {
            return Ok(Vec::new());
        }
        let conn = lock_connection(&self.conn);
        // Keep the raw length window for all scripts unless normalization can
        // change the length: Unicode whitespace, edge/repeated spaces, or U+0130
        // lowercase expansion. Also admit capped input and NUL, where SQLite's
        // length(TEXT) stops early. Exhaustive Unicode tests guard these lists.
        let mut stmt = conn.prepare(
            "SELECT source_hash, lang_pair, source, translation, uses, last_used
             FROM translation_memory
             WHERE lang_pair = ?1 AND (
                 length(source) BETWEEN ?2 AND ?3
                 OR length(source) > ?4
                 OR instr(source, char(0x0009)) > 0
                 OR instr(source, char(0x000A)) > 0
                 OR instr(source, char(0x000B)) > 0
                 OR instr(source, char(0x000C)) > 0
                 OR instr(source, char(0x000D)) > 0
                 OR instr(source, char(0x0085)) > 0
                 OR instr(source, char(0x00A0)) > 0
                 OR instr(source, char(0x1680)) > 0
                 OR instr(source, char(0x2000)) > 0
                 OR instr(source, char(0x2001)) > 0
                 OR instr(source, char(0x2002)) > 0
                 OR instr(source, char(0x2003)) > 0
                 OR instr(source, char(0x2004)) > 0
                 OR instr(source, char(0x2005)) > 0
                 OR instr(source, char(0x2006)) > 0
                 OR instr(source, char(0x2007)) > 0
                 OR instr(source, char(0x2008)) > 0
                 OR instr(source, char(0x2009)) > 0
                 OR instr(source, char(0x200A)) > 0
                 OR instr(source, char(0x2028)) > 0
                 OR instr(source, char(0x2029)) > 0
                 OR instr(source, char(0x202F)) > 0
                 OR instr(source, char(0x205F)) > 0
                 OR instr(source, char(0x3000)) > 0
                 OR instr(source, char(0x0130)) > 0
                 OR source != trim(source)
                 OR instr(source, '  ') > 0
                 OR instr(source, char(0)) > 0
             )
             ORDER BY uses DESC, last_used DESC LIMIT ?5",
        )?;
        let rows = stmt
            .query_map(
                params![lang_pair, lower, upper, MAX_CHARS, max_rows.min(3000)],
                |row| {
                    Ok(MemoryEntry {
                        source_hash: row.get(0)?,
                        lang_pair: row.get(1)?,
                        source: row.get(2)?,
                        translation: row.get(3)?,
                        uses: row.get(4)?,
                        last_used: row.get(5)?,
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Read an exact suggestion through the (source_hash, lang_pair) primary key.
    pub fn lookup_memory_entry(
        &self,
        source_hash: &str,
        lang_pair: &str,
    ) -> Result<Option<MemoryEntry>> {
        let conn = lock_connection(&self.conn);
        Ok(conn
            .query_row(
                "SELECT source_hash, lang_pair, source, translation, uses, last_used
                 FROM translation_memory WHERE source_hash = ?1 AND lang_pair = ?2",
                params![source_hash, lang_pair],
                |row| {
                    Ok(MemoryEntry {
                        source_hash: row.get(0)?,
                        lang_pair: row.get(1)?,
                        source: row.get(2)?,
                        translation: row.get(3)?,
                        uses: row.get(4)?,
                        last_used: row.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn lookup_memory(&self, source_hash: &str, lang_pair: &str) -> Result<Option<String>> {
        let conn = lock_connection(&self.conn);
        #[cfg(test)]
        MEMORY_LOOKUP_QUERIES.with(|count| {
            if let Some(n) = count.get() {
                count.set(Some(n + 1));
            }
        });
        let result = conn.query_row(
            "SELECT translation FROM translation_memory WHERE source_hash = ?1 AND lang_pair = ?2",
            params![source_hash, lang_pair],
            |row| row.get(0),
        );
        match result {
            Ok(t) => Ok(Some(t)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Look up a run's hashes with at most 500 hashes plus one language parameter
    /// per query. Reuse the cached statement for each repeated chunk size.
    pub fn lookup_memory_batch(
        &self,
        source_hashes: &[String],
        lang_pair: &str,
    ) -> Result<HashMap<String, String>> {
        let mut translations = HashMap::new();
        if source_hashes.is_empty() {
            return Ok(translations);
        }
        let conn = lock_connection(&self.conn);
        for chunk in source_hashes.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let mut statement = conn.prepare_cached(&format!(
                "SELECT source_hash, translation FROM translation_memory \
                 WHERE lang_pair = ? AND source_hash IN ({placeholders})"
            ))?;
            #[cfg(test)]
            MEMORY_LOOKUP_QUERIES.with(|count| {
                if let Some(n) = count.get() {
                    count.set(Some(n + 1));
                }
            });
            let rows = statement.query_map(
                rusqlite::params_from_iter(
                    std::iter::once(lang_pair).chain(chunk.iter().map(String::as_str)),
                ),
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?;
            for row in rows {
                let (hash, translation) = row?;
                translations.insert(hash, translation);
            }
        }
        Ok(translations)
    }

    pub async fn save_memory(
        &self,
        hash: &str,
        source: &str,
        translation: &str,
        lang_pair: &str,
    ) -> Result<()> {
        self.save_memory_batch(
            &[(hash.to_owned(), source.to_owned(), translation.to_owned())],
            lang_pair,
        )
        .await
    }

    pub async fn save_memory_batch(
        &self,
        items: &[(String, String, String)],
        lang_pair: &str,
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let conn = self.conn.clone();
        let items = items.to_vec();
        let lang_pair = lang_pair.to_string();
        let result = tokio::task::spawn_blocking(move || {
            let conn = lock_connection(&conn);
            let tx = conn.unchecked_transaction()?;
            let mut upsert = tx.prepare_cached(
                "INSERT INTO translation_memory (source_hash, lang_pair, source, translation, uses, last_used)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)
                 ON CONFLICT(source_hash, lang_pair) DO UPDATE SET
                     translation = excluded.translation,
                     uses = uses + 1,
                     last_used = excluded.last_used",
            )?;
            for (hash, source, translation) in items {
                let now = Utc::now().to_rfc3339();
                upsert.execute(params![hash, lang_pair, source, translation, now])?;
            }
            drop(upsert);
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
        #[cfg(test)]
        if result.is_ok() {
            MEMORY_TRANSACTIONS.with(|count| {
                if let Some(n) = count.get() {
                    count.set(Some(n + 1));
                }
            });
        }
        result
    }

    pub fn memory_count(&self) -> Result<usize> {
        let conn = lock_connection(&self.conn);
        let count: usize =
            conn.query_row("SELECT COUNT(*) FROM translation_memory", [], |row| {
                row.get(0)
            })?;
        Ok(count)
    }

    pub fn list_memory(
        &self,
        search: Option<&str>,
        lang_pair: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<MemoryEntry>, usize)> {
        let conn = lock_connection(&self.conn);

        let mut where_clauses = Vec::new();
        let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(s) = search {
            let (operator, pattern) = match case_folding_glob(s) {
                Some(glob) => ("GLOB", glob),
                None => ("LIKE", format!("%{s}%")),
            };
            params_vec.push(Box::new(pattern));
            let n = params_vec.len();
            where_clauses.push(format!(
                "(source {operator} ?{n} OR translation {operator} ?{n})"
            ));
        }
        if let Some(lp) = lang_pair {
            params_vec.push(Box::new(lp.to_string()));
            where_clauses.push(format!("lang_pair = ?{}", params_vec.len()));
        }

        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_clauses.join(" AND "))
        };

        let count_sql = format!("SELECT COUNT(*) FROM translation_memory {}", where_sql);
        let total: usize = conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(params_vec.iter().map(|p| p.as_ref())),
            |row| row.get(0),
        )?;

        let query_sql = format!(
            "SELECT source_hash, lang_pair, source, translation, uses, last_used
             FROM translation_memory {} ORDER BY last_used DESC LIMIT {} OFFSET {}",
            where_sql, limit, offset
        );
        let mut stmt = conn.prepare(&query_sql)?;
        let entries = stmt
            .query_map(
                rusqlite::params_from_iter(params_vec.iter().map(|p| p.as_ref())),
                |row| {
                    Ok(MemoryEntry {
                        source_hash: row.get(0)?,
                        lang_pair: row.get(1)?,
                        source: row.get(2)?,
                        translation: row.get(3)?,
                        uses: row.get(4)?,
                        last_used: row.get(5)?,
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok((entries, total))
    }

    pub fn delete_memory(&self, source_hash: &str, lang_pair: &str) -> Result<()> {
        let conn = lock_connection(&self.conn);
        conn.execute(
            "DELETE FROM translation_memory WHERE source_hash = ?1 AND lang_pair = ?2",
            params![source_hash, lang_pair],
        )?;
        Ok(())
    }

    pub fn clear_memory(&self) -> Result<()> {
        let conn = lock_connection(&self.conn);
        conn.execute("DELETE FROM translation_memory", [])?;
        Ok(())
    }

    pub fn memory_lang_pairs(&self) -> Result<Vec<String>> {
        let conn = lock_connection(&self.conn);
        let mut stmt =
            conn.prepare("SELECT DISTINCT lang_pair FROM translation_memory ORDER BY lang_pair")?;
        let pairs = stmt
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(pairs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    #[tokio::test]
    async fn memory_candidates_fuzzy_window_includes_longer_match() {
        let db = Database::open_in_memory().unwrap();
        db.save_memory("longer", "Hello world again", "Hola de nuevo", "en-es")
            .await
            .unwrap();
        // At t = 0.6, length 11 permits candidates up to 11 / t, not 11 * 1.4.
        // The distance is 6, so this 17-character source scores 1 - 6/17 >= t.
        assert!(
            crate::fuzzy::similarity_at_threshold("Hello world", "Hello world again", 0.6)
                .is_some()
        );
        let rows = db
            .memory_candidates("en-es", "Hello world", 0.6, 3000)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_hash, "longer");
    }

    #[tokio::test]
    async fn memory_candidates_cjk_length_window_excludes_popular_far_rows() {
        let db = Database::open_in_memory().unwrap();
        let query = "界".repeat(10);
        let near = "界".repeat(15);
        let far = "界".repeat(40);
        assert!(crate::fuzzy::similarity_at_threshold(&query, &near, 0.6).is_some());
        assert!(crate::fuzzy::similarity_at_threshold(&query, &far, 0.6).is_none());
        let mut items = (0..3000)
            .map(|i| (format!("far{i}"), far.clone(), "Far".into()))
            .collect::<Vec<_>>();
        items.push(("near".into(), near, "Near".into()));
        db.save_memory_batch(&items, "ja-en").await.unwrap();
        lock_connection(&db.conn)
            .execute(
                "UPDATE translation_memory SET uses = 99 WHERE source_hash != 'near'",
                [],
            )
            .unwrap();
        let candidates = db.memory_candidates("ja-en", &query, 0.6, 3000).unwrap();
        assert!(
            candidates.iter().all(|row| row.source_hash == "near"),
            "far-length, high-uses CJK rows must stay outside the length window"
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].source_hash, "near");
    }

    #[test]
    fn memory_candidates_length_window_applies_to_all_scripts() {
        let db = Database::open_in_memory().unwrap();
        {
            let conn = lock_connection(&db.conn);
            for (i, ch) in ['a', '界', 'é', 'Ж', '🦀', '\u{200B}'].iter().enumerate() {
                for (kind, len, uses) in [("near", 10, 1), ("far", 40, 99), ("tiny", 4, 99)] {
                    conn.execute(
                        "INSERT INTO translation_memory VALUES (?1, 'ja-en', ?2, 'translation', ?3, '2026-01-01')",
                        params![format!("{kind}{i}"), ch.to_string().repeat(len), uses],
                    )
                    .unwrap();
                }
            }
        }
        let candidates = db
            .memory_candidates("ja-en", &"界".repeat(10), 0.6, 3000)
            .unwrap();
        assert_eq!(candidates.len(), 6);
        assert!(candidates
            .iter()
            .all(|row| row.source_hash.starts_with("near")));
    }

    #[tokio::test]
    async fn memory_candidates_keep_all_normalized_length_matches() {
        let db = Database::open_in_memory().unwrap();
        let mut sources = [
            "",
            "a",
            "aa",
            "aaaaaa",
            "a a",
            " a",
            "a ",
            "a  a",
            "a\ta",
            "a\na",
            "\u{2003}a",
            "a\u{2003}a",
            "İ",
            "İİİ",
            "i\u{307}",
            "i\u{307}i\u{307}i\u{307}",
            "世界",
            "界界界界",
            "界界界界界界",
            "ÉÉÉÉ",
            "éééé",
            "ДОМ",
            "дом",
            "a\0aaaaaa",
            "\0aaaaaa",
        ]
        .map(str::to_owned)
        .to_vec();
        // Exercise every SQL whitespace exception outside its raw length bounds,
        // including whitespace-only, edge, and repeated interior separators.
        for whitespace in (0..=0x10FFFF)
            .filter_map(char::from_u32)
            .filter(|c| c.is_whitespace())
        {
            let padding = whitespace.to_string().repeat(8);
            sources.extend([
                padding.clone(),
                format!("{padding}a{padding}"),
                format!("a{padding}a"),
            ]);
        }
        let capped = "a".repeat(MAX_CHARS);
        sources.extend([capped.clone(), format!("{capped}ignored suffix")]);
        let items = sources
            .iter()
            .enumerate()
            .map(|(i, source)| (i.to_string(), source.clone(), "Translation".into()))
            .collect::<Vec<_>>();
        db.save_memory_batch(&items, "en-es").await.unwrap();
        for source in &sources {
            for threshold in [0.0, f64::from_bits(1), 0.6, 0.8, 1.0] {
                let candidates = db
                    .memory_candidates("en-es", source, threshold, 3000)
                    .unwrap();
                for (i, candidate) in sources.iter().enumerate() {
                    if crate::fuzzy::similarity_at_threshold(source, candidate, threshold).is_some()
                    {
                        assert!(
                            candidates
                                .iter()
                                .any(|row| row.source_hash == i.to_string()),
                            "excluded {candidate:?} for {source:?} at {threshold}"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn memory_candidates_respect_thresholds_and_degenerate_values() {
        let db = Database::open_in_memory().unwrap();
        let items = [0, 5, 6, 8, 10, 13, 16, 17, 18]
            .map(|len| (len.to_string(), "a".repeat(len), "Translation".into()));
        db.save_memory_batch(&items, "en-es").await.unwrap();
        for (threshold, expected) in [
            (0.0, vec![0, 5, 6, 8, 10, 13, 16, 17, 18]),
            (f64::MIN_POSITIVE, vec![0, 5, 6, 8, 10, 13, 16, 17, 18]),
            (0.6, vec![6, 8, 10, 13, 16, 17]),
            (0.8, vec![8, 10, 13]),
            (1.0, vec![10]),
            (-0.1, vec![]),
            (1.1, vec![]),
            (f64::NAN, vec![]),
            (f64::NEG_INFINITY, vec![]),
            (f64::INFINITY, vec![]),
        ] {
            let mut lengths = db
                .memory_candidates("en-es", "aaaaaaaaaa", threshold, usize::MAX)
                .unwrap()
                .iter()
                .map(|row| row.source.len())
                .collect::<Vec<_>>();
            lengths.sort_unstable();
            assert_eq!(lengths, expected, "threshold {threshold}");
        }
    }

    #[test]
    fn memory_candidates_filter_character_lengths_languages_and_order() {
        let db = Database::open_in_memory().unwrap();
        {
            let conn = lock_connection(&db.conn);
            for (hash, source, pair, uses, last_used) in [
                ("lower", "界".repeat(6), "en-es", 2, "2026-01-01"),
                ("upper", "é".repeat(14), "en-es", 2, "2026-02-01"),
                ("popular", "a".repeat(10), "en-es", 3, "2025-01-01"),
                ("short", "a".repeat(5), "en-es", 99, "2026-01-01"),
                ("long", "界".repeat(15), "en-es", 99, "2026-01-01"),
                ("too_long", "界".repeat(18), "en-es", 99, "2026-01-01"),
                ("other", "a".repeat(10), "en-fr", 99, "2026-01-01"),
                ("empty", String::new(), "en-es", 1, "2026-01-01"),
                ("tiny", "界".repeat(4), "en-es", 1, "2026-01-01"),
            ] {
                conn.execute(
                    "INSERT INTO translation_memory VALUES (?1, ?2, ?3, 'translation', ?4, ?5)",
                    params![hash, pair, source, uses, last_used],
                )
                .unwrap();
            }
        }
        let hashes = |len, limit| {
            db.memory_candidates("en-es", &"a".repeat(len), 0.6, limit)
                .unwrap()
                .into_iter()
                .map(|row| row.source_hash)
                .collect::<Vec<_>>()
        };
        assert_eq!(hashes(10, 50), ["long", "popular", "upper", "lower"]);
        assert_eq!(hashes(10, 2), ["long", "popular"]);
        assert!(hashes(10, 0).is_empty());
        assert_eq!(hashes(1, 50), ["empty"]);
        assert_eq!(hashes(0, 50), ["empty"]);
        assert!(db
            .memory_candidates("' OR 1=1 --", "aaaaaaaaaa", 0.6, 50)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn memory_candidates_cap_at_three_thousand() {
        let db = Database::open_in_memory().unwrap();
        let items = (0..3001)
            .map(|i| (format!("hash{i}"), "Hello world".into(), "Hola".into()))
            .collect::<Vec<_>>();
        db.save_memory_batch(&items, "en-es").await.unwrap();
        // A newly eligible longer source competes for the same popularity cap.
        for _ in 0..2 {
            db.save_memory("longer", "Hello world again", "Longer", "en-es")
                .await
                .unwrap();
        }
        let candidates = db
            .memory_candidates("en-es", "Hello world", 0.6, usize::MAX)
            .unwrap();
        assert_eq!(candidates.len(), 3000);
        assert_eq!(candidates[0].source_hash, "longer");
        assert_eq!(candidates[0].uses, 2);
    }

    #[test]
    fn test_translation_memory_roundtrip() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let db = Database::open_in_memory().unwrap();
        rt.block_on(async {
            db.save_memory("hash1", "Hello", "Hola", "en-es")
                .await
                .unwrap();
        });
        let result = db.lookup_memory("hash1", "en-es").unwrap();
        assert_eq!(result, Some("Hola".to_string()));
    }

    #[tokio::test]
    async fn save_memory_batch_preserves_sequential_upserts() {
        let sequential = Database::open_in_memory().unwrap();
        let batched = Database::open_in_memory().unwrap();
        let items: Vec<(String, String, String)> = [
            ("duplicate", "First source", "First translation"),
            ("other", "Other source", "Other translation"),
            ("duplicate", "Changed source", "Second translation"),
            ("duplicate", "Last source", "Last translation"),
        ]
        .into_iter()
        .map(|(h, s, t)| (h.into(), s.into(), t.into()))
        .collect();
        for db in [&sequential, &batched] {
            db.save_memory("duplicate", "Existing source", "Old translation", "en-es")
                .await
                .unwrap();
            db.save_memory("duplicate", "Other language", "Autre", "en-fr")
                .await
                .unwrap();
        }
        let before = Utc::now();
        MEMORY_TRANSACTIONS.with(|count| count.set(Some(0)));
        for (hash, source, translation) in &items {
            sequential
                .save_memory(hash, source, translation, "en-es")
                .await
                .unwrap();
        }
        assert_eq!(
            MEMORY_TRANSACTIONS.with(|count| count.replace(Some(0))),
            Some(4)
        );
        batched.save_memory_batch(&items, "en-es").await.unwrap();
        batched.save_memory_batch(&[], "en-es").await.unwrap();
        assert_eq!(
            MEMORY_TRANSACTIONS.with(|count| count.replace(None)),
            Some(1)
        );
        let after = Utc::now();
        let snapshot = |db: &Database| {
            let (mut rows, _) = db.list_memory(None, None, 100, 0).unwrap();
            rows.sort_by(|a, b| {
                (&a.lang_pair, &a.source_hash).cmp(&(&b.lang_pair, &b.source_hash))
            });
            for row in &mut rows {
                if row.lang_pair == "en-es" {
                    let used = DateTime::parse_from_rfc3339(&row.last_used).unwrap();
                    assert!(used >= before && used <= after);
                }
                // Separate executions have different wall-clock timestamps.
                row.last_used.clear();
            }
            serde_json::to_value(rows).unwrap()
        };
        assert_eq!(snapshot(&batched), snapshot(&sequential));
        let (rows, _) = batched.list_memory(None, Some("en-es"), 100, 0).unwrap();
        let duplicate = rows
            .iter()
            .find(|row| row.source_hash == "duplicate")
            .unwrap();
        assert_eq!(duplicate.source, "Existing source");
        assert_eq!(duplicate.translation, "Last translation");
        assert_eq!(duplicate.uses, 4);
    }

    #[tokio::test]
    async fn project_memory_queries_filter_source_translation_and_paginate() {
        let db = Database::open_in_memory().unwrap();
        db.save_memory_batch(
            &[
                ("hello".into(), "Hello".into(), "Hola".into()),
                ("world".into(), "World".into(), "Mundo".into()),
            ],
            "en-es",
        )
        .await
        .unwrap();
        db.save_memory("hello", "Hello", "Bonjour", "en-fr")
            .await
            .unwrap();
        for (search, pair, expected) in [
            (None, None, 3),
            (Some("Hello"), None, 2),
            (Some("Mundo"), None, 1),
            (None, Some("en-es"), 2),
            (Some("Hello"), Some("en-es"), 1),
            (Some("Mundo"), Some("en-fr"), 0),
            (Some("' OR 1=1 --"), None, 0),
        ] {
            let (rows, total) = db.list_memory(search, pair, 50, 0).unwrap();
            assert_eq!(total, expected);
            assert_eq!(rows.len(), expected);
        }
        let (all, _) = db.list_memory(None, Some("en-es"), 50, 0).unwrap();
        let (page, total) = db.list_memory(None, Some("en-es"), 1, 1).unwrap();
        assert_eq!(total, 2);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].source_hash, all[1].source_hash);
        let (past_end, total) = db.list_memory(None, None, 50, 3).unwrap();
        assert!(past_end.is_empty());
        assert_eq!(total, 3);
    }

    #[tokio::test]
    async fn memory_search_is_literal_and_ignores_case() {
        let db = Database::open_in_memory().unwrap();
        for (hash, source, translation) in [
            ("a", "100% sure", "Épico"),
            ("b", "100 coins", "Monedas"),
            ("c", "my_name", "Nombre"),
            ("d", "my name", "Nombre"),
        ] {
            db.save_memory(hash, source, translation, "en-es")
                .await
                .unwrap();
        }
        for (search, expected) in [("100%", 1), ("épico", 1), ("my_", 1), ("nombre", 2)] {
            let (rows, total) = db.list_memory(Some(search), Some("en-es"), 50, 0).unwrap();
            assert_eq!((rows.len(), total), (expected, expected), "{search}");
        }
    }

    /// Otherwise the next row with the same source gets the text the user rejected.
    #[tokio::test]
    async fn a_correction_reaches_the_memory() {
        let entry = crate::models::StringEntry::new("row", "Attack", "a.json".into());
        let hash = entry.source_hash();
        let edit = |text: &str| crate::database::TranslationBatchItem {
            id: "row".into(),
            translation: text.into(),
            expected_translation: Some(Some("Ataque".into())),
        };
        for (way, text, expected) in [
            ("edit", "Atacar", Some("Atacar")),
            ("edit", "", None),
            ("replace", "Atacar", Some("Atacar")),
            ("replace", " ", None),
            ("import", "Atacar", Some("Atacar")),
            ("edit", "Ataque", Some("Ataque")),
        ] {
            let db = Database::open_in_memory().unwrap();
            db.save_entries(std::slice::from_ref(&entry)).unwrap();
            db.save_translation("row", "Ataque", "google")
                .await
                .unwrap();
            db.save_memory(&hash, "Attack", "Ataque", "en-es")
                .await
                .unwrap();
            // Names and short words can be equal in two languages.
            db.save_memory(&hash, "Attack", "Ataque", "en-gl")
                .await
                .unwrap();
            // The second one failed before its first text.
            for (target, strings_translated) in [("es", 1), ("gl", 0)] {
                db.record_translation_run(&crate::database::TranslationRun {
                    source_lang: "en".into(),
                    target_lang: target.into(),
                    strings_translated,
                    ..Default::default()
                })
                .await
                .unwrap();
            }
            match way {
                "edit" => {
                    let saved = db.save_translation("row", text, "manual").await;
                    assert!(saved.unwrap());
                }
                "replace" => {
                    let report = db
                        .save_translations_batch_if_unchanged(vec![edit(text)], "cli-replace")
                        .await
                        .unwrap();
                    assert_eq!(report.applied, 1);
                }
                _ => {
                    let row = crate::export::ImportedTranslation {
                        id: "row".into(),
                        source: "Attack".into(),
                        translation: text.into(),
                    };
                    let report = db.save_imported_translations_batch(vec![row]).await;
                    assert_eq!(report.unwrap().imported, 1);
                }
            }
            let memory = |pair| db.lookup_memory(&hash, pair).unwrap();
            assert_eq!(memory("en-es").as_deref(), expected, "{way} {text:?}");
            // The same text in another language is not the one that was corrected.
            assert_eq!(memory("en-gl").as_deref(), Some("Ataque"));
            // A text that did not come from the memory leaves it alone.
            db.save_translation("row", "Golpear", "manual")
                .await
                .unwrap();
            db.save_memory(&hash, "Attack", "Ataque", "en-es")
                .await
                .unwrap();
            db.save_translation("row", "Pegar", "manual").await.unwrap();
            assert_eq!(memory("en-es").as_deref(), Some("Ataque"));
        }
    }

    /// The next run would otherwise give the row the same text again.
    #[tokio::test]
    async fn a_row_sent_back_to_pending_is_forgotten() {
        use crate::models::StringStatus;
        let entry = crate::models::StringEntry::new("row", "Attack", "a.json".into());
        let hash = entry.source_hash();
        for (status, text, seen, remembered) in [
            (StringStatus::Pending, "Ataque", None, false),
            (StringStatus::Pending, "Ataque", Some("Ataque"), false),
            // Refused: the row changed since it was loaded.
            (StringStatus::Pending, "Ataque", Some("Golpe"), true),
            // The memory holds another text, for example of another row.
            (StringStatus::Pending, "Golpe", None, true),
            (StringStatus::Approved, "Ataque", None, true),
            (StringStatus::Reviewed, "Ataque", None, true),
        ] {
            let db = Database::open_in_memory().unwrap();
            db.save_entries(std::slice::from_ref(&entry)).unwrap();
            db.save_translation("row", text, "google").await.unwrap();
            for pair in ["en-es", "en-gl"] {
                db.save_memory(&hash, "Attack", "Ataque", pair)
                    .await
                    .unwrap();
            }
            db.record_translation_run(&crate::database::TranslationRun {
                source_lang: "en".into(),
                target_lang: "es".into(),
                strings_translated: 1,
                ..Default::default()
            })
            .await
            .unwrap();
            let expected = seen.map(|seen: &str| Some(seen.to_string()));
            db.update_entry_status_guarded("row", status.clone(), expected)
                .await
                .unwrap();
            let memory = |pair| db.lookup_memory(&hash, pair).unwrap();
            assert_eq!(
                memory("en-es").as_deref(),
                remembered.then_some("Ataque"),
                "{status} {text} {seen:?}"
            );
            assert_eq!(memory("en-gl").as_deref(), Some("Ataque"));
            // The row keeps its text until it is translated again.
            let row = db.get_entry("row").unwrap().unwrap();
            assert_eq!(row.translation.as_deref(), Some(text));
        }
    }

    /// A save that is refused changes nothing.
    #[tokio::test]
    async fn a_refused_correction_does_not_reach_the_memory() {
        let db = Database::open_in_memory().unwrap();
        let entry = crate::models::StringEntry::new("row", "Attack", "a.json".into());
        let hash = entry.source_hash();
        db.save_entries(&[entry]).unwrap();
        db.save_translation("row", "Ataque", "google")
            .await
            .unwrap();
        db.save_memory(&hash, "Attack", "Ataque", "en-es")
            .await
            .unwrap();
        let outcome = db
            .save_translation_if_unchanged("row", "Atacar", "manual", Some(Some("Otro".into())))
            .await
            .unwrap();
        assert_eq!(outcome, crate::database::TranslationSaveOutcome::Conflict);
        let memory = db.lookup_memory(&hash, "en-es").unwrap();
        assert_eq!(memory.as_deref(), Some("Ataque"));
    }

    #[tokio::test]
    async fn project_memory_delete_removes_only_the_requested_engine_hit() {
        let db = Database::open_in_memory().unwrap();
        db.save_memory("shared", "Hello", "Hola", "en-es")
            .await
            .unwrap();
        db.save_memory("shared", "Hello", "Bonjour", "en-fr")
            .await
            .unwrap();
        db.delete_memory("shared", "en-es").unwrap();
        db.delete_memory("missing", "en-es").unwrap();
        assert!(db
            .lookup_memory_batch(&["shared".into()], "en-es")
            .unwrap()
            .is_empty());
        assert_eq!(
            db.lookup_memory("shared", "en-fr").unwrap().as_deref(),
            Some("Bonjour")
        );
        assert_eq!(db.list_memory(None, None, 50, 0).unwrap().1, 1);
    }

    #[tokio::test]
    async fn project_memory_language_pairs_are_distinct_sorted_and_clear_with_rows() {
        let db = Database::open_in_memory().unwrap();
        assert!(db.memory_lang_pairs().unwrap().is_empty());
        for (hash, pair) in [("a", "en-fr"), ("b", "en-es"), ("c", "en-es")] {
            db.save_memory(hash, "Source", "Translation", pair)
                .await
                .unwrap();
        }
        assert_eq!(db.memory_lang_pairs().unwrap(), ["en-es", "en-fr"]);
        db.delete_memory("a", "en-fr").unwrap();
        assert_eq!(db.memory_lang_pairs().unwrap(), ["en-es"]);
        db.clear_memory().unwrap();
        assert!(db.memory_lang_pairs().unwrap().is_empty());
        assert_eq!(db.list_memory(None, None, 50, 0).unwrap().1, 0);
        assert_eq!(db.memory_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn lookup_memory_batch_matches_single_lookups_across_chunk_sizes() {
        let db = Database::open_in_memory().unwrap();
        let mut hashes: Vec<_> = (0..501).map(|i| format!("hash'{i}")).collect();
        let items: Vec<_> = hashes
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 2 == 0)
            .map(|(i, hash)| {
                (
                    hash.clone(),
                    format!("Source {i}"),
                    format!("Translation {i}"),
                )
            })
            .collect();
        db.save_memory_batch(&items, "en-es").await.unwrap();
        db.save_memory(&hashes[0], "Source 0", "Other language", "en-fr")
            .await
            .unwrap();
        hashes.push(hashes[0].clone());
        hashes.push("missing".into());
        let expected: HashMap<_, _> = hashes
            .iter()
            .filter_map(|hash| {
                db.lookup_memory(hash, "en-es")
                    .unwrap()
                    .map(|text| (hash.clone(), text))
            })
            .collect();
        MEMORY_LOOKUP_QUERIES.with(|count| count.set(Some(0)));
        assert_eq!(db.lookup_memory_batch(&hashes, "en-es").unwrap(), expected);
        assert!(db.lookup_memory_batch(&[], "en-es").unwrap().is_empty());
        assert_eq!(
            MEMORY_LOOKUP_QUERIES.with(|count| count.replace(None)),
            Some(2)
        );
        assert_eq!(
            db.lookup_memory_batch(&hashes, "en-fr").unwrap(),
            HashMap::from([(hashes[0].clone(), "Other language".into())])
        );
        assert!(db.lookup_memory_batch(&hashes, "en-de").unwrap().is_empty());
    }

    #[test]
    fn test_translation_memory_miss() {
        let db = Database::open_in_memory().unwrap();
        let result = db.lookup_memory("nonexistent", "en-es").unwrap();
        assert!(result.is_none());
    }
}
