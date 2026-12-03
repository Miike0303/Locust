//! Free-space guard for patch staging and downloads.
//!
//! A hostile or oversized patch must fail before it fills the volume, not
//! after. The check keeps a reserve so the machine stays usable.

use crate::error::{LocustError, Result};
use std::path::Path;

/// Smallest free-space reserve kept after staging or downloading (1 GiB).
pub const MIN_RESERVE_BYTES: u64 = 1024 * 1024 * 1024;

/// Reserve as a share of the volume: 5%, expressed as `total / 20`.
pub const RESERVE_DIVISOR: u64 = 20;

/// Reserve for a volume of `volume_total` bytes: the larger of 1 GiB and 5%.
pub fn reserve_for(volume_total: u64) -> u64 {
    MIN_RESERVE_BYTES.max(volume_total / RESERVE_DIVISOR)
}

/// Pure decision, so the rule is testable without a full disk.
pub fn check_space(
    what: &str,
    needed: u64,
    free: u64,
    volume_total: u64,
) -> Result<()> {
    let reserve = reserve_for(volume_total);
    let required = needed.saturating_add(reserve);
    if free < required {
        return Err(LocustError::PatchError(format!(
            "not enough free disk space for {what}: {needed} bytes needed plus a {reserve} byte \
             reserve, but only {free} bytes are free on the target volume"
        )));
    }
    Ok(())
}

/// `(free, total)` bytes of the volume holding `path`, or `None` when the
/// platform cannot report it (the check is then skipped, never guessed).
pub fn volume_space(path: &Path) -> Option<(u64, u64)> {
    if let Some(forced) = FORCED.with(|cell| cell.get()) {
        return Some(forced);
    }
    platform_volume_space(path)
}

/// Fail when the volume of `path` cannot hold `needed` bytes plus the reserve.
pub fn ensure_free_space(path: &Path, needed: u64, what: &str) -> Result<()> {
    match volume_space(path) {
        Some((free, total)) => check_space(what, needed, free, total),
        None => Ok(()),
    }
}

thread_local! {
    static FORCED: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) };
}

/// Pretend the volume has `(free, total)` bytes on the current thread until
/// the guard drops. Only for tests of this crate and of crates that embed it.
#[doc(hidden)]
pub struct ForcedSpace;

impl ForcedSpace {
    pub fn set(free: u64, total: u64) -> Self {
        FORCED.with(|cell| cell.set(Some((free, total))));
        ForcedSpace
    }
}

impl Drop for ForcedSpace {
    fn drop(&mut self) {
        FORCED.with(|cell| cell.set(None));
    }
}

#[cfg(windows)]
fn platform_volume_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            available_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }

    // Use the nearest existing ancestor: the target may not exist yet.
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            return None;
        }
    }
    let probe = probe.canonicalize().ok()?;
    let mut wide: Vec<u16> = probe.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return None;
    }
    wide.push(0);
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is a NUL-terminated UTF-16 path without interior NULs and
    // the three out-pointers reference live u64 locals for the whole call.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    (ok != 0).then_some((available, total))
}

#[cfg(not(windows))]
fn platform_volume_space(_path: &Path) -> Option<(u64, u64)> {
    // No portable std API and no libc dependency in this crate yet.
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn reserve_is_the_larger_of_one_gib_and_five_percent() {
        assert_eq!(reserve_for(10 * GIB), GIB);
        assert_eq!(reserve_for(20 * GIB), GIB);
        assert_eq!(reserve_for(1000 * GIB), 50 * GIB);
    }

    #[test]
    fn space_check_needs_the_declared_size_plus_the_reserve() {
        // 100 GiB volume: reserve 5 GiB.
        assert!(check_space("x", 10 * GIB, 15 * GIB, 100 * GIB).is_ok());
        let error = check_space("x", 10 * GIB, 15 * GIB - 1, 100 * GIB).unwrap_err();
        assert!(error.to_string().contains("not enough free disk space"));
        // Small volume: the 1 GiB floor applies.
        assert!(check_space("x", GIB, 2 * GIB, 10 * GIB).is_ok());
        assert!(check_space("x", GIB, 2 * GIB - 1, 10 * GIB).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn the_platform_reports_free_space_for_an_existing_and_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let (free, total) = volume_space(dir.path()).expect("volume space");
        assert!(total > 0 && free <= total);
        assert!(volume_space(&dir.path().join("missing").join("deeper")).is_some());
    }
}
