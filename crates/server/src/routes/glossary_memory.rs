use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use locust_core::database::{Database, GlobalMemoryDb, GlossaryEntry};
use locust_core::fuzzy::{prepare, similarity_prepared};
use locust_core::glossary::GlossarySaveError;
use locust_core::models::StringEntry;
use serde::{Deserialize, Serialize};
use std::collections::{hash_map::Entry, HashMap};
use std::sync::Arc;

use crate::{
    err, run_owned_project_operation, try_project_operation, ApiError, AppState, ProjectRead,
};

#[derive(Deserialize)]
pub(crate) struct GlossaryQuery {
    lang_pair: String,
    #[serde(default)]
    expected_database: Option<std::path::PathBuf>,
}

pub(crate) async fn get_glossary(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GlossaryQuery>,
) -> Result<Json<Vec<GlossaryEntry>>, ApiError> {
    if state.current_project.read().await.is_none() {
        return Err(err(StatusCode::BAD_REQUEST, "no project open"));
    }
    state
        .glossary
        .get_all(&q.lang_pair)
        .map(Json)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))
}

#[derive(Deserialize)]
pub(crate) struct AddGlossaryRequest {
    term: String,
    translation: String,
    lang_pair: String,
    context: Option<String>,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    expected_entry: Option<GlossaryEntry>,
    #[serde(default)]
    expected_database: Option<std::path::PathBuf>,
}

pub(crate) async fn add_glossary(
    State(state): State<Arc<AppState>>,
    Json(entry): Json<AddGlossaryRequest>,
) -> Result<StatusCode, ApiError> {
    let _guard = try_project_operation(&state).map_err(|m| err(StatusCode::CONFLICT, m))?;
    check_glossary_project(&state, entry.expected_database.as_deref()).await?;
    state
        .glossary
        .add_entry_guarded(
            &GlossaryEntry {
                term: entry.term,
                translation: entry.translation,
                lang_pair: entry.lang_pair,
                context: entry.context,
                case_sensitive: entry.case_sensitive,
            },
            entry.expected_entry.as_ref(),
        )
        .map_err(|e| {
            let status = match &e {
                GlossarySaveError::Conflict => StatusCode::CONFLICT,
                GlossarySaveError::Unusable(_) => StatusCode::BAD_REQUEST,
                GlossarySaveError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            err(status, e)
        })?;
    Ok(if entry.expected_entry.is_some() {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    })
}

pub(crate) async fn delete_glossary(
    State(state): State<Arc<AppState>>,
    AxumPath(term): AxumPath<String>,
    Query(q): Query<GlossaryQuery>,
) -> Result<StatusCode, ApiError> {
    let _guard = try_project_operation(&state).map_err(|m| err(StatusCode::CONFLICT, m))?;
    check_glossary_project(&state, q.expected_database.as_deref()).await?;
    state
        .glossary
        .delete(&term, &q.lang_pair)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(StatusCode::NO_CONTENT)
}

// Call only while holding the project reservation, which serializes this
// check and the synchronous mutation with open-project connection replacement.
async fn check_glossary_project(
    state: &AppState,
    expected_database: Option<&std::path::Path>,
) -> Result<(), ApiError> {
    let project_guard = state.current_project.read().await;
    let project = project_guard
        .as_ref()
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "no project open"))?;
    if let Some(expected) = expected_database {
        let database = project
            .database_path
            .as_deref()
            .unwrap_or(std::path::Path::new(":memory:"));
        if expected != database || expected != state.db.path() {
            return Err(err(
                StatusCode::CONFLICT,
                "project changed before glossary mutation; retry",
            ));
        }
    }
    Ok(())
}

pub(crate) async fn memory_stats(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project = state
        .db
        .memory_count()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let global = state
        .global_memory
        .memory_count()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let mut stats = serde_json::json!({
        "project_entries": project,
        "global_entries": global,
    });
    if let Some(degraded) = &state.global_memory_degraded {
        stats["degraded"] = serde_json::json!(degraded);
    }
    Ok(Json(stats))
}

fn parse_memory_limit(value: &str) -> Option<usize> {
    let digits = value.strip_prefix('+').unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    // Clamp while accumulating so even integers larger than u64 remain valid.
    Some(digits.bytes().fold(0, |limit, digit| {
        (limit * 10 + usize::from(digit - b'0')).min(500)
    }))
}

pub(crate) async fn list_memory(
    State(state): State<Arc<AppState>>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    // This single DB read (including list count + rows) holds the connection
    // mutex, also used by writes and connection replacement. Reserving the
    // whole project would make concurrent Memory page reads reject each other.
    if state.current_project.read().await.is_none() {
        return Err(err(StatusCode::BAD_REQUEST, "no project open"));
    }
    let search = params.get("search").map(|s| s.as_str());
    let lang_pair = params.get("lang_pair").map(|s| s.as_str());
    let limit: usize = params
        .get("limit")
        .and_then(|s| parse_memory_limit(s))
        .unwrap_or(50);
    let offset: usize = params
        .get("offset")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let (entries, total) = state
        .db
        .list_memory(search, lang_pair, limit, offset)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(serde_json::json!({
        "entries": entries,
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

#[derive(Deserialize)]
pub(crate) struct MemorySuggestionsQuery {
    entry_id: String,
    lang_pair: String,
}

#[derive(Debug, Serialize)]
struct MemorySuggestion {
    source: String,
    translation: String,
    score: f64,
    origin: &'static str,
    uses: i64,
}

#[cfg(test)]
thread_local! {
    static PREPARATIONS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// The entry's saved translation is required to distinguish redundant exact
/// matches from useful alternatives. Reads never increment memory usage.
fn fuzzy_suggestions(
    entry: &StringEntry,
    lang_pair: &str,
    project_db: &Database,
    global_db: &GlobalMemoryDb,
    limit: usize,
    threshold: f64,
) -> locust_core::Result<Vec<MemorySuggestion>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    #[cfg(test)]
    PREPARATIONS.with(|counts| {
        let (query, candidates) = counts.get();
        counts.set((query + 1, candidates));
    });
    let query = prepare(&entry.source);
    let source_hash = entry.source_hash();
    let mut unique: HashMap<(String, String), MemorySuggestion> = HashMap::new();
    // Exact hits bypass the fuzzy cap and still share exclusion and deduplication.
    for (origin, exact, candidates) in [
        (
            "project",
            project_db.lookup_memory_entry(&source_hash, lang_pair)?,
            project_db.memory_candidates(lang_pair, &entry.source, threshold, 3000)?,
        ),
        (
            "global",
            global_db.lookup_memory_entry(&source_hash, lang_pair)?,
            global_db.memory_candidates(lang_pair, &entry.source, threshold, 3000)?,
        ),
    ] {
        for candidate in candidates.into_iter().chain(exact) {
            let exact = candidate.source_hash == source_hash;
            if exact && entry.translation.as_deref() == Some(candidate.translation.as_str()) {
                continue;
            }
            #[cfg(test)]
            PREPARATIONS.with(|counts| {
                let (query, candidates) = counts.get();
                counts.set((query, candidates + 1));
            });
            let prepared_candidate = prepare(&candidate.source);
            let score = if exact {
                1.0
            } else if let Some(score) = similarity_prepared(&query, &prepared_candidate, threshold)
            {
                score
            } else {
                continue;
            };
            let key = (
                prepared_candidate.into_normalized(),
                candidate.translation.clone(),
            );
            let suggestion = MemorySuggestion {
                source: candidate.source,
                translation: candidate.translation,
                score,
                origin,
                uses: candidate.uses,
            };
            match unique.entry(key) {
                Entry::Vacant(slot) => {
                    slot.insert(suggestion);
                }
                Entry::Occupied(mut slot) => {
                    let winner = slot.get();
                    if suggestion.score > winner.score
                        || (suggestion.score == winner.score && suggestion.uses > winner.uses)
                    {
                        slot.insert(suggestion);
                    }
                }
            }
        }
    }
    let mut suggestions: Vec<_> = unique.into_values().collect();
    suggestions.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.uses.cmp(&a.uses))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.translation.cmp(&b.translation))
    });
    suggestions.truncate(limit);
    Ok(suggestions)
}

pub(crate) async fn memory_suggestions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<MemorySuggestionsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    // Unlike the list reads, scoring spans multiple DB calls in a blocking
    // worker: an open may swap the connection between reading the entry and
    // its project candidates.
    let read = ProjectRead::begin(&state)?;
    if state.current_project.read().await.is_none() {
        return Err(err(StatusCode::BAD_REQUEST, "no project open"));
    }
    if query.lang_pair.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "lang_pair is required"));
    }
    // A request that is cancelled cannot stop its scan of the memory. Moving
    // quickly through the rows must not pile the scans up.
    static SCANS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let scan = SCANS
        .acquire()
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    tokio::task::spawn_blocking(move || {
        let _scan = scan;
        let suggest = || -> Result<_, ApiError> {
            let entry = state
                .db
                .get_entry(&query.entry_id)
                .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
                .ok_or_else(|| err(StatusCode::NOT_FOUND, "entry not found"))?;
            fuzzy_suggestions(
                &entry,
                &query.lang_pair,
                &state.db,
                &state.global_memory,
                5,
                0.6,
            )
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))
        };
        let suggestions = read.finish(&state, suggest())??;
        Ok(Json(serde_json::json!({ "suggestions": suggestions })))
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
}

pub(crate) async fn delete_memory_entry(
    State(state): State<Arc<AppState>>,
    AxumPath((hash, lang_pair)): AxumPath<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _guard = try_project_operation(&state).map_err(|m| err(StatusCode::CONFLICT, m))?;
    if state.current_project.read().await.is_none() {
        return Err(err(StatusCode::BAD_REQUEST, "no project open"));
    }
    state
        .db
        .delete_memory(&hash, &lang_pair)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::json!({"ok": true})))
}

pub(crate) async fn clear_memory(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let guard = try_project_operation(&state).map_err(|m| err(StatusCode::CONFLICT, m))?;
    run_owned_project_operation(guard, async move { clear_memory_owned(state).await })
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?
}

async fn clear_memory_owned(state: Arc<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    if state.current_project.read().await.is_none() {
        return Err(err(StatusCode::BAD_REQUEST, "no project open"));
    }
    state
        .db
        .clear_memory()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    // Legacy global entries are cleared too, as before; nothing writes them now.
    state
        .global_memory
        .clear_memory()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::json!({"ok": true})))
}

pub(crate) async fn memory_lang_pairs(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<String>>, ApiError> {
    // The connection mutex serializes this query with writes and replacement;
    // no project reservation is needed alongside the page's entries read.
    if state.current_project.read().await.is_none() {
        return Err(err(StatusCode::BAD_REQUEST, "no project open"));
    }
    state
        .db
        .memory_lang_pairs()
        .map(Json)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))
}

#[cfg(test)]
mod tests {
    use crate::routes::test_support::*;

    use super::*;
    use locust_core::fuzzy::{normalize, similarity_at_threshold};

    // Frozen route control flow; the compatibility scorer is checked against
    // the W5-03 snapshot in core, so this isolates ranking/dedupe changes.
    fn legacy_fuzzy_suggestions(
        entry: &StringEntry,
        lang_pair: &str,
        project_db: &Database,
        global_db: &GlobalMemoryDb,
        limit: usize,
        threshold: f64,
    ) -> locust_core::Result<Vec<MemorySuggestion>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let source_hash = entry.source_hash();
        let mut unique: HashMap<(String, String), MemorySuggestion> = HashMap::new();
        // Exact hits bypass the fuzzy cap and still share exclusion and deduplication.
        for (origin, exact, candidates) in [
            (
                "project",
                project_db.lookup_memory_entry(&source_hash, lang_pair)?,
                project_db.memory_candidates(lang_pair, &entry.source, threshold, 3000)?,
            ),
            (
                "global",
                global_db.lookup_memory_entry(&source_hash, lang_pair)?,
                global_db.memory_candidates(lang_pair, &entry.source, threshold, 3000)?,
            ),
        ] {
            for candidate in candidates.into_iter().chain(exact) {
                let exact = candidate.source_hash == source_hash;
                if exact && entry.translation.as_deref() == Some(candidate.translation.as_str()) {
                    continue;
                }
                let score = if exact {
                    1.0
                } else if let Some(score) =
                    similarity_at_threshold(&entry.source, &candidate.source, threshold)
                {
                    score
                } else {
                    continue;
                };
                let key = (normalize(&candidate.source), candidate.translation.clone());
                let suggestion = MemorySuggestion {
                    source: candidate.source,
                    translation: candidate.translation,
                    score,
                    origin,
                    uses: candidate.uses,
                };
                match unique.entry(key) {
                    Entry::Vacant(slot) => {
                        slot.insert(suggestion);
                    }
                    Entry::Occupied(mut slot) => {
                        let winner = slot.get();
                        if suggestion.score > winner.score
                            || (suggestion.score == winner.score && suggestion.uses > winner.uses)
                        {
                            slot.insert(suggestion);
                        }
                    }
                }
            }
        }
        let mut suggestions: Vec<_> = unique.into_values().collect();
        suggestions.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.uses.cmp(&a.uses))
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| a.translation.cmp(&b.translation))
        });
        suggestions.truncate(limit);
        Ok(suggestions)
    }

    #[tokio::test]
    async fn memory_suggestions_prepared_match_legacy_bytes_and_order() {
        let project = locust_core::database::Database::open_in_memory().unwrap();
        let global = locust_core::database::GlobalMemoryDb::open_in_memory().unwrap();
        for (source, translation, uses, in_global) in [
            ("Hello", "Alternative", 1, false),
            ("Hello", "Current", 1, true),
            ("HELLO", "Alternative", 1, false),
            (" hello \t", "Alternative", 3, true),
            ("Hullo", "Beta", 2, false),
            ("Hallo", "Alpha", 2, false),
            ("Hxllo", "Zeta", 2, true),
            ("Hexxo", "At threshold", 1, false),
            ("xxxxx", "Below threshold", 1, true),
            ("HÉLLO 世界", "Unicode", 1, false),
            ("héllo\t世界", "Unicode", 2, true),
            ("İ", "Expansion", 1, false),
            ("i\u{307}", "Expansion", 2, true),
            ("\t", "Empty", 1, false),
            ("", "Empty", 1, true),
            ("  ", "Other empty", 1, true),
            ("hello\0world", "NUL", 1, false),
        ] {
            let hash = locust_core::database::sha256_hex(source.as_bytes());
            for _ in 0..uses {
                if in_global {
                    global
                        .save_memory(&hash, source, translation, "en-es")
                        .await
                        .unwrap();
                } else {
                    project
                        .save_memory(&hash, source, translation, "en-es")
                        .await
                        .unwrap();
                }
            }
        }
        // Equal capped comparisons must still have distinct full dedupe keys.
        let prefix = "a".repeat(locust_core::fuzzy::MAX_CHARS);
        for (suffix, in_global) in [("X", false), ("Y", true)] {
            let source = format!("{prefix}{suffix}");
            let hash = locust_core::database::sha256_hex(source.as_bytes());
            if in_global {
                global
                    .save_memory(&hash, &source, "Long", "en-es")
                    .await
                    .unwrap();
            } else {
                project
                    .save_memory(&hash, &source, "Long", "en-es")
                    .await
                    .unwrap();
            }
        }
        let mut comparisons = 0;
        for query in ["Hello", " HÉLLO\t世界 ", "İ", " \t", "", prefix.as_str()] {
            let entry = translated("row", query, "story.html", "Current");
            for threshold in [0.0, 0.6, 1.0] {
                for limit in [0, 5, 50] {
                    let old = legacy_fuzzy_suggestions(
                        &entry, "en-es", &project, &global, limit, threshold,
                    )
                    .unwrap();
                    let new = super::fuzzy_suggestions(
                        &entry, "en-es", &project, &global, limit, threshold,
                    )
                    .unwrap();
                    assert_eq!(
                        serde_json::to_vec(&new).unwrap(),
                        serde_json::to_vec(&old).unwrap(),
                        "query={query:?}, threshold={threshold}, limit={limit}"
                    );
                    comparisons += 1;
                }
            }
        }
        println!("suggestion equivalence: {comparisons} byte-identical ordered JSON arrays");
    }

    #[tokio::test]
    async fn memory_suggestions_prepare_query_once_per_request() {
        let project = locust_core::database::Database::open_in_memory().unwrap();
        let global = locust_core::database::GlobalMemoryDb::open_in_memory().unwrap();
        let entry = translated("row", "Hello world query", "story.html", "Current");
        for i in 0..32 {
            project
                .save_memory(
                    &format!("p{i}"),
                    "Hello world here",
                    &format!("Project {i}"),
                    "en-es",
                )
                .await
                .unwrap();
            global
                .save_memory(
                    &format!("g{i}"),
                    "Hello world there",
                    &format!("Global {i}"),
                    "en-es",
                )
                .await
                .unwrap();
        }
        // Synchronous scoring stays on this thread, isolating concurrent tests.
        for _ in 0..2 {
            super::PREPARATIONS.with(|counts| counts.set((0, 0)));
            let rows =
                super::fuzzy_suggestions(&entry, "en-es", &project, &global, 5, 0.6).unwrap();
            assert_eq!(rows.len(), 5);
            assert_eq!(super::PREPARATIONS.with(|counts| counts.get()), (1, 64));
        }
        super::PREPARATIONS.with(|counts| counts.set((0, 0)));
        assert!(
            super::fuzzy_suggestions(&entry, "en-es", &project, &global, 0, 0.6)
                .unwrap()
                .is_empty()
        );
        assert_eq!(super::PREPARATIONS.with(|counts| counts.get()), (0, 0));
        println!("request preparation counts: query=1, candidates=64, repeated for 2 requests; zero limit=0");
    }

    #[test]
    fn memory_limit_caps_valid_decimal_integers_without_overflow() {
        for (value, expected) in [
            ("0", 0),
            ("000", 0),
            ("+0", 0),
            ("1", 1),
            ("50", 50),
            ("+50", 50),
            ("000050", 50),
            ("499", 499),
            ("500", 500),
            ("501", 500),
            ("000501", 500),
            ("+000501", 500),
            ("18446744073709551615", 500),
            ("18446744073709551616", 500),
            ("+18446744073709551616", 500),
            (
                "999999999999999999999999999999999999999999999999999999999999999999",
                500,
            ),
        ] {
            assert_eq!(super::parse_memory_limit(value), Some(expected), "{value}");
        }
    }

    #[test]
    fn memory_limit_rejects_invalid_syntax_even_after_reaching_the_cap() {
        for value in [
            "",
            "nope",
            "-1",
            "-0",
            "1.5",
            " 501",
            "501 ",
            "501\n",
            "999999999999999999999999x",
            "+",
            "++50",
            "+-0",
            "１２",
        ] {
            assert_eq!(super::parse_memory_limit(value), None, "{value}");
        }
    }

    #[tokio::test]
    async fn memory_reads_do_not_contend_with_each_other_or_project_operations() {
        use axum::extract::State;
        use std::sync::atomic::Ordering;

        let (url, _server, state) = setup_with_state().await;
        mark_project_open(&state).await;
        state
            .db
            .save_memory("hello", "Hello", "Hola", "en-es")
            .await
            .unwrap();
        // Reproduce a language-pair read yielding after admission, before the
        // entries request arrives. It must never reserve the live project.
        let project = state.current_project.write().await;
        let pairs = super::memory_lang_pairs(State(state.clone()));
        tokio::pin!(pairs);
        assert!(futures_util::poll!(&mut pairs).is_pending());
        assert_eq!(state.project_exclusive.load(Ordering::SeqCst), 0);
        drop(project);
        assert_eq!(pairs.await.unwrap().0, ["en-es"]);

        // A read is safe even while another operation owns the project: each
        // database method serializes with writes and connection replacement.
        let guard = crate::try_project_operation(&state).unwrap();
        for path in [
            "/api/memory?limit=50",
            "/api/memory/lang-pairs",
            "/api/memory/stats",
        ] {
            let response = client().get(format!("{url}{path}")).send().await.unwrap();
            assert_eq!(response.status(), 200, "{path}");
            let body: serde_json::Value = response.json().await.unwrap();
            match path {
                "/api/memory?limit=50" => {
                    assert_eq!(body["total"], 1);
                    assert_eq!(body["entries"][0]["translation"], "Hola");
                }
                "/api/memory/lang-pairs" => assert_eq!(body, serde_json::json!(["en-es"])),
                _ => assert_eq!(body["project_entries"], 1),
            }
        }
        drop(guard);
        assert!(crate::try_project_operation(&state).is_ok());
    }

    #[tokio::test]
    async fn memory_suggestions_require_open_project_pair_and_known_entry() {
        let (url, _h, state) = setup_with_state().await;
        state
            .db
            .save_entries(&[translated("row", "Hello", "story.html", "Hola")])
            .unwrap();
        let response = client()
            .get(format!(
                "{url}/api/memory/suggestions?entry_id=row&lang_pair=en-es"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert_eq!(response.text().await.unwrap(), "no project open");
        mark_project_open(&state).await;
        for query in [
            "entry_id=row",
            "entry_id=row&lang_pair=",
            "entry_id=row&lang_pair=%20",
            "lang_pair=en-es",
        ] {
            let response = client()
                .get(format!("{url}/api/memory/suggestions?{query}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400, "{query}");
        }
        let response = client()
            .get(format!(
                "{url}/api/memory/suggestions?entry_id=missing&lang_pair=en-es"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        assert_eq!(response.text().await.unwrap(), "entry not found");
    }

    #[tokio::test]
    async fn memory_suggestions_merge_dedupe_rank_filter_and_do_not_write() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let entry = translated("row", "Hello", "story.html", "Current");
        state.db.save_entries(std::slice::from_ref(&entry)).unwrap();
        let hash = entry.source_hash();
        state
            .db
            .save_memory(&hash, "Hello", "Current", "en-es")
            .await
            .unwrap();
        state
            .global_memory
            .save_memory(&hash, "Hello", "Alternative", "en-es")
            .await
            .unwrap();
        state
            .db
            .save_memory("duplicate", "Hallo", "Hola", "en-es")
            .await
            .unwrap();
        for _ in 0..3 {
            state
                .global_memory
                .save_memory("duplicate", "HALLO", "Hola", "en-es")
                .await
                .unwrap();
        }
        state
            .db
            .save_memory("same-source", "Hallo", "Otra", "en-es")
            .await
            .unwrap();
        state
            .db
            .save_memory("threshold", "Hexxo", "At threshold", "en-es")
            .await
            .unwrap();
        state
            .db
            .save_memory("low", "xxxxx", "Below threshold", "en-es")
            .await
            .unwrap();
        state
            .db
            .save_memory("long", "A much longer source", "Too long", "en-es")
            .await
            .unwrap();
        state
            .global_memory
            .save_memory("other-lang", "Hallo", "Bonjour", "en-fr")
            .await
            .unwrap();
        let before_project =
            serde_json::to_value(state.db.list_memory(None, None, 50, 0).unwrap().0).unwrap();
        let before_global = serde_json::to_value(
            state
                .global_memory
                .list_memory(None, None, 50, 0)
                .unwrap()
                .0,
        )
        .unwrap();
        let response = client()
            .get(format!(
                "{url}/api/memory/suggestions?entry_id=row&lang_pair=en-es"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        let suggestions = body["suggestions"].as_array().unwrap();
        assert_eq!(suggestions.len(), 4);
        assert_eq!(
            suggestions[0],
            serde_json::json!({ "source": "Hello", "translation": "Alternative", "score": 1.0, "origin": "global", "uses": 1 })
        );
        assert_eq!(
            suggestions[1],
            serde_json::json!({ "source": "HALLO", "translation": "Hola", "score": 0.8, "origin": "global", "uses": 3 })
        );
        assert_eq!(suggestions[2]["translation"], "Otra");
        assert_eq!(suggestions[2]["origin"], "project");
        assert_eq!(suggestions[3]["score"], 0.6);
        assert_eq!(
            serde_json::to_value(state.db.list_memory(None, None, 50, 0).unwrap().0).unwrap(),
            before_project
        );
        assert_eq!(
            serde_json::to_value(
                state
                    .global_memory
                    .list_memory(None, None, 50, 0)
                    .unwrap()
                    .0
            )
            .unwrap(),
            before_global
        );
        assert_eq!(
            state
                .db
                .get_entry("row")
                .unwrap()
                .unwrap()
                .translation
                .as_deref(),
            Some("Current")
        );
    }

    #[tokio::test]
    async fn memory_suggestions_keep_exact_hits_for_untranslated_entries_and_other_sources() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let mut entry = translated("file#row/1", "Hello", "story.html", "");
        entry.translation = None;
        state.db.save_entries(std::slice::from_ref(&entry)).unwrap();
        state
            .db
            .save_memory(&entry.source_hash(), "Hello", "", "en-es")
            .await
            .unwrap();
        state
            .global_memory
            .save_memory("different-hash", "HELLO", "", "en-es")
            .await
            .unwrap();
        let response = client()
            .get(format!("{url}/api/memory/suggestions"))
            .query(&[("entry_id", entry.id.as_str()), ("lang_pair", "en-es")])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["suggestions"].as_array().unwrap().len(), 1);
        assert_eq!(body["suggestions"][0]["translation"], "");
        assert_eq!(body["suggestions"][0]["origin"], "project");

        entry.translation = Some(String::new());
        state.db.save_entries(std::slice::from_ref(&entry)).unwrap();
        let response = client()
            .get(format!("{url}/api/memory/suggestions"))
            .query(&[("entry_id", entry.id.as_str()), ("lang_pair", "en-es")])
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = response.json().await.unwrap();
        // Only the identical raw hash is excluded, not a normalized exact hit.
        assert_eq!(body["suggestions"][0]["origin"], "global");
        assert_eq!(body["suggestions"][0]["score"], 1.0);
    }

    #[tokio::test]
    async fn memory_suggestions_limit_to_five_and_return_empty_results() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let entry = translated("row", "Hello", "story.html", "Current");
        state.db.save_entries(&[entry]).unwrap();
        for i in 0..7 {
            for _ in 0..=i {
                state
                    .db
                    .save_memory(
                        &format!("candidate{i}"),
                        "Hallo",
                        &format!("Translation {i}"),
                        "en-es",
                    )
                    .await
                    .unwrap();
            }
        }
        let response = client()
            .get(format!(
                "{url}/api/memory/suggestions?entry_id=row&lang_pair=en-es"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        let rows = body["suggestions"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows.iter()
                .map(|row| row["uses"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [7, 6, 5, 4, 3]
        );
        let response = client()
            .get(format!(
                "{url}/api/memory/suggestions?entry_id=row&lang_pair=en-fr"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<serde_json::Value>().await.unwrap(),
            serde_json::json!({"suggestions": []})
        );
    }

    #[tokio::test]
    async fn memory_suggestions_dedupe_keeps_best_score_before_uses() {
        let project = locust_core::database::Database::open_in_memory().unwrap();
        let global = locust_core::database::GlobalMemoryDb::open_in_memory().unwrap();
        let source = "a".repeat(2000);
        let entry = translated("row", &source, "story.html", "Current");
        let padded = format!("{}{source}", " ".repeat(500));
        for _ in 0..2 {
            project
                .save_memory("padded", &padded, "Shared", "en-es")
                .await
                .unwrap();
        }
        global
            .save_memory("plain", &source, "Shared", "en-es")
            .await
            .unwrap();
        let rows = super::fuzzy_suggestions(&entry, "en-es", &project, &global, 5, 0.6).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].score, 1.0);
        assert_eq!(rows[0].origin, "global");
        assert_eq!(rows[0].uses, 1);
        assert!(
            super::fuzzy_suggestions(&entry, "en-es", &project, &global, 0, 0.6)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_save_is_accepted_while_background_reads_are_running() {
        use crate::routes::{io, speakers};
        use axum::extract::{Query, State};

        let (_url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let suggestions = super::memory_suggestions(
            State(state.clone()),
            Query(super::MemorySuggestionsQuery {
                entry_id: "row".into(),
                lang_pair: "en-es".into(),
            }),
        );
        let owner = serde_json::json!({
            "database_path": "a.db", "project_path": "game", "format_id": "renpy"
        });
        let speakers = speakers::list_speakers(
            State(state.clone()),
            Query(serde_json::from_value(owner).unwrap()),
        );
        let issues = io::list_validation_issues(State(state.clone()), Query(Default::default()));
        let summary = io::validation_summary(State(state.clone()));

        // Each read stops after its admission, waiting for the project info.
        let project = state.current_project.write().await;
        tokio::pin!(suggestions, speakers, issues, summary);
        assert!(futures_util::poll!(&mut suggestions).is_pending());
        assert!(futures_util::poll!(&mut speakers).is_pending());
        assert!(futures_util::poll!(&mut issues).is_pending());
        assert!(futures_util::poll!(&mut summary).is_pending());
        assert!(crate::try_project_operation(&state).is_ok());
        drop(project);
    }

    #[tokio::test]
    async fn a_read_is_refused_when_a_project_was_opened_meanwhile() {
        use crate::routes::io;
        use axum::extract::{Query, State};

        let (_url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let suggestions = super::memory_suggestions(
            State(state.clone()),
            Query(super::MemorySuggestionsQuery {
                entry_id: "row".into(),
                lang_pair: "en-es".into(),
            }),
        );
        let issues = io::list_validation_issues(State(state.clone()), Query(Default::default()));
        let summary = io::validation_summary(State(state.clone()));

        // Each read is admitted, and then waits for the project info.
        let project = state.current_project.write().await;
        tokio::pin!(suggestions, issues, summary);
        assert!(futures_util::poll!(&mut suggestions).is_pending());
        assert!(futures_util::poll!(&mut issues).is_pending());
        assert!(futures_util::poll!(&mut summary).is_pending());
        state.db.reopen(std::path::Path::new(":memory:")).unwrap();
        drop(project);
        // The row is missing too, but only because the project is another one.
        for error in [
            suggestions.await.err(),
            issues.await.err(),
            summary.await.err(),
        ] {
            let (status, message) = error.unwrap();
            assert_eq!(status, StatusCode::CONFLICT, "{message}");
            assert_eq!(message, "project changed while reading; retry");
        }
    }

    #[tokio::test]
    async fn memory_suggestions_respect_project_operation_and_translation_guards() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let guard = crate::try_project_operation(&state).unwrap();
        let response = client()
            .get(format!(
                "{url}/api/memory/suggestions?entry_id=row&lang_pair=en-es"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 409);
        assert_eq!(response.text().await.unwrap(), crate::PROJECT_BUSY_MESSAGE);
        drop(guard);
        park_job(&state, "translation", crate::JobKind::Translate, None);
        let response = client()
            .get(format!(
                "{url}/api/memory/suggestions?entry_id=row&lang_pair=en-es"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.text().await.unwrap(),
            crate::TRANSLATION_IN_FLIGHT_MESSAGE
        );
    }

    async fn glossary_project_pair() -> (tempfile::TempDir, Arc<AppState>, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.locust.db");
        let b = dir.path().join("b.locust.db");
        let state = crate::create_test_state_with_db(&a);
        state.glossary.add("HP", "A health", "en-es", None).unwrap();
        Database::open(&b)
            .unwrap()
            .save_glossary_entry(&GlossaryEntry {
                term: "HP".into(),
                translation: "B health".into(),
                lang_pair: "en-es".into(),
                context: Some("B only".into()),
                case_sensitive: true,
            })
            .unwrap();
        *state.current_project.write().await = Some(crate::ProjectInfo {
            database_path: Some(a),
            ..Default::default()
        });
        (dir, state, b)
    }

    fn glossary_snapshot(path: &std::path::Path) -> serde_json::Value {
        serde_json::to_value(Database::open(path).unwrap().get_glossary("en-es").unwrap()).unwrap()
    }

    async fn glossary_mutation(
        url: &str,
        delete: bool,
        expected: Option<&std::path::Path>,
    ) -> reqwest::Response {
        let request = if delete {
            let mut request = client()
                .delete(format!("{url}/api/glossary/HP"))
                .query(&[("lang_pair", "en-es")]);
            if let Some(path) = expected {
                request = request.query(&[("expected_database", path.to_str().unwrap())]);
            }
            request
        } else {
            let mut body = serde_json::json!({
                "term": "HP", "translation": "Changed", "lang_pair": "en-es", "context": null
            });
            if let Some(path) = expected {
                body["expected_database"] = serde_json::json!(path);
            }
            client().post(format!("{url}/api/glossary")).json(&body)
        };
        request.send().await.unwrap()
    }

    #[tokio::test]
    async fn glossary_entry_baseline_rejects_stale_or_deleted_and_accepts_matching() {
        let (url, server, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let expected = GlossaryEntry {
            term: "HP".into(),
            translation: "PV".into(),
            lang_pair: "en-es".into(),
            context: None,
            case_sensitive: false,
        };
        let draft = GlossaryEntry {
            translation: "Vida".into(),
            context: Some("Draft".into()),
            case_sensitive: true,
            ..expected.clone()
        };
        let mut body = serde_json::to_value(&draft).unwrap();
        body["expected_entry"] = serde_json::json!(&expected);
        body["expected_database"] = serde_json::json!(state.db.path());
        for field in ["translation", "context", "case", "deleted"] {
            let mut current = expected.clone();
            match field {
                "translation" => current.translation = "Salud".into(),
                "context" => current.context = Some(String::new()),
                "case" => current.case_sensitive = true,
                "deleted" => {}
                _ => unreachable!(),
            }
            state.glossary.add_entry(&current).unwrap();
            if field == "deleted" {
                state.glossary.delete("HP", "en-es").unwrap();
            }
            let before = serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap();
            let response = client()
                .post(format!("{url}/api/glossary"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT, "{field}");
            assert_eq!(response.text().await.unwrap(), "glossary entry changed or was deleted since editing began; cancel and reopen the entry to review the latest version");
            assert_eq!(
                serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap(),
                before,
                "{field}"
            );
        }
        state.glossary.add_entry(&expected).unwrap();
        // An identical save also counts as matching, not a conflict.
        for entry in [&expected, &draft] {
            let mut body = serde_json::to_value(entry).unwrap();
            body["expected_entry"] = serde_json::json!(&expected);
            let response = client()
                .post(format!("{url}/api/glossary"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap(),
                serde_json::json!([entry])
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn glossary_stale_add_and_delete_change_neither_project() {
        let (_dir, state, b) = glossary_project_pair().await;
        let a = state.db.path();
        let before_a = glossary_snapshot(&a);
        let before_b = glossary_snapshot(&b);
        {
            let _opening = try_project_operation(&state).unwrap();
            state.db.reopen(&b).unwrap();
            state
                .current_project
                .write()
                .await
                .as_mut()
                .unwrap()
                .database_path = Some(b.clone());
        }
        let (url, server) =
            crate::test_server::start_test_server(crate::create_router(state)).await;
        for delete in [false, true] {
            let response = glossary_mutation(&url, delete, Some(&a)).await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.text().await.unwrap(),
                "project changed before glossary mutation; retry"
            );
            assert_eq!(glossary_snapshot(&a), before_a);
            assert_eq!(glossary_snapshot(&b), before_b);
        }
        server.shutdown().await;
    }

    #[tokio::test]
    async fn glossary_reserved_add_and_delete_including_legacy_change_nothing() {
        let (_dir, state, b) = glossary_project_pair().await;
        let a = state.db.path();
        let before_a = glossary_snapshot(&a);
        let before_b = glossary_snapshot(&b);
        let (url, server) =
            crate::test_server::start_test_server(crate::create_router(state.clone())).await;
        // Cover both the live A connection and the connection/publication gap of an open.
        let opening = try_project_operation(&state).unwrap();
        for swapped in [false, true] {
            if swapped {
                state.db.reopen(&b).unwrap();
            }
            for expected in [Some(a.as_path()), None] {
                for delete in [false, true] {
                    let response = glossary_mutation(&url, delete, expected).await;
                    assert_eq!(response.status(), StatusCode::CONFLICT);
                    assert_eq!(response.text().await.unwrap(), crate::PROJECT_BUSY_MESSAGE);
                    assert_eq!(glossary_snapshot(&a), before_a);
                    assert_eq!(glossary_snapshot(&b), before_b);
                }
            }
        }
        drop(opening);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn glossary_matching_and_legacy_add_and_delete_succeed() {
        let (_dir, state, b) = glossary_project_pair().await;
        let a = state.db.path();
        let before_b = glossary_snapshot(&b);
        let (url, server) =
            crate::test_server::start_test_server(crate::create_router(state.clone())).await;
        for expected in [Some(a.as_path()), None] {
            assert_eq!(
                glossary_mutation(&url, false, expected).await.status(),
                StatusCode::CREATED
            );
            assert_eq!(
                state.glossary.get_all("en-es").unwrap()[0].translation,
                "Changed"
            );
            assert!(try_project_operation(&state).is_ok());
            assert_eq!(
                glossary_mutation(&url, true, expected).await.status(),
                StatusCode::NO_CONTENT
            );
            assert!(state.glossary.get_all("en-es").unwrap().is_empty());
            assert_eq!(glossary_snapshot(&b), before_b);
            assert!(try_project_operation(&state).is_ok());
        }
        server.shutdown().await;
    }

    #[tokio::test]
    async fn glossary_identity_checks_the_live_database_before_mutation() {
        let (_dir, state, b) = glossary_project_pair().await;
        let a = state.db.path();
        let before_a = glossary_snapshot(&a);
        let before_b = glossary_snapshot(&b);
        state.db.reopen(&b).unwrap();
        let (url, server) =
            crate::test_server::start_test_server(crate::create_router(state)).await;
        for expected in [a.as_path(), b.as_path()] {
            for delete in [false, true] {
                let response = glossary_mutation(&url, delete, Some(expected)).await;
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert_eq!(
                    response.text().await.unwrap(),
                    "project changed before glossary mutation; retry"
                );
                assert_eq!(glossary_snapshot(&a), before_a);
                assert_eq!(glossary_snapshot(&b), before_b);
            }
        }
        server.shutdown().await;
    }

    #[tokio::test]
    async fn glossary_requires_an_open_project() {
        let (url, _h, state) = setup_with_state().await;
        state
            .db
            .save_entries(&[translated("leftover", "Hello", "story.html", "Hola")])
            .unwrap();
        state.glossary.add("HP", "PV", "en-es", None).unwrap();
        let before = serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap();
        let row_before = serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap();

        let get = client()
            .get(format!("{url}/api/glossary?lang_pair=en-es"))
            .send()
            .await
            .unwrap();
        assert_eq!(get.status(), 400);
        assert_eq!(get.text().await.unwrap(), "no project open");

        let add = client()
            .post(format!("{url}/api/glossary"))
            .json(&serde_json::json!({
                "term": "MP", "translation": "PM", "lang_pair": "en-es",
                "context": null, "case_sensitive": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(add.status(), 400);
        assert_eq!(add.text().await.unwrap(), "no project open");

        let delete = client()
            .delete(format!("{url}/api/glossary/HP?lang_pair=en-es"))
            .send()
            .await
            .unwrap();
        assert_eq!(delete.status(), 400);
        assert_eq!(delete.text().await.unwrap(), "no project open");
        assert_eq!(
            serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap(),
            before
        );
        assert_eq!(
            serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap(),
            row_before
        );
    }

    #[tokio::test]
    async fn test_glossary_add_and_get() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let resp = client()
            .post(format!("{}/api/glossary", url))
            .json(&serde_json::json!({
                "term": "HP",
                "translation": "PV",
                "lang_pair": "en-es",
                "context": null,
                "case_sensitive": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let resp = client()
            .get(format!("{}/api/glossary?lang_pair=en-es", url))
            .send()
            .await
            .unwrap();
        let body: Vec<serde_json::Value> = resp.json().await.unwrap();
        assert_eq!(body.len(), 1);
        assert_eq!(body[0]["term"], "HP");
        assert_eq!(body[0]["case_sensitive"], false);
        assert_eq!(
            state.glossary.lookup_exact("hp", "en", "es").as_deref(),
            Some("PV")
        );
    }

    /// Such an entry would make rows fail, or never apply.
    #[tokio::test]
    async fn an_entry_that_can_never_apply_is_refused() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        for (term, translation, lang_pair, reason) in [
            ("Guild", " ", "en-es", "empty translation"),
            ("Guild", r"\C[2]Gremio\C[0]", "en-es", "starts a game code"),
            ("", "Gremio", "en-es", "empty term"),
            (
                "Guild",
                "Gremio",
                "es",
                "must name the source and the target",
            ),
            (
                "Guild",
                "Gremio",
                "-es",
                "must name the source and the target",
            ),
        ] {
            let response = client()
                .post(format!("{url}/api/glossary"))
                .json(&serde_json::json!({
                    "term": term, "translation": translation, "lang_pair": lang_pair
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{reason}");
            let body = response.text().await.unwrap();
            assert!(body.contains(reason), "{body}");
            assert!(state.glossary.get_all(lang_pair).unwrap().is_empty());
        }
        // A term with a code is a whole row of the game.
        let response = client()
            .post(format!("{url}/api/glossary"))
            .json(&serde_json::json!({
                "term": r"Hello \C[2]", "translation": r"Hola \C[2]", "lang_pair": "en-es"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn glossary_post_preserves_case_sensitive() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let resp = client()
            .post(format!("{url}/api/glossary"))
            .json(&serde_json::json!({
                "term": "US",
                "translation": "EEUU",
                "lang_pair": "en-es",
                "context": "  Organization title\nUSA  ",
                "case_sensitive": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let resp = client()
            .get(format!("{url}/api/glossary?lang_pair=en-es"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Vec<serde_json::Value> = resp.json().await.unwrap();
        assert_eq!(body.len(), 1);
        assert_eq!(body[0]["term"], "US");
        assert_eq!(body[0]["case_sensitive"], true);
        assert_eq!(body[0]["context"], "  Organization title\nUSA  ");
        assert!(state.glossary.lookup_exact("us", "en", "es").is_none());
        assert_eq!(
            state.glossary.lookup_exact("US", "en", "es").as_deref(),
            Some("EEUU")
        );
    }

    #[tokio::test]
    async fn glossary_post_defaults_to_case_insensitive() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let resp = client()
            .post(format!("{url}/api/glossary"))
            .json(&serde_json::json!({
                "term": "US",
                "translation": "EEUU",
                "lang_pair": "en-es",
                "context": null
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);

        let resp = client()
            .get(format!("{url}/api/glossary?lang_pair=en-es"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Vec<serde_json::Value> = resp.json().await.unwrap();
        assert_eq!(body.len(), 1);
        assert_eq!(body[0]["case_sensitive"], false);
        assert_eq!(
            state.glossary.lookup_exact("us", "en", "es").as_deref(),
            Some("EEUU")
        );
    }

    #[tokio::test]
    async fn test_glossary_delete() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        client()
            .post(format!("{}/api/glossary", url))
            .json(&serde_json::json!({
                "term": "MP",
                "translation": "PM",
                "lang_pair": "en-es",
                "context": null,
                "case_sensitive": false
            }))
            .send()
            .await
            .unwrap();

        let resp = client()
            .delete(format!("{}/api/glossary/MP?lang_pair=en-es", url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
    }
}
