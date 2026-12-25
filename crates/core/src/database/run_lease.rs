//! One translation run per project at a time, in every Locust process, and a
//! note in the project while it lasts: a run records its cost when it ends, so
//! without the note one that was cut would look as if it had cost nothing.
use std::sync::Arc;

use rusqlite::{params, OptionalExtension};
use serde_json::json;

use super::{lock_connection, write_transaction, Database};
use crate::error::{LocustError, Result};
use crate::patch::GameLock;

pub const TRANSLATED_ELSEWHERE_MESSAGE: &str = "Another Locust program is already translating this project. Wait for it to finish, or stop it there.";

/// Metadata key of the run in progress. It belongs to one database file.
pub(super) const OPEN_RUN: &str = "open_translation_run";

enum ProjectLock {
    Held(#[allow(dead_code)] Option<GameLock>),
    Busy,
}

/// Held while a run translates the project.
pub struct RunLease {
    db: Arc<Database>,
    _lock: ProjectLock,
}

impl RunLease {
    /// The run ended and recorded its own cost. A lease that is only dropped
    /// (the process is closing) leaves the note for the next opening.
    pub fn finish(self) {
        if let Err(error) = self.db.forget_open_run() {
            tracing::warn!("could not close the translation run: {error}");
        }
    }
}

impl Database {
    /// Reserve the project for one run. `paid`: a provider of the chain may
    /// charge for it.
    pub fn begin_run(
        self: &Arc<Self>,
        chain: &[String],
        source_lang: &str,
        target_lang: &str,
        paid: bool,
    ) -> Result<RunLease> {
        let lock = self.lock_project();
        if matches!(lock, ProjectLock::Busy) {
            return Err(LocustError::Other(anyhow::anyhow!(
                TRANSLATED_ELSEWHERE_MESSAGE
            )));
        }
        self.record_interrupted_run()?;
        if paid {
            self.set_project_metadata(
                OPEN_RUN,
                &json!({
                    "started_at": chrono::Utc::now().to_rfc3339(),
                    "providers": chain,
                    "source_lang": source_lang,
                    "target_lang": target_lang,
                }),
            )?;
        }
        Ok(RunLease {
            db: self.clone(),
            _lock: lock,
        })
    }

    /// Add a run that was cut to the history, unless it still runs elsewhere.
    pub fn settle_interrupted_run(&self) -> Result<()> {
        if self.get_project_metadata(OPEN_RUN)?.is_none() {
            return Ok(());
        }
        match self.lock_project() {
            ProjectLock::Busy => Ok(()),
            ProjectLock::Held(_lock) => self.record_interrupted_run(),
        }
    }

    /// The run ended, or it is of the project that this one was copied from.
    pub(crate) fn forget_open_run(&self) -> Result<()> {
        lock_connection(&self.conn).execute(
            "DELETE FROM project_metadata WHERE key = ?1",
            params![OPEN_RUN],
        )?;
        Ok(())
    }

    /// Without a lock file (no user data folder) the run goes on unprotected.
    fn lock_project(&self) -> ProjectLock {
        let path = self.path();
        if path.as_os_str() == ":memory:" {
            return ProjectLock::Held(None);
        }
        match GameLock::try_database(&path) {
            Ok(Some(lock)) => ProjectLock::Held(Some(lock)),
            Ok(None) => ProjectLock::Busy,
            Err(error) => {
                tracing::warn!("could not lock the project for its run: {error}");
                ProjectLock::Held(None)
            }
        }
    }

    fn record_interrupted_run(&self) -> Result<()> {
        let Some(run) = self.get_project_metadata(OPEN_RUN)? else {
            return Ok(());
        };
        let text = |key: &str| run[key].as_str().unwrap_or_default().to_owned();
        let (started_at, providers) = (text("started_at"), run["providers"].to_string());
        let conn = lock_connection(&self.conn);
        let tx = write_transaction(&conn)?;
        // The providers that ended before the cut have their own record.
        let cut: Option<(String, i64)> = tx
            .query_row(
                "SELECT chain.value, COUNT(strings.id) AS saved
                 FROM json_each(?2) AS chain
                 LEFT JOIN strings
                   ON strings.provider_used = chain.value AND strings.translated_at >= ?1
                 WHERE chain.value NOT IN
                   (SELECT provider FROM translation_runs WHERE started_at >= ?1)
                 GROUP BY chain.key ORDER BY saved DESC, chain.key LIMIT 1",
                params![started_at, providers],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((provider, saved)) = cut {
            tx.execute(
                "INSERT INTO translation_runs
                 (started_at, duration_secs, provider, source_lang, target_lang,
                  strings_translated, tokens_used, input_tokens, output_tokens, cost_usd, cost_is_complete)
                 VALUES (?1, 0, ?2, ?3, ?4, ?5, 0, 0, 0, 0, 0)",
                params![
                    started_at,
                    provider,
                    text("source_lang"),
                    text("target_lang"),
                    saved
                ],
            )?;
        }
        tx.execute(
            "DELETE FROM project_metadata WHERE key = ?1",
            params![OPEN_RUN],
        )?;
        tx.commit()?;
        Ok(())
    }
}
