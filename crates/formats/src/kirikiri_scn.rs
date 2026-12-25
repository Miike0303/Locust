//! KiriKiri compiled scenes: loose PSB `.scn` files.
//!
//! **Experimental.** Newer KiriKiri games compile each scenario to a PSB
//! `.scn` file and ship it inside a protected XP3 archive. This plugin does
//! not open those archives. It reads scenes that already exist as loose
//! files, in the selected folder or in its `unencrypted` folder. The engine
//! does not know that folder: a DLL added to the game reads it (see
//! `docs/VN_RPG_TRANSLATION.md`). Measured on one dumped scene; no game has
//! been launched with a rewritten one.
//!
//! ## PSB layout used here (version 2 and 3, little-endian)
//! Header: `PSB\0`, u16 version, u16 encryption flag, u32 header length, then
//! the offsets of the key names, the string offset table, the string data,
//! three resource tables and the root value. Version 3 adds an Adler-32 of
//! header bytes 8..40. Numbers in tables are packed arrays: a size byte and a
//! count, then a width byte and that many fixed-width integers.
//!
//! A value is one type byte: `0x15..0x18` a string by pool index, `0x20` a
//! list and `0x21` an object (key-name indices, then child offsets). Strings
//! are NUL-terminated UTF-8, pooled and shared.
//!
//! ## What is extracted
//! `scenes[].texts[]` rows: element 0 is the speaker, element 1 a list with one
//! `[display name, text, length]` for each language. Some games have the text
//! again after it, for speech and searches. Older games have the display name in
//! element 1 and the text, or that list, in element 2. Only the text is offered,
//! with the speaker as context. `scenes[].selects[]` are the choices: `text`, and
//! the `text` of each `language`. Source of the last three layouts:
//! https://github.com/arcusmaximus/VNTranslationTools (`KirikiriScnScript.cs`).
//! The pool is shared, so a string is offered only when nothing
//! but text slots refers to it, and a repeated line is offered once, at its
//! first use. A speaker name is also an object identifier and is never
//! rewritten.
//!
//! ## Writing
//! Values name strings by index, so a longer translation rebuilds only the
//! string offset table and the string data, which sit after the value tree.
//! The tree keeps its bytes. A file is accepted only when this code
//! reproduces it byte for byte.
//!
//! ## Out of scope
//! Protected XP3 archives, compressed or encrypted PSB files, speaker and
//! display names, and the per-line character count stored beside
//! each text, which keeps its original value.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use locust_core::backup::RevisionOriginal;
use locust_core::error::{LocustError, Result};
use locust_core::extraction::{Extraction, FormatPlugin, FormatStability, InjectionReport};
use locust_core::models::{OutputMode, StringEntry};

use crate::util::{adler32, parse_err, DecodeBudget};

const FORMAT_ID: &str = "kirikiri-scn";
const MAGIC: &[u8] = b"PSB\0";
const OVERRIDE_DIR: &str = "unencrypted";
/// A scene is a few megabytes; refuse anything implausible.
const MAX_SCENE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DEPTH: usize = 96;
/// Shared subtrees are revisited; this bounds a crafted file, not a real one.
const MAX_VISITS: usize = 20_000_000;

const TYPE_STRING_FIRST: u8 = 0x15;
const TYPE_STRING_LAST: u8 = 0x18;
const TYPE_LIST: u8 = 0x20;
const TYPE_OBJECT: u8 = 0x21;

/// Packed integer array: its values and the offset just past it.
fn packed_array(bytes: &[u8], offset: usize) -> Option<(Vec<usize>, usize)> {
    let count_size = usize::from(bytes.get(offset)?.checked_sub(0x0C)?);
    if !(1..=4).contains(&count_size) {
        return None;
    }
    let mut at = offset + 1;
    let count = le_uint(bytes.get(at..at + count_size)?);
    at += count_size;
    let width = usize::from(bytes.get(at)?.checked_sub(0x0C)?);
    if !(1..=4).contains(&width) {
        return None;
    }
    at += 1;
    let body = bytes.get(at..at.checked_add(count.checked_mul(width)?)?)?;
    Some((
        body.chunks_exact(width).map(le_uint).collect(),
        at + body.len(),
    ))
}

fn le_uint(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rev()
        .fold(0usize, |value, byte| (value << 8) | usize::from(*byte))
}

fn minimal_width(value: usize) -> usize {
    match value {
        0..=0xFF => 1,
        0x100..=0xFFFF => 2,
        0x1_0000..=0xFF_FFFF => 3,
        _ => 4,
    }
}

fn write_packed_array(values: &[usize], out: &mut Vec<u8>) {
    let count_size = minimal_width(values.len());
    out.push(0x0C + count_size as u8);
    out.extend_from_slice(&values.len().to_le_bytes()[..count_size]);
    let width = minimal_width(values.iter().copied().max().unwrap_or(0));
    out.push(0x0C + width as u8);
    for value in values {
        out.extend_from_slice(&value.to_le_bytes()[..width]);
    }
}

/// The place of a displayed text in its file; the last part of a row id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Place {
    scene: usize,
    choice: bool,
    /// Ordinal of the row or of the choice.
    text: usize,
    /// Ordinal of the language; a choice has its plain text before them.
    line: usize,
}

impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let choice = if self.choice { "choice:" } else { "" };
        write!(f, "{}:{choice}{}:{}", self.scene, self.text, self.line)
    }
}

impl Place {
    fn parse(locator: &str) -> Option<Self> {
        let (scene, rest) = locator.split_once(':')?;
        let row = rest.strip_prefix("choice:");
        let (text, line) = row.unwrap_or(rest).split_once(':')?;
        Some(Self {
            scene: scene.parse().ok()?,
            choice: row.is_some(),
            text: text.parse().ok()?,
            line: line.parse().ok()?,
        })
    }
}

/// Where a value sits relative to `scenes[].texts[]` and `scenes[].selects[]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Root,
    Scenes,
    Scene(usize),
    Texts(usize),
    Entry(usize, usize),
    Speaker,
    Lines(usize, usize),
    Line(usize, usize, usize),
    Selects(usize),
    Choice(usize, usize),
    Languages(usize, usize),
    Language(usize, usize, usize),
    Text(Place),
    /// A copy of the text for speech or searches: it may change with the text.
    Copy,
    Other,
}

/// One displayed text and its pool string.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TextRef {
    place: Place,
    string: usize,
    speaker: Option<usize>,
}

struct Scene {
    bytes: Vec<u8>,
    header_len: usize,
    strings_at: usize,
    strings: Vec<String>,
    /// Everything after the string data: the resource tables.
    tail_at: usize,
    texts: Vec<TextRef>,
    /// Strings something other than a text slot refers to.
    shared: HashSet<usize>,
}

struct Walker<'a> {
    bytes: &'a [u8],
    names: Vec<String>,
    string_count: usize,
    visits: usize,
    texts: BTreeMap<Place, TextRef>,
    speakers: HashMap<(usize, usize), usize>,
    shared: HashSet<usize>,
}

impl Walker<'_> {
    fn walk(&mut self, offset: usize, slot: Slot, depth: usize) -> Option<()> {
        self.visits += 1;
        if depth > MAX_DEPTH || self.visits > MAX_VISITS {
            return None;
        }
        let kind = *self.bytes.get(offset)?;
        match kind {
            TYPE_STRING_FIRST..=TYPE_STRING_LAST => {
                let size = usize::from(kind - TYPE_STRING_FIRST) + 1;
                let index = le_uint(self.bytes.get(offset + 1..offset + 1 + size)?);
                if index >= self.string_count {
                    return None;
                }
                match slot {
                    Slot::Text(place) => {
                        self.texts.insert(
                            place,
                            TextRef {
                                place,
                                string: index,
                                speaker: None,
                            },
                        );
                    }
                    Slot::Copy => {}
                    // A speaker name doubles as an object identifier.
                    _ => {
                        self.shared.insert(index);
                    }
                }
            }
            TYPE_LIST => {
                let (offsets, base) = packed_array(self.bytes, offset + 1)?;
                let is_list = |index: usize| {
                    let at = offsets
                        .get(index)
                        .and_then(|child| base.checked_add(*child));
                    at.and_then(|at| self.bytes.get(at)) == Some(&TYPE_LIST)
                };
                let lines_at = if is_list(1) { 1 } else { 2 };
                let lines_are_list = is_list(lines_at);
                for (index, child) in offsets.into_iter().enumerate() {
                    let next = match slot {
                        Slot::Scenes => Slot::Scene(index),
                        Slot::Texts(scene) => Slot::Entry(scene, index),
                        Slot::Entry(scene, text) => match index {
                            0 => {
                                self.note_speaker(base + child, scene, text);
                                Slot::Speaker
                            }
                            _ if index != lines_at => Slot::Other,
                            _ if lines_are_list => Slot::Lines(scene, text),
                            _ => Slot::Text(Place {
                                scene,
                                choice: false,
                                text,
                                line: 0,
                            }),
                        },
                        Slot::Lines(scene, text) => Slot::Line(scene, text, index),
                        Slot::Line(scene, text, line) if index == 1 => Slot::Text(Place {
                            scene,
                            choice: false,
                            text,
                            line,
                        }),
                        Slot::Line(..) if index > 1 => Slot::Copy,
                        Slot::Selects(scene) => Slot::Choice(scene, index),
                        Slot::Languages(scene, choice) => Slot::Language(scene, choice, index),
                        _ => Slot::Other,
                    };
                    self.walk(base.checked_add(child)?, next, depth + 1)?;
                }
            }
            TYPE_OBJECT => {
                let (keys, after_keys) = packed_array(self.bytes, offset + 1)?;
                let (offsets, base) = packed_array(self.bytes, after_keys)?;
                if keys.len() != offsets.len() {
                    return None;
                }
                for (key, child) in keys.into_iter().zip(offsets) {
                    let name = self.names.get(key)?.as_str();
                    let next = match (slot, name) {
                        (Slot::Root, "scenes") => Slot::Scenes,
                        (Slot::Scene(scene), "texts") => Slot::Texts(scene),
                        (Slot::Scene(scene), "selects") => Slot::Selects(scene),
                        (Slot::Choice(scene, text), "language") => Slot::Languages(scene, text),
                        (Slot::Choice(scene, text), "text") => Slot::Text(Place {
                            scene,
                            choice: true,
                            text,
                            line: 0,
                        }),
                        (Slot::Language(scene, text, language), "text") => Slot::Text(Place {
                            scene,
                            choice: true,
                            text,
                            line: language + 1,
                        }),
                        _ => Slot::Other,
                    };
                    self.walk(base.checked_add(child)?, next, depth + 1)?;
                }
            }
            // Numbers, booleans, nulls and resources hold no string.
            _ => {}
        }
        Some(())
    }

    fn note_speaker(&mut self, offset: usize, scene: usize, text: usize) {
        let Some(kind) = self.bytes.get(offset).copied() else {
            return;
        };
        if (TYPE_STRING_FIRST..=TYPE_STRING_LAST).contains(&kind) {
            let size = usize::from(kind - TYPE_STRING_FIRST) + 1;
            if let Some(raw) = self.bytes.get(offset + 1..offset + 1 + size) {
                self.speakers.insert((scene, text), le_uint(raw));
            }
        }
    }
}

/// The strings of a pool. Only a sequential table is supported, where they never
/// need more than the pool: a table that repeats offsets could ask for any amount.
fn pool_strings(
    pool: &[u8],
    offsets: Vec<usize>,
) -> std::result::Result<Vec<String>, &'static str> {
    let mut strings = Vec::with_capacity(offsets.len());
    let mut used = 0;
    for start in offsets {
        let rest = pool.get(start..).ok_or("string outside the pool")?;
        let end = rest.iter().position(|byte| *byte == 0);
        let end = end.ok_or("unterminated string")?;
        used += end + 1;
        if used > pool.len() {
            return Err("string tables are not in the sequential layout");
        }
        let text = std::str::from_utf8(&rest[..end]).map_err(|_| "string is not UTF-8")?;
        strings.push(text.to_owned());
    }
    Ok(strings)
}

impl Scene {
    fn parse(bytes: Vec<u8>, label: &str) -> Result<Self> {
        let bad = |message: &str| parse_err(label, format!("PSB scene: {message}"));
        if !bytes.starts_with(MAGIC) || bytes.len() < 40 {
            return Err(bad("missing PSB header"));
        }
        let u16_at = |offset: usize| u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        let u32_at = |offset: usize| le_uint(&bytes[offset..offset + 4]);
        let (version, encrypted, header_len) = (u16_at(4), u16_at(6), u32_at(8));
        if !(2..=3).contains(&version) || encrypted != 0 {
            return Err(bad("only unencrypted version 2 and 3 files are supported"));
        }
        if header_len < 40 || header_len > bytes.len() || (version == 3 && header_len < 44) {
            return Err(bad("header length does not fit the file"));
        }
        let (names_at, strings_at, data_at) = (u32_at(12), u32_at(16), u32_at(20));
        let (tail_at, root_at) = (u32_at(24), u32_at(36));
        if version == 3 && u32_at(40) != adler32(&bytes[8..40]) as usize {
            return Err(bad("header checksum mismatch"));
        }
        // The rewrite assumes the string tables follow the tree and precede
        // the resource tables.
        if !(names_at < strings_at
            && root_at < strings_at
            && strings_at < data_at
            && data_at <= tail_at
            && tail_at <= u32_at(28)
            && u32_at(28) <= u32_at(32)
            && u32_at(32) <= bytes.len())
        {
            return Err(bad("sections are not in the supported order"));
        }

        let (name_offsets, after) =
            packed_array(&bytes, names_at).ok_or_else(|| bad("key name table"))?;
        let (name_tree, after) =
            packed_array(&bytes, after).ok_or_else(|| bad("key name table"))?;
        let (name_index, _) = packed_array(&bytes, after).ok_or_else(|| bad("key name table"))?;
        let mut names = Vec::with_capacity(name_index.len());
        let mut name_bytes = 0;
        for leaf in name_index {
            let mut reversed = Vec::new();
            let mut node = *name_tree.get(leaf).ok_or_else(|| bad("key name tree"))?;
            while node != 0 {
                let parent = *name_tree.get(node).ok_or_else(|| bad("key name tree"))?;
                let base = *name_offsets
                    .get(parent)
                    .ok_or_else(|| bad("key name tree"))?;
                let byte = node
                    .checked_sub(base)
                    .and_then(|value| u8::try_from(value).ok());
                reversed.push(byte.ok_or_else(|| bad("key name tree"))?);
                if reversed.len() > 1024 {
                    return Err(bad("key name tree does not end"));
                }
                node = parent;
            }
            name_bytes += reversed.len();
            if name_bytes > 16 * 1024 * 1024 {
                return Err(bad("key names are larger than 16 MiB in total"));
            }
            reversed.reverse();
            names.push(String::from_utf8(reversed).map_err(|_| bad("key name is not UTF-8"))?);
        }

        let (string_offsets, offsets_end) =
            packed_array(&bytes, strings_at).ok_or_else(|| bad("string offset table"))?;
        if offsets_end != data_at {
            return Err(bad("string data does not follow its offset table"));
        }
        let strings = pool_strings(&bytes[data_at..tail_at], string_offsets).map_err(bad)?;

        let mut walker = Walker {
            bytes: &bytes,
            names,
            string_count: strings.len(),
            visits: 0,
            texts: BTreeMap::new(),
            speakers: HashMap::new(),
            shared: HashSet::new(),
        };
        walker
            .walk(root_at, Slot::Root, 0)
            .ok_or_else(|| bad("value tree is damaged or too deep"))?;
        let Walker {
            texts,
            speakers,
            shared,
            ..
        } = walker;
        let texts = texts
            .into_values()
            .map(|mut text| {
                let place = text.place;
                if !place.choice {
                    text.speaker = speakers.get(&(place.scene, place.text)).copied();
                }
                text
            })
            .collect();

        let scene = Self {
            header_len,
            strings_at,
            strings,
            tail_at,
            texts,
            shared,
            bytes,
        };
        // Only a layout this code reproduces exactly may ever be rewritten.
        if scene.build()? != scene.bytes {
            return Err(bad("string tables are not in the sequential layout"));
        }
        Ok(scene)
    }

    fn build(&self) -> Result<Vec<u8>> {
        let mut offsets = Vec::with_capacity(self.strings.len());
        let mut pool = Vec::new();
        for text in &self.strings {
            offsets.push(pool.len());
            pool.extend_from_slice(text.as_bytes());
            pool.push(0);
        }
        let mut out = self.bytes[..self.strings_at].to_vec();
        write_packed_array(&offsets, &mut out);
        let data_at = out.len();
        out.extend_from_slice(&pool);
        let tail_at = out.len();
        out.extend_from_slice(&self.bytes[self.tail_at..]);

        let put = |out: &mut Vec<u8>, offset: usize, value: usize| -> Result<()> {
            let value = u32::try_from(value)
                .map_err(|_| LocustError::InjectionError("PSB scene would exceed 4 GiB".into()))?;
            out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            Ok(())
        };
        put(&mut out, 20, data_at)?;
        // The three resource tables move together with the string data.
        for field in [24, 28, 32] {
            let old = le_uint(&self.bytes[field..field + 4]);
            put(&mut out, field, old - self.tail_at + tail_at)?;
        }
        if self.header_len >= 44 {
            let checksum = adler32(&out[8..40]);
            out[40..44].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(out)
    }
}

/// `%150;` style codes: a percent sign, a short argument and a semicolon.
fn control_codes(text: &str) -> Vec<&str> {
    let mut codes = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        let tail = &rest[start..];
        match tail.find(';').filter(|end| *end <= 32) {
            Some(end) => {
                codes.push(&tail[..=end]);
                rest = &tail[end + 1..];
            }
            None => rest = &tail[1..],
        }
    }
    codes.sort_unstable();
    codes
}

type LocatedRow<'a> = (Place, &'a StringEntry);

pub struct KirikiriScnPlugin;

impl KirikiriScnPlugin {
    pub fn new() -> Self {
        Self
    }

    fn is_scene(path: &Path) -> bool {
        let mut head = [0u8; 4];
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("scn"))
            && std::fs::File::open(path)
                .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head))
                .is_ok()
            && head == *MAGIC
    }

    fn scenes_in(dir: &Path) -> Vec<PathBuf> {
        let mut scenes: Vec<_> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && Self::is_scene(path))
            .collect();
        scenes.sort();
        scenes
    }

    /// The selected file, or the scenes of the folder and of its override
    /// folder. Deliberately shallow: scenes are dumped flat.
    fn scene_files(path: &Path) -> Vec<PathBuf> {
        if path.is_file() {
            return Self::is_scene(path)
                .then(|| path.to_path_buf())
                .into_iter()
                .collect();
        }
        let mut scenes = Self::scenes_in(path);
        scenes.extend(Self::scenes_in(&path.join(OVERRIDE_DIR)));
        scenes
    }

    fn root(path: &Path) -> &Path {
        if path.is_dir() {
            path
        } else {
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
        }
    }

    fn relative(root: &Path, file: &Path) -> String {
        file.strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn read_scene(file: &Path) -> Result<Scene> {
        let label = file.display().to_string();
        if std::fs::metadata(file)?.len() > MAX_SCENE_BYTES {
            return Err(parse_err(&label, "PSB scene: larger than 64 MiB"));
        }
        Scene::parse(std::fs::read(file)?, &label)
    }
}

impl Default for KirikiriScnPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatPlugin for KirikiriScnPlugin {
    fn id(&self) -> &str {
        FORMAT_ID
    }

    fn name(&self) -> &str {
        "KiriKiri compiled scenes (PSB .scn)"
    }

    fn description(&self) -> &str {
        "Loose PSB .scn scenario files, as dumped into a game's unencrypted folder"
    }

    fn stability(&self) -> FormatStability {
        FormatStability::Experimental
    }

    fn supported_extensions(&self) -> &[&str] {
        &[".scn"]
    }

    fn supported_modes(&self) -> Vec<OutputMode> {
        vec![OutputMode::Replace]
    }

    fn detect(&self, path: &Path) -> bool {
        !Self::scene_files(path).is_empty()
    }

    fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
        Ok(self.extract_with_diagnostics(path)?.entries)
    }

    fn extract_with_diagnostics(&self, path: &Path) -> Result<Extraction> {
        let root = Self::root(path);
        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        let mut read = 0usize;
        // Every row has its own copy of the speaker's name.
        let mut speakers = DecodeBudget::new(64 * 1024 * 1024);
        let files = Self::scene_files(path);
        for file in &files {
            let relative = Self::relative(root, file);
            let scene = match Self::read_scene(file) {
                Ok(scene) => scene,
                // The other scenes are of use without this one.
                Err(error) if files.len() > 1 => {
                    warnings.push(format!("skipped scene {relative}: {error}"));
                    continue;
                }
                Err(error) => return Err(error),
            };
            read += 1;
            // A repeated line is one pool string: offer it once, at its first
            // use, so that editing one row never changes another.
            let mut offered = HashSet::new();
            for text in &scene.texts {
                let source = &scene.strings[text.string];
                if scene.shared.contains(&text.string)
                    || source.trim().is_empty()
                    || !offered.insert(text.string)
                {
                    continue;
                }
                let mut entry =
                    StringEntry::new(format!("{relative}#{}", text.place), source, file.clone())
                        .with_format_id(FORMAT_ID);
                let tag = if text.place.choice {
                    "choice"
                } else {
                    "dialogue"
                };
                entry.tags = vec![tag.to_string()];
                if let Some(speaker) = text.speaker.map(|index| &scene.strings[index]) {
                    if !speaker.trim().is_empty() {
                        speakers.consume(speaker.len() as u64)?;
                        entry
                            .metadata
                            .insert("speaker".into(), serde_json::json!(speaker));
                    }
                }
                entries.push(entry);
            }
        }
        if read == 0 && !warnings.is_empty() {
            return Err(parse_err(&path.display().to_string(), warnings.join("; ")));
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
        let root = Self::root(path);
        let mut report = InjectionReport {
            skip_reasons: Default::default(),
            files_modified: 0,
            strings_written: 0,
            strings_skipped: 0,
            warnings: Vec::new(),
            files_written: Vec::new(),
        };
        // An id names a line of a scene found here; it never selects a file.
        let files: HashMap<String, PathBuf> = Self::scene_files(path)
            .into_iter()
            .map(|file| (Self::relative(root, &file), file))
            .collect();
        let mut by_file: BTreeMap<&str, Vec<LocatedRow<'_>>> = BTreeMap::new();
        for entry in entries {
            let located = entry.id.rsplit_once('#').and_then(|(file, locator)| {
                let place = Place::parse(locator)?;
                files.contains_key(file).then_some((file, place))
            });
            match located {
                Some((file, place)) => by_file.entry(file).or_default().push((place, entry)),
                None => report.skip("target_missing", 1),
            }
        }

        let mut prepared = Vec::new();
        for (relative, rows) in by_file {
            let file = &files[relative];
            let mut scene = match Self::read_scene(file) {
                Ok(scene) => scene,
                Err(error) => {
                    let warning = format!("scene {relative} was left as it is: {error}");
                    report.warnings.push(warning);
                    report.skip("decode_error", rows.len());
                    continue;
                }
            };
            let slots: HashMap<_, _> = scene
                .texts
                .iter()
                .map(|text| (text.place, text.string))
                .collect();
            // Repeated lines share one pool string: the first translation
            // decides, and a different one for the same string is refused.
            let mut decided: HashMap<usize, &str> = HashMap::new();
            for (place, entry) in rows {
                let Some(translation) = entry.translation.as_deref().filter(|t| !t.is_empty())
                else {
                    report.skip("untranslated", 1);
                    continue;
                };
                let Some(&string) = slots.get(&place).filter(|s| !scene.shared.contains(s)) else {
                    report.skip("target_missing", 1);
                    continue;
                };
                if let Some(previous) = decided.get(&string) {
                    if *previous == translation {
                        report.strings_written += 1;
                    } else {
                        report.skip("conflicting_shared_text", 1);
                    }
                    continue;
                }
                if scene.strings[string] != entry.source {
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
                scene.strings[string] = translation.to_owned();
                decided.insert(string, translation);
                report.strings_written += 1;
            }
            if !decided.is_empty() {
                let rebuilt = scene.build()?;
                // Re-read what will be written before it replaces anything.
                Scene::parse(rebuilt.clone(), &file.display().to_string())?;
                prepared.push((file.clone(), rebuilt));
            }
        }
        for (file, rebuilt) in prepared {
            let temporary = file.with_extension("scn.locust-tmp");
            std::fs::write(&temporary, &rebuilt)?;
            if let Err(error) = std::fs::rename(&temporary, &file) {
                let _ = std::fs::remove_file(&temporary);
                return Err(error.into());
            }
            report.files_written.push(file);
        }
        report.files_modified = report.files_written.len();
        let needs_dll = report.files_written.iter().any(|file| {
            file.strip_prefix(path)
                .unwrap_or(file)
                .iter()
                .any(|part| part.eq_ignore_ascii_case(OVERRIDE_DIR))
        });
        if needs_dll {
            report.warnings.push(
                "KiriKiri does not read the folder unencrypted by itself: a DLL added to the game \
                 does. In a game without that DLL, a patch with these files changes nothing."
                    .into(),
            );
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only PSB writer: no subtree sharing, strings pooled by value.
    #[derive(Clone)]
    enum Value {
        Null,
        Int(u8),
        Str(&'static str),
        List(Vec<Value>),
        Object(Vec<(&'static str, Value)>),
    }

    fn encode(value: &Value, names: &[&str], strings: &mut Vec<String>, out: &mut Vec<u8>) {
        match value {
            Value::Null => out.push(0x01),
            Value::Int(number) => out.extend([0x05, *number]),
            Value::Str(text) => {
                let index = strings
                    .iter()
                    .position(|known| known == text)
                    .unwrap_or_else(|| {
                        strings.push((*text).to_owned());
                        strings.len() - 1
                    });
                out.extend([TYPE_STRING_FIRST, index as u8]);
            }
            Value::List(items) => {
                let mut offsets = Vec::new();
                let mut body = Vec::new();
                for item in items {
                    offsets.push(body.len());
                    encode(item, names, strings, &mut body);
                }
                out.push(TYPE_LIST);
                write_packed_array(&offsets, out);
                out.extend(body);
            }
            Value::Object(fields) => {
                let mut keys = Vec::new();
                let mut offsets = Vec::new();
                let mut body = Vec::new();
                for (key, item) in fields {
                    keys.push(names.iter().position(|name| name == key).unwrap());
                    offsets.push(body.len());
                    encode(item, names, strings, &mut body);
                }
                out.push(TYPE_OBJECT);
                write_packed_array(&keys, out);
                write_packed_array(&offsets, out);
                out.extend(body);
            }
        }
    }

    /// Key names as a trie. Node 0 is the root and nodes 1..=N are the name
    /// leaves; a character node sits at its parent's base plus the byte.
    fn encode_names(names: &[&str]) -> Vec<u8> {
        const FIRST_BASE: usize = 300;
        let mut offsets = vec![0usize; names.len() + 1];
        let mut tree = vec![0usize; names.len() + 1];
        let mut next_base = FIRST_BASE;
        let mut index = Vec::new();
        for (number, name) in names.iter().enumerate() {
            let mut parent = 0usize;
            for byte in name.bytes() {
                if offsets[parent] == 0 {
                    offsets[parent] = next_base;
                    next_base += FIRST_BASE;
                }
                let node = offsets[parent] + usize::from(byte);
                if tree.len() <= node {
                    tree.resize(node + 1, 0);
                    offsets.resize(node + 1, 0);
                }
                tree[node] = parent;
                parent = node;
            }
            tree[number + 1] = parent;
            index.push(number + 1);
        }
        let mut out = Vec::new();
        write_packed_array(&offsets, &mut out);
        write_packed_array(&tree, &mut out);
        write_packed_array(&index, &mut out);
        out
    }

    fn psb(root: &Value) -> Vec<u8> {
        let names = [
            "scenes", "texts", "label", "name", "data", "selects", "text", "language", "target",
        ];
        let mut strings = vec![String::new()];
        let mut tree = Vec::new();
        encode(root, &names, &mut strings, &mut tree);
        let mut out = vec![0u8; 44];
        out[..4].copy_from_slice(MAGIC);
        out[4..6].copy_from_slice(&3u16.to_le_bytes());
        out[8..12].copy_from_slice(&44u32.to_le_bytes());
        let put = |out: &mut Vec<u8>, at: usize, value: usize| {
            out[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
        };
        put(&mut out, 12, 44);
        out.extend(encode_names(&names));
        let root_at = out.len();
        put(&mut out, 36, root_at);
        out.extend(tree);
        let strings_at = out.len();
        put(&mut out, 16, strings_at);
        let mut offsets = Vec::new();
        let mut pool = Vec::new();
        for text in &strings {
            offsets.push(pool.len());
            pool.extend_from_slice(text.as_bytes());
            pool.push(0);
        }
        write_packed_array(&offsets, &mut out);
        let data_at = out.len();
        put(&mut out, 20, data_at);
        out.extend(pool);
        // Empty resource tables: two arrays, then no data.
        let tables_at = out.len();
        put(&mut out, 24, tables_at);
        write_packed_array(&[], &mut out);
        let lengths_at = out.len();
        put(&mut out, 28, lengths_at);
        write_packed_array(&[], &mut out);
        let resources_at = out.len();
        put(&mut out, 32, resources_at);
        let checksum = adler32(&out[8..40]);
        out[40..44].copy_from_slice(&checksum.to_le_bytes());
        out
    }

    fn sample_scene(first_line: &'static str) -> Vec<u8> {
        use Value::{Int, List, Null, Object, Str};
        let text = |speaker: Value, line: &'static str| {
            List(vec![
                speaker,
                List(vec![List(vec![Null, Str(line), Int(8)])]),
                Null,
                // The speaker is also an object identifier further in.
                Object(vec![("data", List(vec![Str("Runa"), Str("character")]))]),
            ])
        };
        psb(&Object(vec![
            ("name", Str("sc_0_pr00.txt")),
            (
                "scenes",
                List(vec![Object(vec![
                    ("label", Str("*sc_0_pr00")),
                    (
                        "texts",
                        List(vec![
                            text(Str("Runa"), first_line),
                            text(Null, "%150;Bang!"),
                            text(Str("Runa"), first_line),
                            // A text that is also used as an identifier.
                            text(Str("Runa"), "character"),
                        ]),
                    ),
                ])]),
            ),
        ]))
    }

    fn game_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let overrides = dir.path().join(OVERRIDE_DIR);
        std::fs::create_dir_all(&overrides).unwrap();
        std::fs::write(
            overrides.join("sc_0_pr00.txt.scn"),
            sample_scene("Wake up."),
        )
        .unwrap();
        std::fs::write(overrides.join("start.ks"), b"*start\n").unwrap();
        std::fs::write(overrides.join("other.scn"), b"not a PSB file").unwrap();
        dir
    }

    fn scene_path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(OVERRIDE_DIR).join("sc_0_pr00.txt.scn")
    }

    /// Regenerates the identity-matrix fixture; run with `--ignored` after
    /// changing the test writer above.
    #[test]
    #[ignore = "writes crates/formats/tests/fixtures/kirikiri_scn_minimal.scn"]
    fn write_identity_matrix_fixture() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kirikiri_scn_minimal.scn");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, sample_scene("Hello, traveler!")).unwrap();
    }

    #[test]
    fn packed_arrays_round_trip_at_every_width() {
        for values in [
            vec![],
            vec![0, 255],
            vec![0, 256, 65535],
            vec![70000],
            vec![0x0100_0000; 300],
        ] {
            let mut out = Vec::new();
            write_packed_array(&values, &mut out);
            assert_eq!(packed_array(&out, 0), Some((values, out.len())));
        }
        assert_eq!(packed_array(&[0x0D, 2, 0x0D, 1], 0), None);
    }

    #[test]
    fn extracts_text_lines_with_speakers_and_skips_shared_strings() {
        let dir = game_dir();
        let plugin = KirikiriScnPlugin::new();
        assert!(plugin.detect(dir.path()));
        assert!(plugin.detect(&scene_path(&dir)));
        let rows: Vec<_> = plugin
            .extract(dir.path())
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    row.source,
                    row.metadata
                        .get("speaker")
                        .and_then(|name| name.as_str())
                        .map(String::from),
                )
            })
            .collect();
        let row = |text: usize, source: &str, speaker: Option<&str>| {
            (
                format!("unencrypted/sc_0_pr00.txt.scn#0:{text}:0"),
                source.to_string(),
                speaker.map(String::from),
            )
        };
        assert_eq!(
            rows,
            [row(0, "Wake up.", Some("Runa")), row(1, "%150;Bang!", None),],
            "a repeated line is offered once; a text that is also an identifier is not offered"
        );
    }

    /// Choices, rows of older games and lines that repeat their text for searches.
    fn scene_with_choices() -> Vec<u8> {
        use Value::{Int, List, Null, Object, Str};
        let language = |text| List(vec![Null, Object(vec![("text", Str(text))])]);
        psb(&Object(vec![(
            "scenes",
            List(vec![Object(vec![
                (
                    "texts",
                    List(vec![
                        List(vec![Str("Runa"), Str("Girl"), Str("Good morning."), Int(3)]),
                        List(vec![Null, Null, Str("The sun is up."), Null]),
                        List(vec![
                            Str("Runa"),
                            Null,
                            List(vec![List(vec![Str("Girl"), Str("Two languages.")])]),
                        ]),
                        List(vec![
                            Null,
                            List(vec![List(vec![
                                Null,
                                Str("Spoken."),
                                Str("Spoken."),
                                Str("spoken"),
                            ])]),
                            // What a voice is called is no text.
                            Str("voice_01"),
                        ]),
                    ]),
                ),
                (
                    "selects",
                    List(vec![
                        Object(vec![("text", Str("Go home")), ("target", Str("*home"))]),
                        Object(vec![
                            ("text", Str("Stay")),
                            ("language", language("Bleiben")),
                            ("target", Str("*stay")),
                        ]),
                        // The game compares this one.
                        Object(vec![("text", Str("*home"))]),
                    ]),
                ),
            ])]),
        )]))
    }

    #[test]
    fn choices_and_older_rows_are_translated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.scn");
        std::fs::write(&path, scene_with_choices()).unwrap();
        let plugin = KirikiriScnPlugin::new();
        let mut rows = plugin.extract(dir.path()).unwrap();
        let offered: Vec<_> = rows
            .iter()
            .map(|row| {
                let speaker = row.metadata.get("speaker").and_then(|name| name.as_str());
                (
                    row.id.as_str(),
                    row.source.as_str(),
                    row.tags[0].as_str(),
                    speaker,
                )
            })
            .collect();
        assert_eq!(
            offered,
            [
                ("a.scn#0:0:0", "Good morning.", "dialogue", Some("Runa")),
                ("a.scn#0:1:0", "The sun is up.", "dialogue", None),
                ("a.scn#0:2:0", "Two languages.", "dialogue", Some("Runa")),
                ("a.scn#0:3:0", "Spoken.", "dialogue", None),
                ("a.scn#0:choice:0:0", "Go home", "choice", None),
                ("a.scn#0:choice:1:0", "Stay", "choice", None),
                ("a.scn#0:choice:1:2", "Bleiben", "choice", None),
            ]
        );
        for row in &mut rows {
            row.translation = Some(format!("{} [es]", row.source));
        }
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!(report.strings_written, 7, "{report:?}");
        let scene = Scene::parse(std::fs::read(&path).unwrap(), "a.scn").unwrap();
        for kept in ["Runa", "Girl", "spoken", "voice_01", "*home", "*stay"] {
            assert!(scene.strings.iter().any(|text| text == kept), "{kept}");
        }
        let again: Vec<_> = plugin.extract(dir.path()).unwrap();
        assert_eq!(again.len(), 7);
        assert!(again.iter().all(|row| row.source.ends_with(" [es]")));
        assert_eq!(again[4].id, "a.scn#0:choice:0:0");
    }

    #[test]
    fn a_damaged_scene_is_named_and_the_others_are_read() {
        let dir = game_dir();
        let damaged = dir.path().join(OVERRIDE_DIR).join("a_bad.scn");
        std::fs::write(&damaged, b"PSB\0 but no scene").unwrap();
        let plugin = KirikiriScnPlugin::new();
        let found = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert_eq!(found.entries.len(), 2);
        assert!(!found.complete, "saved rows of that file must stay");
        assert_eq!(found.warnings.len(), 1);
        assert!(
            found.warnings[0].contains("a_bad.scn"),
            "{:?}",
            found.warnings
        );
        // Its saved rows do not stop the translation of the others either.
        let mut rows = found.entries;
        let mut saved = rows[0].clone();
        saved.id = "unencrypted/a_bad.scn#0:0:0".into();
        rows.push(saved);
        rows[0].translation = Some("Arriba.".into());
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!((report.strings_written, report.files_modified), (1, 1));
        assert_eq!(report.skip_reasons["decode_error"], 1);
        assert!(report
            .warnings
            .iter()
            .any(|text| text.contains("a_bad.scn")));
        assert_eq!(std::fs::read(&damaged).unwrap(), b"PSB\0 but no scene");
        // With nothing readable there is no project to open.
        assert!(plugin.extract_with_diagnostics(&damaged).is_err());
    }

    #[test]
    fn untranslated_injection_leaves_the_scene_byte_identical() {
        let dir = game_dir();
        let plugin = KirikiriScnPlugin::new();
        let rows = plugin.extract(dir.path()).unwrap();
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!((report.strings_written, report.files_modified), (0, 0));
        assert_eq!(
            std::fs::read(scene_path(&dir)).unwrap(),
            sample_scene("Wake up.")
        );
    }

    #[test]
    fn scenes_in_the_unencrypted_folder_need_the_dll_that_reads_it() {
        let dir = game_dir();
        let plugin = KirikiriScnPlugin::new();
        let mut rows = plugin.extract(dir.path()).unwrap();
        rows[0].translation = Some("Arriba.".into());
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!(report.files_modified, 1);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("unencrypted"));

        // A scene outside that folder says nothing about it.
        let loose = tempfile::tempdir().unwrap();
        std::fs::copy(scene_path(&dir), loose.path().join("a.scn")).unwrap();
        let mut rows = plugin.extract(loose.path()).unwrap();
        rows[0].translation = Some("Despierta.".into());
        let report = plugin.inject(loose.path(), &rows).unwrap();
        assert_eq!(report.files_modified, 1);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    #[test]
    fn longer_translations_rebuild_only_the_string_tables() {
        let dir = game_dir();
        let plugin = KirikiriScnPlugin::new();
        let mut rows = plugin.extract(dir.path()).unwrap();
        let long = "¡Despierta de una vez! ".repeat(20);
        rows[0].translation = Some(long.clone());
        rows[1].translation = Some("%150;¡Pum!".into());
        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!((report.strings_written, report.files_modified), (2, 1));
        assert_eq!(report.files_written, [scene_path(&dir)]);

        let before = Scene::parse(sample_scene("Wake up."), "before").unwrap();
        let after = Scene::parse(std::fs::read(scene_path(&dir)).unwrap(), "after").unwrap();
        assert_eq!(
            after.bytes[44..after.strings_at],
            before.bytes[44..before.strings_at],
            "key names and the value tree keep their bytes"
        );
        assert_eq!(after.bytes[after.tail_at..], before.bytes[before.tail_at..]);
        assert_eq!(after.texts, before.texts);
        let changed: Vec<_> = before
            .strings
            .iter()
            .zip(&after.strings)
            .filter(|(old, new)| old != new)
            .map(|(old, new)| (old.as_str(), new.as_str()))
            .collect();
        assert_eq!(
            changed,
            [("Wake up.", long.as_str()), ("%150;Bang!", "%150;¡Pum!")]
        );

        let again: Vec<_> = plugin
            .extract(dir.path())
            .unwrap()
            .into_iter()
            .map(|row| row.source)
            .collect();
        assert_eq!(again, [long.as_str(), "%150;¡Pum!"]);
    }

    #[test]
    fn refuses_changed_codes_conflicting_repeats_and_foreign_rows() {
        let dir = game_dir();
        let plugin = KirikiriScnPlugin::new();
        let mut rows = plugin.extract(dir.path()).unwrap();
        rows[1].translation = Some("Pum sin codigo".into());
        rows[0].translation = Some("Despierta.".into());
        // The same pool string reached through its second use.
        let mut repeat = rows[0].clone();
        repeat.id = "unencrypted/sc_0_pr00.txt.scn#0:2:0".into();
        repeat.translation = Some("Otra version.".into());
        rows.push(repeat);
        let mut shared = rows[0].clone();
        shared.id = "unencrypted/sc_0_pr00.txt.scn#0:3:0".into();
        shared.source = "character".into();
        shared.translation = Some("personaje".into());
        rows.push(shared);
        let mut foreign = rows[0].clone();
        foreign.id = "elsewhere/sc.scn#0:0:0".into();
        rows.push(foreign);

        let report = plugin.inject(dir.path(), &rows).unwrap();
        assert_eq!(report.strings_written, 1, "{report:?}");
        assert_eq!(report.skip_reasons["control_codes_changed"], 1);
        assert_eq!(report.skip_reasons["conflicting_shared_text"], 1);
        assert_eq!(report.skip_reasons["target_missing"], 2);
        let after = Scene::parse(std::fs::read(scene_path(&dir)).unwrap(), "after").unwrap();
        assert!(after.strings.iter().any(|text| text == "character"));
        assert!(after.strings.iter().any(|text| text == "Despierta."));
    }

    /// Every offset may point at the same string, so the table decides how much is copied.
    #[test]
    fn offsets_that_overlap_cannot_multiply_the_strings() {
        let strings = pool_strings(b"\0one\0two\0", vec![0, 1, 5]).unwrap();
        assert_eq!(strings, ["", "one", "two"]);
        assert!(pool_strings(b"one\0", vec![0, 0]).is_err());
        assert!(pool_strings(b"one", vec![0]).is_err());
        assert!(pool_strings(b"one\0", vec![9]).is_err());
    }

    /// Every row stores the name of its speaker, which the file has only once.
    #[test]
    fn a_long_speaker_name_cannot_multiply_the_rows() {
        use Value::{Int, List, Null, Object, Str};
        let speaker: &'static str = Box::leak("a".repeat(1 << 20).into_boxed_str());
        let texts = (0..65).map(|line| {
            let line: &'static str = Box::leak(format!("Line {line}.").into_boxed_str());
            let words = List(vec![List(vec![Null, Str(line), Int(8)])]);
            List(vec![Str(speaker), words, Null])
        });
        let scene = Object(vec![("texts", List(texts.collect()))]);
        let dir = game_dir();
        std::fs::write(
            scene_path(&dir),
            psb(&Object(vec![("scenes", List(vec![scene]))])),
        )
        .unwrap();
        let error = KirikiriScnPlugin::new().extract(dir.path()).unwrap_err();
        assert!(error.to_string().contains("exceeds budget"), "{error}");
    }

    #[test]
    fn rejects_files_it_cannot_reproduce() {
        let good = sample_scene("Wake up.");
        let mut bad_checksum = good.clone();
        bad_checksum[40] ^= 1;
        assert!(Scene::parse(bad_checksum, "x").is_err());
        let mut encrypted = good.clone();
        encrypted[6] = 1;
        assert!(Scene::parse(encrypted, "x").is_err());
        let mut truncated = good;
        truncated.truncate(truncated.len() - 9);
        assert!(Scene::parse(truncated, "x").is_err());
    }

    #[test]
    fn edits_are_written_by_a_second_direct_injection() {
        let dir = game_dir();
        crate::revision::tests::assert_edits_are_written(
            KirikiriScnPlugin::new,
            dir.path(),
            &[["¡Despierta!", "¡Arriba!"], ["%150;¡Pum!", ""]],
        );
    }
}
