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

/// Largest reserve, so a nearly full large volume still accepts a small patch.
pub const MAX_RESERVE_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Reserve for a volume of `volume_total` bytes: the larger of 1 GiB and 5%,
/// but never more than 8 GiB.
pub fn reserve_for(volume_total: u64) -> u64 {
    MIN_RESERVE_BYTES
        .max(volume_total / RESERVE_DIVISOR)
        .min(MAX_RESERVE_BYTES)
}

/// Checks the free space again while a download of unknown length grows.
///
/// A chunked response carries no `Content-Length`, so the up-front check can
/// only prove the reserve exists. Call [`GrowthGuard::check`] with each chunk
/// size: every [`GrowthGuard::STEP`] bytes it re-reads the free space and
/// stops the download when the bytes written would leave less than the reserve.
pub struct GrowthGuard {
    dir: std::path::PathBuf,
    since_check: u64,
}

impl GrowthGuard {
    /// Bytes written between two free-space queries.
    pub const STEP: u64 = 16 * 1024 * 1024;

    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            since_check: 0,
        }
    }

    pub fn check(&mut self, chunk_len: u64) -> Result<()> {
        self.since_check = self.since_check.saturating_add(chunk_len);
        if self.since_check < Self::STEP {
            return Ok(());
        }
        // The file already holds the bytes written before the last check, so
        // the volume's current free space only has to cover what came since.
        let pending = std::mem::take(&mut self.since_check);
        ensure_free_space(&self.dir, pending, "the growing download")
    }
}

/// Pure decision, so the rule is testable without a full disk.
pub fn check_space(what: &str, needed: u64, free: u64, volume_total: u64) -> Result<()> {
    with_reserve(what, needed, reserve_for(volume_total), free)
}

fn with_reserve(what: &str, needed: u64, reserve: u64, free: u64) -> Result<()> {
    if free < needed.saturating_add(reserve) {
        return Err(LocustError::PatchError(format!(
            "not enough free disk space for {what}: {needed} bytes needed plus a {reserve} byte \
             reserve, but only {free} bytes are free on the target volume"
        )));
    }
    Ok(())
}

/// Like [`ensure_free_space`], for copies of the user's own files. Their size is
/// known, so the reserve is only as much again, up to 1 GiB: a small game does not
/// need gigabytes of free space.
pub fn ensure_room(path: &Path, needed: u64, what: &str) -> Result<()> {
    match volume_space(path) {
        Some((free, _)) => with_reserve(what, needed, needed.min(MIN_RESERVE_BYTES), free),
        None => Ok(()),
    }
}

/// `(free, total)` bytes of the volume holding `path`, or `None` when the
/// platform cannot report it or the volume reports no size (the check is
/// then skipped, never guessed).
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

#[cfg(unix)]
// The `statvfs` fields are 64-bit on 64-bit Linux and narrower on macOS and on
// 32-bit targets, so the casts below are needed there and redundant here.
#[allow(clippy::unnecessary_cast)]
fn platform_volume_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;

    // Use the nearest existing ancestor: the target may not exist yet.
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            return None;
        }
    }
    let c_path = std::ffi::CString::new(probe.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` is plain old data, so a zeroed value is valid.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a NUL-terminated string that outlives the call and
    // `stats` is a valid out-pointer.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) } != 0 {
        return None;
    }
    let block = if stats.f_frsize > 0 {
        stats.f_frsize
    } else {
        stats.f_bsize
    } as u64;
    // f_bavail is what an unprivileged process may use, like Windows' "available to caller".
    space_from_blocks(block, stats.f_bavail as u64, stats.f_blocks as u64)
}

#[cfg(not(any(windows, unix)))]
fn platform_volume_space(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// Turns the block counts a filesystem reports into `(free, total)` bytes.
///
/// A volume that reports no size at all (some FUSE, network and overlay
/// mounts do) has unknown free space, not zero: `None` skips the check
/// instead of refusing every patch on that volume.
#[cfg(any(unix, test))]
fn space_from_blocks(block_size: u64, available: u64, total: u64) -> Option<(u64, u64)> {
    let total_bytes = total.saturating_mul(block_size);
    if total_bytes == 0 {
        return None;
    }
    Some((available.saturating_mul(block_size), total_bytes))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn reserve_is_the_larger_of_one_gib_and_five_percent() {
        assert_eq!(reserve_for(10 * GIB), GIB);
        assert_eq!(reserve_for(20 * GIB), GIB);
        assert_eq!(reserve_for(100 * GIB), 5 * GIB);
        // The reserve never exceeds 8 GiB, so a 2 TB drive does not refuse
        // every patch once it has less than 100 GB free.
        assert_eq!(reserve_for(1000 * GIB), 8 * GIB);
        assert_eq!(reserve_for(2000 * GIB), 8 * GIB);
    }

    #[test]
    fn a_small_patch_fits_on_a_large_nearly_full_volume() {
        // 2 TB volume with 10 GiB free: 4 KiB plus the 8 GiB cap still fits.
        assert!(check_space("x", 4096, 10 * GIB, 2000 * GIB).is_ok());
        assert!(check_space("x", 4096, 8 * GIB + 4095, 2000 * GIB).is_err());
    }

    #[test]
    fn growth_guard_stops_an_unknown_length_download_that_would_eat_the_reserve() {
        let dir = tempfile::tempdir().unwrap();
        // 1 GiB reserve, 1 MiB spare: the first 16 MiB step does not fit.
        let _forced = ForcedSpace::set(GIB + 1024 * 1024, 10 * GIB);
        let mut guard = GrowthGuard::new(dir.path());
        for _ in 0..3 {
            assert!(guard.check(4 * 1024 * 1024).is_ok());
        }
        let error = guard.check(4 * 1024 * 1024).unwrap_err().to_string();
        assert!(error.contains("not enough free disk space"), "{error}");
        // With room the same writes pass.
        let _roomy = ForcedSpace::set(100 * GIB, 200 * GIB);
        let mut guard = GrowthGuard::new(dir.path());
        for _ in 0..16 {
            assert!(guard.check(4 * 1024 * 1024).is_ok());
        }
    }

    #[test]
    fn a_volume_that_reports_no_size_has_unknown_free_space() {
        // Some FUSE, network and overlay mounts report zero blocks. That is
        // "unknown", not "full": the check must be skipped, not fail.
        assert_eq!(space_from_blocks(4096, 0, 0), None);
        assert_eq!(space_from_blocks(0, 10, 10), None);
        // A volume that is really full still reports zero free bytes.
        assert_eq!(space_from_blocks(4096, 0, 10), Some((0, 40_960)));
        assert_eq!(space_from_blocks(4096, 5, 10), Some((20_480, 40_960)));
        // Huge counts saturate; they never wrap around to a small number.
        assert_eq!(
            space_from_blocks(u64::MAX, 2, 2),
            Some((u64::MAX, u64::MAX))
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_platform_reports_free_space_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let (free, total) = volume_space(dir.path()).expect("volume space");
        assert!(total > 0 && free <= total);
        assert!(volume_space(&dir.path().join("missing").join("deeper")).is_some());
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

    #[test]
    fn space_for_a_copy_keeps_as_much_again_up_to_one_gib() {
        let room = |needed: u64, free: u64| {
            let _forced = ForcedSpace::set(free, 100 * GIB);
            ensure_room(Path::new("."), needed, "x")
        };
        // Half a gigabyte is enough for a small game.
        assert!(room(GIB / 4, GIB / 2).is_ok());
        assert!(room(GIB / 4, GIB / 2 - 1).is_err());
        assert!(room(60 * GIB, 61 * GIB).is_ok());
        let error = room(60 * GIB, 61 * GIB - 1).unwrap_err();
        assert!(error.to_string().contains("not enough free disk space"));
        assert!(room(0, 0).is_ok());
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
