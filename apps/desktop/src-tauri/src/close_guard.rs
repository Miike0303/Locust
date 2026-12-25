//! Closing the window ends the process, and with it the work that still runs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use locust_server::{active_jobs, cancel_translation_job, ActiveJobs, AppState};
use tauri::{Manager, Runtime, Window, WindowEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::commands::AppStateWrapper;

/// How long the process may go on after the user chose to close it. A cancelled
/// translation saves its last answers, and an injection or a patch that is
/// nearly done is not cut short.
const STOP_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
struct Question {
    title: &'static str,
    text: &'static str,
    close: &'static str,
    keep: &'static str,
}

const ENGLISH: Question = Question {
    title: "Close Locust?",
    text: "Locust is still working, for example translating, injecting or opening a game. If you close it now, that work stops. Translations that are already saved stay. An injection or a patch may be left unfinished; the next time, Locust tells you so and explains how to continue.",
    close: "Close anyway",
    keep: "Keep working",
};

const SPANISH: Question = Question {
    title: "¿Cerrar Locust?",
    text: "Locust todavía está trabajando; por ejemplo, traduce, inyecta o abre un juego. Si lo cierra ahora, ese trabajo se detiene. Las traducciones ya guardadas se conservan. Una inyección o un parche puede quedar a medias; la próxima vez, Locust lo indica y explica cómo seguir.",
    close: "Cerrar de todos modos",
    keep: "Seguir trabajando",
};

/// The question is native, because the page may have crashed when it is needed.
#[derive(Default)]
pub struct CloseGuard {
    spanish: AtomicBool,
    asking: AtomicBool,
}

impl CloseGuard {
    fn set_language(&self, language: &str) {
        self.spanish.store(language == "es", Ordering::SeqCst);
    }

    fn question(&self) -> &'static Question {
        if self.spanish.load(Ordering::SeqCst) {
            &SPANISH
        } else {
            &ENGLISH
        }
    }
}

/// The page tells its language, which only it stores.
#[tauri::command]
pub fn set_shell_language(language: String, guard: tauri::State<CloseGuard>) {
    guard.set_language(&language);
}

fn is_busy(jobs: &ActiveJobs) -> bool {
    jobs.translation.is_some() || !jobs.patches.is_empty() || jobs.project
}

/// Whether everything has ended before `limit` is over. Translations are
/// cancelled all along: the queue of the page may start the next one.
async fn wait_for_work(state: &AppState, limit: Duration) -> bool {
    tokio::time::timeout(limit, async {
        loop {
            let jobs = active_jobs(state);
            if !is_busy(&jobs) {
                break;
            }
            if let Some(job) = jobs.translation {
                // It may have ended meanwhile.
                let _ = cancel_translation_job(state, &job);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok()
}

/// Cancel a translation at once, and other work only when it does not end in time.
/// A cancelled patch stays interrupted until the user undoes it. A cancelled
/// injection removes its copies, which can take long; one that already changes the
/// game cannot be cancelled.
async fn stop_running_work(state: &AppState, limit: Duration) {
    if wait_for_work(state, limit).await {
        return;
    }
    for job in active_jobs(state).patches {
        let _ = cancel_translation_job(state, &job);
    }
    let cancelled = state.file_progress.cancel();
    wait_for_work(state, if cancelled { limit * 3 } else { limit / 5 }).await;
}

pub fn on_window_event<R: Runtime>(window: &Window<R>, event: &WindowEvent) {
    let WindowEvent::CloseRequested { api, .. } = event else {
        return;
    };
    let state = window.state::<AppStateWrapper>().0.clone();
    if !is_busy(&active_jobs(&state)) {
        return;
    }
    api.prevent_close();
    let guard = window.state::<CloseGuard>();
    if guard.asking.swap(true, Ordering::SeqCst) {
        return;
    }
    let question = guard.question();
    let owner = window.clone();
    window
        .dialog()
        .message(question.text)
        .title(question.title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            question.close.into(),
            question.keep.into(),
        ))
        .parent(window)
        .show(move |close| {
            if !close {
                owner
                    .state::<CloseGuard>()
                    .asking
                    .store(false, Ordering::SeqCst);
                return;
            }
            let _ = owner.hide();
            tauri::async_runtime::spawn(async move {
                stop_running_work(&state, STOP_LIMIT).await;
                if let Err(error) = owner.destroy() {
                    tracing::error!("Cannot close the window: {error}");
                    owner.app_handle().exit(0);
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use locust_server::{create_test_state, try_project_operation};

    fn jobs(translation: bool, patch: bool, project: bool) -> ActiveJobs {
        ActiveJobs {
            translation: translation.then(|| "translation".to_string()),
            patches: patch.then(|| "patch".to_string()).into_iter().collect(),
            project,
        }
    }

    #[test]
    fn close_guard_asks_only_while_something_runs() {
        assert!(!is_busy(&jobs(false, false, false)));
        assert!(is_busy(&jobs(true, false, false)));
        assert!(is_busy(&jobs(false, true, false)));
        assert!(is_busy(&jobs(false, false, true)));
    }

    #[test]
    fn close_guard_speaks_the_language_of_the_interface() {
        let guard = CloseGuard::default();
        assert_eq!(guard.question(), &ENGLISH);
        guard.set_language("es");
        assert_eq!(guard.question(), &SPANISH);
        guard.set_language("en");
        assert_eq!(guard.question(), &ENGLISH);
    }

    #[tokio::test]
    async fn close_guard_waits_for_the_running_work_but_not_for_ever() {
        let state = create_test_state();
        let guard = try_project_operation(&state).unwrap();
        // Nothing can cancel this one: the wait ends without it.
        stop_running_work(&state, Duration::from_millis(150)).await;
        assert!(is_busy(&active_jobs(&state)));

        let work = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            drop(guard);
        });
        let started = std::time::Instant::now();
        stop_running_work(&state, Duration::from_secs(60)).await;
        assert!(!is_busy(&active_jobs(&state)));
        assert!(started.elapsed() < Duration::from_secs(30));
        work.await.unwrap();
    }

    #[tokio::test]
    async fn close_guard_cancels_an_injection_that_has_not_changed_the_game() {
        use locust_core::backup::progress::{step, track_cancellable, Step};
        let state = create_test_state();
        let guard = try_project_operation(&state).unwrap();
        let progress = state.file_progress.clone();
        let injection = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            track_cancellable(&progress, || {
                step(Step::Backup, 1);
                let started = std::time::Instant::now();
                while progress.now().is_some_and(|now| !now.cancelling) {
                    assert!(started.elapsed() < Duration::from_secs(30), "not cancelled");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            })
        });
        stop_running_work(&state, Duration::from_secs(1)).await;
        assert!(!is_busy(&active_jobs(&state)));
        let result = injection.await.unwrap();
        assert!(matches!(
            result,
            Err(locust_core::error::LocustError::InjectionCancelled)
        ));
    }

    #[tokio::test]
    async fn close_guard_cancels_a_translation() {
        let state = create_test_state();
        let game = tempfile::tempdir().unwrap();
        state
            .db
            .save_entries(&[locust_core::models::StringEntry::new(
                "line",
                "Hello",
                "a.rpy".into(),
            )])
            .unwrap();
        *state.current_project.write().await = Some(locust_server::ProjectInfo {
            path: game.path().to_path_buf(),
            ..Default::default()
        });
        let options: locust_core::translation::TranslationOptionsRequest =
            serde_json::from_value(serde_json::json!({
                "source_lang": "en",
                "target_lang": "es",
                "use_glossary": false,
                "use_memory": false,
                "skip_approved": true,
            }))
            .unwrap();
        let job = locust_server::spawn_translation_job(&state, "mock".into(), None, options)
            .await
            .unwrap();
        stop_running_work(&state, Duration::from_secs(60)).await;
        assert!(!is_busy(&active_jobs(&state)), "{job} is still running");
        // It was cancelled before its first request, not waited for.
        assert_eq!(state.db.get_stats().unwrap().pending, 1);
    }
}
