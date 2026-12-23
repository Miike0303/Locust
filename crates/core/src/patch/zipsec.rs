//! Zip entry path normalization and security checks.
//!
//! First extractor in the Locust codebase — packaging-side guards only prevent
//! writing bad paths into a zip; this module protects the game tree on extract.

use std::path::{Component, Path, PathBuf};

use crate::error::{LocustError, Result};

/// Windows reserved device names (case-insensitive), with or without extension.
const RESERVED: &[&str] = &[
    "CON",
    "CONIN$",
    "CONOUT$",
    "PRN",
    "AUX",
    "NUL",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    // Superscript digits: Windows treats these as COM/LPT ports too.
    "COM\u{b9}",
    "COM\u{b2}",
    "COM\u{b3}",
    "LPT\u{b9}",
    "LPT\u{b2}",
    "LPT\u{b3}",
];

/// Normalize a zip entry name before any security or extraction work.
///
/// - Fold `\` to `/` (Linux treats `\` as a literal name character; splitting
///   only on `/` would miss `foo\..\..` traversal).
/// - Strip trailing dots and spaces from every component (Windows resolves
///   `foo.` → `foo`).
///
/// Unicode NFC/NFD normalization is explicitly out of scope for v1.
pub fn normalize_entry_name(raw: &str) -> String {
    let folded = raw.replace('\\', "/");
    let parts: Vec<String> = folded
        .split('/')
        .map(|c| {
            // Windows resolves trailing dots/spaces on real names (`foo.` →
            // `foo`), but `.` and `..` are structural — never strip them to
            // empty (that would hide traversal from the security scanner).
            if c == "." || c == ".." {
                c.to_string()
            } else {
                c.trim_end_matches(['.', ' ']).to_string()
            }
        })
        .collect();
    parts.join("/")
}

/// Return true if `name` (a single path component, already normalized) is a
/// Windows reserved device name, with or without a trailing extension.
fn is_reserved_device(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    // Windows ignores trailing spaces and dots on the part before the
    // extension, so `CON .txt` resolves to the device `CON`.
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.']);
    RESERVED.iter().any(|r| base.eq_ignore_ascii_case(r))
}

/// Validate a normalized entry name and return a game-root-relative path.
///
/// Rejects: empty names, absolute/prefix components, `..`, drive letters /
/// NTFS ADS (`:`), reserved device names, and any resolution that would
/// escape `game_root`.
pub fn safe_entry_path(normalized: &str, original: &str) -> Result<PathBuf> {
    if normalized.is_empty() || normalized.starts_with('/') {
        return Err(LocustError::PatchUnsafeEntry(original.to_string()));
    }

    let mut components: Vec<String> = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() {
            // Leading/trailing slash remnants are fine; an empty middle
            // component is not a real path we accept.
            continue;
        }
        if part == ".." {
            return Err(LocustError::PatchUnsafeEntry(original.to_string()));
        }
        if part == "." {
            continue;
        }
        if part.contains(':') {
            // Drive letters (`C:foo`) and NTFS ADS (`file:stream`).
            return Err(LocustError::PatchUnsafeEntry(original.to_string()));
        }
        if is_reserved_device(part) {
            return Err(LocustError::PatchUnsafeEntry(original.to_string()));
        }
        // Absolute-looking component on Windows (`\foo` already folded).
        if Path::new(part).is_absolute() {
            return Err(LocustError::PatchUnsafeEntry(original.to_string()));
        }
        components.push(part.to_string());
    }

    if components.is_empty() {
        return Err(LocustError::PatchUnsafeEntry(original.to_string()));
    }
    if components[0].eq_ignore_ascii_case(".locust")
        || components[0].eq_ignore_ascii_case(".locust-injections")
    {
        return Err(LocustError::PatchUnsafeEntry(format!(
            "reserved recovery directory: {original}"
        )));
    }

    // First component must not itself be a root/prefix marker.
    if matches!(
        Path::new(&components[0]).components().next(),
        Some(Component::RootDir | Component::Prefix(_))
    ) {
        return Err(LocustError::PatchUnsafeEntry(original.to_string()));
    }

    Ok(components.iter().collect())
}

/// Why Windows cannot create this name, or could take it for the recovery folder
/// (`LOCUST~1` is a short name of `.locust`). [`safe_stored_rel`] does not ask:
/// an undo must accept what an older version recorded.
fn windows_refusal(normalized: &str) -> Option<&'static str> {
    let bad_part = |part: &str| {
        part.encode_utf16().count() > 255
            || part.contains(|c: char| c < ' ' || matches!(c, '?' | '*' | '"' | '<' | '>' | '|'))
    };
    let short_name_of_store = |first: &str| {
        let first = first.to_ascii_uppercase();
        first.split_once('~').is_some_and(|(stem, number)| {
            let hashed = stem.len() == 6 && stem.starts_with("LO") && stem.is_ascii();
            let hashed = hashed && stem[2..].bytes().all(|b| b.is_ascii_hexdigit());
            (stem == "LOCUST" || hashed)
                && !number.is_empty()
                && number.bytes().all(|b| b.is_ascii_digit())
        })
    };
    let mut parts = normalized
        .split('/')
        .filter(|part| !matches!(*part, "" | "."));
    if parts.clone().any(bad_part) {
        Some("Windows cannot create this name")
    } else if parts.next().is_some_and(short_name_of_store) {
        Some("reserved: short name of the recovery directory")
    } else {
        None
    }
}

/// Canonical game-relative ZIP key, used identically for metadata and content.
pub(crate) fn canonical_archive_name(raw: &str) -> Result<String> {
    let normalized = normalize_entry_name(raw);
    let path = safe_entry_path(&normalized, raw)?;
    if let Some(reason) = windows_refusal(&normalized).filter(|_| cfg!(windows)) {
        return Err(LocustError::PatchUnsafeEntry(format!(
            "{} ({reason})",
            raw.escape_debug()
        )));
    }
    Ok(path.to_string_lossy().replace('\\', "/"))
}

/// Case-insensitive path key for detecting duplicate zip entries that would
/// collide on NTFS/APFS. Always folds — patches are redistributed, so the
/// producer OS cannot decide safety for the consumer (design WARNING).
pub fn case_fold_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

/// Validate a stored relative path (receipt / backup manifest / journal)
/// before joining under the game root. Same rules as zip entries — a
/// tampered `.locust/` marker must not escape the game tree.
pub fn safe_stored_rel(rel: &str) -> Result<PathBuf> {
    let normalized = normalize_entry_name(rel);
    safe_entry_path(&normalized, rel)
}

/// Lexical zip checks are insufficient when a directory inside the game is a
/// symlink or Windows junction. Refuse existing linked components, including
/// dangling links, before reading/backing up/replacing a patch target.
pub fn ensure_no_links(root: &Path, rel: &Path) -> Result<()> {
    let mut path = root.to_path_buf();
    check_not_link(&path)?;
    for component in rel.components() {
        let Component::Normal(name) = component else {
            return Err(LocustError::PatchUnsafeEntry(rel.display().to_string()));
        };
        path.push(name);
        check_not_link(&path)?;
    }
    Ok(())
}

fn check_not_link(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let linked = metadata.file_type().is_symlink();
    #[cfg(windows)]
    let linked = {
        use std::os::windows::fs::MetadataExt;
        linked || metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    };
    if linked {
        return Err(LocustError::PatchUnsafeEntry(format!(
            "linked game path: {}",
            path.display()
        )));
    }
    Ok(())
}

pub fn ensure_safe_store(root: &Path) -> Result<()> {
    ensure_no_links(root, Path::new(".locust"))?;
    let store = root.join(".locust");
    if store.exists() {
        for entry in walkdir::WalkDir::new(&store).follow_links(false) {
            let entry = entry.map_err(|e| LocustError::PatchError(e.to_string()))?;
            check_not_link(entry.path())?;
        }
    }
    Ok(())
}

// ── Uncompressed size budgets (zip-bomb / DoS) ─────────────────────────────
//
// **History (W4, pre-streaming):** entries were fully buffered in RAM, so we
// capped each entry at 64 MiB and the whole zip at 512 MiB
// (`MAX_ZIP_ENTRY_BYTES` / old `MAX_ZIP_TOTAL_BYTES`). A real multi‑GB Unreal
// pak patch is a single entry far above those caps, so the memory model had
// to go.
//
// **Now (streaming):** entry bytes go to disk (apply) or are discarded after
// hashing (verify). Peak RAM is a small fixed chunk, not file size. Budgets:
//
// 1. **Declared total ceiling** — sum of local-header uncompressed sizes
//    must stay ≤ [`max_zip_total_bytes`] (default 32 GiB). Checked *before*
//    streaming each entry. Override with env `LOCUST_PATCH_MAX_UNCOMPRESSED`.
// 2. **Actual ≤ declared** — while streaming, if the inflater produces more
//    bytes than the header declared, abort immediately (classic zip bomb).
//
// There is **no** per-entry hard cap anymore; a single 8 GiB entry is valid
// when it fits under the total ceiling.
//
// The old 64 MiB constant is kept only as a documented historical value so
// greps of review notes still resolve.

/// Historical per-entry RAM cap (no longer enforced — see module docs above).
pub const MAX_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// Default total uncompressed expansion ceiling for one patch zip (32 GiB).
///
/// Not a memory limit: streaming stages to disk. This bounds disk fill and
/// CPU time for a malicious or accidental mega-archive.
pub const MAX_ZIP_TOTAL_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// Env var for [`max_zip_total_bytes`] (decimal byte count).
pub const MAX_UNCOMPRESSED_ENV: &str = "LOCUST_PATCH_MAX_UNCOMPRESSED";

/// Configured total uncompressed ceiling (env override or [`MAX_ZIP_TOTAL_BYTES`]).
pub fn max_zip_total_bytes() -> u64 {
    byte_limit_override(
        std::env::var(MAX_UNCOMPRESSED_ENV).ok().as_deref(),
        MAX_ZIP_TOTAL_BYTES,
    )
}

/// Default ceiling for a patch zip fetched over http(s) (32 GiB).
///
/// Bounds a hostile or misconfigured host: a chunked response carries no
/// `Content-Length`, so the only real defence is counting bytes as they land.
pub const MAX_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// Env var for [`max_download_bytes`] (decimal byte count).
pub const MAX_DOWNLOAD_ENV: &str = "LOCUST_PATCH_MAX_DOWNLOAD";

/// Configured download ceiling (env override or [`MAX_DOWNLOAD_BYTES`]).
///
/// Shared by the CLI and the server so the two transports cannot drift apart.
pub fn max_download_bytes() -> u64 {
    byte_limit_override(
        std::env::var(MAX_DOWNLOAD_ENV).ok().as_deref(),
        MAX_DOWNLOAD_BYTES,
    )
}

/// Parse a byte-count override: a positive decimal, surrounding whitespace
/// allowed. Anything else (unset, empty, zero, negative, suffixed, or larger
/// than `u64`) keeps `default`.
fn byte_limit_override(raw: Option<&str>, default: u64) -> u64 {
    raw.and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

/// Charge an entry's **declared** uncompressed size against the running total.
///
/// Does not read entry bytes. Per-entry size is not limited (streaming);
/// only the zip-wide ceiling applies. Actual expansion vs declared is
/// enforced by [`super::stream::stream_and_hash`].
pub fn check_entry_budget(
    entry_name: &str,
    uncompressed_size: u64,
    total_so_far: u64,
) -> Result<u64> {
    check_entry_budget_with(
        entry_name,
        uncompressed_size,
        total_so_far,
        max_zip_total_bytes(),
    )
}

/// Same as [`check_entry_budget`] with an explicit total ceiling (tests).
pub fn check_entry_budget_with(
    entry_name: &str,
    uncompressed_size: u64,
    total_so_far: u64,
    max_total: u64,
) -> Result<u64> {
    if uncompressed_size > max_total {
        return Err(LocustError::PatchError(format!(
            "zip entry \"{entry_name}\" declares {uncompressed_size} bytes uncompressed \
             (limit {max_total} for the whole patch) — refusing to extract \
             (set {MAX_UNCOMPRESSED_ENV} to raise the ceiling)"
        )));
    }
    let next = total_so_far.saturating_add(uncompressed_size);
    if next > max_total {
        return Err(LocustError::PatchError(format!(
            "patch zip would expand to at least {next} bytes (limit {max_total}) — \
             refusing to extract (set {MAX_UNCOMPRESSED_ENV} to raise the ceiling)"
        )));
    }
    Ok(next)
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn byte_limit_override_accepts_only_a_positive_decimal() {
        assert_eq!(byte_limit_override(None, 7), 7);
        assert_eq!(byte_limit_override(Some("65536"), 7), 65536);
        assert_eq!(byte_limit_override(Some(" 42 \n"), 7), 42);
        for ignored in ["", " ", "0", "-1", "1e6", "64KiB", "18446744073709551616"] {
            assert_eq!(byte_limit_override(Some(ignored), 7), 7, "{ignored:?}");
        }
    }

    #[test]
    fn accepts_entry_larger_than_historical_64mib() {
        // Streaming removed the 64 MiB per-entry RAM cap.
        let n = check_entry_budget_with("pak", MAX_ZIP_ENTRY_BYTES * 2, 0, MAX_ZIP_TOTAL_BYTES)
            .unwrap();
        assert_eq!(n, MAX_ZIP_ENTRY_BYTES * 2);
    }

    #[test]
    fn rejects_declared_over_total_ceiling() {
        let ceiling = 1024u64;
        let err = check_entry_budget_with("huge.bin", ceiling + 1, 0, ceiling).unwrap_err();
        let s = err.to_string();
        assert!(
            s.contains("limit") || s.contains("expand") || s.contains("declares"),
            "{s}"
        );
    }

    #[test]
    fn rejects_sum_over_total_ceiling() {
        let ceiling = 1000u64;
        let t = check_entry_budget_with("a", 600, 0, ceiling).unwrap();
        let err = check_entry_budget_with("b", 600, t, ceiling).unwrap_err();
        assert!(err.to_string().contains("limit") || err.to_string().contains("expand"));
    }

    #[test]
    fn accepts_small() {
        assert_eq!(check_entry_budget_with("a", 100, 0, 512).unwrap(), 100);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_dotdot() {
        let n = normalize_entry_name("foo/../../etc/passwd");
        assert!(safe_entry_path(&n, "foo/../../etc/passwd").is_err());
    }

    #[test]
    fn rejects_backslash_traversal() {
        let n = normalize_entry_name(r"foo\..\..\etc\passwd");
        assert!(safe_entry_path(&n, r"foo\..\..\etc\passwd").is_err());
    }

    #[test]
    fn rejects_absolute_and_drive() {
        for path in [
            "/etc/passwd",
            "//server/share/file",
            ".locust/receipt.json",
            ".locust-injections/active.json",
            ".LOCUST-INJECTIONS/store.json",
            ".LOCUST/backup/files/game.json",
        ] {
            assert!(safe_entry_path(path, path).is_err(), "accepted {path}");
        }
        let n = normalize_entry_name("C:/Windows/system32");
        // After normalize: C:/Windows/system32 — colon rejected.
        assert!(safe_entry_path(&n, "C:/Windows/system32").is_err());
    }

    #[test]
    fn rejects_ads() {
        let n = normalize_entry_name("data/file.txt:stream");
        assert!(safe_entry_path(&n, "data/file.txt:stream").is_err());
    }

    #[test]
    fn rejects_reserved_device() {
        for path in [
            "game/CON",
            "game/nul.txt",
            "game/CONIN$",
            "game/conout$",
            "game/ConIn$.txt",
            "game/sub/CONOUT$.log",
            // Windows drops spaces and dots before the extension when it
            // resolves a name, so these reach the device too.
            "game/CON .txt",
            "game/nul  .txt",
            "game/AUX. .txt",
            "game/com1 .log",
            "game/PRN.. .x",
            // Superscript digits are device names on Windows.
            "game/COM\u{b9}",
            "game/COM\u{b2}.txt",
            "game/com\u{b3}",
            "game/LPT\u{b9}.txt",
            "game/lpt\u{b2} .txt",
            "game/LPT\u{b3}",
        ] {
            let normalized = normalize_entry_name(path);
            assert!(
                safe_entry_path(&normalized, path).is_err(),
                "accepted reserved device {path}"
            );
        }
    }

    #[test]
    fn accepts_names_that_only_look_like_devices() {
        for path in [
            "game/CONFIG.txt",
            "game/console.rpy",
            "game/com10.txt",
            "game/COM0.txt",
            "game/LPT.txt",
            "game/auxiliary",
            "game/nul_file.txt",
            "game/COM\u{b9}x",
        ] {
            let normalized = normalize_entry_name(path);
            assert!(
                safe_entry_path(&normalized, path).is_ok(),
                "refused ordinary name {path}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn archives_keep_ordinary_names_that_resemble_refused_ones() {
        let longest = "a".repeat(255);
        for name in ["data/a~1.txt", "LOCUST~x/a", "data/LOCUST~1", &longest] {
            assert_eq!(canonical_archive_name(name).unwrap(), name);
        }
        for name in [
            "locust~2/a",
            "LO3F2A~1/a",
            "data/a*",
            &format!("{longest}a"),
        ] {
            assert!(canonical_archive_name(name).is_err(), "accepted {name}");
            // An older version may have recorded it, and must be able to undo it.
            assert!(safe_stored_rel(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn accepts_normal_relative() {
        let n = normalize_entry_name("game/scripts/script.rpy");
        let p = safe_entry_path(&n, "game/scripts/script.rpy").unwrap();
        assert_eq!(p, PathBuf::from("game").join("scripts").join("script.rpy"));
    }

    #[test]
    fn trailing_dot_space_normalize() {
        let n = normalize_entry_name("data/Map001.json.");
        assert_eq!(n, "data/Map001.json");
        let n2 = normalize_entry_name("data/foo /bar");
        // "foo " → "foo" after strip
        assert_eq!(n2, "data/foo/bar");
    }

    #[test]
    fn case_fold_detects_collision() {
        assert_eq!(
            case_fold_key(Path::new("Data/Map.json")),
            case_fold_key(Path::new("data/map.json"))
        );
    }
}
