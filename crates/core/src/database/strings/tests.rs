use super::super::tests::{make_entry, recording_tempdir, shared_textasset_rows};
use super::*;

#[test]
fn project_bound_entry_snapshot_rejects_replacement_with_same_row_id() {
    let dir = tempfile::tempdir().unwrap();
    let path_a = dir.path().join("a.db");
    let path_b = dir.path().join("b.db");
    let db = Database::open(&path_a).unwrap();
    db.save_entries(&[make_entry("shared-id", "Project A")])
        .unwrap();
    let other = Database::open(&path_b).unwrap();
    other
        .save_entries(&[make_entry("shared-id", "Project B")])
        .unwrap();

    let snapshot = db
        .get_entry_for_project(&path_a, "shared-id")
        .unwrap()
        .unwrap();
    assert!(db
        .get_entry_for_project(&path_a, "missing")
        .unwrap()
        .is_none());
    db.replace_with(other);
    assert_eq!(snapshot.source, "Project A");
    assert_eq!(
        db.get_entry("shared-id").unwrap().unwrap().source,
        "Project B"
    );
    assert_eq!(
        db.get_entry_for_project(&path_a, "shared-id")
            .unwrap_err()
            .to_string(),
        "project changed while reading; retry"
    );
    assert_eq!(
        db.get_entry_for_project(&path_b, "shared-id")
            .unwrap()
            .unwrap()
            .source,
        "Project B"
    );
}

#[test]
fn project_bound_entry_snapshot_races_connection_replacement() {
    use std::sync::Barrier;

    let dir = tempfile::tempdir().unwrap();
    let path_a = dir.path().join("a.db");
    let path_b = dir.path().join("b.db");
    let db = Arc::new(Database::open(&path_a).unwrap());
    db.save_entries(&[make_entry("shared-id", "Project A")])
        .unwrap();
    Database::open(&path_b)
        .unwrap()
        .save_entries(&[make_entry("shared-id", "Project B")])
        .unwrap();

    for _ in 0..32 {
        db.reopen(&path_a).unwrap();
        let replacement = Database::open(&path_b).unwrap();
        let start = Arc::new(Barrier::new(2));
        let reader = Arc::clone(&db);
        let expected = path_a.clone();
        let reading = Arc::clone(&start);
        let snapshot = std::thread::spawn(move || {
            reading.wait();
            reader.get_entry_for_project(&expected, "shared-id")
        });
        start.wait();
        db.replace_with(replacement);
        match snapshot.join().unwrap() {
            Ok(Some(entry)) => assert_eq!(entry.source, "Project A"),
            Err(error) => assert_eq!(error.to_string(), "project changed while reading; retry"),
            Ok(None) => panic!("both projects contain the requested row"),
        }
    }
}

// Retained pre-NEXT-06 implementation: both the parity oracle and benchmark
// baseline exercise the original window query and the real row hydration.
fn legacy_entries_page(db: &Database, filter: &EntryFilter) -> Result<(Vec<StringEntry>, usize)> {
    let conn = lock_connection(&db.conn);
    let (where_clause, param_values) = entry_where_clause(filter);
    let mut sql =
        format!("SELECT {ENTRY_COLUMNS}, COUNT(*) OVER () AS total FROM strings {where_clause}");
    let mut page_params = param_values.clone();
    append_entry_pagination(&mut sql, &mut page_params, filter);
    let mut entries = Vec::new();
    let mut total = None;
    let mut originals = OriginalCache::new();
    {
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(&page_params))?;
        while let Some(row) = rows.next()? {
            total = Some(row.get::<_, usize>("total")?);
            entries.push(entry_from_row(row, &conn, &mut originals)?);
        }
    }
    let total = match total {
        Some(total) => total,
        None => count_filtered_entries(&conn, &where_clause, &param_values)?,
    };
    Ok((entries, total))
}

fn seed_latency_project(db: &Database, size: usize) {
    let timestamp = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for start in (0..size).step_by(1000) {
        let entries: Vec<_> = (start..size.min(start + 1000))
            .map(|i| {
                // Fixed permutation keeps id order independent of file/status.
                let id = format!("line-{:016x}", (i as u64).wrapping_mul(0x9e3779b97f4a7c15));
                let source = if i % 2 == 0 {
                    format!("村の入口で待っている。冒険者 {i}、準備はできましたか？")
                } else {
                    format!("Traveller {i}, meet the captain at the northern gate before dawn.")
                };
                let mut entry = StringEntry::new(
                    id,
                    source,
                    PathBuf::from(format!("data/chapter-{:02}.json", i % 40)),
                );
                entry.status = match (i / 40 + i % 40) % 10 {
                    0..=3 => StringStatus::Pending,
                    4..=6 => StringStatus::Translated,
                    7 => StringStatus::Reviewed,
                    8 => StringStatus::Approved,
                    _ => StringStatus::Error,
                };
                if entry.status != StringStatus::Pending {
                    entry.translation = Some(format!(
                        "Viajero {i}, espera junto a la puerta. {}",
                        if i % 13 == 0 {
                            "moonstone"
                        } else {
                            "Adelante."
                        }
                    ));
                    entry.provider_used = Some("fixture-provider".into());
                    entry.translated_at = Some(timestamp);
                }
                entry.created_at = timestamp;
                if matches!(
                    entry.status,
                    StringStatus::Reviewed | StringStatus::Approved
                ) {
                    entry.reviewed_at = Some(timestamp);
                }
                entry.context = Some(format!("Scene {} / speaker {}", i / 40, i % 7));
                entry.tags = vec![
                    if i % 3 == 0 { "ui" } else { "dialogue" }.into(),
                    format!("speaker-{}", i % 7),
                ];
                entry.char_limit = Some(240);
                entry.metadata.insert(
                    "locator".into(),
                    serde_json::json!({"line": i, "scene": i / 40, "speaker": i % 7}),
                );
                entry
                    .metadata
                    .insert("format_id".into(), serde_json::json!("json"));
                entry.metadata.insert(
                    "notes".into(),
                    serde_json::json!(["Keep punctuation", "翻訳メモ", {"optional": true}]),
                );
                entry
            })
            .collect();
        db.save_entries(&entries).unwrap();
    }
}

fn latency_cases(size: usize) -> Vec<(&'static str, EntryFilter)> {
    let first = EntryFilter {
        limit: Some(100),
        offset: Some(0),
        ..Default::default()
    };
    vec![
        ("first", first.clone()),
        (
            "offset50",
            EntryFilter {
                offset: Some(size / 2),
                ..first.clone()
            },
        ),
        (
            "offset95",
            EntryFilter {
                offset: Some(size * 95 / 100),
                ..first.clone()
            },
        ),
        (
            "status",
            EntryFilter {
                status: Some(StringStatus::Translated),
                ..first.clone()
            },
        ),
        (
            "file",
            EntryFilter {
                file_path: Some("data/chapter-07.json".into()),
                ..first.clone()
            },
        ),
        (
            "status_file",
            EntryFilter {
                status: Some(StringStatus::Translated),
                file_path: Some("data/chapter-07.json".into()),
                ..first.clone()
            },
        ),
        (
            "search_latin",
            EntryFilter {
                search: Some("captain".into()),
                ..first.clone()
            },
        ),
        (
            "search_cjk",
            EntryFilter {
                search: Some("冒険者".into()),
                ..first.clone()
            },
        ),
        (
            "search_translation",
            EntryFilter {
                search: Some("moonstone".into()),
                ..first.clone()
            },
        ),
        (
            "search_sparse",
            EntryFilter {
                search: Some("Traveller 9999,".into()),
                ..first.clone()
            },
        ),
        (
            "search_missing",
            EntryFilter {
                search: Some("not-in-seeded-project".into()),
                ..first.clone()
            },
        ),
        (
            "tag",
            EntryFilter {
                tag: Some("ui".into()),
                ..first.clone()
            },
        ),
        (
            "combined",
            EntryFilter {
                status: Some(StringStatus::Translated),
                file_path: Some("data/chapter-07.json".into()),
                tag: Some("dialogue".into()),
                search: Some("captain".into()),
                ..first
            },
        ),
    ]
}

fn latency_plan(db: &Database, sql: &str, params: &[Value]) -> Vec<(i64, i64, i64, String)> {
    lock_connection(&db.conn)
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(rusqlite::params_from_iter(params), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn latency_percentiles(mut samples: Vec<f64>) -> (f64, f64, f64, f64) {
    samples.sort_by(f64::total_cmp);
    let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
    (
        percentile(50),
        percentile(95),
        samples[0],
        samples[samples.len() - 1],
    )
}

#[test]
fn seeded_editor_page_parity_with_legacy_window_query() {
    let db = Database::open_in_memory().unwrap();
    seed_latency_project(&db, 401);
    let mut special = make_entry("quoted-'", "captain 冒険者 % _");
    special.file_path = PathBuf::from("data/menu's.json");
    special.tags = vec!["ui".into(), "ui_label".into()];
    special.translation = Some(String::new());
    special
        .metadata
        .insert("nullable".into(), serde_json::Value::Null);
    db.save_entries(&[special]).unwrap();
    let mut comparisons = 0;
    for status in [
        None,
        Some(StringStatus::Pending),
        Some(StringStatus::Translated),
        Some(StringStatus::Reviewed),
        Some(StringStatus::Approved),
        Some(StringStatus::Error),
    ] {
        for file in [
            None,
            Some("data/chapter-07.json"),
            Some("data/menu's.json"),
            Some("missing"),
        ] {
            for tag in [
                None,
                Some("ui"),
                Some("dialogue"),
                Some("speaker-%"),
                Some("missing"),
            ] {
                for search in [
                    None,
                    Some("captain"),
                    Some("冒険者"),
                    Some("moonstone"),
                    Some(""),
                    Some("%"),
                    Some("_"),
                    Some("missing"),
                ] {
                    let mut filter = EntryFilter {
                        status: status.clone(),
                        file_path: file.map(str::to_owned),
                        tag: tag.map(str::to_owned),
                        search: search.map(str::to_owned),
                        ..Default::default()
                    };
                    let total = db.count_entries(&filter).unwrap();
                    for offset in [
                        None,
                        Some(0),
                        Some(1),
                        Some(total / 2),
                        Some(total * 95 / 100),
                        Some(total),
                        Some(total + 5),
                    ] {
                        for limit in [None, Some(0), Some(1), Some(17), Some(100)] {
                            filter.offset = offset;
                            filter.limit = limit;
                            let (expected, expected_total) =
                                legacy_entries_page(&db, &filter).unwrap();
                            let (actual, actual_total) = db.get_entries_page(&filter).unwrap();
                            assert_eq!(actual_total, expected_total, "{filter:?}");
                            assert_eq!(actual_total, total, "{filter:?}");
                            assert_eq!(
                                serde_json::to_value(actual).unwrap(),
                                serde_json::to_value(expected).unwrap(),
                                "{filter:?}"
                            );
                            comparisons += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(comparisons, 33_600);
}

/// See docs/SQLITE-PERFORMANCE.md. No timing assertions: host load varies.
#[test]
#[ignore = "deterministic 25k/100k SQLite latency benchmark; run in release mode"]
fn benchmark_editor_string_pages() {
    use std::hint::black_box;
    use std::time::Instant;

    let runs = std::env::var("LOCUST_SQLITE_BENCH_RUNS")
        .map(|value| {
            value
                .parse::<usize>()
                .expect("benchmark runs must be an integer")
        })
        .unwrap_or(30);
    assert!(runs >= 20, "at least 20 timed runs per arm are required");
    let trials = std::env::var("LOCUST_SQLITE_BENCH_TRIALS")
        .map(|value| value.parse::<usize>().expect("trials must be an integer"))
        .unwrap_or(1);
    assert!(trials > 0, "at least one trial is required");
    let only_cases: Option<Vec<String>> = std::env::var("LOCUST_SQLITE_BENCH_CASE")
        .ok()
        .map(|value| value.split(',').map(str::to_owned).collect());
    assert!(only_cases.as_ref().is_none_or(|cases| cases
        .iter()
        .all(|case| latency_cases(25_000).iter().any(|(name, _)| name == case))));
    let sizes: Vec<usize> = std::env::var("LOCUST_SQLITE_BENCH_SIZES")
        .unwrap_or_else(|_| "25000,100000".into())
        .split(',')
        .map(|value| {
            value
                .parse()
                .expect("sizes must be comma-separated integers")
        })
        .collect();
    let operations =
        std::env::var("LOCUST_SQLITE_BENCH_OPERATIONS").unwrap_or_else(|_| "page,count".into());
    assert!(operations
        .split(',')
        .all(|op| matches!(op, "page" | "count")));
    let baseline_only = std::env::var_os("LOCUST_SQLITE_BASELINE_ONLY").is_some();
    let parent = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap());
    let dir = tempfile::Builder::new()
        .prefix("sqlite-latency-")
        .tempdir_in(parent)
        .unwrap();
    println!(
        "SQLite {} | warmups=5 runs={runs} per arm trials={trials} interleaved A/B | milliseconds",
        rusqlite::version()
    );
    println!("size,operation,case,trial,before_p50,before_p95,api_p50,api_p95,before_min,before_max,api_min,api_max,paired_delta_pct_p50,paired_delta_pct_p95,paired_delta_pct_min,paired_delta_pct_max,total");
    for size in sizes {
        let db = Database::open(&dir.path().join(format!("{size}.db"))).unwrap();
        seed_latency_project(&db, size);
        lock_connection(&db.conn)
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        for (name, filter) in latency_cases(size) {
            if only_cases
                .as_ref()
                .is_some_and(|cases| !cases.iter().any(|case| case == name))
            {
                continue;
            }
            let (where_clause, params) = entry_where_clause(&filter);
            let count_sql = format!("SELECT COUNT(*) FROM strings {where_clause}");
            let mut page_params = params.clone();
            let mut old_sql = format!(
                "SELECT {ENTRY_COLUMNS}, COUNT(*) OVER () AS total FROM strings {where_clause}"
            );
            append_entry_pagination(&mut old_sql, &mut page_params, &filter);
            let sort_ids = sorts_entry_ids(&filter, Some(db.count_entries(&filter).unwrap()));
            let (api_sql, api_params) = entry_page_sql(&filter, &where_clause, &params, sort_ids);
            let old_plan = latency_plan(&db, &old_sql, &page_params);
            let api_plan = latency_plan(&db, &api_sql, &api_params);
            println!("SQL {size} {name} window: {old_sql:?}");
            println!("SQL {size} {name} api: {api_sql:?}");
            println!("PLAN {size} {name} window: {:?}", old_plan);
            println!("PLAN {size} {name} api: {:?}", api_plan);
            println!(
                "PLAN {size} {name} count: {:?}",
                latency_plan(&db, &count_sql, &params)
            );
            for count_only in [false, true] {
                let operation = if count_only { "count" } else { "page" };
                if !operations.split(',').any(|op| op == operation) {
                    continue;
                }
                let run = |legacy: bool| {
                    if count_only {
                        black_box(db.count_entries(black_box(&filter)).unwrap())
                    } else {
                        let (entries, total) = if legacy {
                            legacy_entries_page(&db, black_box(&filter)).unwrap()
                        } else {
                            db.get_entries_page(black_box(&filter)).unwrap()
                        };
                        black_box(entries);
                        total
                    }
                };
                let mut trial_results = Vec::new();
                for trial in 1..=trials {
                    for _ in 0..5 {
                        run(false);
                        if !baseline_only {
                            run(true);
                        }
                    }
                    let mut before = Vec::with_capacity(runs);
                    let mut after = Vec::with_capacity(runs);
                    let mut total = 0;
                    // Every trial uses this same connection and DB. Reverse the
                    // pair order each iteration, and the first order each trial.
                    for i in 0..runs {
                        for legacy in if (i + trial) % 2 == 0 {
                            [true, false]
                        } else {
                            [false, true]
                        } {
                            if baseline_only && legacy {
                                continue;
                            }
                            let started = Instant::now();
                            total = run(legacy);
                            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                            if legacy {
                                before.push(elapsed);
                            } else {
                                after.push(elapsed);
                            }
                        }
                    }
                    let deltas: Vec<_> = before
                        .iter()
                        .zip(&after)
                        .map(|(old, new)| (new / old - 1.0) * 100.0)
                        .collect();
                    let (p50, p95, min, max) = latency_percentiles(after);
                    let (old50, old95, old_min, old_max) = if baseline_only {
                        (p50, p95, min, max)
                    } else {
                        latency_percentiles(before)
                    };
                    let (delta50, delta95, delta_min, delta_max) = if baseline_only {
                        (0.0, 0.0, 0.0, 0.0)
                    } else {
                        latency_percentiles(deltas)
                    };
                    println!(
                        "{size},{operation},{name},{trial},{old50:.3},{old95:.3},{p50:.3},{p95:.3},{old_min:.3},{old_max:.3},{min:.3},{max:.3},{delta50:.3},{delta95:.3},{delta_min:.3},{delta_max:.3},{total}"
                    );
                    trial_results.push([old50, old95, p50, p95]);
                }
                let spans: Vec<_> = (0..4)
                    .map(|i| {
                        let (_, _, min, max) = latency_percentiles(
                            trial_results.iter().map(|values| values[i]).collect(),
                        );
                        format!("{min:.3}..{max:.3}")
                    })
                    .collect();
                println!(
                    "SPREAD {size} {operation} {name}: before_p50={} before_p95={} api_p50={} api_p95={}",
                    spans[0], spans[1], spans[2], spans[3]
                );
            }
        }
    }
}

// Frozen predecessor SQL builder: independent of the production WHERE,
// pagination and page-query helpers so this catches accidental result changes.
fn pre_next06_page_sql(filter: &EntryFilter) -> (String, Vec<Value>) {
    let mut sql = String::from("SELECT id, source, translation, status, file_path, context, tags, metadata, char_limit, provider_used, created_at, translated_at, reviewed_at, COUNT(*) OVER () AS total FROM strings WHERE 1=1");
    let mut params = Vec::new();
    if let Some(status) = &filter.status {
        sql.push_str(" AND status = ?");
        params.push(Value::Text(status.to_string()));
    }
    if let Some(file) = &filter.file_path {
        sql.push_str(" AND file_path = ?");
        params.push(Value::Text(file.clone()));
    }
    if let Some(tag) = &filter.tag {
        sql.push_str(" AND tags LIKE ?");
        params.push(Value::Text(format!("%\"{tag}\"%")));
    }
    if let Some(search) = &filter.search {
        sql.push_str(" AND (source LIKE ? OR translation LIKE ?)");
        let pattern = format!("%{search}%");
        params.extend([Value::Text(pattern.clone()), Value::Text(pattern)]);
    }
    sql.push_str(" ORDER BY id");
    if let Some(limit) = filter.limit {
        sql.push_str(" LIMIT ?");
        params.push(Value::Integer(limit as i64));
    }
    if let Some(offset) = filter.offset {
        if filter.limit.is_none() {
            sql.push_str(" LIMIT -1");
        }
        sql.push_str(" OFFSET ?");
        params.push(Value::Integer(offset as i64));
    }
    (sql, params)
}

#[test]
fn selective_pages_equal_the_frozen_window_query() {
    let db = Database::open_in_memory().unwrap();
    seed_latency_project(&db, 401);
    let mut with_rows = 0;
    for mask in 2..16 {
        for limit in [None, Some(0), Some(3), Some(100)] {
            for offset in [None, Some(0), Some(2), Some(500)] {
                let filter = EntryFilter {
                    status: (mask & 1 != 0).then_some(StringStatus::Translated),
                    file_path: (mask & 2 != 0).then(|| "data/chapter-07.json".into()),
                    tag: (mask & 4 != 0).then(|| "dialogue".into()),
                    search: (mask & 8 != 0).then(|| "captain".into()),
                    limit,
                    offset,
                };
                let (sql, params) = pre_next06_page_sql(&filter);
                let expected: Vec<(String, usize)> = lock_connection(&db.conn)
                    .prepare(&sql)
                    .unwrap()
                    .query_map(rusqlite::params_from_iter(&params), |row| {
                        Ok((row.get("id")?, row.get("total")?))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                let (entries, total) = db.get_entries_page(&filter).unwrap();
                let (whole, legacy_total) = legacy_entries_page(&db, &filter).unwrap();
                assert_eq!(total, legacy_total, "{filter:?}");
                assert_eq!(
                    serde_json::to_value(&entries).unwrap(),
                    serde_json::to_value(whole).unwrap(),
                    "{filter:?}"
                );
                let page: Vec<_> = entries.into_iter().map(|entry| (entry.id, total)).collect();
                assert_eq!(page, expected, "{filter:?}");
                with_rows += usize::from(!page.is_empty());
            }
        }
    }
    assert!(with_rows > 80, "{with_rows}");
}

#[test]
fn a_rare_status_is_found_by_its_index_and_a_common_one_by_walking_the_ids() {
    let of_status = EntryFilter {
        status: Some(StringStatus::Error),
        ..Default::default()
    };
    assert!(sorts_entry_ids(&of_status, Some(20_000)));
    assert!(!sorts_entry_ids(&of_status, Some(20_001)));
    assert!(!sorts_entry_ids(&EntryFilter::default(), Some(0)));
    let db = Database::open_in_memory().unwrap();
    seed_latency_project(&db, 401);
    for status in [StringStatus::Translated, StringStatus::Error] {
        for (limit, offset) in [(100, 0), (3, 2), (0, 0), (100, 500)] {
            let filter = EntryFilter {
                status: Some(status.clone()),
                limit: Some(limit),
                offset: Some(offset),
                ..Default::default()
            };
            let (where_clause, params) = entry_where_clause(&filter);
            let page = |sort_ids: bool| -> Vec<(String, String)> {
                let (sql, params) = entry_page_sql(&filter, &where_clause, &params, sort_ids);
                lock_connection(&db.conn)
                    .prepare(&sql)
                    .unwrap()
                    .query_map(rusqlite::params_from_iter(&params), |row| {
                        Ok((row.get("id")?, row.get("source")?))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            assert_eq!(page(true), page(false), "{filter:?}");
            let (entries, _) = db.get_entries_page(&filter).unwrap();
            let entries: Vec<_> = entries.into_iter().map(|e| (e.id, e.source)).collect();
            assert_eq!(entries, page(false), "{filter:?}");
            let (sql, params) = entry_page_sql(&filter, &where_clause, &params, true);
            assert!(latency_plan(&db, &sql, &params)
                .iter()
                .any(|(_, _, _, detail)| detail.contains("INDEX idx_strings_status (status=?)")));
        }
    }
}

#[test]
fn search_finds_accented_capitals_and_takes_wildcards_literally() {
    let db = Database::open_in_memory().unwrap();
    let rows = [
        ("accent-upper", "Épico final"),
        ("accent-lower", "un final épico"),
        ("cyrillic", "ПРИВЕТ, мир"),
        ("percent", "Descuento del 50% hoy"),
        ("digits", "Descuento del 505 hoy"),
        ("underscore", "save_slot"),
        ("dash", "save-slot"),
        ("glob", "¿Qué? [A-Z]* é"),
    ];
    let entries: Vec<_> = rows
        .iter()
        .map(|(id, translation)| {
            let mut entry = StringEntry::new(*id, "source", "a.json".into());
            entry.translation = Some((*translation).into());
            entry.status = StringStatus::Translated;
            entry
        })
        .collect();
    db.save_entries(&entries).unwrap();
    for (search, expected) in [
        ("épico", &["accent-lower", "accent-upper"][..]),
        ("ÉPICO", &["accent-lower", "accent-upper"]),
        ("привет", &["cyrillic"]),
        ("50%", &["percent"]),
        ("Save_Slot", &["underscore"]),
        // Pattern characters of the accent-aware search are literal too.
        ("[a-z]* É", &["glob"]),
        ("qué?", &["glob"]),
        ("é*", &[]),
        ("final", &["accent-lower", "accent-upper"]),
    ] {
        let filter = EntryFilter {
            search: Some(search.into()),
            ..Default::default()
        };
        let ids: Vec<_> = db
            .get_entries(&filter)
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(ids, expected, "{search}");
    }
}

#[test]
fn search_reads_whole_rows_only_for_its_page() {
    let db = Database::open_in_memory().unwrap();
    seed_latency_project(&db, 401);
    // EntryFilter has no metadata predicate. Metadata must remain hydrated
    // payload, and a search for a metadata-only value must still match no rows.
    for search in ["captain", "冒険者", "翻訳メモ"] {
        let filter = EntryFilter {
            search: Some(search.into()),
            limit: Some(100),
            offset: Some(0),
            ..Default::default()
        };
        let (before_sql, before_params) = pre_next06_page_sql(&filter);
        let before_plan = latency_plan(&db, &before_sql, &before_params);
        let (where_clause, params) = entry_where_clause(&filter);
        let (after_sql, after_params) = entry_page_sql(&filter, &where_clause, &params, true);
        assert_eq!(before_params, after_params);
        let after_plan = latency_plan(&db, &after_sql, &after_params);
        for plan in [&before_plan, &after_plan] {
            assert!(plan
                .iter()
                .any(|(_, _, _, detail)| detail == "SCAN strings"));
        }
        // The matches are sorted by their ids; only the rows of the page are read whole.
        let by_id = "SEARCH strings USING INDEX sqlite_autoindex_strings_1 (id=?)";
        assert!(after_plan.iter().any(|(_, _, _, detail)| detail == by_id));
        let (before, before_total) = legacy_entries_page(&db, &filter).unwrap();
        let (after, after_total) = db.get_entries_page(&filter).unwrap();
        assert_eq!(before_total, after_total);
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(&after).unwrap()
        );
        if search == "翻訳メモ" {
            assert_eq!(after_total, 0);
        } else {
            assert!(after.iter().all(|row| row.metadata.contains_key("notes")));
        }
    }
}

#[test]
fn guarded_pages_use_covering_counts_and_id_index_without_sorting() {
    let db = Database::open_in_memory().unwrap();
    seed_latency_project(&db, 401);
    for status in [None, Some(StringStatus::Translated)] {
        let filter = EntryFilter {
            status,
            limit: Some(100),
            offset: Some(0),
            ..Default::default()
        };
        let (where_clause, params) = entry_where_clause(&filter);
        let (sql, page_params) = entry_page_sql(&filter, &where_clause, &params, false);
        let count_plan = latency_plan(
            &db,
            &format!("SELECT COUNT(*) FROM strings {where_clause}"),
            &params,
        );
        let page_plan = latency_plan(&db, &sql, &page_params);
        assert!(count_plan
            .iter()
            .any(|(_, _, _, detail)| detail.contains("COVERING INDEX")));
        assert!(page_plan
            .iter()
            .any(|(_, _, _, detail)| detail.contains("USING INDEX sqlite_autoindex_strings_1")));
        assert!(!page_plan
            .iter()
            .any(|(_, _, _, detail)| detail.contains("TEMP B-TREE")));
        for (limit, offset) in [(100, 0), (0, 0), (100, 500)] {
            let page_filter = EntryFilter {
                limit: Some(limit),
                offset: Some(offset),
                ..filter.clone()
            };
            STRINGS_QUERIES.with(|count| count.set(Some(0)));
            let result = db.get_entries_page(&page_filter);
            let queries = STRINGS_QUERIES.with(|count| count.replace(None));
            result.unwrap();
            assert_eq!(queries, Some(2), "{page_filter:?}");
        }
    }
}

#[test]
fn partial_extract_preserves_absent_rows_and_pivot_provenance() {
    let db = Database::open_in_memory().unwrap();
    let mut a = make_entry("a", "日本語A");
    a.translation = Some("English A".into());
    let mut b = make_entry("b", "日本語B");
    b.translation = Some("English B".into());
    db.save_entries(&[a.clone(), b]).unwrap();
    let stats = db.merge_entries_preserving_missing(&[a.clone()]).unwrap();
    assert_eq!(stats.removed, 0);
    assert_eq!(
        db.get_entry("b").unwrap().unwrap().translation.as_deref(),
        Some("English B")
    );
    db.set_project_metadata(
        "extraction_warnings",
        &serde_json::json!(["Unread encrypted TOC"]),
    )
    .unwrap();
    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let path = dir.join("partial-pivot.db");
    db.pivot_to(&path).unwrap();
    let pivot = Database::open(&path).unwrap();
    assert_eq!(
        pivot.get_project_metadata("extraction_warnings").unwrap(),
        Some(serde_json::json!(["Unread encrypted TOC"]))
    );
    pivot.merge_entries_preserving_missing(&[a]).unwrap();
    assert_eq!(pivot.get_entry("b").unwrap().unwrap().source, "English B");
    assert!(pivot
        .merge_entries_preserving_missing(&[make_entry("a", "changed")])
        .is_err());
    assert_eq!(pivot.get_entry("a").unwrap().unwrap().source, "English A");
    assert!(pivot.merge_entries(&[]).is_err());
    assert_eq!(db.merge_entries(&[]).unwrap().removed, 2);
}

#[test]
fn shared_textasset_database_large_roundtrip_has_one_blob_and_shared_memory() {
    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let path = dir.join("shared.db");
    let (original, entries) = shared_textasset_rows(512);
    assert!(original.len() > 32_768);
    let db = Database::open(&path).unwrap();
    db.save_entries(&entries).unwrap();
    let conn = db.conn.lock().unwrap();
    let count: usize = conn
        .query_row("SELECT COUNT(*) FROM textasset_originals", [], |r| r.get(0))
        .unwrap();
    let metadata_size: usize = conn
        .query_row("SELECT MAX(length(metadata)) FROM strings", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
    assert!(metadata_size < 1024);
    drop(conn);
    drop(db);
    let db = Database::open(&path).unwrap();
    let loaded = db.get_entries(&EntryFilter::default()).unwrap();
    let head = loaded[0].textasset_original.as_ref().unwrap();
    for row in &loaded {
        assert!(Arc::ptr_eq(head, row.textasset_original.as_ref().unwrap()));
        assert_eq!(
            crate::textasset_group::original_textasset(row),
            Some(original.as_str())
        );
        assert!(crate::textasset_group::parse_group_meta(row).is_ok());
    }
    // JSON carries the digest only; saving back into its owning DB rehydrates.
    let serialized = serde_json::to_string(&loaded[0]).unwrap();
    let detached: StringEntry = serde_json::from_str(&serialized).unwrap();
    assert!(detached.textasset_original.is_none());
    db.save_entries(&[detached]).unwrap();
}

#[test]
fn textasset_group_query_preserves_order_across_chunks_and_shared_originals() {
    let db = Database::open_in_memory().unwrap();
    let (original, mut entries) = shared_textasset_rows(601);
    for (i, entry) in entries.iter_mut().enumerate() {
        entry.metadata.insert(
            crate::textasset_group::GROUP_ID_KEY.into(),
            serde_json::json!(if i % 2 == 0 { "group-a'" } else { "group-b" }),
        );
    }
    db.save_entries(&entries).unwrap();
    let expected = db.get_entries(&EntryFilter::default()).unwrap();
    let actual = db
        .get_entries_for_textasset_groups(&HashSet::from(["group-b".into(), "group-a'".into()]))
        .unwrap();
    assert_eq!(
        serde_json::to_value(&actual).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    let head = actual[0].textasset_original.as_ref().unwrap();
    for entry in &actual {
        assert!(Arc::ptr_eq(
            head,
            entry.textasset_original.as_ref().unwrap()
        ));
        assert_eq!(head.text(), original);
    }
    assert!(db
        .get_entries_for_textasset_groups(&HashSet::new())
        .unwrap()
        .is_empty());
    assert!(db
        .get_entries_for_textasset_groups(&HashSet::from(["absent".into()]))
        .unwrap()
        .is_empty());
}

#[test]
fn textasset_group_query_rejects_corrupt_unselected_metadata() {
    let db = Database::open_in_memory().unwrap();
    let (_, entries) = shared_textasset_rows(3);
    db.save_entries(&entries).unwrap();
    db.save_entries(&[make_entry("unrelated", "Unrelated")])
        .unwrap();
    let selected = HashSet::from(["shared-group".into()]);
    let deep = format!("{{\"nested\":{}{}}}", "[".repeat(130), "]".repeat(130));
    for metadata in [
        "{",
        "[]",
        "null",
        "\"scalar\"",
        "{\"number\":1e9999}",
        &deep,
        "{\"textasset_group_original\":7}",
        "{\"textasset_group_original_ref\":7}",
        "{\"textasset_group_original_ref\":\"bad\"}",
        "{\"textasset_group_original_bytes\":1}",
    ] {
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE strings SET metadata=?1 WHERE id='unrelated'",
                params![metadata],
            )
            .unwrap();
        assert!(
            db.get_entries(&EntryFilter::default()).is_err(),
            "{metadata}"
        );
        assert!(
            db.get_entries_for_textasset_groups(&selected).is_err(),
            "{metadata}"
        );
    }
    // serde uses the last duplicate key; SQLite json_extract uses the first.
    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE strings SET metadata=?1 WHERE id='unrelated'",
            params!["{\"textasset_group_id\":\"other\",\"textasset_group_id\":\"shared-group\"}"],
        )
        .unwrap();
    assert_eq!(
        db.get_entries_for_textasset_groups(&selected)
            .unwrap()
            .len(),
        4
    );
}

#[test]
fn shared_textasset_partial_pivot_and_merge_preserve_physical_blob_without_leader() {
    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let (original, mut entries) = shared_textasset_rows(256);
    // Only the final row is translated: the group's first row never enters
    // either pivot, so blob ownership cannot depend on a leader row.
    entries.last_mut().unwrap().translation = Some("English last row".into());
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&entries).unwrap();
    let path = dir.join("pivot-one.db");
    db.pivot_to(&path).unwrap();
    let pivot = Database::open(&path).unwrap();
    let id = entries.last().unwrap().id.clone();
    let mut row = pivot.get_entry(&id).unwrap().unwrap();
    assert_eq!(row.source, "English last row");
    assert_eq!(
        crate::textasset_group::original_textasset(&row),
        Some(original.as_str())
    );
    assert_eq!(
        row.injection_source().unwrap(),
        entries.last().unwrap().source
    );
    row.translation = Some("Última fila española".into());
    pivot.save_entries(&[row]).unwrap();
    let path2 = dir.join("pivot-two.db");
    pivot.pivot_to(&path2).unwrap();
    let pivot2 = Database::open(&path2).unwrap();
    pivot2.merge_entries(&entries).unwrap();
    let row = pivot2.get_entry(&id).unwrap().unwrap();
    assert_eq!(row.source, "Última fila española");
    assert_eq!(
        crate::textasset_group::original_textasset(&row),
        Some(original.as_str())
    );
    let patch = crate::textasset_group::patch_from_entry(&row, "Texto final").unwrap();
    let meta = crate::textasset_group::parse_group_meta(&row).unwrap();
    let rebuilt = crate::textasset_group::apply_patches(&meta.original, meta.kind, &[patch]);
    assert!(rebuilt.outcomes[0].1.is_ok());
    assert!(rebuilt.text.starts_with("Menu.K0: 日本語"));
    assert!(rebuilt.text.contains("Menu.K255: Texto final"));
    // Change only an unselected row/padding, keeping the pivot row's source.
    let changed_original = original.replace("Menu.K0:", "Menu.X0:");
    crate::textasset_group::attach_to_entries(
        &mut entries,
        crate::textasset_group::GroupKind::LocLine,
        &changed_original,
        changed_original.len(),
        "shared-group",
    );
    assert!(pivot2
        .merge_entries(&entries)
        .unwrap_err()
        .to_string()
        .contains("source_changed"));
    assert_eq!(
        crate::textasset_group::original_textasset(&pivot2.get_entry(&id).unwrap().unwrap()),
        Some(original.as_str())
    );
}

#[test]
fn shared_textasset_legacy_inline_database_is_readable_and_migrates_on_save() {
    use crate::textasset_group as group;
    let db = Database::open_in_memory().unwrap();
    let (original, entries) = shared_textasset_rows(2);
    db.save_entries(&entries).unwrap();
    let mut legacy_metadata = entries[0].metadata.clone();
    legacy_metadata.remove(group::GROUP_ORIGINAL_REF_KEY);
    legacy_metadata.remove(group::GROUP_ORIGINAL_BYTES_KEY);
    legacy_metadata.insert(
        group::GROUP_ORIGINAL_KEY.into(),
        serde_json::json!(original),
    );
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "UPDATE strings SET metadata=?1",
            params![serde_json::to_string(&legacy_metadata).unwrap()],
        )
        .unwrap();
        conn.execute("DELETE FROM textasset_originals", []).unwrap();
    }
    let loaded = db.get_entries(&EntryFilter::default()).unwrap();
    assert!(Arc::ptr_eq(
        loaded[0].textasset_original.as_ref().unwrap(),
        loaded[1].textasset_original.as_ref().unwrap()
    ));
    db.save_entries(&loaded).unwrap();
    let conn = db.conn.lock().unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM textasset_originals", [], |r| r
            .get::<_, usize>(0))
            .unwrap(),
        1
    );
    assert!(!conn
        .query_row("SELECT metadata FROM strings LIMIT 1", [], |r| r
            .get::<_, String>(0))
        .unwrap()
        .contains("日本語"));
}

#[test]
fn shared_textasset_corrupt_missing_and_oversized_blobs_fail_closed() {
    for attack in ["payload", "length", "missing", "oversized", "reference"] {
        let db = Database::open_in_memory().unwrap();
        let (_, entries) = shared_textasset_rows(2);
        db.save_entries(&entries).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            match attack {
                "payload" => {
                    conn.execute("UPDATE textasset_originals SET payload='corrupt'", [])
                        .unwrap();
                }
                "length" => {
                    conn.execute("UPDATE textasset_originals SET byte_len=1", [])
                        .unwrap();
                }
                "missing" => {
                    conn.execute("DELETE FROM textasset_originals", []).unwrap();
                }
                "oversized" => {
                    conn.execute(
                        "UPDATE textasset_originals SET payload=?1",
                        params!["x".repeat(1_048_577)],
                    )
                    .unwrap();
                }
                "reference" => {
                    conn.execute("UPDATE strings SET metadata=json_set(metadata, '$.textasset_group_original_ref', 'bad')", []).unwrap();
                }
                _ => unreachable!(),
            }
        }
        assert!(db.get_entry(&entries[0].id).is_err(), "{attack}");
        assert!(db.get_entries(&EntryFilter::default()).is_err(), "{attack}");
        assert!(
            db.get_entries_for_textasset_groups(&HashSet::from(["unselected".into()]))
                .is_err(),
            "unselected original must still fail: {attack}"
        );
        if attack != "missing" && attack != "reference" {
            assert!(
                db.save_entries(&entries).is_err(),
                "save must not hide corrupt existing blob: {attack}"
            );
        }
    }
}

#[tokio::test]
async fn an_extraction_replaces_saved_work_only_of_its_own_format() {
    let merged = |outcome| match outcome {
        GuardedMerge::Merged(stats) => stats,
        refused => panic!("{refused:?}"),
    };
    let refused = |translations, recorded: Option<&str>| GuardedMerge::Refused {
        translations,
        recorded: recorded.map(str::to_string),
    };
    let rows = [make_entry("hero", "Hello"), make_entry("mage", "Spell")];
    let menu = [make_entry("menu", "Start")];
    // The rows are known to be of another format, or were saved before Locust
    // recorded which format made them.
    for recorded in [true, false] {
        let db = Database::open_in_memory().unwrap();
        if recorded {
            assert_eq!(
                merged(db.merge_extraction("first", &rows, true, false).unwrap()).added,
                2
            );
        } else {
            db.save_entries(&rows).unwrap();
        }
        assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
        assert!(db.save_translation("mage", "Magia", "mock").await.unwrap());
        let before = db.get_entries(&EntryFilter::default()).unwrap();
        // A partial extraction deletes nothing, but the rows it adds would make
        // this a project of two formats, and each would delete the other's work.
        for (incoming, complete) in [(&[][..], true), (&menu, true), (&menu, false)] {
            assert_eq!(
                db.merge_extraction("second", incoming, complete, false)
                    .unwrap(),
                refused(2, recorded.then_some("first"))
            );
            assert_eq!(
                serde_json::to_value(db.get_entries(&EntryFilter::default()).unwrap()).unwrap(),
                serde_json::to_value(&before).unwrap(),
                "a refused merge writes nothing"
            );
        }

        // Some translated row survives, so this is an ordinary refresh.
        let stats = merged(
            db.merge_extraction("first", &rows[1..], true, false)
                .unwrap(),
        );
        assert_eq!((stats.removed, stats.lost_translations), (1, 1));
        // From here on the format is known: its own extraction is authoritative,
        // even when it finds nothing.
        assert_eq!(
            merged(db.merge_extraction("first", &[], true, false).unwrap()).lost_translations,
            1
        );
        // Without translations there is no work to lose.
        db.merge_extraction("first", &rows, true, false).unwrap();
        assert_eq!(
            merged(db.merge_extraction("second", &menu, true, false).unwrap()).removed,
            2
        );
        // Force replaces the rows of another format.
        assert!(db.save_translation("menu", "Inicio", "mock").await.unwrap());
        assert_eq!(
            merged(db.merge_extraction("first", &rows, true, true).unwrap()).lost_translations,
            1
        );
    }
}

#[tokio::test]
async fn a_partial_extraction_also_says_which_format_made_the_rows() {
    let merged = |outcome| match outcome {
        GuardedMerge::Merged(stats) => stats,
        refused => panic!("{refused:?}"),
    };
    let rows = [make_entry("hero", "Hello"), make_entry("mage", "Spell")];
    let menu = [make_entry("menu", "Start")];

    // The wrong format was opened first. It must not delete what the right one
    // translated since.
    let db = Database::open_in_memory().unwrap();
    merged(db.merge_extraction("wrong", &rows, true, false).unwrap());
    let stats = merged(db.merge_extraction("right", &menu, false, false).unwrap());
    assert_eq!((stats.added, stats.removed), (1, 2));
    assert!(db.save_translation("menu", "Inicio", "mock").await.unwrap());
    assert_eq!(
        db.merge_extraction("wrong", &rows, true, false).unwrap(),
        GuardedMerge::Refused {
            translations: 1,
            recorded: Some("right".into())
        }
    );
    assert_eq!(db.get_stats().unwrap().total, 1);
    // A partial extraction of the same format removes nothing.
    assert_eq!(
        merged(db.merge_extraction("right", &[], false, false).unwrap()).removed,
        0
    );
    assert_eq!(
        merged(db.merge_extraction("right", &[], true, false).unwrap()).lost_translations,
        1
    );

    // Forcing a partial extraction keeps the translations of the other format,
    // so a later complete one must still ask before it removes them.
    let db = Database::open_in_memory().unwrap();
    merged(db.merge_extraction("first", &rows, true, false).unwrap());
    assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
    merged(db.merge_extraction("second", &menu, false, true).unwrap());
    assert!(matches!(
        db.merge_extraction("second", &menu, true, false).unwrap(),
        GuardedMerge::Refused {
            translations: 1,
            ..
        }
    ));

    // An older project opens as before when no file of the game can be read.
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&rows).unwrap();
    assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
    let stats = merged(db.merge_extraction("second", &[], false, false).unwrap());
    assert_eq!((stats.removed, stats.preserved_translations), (0, 0));
    assert!(matches!(
        db.merge_extraction("second", &menu, true, false).unwrap(),
        GuardedMerge::Refused {
            translations: 1,
            recorded: None
        }
    ));
}

/// Rows of a moved Unity game are found by their path inside the game. Another
/// game can have another text at the same place: that does not prove that the
/// project is its own.
#[tokio::test]
async fn another_unity_game_does_not_replace_the_saved_one() {
    let row = |game: &str, id: &str, text: &str| {
        let path = format!("{game}/Build_Data/level0");
        let mut entry = make_entry(id, text);
        entry.file_path = PathBuf::from(&path);
        let identity = serde_json::json!({
            "version": 1, "physical_path": path, "local_id": id, "occurrence": 0,
        });
        entry.metadata.insert("format_id".into(), "unity".into());
        entry.metadata.insert("unity_identity".into(), identity);
        entry
    };
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[
        row("old", "textmesh/1", "Hello"),
        row("old", "textmesh/2", "Bye"),
    ])
    .unwrap();
    assert!(db
        .save_translation("textmesh/1", "Hola", "mock")
        .await
        .unwrap());
    assert!(db
        .save_translation("textmesh/2", "Adiós", "mock")
        .await
        .unwrap());

    let other = [
        row("new", "textmesh/1", "Start"),
        row("new", "textmesh/3", "Options"),
    ];
    assert_eq!(
        db.merge_extraction("unity", &other, true, false).unwrap(),
        GuardedMerge::Refused {
            translations: 2,
            recorded: None
        }
    );
    assert_eq!(db.get_stats().unwrap().total, 2);

    // The same game in another folder, after an update.
    let moved = [
        row("new", "textmesh/1", "Hello"),
        row("new", "textmesh/2", "See you later"),
    ];
    let merged = db.merge_extraction("unity", &moved, true, false).unwrap();
    let GuardedMerge::Merged(stats) = merged else {
        panic!("{merged:?}");
    };
    assert_eq!((stats.added, stats.removed), (0, 0));
    assert_eq!(
        (stats.preserved_translations, stats.stale_source_reset),
        (2, 1)
    );
}

/// A cleared translation is only in the history of its row.
#[tokio::test]
async fn a_partial_extraction_of_another_format_keeps_rows_with_history() {
    let db = Database::open_in_memory().unwrap();
    let rows = [make_entry("hero", "Hello"), make_entry("menu", "Start")];
    db.merge_extraction("right", &rows, true, false).unwrap();
    assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
    db.conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE strings SET translation = NULL, status = 'pending' WHERE id = 'hero'",
            [],
        )
        .unwrap();
    let other = [make_entry("mage", "Spell")];
    let merge = db.merge_extraction("wrong", &other, false, false).unwrap();
    let GuardedMerge::Merged(stats) = merge else {
        panic!("{merge:?}")
    };
    assert_eq!((stats.added, stats.removed), (1, 1));
    assert!(db.get_entry("hero").unwrap().is_some());
    assert!(db.get_entry("menu").unwrap().is_none());
}

/// Two formats can give some rows the same id. The others still hold work.
#[tokio::test]
async fn another_format_is_refused_when_it_has_only_some_of_the_translated_rows() {
    let rows = [make_entry("hero", "Hello"), make_entry("menu", "Start")];
    let db = Database::open_in_memory().unwrap();
    db.merge_extraction("right", &rows, true, false).unwrap();
    for (id, text) in [("hero", "Hola"), ("menu", "Inicio")] {
        assert!(db.save_translation(id, text, "mock").await.unwrap());
    }
    let other = [make_entry("hero", "Hello"), make_entry("mage", "Spell")];
    for complete in [true, false] {
        assert_eq!(
            db.merge_extraction("wrong", &other, complete, false)
                .unwrap(),
            GuardedMerge::Refused {
                translations: 1,
                recorded: Some("right".into())
            }
        );
    }
    assert_eq!(db.get_stats().unwrap().total, 2);
}

#[tokio::test]
async fn test_merge_entries_preserves_translations_and_status() {
    let db = Database::open_in_memory().unwrap();
    let mut first = make_entry("hero", "Hello");
    first.context = Some("old-ctx".into());
    db.save_entries(&[first, make_entry("gone", "Disappears")])
        .unwrap();
    assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
    db.update_entry_status("hero", StringStatus::Approved)
        .await
        .unwrap();

    let mut refreshed = make_entry("hero", "Hello");
    refreshed.context = Some("new-ctx".into());
    refreshed.file_path = PathBuf::from("data/Actors.json");
    refreshed.tags = vec!["ui".into()];
    let fresh = make_entry("mage", "Spell");
    let stats = db.merge_entries(&[refreshed, fresh]).unwrap();

    assert_eq!(stats.added, 1);
    assert_eq!(stats.updated, 1);
    assert_eq!(stats.removed, 1);
    assert_eq!(stats.stale_source_reset, 0);
    assert_eq!(stats.preserved_translations, 1);
    assert_eq!(stats.lost_translations, 0);

    let hero = db.get_entry("hero").unwrap().unwrap();
    assert_eq!(hero.translation.as_deref(), Some("Hola"));
    assert_eq!(hero.status, StringStatus::Approved);
    assert_eq!(hero.provider_used.as_deref(), Some("mock"));
    assert_eq!(hero.context.as_deref(), Some("new-ctx"));
    assert_eq!(hero.file_path, PathBuf::from("data/Actors.json"));
    assert_eq!(hero.tags, vec!["ui".to_string()]);
    assert!(hero.translated_at.is_some());

    assert!(db.get_entry("gone").unwrap().is_none());
    let mage = db.get_entry("mage").unwrap().unwrap();
    assert_eq!(mage.status, StringStatus::Pending);
    assert!(mage.translation.is_none());
}

#[test]
fn merge_entries_writes_only_changed_rows() {
    let db = Database::open_in_memory().unwrap();
    let unchanged = make_entry("unchanged", "Hello");
    let mut changed = make_entry("changed", "Goodbye");
    db.save_entries(&[unchanged.clone(), changed.clone()])
        .unwrap();

    changed.context = Some("new context".into());
    let before: i64 = lock_connection(&db.conn)
        .query_row("SELECT total_changes()", [], |row| row.get(0))
        .unwrap();
    let stats = db
        .merge_entries(&[unchanged.clone(), changed.clone()])
        .unwrap();
    let after: i64 = lock_connection(&db.conn)
        .query_row("SELECT total_changes()", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stats.updated, 1);
    // total_changes() includes trigger writes: one string row plus one
    // project_content_revision bump.
    assert_eq!(after - before, 2, "only the changed row should be written");

    let stats = db.merge_entries(&[unchanged, changed]).unwrap();
    let final_changes: i64 = lock_connection(&db.conn)
        .query_row("SELECT total_changes()", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stats.updated, 0);
    assert_eq!(
        final_changes - after,
        0,
        "an unchanged reopen should write no rows"
    );
}

#[tokio::test]
async fn test_merge_entries_stale_source_keeps_translation_resets_status() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("npc", "Welcome")]).unwrap();
    assert!(db
        .save_translation("npc", "Bienvenido", "mock")
        .await
        .unwrap());
    db.update_entry_status("npc", StringStatus::Approved)
        .await
        .unwrap();

    let stats = db
        .merge_entries(&[make_entry("npc", "Welcome, traveler")])
        .unwrap();
    assert_eq!(stats.stale_source_reset, 1);
    assert_eq!(stats.updated, 1);
    assert_eq!(stats.preserved_translations, 1);
    assert_eq!(stats.lost_translations, 1);
    assert_eq!(stats.added, 0);
    assert_eq!(stats.removed, 0);

    let npc = db.get_entry("npc").unwrap().unwrap();
    assert_eq!(npc.source, "Welcome, traveler");
    assert_eq!(npc.translation.as_deref(), Some("Bienvenido"));
    assert_eq!(npc.status, StringStatus::Pending);
    assert_eq!(npc.provider_used.as_deref(), Some("mock"));
}

/// Rows of one script, `first` lines from its beginning.
fn script(first: usize, lines: &[&str]) -> Vec<StringEntry> {
    let rows = lines.iter().enumerate();
    rows.map(|(line, text)| make_entry(&format!("script.rpy#{}", first + line), text))
        .collect()
}

async fn translated_script(lines: &[&str]) -> Database {
    let db = Database::open_in_memory().unwrap();
    let rows = script(1, lines);
    db.merge_entries(&rows).unwrap();
    for row in &rows {
        let text = format!("es:{}:{}", row.id, row.source);
        assert!(db.save_translation(&row.id, &text, "mock").await.unwrap());
        db.update_entry_status(&row.id, StringStatus::Approved)
            .await
            .unwrap();
    }
    db
}

fn translation(db: &Database, id: &str) -> Option<String> {
    db.get_entry(id).unwrap().unwrap().translation
}

#[tokio::test]
async fn an_update_moves_translations_with_their_lines() {
    let lines = ["One", "...", "Two", "...", "Three", "Four"];
    for place in 0..=lines.len() {
        let db = translated_script(&lines).await;
        let mut updated = lines.to_vec();
        updated.insert(place, "New line");
        let stats = db.merge_entries(&script(1, &updated)).unwrap();
        assert_eq!(
            (stats.added, stats.updated, stats.removed),
            (1, lines.len() - place, 0),
            "{place}"
        );
        assert_eq!((stats.stale_source_reset, stats.lost_translations), (0, 0));
        assert_eq!(stats.preserved_translations, lines.len());
        for (line, text) in lines.iter().enumerate() {
            let now = line + 1 + usize::from(line >= place);
            let row = db.get_entry(&format!("script.rpy#{now}")).unwrap().unwrap();
            let before = format!("es:script.rpy#{}:{text}", line + 1);
            assert_eq!(row.source, *text);
            assert_eq!(row.translation.as_deref(), Some(before.as_str()), "{place}");
            assert_eq!(row.status, StringStatus::Approved);
            assert_eq!(row.provider_used.as_deref(), Some("mock"));
            // The first translation and its approval.
            let history = db.get_string_history(&row.id, 50).unwrap();
            assert_eq!(history.len(), 2, "{place}");
            assert!(history.iter().all(|step| step.entry_id == row.id));
        }
        let new = format!("script.rpy#{}", place + 1);
        assert_eq!(translation(&db, &new), None);
        assert!(db.get_string_history(&new, 50).unwrap().is_empty());
        // Nothing moves the second time.
        let stats = db.merge_entries(&script(1, &updated)).unwrap();
        assert_eq!((stats.added, stats.updated, stats.removed), (0, 0, 0));
    }
}

#[tokio::test]
async fn an_update_with_removed_edited_and_moved_lines_keeps_each_translation_in_its_place() {
    let db = translated_script(&["One", "Two", "Three", "Four", "Five", "Six"]).await;
    let issue = |line: usize| crate::models::ValidationIssue {
        entry_id: format!("script.rpy#{line}"),
        kind: crate::models::ValidationKind::EmptyTranslation,
        message: format!("about {line}"),
        source: None,
    };
    db.save_validation_issues(&[issue(3), issue(6)])
        .await
        .unwrap();

    // "Two" is gone, "Three" was edited, "Five" comes after "Six", and there is a new end.
    let stats = db
        .merge_entries(&script(
            1,
            &["One", "Three!", "Four", "Six", "Five", "End", "Credits"],
        ))
        .unwrap();
    let text = |id| translation(&db, id);
    assert_eq!(text("script.rpy#1").unwrap(), "es:script.rpy#1:One");
    assert_eq!(text("script.rpy#3").unwrap(), "es:script.rpy#4:Four");
    assert_eq!(text("script.rpy#4").unwrap(), "es:script.rpy#6:Six");
    assert_eq!(text("script.rpy#5").unwrap(), "es:script.rpy#5:Five");
    assert_eq!(
        (text("script.rpy#6"), text("script.rpy#7")),
        (None, None),
        "new lines do not get the translation of another one"
    );
    // Two lines were there and one is now: nothing tells which of them it was, so
    // the one at the same place is proposed and has to be checked.
    let edited = db.get_entry("script.rpy#2").unwrap().unwrap();
    assert_eq!(edited.status, StringStatus::Pending);
    assert_eq!(edited.translation.unwrap(), "es:script.rpy#2:Two");
    assert!(edited.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
    assert_eq!((stats.removed, stats.removed_translations), (1, 1));
    assert_eq!((stats.stale_source_reset, stats.added), (1, 2));

    // The problem of the line that is gone does not pass to "Four", now in its place.
    let issues = db.get_validation_issues(None).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].entry_id, "script.rpy#4");
}

#[tokio::test]
async fn an_update_keeps_an_edited_line_with_its_translation_when_it_also_moved() {
    let db = translated_script(&["One", "Two", "Three"]).await;
    let stats = db
        .merge_entries(&script(1, &["New", "One", "Two, edited", "Three"]))
        .unwrap();
    assert_eq!((stats.added, stats.removed), (1, 0));
    assert_eq!((stats.stale_source_reset, stats.lost_translations), (1, 1));
    let edited = db.get_entry("script.rpy#3").unwrap().unwrap();
    assert_eq!(edited.translation.as_deref(), Some("es:script.rpy#2:Two"));
    assert_eq!(edited.status, StringStatus::Pending);
    assert_eq!(
        translation(&db, "script.rpy#4").unwrap(),
        "es:script.rpy#3:Three"
    );
}

/// Rows with ids that a change in another place does not move.
fn stable_rows(rows: &[(&str, &str)]) -> Vec<StringEntry> {
    let row = |(id, text): &(&str, &str)| make_entry(id, text);
    rows.iter().map(row).collect()
}

#[tokio::test]
async fn an_update_does_not_give_the_place_of_an_unchanged_line_to_an_equal_one() {
    let (first, second) = ("Map001.json#event_1#msg", "Map001.json#event_2#msg");
    let third = ("Map001.json#event_3#msg", "Good night.");
    for others in [&[third][..], &[]] {
        for translate_first in [false, true] {
            for complete in [true, false] {
                let db = Database::open_in_memory().unwrap();
                let mut rows = vec![(first, "Locked."), (second, "Locked.")];
                rows.extend(others);
                db.merge_entries(&stable_rows(&rows)).unwrap();
                assert!(db.save_translation(second, "B", "mock").await.unwrap());
                if translate_first {
                    assert!(db.save_translation(first, "A", "mock").await.unwrap());
                }
                let now = stable_rows(&rows[1..]);
                let removes = complete && translate_first;
                assert_eq!(db.may_remove_translations(&now, complete).unwrap(), removes);
                let stats = if complete {
                    db.merge_entries(&now).unwrap()
                } else {
                    db.merge_entries_preserving_missing(&now).unwrap()
                };
                assert_eq!(translation(&db, second).as_deref(), Some("B"));
                assert_eq!(db.get_string_history(second, 9).unwrap().len(), 1);
                assert_eq!(stats.removed_translations, usize::from(removes));
                assert_eq!(db.get_entry(first).unwrap().is_none(), complete);
            }
        }
    }
}

#[tokio::test]
async fn an_update_keeps_equal_lines_apart_when_their_ids_are_stable() {
    let db = Database::open_in_memory().unwrap();
    let id = |event: usize| format!("Map001.json#event_{event}#msg");
    let rows = |events: &[(usize, &str)]| -> Vec<StringEntry> {
        let row = |(event, text): &(usize, &str)| make_entry(&id(*event), text);
        events.iter().map(row).collect()
    };
    db.merge_entries(&rows(&[(1, "Locked."), (2, "Locked."), (3, "Good night.")]))
        .unwrap();
    for event in 1..=3 {
        let text = format!("es:{event}");
        assert!(db
            .save_translation(&id(event), &text, "mock")
            .await
            .unwrap());
    }
    // The first event is gone, and a new one has the same text.
    db.merge_entries(&rows(&[(2, "Locked."), (3, "Good night."), (9, "Locked.")]))
        .unwrap();
    assert_eq!(translation(&db, &id(2)).unwrap(), "es:2");
    assert_eq!(translation(&db, &id(3)).unwrap(), "es:3");
    assert_eq!(translation(&db, &id(9)).unwrap(), "es:1");
}

#[tokio::test]
async fn an_incomplete_update_does_not_move_the_lines_of_a_part_that_was_not_read() {
    let db = Database::open_in_memory().unwrap();
    let (one, two) = ("scripts.rpa#ch1.rpyc#s0", "scripts.rpa#ch2.rpyc#s0");
    db.merge_entries(&stable_rows(&[(one, "..."), (two, "...")]))
        .unwrap();
    assert!(db.save_translation(one, "one", "mock").await.unwrap());
    assert!(db.save_translation(two, "two", "mock").await.unwrap());
    // The first chapter cannot be read, and the second one has a new line.
    let now = stable_rows(&[(two, "New"), ("scripts.rpa#ch2.rpyc#s1", "...")]);
    db.merge_entries_preserving_missing(&now).unwrap();
    assert_eq!(translation(&db, one).unwrap(), "one");
    assert_eq!(translation(&db, "scripts.rpa#ch2.rpyc#s1").unwrap(), "two");
}

#[tokio::test]
async fn an_update_keeps_the_lines_of_a_passage_that_has_another_number() {
    let db = Database::open_in_memory().unwrap();
    let saved = [
        ("passage_1#Start#0", "Hello."),
        ("passage_2#Shop#0", "Welcome."),
        ("passage_2#Shop#1", "Buy"),
        ("passage_3#Map#1#0", "North"),
    ];
    db.merge_entries(&stable_rows(&saved)).unwrap();
    for (id, text) in saved {
        let text = format!("es:{text}");
        assert!(db.save_translation(id, &text, "mock").await.unwrap());
    }
    // Twine numbers the passages again after a new one.
    let now = [
        ("passage_1#Start#0", "Hello."),
        ("passage_2#Garden#0", "Buy"),
        ("passage_3#Shop#0", "Welcome."),
        ("passage_3#Shop#1", "New"),
        ("passage_3#Shop#2", "Buy"),
        ("passage_4#Map#1#0", "To the north"),
    ];
    let stats = db.merge_entries(&stable_rows(&now)).unwrap();
    assert_eq!((stats.added, stats.removed), (2, 0));
    assert_eq!(translation(&db, "passage_1#Start#0").unwrap(), "es:Hello.");
    assert_eq!(translation(&db, "passage_2#Garden#0"), None);
    assert_eq!(translation(&db, "passage_3#Shop#0").unwrap(), "es:Welcome.");
    assert_eq!(translation(&db, "passage_3#Shop#1"), None);
    assert_eq!(translation(&db, "passage_3#Shop#2").unwrap(), "es:Buy");
    // An edited text keeps the old translation for review.
    let edited = db.get_entry("passage_4#Map#1#0").unwrap().unwrap();
    assert_eq!(edited.translation.as_deref(), Some("es:North"));
    assert_eq!(edited.status, StringStatus::Pending);
}

/// Two passages can have the same name. Then only the number tells them apart.
#[tokio::test]
async fn an_update_does_not_mix_passages_with_the_same_name() {
    let db = Database::open_in_memory().unwrap();
    let saved = [("passage_3#Shop#0", "One"), ("passage_7#Shop#0", "Two")];
    db.merge_entries(&stable_rows(&saved)).unwrap();
    for (id, text) in saved {
        let text = format!("es:{text}");
        assert!(db.save_translation(id, &text, "mock").await.unwrap());
    }
    let now = [("passage_3#Shop#0", "Three"), ("passage_7#Shop#0", "Four")];
    let stats = db.merge_entries(&stable_rows(&now)).unwrap();
    assert_eq!((stats.added, stats.removed), (0, 0));
    assert_eq!(translation(&db, "passage_3#Shop#0").unwrap(), "es:One");
    assert_eq!(translation(&db, "passage_7#Shop#0").unwrap(), "es:Two");
    // With other numbers, one of them is found and nothing fails.
    let now = [("passage_4#Shop#0", "Five"), ("passage_8#Shop#0", "Six")];
    let stats = db.merge_entries(&stable_rows(&now)).unwrap();
    assert_eq!((stats.added, stats.removed), (1, 1));
}

#[tokio::test]
async fn an_update_moves_rows_only_inside_their_file_and_kind() {
    let db = Database::open_in_memory().unwrap();
    let event = |command: usize, kind: &str, text: &str| {
        make_entry(
            &format!("Map001.json#0#event_2#page_0#cmd_{command}{kind}"),
            text,
        )
    };
    db.merge_entries(&[
        event(1, "#msg", "Yes"),
        event(10, "#choice_0", "Yes"),
        event(10, "#choice_1", "No"),
        make_entry("Map002.json#displayName", "Forest"),
    ])
    .unwrap();
    for row in db.get_entries(&EntryFilter::default()).unwrap() {
        let text = format!("es:{}", row.id);
        assert!(db.save_translation(&row.id, &text, "mock").await.unwrap());
    }
    // An incomplete extraction, without the second map.
    let stats = db
        .merge_entries_preserving_missing(&[
            event(1, "#msg", "New"),
            event(3, "#msg", "Yes"),
            event(12, "#choice_0", "Yes"),
            event(12, "#choice_1", "No"),
            make_entry("Map003.json#displayName", "Forest"),
        ])
        .unwrap();
    assert_eq!((stats.added, stats.removed), (2, 0));
    let at = |command: usize, kind: &str| {
        translation(&db, &event(command, kind, "").id).unwrap_or_default()
    };
    assert_eq!(at(1, "#msg"), "");
    assert!(at(3, "#msg").ends_with("#cmd_1#msg"));
    assert!(at(12, "#choice_0").ends_with("#cmd_10#choice_0"));
    assert!(at(12, "#choice_1").ends_with("#cmd_10#choice_1"));
    assert_eq!(translation(&db, "Map003.json#displayName"), None);
    assert!(translation(&db, "Map002.json#displayName").is_some());
}

#[tokio::test]
async fn merge_entries_counts_translations_lost_to_removal_or_pending_reset() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[
        make_entry("reset", "Hello"),
        make_entry("drop", "Goodbye"),
        make_entry("plain", "Stay"),
    ])
    .unwrap();
    assert!(db.save_translation("reset", "Hola", "mock").await.unwrap());
    assert!(db.save_translation("drop", "Adiós", "mock").await.unwrap());

    let stats = db
        .merge_entries(&[make_entry("reset", "Hello!"), make_entry("plain", "Stay")])
        .unwrap();
    assert_eq!(stats.stale_source_reset, 1);
    assert_eq!(stats.removed, 1);
    assert_eq!(stats.lost_translations, 2);
    assert_eq!(stats.preserved_translations, 1);

    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("reset", "Hello"), make_entry("keep", "Goodbye")])
        .unwrap();
    assert!(db.save_translation("reset", "Hola", "mock").await.unwrap());
    assert!(db.save_translation("keep", "Adiós", "mock").await.unwrap());
    let stats = db
        .merge_entries_preserving_missing(&[make_entry("reset", "Hello!")])
        .unwrap();
    assert_eq!(stats.removed, 0);
    assert_eq!(stats.stale_source_reset, 1);
    assert_eq!(stats.lost_translations, 1);
}

#[test]
fn test_save_and_get_entries() {
    let db = Database::open_in_memory().unwrap();
    let entries = vec![
        make_entry("a", "Hello"),
        make_entry("b", "World"),
        make_entry("c", "Test"),
    ];
    let count = db.save_entries(&entries).unwrap();
    assert_eq!(count, 3);
    let all = db.get_entries(&EntryFilter::default()).unwrap();
    assert_eq!(all.len(), 3);
}

#[test]
fn test_save_entries_deduplication() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("dup", "First")]).unwrap();
    db.save_entries(&[make_entry("dup", "Second")]).unwrap();
    let all = db.get_entries(&EntryFilter::default()).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].source, "Second");
}

#[test]
fn test_filter_by_status() {
    let db = Database::open_in_memory().unwrap();
    let mut translated = make_entry("t1", "Translated one");
    translated.status = StringStatus::Translated;
    db.save_entries(&[
        make_entry("p1", "Pending one"),
        make_entry("p2", "Pending two"),
        translated,
    ])
    .unwrap();
    let filter = EntryFilter {
        status: Some(StringStatus::Pending),
        ..Default::default()
    };
    let results = db.get_entries(&filter).unwrap();
    assert_eq!(results.len(), 2);
}

#[test]
fn test_filter_by_search() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("s1", "hello world"), make_entry("s2", "goodbye")])
        .unwrap();
    let filter = EntryFilter {
        search: Some("hello".to_string()),
        ..Default::default()
    };
    let results = db.get_entries(&filter).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, "s1");
}

#[test]
fn test_filter_limit_offset() {
    let db = Database::open_in_memory().unwrap();
    let entries: Vec<StringEntry> = (0..5)
        .map(|i| make_entry(&format!("e{}", i), &format!("Entry {}", i)))
        .collect();
    db.save_entries(&entries).unwrap();
    let filter = EntryFilter {
        limit: Some(2),
        offset: Some(2),
        ..Default::default()
    };
    let results = db.get_entries(&filter).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].id, "e2");
    assert_eq!(results[1].id, "e3");
}

#[test]
fn test_get_entries_page_strings_query_count() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[
        make_entry("c", "hello three"),
        make_entry("a", "hello one"),
        make_entry("b", "hello two"),
        make_entry("d", "unrelated"),
    ])
    .unwrap();
    for (search, limit, offset, expected_len, expected_total, expected_queries) in [
        ("hello", 1, 1, 1, 3, 1),
        ("hello", 1, 3, 0, 3, 2),
        ("hello", 1, 30, 0, 3, 2),
        ("missing", 1, 0, 0, 0, 2),
        ("hello", 0, 0, 0, 3, 2),
    ] {
        let filter = EntryFilter {
            search: Some(search.into()),
            limit: Some(limit),
            offset: Some(offset),
            ..Default::default()
        };
        STRINGS_QUERIES.with(|count| count.set(Some(0)));
        let result = db.get_entries_page(&filter);
        let queries = STRINGS_QUERIES.with(|count| count.replace(None));
        let (entries, total) = result.unwrap();
        assert_eq!(
            queries,
            Some(expected_queries),
            "strings query count for {filter:?}"
        );
        assert_eq!(entries.len(), expected_len, "{filter:?}");
        assert_eq!(total, expected_total, "{filter:?}");
    }
}

#[test]
fn test_get_entries_page_matches_entries_and_count() {
    let db = Database::open_in_memory().unwrap();
    let mut a = make_entry("a", "source-only needle");
    a.file_path = PathBuf::from("data/menu's.json");
    a.tags = vec!["ui".into(), "dialogue".into()];
    let mut b = make_entry("b", "Other source");
    b.translation = Some("translation-only needle".into());
    b.status = StringStatus::Translated;
    b.file_path = PathBuf::from("data/other.json");
    b.tags = vec!["ui_label".into()];
    let mut c = a.clone();
    c.id = "c".into();
    c.source = "Another needle".into();
    c.translation = Some("Listo".into());
    c.status = StringStatus::Translated;
    c.context = Some("Menu title".into());
    c.char_limit = Some(42);
    c.provider_used = Some("test-provider".into());
    c.translated_at = Some(Utc::now());
    c.reviewed_at = Some(Utc::now());
    c.metadata
        .insert("custom".into(), serde_json::json!([1, "two"]));
    let mut d = make_entry("d", "Unrelated");
    d.status = StringStatus::Approved;
    db.save_entries(&[d, c, b, a]).unwrap();

    let cases: Vec<(EntryFilter, &[&str], usize)> = vec![
        (EntryFilter::default(), &["a", "b", "c", "d"], 4),
        (
            EntryFilter {
                status: Some(StringStatus::Translated),
                ..Default::default()
            },
            &["b", "c"],
            2,
        ),
        (
            EntryFilter {
                file_path: Some("data/menu's.json".into()),
                ..Default::default()
            },
            &["a", "c"],
            2,
        ),
        (
            EntryFilter {
                tag: Some("ui".into()),
                ..Default::default()
            },
            &["a", "c"],
            2,
        ),
        (
            EntryFilter {
                search: Some("source-only".into()),
                ..Default::default()
            },
            &["a"],
            1,
        ),
        (
            EntryFilter {
                search: Some("translation-only".into()),
                ..Default::default()
            },
            &["b"],
            1,
        ),
        (
            EntryFilter {
                search: Some("missing".into()),
                ..Default::default()
            },
            &[],
            0,
        ),
        (
            EntryFilter {
                limit: Some(2),
                offset: Some(1),
                ..Default::default()
            },
            &["b", "c"],
            4,
        ),
        (
            EntryFilter {
                limit: Some(2),
                offset: Some(4),
                ..Default::default()
            },
            &[],
            4,
        ),
        (
            EntryFilter {
                limit: Some(2),
                offset: Some(9),
                ..Default::default()
            },
            &[],
            4,
        ),
        (
            EntryFilter {
                offset: Some(2),
                ..Default::default()
            },
            &["c", "d"],
            4,
        ),
        (
            EntryFilter {
                limit: Some(0),
                ..Default::default()
            },
            &[],
            4,
        ),
        (
            EntryFilter {
                search: Some("needle".into()),
                limit: Some(1),
                offset: Some(1),
                ..Default::default()
            },
            &["b"],
            3,
        ),
        (
            EntryFilter {
                search: Some("needle".into()),
                limit: Some(1),
                offset: Some(3),
                ..Default::default()
            },
            &[],
            3,
        ),
        (
            EntryFilter {
                search: Some("needle".into()),
                offset: Some(9),
                ..Default::default()
            },
            &[],
            3,
        ),
        (
            EntryFilter {
                search: Some("source%only".into()),
                ..Default::default()
            },
            &[],
            0,
        ),
        (
            EntryFilter {
                search: Some(String::new()),
                ..Default::default()
            },
            &["a", "b", "c", "d"],
            4,
        ),
        (
            EntryFilter {
                status: Some(StringStatus::Translated),
                file_path: Some("data/menu's.json".into()),
                tag: Some("ui".into()),
                search: Some("needle".into()),
                limit: Some(1),
                offset: Some(0),
            },
            &["c"],
            1,
        ),
    ];
    for (filter, ids, expected_total) in cases {
        let expected_entries = db.get_entries(&filter).unwrap();
        let count = db.count_entries(&filter).unwrap();
        let (entries, total) = db.get_entries_page(&filter).unwrap();
        assert_eq!(total, count, "{filter:?}");
        assert_eq!(total, expected_total, "{filter:?}");
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ids,
            "{filter:?}"
        );
        assert_eq!(
            serde_json::to_value(&entries).unwrap(),
            serde_json::to_value(&expected_entries).unwrap(),
            "{filter:?}"
        );
    }
    let empty = Database::open_in_memory().unwrap();
    let (entries, total) = empty.get_entries_page(&EntryFilter::default()).unwrap();
    assert!(entries.is_empty());
    assert_eq!(total, 0);
}

#[test]
fn test_get_entries_page_preserves_shared_originals_and_errors() {
    let db = Database::open_in_memory().unwrap();
    let (original, entries) = shared_textasset_rows(4);
    db.save_entries(&entries).unwrap();
    let filter = EntryFilter {
        limit: Some(2),
        offset: Some(1),
        ..Default::default()
    };
    let expected = db.get_entries(&filter).unwrap();
    let (page, total) = db.get_entries_page(&filter).unwrap();
    assert_eq!(total, 4);
    assert_eq!(page.len(), 2);
    assert_eq!(
        serde_json::to_value(&page).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    let head = page[0].textasset_original.as_ref().unwrap();
    // A page of one file is read by another query.
    let of_file = EntryFilter {
        file_path: Some(page[0].file_path.to_string_lossy().into_owned()),
        ..filter.clone()
    };
    let (filtered, _) = db.get_entries_page(&of_file).unwrap();
    assert_eq!(filtered.len(), 2);
    for entry in &filtered {
        let restored = entry.textasset_original.as_ref().unwrap();
        assert_eq!(restored.text(), original);
    }
    for entry in &page {
        let restored = entry.textasset_original.as_ref().unwrap();
        assert!(Arc::ptr_eq(head, restored));
        assert_eq!(restored.text(), original);
    }
    for metadata in ["{", r#"{"textasset_group_original_ref":"missing"}"#] {
        lock_connection(&db.conn)
            .execute(
                "UPDATE strings SET metadata = ?1 WHERE id = ?2",
                params![metadata, page[0].id],
            )
            .unwrap();
        assert_eq!(
            db.get_entries_page(&filter).unwrap_err().to_string(),
            db.get_entries(&filter).unwrap_err().to_string()
        );
    }
}

#[tokio::test]
async fn strings_atomic_edit_status_failure_rolls_back_row_and_history() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("atomic", "Hello")]).unwrap();
    db.save_translation("atomic", "Old", "previous")
        .await
        .unwrap();
    db.update_entry_status("atomic", StringStatus::Reviewed)
        .await
        .unwrap();
    let mut entry = db.get_entry("atomic").unwrap().unwrap();
    entry.metadata.insert(
        STALE_TRANSLATION_METADATA_KEY.into(),
        serde_json::json!({"source": "Old source"}),
    );
    db.save_entries(&[entry]).unwrap();
    let before = serde_json::to_value(db.get_entry("atomic").unwrap().unwrap()).unwrap();
    let history = serde_json::to_value(db.get_string_history("atomic", 50).unwrap()).unwrap();
    db.conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_approved AFTER UPDATE OF status ON strings
         WHEN NEW.status = 'approved'
         BEGIN SELECT RAISE(FAIL, 'simulated status failure'); END;",
        )
        .unwrap();

    let error = db
        .save_translation_and_status_if_unchanged(
            "atomic",
            "New",
            "manual",
            Some(StringStatus::Approved),
            Some(Some("Old".into())),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("simulated status failure"));
    assert_eq!(
        serde_json::to_value(db.get_entry("atomic").unwrap().unwrap()).unwrap(),
        before
    );
    assert_eq!(
        serde_json::to_value(db.get_string_history("atomic", 50).unwrap()).unwrap(),
        history
    );
}

#[tokio::test]
async fn strings_atomic_edit_updates_fields_and_records_one_final_revision() {
    for status in [
        StringStatus::Pending,
        StringStatus::Translated,
        StringStatus::Reviewed,
        StringStatus::Approved,
        StringStatus::Error,
    ] {
        let db = Database::open_in_memory().unwrap();
        let mut entry = make_entry("atomic", "Hello");
        entry.metadata.insert(
            STALE_TRANSLATION_METADATA_KEY.into(),
            serde_json::json!({"source": "Old source"}),
        );
        db.save_entries(&[entry]).unwrap();
        assert_eq!(
            db.save_translation_and_status_if_unchanged(
                "atomic",
                "Hola",
                "manual",
                Some(status.clone()),
                Some(None),
            )
            .await
            .unwrap(),
            TranslationSaveOutcome::Updated
        );
        let saved = db.get_entry("atomic").unwrap().unwrap();
        assert_eq!(saved.translation.as_deref(), Some("Hola"));
        assert_eq!(saved.status, status);
        assert_eq!(saved.provider_used.as_deref(), Some("manual"));
        assert!(saved.translated_at.is_some());
        assert_eq!(
            saved.reviewed_at.is_some(),
            matches!(status, StringStatus::Reviewed | StringStatus::Approved)
        );
        assert!(!saved.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
        let history = db.get_string_history("atomic", 50).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].old_translation, None);
        assert_eq!(history[0].new_translation.as_deref(), Some("Hola"));
        assert_eq!(history[0].old_status.as_deref(), Some("pending"));
        assert_eq!(history[0].new_status, Some(status.to_string()));
        assert_eq!(history[0].provider.as_deref(), Some("manual"));
    }
}

#[tokio::test]
async fn strings_atomic_edit_stale_guard_preserves_every_field_and_history() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("atomic", "Hello")]).unwrap();
    db.save_translation("atomic", "Current", "previous")
        .await
        .unwrap();
    db.update_entry_status("atomic", StringStatus::Approved)
        .await
        .unwrap();
    let before = serde_json::to_value(db.get_entry("atomic").unwrap().unwrap()).unwrap();
    let history = serde_json::to_value(db.get_string_history("atomic", 50).unwrap()).unwrap();
    for expected in [None, Some(String::new()), Some("Stale".into())] {
        assert_eq!(
            db.save_translation_and_status_if_unchanged(
                "atomic",
                "New",
                "manual",
                Some(StringStatus::Pending),
                Some(expected),
            )
            .await
            .unwrap(),
            TranslationSaveOutcome::Conflict
        );
        assert_eq!(
            serde_json::to_value(db.get_entry("atomic").unwrap().unwrap()).unwrap(),
            before
        );
        assert_eq!(
            serde_json::to_value(db.get_string_history("atomic", 50).unwrap()).unwrap(),
            history
        );
    }
    assert_eq!(
        db.save_translation_and_status_if_unchanged(
            "missing",
            "New",
            "manual",
            Some(StringStatus::Approved),
            Some(None),
        )
        .await
        .unwrap(),
        TranslationSaveOutcome::Missing
    );
}

#[tokio::test]
async fn an_emptied_translation_is_pending_again() {
    let db = Database::open_in_memory().unwrap();
    let mut entry = make_entry("row", "Hello {name}");
    entry.translation = Some("Hola {name}".into());
    entry.status = StringStatus::Approved;
    entry.provider_used = Some("google".into());
    entry.metadata.insert(
        STALE_TRANSLATION_METADATA_KEY.into(),
        serde_json::json!({"source": "Old source"}),
    );
    db.save_entries(&[entry]).unwrap();
    let save = |text: &'static str, status, expected: Option<&str>| {
        db.save_translation_and_status_if_unchanged(
            "row",
            text,
            "manual",
            status,
            Some(expected.map(str::to_owned)),
        )
    };
    assert_eq!(
        save("", None, Some("Stale")).await.unwrap(),
        TranslationSaveOutcome::Conflict
    );
    assert_eq!(
        save("", None, Some("Hola {name}")).await.unwrap(),
        TranslationSaveOutcome::Updated
    );
    let row = db.get_entry("row").unwrap().unwrap();
    assert!(!row.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
    assert_eq!((row.translation, row.status), (None, StringStatus::Pending));
    assert_eq!((row.provider_used, row.translated_at), (None, None));
    let history = db.get_string_history("row", 1).unwrap();
    assert_eq!(history[0].old_translation.as_deref(), Some("Hola {name}"));
    assert_eq!(history[0].new_translation, None);
    // A blank text that someone approves is a decision, and so are spaces.
    for (text, status, expected) in [
        ("", Some(StringStatus::Approved), StringStatus::Approved),
        (" ", None, StringStatus::Translated),
    ] {
        let current = db.get_entry("row").unwrap().unwrap().translation;
        save(text, status, current.as_deref()).await.unwrap();
        let row = db.get_entry("row").unwrap().unwrap();
        assert_eq!(
            (row.translation.as_deref(), row.status),
            (Some(text), expected)
        );
    }
}

#[tokio::test]
async fn strings_atomic_edit_blank_translation_preserves_status_metadata_rules() {
    for status in [StringStatus::Pending, StringStatus::Approved] {
        let db = Database::open_in_memory().unwrap();
        let mut entry = make_entry("atomic", "Hello");
        entry.reviewed_at = Some(entry.created_at);
        entry.metadata.insert(
            STALE_TRANSLATION_METADATA_KEY.into(),
            serde_json::json!({"source": "Old source"}),
        );
        let reviewed_at = entry.reviewed_at;
        db.save_entries(&[entry]).unwrap();
        db.save_translation_and_status_if_unchanged(
            "atomic",
            "  ",
            "manual",
            Some(status.clone()),
            None,
        )
        .await
        .unwrap();
        let saved = db.get_entry("atomic").unwrap().unwrap();
        assert_eq!(
            saved.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY),
            status == StringStatus::Pending
        );
        if status == StringStatus::Pending {
            assert_eq!(saved.reviewed_at, reviewed_at);
        }
    }
}

#[tokio::test]
async fn test_save_translation_updates_status() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("tr1", "Hello")]).unwrap();
    assert!(db
        .save_translation("tr1", "Hola", "test-provider")
        .await
        .unwrap());
    let entry = db.get_entry("tr1").unwrap().unwrap();
    assert_eq!(entry.translation, Some("Hola".to_string()));
    assert_eq!(entry.status, StringStatus::Translated);
    assert_eq!(entry.provider_used, Some("test-provider".to_string()));
}

#[tokio::test]
async fn test_save_translation_unknown_id_returns_false() {
    let db = Database::open_in_memory().unwrap();
    assert!(!db
        .save_translation("missing", "Hola", "import")
        .await
        .unwrap());
}

#[tokio::test]
async fn test_save_translations_batch_applies_known_skips_unknown() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("a", "Hello"), make_entry("b", "World")])
        .unwrap();
    let applied = db
        .save_translations_batch(
            vec![
                ("a".into(), "Hola".into()),
                ("missing".into(), "X".into()),
                ("b".into(), "Mundo".into()),
            ],
            "batch",
        )
        .await
        .unwrap();
    assert_eq!(applied, 2);
    assert_eq!(
        db.get_entry("a").unwrap().unwrap().translation.as_deref(),
        Some("Hola")
    );
    assert_eq!(
        db.get_entry("b").unwrap().unwrap().translation.as_deref(),
        Some("Mundo")
    );
    assert!(db.get_entry("missing").unwrap().is_none());
}

#[tokio::test]
async fn guarded_batch_preserves_intervening_edits_and_applies_other_rows() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("project.db");
    let db = Database::open(&path).unwrap();
    let desktop = Database::open(&path).unwrap();
    db.save_entries(&[make_entry("a", "A"), make_entry("b", "B")])
        .unwrap();
    db.save_translation("a", "old", "initial").await.unwrap();
    let expected = db.get_entry("a").unwrap().unwrap().translation;
    desktop
        .save_translation("a", "desktop edit", "manual")
        .await
        .unwrap();
    desktop
        .update_entry_status("a", StringStatus::Approved)
        .await
        .unwrap();
    let before = serde_json::to_value(db.get_entry("a").unwrap().unwrap()).unwrap();
    let report = db
        .save_translations_batch_if_unchanged(
            vec![
                TranslationBatchItem {
                    id: "a".into(),
                    translation: "stale replacement".into(),
                    expected_translation: Some(expected),
                },
                TranslationBatchItem {
                    id: "b".into(),
                    translation: "filled".into(),
                    expected_translation: Some(None),
                },
                TranslationBatchItem {
                    id: "missing".into(),
                    translation: "unknown".into(),
                    expected_translation: Some(None),
                },
            ],
            "batch",
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(db.get_entry("a").unwrap().unwrap()).unwrap(),
        before
    );
    assert_eq!(
        serde_json::to_value(report).unwrap(),
        serde_json::json!({
            "requested":3, "applied":1, "skipped":2, "conflicts":["a"]
        })
    );
    let saved = db.get_entry("b").unwrap().unwrap();
    assert_eq!(saved.translation.as_deref(), Some("filled"));
    assert_eq!(saved.provider_used.as_deref(), Some("batch"));
    assert_eq!(saved.status, StringStatus::Translated);
}

#[tokio::test]
async fn guarded_batch_distinguishes_absent_null_and_empty_guards() {
    let db = Database::open_in_memory().unwrap();
    let mut empty = make_entry("empty", "B");
    empty.translation = Some(String::new());
    db.save_entries(&[make_entry("null", "A"), empty, make_entry("legacy", "C")])
        .unwrap();
    db.save_translation("legacy", "desktop edit", "manual")
        .await
        .unwrap();
    let updates = serde_json::from_value(serde_json::json!([
        {"id":"empty", "translation":"stale", "expected_translation":null},
        {"id":"null", "translation":"stale", "expected_translation":""},
        {"id":"legacy", "translation":"unconditional"},
        {"id":"empty", "translation":"filled empty", "expected_translation":""},
        {"id":"null", "translation":"filled null", "expected_translation":null}
    ]))
    .unwrap();
    let report = db
        .save_translations_batch_if_unchanged(updates, "batch")
        .await
        .unwrap();
    assert_eq!(report.conflicts, ["empty", "null"]);
    assert_eq!(
        (report.requested, report.applied, report.skipped),
        (5, 3, 2)
    );
    for (id, expected) in [
        ("legacy", "unconditional"),
        ("empty", "filled empty"),
        ("null", "filled null"),
    ] {
        assert_eq!(
            db.get_entry(id).unwrap().unwrap().translation.as_deref(),
            Some(expected)
        );
    }
}

/// Search and replace can leave nothing of a translation.
#[tokio::test]
async fn a_batch_that_empties_a_translation_makes_the_row_pending() {
    let db = Database::open_in_memory().unwrap();
    let rows = ["emptied", "kept"].map(|id| {
        let mut entry = make_entry(id, "Hello");
        entry.translation = Some("Hola".into());
        entry.status = StringStatus::Translated;
        entry
    });
    db.save_entries(&rows).unwrap();
    let updates = vec![
        ("emptied".into(), String::new()),
        ("kept".into(), " ".into()),
    ];
    assert_eq!(db.save_translations_batch(updates, "cli").await.unwrap(), 2);
    let saved = |id| {
        let row = db.get_entry(id).unwrap().unwrap();
        (row.translation, row.status, row.provider_used)
    };
    assert_eq!(saved("emptied"), (None, StringStatus::Pending, None));
    assert_eq!(
        saved("kept"),
        (
            Some(" ".into()),
            StringStatus::Translated,
            Some("cli".into())
        )
    );
}

#[tokio::test]
async fn guarded_batch_rolls_back_on_error() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("a", "A"), make_entry("b", "B")])
        .unwrap();
    lock_connection(&db.conn)
        .execute_batch(
            "CREATE TRIGGER reject_second BEFORE UPDATE ON strings
            WHEN NEW.id = 'b' BEGIN SELECT RAISE(ABORT, 'fixture failure'); END;",
        )
        .unwrap();
    let updates = ["a", "b"]
        .into_iter()
        .map(|id| TranslationBatchItem {
            id: id.into(),
            translation: "filled".into(),
            expected_translation: Some(None),
        })
        .collect();
    assert!(db
        .save_translations_batch_if_unchanged(updates, "batch")
        .await
        .is_err());
    for id in ["a", "b"] {
        assert!(db.get_entry(id).unwrap().unwrap().translation.is_none());
    }
}

#[tokio::test]
async fn test_export_import_po_multi_hash_id_through_db() {
    use crate::export::{export_po, import_po};
    use crate::models::StringEntry;
    use std::path::PathBuf;

    let db = Database::open_in_memory().unwrap();
    let id = "S004b.ks.json#0#message";
    let mut entry = StringEntry::new(id, "Hello there", PathBuf::from(r"C:\work\S004b.ks.json"));
    entry.translation = Some("PLACEHOLDER".to_string());
    db.save_entries(&[entry]).unwrap();

    // External CAT tool "edits" the PO.
    let mut e = db.get_entry(id).unwrap().unwrap();
    e.translation = Some("Hola alli".to_string());
    e.status = StringStatus::Translated;
    let po = export_po(std::slice::from_ref(&e), "en", "es");
    let imported = import_po(&po).unwrap();
    assert_eq!(imported[0].id.as_deref(), Some(id));

    let (updates, pre_skipped) = crate::export::po_entries_for_batch(&imported);
    let attempted = updates.len();
    let report = db.save_imported_translations_batch(updates).await.unwrap();
    let (imported_n, missed) =
        crate::export::import_counts_after_batch(pre_skipped, attempted, report.imported);
    assert_eq!(imported_n, 1);
    assert_eq!(missed, 0);
    let again = db.get_entry(id).unwrap().unwrap();
    assert_eq!(again.translation.as_deref(), Some("Hola alli"));
    assert_eq!(again.status, StringStatus::Translated);
}

/// The translator worked on the export while an update of the game added a line.
#[tokio::test]
async fn a_catalog_from_before_a_game_update_finds_its_rows() {
    let db = Database::open_in_memory().unwrap();
    let rows = |lines: &[&str]| -> Vec<StringEntry> {
        let numbered = lines.iter().enumerate();
        numbered
            .map(|(n, text)| make_entry(&format!("script.rpy#{n}"), text))
            .collect()
    };
    let old = ["Good morning.", "Yes.", "It is late.", "Yes.", "Bye."];
    db.save_entries(&rows(&old)).unwrap();
    let updates: Vec<_> = old
        .iter()
        .enumerate()
        .map(|(n, text)| crate::export::ImportedTranslation {
            id: format!("script.rpy#{n}"),
            source: text.to_string(),
            translation: format!("[{n}] {text}"),
        })
        .collect();
    // A new line, and an edited one.
    let new = [
        "Good morning.",
        "Who is it?",
        "Yes.",
        "It is very late.",
        "Yes.",
        "Bye.",
    ];
    db.merge_entries(&rows(&new)).unwrap();

    let before = db.import_rows_fingerprint(&updates).unwrap();
    let preview = db.preview_imported_translations(&updates, false).unwrap();
    assert_eq!(
        preview.fill_ids,
        ["0", "2", "4", "5"].map(|n| format!("script.rpy#{n}"))
    );
    let report = db
        .save_imported_translations_batch(updates.clone())
        .await
        .unwrap();
    assert_eq!((report.imported, report.stale_sources), (4, 1));
    assert_eq!(report.unknown_ids, 0);
    let saved = |n: usize| {
        let row = db.get_entry(&format!("script.rpy#{n}")).unwrap().unwrap();
        row.translation
    };
    let expected = [
        Some("[0] Good morning."),
        None,
        Some("[1] Yes."),
        None,
        Some("[3] Yes."),
        Some("[4] Bye."),
    ];
    for (n, text) in expected.into_iter().enumerate() {
        assert_eq!(saved(n).as_deref(), text, "row {n}");
    }
    assert_ne!(db.import_rows_fingerprint(&updates).unwrap(), before);

    // The same catalog again changes nothing.
    let report = db.save_imported_translations_batch(updates).await.unwrap();
    assert_eq!((report.unchanged, report.stale_sources), (4, 1));
}

/// A catalog can lack rows, and a game has many equal lines.
#[tokio::test]
async fn a_partial_catalog_does_not_take_another_row_with_the_same_text() {
    type Rows<'a> = &'a [(&'a str, &'a str)];
    type Case<'a> = (Rows<'a>, &'a [(usize, &'a str, &'a str)], &'a [&'a str]);
    let cases: [Case; 6] = [
        // The second one is at its place; only the line after it was edited.
        (
            &[("Yes.", "Mine"), ("Hi.", ""), ("Yes.", ""), ("Hello", "")],
            &[(2, "Yes.", "Sí."), (3, "Helo", "Hola")],
            &["Mine", "", "Sí.", ""],
        ),
        // It is not known which of the three the first and the second one are.
        (
            &[
                ("New.", ""),
                ("Karen", ""),
                ("Go.", ""),
                ("Karen", ""),
                ("Karen", ""),
            ],
            &[(0, "Karen", "A"), (1, "Go.", "Ve."), (2, "Karen", "B")],
            &["", "", "Ve.", "", ""],
        ),
        // It does not matter when all of them say the same.
        (
            &[
                ("New.", ""),
                ("Karen", ""),
                ("Go.", ""),
                ("Karen", ""),
                ("Karen", ""),
            ],
            &[(0, "Karen", "A"), (1, "Go.", "Ve."), (2, "Karen", "A")],
            &["", "A", "Ve.", "", "A"],
        ),
        // The work in the project stays.
        (
            &[
                ("New.", ""),
                ("Karen", "Mine"),
                ("Go.", ""),
                ("Karen", ""),
                ("Karen", ""),
            ],
            &[(0, "Karen", "A"), (1, "Go.", "Ve."), (2, "Karen", "A")],
            &["", "Mine", "Ve.", "", "A"],
        ),
        // The only equal row now, but someone reviewed its text.
        (
            &[("Yes.", "Reviewed"), ("It is late.", ""), ("No.", "")],
            &[(2, "Yes.", "Claro.")],
            &["Reviewed", "", ""],
        ),
        (
            &[("Yes.", "Mine"), ("It is late.", ""), ("No.", "")],
            &[(2, "Yes.", "Claro.")],
            &["Claro.", "", ""],
        ),
    ];
    for (case, (rows, catalog, expected)) in cases.into_iter().enumerate() {
        let db = Database::open_in_memory().unwrap();
        let id = |n: usize| format!("script.rpy#{n}");
        for (n, (source, translation)) in rows.iter().enumerate() {
            db.save_entries(&[make_entry(&id(n), source)]).unwrap();
            if !translation.is_empty() {
                let saved = db.save_translation(&id(n), translation, "manual").await;
                assert!(saved.unwrap());
            }
            if *translation == "Reviewed" {
                db.update_entry_status_guarded(&id(n), StringStatus::Reviewed, None)
                    .await
                    .unwrap();
            }
        }
        let catalog = catalog
            .iter()
            .map(|&(n, source, text)| crate::export::ImportedTranslation {
                id: id(n),
                source: source.into(),
                translation: text.into(),
            })
            .collect();
        db.save_imported_translations_batch(catalog).await.unwrap();
        let saved: Vec<_> = (0..rows.len())
            .map(|n| db.get_entry(&id(n)).unwrap().unwrap().translation)
            .map(Option::unwrap_or_default)
            .collect();
        assert_eq!(saved, expected, "case {case}");
    }
}

/// The way out that the error of a pivot names after an update of the game.
#[tokio::test]
async fn the_translations_of_a_pivot_go_to_a_new_one_after_a_game_update() {
    let temp = tempfile::tempdir().unwrap();
    let rows = |lines: &[&str]| -> Vec<StringEntry> {
        let numbered = lines.iter().enumerate();
        numbered
            .map(|(n, text)| make_entry(&format!("script.rpy#{n}"), text))
            .collect()
    };
    let (old, new) = (
        rows(&["Ohayou", "Hai", "Sayonara"]),
        rows(&["Ohayou", "Dare", "Hai", "Sayonara"]),
    );
    let first = Database::open_in_memory().unwrap();
    first.save_entries(&old).unwrap();
    for row in &old {
        let english = format!("en {}", row.source);
        let saved = first.save_translation(&row.id, &english, "manual").await;
        assert!(saved.unwrap());
    }
    first.pivot_to(&temp.path().join("old.db")).unwrap();
    let pivot = Database::open(&temp.path().join("old.db")).unwrap();
    let catalog: Vec<_> = pivot
        .get_entries(&EntryFilter::default())
        .unwrap()
        .into_iter()
        .map(|row| crate::export::ImportedTranslation {
            translation: format!("es {}", row.source),
            id: row.id,
            source: row.source,
        })
        .collect();
    let error = pivot.merge_entries(&new).unwrap_err().to_string();
    assert!(error.contains("make a new pivot of it"), "{error}");

    first.merge_entries(&new).unwrap();
    let added = first.save_translation("script.rpy#1", "en Dare", "manual");
    assert!(added.await.unwrap());
    first.pivot_to(&temp.path().join("new.db")).unwrap();
    let pivot = Database::open(&temp.path().join("new.db")).unwrap();
    let report = pivot
        .save_imported_translations_batch(catalog)
        .await
        .unwrap();
    assert_eq!((report.imported, report.stale_sources), (3, 0));
    let last = pivot.get_entry("script.rpy#3").unwrap().unwrap();
    assert_eq!(last.translation.as_deref(), Some("es en Sayonara"));
}

fn import_rows_bytes(db: &Database) -> Vec<u8> {
    // JSON values sort metadata keys, so fresh HashMaps serialize identically.
    let rows = serde_json::to_value(db.get_entries(&EntryFilter::default()).unwrap()).unwrap();
    serde_json::to_vec(&rows).unwrap()
}

fn identical_import_catalog() -> (Database, Vec<crate::export::ImportedTranslation>) {
    let db = Database::open_in_memory().unwrap();
    let entries: Vec<_> = (0..2_000)
        .rev()
        .map(|i| reviewed_import_entry(&format!("row{i:04}"), "Hello"))
        .collect();
    db.save_entries(&entries).unwrap();
    let updates = entries
        .into_iter()
        .map(|entry| crate::export::ImportedTranslation {
            id: entry.id,
            source: entry.source,
            translation: entry.translation.unwrap(),
        })
        .collect();
    (db, updates)
}

#[test]
fn import_preview_reads_at_most_four_chunks_for_2000_identical_rows() {
    let (db, updates) = identical_import_catalog();
    let before = import_rows_bytes(&db);
    IMPORT_READ_QUERIES.with(|count| count.set(0));
    let preview = db.preview_imported_translations(&updates, false).unwrap();
    let reads = IMPORT_READ_QUERIES.with(|count| count.replace(0));
    assert!(
        (1..=4).contains(&reads),
        "preview issued {reads} SELECTs against strings for 2000 rows; expected at most 4"
    );
    assert_eq!(
        serde_json::to_value(preview).unwrap(),
        serde_json::json!({
            "report": {
                "imported": 2000, "unchanged": 2000, "kept_existing": 0,
                "stale_sources": 0, "unknown_ids": 0,
            },
            "replacements": [], "confirmations": [], "fill_ids": [], "kept_ids": [],
            "unchanged_ids": updates.iter().map(|entry| &entry.id).collect::<Vec<_>>(),
        })
    );
    assert_eq!(import_rows_bytes(&db), before);
}

#[tokio::test]
async fn import_save_reads_at_most_four_chunks_for_2000_identical_rows() {
    let (db, updates) = identical_import_catalog();
    let before = import_rows_bytes(&db);
    IMPORT_READ_QUERIES.with(|count| count.set(0));
    let report = db
        .save_imported_translations_batch_with(updates, false)
        .await
        .unwrap();
    let reads = IMPORT_READ_QUERIES.with(|count| count.replace(0));
    assert!(
        (1..=4).contains(&reads),
        "save issued {reads} SELECTs against strings for 2000 rows; expected at most 4"
    );
    assert_eq!(
        serde_json::to_value(report).unwrap(),
        serde_json::json!({
            "imported": 2000, "unchanged": 2000, "kept_existing": 0,
            "stale_sources": 0, "unknown_ids": 0,
        })
    );
    assert_eq!(import_rows_bytes(&db), before);
}

#[tokio::test]
async fn import_reads_all_1201_rows_across_chunk_boundaries_in_catalog_order() {
    use crate::export::ImportedTranslation;

    let db = Database::open_in_memory().unwrap();
    let updates: Vec<_> = (0..1_201)
        .rev()
        .map(|i| ImportedTranslation {
            // Quotes and punctuation must remain bound parameters.
            id: format!("row'{i:04},?"),
            source: format!("Source {i}"),
            translation: format!("Translation {i}"),
        })
        .collect();
    db.save_entries(
        &updates
            .iter()
            .map(|entry| make_entry(&entry.id, &entry.source))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let expected_report = serde_json::json!({
        "imported": 1201, "unchanged": 0, "kept_existing": 0,
        "stale_sources": 0, "unknown_ids": 0,
    });
    IMPORT_READ_QUERIES.with(|count| count.set(0));
    let preview = db.preview_imported_translations(&updates, true).unwrap();
    assert_eq!(IMPORT_READ_QUERIES.with(|count| count.replace(0)), 3);
    assert_eq!(
        serde_json::to_value(preview).unwrap(),
        serde_json::json!({
            "report": expected_report,
            "replacements": [], "confirmations": [], "kept_ids": [], "unchanged_ids": [],
            "fill_ids": updates.iter().map(|entry| &entry.id).collect::<Vec<_>>(),
        })
    );
    let report = db
        .save_imported_translations_batch_with(updates.clone(), true)
        .await
        .unwrap();
    assert_eq!(IMPORT_READ_QUERIES.with(|count| count.replace(0)), 3);
    assert_eq!(serde_json::to_value(report).unwrap(), expected_report);
    for update in &updates {
        let saved = db.get_entry(&update.id).unwrap().unwrap();
        assert_eq!(saved.source, update.source);
        assert_eq!(saved.translation.as_ref(), Some(&update.translation));
        assert_eq!(saved.status, StringStatus::Translated);
        assert_eq!(saved.provider_used.as_deref(), Some("import"));
    }
}

#[tokio::test]
async fn import_save_does_not_count_ignored_writes() {
    let db = Database::open_in_memory().unwrap();
    let mut confirm = reviewed_import_entry("confirm", "Hello again");
    confirm.status = StringStatus::Pending;
    let skipped = [
        make_entry("fill", "Goodbye"),
        confirm,
        reviewed_import_entry("replace", "Welcome"),
    ];
    db.save_entries(&skipped).unwrap();
    db.save_entries(&[make_entry("saved", "Thanks")]).unwrap();
    lock_connection(&db.conn)
        .execute_batch(
            "CREATE TRIGGER ignore_import BEFORE UPDATE ON strings
                 WHEN OLD.id IN ('fill', 'confirm', 'replace')
                 BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();
    let updates = [
        ("fill", "Goodbye", "Adiós"),
        ("confirm", "Hello again", "Hola"),
        ("replace", "Welcome", "Bienvenido"),
        ("saved", "Thanks", "Gracias"),
    ]
    .into_iter()
    .map(
        |(id, source, translation)| crate::export::ImportedTranslation {
            id: id.into(),
            source: source.into(),
            translation: translation.into(),
        },
    )
    .collect();
    let report = db
        .save_imported_translations_batch_with(updates, false)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(report).unwrap(),
        serde_json::json!({
            "imported": 1, "unchanged": 0, "kept_existing": 0,
            "stale_sources": 0, "unknown_ids": 0,
        })
    );
    for before in skipped {
        assert_eq!(
            serde_json::to_value(db.get_entry(&before.id).unwrap().unwrap()).unwrap(),
            serde_json::to_value(before).unwrap(),
        );
    }
    assert_eq!(
        db.get_entry("saved")
            .unwrap()
            .unwrap()
            .translation
            .as_deref(),
        Some("Gracias")
    );
}

#[tokio::test]
async fn import_preview_matches_apply_without_changing_any_rows() {
    use crate::export::ImportedTranslation;

    for keep_existing in [false, true] {
        let db = Database::open_in_memory().unwrap();
        let mut confirm = reviewed_import_entry("confirm", "Hello again");
        confirm.status = StringStatus::Pending;
        let mut blank = make_entry("blank", "Thanks");
        blank.translation = Some(" \t\r\n\u{2003}".into());
        let mut same = reviewed_import_entry("same", "Hello");
        same.status = StringStatus::Translated;
        db.save_entries(&[
            same,
            confirm,
            make_entry("empty", "Goodbye"),
            blank,
            reviewed_import_entry("different", "Welcome"),
            reviewed_import_entry("stale", "Current source"),
            reviewed_import_entry("untouched", "Outside the catalog"),
        ])
        .unwrap();
        let updates: Vec<_> = [
            ("unknown", "Unknown", "Missing"),
            ("stale", "Old source", "Hola"),
            ("same", "Hello", "Hola"),
            ("confirm", "Hello again", "Hola"),
            ("empty", "Goodbye", "Adiós"),
            ("blank", "Thanks", "Gracias"),
            ("different", "Welcome", "Bienvenido"),
        ]
        .into_iter()
        .map(|(id, source, translation)| ImportedTranslation {
            id: id.into(),
            source: source.into(),
            translation: translation.into(),
        })
        .collect();
        let before = import_rows_bytes(&db);
        lock_connection(&db.conn)
            .execute_batch("PRAGMA query_only = ON")
            .unwrap();

        let preview = db
            .preview_imported_translations(&updates, keep_existing)
            .unwrap();

        assert_eq!(import_rows_bytes(&db), before);
        lock_connection(&db.conn)
            .execute_batch("PRAGMA query_only = OFF")
            .unwrap();
        let applied = db
            .save_imported_translations_batch_with(updates, keep_existing)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&preview.report).unwrap(),
            serde_json::to_value(&applied).unwrap(),
            "preview counts must match the following real import (keep_existing={keep_existing})"
        );
        assert_eq!(
            serde_json::to_value(&preview.report).unwrap(),
            serde_json::json!({
                "imported": if keep_existing { 4 } else { 5 },
                "unchanged": 1,
                "kept_existing": usize::from(keep_existing),
                "stale_sources": 1,
                "unknown_ids": 1,
            })
        );
        assert_eq!(preview.fill_ids, ["empty", "blank"]);
        assert_eq!(preview.unchanged_ids, ["same"]);
        assert_eq!(preview.confirmations.len(), 1);
        let confirmation = &preview.confirmations[0];
        assert_eq!(confirmation.id, "confirm");
        assert_eq!(confirmation.previous, "Hola");
        assert_eq!(confirmation.previous_status, "pending");
        assert_eq!(confirmation.new_text, "Hola");
        if keep_existing {
            assert!(preview.replacements.is_empty());
            assert_eq!(preview.kept_ids, ["different"]);
        } else {
            assert!(preview.kept_ids.is_empty());
            assert_eq!(preview.replacements.len(), 1);
            let replacement = &preview.replacements[0];
            assert_eq!(replacement.id, "different");
            assert_eq!(replacement.previous, "Hola");
            assert_eq!(replacement.previous_status, "approved");
            assert_eq!(replacement.new_text, "Bienvenido");
        }
    }
}

#[tokio::test]
async fn import_preview_refuses_duplicate_ids_and_accepts_empty_batch() {
    use crate::export::ImportedTranslation;

    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[reviewed_import_entry("same", "Hello")])
        .unwrap();
    let before = import_rows_bytes(&db);
    for keep_existing in [false, true] {
        let update = ImportedTranslation {
            id: "same".into(),
            source: "Hello".into(),
            translation: "New translation".into(),
        };
        let updates = vec![update.clone(), update];
        let preview_error = db
            .preview_imported_translations(&updates, keep_existing)
            .unwrap_err();
        let save_error = db
            .save_imported_translations_batch_with(updates, keep_existing)
            .await
            .unwrap_err();
        assert!(preview_error.to_string().contains("duplicate import id"));
        assert_eq!(preview_error.to_string(), save_error.to_string());
        assert_eq!(
            serde_json::to_value(
                db.preview_imported_translations(&[], keep_existing)
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(ImportPreview::default()).unwrap()
        );
        assert_eq!(import_rows_bytes(&db), before);
    }
}

#[tokio::test]
async fn import_identical_translation_keeps_approval() {
    use crate::export::ImportedTranslation;

    for keep_existing in [false, true] {
        for status in [
            StringStatus::Approved,
            StringStatus::Reviewed,
            StringStatus::Translated,
        ] {
            let db = Database::open_in_memory().unwrap();
            let mut entry = reviewed_import_entry("same", "Hello");
            entry.status = status;
            db.save_entries(&[entry]).unwrap();
            let before = db.get_entry("same").unwrap().unwrap();
            let updates = vec![ImportedTranslation {
                id: before.id.clone(),
                source: before.source.clone(),
                translation: before.translation.clone().unwrap(),
            }];
            let report = if keep_existing {
                db.save_imported_translations_batch_with(updates, true)
                    .await
            } else {
                db.save_imported_translations_batch(updates).await
            }
            .unwrap();

            let after = db.get_entry("same").unwrap().unwrap();
            assert_eq!(after.status, before.status);
            assert_eq!(after.provider_used, before.provider_used);
            assert_eq!(after.translated_at, before.translated_at);
            assert_eq!(after.reviewed_at, before.reviewed_at);
            assert_eq!(
                serde_json::to_value(&after).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            assert_eq!(report.imported, 1);
            assert_eq!(report.unchanged, 1);
            assert_eq!(report.kept_existing, 0);
            assert_eq!(report.stale_sources, 0);
            assert_eq!(report.unknown_ids, 0);
        }
    }
}

#[tokio::test]
async fn import_identical_translation_confirms_pending_stale_row() {
    use crate::export::ImportedTranslation;

    for keep_existing in [false, true] {
        let db = Database::open_in_memory().unwrap();
        let mut entry = make_entry("stale", "Hello");
        entry.translation = Some("Hola".into());
        entry.status = StringStatus::Translated;
        entry.provider_used = Some("original-provider".into());
        entry.translated_at = Some("2025-01-01T00:00:00Z".parse().unwrap());
        db.save_entries(&[entry]).unwrap();
        let stats = db
            .merge_entries(&[make_entry("stale", "Hello again")])
            .unwrap();
        assert_eq!(stats.stale_source_reset, 1);
        let before = db.get_entry("stale").unwrap().unwrap();
        assert_eq!(before.status, StringStatus::Pending);
        assert_eq!(before.translation.as_deref(), Some("Hola"));
        assert!(before.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));

        let report = db
            .save_imported_translations_batch_with(
                vec![ImportedTranslation {
                    id: before.id.clone(),
                    source: before.source.clone(),
                    translation: "Hola".into(),
                }],
                keep_existing,
            )
            .await
            .unwrap();

        let after = db.get_entry("stale").unwrap().unwrap();
        assert_eq!(after.translation.as_deref(), Some("Hola"));
        assert_eq!(after.status, StringStatus::Translated);
        assert_eq!(after.provider_used.as_deref(), Some("import"));
        assert!(after.translated_at.unwrap() > before.translated_at.unwrap());
        assert!(!after.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
        assert_eq!(report.imported, 1);
        assert_eq!(report.unchanged, 0);
        assert_eq!(report.kept_existing, 0);
        assert_eq!(report.stale_sources, 0);
        assert_eq!(report.unknown_ids, 0);
    }
}

fn reviewed_import_entry(id: &str, source: &str) -> StringEntry {
    let mut entry = make_entry(id, source);
    entry.translation = Some("Hola".into());
    entry.status = StringStatus::Approved;
    entry.provider_used = Some("reviewed-provider".into());
    entry.translated_at = Some("2025-01-01T00:00:00Z".parse().unwrap());
    entry.reviewed_at = Some("2025-01-02T00:00:00Z".parse().unwrap());
    entry.metadata.insert(
        STALE_TRANSLATION_METADATA_KEY.into(),
        serde_json::json!("preserve on no-op"),
    );
    entry.metadata.insert(
        INJECTION_SOURCE_METADATA_KEY.into(),
        serde_json::json!("日本語"),
    );
    entry
}

#[tokio::test]
async fn import_keep_existing_preserves_translated_and_fills_empty() {
    use crate::export::ImportedTranslation;

    for empty_translation in [None, Some(""), Some(" \t\r\n\u{2003}")] {
        let db = Database::open_in_memory().unwrap();
        let approved = reviewed_import_entry("approved", "Hello");
        let stale = reviewed_import_entry("stale", "Current source");
        let mut empty = make_entry("empty", "Goodbye");
        empty.translation = empty_translation.map(str::to_owned);
        db.save_entries(&[approved.clone(), empty, stale.clone()])
            .unwrap();
        let report = db
            .save_imported_translations_batch_with(
                vec![
                    ImportedTranslation {
                        id: "approved".into(),
                        source: "Hello".into(),
                        translation: "Collaborator correction".into(),
                    },
                    ImportedTranslation {
                        id: "empty".into(),
                        source: "Goodbye".into(),
                        translation: "Adiós".into(),
                    },
                    ImportedTranslation {
                        id: "stale".into(),
                        source: "Old source".into(),
                        // Source identity takes precedence even for identical text.
                        translation: "Hola".into(),
                    },
                    ImportedTranslation {
                        id: "unknown".into(),
                        source: "Unknown".into(),
                        translation: "Missing".into(),
                    },
                ],
                true,
            )
            .await
            .unwrap();

        for before in [approved, stale] {
            assert_eq!(
                serde_json::to_value(db.get_entry(&before.id).unwrap().unwrap()).unwrap(),
                serde_json::to_value(before).unwrap()
            );
        }
        let filled = db.get_entry("empty").unwrap().unwrap();
        assert_eq!(filled.translation.as_deref(), Some("Adiós"));
        assert_eq!(filled.status, StringStatus::Translated);
        assert_eq!(filled.provider_used.as_deref(), Some("import"));
        assert!(filled.translated_at.is_some());
        assert!(filled.reviewed_at.is_none());
        assert!(db.get_entry("unknown").unwrap().is_none());
        assert_eq!(report.imported, 1);
        assert_eq!(report.unchanged, 0);
        assert_eq!(report.kept_existing, 1);
        assert_eq!(report.stale_sources, 1);
        assert_eq!(report.unknown_ids, 1);
    }
}

#[tokio::test]
async fn import_without_keep_existing_overwrites_differing_translation() {
    use crate::export::ImportedTranslation;

    let db = Database::open_in_memory().unwrap();
    let before = reviewed_import_entry("approved", "Hello");
    db.save_entries(std::slice::from_ref(&before)).unwrap();
    let report = db
        .save_imported_translations_batch(vec![ImportedTranslation {
            id: before.id.clone(),
            source: before.source.clone(),
            // Whitespace differences are not byte-identical.
            translation: "Hola ".into(),
        }])
        .await
        .unwrap();

    let after = db.get_entry(&before.id).unwrap().unwrap();
    assert_eq!(after.translation.as_deref(), Some("Hola "));
    assert_eq!(after.status, StringStatus::Translated);
    assert_eq!(after.provider_used.as_deref(), Some("import"));
    assert!(after.translated_at.unwrap() > before.translated_at.unwrap());
    assert_eq!(after.reviewed_at, before.reviewed_at);
    assert!(!after.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
    assert_eq!(
        after.metadata.get(INJECTION_SOURCE_METADATA_KEY),
        before.metadata.get(INJECTION_SOURCE_METADATA_KEY)
    );
    assert_eq!(report.imported, 1);
    assert_eq!(report.unchanged, 0);
    assert_eq!(report.kept_existing, 0);
    assert_eq!(report.stale_sources, 0);
    assert_eq!(report.unknown_ids, 0);
}

#[test]
fn import_report_defaults_new_counters_for_older_json() {
    let report: ImportApplyReport = serde_json::from_value(serde_json::json!({
        "imported": 1, "stale_sources": 2, "unknown_ids": 3
    }))
    .unwrap();
    assert_eq!(report.unchanged, 0);
    assert_eq!(report.kept_existing, 0);
}

#[tokio::test]
async fn imports_skip_stale_sources_without_clearing_review_or_physical_metadata() {
    use crate::export::ImportedTranslation;
    let db = Database::open_in_memory().unwrap();
    let mut stale = StringEntry::new("stale", "Current English source", "story.html".into());
    stale.translation = Some("Reviewed current translation".into());
    stale.status = StringStatus::Approved;
    stale.metadata.insert(
        STALE_TRANSLATION_METADATA_KEY.into(),
        serde_json::json!("needs review"),
    );
    stale.metadata.insert(
        INJECTION_SOURCE_METADATA_KEY.into(),
        serde_json::json!("日本語"),
    );
    let current = StringEntry::new("current", "Fresh source", "story.html".into());
    db.save_entries(&[stale, current]).unwrap();
    let before = serde_json::to_value(db.get_entry("stale").unwrap().unwrap()).unwrap();
    let report = db
        .save_imported_translations_batch(vec![
            ImportedTranslation {
                id: "stale".into(),
                source: "Previous English source".into(),
                translation: "Wrong old translation".into(),
            },
            ImportedTranslation {
                id: "current".into(),
                source: "Fresh source".into(),
                translation: "Traducción actual".into(),
            },
            ImportedTranslation {
                id: "unknown".into(),
                source: "Unknown".into(),
                translation: "Unknown translation".into(),
            },
        ])
        .await
        .unwrap();
    assert_eq!(
        (report.imported, report.stale_sources, report.unknown_ids),
        (1, 1, 1)
    );
    assert_eq!(
        serde_json::to_value(db.get_entry("stale").unwrap().unwrap()).unwrap(),
        before
    );
    assert_eq!(
        db.get_entry("current")
            .unwrap()
            .unwrap()
            .translation
            .as_deref(),
        Some("Traducción actual")
    );
    let duplicate = ImportedTranslation {
        id: "current".into(),
        source: "Fresh source".into(),
        translation: "Must not overwrite".into(),
    };
    assert!(db
        .save_imported_translations_batch(vec![duplicate.clone(), duplicate])
        .await
        .is_err());
    assert_eq!(
        db.get_entry("current")
            .unwrap()
            .unwrap()
            .translation
            .as_deref(),
        Some("Traducción actual")
    );
}

#[test]
fn test_stats_accuracy() {
    let db = Database::open_in_memory().unwrap();
    let mut t1 = make_entry("t1", "One");
    t1.status = StringStatus::Translated;
    let mut t2 = make_entry("t2", "Two");
    t2.status = StringStatus::Translated;
    db.save_entries(&[
        make_entry("p1", "A"),
        make_entry("p2", "B"),
        make_entry("p3", "C"),
        t1,
        t2,
    ])
    .unwrap();
    let stats = db.get_stats().unwrap();
    assert_eq!(stats.total, 5);
    assert_eq!(stats.pending, 3);
    assert_eq!(stats.translated, 2);
    assert_eq!(stats.reviewed, 0);
    assert_eq!(stats.approved, 0);
    assert_eq!(stats.error, 0);

    // Unknown status still counts toward total (GROUP BY must not drop it).
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO strings (id, source, file_path, status, created_at) VALUES ('x1', 'X', 'f.json', 'weird', 't')",
            [],
        )
        .unwrap();
    }
    let stats = db.get_stats().unwrap();
    assert_eq!(stats.total, 6);
    assert_eq!(stats.pending, 3);
    assert_eq!(stats.translated, 2);
}

#[test]
fn file_stats_counts_statuses_in_file_order_including_unknown() {
    let db = Database::open_in_memory().unwrap();
    assert!(db.get_file_stats().unwrap().is_empty());
    let entries: Vec<_> = [
        (
            "b-translated",
            "b.rpy",
            StringStatus::Translated,
            Some("Hola"),
        ),
        ("b-error", "b.rpy", StringStatus::Error, None),
        (
            "a-pending",
            "a.rpy",
            StringStatus::Pending,
            Some("Stale text"),
        ),
        (
            "a-approved",
            "a.rpy",
            StringStatus::Approved,
            Some("Aprobado"),
        ),
    ]
    .into_iter()
    .map(|(id, file, status, translation)| {
        let mut entry = StringEntry::new(id, id, file.into());
        entry.status = status;
        entry.translation = translation.map(str::to_owned);
        entry
    })
    .collect();
    db.save_entries(&entries).unwrap();
    let mut expected = vec![
        FileStats {
            file_path: "a.rpy".into(),
            total: 2,
            pending: 1,
            translated: 0,
            reviewed: 0,
            approved: 1,
            error: 0,
        },
        FileStats {
            file_path: "b.rpy".into(),
            total: 2,
            pending: 0,
            translated: 1,
            reviewed: 0,
            approved: 0,
            error: 1,
        },
    ];
    assert_eq!(db.get_file_stats().unwrap(), expected);

    db.conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO strings (id, source, translation, file_path, status, created_at)
                 VALUES ('unknown', 'Unknown', 'Retained text', 'a.rpy', 'weird', 't')",
            [],
        )
        .unwrap();
    expected[0].total += 1;
    assert_eq!(db.get_file_stats().unwrap(), expected);
    let project = db.get_stats().unwrap();
    assert_eq!(project.total, 5);
    assert_eq!(project.pending, 1);
    assert_eq!(project.translated, 1);
    assert_eq!(project.reviewed, 0);
    assert_eq!(project.approved, 1);
    assert_eq!(project.error, 1);
}

#[test]
fn file_stats_counts_multiple_reviewed_rows() {
    let db = Database::open_in_memory().unwrap();
    let entries: Vec<_> = ["reviewed-1", "reviewed-2"]
        .into_iter()
        .map(|id| {
            let mut entry = StringEntry::new(id, id, "review.rpy".into());
            entry.status = StringStatus::Reviewed;
            entry
        })
        .collect();
    db.save_entries(&entries).unwrap();
    assert_eq!(
        db.get_file_stats().unwrap(),
        vec![FileStats {
            file_path: "review.rpy".into(),
            total: 2,
            reviewed: 2,
            ..FileStats::default()
        }]
    );
}

#[test]
fn test_count_entries() {
    let db = Database::open_in_memory().unwrap();
    let entries: Vec<StringEntry> = (0..4)
        .map(|i| make_entry(&format!("c{}", i), &format!("Count {}", i)))
        .collect();
    db.save_entries(&entries).unwrap();
    let count = db.count_entries(&EntryFilter::default()).unwrap();
    assert_eq!(count, 4);
}

#[test]
fn test_string_facets_are_distinct_sorted_and_project_wide() {
    let db = Database::open_in_memory().unwrap();
    let mut entries = Vec::new();
    // More rows than a typical 100-row page so facets cannot come from
    // whatever is currently on screen.
    for i in 0..120 {
        let file = match i % 3 {
            0 => "data/Map001.json",
            1 => "data/Actors.json",
            _ => "data/Map002.json",
        };
        let mut e = StringEntry::new(format!("e{i}"), format!("S{i}"), PathBuf::from(file));
        e.tags = match i % 3 {
            0 => vec!["dialogue".into(), "ui_label".into()],
            1 => vec!["ui_label".into()],
            _ => vec!["dialogue".into()],
        };
        entries.push(e);
    }
    let mut extra = StringEntry::new("zz", "Last", PathBuf::from("data/System.json"));
    extra.tags = vec!["system".into()];
    entries.push(extra);
    db.save_entries(&entries).unwrap();

    let facets = db.get_string_facets().unwrap();
    assert_eq!(
        facets.file_paths,
        vec![
            "data/Actors.json",
            "data/Map001.json",
            "data/Map002.json",
            "data/System.json",
        ]
    );
    assert_eq!(facets.tags, vec!["dialogue", "system", "ui_label"]);
}

#[test]
fn test_string_facets_empty_project() {
    let db = Database::open_in_memory().unwrap();
    let facets = db.get_string_facets().unwrap();
    assert!(facets.file_paths.is_empty());
    assert!(facets.tags.is_empty());
}

fn translated_entry(id: &str, source: &str, file: &str, translation: &str) -> StringEntry {
    let mut e = StringEntry::new(id, source, PathBuf::from(file));
    e.translation = Some(translation.into());
    e.status = StringStatus::Translated;
    e
}

#[test]
fn a_failed_pivot_leaves_no_file_and_can_be_repeated() {
    let src = Database::open_in_memory().unwrap();
    let row = translated_entry("a", "Hello", "data/Actors.json", "Hola");
    src.save_entries(&[row]).unwrap();
    let metadata = |value: &str| {
        lock_connection(&src.conn)
            .execute(
                "INSERT OR REPLACE INTO project_metadata (key, value) VALUES ('broken', ?1)",
                params![value],
            )
            .unwrap()
    };
    metadata("not json");
    let dir = recording_tempdir();
    let out = dir.path().join("pivoted.locust.db");
    assert!(src.pivot_to(&out).is_err());
    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    metadata("true");
    assert_eq!(src.pivot_to(&out).unwrap().entries, 1);
    // A file that was there before belongs to the user, however its path is written.
    let mut same = out.clone().into_os_string();
    same.push(std::path::MAIN_SEPARATOR_STR);
    metadata("not json");
    for path in [out.as_path(), Path::new(&same)] {
        assert!(src.pivot_to(path).is_err());
        assert!(out.exists(), "{}", path.display());
    }
}

#[test]
fn test_pivot_to_uses_translations_as_sources_and_skips_pending() {
    let src = Database::open_in_memory().unwrap();
    let mut done = translated_entry("a", "Hello", "data/Actors.json", "Hola");
    done.context = Some("npc".into());
    done.tags = vec!["dialogue".into()];
    done.char_limit = Some(20);
    let pending = StringEntry::new("b", "World", PathBuf::from("data/Actors.json"));
    let whitespace = translated_entry("c", "Skip me", "data/Actors.json", "   ");
    src.save_entries(&[done, pending, whitespace]).unwrap();

    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let out = dir.join("pivoted.locust.db");
    let result = src.pivot_to(&out).unwrap();
    assert_eq!(result.entries, 1);
    assert_eq!(result.database_path, out.to_string_lossy());

    let new_db = Database::open(&out).unwrap();
    let entries = new_db.get_entries(&EntryFilter::default()).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, "a");
    assert_eq!(entries[0].source, "Hola");
    assert!(entries[0].translation.is_none());
    assert_eq!(entries[0].status, StringStatus::Pending);
    assert_eq!(entries[0].context.as_deref(), Some("npc"));
    assert_eq!(entries[0].tags, vec!["dialogue".to_string()]);
    assert_eq!(entries[0].char_limit, Some(20));
    assert_eq!(entries[0].injection_source().unwrap(), "Hello");

    let original = src.get_entries(&EntryFilter::default()).unwrap();
    assert_eq!(original.len(), 3);
    let hello = original.iter().find(|e| e.id == "a").unwrap();
    assert_eq!(hello.source, "Hello");
    assert_eq!(hello.translation.as_deref(), Some("Hola"));
    assert_eq!(hello.status, StringStatus::Translated);
    let world = original.iter().find(|e| e.id == "b").unwrap();
    assert_eq!(world.source, "World");
    assert!(world.translation.is_none());
}

fn assert_complete_pivot_refused(entries: &[StringEntry], reason: &str) {
    let src = Database::open_in_memory().unwrap();
    src.save_entries(entries).unwrap();
    let before = serde_json::to_value(src.get_entries(&EntryFilter::default()).unwrap()).unwrap();
    let dir = recording_tempdir();
    let error = src
        .pivot_to_complete(&dir.path().join("complete.db"))
        .expect_err(reason);
    assert!(error.to_string().contains(reason), "{error}");
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "no DB or sidecars on refusal"
    );
    let after = serde_json::to_value(src.get_entries(&EntryFilter::default()).unwrap()).unwrap();
    assert_eq!(after, before, "refusal must not change source rows");
}

#[test]
fn pivot_complete_refuses_missing_or_empty_translation_in_two_row_inventory() {
    for translation in [None, Some("")] {
        let done = translated_entry("a", "日本語", "script.rpy", "English");
        let mut missing = translated_entry("z", "別の行", "script.rpy", "unused");
        missing.translation = translation.map(str::to_owned);
        assert_complete_pivot_refused(&[done, missing], "missing or blank translation");
    }
}

#[test]
fn pivot_complete_refuses_unicode_whitespace_translation() {
    for translation in ["   ", "\t\n", "\u{a0}\u{2003}\u{3000}"] {
        assert_complete_pivot_refused(
            &[
                translated_entry("a", "日本語", "script.rpy", "English"),
                translated_entry("z", "別の行", "script.rpy", translation),
            ],
            "missing or blank translation",
        );
    }
}

#[test]
fn pivot_complete_refuses_not_ready_nonempty_retained_translation() {
    for status in [StringStatus::Pending, StringStatus::Error] {
        let mut retained = translated_entry("z", "別の行", "script.rpy", "Retained English");
        retained.status = status;
        assert_complete_pivot_refused(
            &[
                translated_entry("a", "日本語", "script.rpy", "English"),
                retained,
            ],
            "not ready",
        );
    }
}

#[test]
fn pivot_complete_uses_one_snapshot_and_preserves_every_ready_row() {
    let src = Database::open_in_memory().unwrap();
    let mut name = translated_entry(
        "a",
        r"\n<錬金術師>こんにちは",
        "data/Map001.json",
        r"\n<Alchemist>Hello",
    );
    name.context = Some("speaker".into());
    name.tags = vec!["dialogue".into()];
    name.metadata
        .insert("format_id".into(), serde_json::json!("rpgmaker-mv"));
    let mut reviewed = translated_entry("b", "こんにちは [name]", "script.rpy", "Hello [name]");
    reviewed.status = StringStatus::Reviewed;
    let mut approved = translated_entry("c", "開始", "script.rpy", "Start");
    approved.status = StringStatus::Approved;
    src.save_entries(&[approved, name, reviewed]).unwrap();
    src.set_project_metadata("source_lang", &serde_json::json!("ja"))
        .unwrap();
    let before = serde_json::to_value(src.get_entries(&EntryFilter::default()).unwrap()).unwrap();
    let dir = recording_tempdir();
    let output = dir.path().join("complete.db");
    STRINGS_QUERIES.with(|count| count.set(Some(0)));
    let result = src.pivot_to_complete(&output);
    let queries = STRINGS_QUERIES.with(|count| count.replace(None));
    assert_eq!(result.unwrap().entries, 3);
    assert_eq!(
        queries,
        Some(1),
        "validate and pivot one row snapshot, not count then reload"
    );
    let pivot = Database::open(&output).unwrap();
    let rows = pivot.get_entries(&EntryFilter::default()).unwrap();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec!["a", "b", "c"]
    );
    for row in &rows {
        let original = src.get_entry(&row.id).unwrap().unwrap();
        assert_eq!(Some(row.source.as_str()), original.translation.as_deref());
        assert_eq!(row.injection_source().unwrap(), original.source);
        assert_eq!(row.status, StringStatus::Pending);
        assert!(row.translation.is_none());
        assert_eq!(row.context, original.context);
        assert_eq!(row.tags, original.tags);
    }
    assert_eq!(rows[0].source, r"\n<Alchemist>Hello");
    let (provider_text, _) = crate::placeholder::PlaceholderProcessor::extract_with_profile(
        &rows[0].source,
        rows[0].placeholder_profile(),
    );
    assert!(
        provider_text.contains("<Alchemist>"),
        "speaker title must remain translatable"
    );
    assert_eq!(
        pivot.get_project_metadata("source_lang").unwrap(),
        Some(serde_json::json!("ja"))
    );
    assert_eq!(
        serde_json::to_value(src.get_entries(&EntryFilter::default()).unwrap()).unwrap(),
        before
    );
}

#[test]
fn pivot_complete_keeps_control_and_stale_preflight_before_output_creation() {
    let missing_control = translated_entry("z", "日本語 [name]", "script.rpy", "English");
    let mut physical_control = translated_entry("z", "English", "script.rpy", "Spanish");
    physical_control.metadata.insert(
        INJECTION_SOURCE_METADATA_KEY.into(),
        serde_json::json!("日本語 [name]"),
    );
    let mut stale = translated_entry("z", "新しい原文", "script.rpy", "Old English");
    stale.metadata.insert(
        STALE_TRANSLATION_METADATA_KEY.into(),
        serde_json::json!({
            "version": 1,
            "translated_source_sha256": "0".repeat(64),
            "current_source_sha256": stale.source_hash(),
        }),
    );
    for (invalid, reason) in [
        (missing_control, "changed protected controls"),
        (physical_control, "changed protected controls"),
        (stale, "stale translation"),
    ] {
        assert_complete_pivot_refused(
            &[
                translated_entry("a", "日本語", "script.rpy", "English"),
                invalid,
            ],
            reason,
        );
    }
}

#[test]
fn pivot_complete_refuses_empty_database_and_preserves_existing_output() {
    assert_complete_pivot_refused(&[], "no translated entries");
    let src = Database::open_in_memory().unwrap();
    src.save_entries(&[translated_entry("a", "日本語", "script.rpy", "English")])
        .unwrap();
    let dir = recording_tempdir();
    let output = dir.path().join("existing.db");
    std::fs::write(&output, b"existing output").unwrap();
    let error = src.pivot_to_complete(&output).unwrap_err();
    assert!(
        error.to_string().contains("refusing to overwrite"),
        "{error}"
    );
    assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn repeated_pivot_keeps_original_source_and_binary_capacity() {
    let src = Database::open_in_memory().unwrap();
    let mut japanese = translated_entry("slot", "日本語文", "resources.assets", "English");
    japanese
        .metadata
        .insert("binary_slot".into(), serde_json::json!("utf8"));
    src.save_entries(&[japanese]).unwrap();

    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let first_path = dir.join("en.locust.db");
    src.pivot_to(&first_path).unwrap();
    let first = Database::open(&first_path).unwrap();
    let first_entry = first.get_entry("slot").unwrap().unwrap();
    assert_eq!(first_entry.source, "English");
    assert_eq!(first_entry.injection_source().unwrap(), "日本語文");
    assert_eq!(
        first_entry.injection_capacity().unwrap(),
        Some(("utf8", 12))
    );
    first
        .save_translation("slot", "1234567890", "manual")
        .await
        .unwrap();

    let second_path = dir.join("es.locust.db");
    first.pivot_to(&second_path).unwrap();
    let second = Database::open(&second_path)
        .unwrap()
        .get_entry("slot")
        .unwrap()
        .unwrap();
    assert_eq!(second.source, "1234567890");
    assert_eq!(second.injection_source().unwrap(), "日本語文");
    assert_eq!(second.injection_capacity().unwrap(), Some(("utf8", 12)));
}

#[test]
fn pivot_preserves_grouped_textasset_original_and_does_not_invent_cell_capacity() {
    let src = Database::open_in_memory().unwrap();
    let original = "Menu.A: 日本語\nMenu.B: 行く\n";
    let mut a = translated_entry("a", "日本語", "resources.assets", "English A");
    let mut b = translated_entry("b", "行く", "resources.assets", "Go");
    for (entry, key, index) in [(&mut a, "Menu.A", 0usize), (&mut b, "Menu.B", 1usize)] {
        entry.metadata.insert(
            "extraction_method".into(),
            serde_json::json!("textasset_loc_line"),
        );
        entry
            .metadata
            .insert("loc_key".into(), serde_json::json!(key));
        entry
            .metadata
            .insert("line_index".into(), serde_json::json!(index));
        entry
            .metadata
            .insert("binary_slot".into(), serde_json::json!("utf8"));
    }
    let mut members = vec![a, b];
    crate::textasset_group::attach_to_entries(
        &mut members,
        crate::textasset_group::GroupKind::LocLine,
        original,
        original.len(),
        "g-pivot",
    );
    src.save_entries(&members).unwrap();

    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let out = dir.join("pivot-group.locust.db");
    src.pivot_to(&out).unwrap();
    let pivoted = Database::open(&out).unwrap();
    let first = pivoted.get_entry("a").unwrap().unwrap();
    assert_eq!(first.source, "English A");
    assert_eq!(first.injection_source().unwrap(), "日本語");
    assert!(first.injection_capacity().unwrap().is_none());
    assert_eq!(
        crate::textasset_group::original_textasset(&first),
        Some(original)
    );
    assert_eq!(
        first
            .metadata
            .get(crate::textasset_group::GROUP_CAPACITY_KEY)
            .and_then(|v| v.as_u64()),
        Some(original.len() as u64)
    );
    assert_eq!(crate::validation::binary_slot_budget(&first).unwrap(), None);
}

#[tokio::test]
async fn pivot_merge_preserves_semantic_source_and_rejects_changed_baseline_atomically() {
    let src = Database::open_in_memory().unwrap();
    src.save_entries(&[
        translated_entry("a", "日本語A", "old-a", "English A"),
        translated_entry("b", "日本語B", "old-b", "English B"),
    ])
    .unwrap();
    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let pivot_path = dir.join("merge.locust.db");
    src.pivot_to(&pivot_path).unwrap();
    let pivot = Database::open(&pivot_path).unwrap();
    pivot
        .save_translation("a", "Español A", "manual")
        .await
        .unwrap();

    let mut same_a = make_entry("a", "日本語A");
    same_a.file_path = PathBuf::from("new-a");
    same_a
        .metadata
        .insert("fresh_locator".into(), serde_json::json!(7));
    let mut same_b = make_entry("b", "日本語B");
    same_b.file_path = PathBuf::from("new-b");
    pivot.merge_entries(&[same_a, same_b]).unwrap();
    let kept = pivot.get_entry("a").unwrap().unwrap();
    assert_eq!(kept.source, "English A");
    assert_eq!(kept.translation.as_deref(), Some("Español A"));
    assert_eq!(kept.injection_source().unwrap(), "日本語A");
    assert_eq!(kept.file_path, PathBuf::from("new-a"));
    assert_eq!(
        kept.metadata.get("fresh_locator"),
        Some(&serde_json::json!(7))
    );

    let before_a = pivot.get_entry("a").unwrap().unwrap();
    let before_b = pivot.get_entry("b").unwrap().unwrap();
    let mut would_update_a = make_entry("a", "日本語A");
    would_update_a.file_path = PathBuf::from("must-not-write");
    let changed_b = make_entry("b", "different baseline");
    let error = pivot
        .merge_entries(&[would_update_a, changed_b])
        .expect_err("changed physical baseline must fail before writes");
    assert!(error.to_string().contains("source_changed"));
    assert_eq!(
        pivot.get_entry("a").unwrap().unwrap().file_path,
        before_a.file_path
    );
    assert_eq!(
        pivot.get_entry("b").unwrap().unwrap().file_path,
        before_b.file_path
    );
    // Some formats encode source text in IDs. A changed baseline may
    // therefore look like a missing row, not an overlapping changed source.
    let error = pivot
        .merge_entries(&[make_entry("a", "日本語A")])
        .expect_err("a missing physical slot must not delete a pivot translation");
    assert!(error.to_string().contains("missing entries"));
    assert_eq!(pivot.get_entry("a").unwrap().unwrap().source, "English A");
    assert!(pivot.get_entry("b").unwrap().is_some());
}

/// Pin: pivot's source query must not materialize the pending bulk that
/// `get_entries` still returns (negative: equal lengths would mean the
/// SQL filter is gone and large projects pay O(n) for mostly-empty rows).
#[test]
fn test_entries_with_nonempty_translation_skips_pending_bulk() {
    let src = Database::open_in_memory().unwrap();
    let mut bulk: Vec<StringEntry> = (0..200)
        .map(|i| {
            StringEntry::new(
                format!("p{i}"),
                format!("Pending {i}"),
                PathBuf::from("f.json"),
            )
        })
        .collect();
    bulk.push(translated_entry("done", "Hello", "f.json", "Hola"));
    bulk.push(translated_entry("ws", "Whitespace", "f.json", "   "));
    src.save_entries(&bulk).unwrap();

    let pivoted_src = src.entries_with_nonempty_translation().unwrap();
    assert_eq!(pivoted_src.len(), 1);
    assert_eq!(pivoted_src[0].id, "done");
    assert_eq!(
        src.get_entries(&EntryFilter::default()).unwrap().len(),
        202,
        "full table scan still sees every row; pivot query must stay narrower"
    );
}

#[test]
fn test_pivot_to_refuses_existing_output_path() {
    let src = Database::open_in_memory().unwrap();
    src.save_entries(&[translated_entry("a", "Hello", "f.json", "Hola")])
        .unwrap();

    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let out = dir.join("exists.locust.db");
    std::fs::write(&out, b"nope").unwrap();
    let err = src.pivot_to(&out).expect_err("must refuse overwrite");
    let msg = err.to_string().to_lowercase();
    assert!(msg.contains("exist") || msg.contains("overwrite"), "{msg}");
    assert_eq!(std::fs::read(&out).unwrap(), b"nope");
}

#[test]
fn test_pivot_to_errors_when_nothing_is_translated() {
    let src = Database::open_in_memory().unwrap();
    src.save_entries(&[StringEntry::new("b", "World", PathBuf::from("f.json"))])
        .unwrap();
    let dir_guard = recording_tempdir();
    let dir = dir_guard.path().to_path_buf();
    let out = dir.join("empty-pivot.locust.db");
    let err = src.pivot_to(&out).expect_err("must refuse empty pivot");
    assert!(
        err.to_string().to_lowercase().contains("no translated"),
        "{err}"
    );
    assert!(!out.exists(), "must not create an empty output db");
}

#[test]
fn control_repro_pivot_refuses_missing_controls_before_creating_output() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::open(&temp.path().join("source.db")).unwrap();
    let mut entry = StringEntry::new("line", "JA {name}", PathBuf::from("script.rpy"));
    entry.translation = Some("Hello".into());
    db.save_entries(&[entry]).unwrap();
    let output = temp.path().join("pivot.db");
    assert!(
        db.pivot_to(&output).is_err(),
        "invalid English must not become a pivot source"
    );
    assert!(!output.exists());
}

#[tokio::test]
async fn control_manual_and_imported_results_remain_reportable_and_block_pivot() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::open(&temp.path().join("source.db")).unwrap();
    let entry = StringEntry::new("line", r"JA \V[1]", PathBuf::from("data.json"));
    db.save_entries(&[entry]).unwrap();
    db.save_translation("line", "Hello", "manual")
        .await
        .unwrap();
    let saved = db.get_entries(&EntryFilter::default()).unwrap().remove(0);
    assert!(!crate::validation::Validator::validate_entry(&saved).is_empty());
    assert!(db.pivot_to(&temp.path().join("invalid.db")).is_err());
    // Batch import shares the same report/gate, while allowing stored draft
    // work to be repaired explicitly rather than deleting the user's text.
    db.save_translations_batch(vec![("line".into(), r"Hello \V[1]".into())], "import")
        .await
        .unwrap();
    let es = temp.path().join("es.db");
    let fr = temp.path().join("fr.db");
    db.pivot_to(&es).unwrap();
    db.pivot_to(&fr).unwrap();
    let es = Database::open(&es).unwrap();
    let fr = Database::open(&fr).unwrap();
    es.save_translation("line", r"Hola \V[1]", "manual")
        .await
        .unwrap();
    let saved = es.get_entries(&EntryFilter::default()).unwrap().remove(0);
    assert!(saved.require_preserved_translation_controls().is_ok());
    assert_eq!(saved.source, r"Hello \V[1]");
    assert_eq!(saved.injection_source().unwrap(), r"JA \V[1]");
    assert!(fr.get_entries(&EntryFilter::default()).unwrap()[0]
        .translation
        .is_none());
}

#[test]
fn guarded_entry_pages_preserve_transaction_ownership_on_success_and_error() {
    let db = Database::open_in_memory().unwrap();
    db.save_entries(&[make_entry("a", "original"), make_entry("b", "other")])
        .unwrap();
    let filter = EntryFilter {
        limit: Some(1),
        ..Default::default()
    };
    let (page, total) = db.get_entries_page(&filter).unwrap();
    assert_eq!(page[0].source, "original");
    assert_eq!(total, 2);
    assert!(lock_connection(&db.conn).is_autocommit());

    lock_connection(&db.conn)
        .execute("UPDATE strings SET metadata = '{' WHERE id = 'a'", [])
        .unwrap();
    assert!(db
        .get_entries_page(&filter)
        .unwrap_err()
        .to_string()
        .contains("malformed metadata"));
    assert!(lock_connection(&db.conn).is_autocommit());
    lock_connection(&db.conn)
        .execute("UPDATE strings SET metadata = '{}' WHERE id = 'a'", [])
        .unwrap();
    assert_eq!(
        db.get_entries_page(&filter).unwrap().0[0].source,
        "original"
    );

    lock_connection(&db.conn)
        .execute_batch("BEGIN; UPDATE strings SET source = 'caller edit' WHERE id = 'a';")
        .unwrap();
    let (page, total) = db.get_entries_page(&filter).unwrap();
    assert_eq!(page[0].source, "caller edit");
    assert_eq!(total, 2);
    assert!(!lock_connection(&db.conn).is_autocommit());

    lock_connection(&db.conn)
        .execute("UPDATE strings SET metadata = '{' WHERE id = 'a'", [])
        .unwrap();
    assert!(db.get_entries_page(&filter).is_err());
    {
        let conn = lock_connection(&db.conn);
        assert!(!conn.is_autocommit());
        let source: String = conn
            .query_row("SELECT source FROM strings WHERE id = 'a'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(source, "caller edit");
        conn.execute_batch("ROLLBACK").unwrap();
    }
    assert!(lock_connection(&db.conn).is_autocommit());
    let (page, total) = db.get_entries_page(&filter).unwrap();
    assert_eq!(page[0].source, "original");
    assert_eq!(total, 2);
}

#[test]
fn guarded_entry_pages_reuse_a_pinned_wal_snapshot() {
    let parent = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap());
    let dir = tempfile::Builder::new()
        .prefix("sqlite-page-snapshot-")
        .tempdir_in(parent)
        .unwrap();
    let path = dir.path().join("project.db");
    let db = Database::open(&path).unwrap();
    db.save_entries(&[make_entry("a", "original"), make_entry("b", "other")])
        .unwrap();
    let writer = Database::open(&path).unwrap();
    {
        let conn = lock_connection(&db.conn);
        conn.execute_batch("BEGIN DEFERRED").unwrap();
        let count: usize = conn
            .query_row("SELECT COUNT(*) FROM strings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }
    writer
        .save_entries(&[
            make_entry("a", "writer edit"),
            make_entry("c", "writer insertion"),
        ])
        .unwrap();
    assert_eq!(writer.count_entries(&EntryFilter::default()).unwrap(), 3);

    for status in [None, Some(StringStatus::Pending)] {
        let filter = EntryFilter {
            status,
            limit: Some(10),
            ..Default::default()
        };
        let (page, total) = db.get_entries_page(&filter).unwrap();
        assert_eq!(total, 2);
        assert_eq!(
            page.iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(page[0].source, "original");
        assert!(!lock_connection(&db.conn).is_autocommit());
    }
    lock_connection(&db.conn).execute_batch("ROLLBACK").unwrap();
    let (page, total) = db.get_entries_page(&EntryFilter::default()).unwrap();
    assert_eq!(total, 3);
    assert_eq!(page[0].source, "writer edit");
    assert!(lock_connection(&db.conn).is_autocommit());
}

#[test]
fn guarded_entry_pages_reopen_existing_database_without_schema_changes() {
    let parent = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap());
    let dir = tempfile::Builder::new()
        .prefix("sqlite-page-existing-")
        .tempdir_in(parent)
        .unwrap();
    let path = dir.path().join("project.db");
    let schema_state = |db: &Database| {
        let conn = lock_connection(&db.conn);
        let version: i64 = conn
            .pragma_query_value(None, "schema_version", |row| row.get(0))
            .unwrap();
        let indexes: Vec<(String, Option<String>)> = conn
            .prepare(
                "SELECT name, sql FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = 'strings' ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (version, indexes)
    };
    let db = Database::open(&path).unwrap();
    db.save_entries(&[make_entry("b", "other"), make_entry("a", "retained")])
        .unwrap();
    let before = schema_state(&db);
    assert_eq!(
        before
            .1
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        [
            "idx_strings_file",
            "idx_strings_status",
            "sqlite_autoindex_strings_1"
        ]
    );
    drop(db);

    for _ in 0..2 {
        let db = Database::open(&path).unwrap();
        assert_eq!(schema_state(&db), before);
        for status in [None, Some(StringStatus::Pending)] {
            let (page, total) = db
                .get_entries_page(&EntryFilter {
                    status,
                    limit: Some(1),
                    offset: Some(0),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(total, 2);
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].id, "a");
            assert_eq!(page[0].source, "retained");
        }
        assert_eq!(schema_state(&db), before);
    }
}

#[tokio::test]
async fn strings_guarded_status_conflict_preserves_row_history_and_revision() {
    let db = Database::open_in_memory().unwrap();
    let mut entry = make_entry("approval", "Hello");
    entry.translation = Some("V1".into());
    db.save_entries(&[entry]).unwrap();
    db.save_translation("approval", "V2", "other-provider")
        .await
        .unwrap();
    let before = serde_json::to_value(db.get_entry("approval").unwrap().unwrap()).unwrap();
    let history = serde_json::to_value(db.get_string_history("approval", 50).unwrap()).unwrap();
    let revision = db.get_stats().unwrap();
    for expected in [Some("V1".into()), None, Some(String::new())] {
        assert_eq!(
            db.update_entry_status_guarded("approval", StringStatus::Approved, Some(expected))
                .await
                .unwrap(),
            TranslationSaveOutcome::Conflict
        );
        assert_eq!(
            serde_json::to_value(db.get_entry("approval").unwrap().unwrap()).unwrap(),
            before
        );
        assert_eq!(
            serde_json::to_value(db.get_string_history("approval", 50).unwrap()).unwrap(),
            history
        );
        let after = db.get_stats().unwrap();
        assert_eq!(after.content_epoch, revision.content_epoch);
        assert_eq!(after.content_revision, revision.content_revision);
    }
}

#[tokio::test]
async fn strings_guarded_status_matches_null_empty_and_text_without_changing_attribution() {
    for translation in [None, Some(""), Some("V1")] {
        let db = Database::open_in_memory().unwrap();
        let mut entry = make_entry("approval", "Hello");
        entry.translation = translation.map(str::to_owned);
        entry.provider_used = Some("original-provider".into());
        entry.translated_at = Some(entry.created_at);
        entry.metadata.insert(
            STALE_TRANSLATION_METADATA_KEY.into(),
            serde_json::json!({"source":"Old"}),
        );
        db.save_entries(&[entry.clone()]).unwrap();
        let wrong = if translation.is_none() {
            Some(String::new())
        } else {
            None
        };
        assert_eq!(
            db.update_entry_status_guarded("approval", StringStatus::Approved, Some(wrong))
                .await
                .unwrap(),
            TranslationSaveOutcome::Conflict
        );
        for status in [StringStatus::Reviewed, StringStatus::Approved] {
            assert_eq!(
                db.update_entry_status_guarded(
                    "approval",
                    status.clone(),
                    Some(translation.map(str::to_owned))
                )
                .await
                .unwrap(),
                TranslationSaveOutcome::Updated
            );
            let saved = db.get_entry("approval").unwrap().unwrap();
            assert_eq!(saved.translation, entry.translation);
            assert_eq!(saved.status, status);
            assert_eq!(saved.provider_used, entry.provider_used);
            assert_eq!(saved.translated_at, entry.translated_at);
            assert!(saved.reviewed_at.is_some());
            assert!(!saved.metadata.contains_key(STALE_TRANSLATION_METADATA_KEY));
        }
    }
}

#[tokio::test]
async fn strings_guarded_status_distinguishes_missing_and_keeps_legacy_updates() {
    let db = Database::open_in_memory().unwrap();
    for expected in [None, Some(None), Some(Some("V1".into()))] {
        assert_eq!(
            db.update_entry_status_guarded("missing", StringStatus::Approved, expected)
                .await
                .unwrap(),
            TranslationSaveOutcome::Missing
        );
    }
    db.save_entries(&[make_entry("approval", "Hello")]).unwrap();
    assert_eq!(
        db.update_entry_status_guarded("approval", StringStatus::Approved, None)
            .await
            .unwrap(),
        TranslationSaveOutcome::Updated
    );
    db.update_entry_status("approval", StringStatus::Pending)
        .await
        .unwrap();
    db.update_entry_status("missing", StringStatus::Approved)
        .await
        .unwrap();
    assert_eq!(
        db.get_entry("approval").unwrap().unwrap().status,
        StringStatus::Pending
    );
}

/// The command line and the app can work on one project. Work that reads before
/// it writes waits for the other one, like every single write does.
#[tokio::test]
async fn changes_that_read_first_wait_for_another_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("game.locust.db");
    let db = Database::open(&path).unwrap();
    db.save_entries(&[make_entry("a", "Hello")]).unwrap();
    let other = rusqlite::Connection::open(&path).unwrap();
    let write = || {
        other
            .execute_batch("BEGIN IMMEDIATE; UPDATE strings SET context = 'other'")
            .unwrap();
    };
    let commit_later = || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        other.execute_batch("COMMIT").unwrap();
    };

    write();
    std::thread::scope(|scope| {
        let merge = scope.spawn(|| db.merge_entries(&[make_entry("a", "Hello there")]));
        commit_later();
        merge.join().unwrap().unwrap();
    });
    assert_eq!(db.get_entry("a").unwrap().unwrap().source, "Hello there");

    write();
    let term = crate::database::GlossaryEntry {
        term: "Hero".into(),
        translation: "Héroe".into(),
        lang_pair: "en-es".into(),
        context: None,
        case_sensitive: false,
    };
    std::thread::scope(|scope| {
        let merge = scope.spawn(|| db.merge_glossary_entries(std::slice::from_ref(&term), false));
        commit_later();
        merge.join().unwrap().unwrap();
    });
    assert_eq!(db.get_glossary("en-es").unwrap().len(), 1);
}
