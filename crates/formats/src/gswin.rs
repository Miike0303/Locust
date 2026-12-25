//! GsWin engine: `DataPack5` archives of `Scw5.x` scenario scripts.
//!
//! **Experimental.** Measured on one release ("Nozokibeya"), whose
//! `System.dat` holds every scenario script. No game has been launched with a
//! rebuilt archive.
//!
//! ## Stream codec
//! The archive index and each script payload are stored the same way: every
//! byte is XORed with the low byte of its position in the stream, and the
//! result is LZSS (4096-byte zero-filled window, write position 0xFEE, flag
//! bits read from the low bit, a set bit meaning a literal; a match is two
//! bytes: window position low byte, then the position's high nibble with
//! `length - 3` in the low nibble).
//!
//! ## DataPack5 archive (little-endian)
//! `DataPack5` header with the packed index size at 0x34, the entry count at
//! 0x3C, the data start at 0x40 and the index offset at 0x44. The index holds
//! 104-byte entries: a 64-byte name, the offset from the data start and the
//! stored size. Entries are 4-byte aligned; the index follows the data.
//!
//! ## Scw5.x script
//! A 0x1C8-byte header (unpacked size at 0x18, packed size at 0x1C, record,
//! string and label counts at 0x24/0x28/0x2C, record-region, string-pool and
//! label-pool sizes at 0x30/0x34/0x38) and one coded payload: three tables of
//! `(offset, length)` pairs for records, strings and labels, the record
//! region, the CP932 string pool and the label names.
//!
//! Records name strings by table index, so a longer translation rebuilds only
//! the string table, the pool and the size fields. Records, labels and every
//! other entry of the archive keep their bytes.
//!
//! ## What is extracted
//! The text argument of message `0x1A8`, voiced message `0x1A9`, choice
//! `0x1CE` and scene title `0x1C9`. A message that begins `#F【Name】#F` and a
//! line break yields the name and the line as two rows. Resource names, voice
//! ids and labels are never offered.
//!
//! ## Out of scope
//! Text the pool cannot store: strings are CP932, so a translation with
//! characters outside it (Spanish accents among them) is refused, never
//! folded. The scene-title copy in each script header, menu scripts that use
//! other opcodes, and the image, voice and sound archives.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use encoding_rs::SHIFT_JIS;
use locust_core::backup::RevisionOriginal;
use locust_core::error::{LocustError, Result};
use locust_core::extraction::{Extraction, FormatPlugin, FormatStability, InjectionReport};
use locust_core::models::{OutputMode, StringEntry};
use locust_core::patch::GameLock;

use crate::archive_replace::{guard_target, note_backups, replace_files};
use crate::util::{parse_err, DecodeBudget};

const FORMAT_ID: &str = "gswin";
const PACK_MAGIC: &[u8] = b"DataPack5";
const SCRIPT_MAGIC: &[u8] = b"Scw5.x";
const PACK_INDEX_SIZE: usize = 0x34;
const PACK_COUNT: usize = 0x3C;
const PACK_DATA_START: usize = 0x40;
const PACK_INDEX_OFFSET: usize = 0x44;
const INDEX_ENTRY: usize = 104;
const INDEX_NAME: usize = 64;
const SCRIPT_HEADER: usize = 0x1C8;
/// Scenario archives are well under a megabyte; refuse anything implausible.
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;

const WINDOW: usize = 4096;
const WINDOW_START: usize = 0xFEE;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 18;

const OP_MESSAGE: u32 = 0x1A8;
const OP_VOICED: u32 = 0x1A9;
const OP_CHOICE: u32 = 0x1CE;
const OP_TITLE: u32 = 0x1C9;
const ARGUMENT: u32 = 0x1FF00;
const KIND_STRING: u32 = 16;
const SPEAKER_OPEN: &str = "#F【";
const SPEAKER_CLOSE: &str = "】#F\n";

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn put_u32(bytes: &mut [u8], offset: usize, value: usize) -> Result<()> {
    let value = u32::try_from(value)
        .map_err(|_| LocustError::InjectionError("GsWin archive would exceed 4 GiB".into()))?;
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn xor_position(bytes: &mut [u8]) {
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte ^= index as u8;
    }
}

/// Decode exactly `size` bytes, or fail: a short stream is a damaged file.
fn decode_stream(coded: &[u8], size: usize) -> Option<Vec<u8>> {
    if size > MAX_DECODED_BYTES {
        return None;
    }
    let mut source = coded.to_vec();
    xor_position(&mut source);
    let mut window = [0u8; WINDOW];
    let mut position = WINDOW_START;
    let mut out = Vec::with_capacity(size);
    let mut index = 0;
    while out.len() < size {
        let flags = *source.get(index)?;
        index += 1;
        for bit in 0..8 {
            if out.len() >= size {
                break;
            }
            if (flags >> bit) & 1 == 1 {
                let byte = *source.get(index)?;
                index += 1;
                out.push(byte);
                window[position] = byte;
                position = (position + 1) % WINDOW;
            } else {
                let low = *source.get(index)? as usize;
                let high = *source.get(index + 1)? as usize;
                index += 2;
                let start = low | ((high & 0xF0) << 4);
                for step in 0..(high & 0x0F) + MIN_MATCH {
                    if out.len() >= size {
                        break;
                    }
                    let byte = window[(start + step) % WINDOW];
                    out.push(byte);
                    window[position] = byte;
                    position = (position + 1) % WINDOW;
                }
            }
        }
    }
    Some(out)
}

/// Greedy LZSS over recent three-byte prefixes. Any stream the decoder above
/// reads back exactly is valid; it need not match the original packer's.
fn encode_stream(raw: &[u8]) -> Vec<u8> {
    // A match must not reach the write position, or the decoder would read
    // window bytes that this very match has not written yet in its own order.
    const MAX_DISTANCE: usize = WINDOW - MAX_MATCH;
    const CHAIN: usize = 32;
    let mut out = Vec::with_capacity(raw.len() / 2 + 16);
    let mut heads: HashMap<[u8; 3], usize> = HashMap::new();
    let mut previous = vec![usize::MAX; raw.len()];
    let remember = |heads: &mut HashMap<[u8; 3], usize>, previous: &mut [usize], at: usize| {
        if let Some(key) = raw.get(at..at + 3) {
            let key = [key[0], key[1], key[2]];
            previous[at] = heads.insert(key, at).unwrap_or(usize::MAX);
        }
    };
    let mut index = 0;
    while index < raw.len() {
        let flag_at = out.len();
        out.push(0);
        for bit in 0..8 {
            if index >= raw.len() {
                break;
            }
            let mut best = (0usize, 0usize);
            if let Some(key) = raw.get(index..index + 3) {
                let mut candidate = heads.get(&[key[0], key[1], key[2]]).copied();
                let limit = (raw.len() - index).min(MAX_MATCH);
                for _ in 0..CHAIN {
                    let Some(start) = candidate.filter(|start| index - start <= MAX_DISTANCE)
                    else {
                        break;
                    };
                    let length = (0..limit)
                        .take_while(|step| raw[start + step] == raw[index + step])
                        .count();
                    if length > best.0 {
                        best = (length, start);
                    }
                    candidate = Some(previous[start]).filter(|next| *next != usize::MAX);
                }
            }
            if best.0 >= MIN_MATCH {
                let window_start = (WINDOW_START + best.1) % WINDOW;
                out.push(window_start as u8);
                out.push(((window_start >> 4) & 0xF0) as u8 | (best.0 - MIN_MATCH) as u8);
                for at in index..index + best.0 {
                    remember(&mut heads, &mut previous, at);
                }
                index += best.0;
            } else {
                out[flag_at] |= 1 << bit;
                out.push(raw[index]);
                remember(&mut heads, &mut previous, index);
                index += 1;
            }
        }
    }
    xor_position(&mut out);
    out
}

struct PackEntry {
    name: String,
    /// The index record, kept for its name and timestamps.
    index: Vec<u8>,
    data: Vec<u8>,
}

struct Pack {
    header: Vec<u8>,
    entries: Vec<PackEntry>,
}

impl Pack {
    fn parse(bytes: &[u8], label: &str) -> Result<Self> {
        let bad = |message: &str| parse_err(label, format!("DataPack5 archive: {message}"));
        if !bytes.starts_with(PACK_MAGIC) {
            return Err(bad("missing DataPack5 signature"));
        }
        let field = |offset| u32_at(bytes, offset).map(|value| value as usize);
        let (Some(index_size), Some(count), Some(data_start), Some(index_offset)) = (
            field(PACK_INDEX_SIZE),
            field(PACK_COUNT),
            field(PACK_DATA_START),
            field(PACK_INDEX_OFFSET),
        ) else {
            return Err(bad("truncated header"));
        };
        if data_start < PACK_INDEX_OFFSET + 4 || data_start > bytes.len() {
            return Err(bad("data start outside the file"));
        }
        let coded = index_offset
            .checked_add(index_size)
            .and_then(|end| bytes.get(index_offset..end))
            .ok_or_else(|| bad("index runs past the end of the file"))?;
        let index = count
            .checked_mul(INDEX_ENTRY)
            .and_then(|size| decode_stream(coded, size))
            .ok_or_else(|| bad("index does not decode"))?;
        // Entries may overlap, so a small file could ask for any amount of memory.
        let sizes = index.chunks_exact(INDEX_ENTRY);
        let total: u64 = sizes
            .map(|r| u64::from(u32_at(r, INDEX_NAME + 4).unwrap()))
            .sum();
        if total > MAX_ARCHIVE_BYTES {
            return Err(bad("entries are larger than 64 MiB in total"));
        }
        let mut entries = Vec::with_capacity(count);
        for record in index.chunks_exact(INDEX_ENTRY) {
            let end = record[..INDEX_NAME]
                .iter()
                .position(|b| *b == 0)
                .unwrap_or(INDEX_NAME);
            let name = std::str::from_utf8(&record[..end])
                .ok()
                .filter(|name| !name.is_empty() && name.is_ascii())
                .ok_or_else(|| bad("entry name is not ASCII"))?
                .to_owned();
            let offset = u32_at(record, INDEX_NAME).unwrap() as usize;
            let size = u32_at(record, INDEX_NAME + 4).unwrap() as usize;
            let data = data_start
                .checked_add(offset)
                .and_then(|start| bytes.get(start..start.checked_add(size)?))
                .ok_or_else(|| bad("entry data runs past the end of the file"))?;
            entries.push(PackEntry {
                name,
                index: record.to_vec(),
                data: data.to_vec(),
            });
        }
        Ok(Self {
            header: bytes[..data_start].to_vec(),
            entries,
        })
    }

    fn build(&self) -> Result<Vec<u8>> {
        let mut header = self.header.clone();
        let mut data = Vec::new();
        let mut index = Vec::with_capacity(self.entries.len() * INDEX_ENTRY);
        for entry in &self.entries {
            let mut record = entry.index.clone();
            put_u32(&mut record, INDEX_NAME, data.len())?;
            put_u32(&mut record, INDEX_NAME + 4, entry.data.len())?;
            index.extend_from_slice(&record);
            data.extend_from_slice(&entry.data);
            data.resize(data.len().next_multiple_of(4), 0);
        }
        let coded = encode_stream(&index);
        put_u32(&mut header, PACK_INDEX_SIZE, coded.len())?;
        let index_offset = header.len() + data.len();
        put_u32(&mut header, PACK_INDEX_OFFSET, index_offset)?;
        let mut out = header;
        out.extend_from_slice(&data);
        out.extend_from_slice(&coded);
        Ok(out)
    }
}

/// What a recognised record does with its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Message,
    Choice,
    Title,
}

struct Script {
    header: Vec<u8>,
    /// Record table, then after the string table: label table and records.
    record_table: Vec<u8>,
    middle: Vec<u8>,
    strings: Vec<Vec<u8>>,
    label_names: Vec<u8>,
    /// Record index, role and string index, in display order.
    texts: Vec<(usize, Role, usize)>,
}

impl Script {
    fn parse(bytes: &[u8], label: &str) -> Result<Self> {
        let bad = |message: &str| parse_err(label, format!("Scw5.x script: {message}"));
        if !bytes.starts_with(SCRIPT_MAGIC) || bytes.len() < SCRIPT_HEADER {
            return Err(bad("missing Scw5.x header"));
        }
        let field = |offset| u32_at(bytes, offset).unwrap() as usize;
        let (unpacked, packed) = (field(0x18), field(0x1C));
        let (records, strings, labels) = (field(0x24), field(0x28), field(0x2C));
        let (record_bytes, pool_bytes, name_bytes) = (field(0x30), field(0x34), field(0x38));
        let coded = bytes
            .get(SCRIPT_HEADER..)
            .filter(|rest| rest.len() == packed)
            .ok_or_else(|| bad("packed size does not match the entry"))?;
        let payload =
            decode_stream(coded, unpacked).ok_or_else(|| bad("payload does not decode"))?;
        let tables = [records, strings, labels].map(|count| count.checked_mul(8));
        let [Some(record_table), Some(string_table), Some(label_table)] = tables else {
            return Err(bad("table size overflows"));
        };
        let string_table_at = record_table;
        let label_table_at = string_table_at + string_table;
        let records_at = label_table_at + label_table;
        let pool_at = records_at
            .checked_add(record_bytes)
            .ok_or_else(|| bad("section size overflows"))?;
        let names_at = pool_at
            .checked_add(pool_bytes)
            .ok_or_else(|| bad("section size overflows"))?;
        if names_at.checked_add(name_bytes) != Some(payload.len()) {
            return Err(bad("sections do not fill the payload"));
        }
        let pool = &payload[pool_at..names_at];
        let mut texts_bytes = Vec::with_capacity(strings);
        let mut used = 0;
        for pair in payload[string_table_at..label_table_at].chunks_exact(8) {
            let start = u32_at(pair, 0).unwrap() as usize;
            let length = u32_at(pair, 4).unwrap() as usize;
            let text = start
                .checked_add(length)
                .and_then(|end| pool.get(start..end))
                .and_then(|raw| raw.split_last())
                .filter(|(terminator, body)| **terminator == 0 && !body.contains(&0))
                .ok_or_else(|| bad("string is not a NUL-terminated pool slice"))?;
            // The only supported layout stores each string once.
            used += length;
            if used > pool.len() {
                return Err(bad("strings overlap in the pool"));
            }
            texts_bytes.push(text.1.to_vec());
        }

        let region = &payload[records_at..pool_at];
        let mut texts = Vec::new();
        for (record, pair) in payload[..record_table].chunks_exact(8).enumerate() {
            let start = u32_at(pair, 0).unwrap() as usize;
            let length = u32_at(pair, 4).unwrap() as usize;
            let words: Vec<u32> = start
                .checked_add(length)
                .and_then(|end| region.get(start..end))
                .ok_or_else(|| bad("record outside the record region"))?
                .chunks_exact(4)
                .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
                .collect();
            let role = match words.first().map(|word| word & 0xFFFF) {
                Some(OP_MESSAGE | OP_VOICED) => Role::Message,
                Some(OP_CHOICE) => Role::Choice,
                Some(OP_TITLE) => Role::Title,
                _ => continue,
            };
            // Arguments are (marker, kind, value) triples from the seventh
            // word; the first string argument is the displayed text.
            let text = words
                .get(6..)
                .unwrap_or_default()
                .chunks_exact(3)
                .take_while(|triple| triple[0] == ARGUMENT)
                .find(|triple| triple[1] == KIND_STRING)
                .map(|triple| triple[2] as usize)
                .filter(|index| *index < strings);
            if let Some(index) = text {
                texts.push((record, role, index));
            }
        }

        let script = Self {
            header: bytes[..SCRIPT_HEADER].to_vec(),
            record_table: payload[..record_table].to_vec(),
            middle: payload[label_table_at..pool_at].to_vec(),
            strings: texts_bytes,
            label_names: payload[names_at..].to_vec(),
            texts,
        };
        // Only a layout this code reproduces exactly may ever be rewritten.
        if script.payload()? != payload {
            return Err(bad("string pool layout is not the sequential one"));
        }
        Ok(script)
    }

    fn payload(&self) -> Result<Vec<u8>> {
        let mut table = Vec::with_capacity(self.strings.len() * 8);
        let mut pool = Vec::new();
        for text in &self.strings {
            let mut pair = [0u8; 8];
            put_u32(&mut pair, 0, pool.len())?;
            put_u32(&mut pair, 4, text.len() + 1)?;
            table.extend_from_slice(&pair);
            pool.extend_from_slice(text);
            pool.push(0);
        }
        let mut out = self.record_table.clone();
        out.extend_from_slice(&table);
        out.extend_from_slice(&self.middle);
        out.extend_from_slice(&pool);
        out.extend_from_slice(&self.label_names);
        Ok(out)
    }

    fn build(&self) -> Result<Vec<u8>> {
        let payload = self.payload()?;
        let coded = encode_stream(&payload);
        let pool: usize = self.strings.iter().map(|text| text.len() + 1).sum();
        let mut out = self.header.clone();
        put_u32(&mut out, 0x18, payload.len())?;
        put_u32(&mut out, 0x1C, coded.len())?;
        put_u32(&mut out, 0x34, pool)?;
        out.extend_from_slice(&coded);
        Ok(out)
    }
}

fn decode_text(bytes: &[u8]) -> Option<String> {
    let (text, _, malformed) = SHIFT_JIS.decode(bytes);
    (!malformed).then(|| text.into_owned())
}

/// Strict: a character the pool cannot store is never replaced or dropped.
fn encode_text(text: &str) -> Option<Vec<u8>> {
    let (bytes, _, unmappable) = SHIFT_JIS.encode(text);
    (!unmappable && !bytes.contains(&0)).then(|| bytes.into_owned())
}

/// `#F【Name】#F` and a line break in front of a spoken line.
fn split_speaker(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix(SPEAKER_OPEN)?;
    let (name, line) = rest.split_once(SPEAKER_CLOSE)?;
    (!name.is_empty() && !name.contains('\n')).then_some((name, line))
}

/// One translatable part of a displayed string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Whole,
    Name,
    Line,
}

impl Part {
    // Digits keep a name ahead of its line under a natural id order.
    fn suffix(self) -> &'static str {
        match self {
            Self::Whole => "",
            Self::Name => ":0name",
            Self::Line => ":1text",
        }
    }
}

/// Translated parts by record index, for one script.
type RecordParts<'a> = BTreeMap<usize, Vec<(Part, &'a StringEntry)>>;

pub struct GsWinPlugin;

impl GsWinPlugin {
    pub fn new() -> Self {
        Self
    }

    fn is_script_archive(path: &Path) -> bool {
        let mut head = [0u8; 9];
        let signature_ok = std::fs::File::open(path)
            .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head))
            .is_ok()
            && head == *PACK_MAGIC;
        signature_ok
            && Self::read_archive(path).is_ok_and(|pack| {
                pack.entries
                    .iter()
                    .any(|entry| entry.data.starts_with(SCRIPT_MAGIC))
            })
    }

    fn archive_path(path: &Path) -> Option<PathBuf> {
        let is_dat = |candidate: &Path| {
            candidate.is_file()
                && candidate
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dat"))
        };
        if path.is_dir() {
            let mut candidates: Vec<_> = std::fs::read_dir(path)
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .filter(|candidate| is_dat(candidate))
                .collect();
            candidates.sort();
            return candidates
                .into_iter()
                .find(|candidate| Self::is_script_archive(candidate));
        }
        (is_dat(path) && Self::is_script_archive(path)).then(|| path.to_path_buf())
    }

    fn read_archive(archive: &Path) -> Result<Pack> {
        let label = archive.display().to_string();
        if std::fs::metadata(archive)?.len() > MAX_ARCHIVE_BYTES {
            return Err(parse_err(&label, "DataPack5 archive: larger than 64 MiB"));
        }
        Pack::parse(&std::fs::read(archive)?, &label)
    }

    fn row_id(archive_name: &str, script: &str, record: usize, part: Part) -> String {
        format!("{archive_name}/{script}#{record}{}", part.suffix())
    }

    /// `archive/script#record[:part]` to its script, record and part.
    fn locate<'a>(id: &'a str, prefix: &str) -> Option<(&'a str, usize, Part)> {
        let (script, locator) = id.strip_prefix(prefix)?.rsplit_once('#')?;
        let (record, part) = match locator.split_once(':') {
            None => (locator, Part::Whole),
            Some((record, "0name")) => (record, Part::Name),
            Some((record, "1text")) => (record, Part::Line),
            Some(_) => return None,
        };
        Some((script, record.parse().ok()?, part))
    }
}

impl Default for GsWinPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatPlugin for GsWinPlugin {
    fn id(&self) -> &str {
        FORMAT_ID
    }

    fn name(&self) -> &str {
        "GsWin (DataPack5 / Scw5)"
    }

    fn description(&self) -> &str {
        "GsWin visual novels: Scw5.x scenario scripts inside a DataPack5 archive"
    }

    fn stability(&self) -> FormatStability {
        FormatStability::Experimental
    }

    fn supported_extensions(&self) -> &[&str] {
        &[".dat"]
    }

    fn supported_modes(&self) -> Vec<OutputMode> {
        vec![OutputMode::Replace]
    }

    fn detect(&self, path: &Path) -> bool {
        Self::archive_path(path).is_some()
    }

    fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
        Ok(self.extract_with_diagnostics(path)?.entries)
    }

    fn extract_with_diagnostics(&self, path: &Path) -> Result<Extraction> {
        let archive = Self::archive_path(path).ok_or_else(|| {
            LocustError::UnsupportedFormat(format!(
                "no DataPack5 script archive in {}",
                path.display()
            ))
        })?;
        let archive_name = archive
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        // The first script that could not be read.
        let mut damaged = None;
        // Any number of records may name the same string.
        let mut budget = DecodeBudget::new(MAX_DECODED_BYTES as u64);
        for member in Self::read_archive(&archive)?.entries {
            if !member.data.starts_with(SCRIPT_MAGIC) {
                continue;
            }
            let label = format!("{}/{}", archive.display(), member.name);
            let script = match Script::parse(&member.data, &label) {
                Ok(script) => script,
                Err(error) => {
                    warnings.push(format!("skipped {}: {error}", member.name));
                    damaged.get_or_insert(error);
                    continue;
                }
            };
            let file_path = archive.join(&member.name);
            for &(record, role, index) in &script.texts {
                budget.consume(script.strings[index].len() as u64 + 64)?;
                let Some(text) = decode_text(&script.strings[index]) else {
                    continue;
                };
                let tag = match role {
                    Role::Message => "dialogue",
                    Role::Choice => "choice",
                    Role::Title => "title",
                };
                let mut push = |part: Part, source: &str, tag: &str, speaker: Option<&str>| {
                    if source.trim().is_empty() {
                        return;
                    }
                    let mut entry = StringEntry::new(
                        Self::row_id(&archive_name, &member.name, record, part),
                        source,
                        file_path.clone(),
                    )
                    .with_format_id(FORMAT_ID);
                    entry.tags = vec![tag.to_string()];
                    if let Some(speaker) = speaker {
                        entry
                            .metadata
                            .insert("speaker".into(), serde_json::json!(speaker));
                    }
                    entries.push(entry);
                };
                match split_speaker(&text).filter(|_| role == Role::Message) {
                    Some((name, line)) => {
                        push(Part::Name, name, "speaker", None);
                        push(Part::Line, line, tag, Some(name));
                    }
                    None => push(Part::Whole, &text, tag, None),
                }
            }
        }
        if let Some(error) = damaged.filter(|_| entries.is_empty()) {
            return Err(error);
        }
        Ok(Extraction {
            complete: warnings.is_empty(),
            entries,
            warnings,
        })
    }

    fn inject_revision(
        &self,
        path: &Path,
        entries: &mut [StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<InjectionReport> {
        crate::revision::inject_into_originals(self, path, entries, originals)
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
            LocustError::InjectionError(format!(
                "no DataPack5 script archive in {}",
                path.display()
            ))
        })?;
        guard_target(lock, &archive)?;
        let archive_name = archive
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut pack = Self::read_archive(&archive)?;
        let mut report = InjectionReport {
            skip_reasons: Default::default(),
            files_modified: 0,
            strings_written: 0,
            strings_skipped: 0,
            warnings: Vec::new(),
            files_written: Vec::new(),
        };

        // An id names a record of this archive; it never selects a file.
        let prefix = format!("{archive_name}/");
        let mut by_script: HashMap<&str, RecordParts<'_>> = HashMap::new();
        // The texts that are left out, by reason.
        let mut refused: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for entry in entries {
            match Self::locate(&entry.id, &prefix) {
                Some((script, record, part)) => by_script
                    .entry(script)
                    .or_default()
                    .entry(record)
                    .or_default()
                    .push((part, entry)),
                None => refused.entry("target_missing").or_default().push(&entry.id),
            }
        }

        let mut changed = false;
        for member in &mut pack.entries {
            let Some(records) = by_script.remove(member.name.as_str()) else {
                continue;
            };
            let label = format!("{}/{}", archive.display(), member.name);
            let mut script = match Script::parse(&member.data, &label) {
                Ok(script) => script,
                Err(error) => {
                    let rows = records.values().flatten();
                    let ids = rows.map(|(_, entry)| entry.id.as_str());
                    refused.entry("decode_error").or_default().extend(ids);
                    report.warnings.push(error.to_string());
                    continue;
                }
            };
            let displayed: HashMap<usize, (Role, usize)> = script
                .texts
                .iter()
                .map(|&(record, role, index)| (record, (role, index)))
                .collect();
            let mut member_changed = false;
            for (record, parts) in records {
                let current = displayed.get(&record).and_then(|&(role, index)| {
                    Some((role, index, decode_text(&script.strings[index])?))
                });
                let Some((role, index, current)) = current else {
                    let ids = parts.iter().map(|(_, entry)| entry.id.as_str());
                    refused.entry("target_missing").or_default().extend(ids);
                    continue;
                };
                let speaker = split_speaker(&current).filter(|_| role == Role::Message);
                let (mut name, mut line) = match speaker {
                    Some((name, line)) => (Some(name.to_owned()), line.to_owned()),
                    None => (None, current.clone()),
                };
                let mut written = 0;
                for (part, entry) in parts {
                    let Some(translation) = entry.translation.as_deref().filter(|t| !t.is_empty())
                    else {
                        report.skip("untranslated", 1);
                        continue;
                    };
                    let target = match (part, &mut name) {
                        (Part::Name, Some(name)) => name,
                        (Part::Line, Some(_)) | (Part::Whole, None) => &mut line,
                        _ => {
                            refused.entry("target_missing").or_default().push(&entry.id);
                            continue;
                        }
                    };
                    if *target != entry.source {
                        refused.entry("source_changed").or_default().push(&entry.id);
                        continue;
                    }
                    if translation == entry.source {
                        report.skip("unchanged", 1);
                        continue;
                    }
                    // A translated part must not forge or break the name frame.
                    if translation.contains("#F")
                        || (part == Part::Name && translation.contains(['\n', '】']))
                    {
                        refused
                            .entry("control_codes_changed")
                            .or_default()
                            .push(&entry.id);
                        continue;
                    }
                    if encode_text(translation).is_none() {
                        refused.entry("unencodable").or_default().push(&entry.id);
                        continue;
                    }
                    *target = translation.to_owned();
                    written += 1;
                }
                if written == 0 {
                    continue;
                }
                let rebuilt = match name {
                    Some(name) => format!("{SPEAKER_OPEN}{name}{SPEAKER_CLOSE}{line}"),
                    None => line,
                };
                // Parts were checked one by one; the frame itself is CP932.
                script.strings[index] = encode_text(&rebuilt).ok_or_else(|| {
                    LocustError::InjectionError(format!("{label}: record {record} is not CP932"))
                })?;
                report.strings_written += written;
                member_changed = true;
            }
            if member_changed {
                member.data = script.build()?;
                // Re-read what will be written before it replaces anything.
                Script::parse(&member.data, &label)?;
                changed = true;
            }
        }
        let unmatched: Vec<&str> = by_script
            .values()
            .flat_map(|records| records.values().flatten())
            .map(|(_, entry)| entry.id.as_str())
            .collect();
        if !unmatched.is_empty() {
            let missing = refused.entry("target_missing").or_default();
            missing.extend(unmatched);
        }
        for (reason, mut ids) in refused {
            let why = match reason {
                "unencodable" => "Shift-JIS lacks a character of the translation",
                "control_codes_changed" => "the translation changes the frame of the name",
                "source_changed" => "the game now has another text there",
                "decode_error" => "their script is damaged",
                _ => "they are not in the archive",
            };
            ids.sort_unstable();
            let more = if ids.len() > 5 { ", ..." } else { "" };
            report.skip(reason, ids.len());
            report.warnings.push(format!(
                "{} text(s) not written, {why}: {}{more}",
                ids.len(),
                ids[..ids.len().min(5)].join(", ")
            ));
        }

        if changed {
            let rebuilt = pack.build()?;
            Pack::parse(&rebuilt, &archive.display().to_string())?;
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
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dat"))
            })
            .unwrap_or(file_path)
            .to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(op: u32, sequence: u32, arguments: &[(u32, u32)]) -> Vec<u8> {
        let mut words = vec![0u32, sequence << 16, 0, 0, 0, 0];
        for (kind, value) in arguments {
            words.extend([ARGUMENT, *kind, *value]);
        }
        words.push(0xFFF0);
        words[0] = op | ((words.len() as u32 * 4) << 16);
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    /// Strings: 0 voiced line, 1 voice id, 2 narration, 3 choice, 4 label,
    /// 5 title, 6 background.
    fn sample_script() -> Vec<u8> {
        let records = [
            record(OP_TITLE, 0, &[(KIND_STRING, 5)]),
            record(0x186, 1, &[(KIND_STRING, 6)]),
            record(OP_VOICED, 2, &[(1, 0), (KIND_STRING, 0), (KIND_STRING, 1)]),
            record(OP_MESSAGE, 3, &[(1, 0), (KIND_STRING, 2)]),
            record(OP_CHOICE, 4, &[(KIND_STRING, 3), (256, 4)]),
        ];
        let mut record_table = Vec::new();
        let mut region = Vec::new();
        for record in &records {
            record_table.extend((region.len() as u32).to_le_bytes());
            record_table.extend((record.len() as u32).to_le_bytes());
            region.extend_from_slice(record);
        }
        let mut middle = Vec::new();
        middle.extend(0u32.to_le_bytes()); // label name offset
        middle.extend(0u32.to_le_bytes()); // label record offset
        middle.extend_from_slice(&region);
        let strings: Vec<Vec<u8>> = [
            "#F【美沙】#F\n「おはよう、パパ」",
            "misa0001",
            "朝になった。",
            "起きる",
            "RESULT01",
            "「プロローグ」",
            "BG007a",
        ]
        .iter()
        .map(|text| encode_text(text).unwrap())
        .collect();
        let mut header = vec![0u8; SCRIPT_HEADER];
        header[..SCRIPT_MAGIC.len()].copy_from_slice(SCRIPT_MAGIC);
        put_u32(&mut header, 0x24, records.len()).unwrap();
        put_u32(&mut header, 0x28, strings.len()).unwrap();
        put_u32(&mut header, 0x2C, 1).unwrap();
        put_u32(&mut header, 0x30, region.len()).unwrap();
        put_u32(&mut header, 0x38, 5).unwrap();
        Script {
            header,
            record_table,
            middle,
            strings,
            label_names: b"EXIT\0".to_vec(),
            texts: Vec::new(),
        }
        .build()
        .unwrap()
    }

    fn sample_archive() -> Vec<u8> {
        let entry = |name: &str, data: Vec<u8>| {
            let mut index = vec![0u8; INDEX_ENTRY];
            index[..name.len()].copy_from_slice(name.as_bytes());
            index[80..].fill(0x5A); // timestamps
            PackEntry {
                name: name.into(),
                index,
                data,
            }
        };
        let mut header = vec![0u8; 0x800];
        header[..PACK_MAGIC.len()].copy_from_slice(PACK_MAGIC);
        put_u32(&mut header, PACK_COUNT, 2).unwrap();
        put_u32(&mut header, PACK_DATA_START, 0x800).unwrap();
        Pack {
            header,
            entries: vec![
                entry("S01", sample_script()),
                entry("Other", b"not a script, three bytes off alignment".to_vec()),
            ],
        }
        .build()
        .unwrap()
    }

    fn game_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("System.dat"), sample_archive()).unwrap();
        std::fs::write(dir.path().join("Image.dat"), b"DataPack5 but no scripts").unwrap();
        dir
    }

    #[test]
    fn stream_codec_round_trips_and_compresses_repetition() {
        let mut raw = b"abcabcabcabc".repeat(700);
        raw.extend((0..5000u32).flat_map(|n| (n.wrapping_mul(2654435761)).to_le_bytes()));
        raw.extend([0u8; 9000]);
        for sample in [&raw[..], b"", b"a", b"ab", &[0u8; 40]] {
            let coded = encode_stream(sample);
            assert_eq!(decode_stream(&coded, sample.len()).as_deref(), Some(sample));
        }
        assert!(encode_stream(&b"abcabcabcabc".repeat(700)).len() < 1500);
        assert_eq!(decode_stream(&encode_stream(b"abcdef"), 7), None);
    }

    #[test]
    fn extracts_messages_choices_and_titles_with_speakers() {
        let dir = game_dir();
        let plugin = GsWinPlugin::new();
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
        let row = |locator: &str, source: &str, tag: &str, speaker: Option<&str>| {
            (
                format!("System.dat/S01#{locator}"),
                source.to_string(),
                tag.to_string(),
                speaker.map(String::from),
            )
        };
        assert_eq!(
            rows,
            [
                row("0", "「プロローグ」", "title", None),
                row("2:0name", "美沙", "speaker", None),
                row("2:1text", "「おはよう、パパ」", "dialogue", Some("美沙")),
                row("3", "朝になった。", "dialogue", None),
                row("4", "起きる", "choice", None),
            ],
            "voice ids, labels and resource names are never offered"
        );
    }

    #[test]
    fn untranslated_injection_leaves_the_archive_byte_identical() {
        let dir = game_dir();
        let plugin = GsWinPlugin::new();
        let rows = plugin.extract(dir.path()).unwrap();
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!((report.strings_written, report.files_modified), (0, 0));
        assert_eq!(report.skip_reasons["untranslated"], 5);
        assert_eq!(
            std::fs::read(dir.path().join("System.dat")).unwrap(),
            sample_archive()
        );
    }

    #[test]
    fn longer_translations_rebuild_only_the_string_pool() {
        let dir = game_dir();
        let plugin = GsWinPlugin::new();
        let mut rows = plugin.extract(dir.path()).unwrap();
        rows[1].translation = Some("Misa".into());
        rows[2].translation = Some("\"Good morning, Papa. Did you sleep well last night?\"".into());
        rows[4].translation = Some("Get up".into());
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!((report.strings_written, report.files_modified), (3, 1));
        assert_eq!(report.files_written, [dir.path().join("System.dat")]);

        let before = Pack::parse(&sample_archive(), "before").unwrap();
        let archive = std::fs::read(dir.path().join("System.dat")).unwrap();
        let after = Pack::parse(&archive, "after").unwrap();
        assert_eq!(after.entries[1].data, before.entries[1].data);
        assert_eq!(after.entries[1].index[80..], before.entries[1].index[80..]);
        let old = Script::parse(&before.entries[0].data, "old").unwrap();
        let new = Script::parse(&after.entries[0].data, "new").unwrap();
        assert_eq!(new.record_table, old.record_table);
        assert_eq!(new.middle, old.middle);
        assert_eq!(new.label_names, old.label_names);
        let strings: Vec<_> = new
            .strings
            .iter()
            .map(|text| decode_text(text).unwrap())
            .collect();
        assert_eq!(
            strings,
            [
                "#F【Misa】#F\n\"Good morning, Papa. Did you sleep well last night?\"",
                "misa0001",
                "朝になった。",
                "Get up",
                "RESULT01",
                "「プロローグ」",
                "BG007a",
            ]
        );

        let again: Vec<_> = plugin
            .extract(dir.path())
            .unwrap()
            .into_iter()
            .map(|row| row.source)
            .collect();
        assert_eq!(again[1], "Misa");
        assert_eq!(again[4], "Get up");
    }

    #[test]
    fn refuses_text_the_pool_cannot_store_and_stale_or_foreign_rows() {
        let dir = game_dir();
        let plugin = GsWinPlugin::new();
        let mut rows = plugin.extract(dir.path()).unwrap();
        rows[2].translation = Some("\"Buenos días, papá\"".into());
        rows[1].translation = Some("Misa】#F\nforged".into());
        rows[3].source = "Another line.".into();
        rows[3].translation = Some("Otra linea.".into());
        let mut resource = rows[0].clone();
        resource.id = "System.dat/S01#1".into();
        resource.source = "BG007a".into();
        resource.translation = Some("BG999z".into());
        rows.push(resource);
        let mut foreign = rows[0].clone();
        foreign.id = "Image.dat/S01#0".into();
        foreign.translation = Some("X".into());
        rows.push(foreign);

        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!(report.strings_written, 0);
        assert_eq!(report.skip_reasons["unencodable"], 1);
        assert_eq!(report.skip_reasons["control_codes_changed"], 1);
        assert_eq!(report.skip_reasons["source_changed"], 1);
        assert_eq!(report.skip_reasons["target_missing"], 2);
        assert_eq!(report.warnings.len(), 4, "{:?}", report.warnings);
        for (id, reason) in [
            (&rows[2].id, "Shift-JIS"),
            (&rows[1].id, "frame"),
            (&rows[3].id, "another text"),
            (&"Image.dat/S01#0".to_string(), "not in the archive"),
        ] {
            let named = |w: &&String| w.contains(id.as_str()) && w.contains(reason);
            assert_eq!(report.warnings.iter().filter(named).count(), 1, "{id}");
        }
        assert_eq!(
            std::fs::read(dir.path().join("System.dat")).unwrap(),
            sample_archive()
        );
    }

    /// Every entry may point at the same bytes, so the index decides how much is copied.
    #[test]
    fn entries_that_overlap_cannot_multiply_the_archive() {
        let mut slot = vec![0u8; INDEX_ENTRY];
        slot[0] = b'S';
        put_u32(&mut slot, INDEX_NAME + 4, 1 << 20).unwrap();
        let count = 65; // of 1 MiB each
        let index = encode_stream(&slot.repeat(count));
        let mut archive = vec![0u8; 0x800 + (1 << 20)];
        archive[..PACK_MAGIC.len()].copy_from_slice(PACK_MAGIC);
        put_u32(&mut archive, PACK_COUNT, count).unwrap();
        put_u32(&mut archive, PACK_DATA_START, 0x800).unwrap();
        put_u32(&mut archive, PACK_INDEX_SIZE, index.len()).unwrap();
        put_u32(&mut archive, PACK_INDEX_OFFSET, 0x800 + (1 << 20)).unwrap();
        archive.extend_from_slice(&index);
        let error = Pack::parse(&archive, "x").err().unwrap().to_string();
        assert!(error.contains("larger than"), "{error}");

        // The strings of a script may overlap in the same way.
        let mut script = sample_script();
        let coded = script.split_off(SCRIPT_HEADER);
        let unpacked = u32_at(&script, 0x18).unwrap() as usize;
        let mut payload = decode_stream(&coded, unpacked).unwrap();
        let table = u32_at(&script, 0x24).unwrap() as usize * 8;
        let longest = payload[table..table + 8].to_vec();
        for index in 1..u32_at(&script, 0x28).unwrap() as usize {
            payload[table + index * 8..][..8].copy_from_slice(&longest);
        }
        let coded = encode_stream(&payload);
        put_u32(&mut script, 0x1C, coded.len()).unwrap();
        script.extend_from_slice(&coded);
        let error = Script::parse(&script, "x").err().unwrap().to_string();
        assert!(error.contains("overlap"), "{error}");

        // So may the records: each one that names a string becomes a row with its text.
        let long = encode_text(&"あ".repeat(1 << 20)).unwrap();
        let region = record(OP_MESSAGE, 0, &[(KIND_STRING, 0)]);
        let mut entry = Vec::new();
        entry.extend(0u32.to_le_bytes());
        entry.extend((region.len() as u32).to_le_bytes());
        let mut header = vec![0u8; SCRIPT_HEADER];
        header[..SCRIPT_MAGIC.len()].copy_from_slice(SCRIPT_MAGIC);
        put_u32(&mut header, 0x24, 33).unwrap();
        put_u32(&mut header, 0x28, 1).unwrap();
        put_u32(&mut header, 0x30, region.len()).unwrap();
        let script = Script {
            header,
            record_table: entry.repeat(33),
            middle: region,
            strings: vec![long],
            label_names: Vec::new(),
            texts: Vec::new(),
        }
        .build()
        .unwrap();
        assert_eq!(Script::parse(&script, "x").unwrap().texts.len(), 33);
        let dir = game_dir();
        let path = dir.path().join("System.dat");
        let mut pack = Pack::parse(&std::fs::read(&path).unwrap(), "x").unwrap();
        pack.entries[0].data = script;
        std::fs::write(&path, pack.build().unwrap()).unwrap();
        let error = GsWinPlugin::new().extract(dir.path()).unwrap_err();
        assert!(error.to_string().contains("exceeds budget"), "{error}");
    }

    #[test]
    fn a_damaged_script_does_not_hide_the_others() {
        let dir = game_dir();
        let plugin = GsWinPlugin::new();
        let before = plugin.extract(dir.path()).unwrap();
        let path = dir.path().join("System.dat");
        let mut pack = Pack::parse(&std::fs::read(&path).unwrap(), "x").unwrap();
        let mut index = pack.entries[0].index.clone();
        index[..3].copy_from_slice(b"S02");
        let mut data = sample_script();
        data.pop();
        pack.entries.push(PackEntry {
            name: "S02".into(),
            index,
            data,
        });
        put_u32(&mut pack.header, PACK_COUNT, 3).unwrap();
        std::fs::write(&path, pack.build().unwrap()).unwrap();
        let found = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert_eq!(found.entries.len(), before.len());
        assert!(!found.complete, "its saved rows must stay");
        assert_eq!(found.warnings.len(), 1, "{:?}", found.warnings);
        assert!(found.warnings[0].contains("S02"), "{:?}", found.warnings);

        // Saved rows of the damaged script do not stop the injection of the others.
        let mut good = before[0].clone();
        good.translation = Some("Translated".into());
        let mut saved = good.clone();
        saved.id = saved.id.replace("S01", "S02");
        assert_ne!(saved.id, good.id);
        let report = plugin.inject(dir.path(), &[good, saved]).unwrap();
        assert_eq!(report.strings_written, 1);
        assert_eq!(report.skip_reasons["decode_error"], 1);

        pack.entries.remove(0);
        put_u32(&mut pack.header, PACK_COUNT, 2).unwrap();
        std::fs::write(&path, pack.build().unwrap()).unwrap();
        assert!(plugin.extract(dir.path()).is_err(), "no script is readable");
    }

    #[test]
    fn rejects_archives_it_cannot_reproduce() {
        assert!(Pack::parse(b"DataPack4", "x").is_err());
        let mut truncated = sample_archive();
        truncated.truncate(truncated.len() - 2);
        assert!(Pack::parse(&truncated, "x").is_err());
        let mut script = sample_script();
        script.pop();
        assert!(Script::parse(&script, "x").is_err());
    }

    #[test]
    fn edits_are_written_by_a_second_direct_injection() {
        let dir = game_dir();
        crate::revision::tests::assert_edits_are_written(
            GsWinPlugin::new,
            dir.path(),
            &[
                ["", ""],
                ["Misa", "Misaki"],
                ["\"Good morning, Papa.\"", "\"Hi.\""],
                ["Morning came.", ""],
            ],
        );
    }
}
