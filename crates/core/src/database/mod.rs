use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rusqlite::{Connection, Transaction, TransactionBehavior};

mod connection;
mod files;
mod global_memory;
mod glossary;
mod history;
mod html_ids;
mod memory;
mod moved_rows;
mod neighbors;
mod provenance;
mod run_lease;
#[cfg(test)]
mod run_lease_tests;
mod runs;
mod schema;
mod strings;
mod types;
mod validation;

pub use files::{
    copy_path_chunked, fold_path_case, paths_identical, rel_under_root, sha256_file, sha256_hex,
    sha256_path,
};
pub use global_memory::GlobalMemoryDb;
pub use history::StringRevision;
pub use run_lease::{RunLease, TRANSLATED_ELSEWHERE_MESSAGE};
pub use types::{
    deserialize_expected_translation, EntryFilter, FileStats, GlossaryEntry, GlossaryMergeReport,
    GuardedMerge, ImportApplyReport, ImportChange, ImportPreview, InjectionRecording, MemoryEntry,
    MergeStats, PivotResult, ProjectStats, RecordedBackup, RecordedFile, StringFacets,
    TranslationBatchItem, TranslationBatchReport, TranslationRun, TranslationSaveOutcome,
    TRANSLATION_CONFLICT_MESSAGE,
};

#[cfg(test)]
pub(crate) use files::SHA256_PATH_CALLS;
pub(crate) use files::{is_absolute_anywhere, path_identity_key, rel_under_recorded_root};
pub(crate) use types::TranslationSaveGuard;

pub struct Database {
    conn: Arc<Mutex<Connection>>,
    path: Mutex<PathBuf>,
    /// Changes each time the live connection is replaced.
    generation: AtomicU64,
}

fn lock_connection(conn: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
    conn.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A transaction that will write. SQLite waits for another writer only when a
/// transaction starts: one that reads first and writes later fails at once with
/// "database is locked", so take the write lock before reading.
fn write_transaction(conn: &Connection) -> rusqlite::Result<Transaction<'_>> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
}

#[cfg(test)]
thread_local! {
    pub(crate) static ENTRY_ROWS_MATERIALIZED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static TRANSLATION_RUN_ROWS_MATERIALIZED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    pub(crate) static MEMORY_TRANSACTIONS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    pub(crate) static MEMORY_LOOKUP_QUERIES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static STRINGS_QUERIES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static IMPORT_READ_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static GUARDED_TRANSLATION_TRANSACTIONS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests;
