//! The type and field declarations of a .NET assembly.
//!
//! Unity games built with Mono ship their compiled scripts as ordinary
//! assemblies. This reads the metadata tables that ECMA-335 describes in
//! partition II (chapters 22 to 25): which classes there are, their base class,
//! and the name, type and attributes of their fields. It never reads code, and
//! every offset in the file is checked before it is used.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::ops::Range;
use std::path::Path;

const MAX_ASSEMBLY_BYTES: u64 = 256 * 1024 * 1024;
/// The longest name that the runtime itself accepts.
const MAX_NAME_BYTES: usize = 1024;
/// About what a name in one of the maps takes besides its letters.
const ENTRY_BYTES: usize = 64;

pub const TYPE_REF: usize = 0x01;
pub const TYPE_DEF: usize = 0x02;
pub const FIELD: usize = 0x04;
const MEMBER_REF: usize = 0x0A;
const ATTRIBUTE: usize = 0x0C;
pub const TYPE_SPEC: usize = 0x1B;
pub const ASSEMBLY_REF: usize = 0x23;
const EXPORTED_TYPE: usize = 0x27;
const NESTED_CLASS: usize = 0x29;

/// The columns of every table up to `NestedClass`. `s`, `g` and `b` are offsets
/// into a heap, a number is a width in bytes, `tNN` is a row of table NN and a
/// name in capitals is a row of one of several tables.
const TABLES: [&str; 0x2A] = [
    "2 s g g g",
    "SCOPE s s",
    "4 s s TYPE t04 t06",
    "t04",
    "2 s b",
    "t06",
    "4 2 2 s b t08",
    "t08",
    "2 2 s",
    "t02 TYPE",
    "PARENT s b",
    "2 CONSTANT b",
    "ATTRIBUTE CONSTRUCTOR b",
    "MARSHAL b",
    "2 SECURITY b",
    "2 4 t02",
    "4 t04",
    "b",
    "t02 t14",
    "t14",
    "2 s TYPE",
    "t02 t17",
    "t17",
    "2 s b",
    "2 t06 SEMANTICS",
    "t02 METHOD METHOD",
    "s",
    "b",
    "2 FORWARDED s t1A",
    "4 t04",
    "4 4",
    "4",
    "4 2 2 2 2 4 b s s",
    "4",
    "4 4 4",
    "2 2 2 2 4 b s s b",
    "4 t23",
    "4 4 4 t23",
    "4 s b",
    "4 4 s s PLACE",
    "4 4 s PLACE",
    "t02 t02",
];

fn column_width(column: &str, heaps: usize, rows: &[usize; 64]) -> usize {
    let heap = |bit: usize| if heaps & bit == 0 { 2 } else { 4 };
    // Two bytes while every table it can point to fits beside the tag.
    let row_of = |tag_bits: usize, tables: &[usize]| {
        let wide = tables.iter().any(|&t| rows[t] >= 1 << (16 - tag_bits));
        if wide {
            4
        } else {
            2
        }
    };
    match column {
        "s" => heap(1),
        "g" => heap(2),
        "b" => heap(4),
        "SCOPE" => row_of(2, &[0x00, 0x01, 0x1A, 0x23]),
        "TYPE" => row_of(2, &[0x01, 0x02, 0x1B]),
        "PARENT" => row_of(3, &[0x01, 0x02, 0x06, 0x1A, 0x1B]),
        "CONSTANT" => row_of(2, &[0x04, 0x08, 0x17]),
        "ATTRIBUTE" => row_of(
            5,
            &[
                0x00, 0x01, 0x02, 0x04, 0x06, 0x08, 0x09, 0x0A, 0x0E, 0x11, 0x14, 0x17, 0x1A, 0x1B,
                0x20, 0x23, 0x26, 0x27, 0x28, 0x2A, 0x2B, 0x2C,
            ],
        ),
        "CONSTRUCTOR" => row_of(3, &[0x06, 0x0A]),
        "MARSHAL" => row_of(1, &[0x04, 0x08]),
        "SECURITY" => row_of(2, &[0x02, 0x06, 0x20]),
        "SEMANTICS" => row_of(1, &[0x14, 0x17]),
        "METHOD" => row_of(1, &[0x06, 0x0A]),
        "FORWARDED" => row_of(1, &[0x04, 0x06]),
        "PLACE" => row_of(2, &[0x23, 0x26, 0x27]),
        table => match table.strip_prefix('t') {
            Some(number) => row_of(0, &[usize::from_str_radix(number, 16).expect("a table")]),
            None => table.parse().expect("a width in bytes"),
        },
    }
}

/// The file is damaged, or is something this module does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreadable;

pub type Read<T> = Result<T, Unreadable>;

/// Namespace and name.
pub type TypeName = (String, String);

/// What an attribute of Unity says about a field.
#[derive(Debug, Clone, Copy)]
enum Mark {
    Serialized,
    ByReference,
}

#[derive(Debug)]
struct Table {
    start: usize,
    rows: usize,
    widths: Vec<usize>,
}

#[derive(Debug)]
pub struct Assembly {
    data: Vec<u8>,
    strings: usize,
    blobs: usize,
    tables: Vec<Table>,
    /// Rows of `TypeDef`, without the types inside other types.
    pub types: HashMap<TypeName, usize>,
    /// Types inside other types, by the row of the outer one.
    pub nested: HashMap<(usize, String), usize>,
    /// Types that now live in another assembly, and the row of that one.
    pub moved: HashMap<TypeName, usize>,
    /// Fields marked `[SerializeField]`.
    pub serialized: HashSet<usize>,
    /// Fields marked `[SerializeReference]`.
    pub by_reference: HashSet<usize>,
}

impl Assembly {
    pub fn open(path: &Path) -> Read<Self> {
        // Opening a pipe or a device could wait for ever.
        if !std::fs::metadata(path).map_err(|_| Unreadable)?.is_file() {
            return Err(Unreadable);
        }
        let file = std::fs::File::open(path).map_err(|_| Unreadable)?;
        let mut data = Vec::new();
        file.take(MAX_ASSEMBLY_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(|_| Unreadable)?;
        if data.len() as u64 > MAX_ASSEMBLY_BYTES {
            return Err(Unreadable);
        }
        Self::parse(data)
    }

    pub fn parse(data: Vec<u8>) -> Read<Self> {
        let mut dll = Assembly {
            data,
            strings: 0,
            blobs: 0,
            tables: Vec::new(),
            types: HashMap::new(),
            nested: HashMap::new(),
            moved: HashMap::new(),
            serialized: HashSet::new(),
            by_reference: HashSet::new(),
        };
        let metadata = dll.metadata_offset()?;
        let mut at = metadata + 16 + dll.number(metadata + 12, 4)?;
        let streams = dll.number(at + 2, 2)?;
        at += 4;
        let (mut strings, mut blobs, mut tables) = (None, None, None);
        for _ in 0..streams {
            let start = metadata + dll.number(at, 4)?;
            let name = dll.text(at + 8)?;
            match name {
                "#Strings" => strings = Some(start),
                "#Blob" => blobs = Some(start),
                "#~" => tables = Some(start),
                _ => {}
            }
            // The name ends with a zero and fills whole words.
            at += 8 + (name.len() / 4 + 1) * 4;
        }
        dll.strings = strings.ok_or(Unreadable)?;
        dll.blobs = blobs.ok_or(Unreadable)?;
        dll.read_tables(tables.ok_or(Unreadable)?)?;
        dll.read_types()?;
        dll.read_field_attributes()?;
        Ok(dll)
    }

    /// PE headers: the sections, then the CLI header (data directory 14).
    fn metadata_offset(&self) -> Read<usize> {
        let pe = self.number(0x3C, 4)?;
        let sections = self.number(pe + 6, 2)?;
        let optional = pe + 24;
        let first_section = optional + self.number(pe + 20, 2)?;
        let is_32_bit = self.number(optional, 2)? == 0x10B;
        let directories = optional + if is_32_bit { 96 } else { 112 };
        let file_offset = |address: usize| -> Read<usize> {
            for section in (0..sections).map(|i| first_section + 40 * i) {
                let start = self.number(section + 12, 4)?;
                let size = self
                    .number(section + 8, 4)?
                    .max(self.number(section + 16, 4)?);
                if (start..start + size).contains(&address) {
                    return Ok(address - start + self.number(section + 20, 4)?);
                }
            }
            Err(Unreadable)
        };
        let cli = file_offset(self.number(directories + 14 * 8, 4)?)?;
        let metadata = file_offset(self.number(cli + 8, 4)?)?;
        if self.data.get(metadata..metadata + 4) != Some(b"BSJB") {
            return Err(Unreadable);
        }
        Ok(metadata)
    }

    fn read_tables(&mut self, start: usize) -> Read<()> {
        let heaps = self.number(start + 6, 1)?;
        let present = self.number(start + 8, 8)?;
        let mut at = start + 24;
        let mut rows = [0usize; 64];
        for (table, count) in rows.iter_mut().enumerate() {
            if (present >> table) & 1 == 1 {
                *count = self.number(at, 4)?;
                at += 4;
            }
        }
        for (columns, count) in TABLES.iter().zip(rows) {
            let widths: Vec<usize> = columns
                .split(' ')
                .map(|column| column_width(column, heaps, &rows))
                .collect();
            let end = at + count * widths.iter().sum::<usize>();
            if end > self.data.len() {
                return Err(Unreadable);
            }
            self.tables.push(Table {
                start: at,
                rows: count,
                widths,
            });
            at = end;
        }
        Ok(())
    }

    fn read_types(&mut self) -> Read<()> {
        // A type is inside one other type at most.
        if self.rows(NESTED_CLASS) > self.rows(TYPE_DEF) {
            return Err(Unreadable);
        }
        // In a damaged file, every row can point into the same long name.
        let mut room = 4 * self.data.len();
        let mut owned = |namespace: &str, name: &str| -> Read<TypeName> {
            let left = room.checked_sub(ENTRY_BYTES + namespace.len() + name.len());
            room = left.ok_or(Unreadable)?;
            Ok((namespace.to_owned(), name.to_owned()))
        };
        let (mut types, mut nested) = (HashMap::new(), HashMap::new());
        let mut moved = HashMap::new();
        for row in 1..=self.rows(TYPE_DEF) {
            // Visibility 2 and above: a type inside another one.
            if self.cell(TYPE_DEF, row, 0)? & 7 < 2 {
                let (namespace, name) = self.type_name(TYPE_DEF, row)?;
                types.insert(owned(namespace, name)?, row);
            }
        }
        for row in 1..=self.rows(NESTED_CLASS) {
            let inner = self.cell(NESTED_CLASS, row, 0)?;
            let (_, name) = owned("", self.string(TYPE_DEF, inner, 1)?)?;
            nested.insert((self.cell(NESTED_CLASS, row, 1)?, name), inner);
        }
        for row in 1..=self.rows(EXPORTED_TYPE) {
            let place = self.cell(EXPORTED_TYPE, row, 4)?;
            if place & 3 == 1 {
                let name = self.string(EXPORTED_TYPE, row, 2)?;
                let key = owned(self.string(EXPORTED_TYPE, row, 3)?, name)?;
                self.string(ASSEMBLY_REF, place >> 2, 6)?;
                moved.insert(key, place >> 2);
            }
        }
        (self.types, self.nested, self.moved) = (types, nested, moved);
        Ok(())
    }

    fn read_field_attributes(&mut self) -> Read<()> {
        let (mut serialized, mut by_reference) = (HashSet::new(), HashSet::new());
        // Many fields share few attributes: look up each constructor once.
        let mut known = HashMap::new();
        for row in 1..=self.rows(ATTRIBUTE) {
            let parent = self.cell(ATTRIBUTE, row, 0)?;
            if parent & 31 != 1 {
                continue; // not on a field
            }
            let constructor = self.cell(ATTRIBUTE, row, 1)?;
            let mark = match known.get(&constructor) {
                Some(&mark) => mark,
                None => {
                    let mark = self.mark(constructor)?;
                    known.insert(constructor, mark);
                    mark
                }
            };
            match mark {
                Some(Mark::Serialized) => serialized.insert(parent >> 5),
                Some(Mark::ByReference) => by_reference.insert(parent >> 5),
                None => continue,
            };
        }
        (self.serialized, self.by_reference) = (serialized, by_reference);
        Ok(())
    }

    fn mark(&self, constructor: usize) -> Read<Option<Mark>> {
        let class = match constructor & 7 {
            2 => self.type_name(TYPE_DEF, self.class_of_method(constructor >> 3)?)?,
            3 => {
                let class = self.cell(MEMBER_REF, constructor >> 3, 0)?;
                if class & 7 != 1 {
                    return Ok(None);
                }
                self.type_name(TYPE_REF, class >> 3)?
            }
            _ => return Ok(None),
        };
        Ok(match class {
            ("UnityEngine", "SerializeField") => Some(Mark::Serialized),
            ("UnityEngine", "SerializeReference") => Some(Mark::ByReference),
            _ => None,
        })
    }

    /// Each class owns the methods from its first one to that of the next class.
    fn class_of_method(&self, method: usize) -> Read<usize> {
        let (mut low, mut high) = (1, self.rows(TYPE_DEF) + 1);
        while low + 1 < high {
            let middle = (low + high) / 2;
            if self.cell(TYPE_DEF, middle, 5)? <= method {
                low = middle;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    fn number(&self, at: usize, width: usize) -> Read<usize> {
        let end = at.checked_add(width).ok_or(Unreadable)?;
        let bytes = self.data.get(at..end).ok_or(Unreadable)?;
        let mut number = 0u64;
        for &byte in bytes.iter().rev() {
            number = (number << 8) | u64::from(byte);
        }
        usize::try_from(number).map_err(|_| Unreadable)
    }

    fn text(&self, at: usize) -> Read<&str> {
        let rest = self.data.get(at..).ok_or(Unreadable)?;
        let mut bytes = rest.iter().take(MAX_NAME_BYTES);
        let end = bytes.position(|&b| b == 0).ok_or(Unreadable)?;
        std::str::from_utf8(&rest[..end]).map_err(|_| Unreadable)
    }

    pub fn rows(&self, table: usize) -> usize {
        self.tables[table].rows
    }

    /// One cell; rows are numbered from 1.
    pub fn cell(&self, table: usize, row: usize, column: usize) -> Read<usize> {
        let table = &self.tables[table];
        if row == 0 || row > table.rows {
            return Err(Unreadable);
        }
        let size: usize = table.widths.iter().sum();
        let before: usize = table.widths[..column].iter().sum();
        let at = table.start + (row - 1) * size + before;
        self.number(at, table.widths[column])
    }

    pub fn string(&self, table: usize, row: usize, column: usize) -> Read<&str> {
        self.text(self.strings + self.cell(table, row, column)?)
    }

    /// Namespace and name of a row of `TypeRef` or `TypeDef`.
    pub fn type_name(&self, table: usize, row: usize) -> Read<(&str, &str)> {
        Ok((self.string(table, row, 2)?, self.string(table, row, 1)?))
    }

    /// The bytes that describe the type of a field or a `TypeSpec`.
    pub fn signature(&self, table: usize, row: usize, column: usize) -> Read<&[u8]> {
        let start = self.blobs + self.cell(table, row, column)?;
        let mut rest = self.data.get(start..).ok_or(Unreadable)?;
        let size = take_number(&mut rest)?;
        rest.get(..size).ok_or(Unreadable)
    }

    /// The rows of `Field` that belong to a class, in declaration order.
    pub fn fields(&self, class: usize) -> Read<Range<usize>> {
        let after_last = self.rows(FIELD) + 1;
        let start = self.cell(TYPE_DEF, class, 4)?;
        let end = if class < self.rows(TYPE_DEF) {
            self.cell(TYPE_DEF, class + 1, 4)?
        } else {
            after_last
        };
        if start > end || end > after_last {
            return Err(Unreadable);
        }
        Ok(start..end)
    }
}

pub fn take_byte(signature: &mut &[u8]) -> Read<usize> {
    let (&first, rest) = signature.split_first().ok_or(Unreadable)?;
    *signature = rest;
    Ok(first.into())
}

/// A number of one, two or four bytes, as its first bits tell.
pub fn take_number(signature: &mut &[u8]) -> Read<usize> {
    let first = take_byte(signature)?;
    let (mut number, more) = match first {
        0..=0x7F => (first, 0),
        0x80..=0xBF => (first & 0x3F, 1),
        0xC0..=0xDF => (first & 0x1F, 3),
        _ => return Err(Unreadable),
    };
    for _ in 0..more {
        number = (number << 8) | take_byte(signature)?;
    }
    Ok(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &[u8] = include_bytes!("../tests/fixtures/unity-scripts/Unity.TextMeshPro.dll");
    const SCRIPTS: &[u8] = include_bytes!("../tests/fixtures/unity-scripts/Assembly-CSharp.dll");
    const ENGINE: &[u8] =
        include_bytes!("../tests/fixtures/unity-scripts/UnityEngine.CoreModule.dll");

    fn class(dll: &Assembly, namespace: &str, name: &str) -> usize {
        dll.types[&(namespace.to_owned(), name.to_owned())]
    }

    #[test]
    fn classes_fields_and_attributes_are_read_in_order() {
        let dll = Assembly::parse(TEXT.to_vec()).unwrap();
        let text = class(&dll, "TMPro", "TMP_Text");
        let fields: Vec<_> = dll
            .fields(text)
            .unwrap()
            .map(|f| {
                let name = dll.string(FIELD, f, 1).unwrap();
                (name, dll.serialized.contains(&f))
            })
            .collect();
        assert_eq!(
            fields,
            [
                ("m_text", true),
                ("m_isRightToLeft", true),
                ("m_fontAsset", true),
                ("m_unsaved", false)
            ]
        );
        // The base class is in the other assembly.
        let base = dll.cell(TYPE_DEF, text, 3).unwrap();
        assert_eq!(base & 3, 1);
        assert_eq!(
            dll.type_name(TYPE_REF, base >> 2).unwrap(),
            ("UnityEngine", "MonoBehaviour")
        );
        // A string: the mark of a field, then its type.
        let label = dll.fields(text).unwrap().start;
        assert_eq!(dll.signature(FIELD, label, 2).unwrap(), [0x06, 0x0E]);

        let dll = Assembly::parse(SCRIPTS.to_vec()).unwrap();
        let graph = dll.fields(class(&dll, "", "Graph")).unwrap();
        let by_reference: Vec<_> = graph.filter(|f| dll.by_reference.contains(f)).collect();
        assert_eq!(by_reference.len(), 1);
        assert_eq!(dll.string(FIELD, by_reference[0], 1).unwrap(), "goal");
    }

    /// Unity's own assembly declares the attribute that it uses.
    #[test]
    fn attributes_of_the_same_assembly_are_recognized() {
        let dll = Assembly::parse(ENGINE.to_vec()).unwrap();
        let event = class(&dll, "UnityEngine.Events", "UnityEvent");
        let calls = dll.fields(event).unwrap().start;
        assert!(dll.serialized.contains(&calls));
    }

    #[test]
    fn types_inside_others_and_moved_types_are_known() {
        let dll = Assembly::parse(SCRIPTS.to_vec()).unwrap();
        let journal = class(&dll, "", "Journal");
        let page = dll.nested[&(journal, "Page".to_owned())];
        let text = dll.fields(page).unwrap().start;
        assert_eq!(dll.string(FIELD, text, 1).unwrap(), "text");
        assert!(!dll.types.contains_key(&(String::new(), "Page".into())));
        let vector = ("UnityEngine".to_owned(), "Vector2".to_owned());
        let place = dll.string(ASSEMBLY_REF, dll.moved[&vector], 6).unwrap();
        assert_eq!(place, "UnityEngine.CoreModule");
    }

    /// Assemblies such as `netstandard.dll` hold little more than moved types.
    #[test]
    fn an_assembly_of_moved_types_is_read() {
        let mut data = b"\0System\0System.Runtime\0".to_vec();
        let names: Vec<usize> = (0..2400)
            .map(|row| {
                let at = data.len();
                data.extend(format!("Type{row:016}\0").bytes());
                at
            })
            .collect();
        let mut tables: Vec<Table> = (0..TABLES.len())
            .map(|_| Table {
                start: 0,
                rows: 0,
                widths: vec![2],
            })
            .collect();
        tables[ASSEMBLY_REF] = Table {
            start: data.len(),
            rows: 1,
            widths: vec![2; 7],
        };
        data.extend([0; 12]);
        data.extend(8u16.to_le_bytes());
        tables[EXPORTED_TYPE] = Table {
            start: data.len(),
            rows: names.len(),
            widths: vec![4, 4, 2, 2, 2],
        };
        for name in &names {
            data.extend([0; 8]);
            for cell in [*name as u16, 1, (1 << 2) | 1] {
                data.extend(cell.to_le_bytes());
            }
        }
        let mut dll = Assembly {
            data,
            strings: 0,
            blobs: 0,
            tables,
            types: HashMap::new(),
            nested: HashMap::new(),
            moved: HashMap::new(),
            serialized: HashSet::new(),
            by_reference: HashSet::new(),
        };
        assert_eq!(dll.read_types(), Ok(()));
        assert_eq!(dll.moved.len(), names.len());
    }

    /// Every row can be tiny and still cost an entry in memory.
    #[test]
    fn the_names_of_a_crafted_file_are_bounded_by_its_size() {
        let row_bytes = 4 + 2 + 2 + 2 + 2 + 2;
        let rows: usize = 60_000;
        let dll = |types: usize| {
            // One empty name for every class: the letters cost nothing.
            let data = vec![0u8; 64 + types * row_bytes];
            let widths = vec![4, 2, 2, 2, 2, 2];
            let empty = |widths: Vec<usize>, rows| Table {
                start: 64,
                rows,
                widths,
            };
            let mut tables: Vec<Table> = (0..TABLES.len()).map(|_| empty(vec![2], 0)).collect();
            tables[TYPE_DEF] = empty(widths, types);
            Assembly {
                data,
                strings: 0,
                blobs: 0,
                tables,
                types: HashMap::new(),
                nested: HashMap::new(),
                moved: HashMap::new(),
                serialized: HashSet::new(),
                by_reference: HashSet::new(),
            }
        };
        assert_eq!(dll(1).read_types(), Ok(()));
        assert_eq!(dll(rows).read_types(), Err(Unreadable));
        // More types inside others than there are types.
        let mut damaged = dll(1);
        damaged.tables[NESTED_CLASS].rows = 2;
        assert_eq!(damaged.read_types(), Err(Unreadable));
    }

    #[test]
    fn a_class_never_has_fields_that_do_not_exist() {
        let mut dll = Assembly::parse(TEXT.to_vec()).unwrap();
        let text = class(&dll, "TMPro", "TMP_Text");
        let table = &dll.tables[TYPE_DEF];
        let row = table.start + text * table.widths.iter().sum::<usize>();
        let at = row + table.widths[..4].iter().sum::<usize>();
        let last = dll.rows(FIELD) as u8 + 1;
        dll.data[at] = last;
        assert_eq!(dll.fields(text).unwrap().end, last as usize);
        dll.data[at] = last + 1;
        assert_eq!(dll.fields(text), Err(Unreadable));
        dll.data[at] = 0;
        assert_eq!(dll.fields(text), Err(Unreadable));
    }

    #[test]
    fn numbers_take_one_two_or_four_bytes() {
        assert_eq!(take_number(&mut &[0xE0, 0, 0, 1][..]), Err(Unreadable));
        let mut bytes: &[u8] = &[0x03, 0x80, 0x80, 0xC0, 0x00, 0x40, 0x00, 0x81];
        assert_eq!(take_number(&mut bytes), Ok(3));
        assert_eq!(take_number(&mut bytes), Ok(0x80));
        assert_eq!(take_number(&mut bytes), Ok(0x4000));
        assert_eq!(take_number(&mut bytes), Err(Unreadable));
    }

    #[test]
    fn damaged_files_are_refused_without_a_panic() {
        for size in 0..SCRIPTS.len() {
            let _ = Assembly::parse(SCRIPTS[..size].to_vec());
        }
        assert!(Assembly::parse(SCRIPTS[..SCRIPTS.len() / 2].to_vec()).is_err());
        assert!(Assembly::parse(b"not an assembly".to_vec()).is_err());
        // No name of a class or a field is this long.
        let mut damaged = SCRIPTS.to_vec();
        let name = SCRIPTS.windows(8).position(|w| w == b"PerkBook").unwrap();
        let end = damaged.len().min(name + 2 * MAX_NAME_BYTES);
        damaged[name..end].fill(b'a');
        assert!(Assembly::parse(damaged).is_err());
        // Every byte in turn with all its bits set.
        for at in 0..SCRIPTS.len() {
            let mut damaged = SCRIPTS.to_vec();
            damaged[at] = 0xFF;
            if let Ok(dll) = Assembly::parse(damaged) {
                for class in 1..=dll.rows(TYPE_DEF) {
                    for field in dll.fields(class).unwrap_or(0..0).take(100) {
                        let _ = dll.signature(FIELD, field, 2);
                    }
                }
            }
        }
    }
}
