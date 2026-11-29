//! Liar-soft engine: `scr.xfl` archives of compiled `.gsc` scripts.
//!
//! **Experimental.** Measured on one release ("UBAI Again", English), where
//! all 49 scripts rebuild byte-identical when nothing is translated. No game
//! has been launched with a rebuilt archive.
//!
//! ## XFL archive (little-endian)
//! `LB`, u16 version, u32 index size, u32 file count, then 40-byte index
//! entries (32-byte NUL-padded name, u32 offset from the end of the index,
//! u32 size) and the member data, stored without compression.
//!
//! ## GSC script
//! Nine u32: file size, header size (36), command-section size, then for the
//! string table, a second table and the label table: bytes of the offset
//! table and UTF-16 units of the pool. Offsets count UTF-16 units from the
//! start of the pool; strings are NUL-terminated UTF-16LE.
//!
//! Commands name strings by table index, never by position, so a longer
//! translation only rebuilds the string table and three header fields. The
//! command section, the second table and the labels are copied verbatim.
//!
//! ## What is extracted
//! Only strings a recognised command displays: message `0x51` (speaker index
//! at +18, text index at +22), text-only message `0x52` (+18) and choice
//! `0x0E` (count at +2, up to five option indices from +28). Commands are
//! found by scanning; a candidate counts only when its indices are in range
//! and continue the ascending order the engine uses. Every other string
//! (resource names, parameters) is never offered and never rewritten.
//!
//! ## Out of scope
//! Image, voice and sound archives, `.tsc` sources, and inline control codes
//! (`^n`, `^g316`) other than refusing a translation that changes them.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use locust_core::error::{LocustError, Result};
use locust_core::extraction::{FormatPlugin, FormatStability, InjectionReport};
use locust_core::models::{OutputMode, StringEntry};
use locust_core::patch::GameLock;

use crate::archive_replace::{guard_target, note_backups, replace_files};
use crate::util::parse_err;

const FORMAT_ID: &str = "liarsoft";
const SCRIPT_ARCHIVE: &str = "scr.xfl";
const XFL_HEADER: usize = 12;
const XFL_ENTRY: usize = 40;
const XFL_NAME: usize = 32;
const GSC_HEADER: usize = 36;
/// A script archive is a few megabytes; refuse anything implausible.
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

const OP_MESSAGE: u16 = 0x51;
const OP_TEXT: u16 = 0x52;
const OP_CHOICE: u16 = 0x0E;
const MESSAGE_LEN: usize = 30;
const TEXT_LEN: usize = 26;
const CHOICE_SLOTS: usize = 5;
const CHOICE_LEN: usize = 8 + CHOICE_SLOTS * 8;

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let raw = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([raw[0], raw[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

struct XflMember {
    name: String,
    raw_name: [u8; XFL_NAME],
    data: Vec<u8>,
}

fn parse_xfl(bytes: &[u8], label: &str) -> Result<Vec<XflMember>> {
    let bad = |message: &str| parse_err(label, format!("XFL archive: {message}"));
    if bytes.get(..2) != Some(b"LB") {
        return Err(bad("missing LB signature"));
    }
    let index_size = u32_at(bytes, 4).ok_or_else(|| bad("truncated header"))? as usize;
    let count = u32_at(bytes, 8).ok_or_else(|| bad("truncated header"))? as usize;
    if count.checked_mul(XFL_ENTRY) != Some(index_size) {
        return Err(bad("index size does not match the file count"));
    }
    let base = XFL_HEADER
        .checked_add(index_size)
        .filter(|base| *base <= bytes.len())
        .ok_or_else(|| bad("index runs past the end of the file"))?;
    let mut members = Vec::with_capacity(count);
    for index in 0..count {
        let entry = &bytes[XFL_HEADER + index * XFL_ENTRY..][..XFL_ENTRY];
        let mut raw_name = [0u8; XFL_NAME];
        raw_name.copy_from_slice(&entry[..XFL_NAME]);
        let end = raw_name.iter().position(|b| *b == 0).unwrap_or(XFL_NAME);
        let name = std::str::from_utf8(&raw_name[..end])
            .ok()
            .filter(|name| !name.is_empty() && name.is_ascii())
            .ok_or_else(|| bad("member name is not ASCII"))?
            .to_owned();
        let offset = u32_at(entry, XFL_NAME).unwrap() as usize;
        let size = u32_at(entry, XFL_NAME + 4).unwrap() as usize;
        let data = base
            .checked_add(offset)
            .and_then(|start| bytes.get(start..start.checked_add(size)?))
            .ok_or_else(|| bad("member data runs past the end of the file"))?;
        members.push(XflMember {
            name,
            raw_name,
            data: data.to_vec(),
        });
    }
    Ok(members)
}

fn build_xfl(members: &[XflMember]) -> Result<Vec<u8>> {
    let too_large = || LocustError::InjectionError("XFL archive would exceed 4 GiB".into());
    let index_size = u32::try_from(members.len() * XFL_ENTRY).map_err(|_| too_large())?;
    let mut out = Vec::new();
    out.extend_from_slice(b"LB");
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&index_size.to_le_bytes());
    out.extend_from_slice(&(members.len() as u32).to_le_bytes());
    let mut offset = 0u32;
    for member in members {
        let size = u32::try_from(member.data.len()).map_err(|_| too_large())?;
        out.extend_from_slice(&member.raw_name);
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        offset = offset.checked_add(size).ok_or_else(too_large)?;
    }
    for member in members {
        out.extend_from_slice(&member.data);
    }
    Ok(out)
}

/// What a recognised command does with a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Speaker,
    Dialogue,
    Choice,
}

struct Gsc {
    header: [u32; 9],
    commands: Vec<u8>,
    strings: Vec<String>,
    /// Second table and label table, copied verbatim.
    tail: Vec<u8>,
}

impl Gsc {
    fn parse(bytes: &[u8], label: &str) -> Result<Self> {
        let bad = |message: &str| parse_err(label, format!("GSC script: {message}"));
        let mut header = [0u32; 9];
        for (index, field) in header.iter_mut().enumerate() {
            *field = u32_at(bytes, index * 4).ok_or_else(|| bad("truncated header"))?;
        }
        if header[0] as usize != bytes.len() || header[1] as usize != GSC_HEADER {
            return Err(bad("header does not describe this file"));
        }
        let take = |start: usize, len: usize| {
            start
                .checked_add(len)
                .and_then(|end| bytes.get(start..end))
                .ok_or_else(|| bad("section runs past the end of the file"))
        };
        let commands = take(GSC_HEADER, header[2] as usize)?;
        let table_start = GSC_HEADER + commands.len();
        if header[3] % 4 != 0 {
            return Err(bad("string offset table is not a list of u32"));
        }
        let table = take(table_start, header[3] as usize)?;
        let pool_start = table_start + table.len();
        let pool_len = (header[4] as usize)
            .checked_mul(2)
            .ok_or_else(|| bad("string pool size overflows"))?;
        let pool: Vec<u16> = take(pool_start, pool_len)?
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let mut strings = Vec::with_capacity(table.len() / 4);
        for raw in table.chunks_exact(4) {
            let start = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
            let rest = pool
                .get(start..)
                .ok_or_else(|| bad("string offset outside the pool"))?;
            let end = rest
                .iter()
                .position(|unit| *unit == 0)
                .ok_or_else(|| bad("unterminated string"))?;
            strings
                .push(String::from_utf16(&rest[..end]).map_err(|_| bad("string is not UTF-16"))?);
        }
        let script = Self {
            header,
            commands: commands.to_vec(),
            strings,
            tail: bytes[pool_start + pool_len..].to_vec(),
        };
        // Only a layout this code reproduces exactly may ever be rewritten.
        if script.build()? != bytes {
            return Err(bad("string table layout is not the sequential one"));
        }
        Ok(script)
    }

    fn build(&self) -> Result<Vec<u8>> {
        let too_large = || LocustError::InjectionError("GSC script would exceed 4 GiB".into());
        let mut offsets = Vec::with_capacity(self.strings.len() * 4);
        let mut pool = Vec::new();
        let mut units = 0u32;
        for text in &self.strings {
            offsets.extend_from_slice(&units.to_le_bytes());
            let before = pool.len();
            for unit in text.encode_utf16().chain(std::iter::once(0)) {
                pool.extend_from_slice(&unit.to_le_bytes());
            }
            let added = u32::try_from((pool.len() - before) / 2).map_err(|_| too_large())?;
            units = units.checked_add(added).ok_or_else(too_large)?;
        }
        let total = GSC_HEADER + self.commands.len() + offsets.len() + pool.len() + self.tail.len();
        let mut header = self.header;
        header[0] = u32::try_from(total).map_err(|_| too_large())?;
        header[3] = u32::try_from(offsets.len()).map_err(|_| too_large())?;
        header[4] = units;
        let mut out = Vec::with_capacity(total);
        for field in header {
            out.extend_from_slice(&field.to_le_bytes());
        }
        out.extend_from_slice(&self.commands);
        out.extend_from_slice(&offsets);
        out.extend_from_slice(&pool);
        out.extend_from_slice(&self.tail);
        Ok(out)
    }

    /// Strings displayed by recognised commands, in script order. A string no
    /// recognised command displays keeps its role unknown and is left alone.
    fn displayed(&self) -> BTreeMap<usize, (Role, Option<usize>)> {
        let mut roles = BTreeMap::new();
        let count = self.strings.len();
        let index_at = |offset: usize| {
            u32_at(&self.commands, offset)
                .map(|index| index as usize)
                .filter(|index| *index < count)
        };
        // Text indices only ever ascend through a script; a candidate that
        // goes back is data that happens to look like an opcode.
        let mut last_text = 0usize;
        let mut offset = 0usize;
        while offset + 2 <= self.commands.len() {
            let step = match u16_at(&self.commands, offset) {
                Some(OP_MESSAGE) => match (index_at(offset + 18), index_at(offset + 22)) {
                    (Some(name), Some(text))
                        if text > last_text
                            && name != text
                            && u32_at(&self.commands, offset + 26)
                                .is_some_and(|flag| flag <= 1) =>
                    {
                        if name != 0 {
                            roles.entry(name).or_insert((Role::Speaker, None));
                        }
                        roles.insert(text, (Role::Dialogue, (name != 0).then_some(name)));
                        last_text = text;
                        MESSAGE_LEN
                    }
                    _ => 2,
                },
                Some(OP_TEXT) => match index_at(offset + 18) {
                    Some(text)
                        if text > last_text
                            && u32_at(&self.commands, offset + 22)
                                .is_some_and(|flag| flag <= 1) =>
                    {
                        roles.insert(text, (Role::Dialogue, None));
                        last_text = text;
                        TEXT_LEN
                    }
                    _ => 2,
                },
                Some(OP_CHOICE) => match self.choice_at(offset, last_text) {
                    Some(options) => {
                        for option in &options {
                            roles.insert(*option, (Role::Choice, None));
                        }
                        last_text = *options.last().unwrap();
                        CHOICE_LEN
                    }
                    None => 2,
                },
                _ => 2,
            };
            offset += step;
        }
        roles
    }

    fn choice_at(&self, offset: usize, last_text: usize) -> Option<Vec<usize>> {
        let count = u16_at(&self.commands, offset + 2)? as usize;
        if !(1..=CHOICE_SLOTS).contains(&count) || u32_at(&self.commands, offset + 4)? != 0 {
            return None;
        }
        let mut options = Vec::with_capacity(count);
        for slot in 0..CHOICE_SLOTS {
            let jump = u32_at(&self.commands, offset + 8 + slot * 4)? as usize;
            let text = u32_at(&self.commands, offset + 8 + CHOICE_SLOTS * 4 + slot * 4)? as usize;
            if slot < count {
                let expected = options.last().map_or(last_text + 1, |last| last + 1);
                // Options are consecutive strings, each with a jump target.
                if jump == 0
                    || jump >= self.commands.len()
                    || text < expected
                    || (slot > 0 && text != expected)
                    || text >= self.strings.len()
                {
                    return None;
                }
                options.push(text);
            } else if jump != 0 || text != 0 {
                return None;
            }
        }
        Some(options)
    }
}

/// `^n`, `^g316`: a caret, one letter and its digits. The engine acts on
/// them, so a translation must keep exactly the ones its source has.
fn control_codes(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut codes = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'^' && bytes.get(index + 1).is_some_and(u8::is_ascii_alphabetic) {
            let mut end = index + 2;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            codes.push(&text[index..end]);
            index = end;
        } else {
            index += 1;
        }
    }
    codes.sort_unstable();
    codes
}

pub struct LiarSoftPlugin;

impl LiarSoftPlugin {
    pub fn new() -> Self {
        Self
    }

    fn archive_path(path: &Path) -> Option<PathBuf> {
        if path.is_dir() {
            let direct = path.join(SCRIPT_ARCHIVE);
            if direct.is_file() {
                return Some(direct);
            }
            return std::fs::read_dir(path)
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .find(|candidate| {
                    candidate.is_file()
                        && candidate
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.eq_ignore_ascii_case(SCRIPT_ARCHIVE))
                });
        }
        (path.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xfl")))
        .then(|| path.to_path_buf())
    }

    fn read_archive(archive: &Path) -> Result<Vec<XflMember>> {
        let label = archive.display().to_string();
        if std::fs::metadata(archive)?.len() > MAX_ARCHIVE_BYTES {
            return Err(parse_err(&label, "XFL archive: larger than 256 MiB"));
        }
        parse_xfl(&std::fs::read(archive)?, &label)
    }

    fn is_script(name: &str) -> bool {
        name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".gsc")
    }

    fn has_scripts(archive: &Path) -> bool {
        let mut head = [0u8; 2];
        let signature_ok = std::fs::File::open(archive)
            .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head))
            .is_ok()
            && &head == b"LB";
        signature_ok
            && Self::read_archive(archive)
                .is_ok_and(|members| members.iter().any(|member| Self::is_script(&member.name)))
    }

    fn row_id(archive_name: &str, member: &str, index: usize) -> String {
        format!("{archive_name}/{member}#{index}")
    }
}

impl Default for LiarSoftPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatPlugin for LiarSoftPlugin {
    fn id(&self) -> &str {
        FORMAT_ID
    }

    fn name(&self) -> &str {
        "Liar-soft (XFL / GSC)"
    }

    fn description(&self) -> &str {
        "Liar-soft visual novels: compiled .gsc scripts inside scr.xfl"
    }

    fn stability(&self) -> FormatStability {
        FormatStability::Experimental
    }

    fn supported_extensions(&self) -> &[&str] {
        &[".xfl"]
    }

    fn supported_modes(&self) -> Vec<OutputMode> {
        vec![OutputMode::Replace]
    }

    fn detect(&self, path: &Path) -> bool {
        Self::archive_path(path).is_some_and(|archive| Self::has_scripts(&archive))
    }

    fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
        let archive = Self::archive_path(path).ok_or_else(|| {
            LocustError::UnsupportedFormat(format!("no {SCRIPT_ARCHIVE} in {}", path.display()))
        })?;
        let archive_name = archive
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut entries = Vec::new();
        for member in Self::read_archive(&archive)? {
            if !Self::is_script(&member.name) {
                continue;
            }
            let label = format!("{}/{}", archive.display(), member.name);
            let script = Gsc::parse(&member.data, &label)?;
            let file_path = archive.join(&member.name);
            for (index, (role, speaker)) in script.displayed() {
                let source = &script.strings[index];
                if source.trim().is_empty() {
                    continue;
                }
                let mut entry = StringEntry::new(
                    Self::row_id(&archive_name, &member.name, index),
                    source,
                    file_path.clone(),
                )
                .with_format_id(FORMAT_ID);
                entry.tags = vec![match role {
                    Role::Speaker => "speaker",
                    Role::Dialogue => "dialogue",
                    Role::Choice => "choice",
                }
                .to_string()];
                if let Some(name) = speaker.map(|name| &script.strings[name]) {
                    if !name.trim().is_empty() {
                        entry
                            .metadata
                            .insert("speaker".into(), serde_json::json!(name));
                    }
                }
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
        let root = if path.is_dir() {
            path
        } else {
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
        };
        // Held from the first read to the commit, like every archive plugin.
        let lock = GameLock::acquire(root)?;
        self.inject_under_lock(path, entries, &lock)
    }

    fn inject_under_lock(
        &self,
        path: &Path,
        entries: &[StringEntry],
        lock: &GameLock,
    ) -> Result<InjectionReport> {
        lock.validate_selection(path)?;
        let archive = Self::archive_path(path).ok_or_else(|| {
            LocustError::InjectionError(format!("no {SCRIPT_ARCHIVE} in {}", path.display()))
        })?;
        let archive_name = archive
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        guard_target(lock, &archive)?;
        let mut members = Self::read_archive(&archive)?;
        let mut report = InjectionReport {
            skip_reasons: Default::default(),
            files_modified: 0,
            strings_written: 0,
            strings_skipped: 0,
            warnings: Vec::new(),
            files_written: Vec::new(),
        };

        // An id names a string of this archive; it never selects a file.
        let prefix = format!("{archive_name}/");
        let mut by_member: HashMap<&str, Vec<(usize, &StringEntry)>> = HashMap::new();
        for entry in entries {
            let located = entry
                .id
                .strip_prefix(prefix.as_str())
                .and_then(|rest| rest.rsplit_once('#'))
                .and_then(|(member, index)| Some((member, index.parse::<usize>().ok()?)));
            match located {
                Some((member, index)) => by_member.entry(member).or_default().push((index, entry)),
                None => report.skip("target_missing", 1),
            }
        }

        let mut changed = false;
        for member in &mut members {
            let Some(rows) = by_member.remove(member.name.as_str()) else {
                continue;
            };
            let label = format!("{}/{}", archive.display(), member.name);
            let mut script = Gsc::parse(&member.data, &label)?;
            let displayed = script.displayed();
            let mut member_changed = false;
            for (index, entry) in rows {
                let Some(translation) = entry.translation.as_deref().filter(|t| !t.is_empty())
                else {
                    report.skip("untranslated", 1);
                    continue;
                };
                // Only a string a recognised command displays may change.
                if !displayed.contains_key(&index) {
                    report.skip("target_missing", 1);
                    continue;
                }
                if script.strings[index] != entry.source {
                    report.skip("source_changed", 1);
                    continue;
                }
                if translation == entry.source {
                    report.skip("unchanged", 1);
                    continue;
                }
                if translation.contains('\0')
                    || control_codes(translation) != control_codes(&entry.source)
                {
                    report.skip("control_codes_changed", 1);
                    continue;
                }
                script.strings[index] = translation.to_owned();
                report.strings_written += 1;
                member_changed = true;
            }
            if member_changed {
                member.data = script.build()?;
                changed = true;
            }
        }
        let unmatched: usize = by_member.values().map(Vec::len).sum();
        if unmatched > 0 {
            report.skip("target_missing", unmatched);
        }

        if changed {
            let rebuilt = build_xfl(&members)?;
            // Re-read what will be written before replacing the archive.
            parse_xfl(&rebuilt, &archive.display().to_string())?;
            let backups = replace_files(lock, &[(archive.clone(), rebuilt)])?;
            note_backups(backups, &mut report.warnings);
            report.files_written.push(archive);
            report.files_modified = 1;
        }
        Ok(report)
    }

    fn revision_original_path(&self, file_path: &Path) -> PathBuf {
        file_path
            .ancestors()
            .find(|path| {
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("xfl"))
            })
            .unwrap_or(file_path)
            .to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(name: u32, text: u32) -> Vec<u8> {
        let mut op = vec![0u8; MESSAGE_LEN];
        op[..2].copy_from_slice(&OP_MESSAGE.to_le_bytes());
        op[18..22].copy_from_slice(&name.to_le_bytes());
        op[22..26].copy_from_slice(&text.to_le_bytes());
        op[26..30].copy_from_slice(&1u32.to_le_bytes());
        op
    }

    fn choice(jumps: [u32; 2], options: [u32; 2]) -> Vec<u8> {
        let mut op = vec![0u8; CHOICE_LEN];
        op[..2].copy_from_slice(&OP_CHOICE.to_le_bytes());
        op[2..4].copy_from_slice(&2u16.to_le_bytes());
        for slot in 0..2 {
            op[8 + slot * 4..][..4].copy_from_slice(&jumps[slot].to_le_bytes());
            op[28 + slot * 4..][..4].copy_from_slice(&options[slot].to_le_bytes());
        }
        op
    }

    /// Strings: 0 empty, 1 speaker, 2 line, 3 narration, 4-5 options, 6 resource.
    fn sample_script() -> Vec<u8> {
        let mut commands = message(1, 2);
        commands.extend(message(0, 3));
        commands.extend(choice([4, 8], [4, 5]));
        // A resource reference by an unrecognised command.
        commands.extend([0x91, 0x01, 6, 0, 0, 0]);
        let label_tail = {
            let mut tail = Vec::new();
            tail.extend_from_slice(&0u32.to_le_bytes()); // label name offset
            tail.extend_from_slice(&0u32.to_le_bytes()); // label address
            for unit in "TOP".encode_utf16().chain([0]) {
                tail.extend_from_slice(&unit.to_le_bytes());
            }
            tail
        };
        Gsc {
            header: [
                0,
                GSC_HEADER as u32,
                commands.len() as u32,
                0,
                0,
                0,
                0,
                4,
                4,
            ],
            commands,
            strings: [
                "",
                "Keigo",
                "Hello^nthere^g316",
                "Night fell.",
                "Stay",
                "Leave",
                "grpo_bu0",
            ]
            .map(String::from)
            .to_vec(),
            tail: label_tail,
        }
        .build()
        .unwrap()
    }

    fn sample_archive() -> Vec<u8> {
        let member = |name: &str, data: Vec<u8>| {
            let mut raw_name = [0u8; XFL_NAME];
            raw_name[..name.len()].copy_from_slice(name.as_bytes());
            XflMember {
                name: name.into(),
                raw_name,
                data,
            }
        };
        build_xfl(&[
            member("0000.gsc", sample_script()),
            member("0000.tsc", b"source text the engine does not read".to_vec()),
        ])
        .unwrap()
    }

    fn game_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SCRIPT_ARCHIVE), sample_archive()).unwrap();
        dir
    }

    #[test]
    fn extracts_displayed_strings_with_roles_and_speakers() {
        let dir = game_dir();
        let plugin = LiarSoftPlugin::new();
        assert!(plugin.detect(dir.path()));
        let rows: Vec<_> = plugin
            .extract(dir.path())
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    row.source,
                    row.tags[0].clone(),
                    row.metadata
                        .get("speaker")
                        .and_then(|name| name.as_str())
                        .map(String::from),
                )
            })
            .collect();
        let row = |index: usize, source: &str, tag: &str, speaker: Option<&str>| {
            (
                format!("scr.xfl/0000.gsc#{index}"),
                source.to_string(),
                tag.to_string(),
                speaker.map(String::from),
            )
        };
        assert_eq!(
            rows,
            [
                row(1, "Keigo", "speaker", None),
                row(2, "Hello^nthere^g316", "dialogue", Some("Keigo")),
                row(3, "Night fell.", "dialogue", None),
                row(4, "Stay", "choice", None),
                row(5, "Leave", "choice", None),
            ],
            "the resource name is never offered"
        );
    }

    #[test]
    fn untranslated_injection_leaves_the_archive_byte_identical() {
        let dir = game_dir();
        let plugin = LiarSoftPlugin::new();
        let rows = plugin.extract(dir.path()).unwrap();
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!((report.strings_written, report.files_modified), (0, 0));
        assert_eq!(report.skip_reasons["untranslated"], 5);
        assert_eq!(
            std::fs::read(dir.path().join(SCRIPT_ARCHIVE)).unwrap(),
            sample_archive()
        );
    }

    #[test]
    fn longer_translations_rebuild_only_the_string_table() {
        let dir = game_dir();
        let plugin = LiarSoftPlugin::new();
        let mut rows = plugin.extract(dir.path()).unwrap();
        rows[1].translation = Some("Hola, ¿cómo estás?^nTanto tiempo sin verte^g316".into());
        rows[3].translation = Some("Quedarse".into());
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!((report.strings_written, report.files_modified), (2, 1));
        assert_eq!(
            report.files_written,
            [dir.path().join(SCRIPT_ARCHIVE)],
            "the archive is the only file written"
        );

        let archive = std::fs::read(dir.path().join(SCRIPT_ARCHIVE)).unwrap();
        let members = parse_xfl(&archive, "scr.xfl").unwrap();
        assert_eq!(members[1].data, b"source text the engine does not read");
        let before = Gsc::parse(&sample_script(), "before").unwrap();
        let after = Gsc::parse(&members[0].data, "after").unwrap();
        assert_eq!(after.commands, before.commands);
        assert_eq!(after.tail, before.tail);
        assert_eq!(
            after.strings,
            [
                "",
                "Keigo",
                "Hola, ¿cómo estás?^nTanto tiempo sin verte^g316",
                "Night fell.",
                "Quedarse",
                "Leave",
                "grpo_bu0",
            ]
        );

        let again: Vec<_> = plugin
            .extract(dir.path())
            .unwrap()
            .into_iter()
            .map(|row| row.source)
            .collect();
        assert_eq!(again[1], "Hola, ¿cómo estás?^nTanto tiempo sin verte^g316");
        assert_eq!(again[3], "Quedarse");
    }

    #[test]
    fn refuses_changed_control_codes_stale_sources_and_other_strings() {
        let dir = game_dir();
        let plugin = LiarSoftPlugin::new();
        let mut rows = plugin.extract(dir.path()).unwrap();
        rows[1].translation = Some("Hola sin codigos".into());
        rows[2].source = "Another line.".into();
        rows[2].translation = Some("Otra linea.".into());
        let mut resource = rows[0].clone();
        resource.id = "scr.xfl/0000.gsc#6".into();
        resource.source = "grpo_bu0".into();
        resource.translation = Some("otro_recurso".into());
        rows.push(resource);
        let mut foreign = rows[0].clone();
        foreign.id = "other.xfl/0000.gsc#1".into();
        foreign.translation = Some("X".into());
        rows.push(foreign);

        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!(report.strings_written, 0);
        assert_eq!(report.skip_reasons["control_codes_changed"], 1);
        assert_eq!(report.skip_reasons["source_changed"], 1);
        assert_eq!(report.skip_reasons["target_missing"], 2);
        assert_eq!(
            std::fs::read(dir.path().join(SCRIPT_ARCHIVE)).unwrap(),
            sample_archive()
        );
    }

    #[test]
    fn rejects_archives_and_scripts_it_cannot_reproduce() {
        assert!(parse_xfl(b"XX\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00", "x").is_err());
        let mut truncated = sample_archive();
        truncated.truncate(truncated.len() - 3);
        assert!(parse_xfl(&truncated, "x").is_err());
        let mut script = sample_script();
        let last = script.len() - 1;
        script.truncate(last);
        assert!(Gsc::parse(&script, "x").is_err());

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("grpo.xfl"), b"LB not a script archive").unwrap();
        assert!(!LiarSoftPlugin::new().detect(dir.path()));
    }
}
