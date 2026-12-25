//! What a long file operation is doing. A backup, a copy or a check of a game with
//! many gigabytes takes minutes, and the interface asks for this meanwhile.

use std::cell::RefCell;
use std::fs::File;
use std::io::Read;
use std::sync::{Arc, Mutex};

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Backup,
    Copy,
    Write,
    Check,
    Restore,
}

/// `total` is an estimate of the bytes that the step reads or writes, or 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Activity {
    pub step: Step,
    pub done: u64,
    pub total: u64,
}

/// One owner shows it, and one operation at a time fills it.
#[derive(Debug, Default)]
pub struct Progress(Mutex<Option<Activity>>);

impl Progress {
    pub fn now(&self) -> Option<Activity> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, activity: Option<Activity>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = activity;
    }
}

const PART: u64 = 64 << 20;

thread_local! {
    static CURRENT: RefCell<Option<Arc<Progress>>> = const { RefCell::new(None) };
}

/// The operation that this thread works for.
pub(super) fn current() -> Option<Arc<Progress>> {
    CURRENT.with(|current| current.borrow().clone())
}

struct Previous(Option<Arc<Progress>>);

impl Drop for Previous {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.0.take());
    }
}

/// `work` on this thread reports to `progress`.
pub(super) fn within<T>(progress: Option<Arc<Progress>>, work: impl FnOnce() -> T) -> T {
    let _previous = Previous(CURRENT.with(|current| current.replace(progress)));
    work()
}

/// Show the steps of `work` in `progress` until it ends, also with an error.
pub fn track<T>(progress: &Arc<Progress>, work: impl FnOnce() -> T) -> T {
    struct Ended<'a>(&'a Progress);
    impl Drop for Ended<'_> {
        fn drop(&mut self) {
            self.0.set(None);
        }
    }
    let _ended = Ended(progress);
    within(Some(progress.clone()), work)
}

/// The next step begins.
pub fn step(step: Step, total: u64) {
    if let Some(progress) = current() {
        progress.set(Some(Activity {
            step,
            done: 0,
            total,
        }));
    }
}

/// `bytes` more were read or written.
pub(crate) fn add(bytes: u64) {
    if let Some(progress) = current() {
        let mut activity = progress.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(activity) = activity.as_mut() {
            activity.done = activity.done.saturating_add(bytes);
        }
    }
}

/// Copy the rest of `input`, and report each part: one file can be the whole game.
pub(crate) fn copy(input: &mut File, output: &mut File) -> std::io::Result<()> {
    loop {
        match std::io::copy(&mut input.by_ref().take(PART), output)? {
            0 => return Ok(()),
            part => add(part),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{bounded_file_work, BackupManager};

    fn activity(step: Step, done: u64, total: u64) -> Option<Activity> {
        Some(Activity { step, done, total })
    }

    #[test]
    fn the_steps_are_shown_until_the_work_ends() {
        let progress = Arc::new(Progress::default());
        step(Step::Copy, 9); // Nobody asked for it.
        assert_eq!(progress.now(), None);
        track(&progress, || {
            assert_eq!(progress.now(), None);
            step(Step::Copy, 30);
            // The workers of a large copy report too.
            bounded_file_work(&[1, 2, 3, 4], 4, |bytes| {
                add(*bytes);
                Ok(())
            })
            .unwrap();
            assert_eq!(progress.now(), activity(Step::Copy, 10, 30));
            step(Step::Write, 0);
            assert_eq!(progress.now(), activity(Step::Write, 0, 0));
        });
        assert_eq!(progress.now(), None);
        add(5);
        let panicked = std::panic::catch_unwind(|| {
            track(&progress, || {
                step(Step::Check, 1);
                "stopped".parse::<u8>().unwrap()
            })
        });
        assert!(panicked.is_err());
        assert_eq!(progress.now(), None);
        assert!(current().is_none());
    }

    #[test]
    fn a_large_file_is_reported_while_it_is_copied() {
        let temp = tempfile::tempdir().unwrap();
        let (from, to) = (temp.path().join("from"), temp.path().join("to"));
        File::create(&from).unwrap().set_len(PART + 5).unwrap();
        let progress = Arc::new(Progress::default());
        track(&progress, || {
            step(Step::Copy, PART + 5);
            let mut output = File::create(&to).unwrap();
            copy(&mut File::open(&from).unwrap(), &mut output).unwrap();
            assert_eq!(progress.now(), activity(Step::Copy, PART + 5, PART + 5));
        });
        assert_eq!(std::fs::metadata(&to).unwrap().len(), PART + 5);
    }

    #[test]
    fn a_backup_and_its_restore_report_their_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let game = temp.path().join("game");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("a.bin"), vec![1; 1000]).unwrap();
        let manager = BackupManager::new(temp.path().join("backups"));
        let progress = Arc::new(Progress::default());
        let backup = track(&progress, || {
            let backup = manager.create_backup(&game).unwrap();
            assert_eq!(progress.now(), activity(Step::Backup, 4000, 4000));
            // This one shares the file, and copies nothing.
            manager.create_backup(&game).unwrap();
            let shared = progress.now().unwrap();
            assert!(shared.done >= shared.total, "{shared:?}");
            backup
        });
        track(&progress, || {
            manager
                .with_pristine_tree(&backup.id, &game, |_| {
                    assert_eq!(progress.now(), activity(Step::Write, 0, 0));
                    Ok(())
                })
                .unwrap();
            manager.restore(&backup.id).unwrap();
            assert_eq!(progress.now(), activity(Step::Restore, 3000, 3000));
        });
        std::fs::write(game.join("a.bin"), vec![2; 1000]).unwrap();
        track(&progress, || {
            manager.restore(&backup.id).unwrap();
            let restored = progress.now().unwrap();
            assert_eq!((restored.step, restored.total), (Step::Restore, 3000));
            assert!(restored.done >= 2000, "{restored:?}");
        });
    }
}
