use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use locust_core::backup::RevisionOriginal;
use locust_core::error::{LocustError, Result};
use locust_core::extraction::{Extraction, FormatPlugin, InjectionReport};
use locust_core::models::{OutputMode, StringEntry};

use crate::discovery::find_capital_data_dir;
use crate::rgss_vocab;
use crate::rpgmaker_mv::{display_width, rewrap_row, MIN_WIDTH};

// ─── Ruby Marshal parser/writer ────────────────────────────────────────────

/// Marshal is a graph, not a JSON-like tree. Parsed definitions have stable IDs;
/// wire indices are assigned afresh on each write. Wrappers do not occupy slots.
/// The original syntax tree retains definitions removed by message splices, so a
/// surviving link can emit its target at its new first occurrence (including cycles).
#[derive(Clone, Debug)]
pub enum MarshalValue {
    Nil,
    Bool(bool),
    Int(i64),
    EncodedInt {
        value: Box<MarshalValue>,
        original: i64,
        bytes: Vec<u8>,
    },
    Str(String),
    Symbol(String),
    Array(Vec<MarshalValue>),
    Hash(Vec<(MarshalValue, MarshalValue)>),
    // Kept for callers constructing fixtures. Parsed records use OrderedObject.
    Object {
        class: String,
        ivars: HashMap<String, MarshalValue>,
    },
    UserDefined {
        class: String,
        data: Vec<u8>,
    },
    Unsupported,
    Document {
        root: Box<MarshalValue>,
        original: Arc<MarshalValue>,
    },
    Definition {
        id: usize,
        symbol: bool,
        value: Box<MarshalValue>,
    },
    Link(usize),
    SymbolLink {
        id: usize,
        name: Vec<u8>,
    },
    BinaryString(Vec<u8>),
    BinarySymbol(Vec<u8>),
    // Retain the exact spelling, including Ruby 1.8's binary mantissa suffix.
    Float(Vec<u8>),
    Bignum {
        sign: u8,
        words: Vec<u8>,
    },
    HashDefault {
        pairs: Vec<(MarshalValue, MarshalValue)>,
        default: Box<MarshalValue>,
    },
    OrderedObject {
        kind: u8,
        class: Box<MarshalValue>,
        ivars: Vec<(MarshalValue, MarshalValue)>,
    },
    Ivar {
        value: Box<MarshalValue>,
        ivars: Vec<(MarshalValue, MarshalValue)>,
    },
    Named {
        kind: u8,
        class: Box<MarshalValue>,
        value: Box<MarshalValue>,
    },
    Regexp {
        source: Vec<u8>,
        flags: u8,
    },
    ClassRef {
        kind: u8,
        name: Vec<u8>,
    },
}

fn marshal_error(message: impl Into<String>) -> LocustError {
    LocustError::ParseError {
        file: String::new(),
        message: message.into(),
    }
}

type DefinitionKey = (bool, usize);

impl MarshalValue {
    pub fn parse(bytes: &[u8]) -> Result<MarshalValue> {
        if !bytes.starts_with(&[4, 8]) {
            return Err(marshal_error("invalid Ruby Marshal header"));
        }
        let mut reader = MarshalReader::new(&bytes[2..]);
        let root = reader.read_value(false)?;
        if reader.pos != reader.data.len() {
            return Err(marshal_error("trailing Ruby Marshal data"));
        }
        if reader.objects == 0 && reader.symbols.is_empty() {
            return Ok(root);
        }
        Ok(Self::Document {
            original: Arc::new(root.clone()),
            root: Box::new(root),
        })
    }

    /// Transparent access to the payload, without dropping its wire metadata.
    pub fn value(&self) -> &Self {
        match self {
            Self::Document { root, .. } => root.value(),
            Self::Definition { value, .. }
            | Self::Ivar { value, .. }
            | Self::EncodedInt { value, .. } => value.value(),
            Self::Named {
                kind: b'C' | b'e',
                value,
                ..
            } => value.value(),
            _ => self,
        }
    }

    pub fn value_mut(&mut self) -> &mut Self {
        match self {
            Self::Document { root, .. } => root.value_mut(),
            Self::Definition { value, .. }
            | Self::Ivar { value, .. }
            | Self::EncodedInt { value, .. } => value.value_mut(),
            Self::Named {
                kind: b'C' | b'e',
                value,
                ..
            } => value.value_mut(),
            _ => self,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self.value() {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[MarshalValue]> {
        match self.value() {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    fn symbol_bytes(&self) -> Option<&[u8]> {
        match self.value() {
            Self::Symbol(s) => Some(s.as_bytes()),
            Self::BinarySymbol(s) | Self::SymbolLink { name: s, .. } => Some(s),
            _ => None,
        }
    }

    pub fn get_ivar(&self, name: &str) -> Option<&MarshalValue> {
        let value = match self.value() {
            Self::Object { ivars, .. } => ivars.get(name),
            Self::OrderedObject { ivars, .. } => ivars
                .iter()
                .find(|(k, _)| k.symbol_bytes() == Some(name.as_bytes()))
                .map(|(_, v)| v),
            _ => None,
        };
        value.map(Self::value)
    }

    pub fn get_ivar_mut(&mut self, name: &str) -> Option<&mut MarshalValue> {
        let value = match self.value_mut() {
            Self::Object { ivars, .. } => ivars.get_mut(name),
            Self::OrderedObject { ivars, .. } => ivars
                .iter_mut()
                .find(|(k, _)| k.symbol_bytes() == Some(name.as_bytes()))
                .map(|(_, v)| v),
            _ => None,
        };
        value.map(Self::value_mut)
    }

    /// Fallible serialization is used by injection: no unsupported value can
    /// become nil, and an unresolved graph edge prevents the entire file write.
    pub fn try_serialize(&self) -> Result<Vec<u8>> {
        let mut writer = MarshalWriter::new();
        if let Self::Document { original, .. } = self {
            writer.index(original);
        }
        writer.index(self);
        writer.write_header();
        writer.write_value(self, None, false)?;
        Ok(writer.buf)
    }

    fn children<'v>(&'v self, visit: &mut impl FnMut(&'v Self)) {
        match self {
            Self::Document { root, .. } => visit(root),
            Self::Definition { value, .. } | Self::EncodedInt { value, .. } => visit(value),
            Self::Array(a) => a.iter().for_each(visit),
            Self::Hash(pairs) => {
                for (k, v) in pairs {
                    visit(k);
                    visit(v);
                }
            }
            Self::HashDefault { pairs, default } => {
                for (k, v) in pairs {
                    visit(k);
                    visit(v);
                }
                visit(default);
            }
            Self::Object { ivars, .. } => ivars.values().for_each(visit),
            Self::OrderedObject { class, ivars, .. } => {
                visit(class);
                for (k, v) in ivars {
                    visit(k);
                    visit(v);
                }
            }
            Self::Ivar { value, ivars } => {
                visit(value);
                for (k, v) in ivars {
                    visit(k);
                    visit(v);
                }
            }
            Self::Named { class, value, .. } => {
                visit(class);
                visit(value);
            }
            _ => {}
        }
    }

    fn children_mut(&mut self, visit: &mut impl FnMut(&mut Self)) {
        match self {
            Self::Document { root, .. } => visit(root),
            Self::Definition { value, .. } | Self::EncodedInt { value, .. } => visit(value),
            Self::Array(a) => a.iter_mut().for_each(visit),
            Self::Hash(pairs) => {
                for (k, v) in pairs {
                    visit(k);
                    visit(v);
                }
            }
            Self::HashDefault { pairs, default } => {
                for (k, v) in pairs {
                    visit(k);
                    visit(v);
                }
                visit(default);
            }
            Self::Object { ivars, .. } => ivars.values_mut().for_each(visit),
            Self::OrderedObject { class, ivars, .. } => {
                visit(class);
                for (k, v) in ivars {
                    visit(k);
                    visit(v);
                }
            }
            Self::Ivar { value, ivars } => {
                visit(value);
                for (k, v) in ivars {
                    visit(k);
                    visit(v);
                }
            }
            Self::Named { class, value, .. } => {
                visit(class);
                visit(value);
            }
            _ => {}
        }
    }

    fn next_object_id(&self) -> usize {
        let mut next = match self {
            Self::Definition {
                id, symbol: false, ..
            } => id + 1,
            _ => 0,
        };
        self.children(&mut |child| next = next.max(child.next_object_id()));
        next
    }

    /// New 401 commands are distinct objects. Remap their internal links too;
    /// symbol identities continue to belong to the document's symbol table.
    fn fresh_clone(&self, next: &mut usize) -> Self {
        fn allocate(v: &MarshalValue, next: &mut usize, ids: &mut HashMap<usize, usize>) {
            if let MarshalValue::Definition {
                id, symbol: false, ..
            } = v
            {
                ids.entry(*id).or_insert_with(|| {
                    let id = *next;
                    *next += 1;
                    id
                });
            }
            v.children(&mut |child| allocate(child, next, ids));
        }
        fn remap(v: &mut MarshalValue, ids: &HashMap<usize, usize>) {
            match v {
                MarshalValue::Definition {
                    id, symbol: false, ..
                }
                | MarshalValue::Link(id) => {
                    if let Some(new) = ids.get(id) {
                        *id = *new;
                    }
                }
                _ => {}
            }
            v.children_mut(&mut |child| remap(child, ids));
        }
        let mut ids = HashMap::new();
        allocate(self, next, &mut ids);
        let mut copy = self.clone();
        remap(&mut copy, &ids);
        copy
    }
}

struct MarshalReader<'a> {
    data: &'a [u8],
    pos: usize,
    symbols: Vec<Vec<u8>>,
    /// Bytes copied for symbol links.
    linked: usize,
    objects: usize,
    depth: usize,
}

/// A link takes two bytes and copies its symbol, so a small file could ask for any
/// amount of memory. Real files stay far below this.
const MAX_LINKED_SYMBOL_BYTES: usize = 64 * 1024 * 1024;

impl<'a> MarshalReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            symbols: Vec::new(),
            linked: 0,
            objects: 0,
            depth: 0,
        }
    }

    fn read_byte(&mut self) -> Result<u8> {
        let byte = *self
            .data
            .get(self.pos)
            .ok_or_else(|| marshal_error("unexpected end of marshal data"))?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.data.len() - self.pos {
            return Err(marshal_error("unexpected end of marshal data"));
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_packed_int(&mut self) -> Result<i64> {
        let c = self.read_byte()? as i8;
        match c {
            0 => Ok(0),
            1..=4 | -4..=-1 => {
                let mut val = if c < 0 { -1i64 } else { 0i64 };
                for i in 0..c.unsigned_abs() {
                    val = (val & !(0xffi64 << (8 * i))) | ((self.read_byte()? as i64) << (8 * i));
                }
                Ok(val)
            }
            5..=127 => Ok(c as i64 - 5),
            _ => Ok(c as i64 + 5),
        }
    }

    fn count(&mut self, minimum_bytes: usize) -> Result<usize> {
        let n = usize::try_from(self.read_packed_int()?)
            .map_err(|_| marshal_error("negative Marshal length"))?;
        if n > (self.data.len() - self.pos) / minimum_bytes {
            return Err(marshal_error("Marshal length exceeds remaining input"));
        }
        Ok(n)
    }

    fn blob(&mut self) -> Result<Vec<u8>> {
        let count = self.count(1)?;
        Ok(self.read_bytes(count)?.to_vec())
    }

    fn register(&mut self) -> usize {
        let id = self.objects;
        self.objects += 1;
        id
    }

    fn definition(id: usize, symbol: bool, value: MarshalValue) -> MarshalValue {
        MarshalValue::Definition {
            id,
            symbol,
            value: Box::new(value),
        }
    }

    // Put wrappers INSIDE the definition, so a moved first occurrence keeps them.
    fn wrap(
        value: MarshalValue,
        wrapper: impl FnOnce(MarshalValue) -> MarshalValue,
    ) -> MarshalValue {
        match value {
            MarshalValue::Definition { id, symbol, value } => {
                Self::definition(id, symbol, wrapper(*value))
            }
            value => wrapper(value),
        }
    }

    /// The room to reserve for `count` values. A damaged count can be as large as the
    /// file, at every level of nesting.
    fn room(count: usize) -> usize {
        count.min(1024)
    }

    fn symbol(&mut self) -> Result<MarshalValue> {
        let value = self.read_value(false)?;
        if value.symbol_bytes().is_none() {
            return Err(marshal_error("expected Marshal symbol"));
        }
        Ok(value)
    }

    fn ivars(&mut self) -> Result<Vec<(MarshalValue, MarshalValue)>> {
        let count = self.count(2)?;
        let mut fields = Vec::with_capacity(Self::room(count));
        for _ in 0..count {
            fields.push((self.symbol()?, self.read_value(false)?));
        }
        Ok(fields)
    }

    fn read_value(&mut self, in_ivar: bool) -> Result<MarshalValue> {
        if self.depth >= 128 {
            return Err(marshal_error("Marshal nesting limit exceeded"));
        }
        self.depth += 1;
        let result = self.read_value_inner(in_ivar);
        self.depth -= 1;
        result
    }

    fn read_value_inner(&mut self, in_ivar: bool) -> Result<MarshalValue> {
        use MarshalValue as V;
        let tag = self.read_byte()?;
        let value = match tag {
            b'0' => V::Nil,
            b'T' => V::Bool(true),
            b'F' => V::Bool(false),
            b'i' => {
                let start = self.pos;
                let original = self.read_packed_int()?;
                let bytes = &self.data[start..self.pos];
                let mut canonical = MarshalWriter::new();
                canonical.write_packed_int(original);
                if canonical.buf == bytes {
                    V::Int(original)
                } else {
                    V::EncodedInt {
                        value: Box::new(V::Int(original)),
                        original,
                        bytes: bytes.to_vec(),
                    }
                }
            }
            b':' => {
                let bytes = self.blob()?;
                let id = self.symbols.len();
                self.symbols.push(bytes.clone());
                let symbol = match String::from_utf8(bytes) {
                    Ok(s) => V::Symbol(s),
                    Err(e) => V::BinarySymbol(e.into_bytes()),
                };
                Self::definition(id, true, symbol)
            }
            b';' => {
                let id = usize::try_from(self.read_packed_int()?)
                    .map_err(|_| marshal_error("negative symbol link"))?;
                let name = self
                    .symbols
                    .get(id)
                    .ok_or_else(|| marshal_error(format!("invalid symbol link: {id}")))?;
                self.linked += name.len();
                if self.linked > MAX_LINKED_SYMBOL_BYTES {
                    return Err(marshal_error("symbol links expand to more than 64 MiB"));
                }
                let name = name.clone();
                V::SymbolLink { id, name }
            }
            b'@' => {
                let id = usize::try_from(self.read_packed_int()?)
                    .map_err(|_| marshal_error("negative object link"))?;
                if id >= self.objects {
                    return Err(marshal_error(format!("invalid object link: {id}")));
                }
                V::Link(id)
            }
            b'I' => {
                let value = self.read_value(true)?;
                let late = matches!(value, V::Named { kind: b'u', .. });
                let ivars = self.ivars()?;
                let wrapped = Self::wrap(value, |value| V::Ivar {
                    value: Box::new(value),
                    ivars,
                });
                if late {
                    Self::definition(self.register(), false, wrapped)
                } else {
                    wrapped
                }
            }
            b'C' | b'e' => {
                let class = Box::new(self.symbol()?);
                let value = self.read_value(false)?;
                Self::wrap(value, |value| V::Named {
                    kind: tag,
                    class,
                    value: Box::new(value),
                })
            }
            b'o' | b'S' => {
                let id = self.register();
                let class = Box::new(self.symbol()?);
                let ivars = self.ivars()?;
                Self::definition(
                    id,
                    false,
                    V::OrderedObject {
                        kind: tag,
                        class,
                        ivars,
                    },
                )
            }
            b'U' | b'd' | b'u' => {
                let class = Box::new(self.symbol()?);
                let id = if tag != b'u' {
                    Some(self.register())
                } else {
                    None
                };
                let value = Box::new(if tag == b'u' {
                    V::BinaryString(self.blob()?)
                } else {
                    self.read_value(false)?
                });
                let value = V::Named {
                    kind: tag,
                    class,
                    value,
                };
                if tag == b'u' && in_ivar {
                    value
                } else {
                    Self::definition(id.unwrap_or_else(|| self.register()), false, value)
                }
            }
            b'[' => {
                let count = self.count(1)?;
                let id = self.register();
                let mut values = Vec::with_capacity(Self::room(count));
                for _ in 0..count {
                    values.push(self.read_value(false)?);
                }
                Self::definition(id, false, V::Array(values))
            }
            b'{' | b'}' => {
                let count = self.count(2)?;
                let id = self.register();
                let mut pairs = Vec::with_capacity(Self::room(count));
                for _ in 0..count {
                    pairs.push((self.read_value(false)?, self.read_value(false)?));
                }
                let value = if tag == b'}' {
                    V::HashDefault {
                        pairs,
                        default: Box::new(self.read_value(false)?),
                    }
                } else {
                    V::Hash(pairs)
                };
                Self::definition(id, false, value)
            }
            b'"' | b'f' | b'/' | b'c' | b'm' | b'M' => {
                let data = self.blob()?;
                let value = match tag {
                    b'"' => match String::from_utf8(data) {
                        Ok(s) => V::Str(s),
                        Err(e) => V::BinaryString(e.into_bytes()),
                    },
                    b'f' => V::Float(data),
                    b'/' => V::Regexp {
                        source: data,
                        flags: self.read_byte()?,
                    },
                    _ => V::ClassRef {
                        kind: tag,
                        name: data,
                    },
                };
                Self::definition(self.register(), false, value)
            }
            b'l' => {
                let sign = self.read_byte()?;
                if sign != b'+' && sign != b'-' {
                    return Err(marshal_error("invalid Bignum sign"));
                }
                let count = self.count(2)?;
                let words = self.read_bytes(count * 2)?.to_vec();
                Self::definition(self.register(), false, V::Bignum { sign, words })
            }
            _ => {
                return Err(marshal_error(format!(
                    "unsupported Marshal tag 0x{tag:02x} at byte {}",
                    self.pos + 1
                )))
            }
        };
        Ok(value)
    }
}

struct MarshalWriter<'a> {
    buf: Vec<u8>,
    definitions: HashMap<DefinitionKey, &'a MarshalValue>,
    emitted: HashMap<DefinitionKey, usize>,
    symbols: HashMap<Vec<u8>, usize>,
    symbol_count: usize,
    object_count: usize,
    depth: usize,
}

impl<'a> MarshalWriter<'a> {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            definitions: HashMap::new(),
            emitted: HashMap::new(),
            symbols: HashMap::new(),
            symbol_count: 0,
            object_count: 0,
            depth: 0,
        }
    }

    fn index(&mut self, value: &'a MarshalValue) {
        if let MarshalValue::Definition { id, symbol, .. } = value {
            self.definitions.insert((*symbol, *id), value);
        }
        value.children(&mut |child| self.index(child));
    }

    fn write_header(&mut self) {
        self.buf.extend_from_slice(&[4, 8]);
    }

    fn write_packed_int(&mut self, mut val: i64) {
        if val == 0 {
            self.buf.push(0);
            return;
        }
        if (1..123).contains(&val) {
            self.buf.push((val + 5) as u8);
            return;
        }
        if (-123..0).contains(&val) {
            self.buf.push((val - 5) as u8);
            return;
        }
        let negative = val < 0;
        let pos = self.buf.len();
        self.buf.push(0);
        loop {
            self.buf.push(val as u8);
            val >>= 8;
            if val == 0 || val == -1 {
                break;
            }
        }
        let n = (self.buf.len() - pos - 1) as i8;
        self.buf[pos] = if negative { -n } else { n } as u8;
    }

    fn blob(&mut self, bytes: &[u8]) {
        self.write_packed_int(bytes.len() as i64);
        self.buf.extend_from_slice(bytes);
    }

    fn register(&mut self, key: Option<DefinitionKey>, symbol: bool) {
        let count = if symbol {
            &mut self.symbol_count
        } else {
            &mut self.object_count
        };
        if let Some(key) = key {
            self.emitted.insert(key, *count);
        }
        *count += 1;
    }

    fn link(&mut self, key: DefinitionKey) -> Result<()> {
        if let Some(&index) = self.emitted.get(&key) {
            self.buf.push(if key.0 { b';' } else { b'@' });
            self.write_packed_int(index as i64);
            Ok(())
        } else {
            let value = *self
                .definitions
                .get(&key)
                .ok_or_else(|| marshal_error(format!("unresolved Marshal link: {key:?}")))?;
            self.write_value(value, None, false)
        }
    }

    fn write_symbol(&mut self, name: &[u8], key: Option<DefinitionKey>) {
        if key.is_none() {
            if let Some(&id) = self.symbols.get(name) {
                self.buf.push(b';');
                self.write_packed_int(id as i64);
                return;
            }
        }
        self.symbols
            .entry(name.to_vec())
            .or_insert(self.symbol_count);
        self.register(key, true);
        self.buf.push(b':');
        self.blob(name);
    }

    #[cfg(test)]
    fn write_string_with_encoding(&mut self, s: &str) {
        self.buf.extend_from_slice(b"I\"");
        self.blob(s.as_bytes());
        self.register(None, false);
        self.write_packed_int(1);
        self.write_symbol(b"E", None);
        self.buf.push(b'T');
    }

    fn ivars(&mut self, ivars: &'a [(MarshalValue, MarshalValue)]) -> Result<()> {
        self.write_packed_int(ivars.len() as i64);
        for (k, v) in ivars {
            self.write_value(k, None, false)?;
            self.write_value(v, None, false)?;
        }
        Ok(())
    }

    fn write_value(
        &mut self,
        value: &'a MarshalValue,
        key: Option<DefinitionKey>,
        in_ivar: bool,
    ) -> Result<()> {
        if self.depth >= 512 {
            return Err(marshal_error("Marshal write nesting limit exceeded"));
        }
        self.depth += 1;
        let result = self.write_inner(value, key, in_ivar);
        self.depth -= 1;
        result
    }

    fn write_inner(
        &mut self,
        value: &'a MarshalValue,
        key: Option<DefinitionKey>,
        in_ivar: bool,
    ) -> Result<()> {
        use MarshalValue as V;
        match value {
            V::Document { root, .. } => self.write_value(root, key, in_ivar)?,
            V::Definition { id, symbol, value } => {
                let key = (*symbol, *id);
                if self.emitted.contains_key(&key) {
                    self.link(key)?;
                } else {
                    self.write_value(value, Some(key), in_ivar)?;
                }
            }
            V::Link(id) => self.link((false, *id))?,
            V::SymbolLink { id, .. } => self.link((true, *id))?,
            V::Nil => self.buf.push(b'0'),
            V::Bool(b) => self.buf.push(if *b { b'T' } else { b'F' }),
            V::Int(n) => {
                if !(-0x1_0000_0000..=0xffff_ffff).contains(n) {
                    return Err(marshal_error("integer outside Marshal fixnum wire range"));
                }
                self.buf.push(b'i');
                self.write_packed_int(*n);
            }
            V::EncodedInt {
                value,
                original,
                bytes,
            } => {
                if matches!(value.as_ref(), V::Int(n) if n == original) {
                    self.buf.push(b'i');
                    self.buf.extend_from_slice(bytes);
                } else {
                    self.write_value(value, key, in_ivar)?;
                }
            }
            V::Str(s) => {
                self.buf.push(b'"');
                self.blob(s.as_bytes());
                self.register(key, false);
            }
            V::BinaryString(s) => {
                self.buf.push(b'"');
                self.blob(s);
                self.register(key, false);
            }
            V::Symbol(s) => self.write_symbol(s.as_bytes(), key),
            V::BinarySymbol(s) => self.write_symbol(s, key),
            V::Float(bytes) => {
                self.buf.push(b'f');
                self.blob(bytes);
                self.register(key, false);
            }
            V::Bignum { sign, words } => {
                if !matches!(sign, b'+' | b'-') || words.len() % 2 != 0 {
                    return Err(marshal_error("invalid Bignum"));
                }
                self.buf.extend_from_slice(&[b'l', *sign]);
                self.write_packed_int((words.len() / 2) as i64);
                self.buf.extend_from_slice(words);
                self.register(key, false);
            }
            V::Regexp { source, flags } => {
                self.buf.push(b'/');
                self.blob(source);
                self.buf.push(*flags);
                self.register(key, false);
            }
            V::ClassRef { kind, name } => {
                if !matches!(kind, b'c' | b'm' | b'M') {
                    return Err(marshal_error("invalid class/module tag"));
                }
                self.buf.push(*kind);
                self.blob(name);
                self.register(key, false);
            }
            V::Array(values) => {
                self.buf.push(b'[');
                self.write_packed_int(values.len() as i64);
                self.register(key, false);
                for v in values {
                    self.write_value(v, None, false)?;
                }
            }
            V::Hash(pairs) | V::HashDefault { pairs, .. } => {
                self.buf.push(if matches!(value, V::HashDefault { .. }) {
                    b'}'
                } else {
                    b'{'
                });
                self.write_packed_int(pairs.len() as i64);
                self.register(key, false);
                for (k, v) in pairs {
                    self.write_value(k, None, false)?;
                    self.write_value(v, None, false)?;
                }
                if let V::HashDefault { default, .. } = value {
                    self.write_value(default, None, false)?;
                }
            }
            V::Object { class, ivars } => {
                self.buf.push(b'o');
                self.register(key, false);
                self.write_symbol(class.as_bytes(), None);
                self.write_packed_int(ivars.len() as i64);
                let mut fields: Vec<_> = ivars.iter().collect();
                fields.sort_by_key(|(k, _)| *k);
                for (k, v) in fields {
                    self.write_symbol(k.as_bytes(), None);
                    self.write_value(v, None, false)?;
                }
            }
            V::OrderedObject { kind, class, ivars } => {
                if !matches!(kind, b'o' | b'S') {
                    return Err(marshal_error("invalid record tag"));
                }
                self.buf.push(*kind);
                self.register(key, false);
                self.write_value(class, None, false)?;
                self.ivars(ivars)?;
            }
            V::Ivar { value, ivars } => {
                self.buf.push(b'I');
                self.write_value(value, key, true)?;
                self.ivars(ivars)?;
                if matches!(value.as_ref(), V::Named { kind: b'u', .. }) {
                    self.register(key, false);
                }
            }
            V::Named { kind, class, value } => {
                if !matches!(kind, b'C' | b'e' | b'U' | b'd' | b'u') {
                    return Err(marshal_error("invalid named tag"));
                }
                self.buf.push(*kind);
                self.write_value(class, None, false)?;
                match kind {
                    b'C' | b'e' => self.write_value(value, key, false)?,
                    b'U' | b'd' => {
                        self.register(key, false);
                        self.write_value(value, None, false)?;
                    }
                    b'u' => {
                        let V::BinaryString(data) = value.as_ref() else {
                            return Err(marshal_error("invalid user-defined payload"));
                        };
                        self.blob(data);
                        if !in_ivar {
                            self.register(key, false);
                        }
                    }
                    _ => unreachable!(),
                }
            }
            V::UserDefined { class, data } => {
                self.buf.push(b'u');
                self.write_symbol(class.as_bytes(), None);
                self.blob(data);
                self.register(key, false);
            }
            V::Unsupported => return Err(marshal_error("unsupported Marshal value")),
        }
        Ok(())
    }
}

// ─── VXA Plugin ────────────────────────────────────────────────────────────

// `@note` holds tags for scripts (`<element_rate 3: 150%>`): it is not a text.
const ACTOR_FIELDS: &[(&str, &str)] = &[
    ("@name", "actor_name"),
    ("@description", "description"),
    ("@nickname", "actor_name"),
];

const SKILL_FIELDS: &[(&str, &str)] = &[
    ("@name", "actor_name"),
    ("@description", "description"),
    ("@message1", "dialogue"),
    ("@message2", "dialogue"),
];

const STATE_FIELDS: &[(&str, &str)] = &[
    ("@name", "actor_name"),
    ("@description", "description"),
    ("@nickname", "actor_name"),
    ("@message1", "dialogue"),
    ("@message2", "dialogue"),
    ("@message3", "dialogue"),
    ("@message4", "dialogue"),
];

const ITEM_FIELDS: &[(&str, &str)] = &[("@name", "actor_name"), ("@description", "description")];

// VX Ace only. Switches, variables and resource filenames are developer data.
const SYSTEM_TEXT_FIELDS: &[&str] = &[
    "game_title",
    "currency_unit",
    "elements",
    "skill_types",
    "weapon_types",
    "armor_types",
    "terms.basic",
    "terms.params",
    "terms.etypes",
    "terms.commands",
];

pub struct RpgMakerVxaPlugin;

fn marshal_has_class(value: &MarshalValue, expected: &str) -> bool {
    match value.value() {
        MarshalValue::Object { class, .. } => class == expected,
        MarshalValue::OrderedObject {
            kind: b'o', class, ..
        } => class.symbol_bytes() == Some(expected.as_bytes()),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Message101Role {
    FirstLine,
    FaceHeader,
}

impl Message101Role {
    // XP (.rxdata) puts the first line in 101. VX/VX Ace (.rvdata/.rvdata2)
    // always use a header, retaining the empty-face ids anchored at the first 401.
    fn for_file(filename: &str) -> Self {
        if Path::new(filename)
            .extension()
            .is_some_and(|ext| ext == "rxdata")
        {
            Self::FirstLine
        } else {
            Self::FaceHeader
        }
    }

    fn carries_text(self, code: i64) -> bool {
        matches!(code, 401 | 405) || (code == 101 && self == Self::FirstLine)
    }
}

impl RpgMakerVxaPlugin {
    pub fn new() -> Self {
        Self
    }

    fn fields_for_file(stem: &str) -> &'static [(&'static str, &'static str)] {
        let lower = stem.to_lowercase();
        match lower.as_str() {
            "actors" | "classes" | "enemies" => ACTOR_FIELDS,
            "states" => STATE_FIELDS,
            "skills" => SKILL_FIELDS,
            "items" | "weapons" | "armors" => ITEM_FIELDS,
            _ => &[],
        }
    }

    /// Extract from the exact tree injection will mutate, before any message
    /// splices change command indices or wrapping widths.
    fn extract_root(filename: &str, root: &MarshalValue, path: &Path) -> Extraction {
        let stem = strip_marshal_ext(filename).to_lowercase();
        // Only a real RPG::System root carries UI terms. Any other root (for
        // example a placeholder or a non-VX Ace file with this name) keeps the
        // pre-System behaviour: no rows and a complete extraction, so it never
        // switches the whole project refresh to the non-deleting partial merge.
        if stem == "system"
            && filename.ends_with(".rvdata2")
            && marshal_has_class(root, "RPG::System")
        {
            return match Self::system_text_fields(root) {
                Ok(fields) => Extraction {
                    complete: true,
                    warnings: Vec::new(),
                    entries: fields
                        .into_iter()
                        .map(|(field, text)| {
                            let mut entry = StringEntry::new(
                                format!("{filename}#{field}"),
                                text,
                                path.to_path_buf(),
                            )
                            .with_format_id("rpgmaker-vxa");
                            entry.tags = vec!["system".into(), "ui".into()];
                            entry
                        })
                        .collect(),
                },
                Err(reason) => Extraction {
                    complete: false,
                    entries: Vec::new(),
                    warnings: vec![format!(
                        "skipped unsupported System layout in {}: {reason}",
                        path.display()
                    )],
                },
            };
        }
        if stem == "system" && marshal_has_class(root, "RPG::System") {
            let rows = Self::menu_words(root).into_iter().map(|(word, text)| {
                let id = format!("{filename}#{word}");
                let mut entry =
                    StringEntry::new(id, text, path.to_path_buf()).with_format_id("rpgmaker-vxa");
                entry.tags = vec!["system".into(), "ui".into()];
                entry
            });
            return Extraction {
                entries: rows.collect(),
                complete: true,
                warnings: Vec::new(),
            };
        }
        if stem == "scripts" {
            let rows = rgss_vocab::messages(root).into_iter();
            let rows = rows.map(|(script, message)| {
                let id = format!("{filename}#{script}#vocab#{}", message.name);
                let mut entry = StringEntry::new(id, message.text, path.to_path_buf())
                    .with_format_id("rpgmaker-vxa");
                entry.tags = vec!["system".into(), "ui".into()];
                entry
            });
            return Extraction {
                entries: rows.collect(),
                complete: true,
                warnings: Vec::new(),
            };
        }
        let entries = if stem.starts_with("map") {
            Self::extract_map_file(filename, root, path)
        } else if stem == "commonevents" {
            Self::extract_common_events(filename, root, path)
        } else if stem == "troops" {
            Self::extract_troops(filename, root, path)
        } else {
            Self::extract_array_file(filename, root, path)
        };
        Extraction {
            entries,
            complete: true,
            warnings: Vec::new(),
        }
    }

    /// The words that the menus of XP (`@words`) and VX (`@terms`) show. Each one has its
    /// own field, unlike the lists of VX Ace.
    fn menu_words(root: &MarshalValue) -> Vec<(String, &str)> {
        let mut words = Vec::new();
        for (field, class) in [
            ("words", "RPG::System::Words"),
            ("terms", "RPG::System::Terms"),
        ] {
            let Some(MarshalValue::OrderedObject { ivars, .. }) = root
                .get_ivar(&format!("@{field}"))
                .filter(|value| marshal_has_class(value, class))
            else {
                continue;
            };
            for (name, value) in ivars {
                let name = name
                    .symbol_bytes()
                    .and_then(|name| std::str::from_utf8(name).ok())
                    .and_then(|name| name.strip_prefix('@'));
                if let (Some(name), Some(text)) = (name, value.as_str()) {
                    if !text.trim().is_empty() {
                        words.push((format!("{field}.{name}"), text));
                    }
                }
            }
        }
        words
    }

    /// Validate the whole layout before publishing any rows. An incomplete
    /// System extraction must not authorize removing previously saved entries.
    fn system_text_fields(root: &MarshalValue) -> std::result::Result<Vec<(String, &str)>, String> {
        let has_class = marshal_has_class;
        if !has_class(root, "RPG::System") {
            return Err("root: expected RPG::System object".into());
        }
        if !root
            .get_ivar("@terms")
            .is_some_and(|terms| has_class(terms, "RPG::System::Terms"))
        {
            return Err("terms: expected RPG::System::Terms object".into());
        }

        let mut fields = Vec::new();
        for &field in SYSTEM_TEXT_FIELDS {
            let value = field
                .split('.')
                .try_fold(root, |value, part| value.get_ivar(&format!("@{part}")))
                .ok_or_else(|| format!("{field}: missing field"))?;
            if matches!(field, "game_title" | "currency_unit") {
                let text = value
                    .as_str()
                    .ok_or_else(|| format!("{field}: expected string"))?;
                if !text.trim().is_empty() {
                    fields.push((field.to_string(), text));
                }
            } else {
                let values = value
                    .as_array()
                    .ok_or_else(|| format!("{field}: expected array of strings"))?;
                for (index, value) in values.iter().enumerate() {
                    if matches!(value, MarshalValue::Nil) {
                        continue; // RGSS3 starts the type lists with an unused slot
                    }
                    let text = value
                        .as_str()
                        .ok_or_else(|| format!("{field}#{index}: expected string"))?;
                    if !text.trim().is_empty() {
                        fields.push((format!("{field}#{index}"), text));
                    }
                }
            }
        }
        Ok(fields)
    }

    fn extract_array_file(
        filename: &str,
        root: &MarshalValue,
        file_path: &Path,
    ) -> Vec<StringEntry> {
        let mut entries = Vec::new();
        let stem = strip_marshal_ext(filename);
        let fields = Self::fields_for_file(stem);

        if let Some(arr) = root.as_array() {
            for (idx, item) in arr.iter().enumerate() {
                if matches!(item, MarshalValue::Nil) {
                    continue;
                }
                for &(field, tag) in fields {
                    if let Some(val) = item.get_ivar(field) {
                        if let Some(s) = val.as_str() {
                            if !s.trim().is_empty() {
                                let id = format!("{}#{}#{}", filename, idx, field);
                                let mut entry = StringEntry::new(id, s, file_path.to_path_buf())
                                    .with_format_id("rpgmaker-vxa");
                                entry.tags = vec![tag.to_string()];
                                entries.push(entry);
                            }
                        }
                    }
                }
            }
        }
        entries
    }

    fn extract_map_file(filename: &str, root: &MarshalValue, file_path: &Path) -> Vec<StringEntry> {
        let mut entries = Vec::new();
        // Shown when the player enters the map (VX Ace).
        if let Some(name) = root
            .get_ivar("@display_name")
            .and_then(MarshalValue::as_str)
        {
            if !name.trim().is_empty() {
                let id = format!("{filename}#display_name");
                let mut entry = StringEntry::new(id, name, file_path.to_path_buf())
                    .with_format_id("rpgmaker-vxa");
                entry.tags = vec!["location".to_string()];
                entries.push(entry);
            }
        }
        let events = match root.get_ivar("@events") {
            Some(v) => v,
            None => return entries,
        };

        let event_pairs = match events {
            MarshalValue::Hash(pairs) => pairs,
            _ => return entries,
        };

        for (ev_key, ev_val) in event_pairs {
            let ev_id = match ev_key {
                MarshalValue::Int(i) => *i,
                _ => continue,
            };
            let prefix = format!("{filename}#0#event_{ev_id}");
            Self::extract_pages(filename, ev_val, &prefix, file_path, &mut entries);
        }
        entries
    }

    /// The events of battles. The name of a troop is for the developer.
    fn extract_troops(filename: &str, root: &MarshalValue, file_path: &Path) -> Vec<StringEntry> {
        let mut entries = Vec::new();
        for (idx, troop) in root.as_array().into_iter().flatten().enumerate() {
            let prefix = format!("{filename}#{idx}");
            Self::extract_pages(filename, troop, &prefix, file_path, &mut entries);
        }
        entries
    }

    /// The command lists in the pages of an event or troop.
    fn extract_pages(
        filename: &str,
        owner: &MarshalValue,
        prefix: &str,
        file_path: &Path,
        entries: &mut Vec<StringEntry>,
    ) {
        let Some(MarshalValue::Array(pages)) = owner.get_ivar("@pages") else {
            return;
        };
        for (page_idx, page) in pages.iter().enumerate() {
            let Some(MarshalValue::Array(list)) = page.get_ivar("@list") else {
                continue;
            };
            Self::extract_command_list(
                list,
                &format!("{prefix}#page_{page_idx}"),
                Message101Role::for_file(filename),
                file_path,
                entries,
            );
        }
    }

    fn extract_common_events(
        filename: &str,
        root: &MarshalValue,
        file_path: &Path,
    ) -> Vec<StringEntry> {
        let mut entries = Vec::new();
        let arr = match root.as_array() {
            Some(a) => a,
            None => return entries,
        };
        for (ev_idx, event) in arr.iter().enumerate() {
            if matches!(event, MarshalValue::Nil) {
                continue;
            }
            let list = match event.get_ivar("@list") {
                Some(MarshalValue::Array(a)) => a,
                _ => continue,
            };
            Self::extract_command_list(
                list,
                &format!("{filename}#{ev_idx}"),
                Message101Role::for_file(filename),
                file_path,
                &mut entries,
            );
        }
        entries
    }

    /// Messages and choices of one event command list. Their ids start with `prefix`.
    fn extract_command_list(
        list: &[MarshalValue],
        prefix: &str,
        message_101_role: Message101Role,
        file_path: &Path,
        entries: &mut Vec<StringEntry>,
    ) {
        let mut skip_until = 0usize;
        for (cmd_idx, cmd) in list.iter().enumerate() {
            if cmd_idx < skip_until {
                continue;
            }
            let code = match cmd.get_ivar("@code") {
                Some(MarshalValue::Int(c)) => *c,
                _ => continue,
            };
            let params = match cmd.get_ivar("@parameters") {
                Some(MarshalValue::Array(a)) => a,
                _ => continue,
            };
            match code {
                // Message text. XP carries the FIRST line inside the
                // Show Text command (101); VX/VX Ace keep 101 as a
                // face/position header and put all lines in 401s.
                // Either way the whole box merges into one #msg entry.
                // Scrolling text is a run of 405s.
                101 | 401 | 405 if message_101_role.carries_text(code) => {
                    let mut lines: Vec<String> = Vec::new();
                    match params.first().and_then(MarshalValue::as_str) {
                        Some(text) if code != 101 || !text.trim().is_empty() => {
                            lines.push(text.to_string());
                        }
                        // XP Show Text with an empty first line: the
                        // following 401 run anchors its own block.
                        _ => continue,
                    }
                    let mut end = cmd_idx + 1;
                    while let Some(next) = list.get(end) {
                        if cmd_code(next) != Some(continuation_code(code)) {
                            break;
                        }
                        lines.push(cmd_first_str(next).unwrap_or_default());
                        end += 1;
                    }
                    skip_until = end;

                    let text = lines.join("\n");
                    if !text.trim().is_empty() {
                        let id = format!("{prefix}#cmd_{cmd_idx}#msg");
                        let mut entry = StringEntry::new(id, &text, file_path.to_path_buf())
                            .with_format_id("rpgmaker-vxa");
                        let tag = if code == 405 {
                            "scroll_text"
                        } else {
                            "dialogue"
                        };
                        entry.tags = vec![tag.to_string()];
                        entries.push(entry);
                    }
                }
                // Change Name / Nickname
                320 | 324 => {
                    if let Some(text) = params.get(1).and_then(MarshalValue::as_str) {
                        if !text.trim().is_empty() {
                            let id = format!("{prefix}#cmd_{cmd_idx}#name");
                            let mut entry = StringEntry::new(id, text, file_path.to_path_buf())
                                .with_format_id("rpgmaker-vxa");
                            entry.tags = vec!["actor_name".to_string()];
                            entries.push(entry);
                        }
                    }
                }
                102 => {
                    if let Some(MarshalValue::Array(choices)) =
                        params.first().map(MarshalValue::value)
                    {
                        for (ci, choice) in choices.iter().enumerate() {
                            if let Some(text) = choice.as_str() {
                                if !text.trim().is_empty() {
                                    let id = format!("{prefix}#cmd_{cmd_idx}#choice_{ci}");
                                    let mut entry =
                                        StringEntry::new(id, text, file_path.to_path_buf())
                                            .with_format_id("rpgmaker-vxa");
                                    entry.tags = vec!["menu".to_string()];
                                    entries.push(entry);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_translations(root: &mut MarshalValue, filename: &str, entries: &[StringEntry]) {
        // Providers flatten hand-wrapped fields (item/actor `description`), so
        // restore the source line width before anything writes them back.
        let rewrapped: Vec<(&str, String)> = entries
            .iter()
            .filter_map(|e| {
                let t = e.translation.as_deref()?;
                // Messages are wrapped with their commands.
                let text = if e.id.ends_with("#msg") {
                    t.to_string()
                } else {
                    rewrap_row(e, t)
                };
                Some((e.id.as_str(), text))
            })
            .collect();
        let lookup: HashMap<&str, &str> =
            rewrapped.iter().map(|(id, t)| (*id, t.as_str())).collect();

        if lookup.is_empty() {
            return;
        }

        let stem_lower = strip_marshal_ext(filename).to_lowercase();
        let mut next_object_id = root.next_object_id();

        if stem_lower.starts_with("map") && stem_lower != "mapinfos" {
            // Map files: navigate @events → @pages → @list → commands
            Self::apply_map_translations(root, filename, &lookup, &mut next_object_id);
        } else if stem_lower == "commonevents" {
            // CommonEvents: navigate array → @list → commands
            Self::apply_common_event_translations(root, filename, &lookup, &mut next_object_id);
        } else if stem_lower == "troops" {
            if let MarshalValue::Array(troops) = root.value_mut() {
                for (idx, troop) in troops.iter_mut().enumerate() {
                    let prefix = format!("{filename}#{idx}");
                    Self::apply_pages(filename, troop, &prefix, &lookup, &mut next_object_id);
                }
            }
        } else if stem_lower == "system" && filename.ends_with(".rvdata2") {
            Self::apply_system_translations(root, filename, &lookup);
        } else if stem_lower == "system" {
            for (id, text) in &lookup {
                let word = id
                    .strip_prefix(filename)
                    .and_then(|word| word.strip_prefix('#')?.split_once('.'));
                let Some((field, name)) = word else {
                    continue;
                };
                if let Some(MarshalValue::Str(word)) = root
                    .get_ivar_mut(&format!("@{field}"))
                    .and_then(|words| words.get_ivar_mut(&format!("@{name}")))
                {
                    *word = text.to_string();
                }
            }
        } else if stem_lower == "scripts" {
            rgss_vocab::translate(root, |script, name| {
                let id = format!("{filename}#{script}#vocab#{name}");
                lookup.get(id.as_str()).copied()
            });
        } else {
            // Array data files (Actors, Items, etc.): update ivars
            Self::apply_array_translations(root, filename, &lookup);
        }
    }

    fn apply_system_translations(
        root: &mut MarshalValue,
        filename: &str,
        lookup: &HashMap<&str, &str>,
    ) {
        for &field in SYSTEM_TEXT_FIELDS {
            let Some(value) = field.split('.').try_fold(&mut *root, |value, part| {
                value.get_ivar_mut(&format!("@{part}"))
            }) else {
                continue;
            };
            match value.value_mut() {
                MarshalValue::Str(text) => {
                    if let Some(&translation) = lookup.get(format!("{filename}#{field}").as_str()) {
                        *text = translation.to_string();
                    }
                }
                MarshalValue::Array(values) => {
                    for (index, value) in values.iter_mut().enumerate() {
                        if let Some(&translation) =
                            lookup.get(format!("{filename}#{field}#{index}").as_str())
                        {
                            if let MarshalValue::Str(text) = value.value_mut() {
                                *text = translation.to_string();
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_array_translations(
        root: &mut MarshalValue,
        filename: &str,
        lookup: &HashMap<&str, &str>,
    ) {
        let stem = strip_marshal_ext(filename);
        let fields = Self::fields_for_file(stem);

        if let MarshalValue::Array(arr) = root.value_mut() {
            for (idx, item) in arr.iter_mut().enumerate() {
                if matches!(item, MarshalValue::Nil) {
                    continue;
                }
                for &(field, _) in fields {
                    let id = format!("{}#{}#{}", filename, idx, field);
                    if let Some(&translation) = lookup.get(id.as_str()) {
                        if let Some(MarshalValue::Str(s)) = item.get_ivar_mut(field) {
                            *s = translation.to_string();
                        }
                    }
                }
            }
        }
    }

    fn apply_map_translations(
        root: &mut MarshalValue,
        filename: &str,
        lookup: &HashMap<&str, &str>,
        next_object_id: &mut usize,
    ) {
        if let Some(name) = lookup.get(format!("{filename}#display_name").as_str()) {
            if let Some(MarshalValue::Str(text)) = root.get_ivar_mut("@display_name") {
                *text = name.to_string();
            }
        }
        let events = match root.get_ivar_mut("@events") {
            Some(v) => v,
            None => return,
        };

        let event_pairs = match events {
            MarshalValue::Hash(pairs) => pairs,
            _ => return,
        };

        for (ev_key, ev_val) in event_pairs.iter_mut() {
            let ev_id = match ev_key {
                MarshalValue::Int(i) => *i,
                _ => continue,
            };
            let prefix = format!("{filename}#0#event_{ev_id}");
            Self::apply_pages(filename, ev_val, &prefix, lookup, next_object_id);
        }
    }

    fn apply_pages(
        filename: &str,
        owner: &mut MarshalValue,
        prefix: &str,
        lookup: &HashMap<&str, &str>,
        next_object_id: &mut usize,
    ) {
        let Some(MarshalValue::Array(pages)) = owner.get_ivar_mut("@pages") else {
            return;
        };
        for (page_idx, page) in pages.iter_mut().enumerate() {
            let Some(MarshalValue::Array(list)) = page.get_ivar_mut("@list") else {
                continue;
            };
            Self::apply_list_translations(
                list,
                lookup,
                &format!("{prefix}#page_{page_idx}"),
                Message101Role::for_file(filename),
                next_object_id,
            );
        }
    }

    fn apply_common_event_translations(
        root: &mut MarshalValue,
        filename: &str,
        lookup: &HashMap<&str, &str>,
        next_object_id: &mut usize,
    ) {
        let arr = match root.value_mut() {
            MarshalValue::Array(a) => a,
            _ => return,
        };
        for (ev_idx, event) in arr.iter_mut().enumerate() {
            if matches!(event, MarshalValue::Nil) {
                continue;
            }
            let list = match event.get_ivar_mut("@list") {
                Some(MarshalValue::Array(a)) => a,
                _ => continue,
            };
            let prefix = format!("{}#{}", filename, ev_idx);
            Self::apply_list_translations(
                list,
                lookup,
                &prefix,
                Message101Role::for_file(filename),
                next_object_id,
            );
        }
    }

    /// Apply every translation belonging to one event command list. Message
    /// blocks (#msg) splice the command run and may change its length, so
    /// operations run in descending command order to keep indices valid.
    fn apply_list_translations(
        list: &mut Vec<MarshalValue>,
        lookup: &HashMap<&str, &str>,
        prefix: &str,
        message_101_role: Message101Role,
        next_object_id: &mut usize,
    ) {
        enum Op<'a> {
            Msg(&'a str),
            Line(&'a str),
            Name(&'a str),
            Choice(usize, &'a str),
        }

        let mut ops: Vec<(usize, Op)> = Vec::new();
        for (id, translation) in lookup {
            let Some(suffix) = id.strip_prefix(prefix) else {
                continue;
            };
            let Some(rest) = suffix.strip_prefix("#cmd_") else {
                continue;
            };
            let mut parts = rest.splitn(2, '#');
            let Some(idx) = parts.next().and_then(|s| s.parse::<usize>().ok()) else {
                continue;
            };
            match parts.next() {
                None => ops.push((idx, Op::Line(translation))),
                Some("msg") => ops.push((idx, Op::Msg(translation))),
                Some("name") => ops.push((idx, Op::Name(translation))),
                Some(c) => {
                    if let Some(ci) = c.strip_prefix("choice_").and_then(|s| s.parse().ok()) {
                        ops.push((idx, Op::Choice(ci, translation)));
                    }
                }
            }
        }
        ops.sort_by_key(|(idx, _)| std::cmp::Reverse(*idx));

        for (idx, op) in ops {
            match op {
                Op::Msg(t) => {
                    Self::apply_message_block(list, idx, t, message_101_role, next_object_id)
                }
                Op::Line(t) => {
                    if let Some(cmd) = list.get_mut(idx) {
                        if cmd_code(cmd) != Some(101)
                            || message_101_role == Message101Role::FirstLine
                        {
                            set_cmd_text(cmd, t);
                        }
                    }
                }
                Op::Name(t) => {
                    if let Some(MarshalValue::Array(params)) = list
                        .get_mut(idx)
                        .and_then(|cmd| cmd.get_ivar_mut("@parameters"))
                    {
                        if let Some(MarshalValue::Str(name)) =
                            params.get_mut(1).map(MarshalValue::value_mut)
                        {
                            *name = t.to_string();
                        }
                    }
                }
                Op::Choice(ci, t) => {
                    if let Some(cmd) = list.get_mut(idx) {
                        if let Some(MarshalValue::Array(params)) = cmd.get_ivar_mut("@parameters") {
                            if let Some(MarshalValue::Array(choices)) =
                                params.first_mut().map(MarshalValue::value_mut)
                            {
                                if let Some(MarshalValue::Str(s)) =
                                    choices.get_mut(ci).map(MarshalValue::value_mut)
                                {
                                    *s = t.to_string();
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Replace a message block anchored at `cmd_idx` (XP: a 101 carrying the
    /// first line; VX/VX Ace: the first 401 of a run; the first 405 of a
    /// scrolling text) with the translation re-wrapped to the original line
    /// width. Continuation commands are spliced, so the run may grow or shrink.
    fn apply_message_block(
        list: &mut Vec<MarshalValue>,
        cmd_idx: usize,
        translation: &str,
        message_101_role: Message101Role,
        next_object_id: &mut usize,
    ) {
        let anchor_code = match list.get(cmd_idx).and_then(cmd_code) {
            Some(code) if message_101_role.carries_text(code) => code,
            _ => return,
        };
        if anchor_code == 101 && cmd_first_str(&list[cmd_idx]).is_none() {
            // Malformed XP command without a first text parameter.
            return;
        }

        let line_code = continuation_code(anchor_code);
        let mut source_lines = vec![cmd_first_str(&list[cmd_idx]).unwrap_or_default()];
        let mut end = cmd_idx + 1;
        while let Some(next) = list.get(end) {
            if cmd_code(next) != Some(line_code) {
                break;
            }
            source_lines.push(cmd_first_str(next).unwrap_or_default());
            end += 1;
        }
        let widths = source_lines.iter().map(|text| display_width(text));
        let width = widths.fold(MIN_WIDTH, usize::max);
        let mut lines = if line_code == 405 {
            crate::rpgmaker_mv::scrolling_lines(&source_lines, translation, width)
        } else {
            // A speaker line stays on its own line above the wrapped dialogue.
            let source = source_lines.join("\n");
            let split = crate::rpgmaker_mv::split_speaker_line(&source, translation);
            let (speaker, source, body) = match split {
                Some((speaker, body)) => (Some(speaker), source_lines[1..].join("\n"), body),
                None => (None, source, translation),
            };
            let wrap = |text: &str| {
                crate::rpgmaker_mv::wrap_message(&crate::rpgmaker_mv::one_line(text), width)
            };
            let wrapped = crate::rpgmaker_mv::preserve_blank_line_layout(&source, body, wrap)
                .unwrap_or_else(|| wrap(body));
            speaker.into_iter().chain(wrapped).collect()
        }
        .into_iter();

        // First line goes into the anchor command itself
        let first = lines.next().unwrap_or_default();
        set_cmd_text(&mut list[cmd_idx], &first);

        // Continuation lines become commands modeled on an existing one (or the anchor)
        let template = if end > cmd_idx + 1 {
            list[cmd_idx + 1].clone()
        } else {
            make_line_like(&list[cmd_idx], line_code)
        };
        let new_lines: Vec<MarshalValue> = lines
            .enumerate()
            .map(|(index, line)| {
                let mut cmd = if cmd_idx + 1 + index < end {
                    list[cmd_idx + 1 + index].clone()
                } else {
                    template.fresh_clone(next_object_id)
                };
                set_cmd_text(&mut cmd, &line);
                cmd
            })
            .collect();
        list.splice(cmd_idx + 1..end, new_lines);
    }
}

fn cmd_code(cmd: &MarshalValue) -> Option<i64> {
    match cmd.get_ivar("@code") {
        Some(MarshalValue::Int(c)) => Some(*c),
        _ => None,
    }
}

fn cmd_first_str(cmd: &MarshalValue) -> Option<String> {
    match cmd.get_ivar("@parameters") {
        Some(MarshalValue::Array(a)) => {
            a.first().and_then(MarshalValue::as_str).map(str::to_string)
        }
        _ => None,
    }
}

fn set_cmd_text(cmd: &mut MarshalValue, text: &str) {
    if let Some(MarshalValue::Array(params)) = cmd.get_ivar_mut("@parameters") {
        if let Some(first) = params.first_mut() {
            *first.value_mut() = MarshalValue::Str(text.to_string());
        } else {
            params.push(MarshalValue::Str(text.to_string()));
        }
    }
}

/// The command of the next lines of a message (401) or scrolling text (405).
fn continuation_code(code: i64) -> i64 {
    if code == 405 {
        405
    } else {
        401
    }
}

/// Clone `anchor` into a continuation-line command (single text param).
fn make_line_like(anchor: &MarshalValue, line_code: i64) -> MarshalValue {
    let mut cmd = anchor.clone();
    if let Some(code) = cmd.get_ivar_mut("@code") {
        *code = MarshalValue::Int(line_code);
    }
    if let Some(MarshalValue::Array(params)) = cmd.get_ivar_mut("@parameters") {
        params.truncate(1);
    }
    set_cmd_text(&mut cmd, "");
    cmd
}

impl Default for RpgMakerVxaPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn is_marshal_ext(ext: &std::ffi::OsStr) -> bool {
    ext == "rvdata2" || ext == "rvdata" || ext == "rxdata"
}

fn strip_marshal_ext(filename: &str) -> &str {
    filename
        .strip_suffix(".rvdata2")
        .or_else(|| filename.strip_suffix(".rvdata"))
        .or_else(|| filename.strip_suffix(".rxdata"))
        .unwrap_or(filename)
}

/// The encrypted archive of the game. While it is there, the engine reads the data
/// inside it and not the files of `Data`.
fn encrypted_archive(game: &Path) -> Option<String> {
    let names = std::fs::read_dir(game).ok()?.flatten();
    names
        .filter(|entry| {
            entry.path().extension().is_some_and(|extension| {
                ["rgss3a", "rgss2a", "rgssad"]
                    .iter()
                    .any(|known| extension.eq_ignore_ascii_case(known))
            })
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .min()
}

fn archive_warning(game: &Path) -> Option<String> {
    encrypted_archive(game).map(|name| {
        format!(
            "{name} was in the game folder when Locust read it. While it is there, RPG \
             Maker shows its original texts and not the translation: move it out."
        )
    })
}

/// The error of a game whose texts are only in its archive.
fn refuse_packed_game(game: &Path) -> Result<()> {
    let has_data = find_capital_data_dir(game).is_some_and(|data| has_marshal_files(&data));
    if has_data || encrypted_archive(game).is_none() {
        return Ok(());
    }
    // The app recognizes this text (`apiError.ts`).
    Err(LocustError::UnsupportedFormat(
        "the texts of this game are inside its encrypted archive; unpack it into the game folder and move the archive out".into(),
    ))
}

fn has_marshal_files(data_dir: &Path) -> bool {
    std::fs::read_dir(data_dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(is_marshal_ext))
    })
}

impl FormatPlugin for RpgMakerVxaPlugin {
    fn id(&self) -> &str {
        "rpgmaker-vxa"
    }

    fn name(&self) -> &str {
        "RPG Maker VX Ace / VX / XP"
    }

    fn description(&self) -> &str {
        "RPG Maker VX Ace (.rvdata2), VX (.rvdata) and XP (.rxdata) files (Ruby Marshal)"
    }

    fn supported_extensions(&self) -> &[&str] {
        &[".rvdata2", ".rvdata", ".rxdata"]
    }

    fn supported_modes(&self) -> Vec<OutputMode> {
        vec![OutputMode::Replace]
    }

    fn detect(&self, path: &Path) -> bool {
        if path.is_dir() {
            // A packed game is detected, so that `extract` tells what to do with it.
            return find_capital_data_dir(path).is_some_and(|data| has_marshal_files(&data))
                || encrypted_archive(path).is_some();
        }
        if path.is_file() {
            return path.extension().is_some_and(is_marshal_ext);
        }
        false
    }

    fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
        Ok(self.extract_with_diagnostics(path)?.entries)
    }

    fn extract_with_diagnostics(&self, path: &Path) -> Result<Extraction> {
        if path.is_file() {
            let bytes = std::fs::read(path)?;
            let root = MarshalValue::parse(&bytes)?;
            let filename = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            return Ok(Self::extract_root(&filename, &root, path));
        }

        refuse_packed_game(path)?;
        let data_dir = find_capital_data_dir(path).ok_or_else(|| LocustError::ParseError {
            file: path.display().to_string(),
            message: "could not find Data directory".to_string(),
        })?;

        let mut all = Vec::new();
        let mut warnings = Vec::new();
        for entry in std::fs::read_dir(&data_dir)? {
            let entry = entry?;
            let fpath = entry.path();
            if fpath.extension().is_some_and(is_marshal_ext) {
                let bytes = std::fs::read(&fpath)?;
                match MarshalValue::parse(&bytes) {
                    Ok(root) => {
                        let fname = fpath
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        let extraction = Self::extract_root(&fname, &root, &fpath);
                        all.extend(extraction.entries);
                        warnings.extend(extraction.warnings);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to parse {}: {}", fpath.display(), e);
                        warnings.push(format!(
                            "skipped invalid Marshal file {}: {e}",
                            fpath.strip_prefix(path).unwrap_or(&fpath).display()
                        ));
                    }
                }
            }
        }
        let complete = warnings.is_empty();
        warnings.extend(archive_warning(path));
        Ok(Extraction {
            complete,
            entries: all,
            warnings,
        })
    }

    fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
        self.inject_with_originals(path, entries, &HashMap::new())
    }

    fn inject_revision(
        &self,
        path: &Path,
        entries: &mut [StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<InjectionReport> {
        self.inject_with_originals(path, entries, originals)
    }
}

impl RpgMakerVxaPlugin {
    fn inject_with_originals(
        &self,
        path: &Path,
        entries: &[StringEntry],
        originals: &HashMap<PathBuf, RevisionOriginal>,
    ) -> Result<InjectionReport> {
        let mut files_modified = 0;
        let mut strings_written = 0;
        let mut strings_skipped = 0;
        let mut files_written: Vec<PathBuf> = Vec::new();
        let mut skip_reasons = std::collections::BTreeMap::new();
        let mut warnings = Vec::new();
        refuse_packed_game(path)?;
        warnings.extend(archive_warning(path));

        let mut by_file: HashMap<String, Vec<&StringEntry>> = HashMap::new();
        for entry in entries {
            let filename = entry
                .file_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            by_file.entry(filename).or_default().push(entry);
        }

        let data_dir = if path.is_dir() {
            find_capital_data_dir(path).unwrap_or_else(|| path.to_path_buf())
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };

        for (filename, file_entries) in &by_file {
            let file_path = data_dir.join(filename);
            if !file_path.exists() {
                strings_skipped += file_entries.len();
                *skip_reasons.entry("missing_target".into()).or_default() += file_entries.len();
                continue;
            }

            // Core verifies the previous Direct result and pristine provenance.
            // Read through the supplied verifier so even a backup changed after
            // that check cannot be used. Rebuild every translated field from
            // this baseline, never from an earlier injection's command layout.
            let bytes = match originals.get(&file_path) {
                Some(original) => original.read_bytes()?,
                None => std::fs::read(&file_path)?,
            };
            let mut root = match MarshalValue::parse(&bytes) {
                Ok(root) => root,
                Err(error) => {
                    strings_skipped += file_entries.len();
                    *skip_reasons
                        .entry("unsupported_marshal".into())
                        .or_default() += file_entries.len();
                    warnings.push(format!("{}: {error}", file_path.display()));
                    continue;
                }
            };
            let extraction = Self::extract_root(filename, &root, &file_path);
            warnings.extend(extraction.warnings);
            let current: HashMap<_, _> = extraction
                .entries
                .into_iter()
                .map(|entry| (entry.id, entry.source))
                .collect();

            let mut valid = Vec::new();
            for entry in file_entries {
                let reason = match (&entry.translation, current.get(&entry.id)) {
                    (None, _) => Some("untranslated"),
                    (_, None) => Some("missing_target"),
                    (_, Some(source)) if source != &entry.source => Some("source_changed"),
                    (Some(text), Some(source))
                        if entry.id.contains("#vocab#")
                            && !rgss_vocab::keeps_values(source, text) =>
                    {
                        Some("invalid_placeholders")
                    }
                    _ => None,
                };
                if let Some(reason) = reason {
                    strings_skipped += 1;
                    *skip_reasons.entry(reason.into()).or_default() += 1;
                } else {
                    valid.push((*entry).clone());
                }
            }

            if valid.is_empty() {
                continue;
            }
            Self::apply_translations(&mut root, filename, &valid);

            let new_bytes = match root.try_serialize() {
                Ok(bytes) => bytes,
                Err(error) => {
                    strings_skipped += valid.len();
                    *skip_reasons
                        .entry("unsupported_marshal".into())
                        .or_default() += valid.len();
                    warnings.push(format!("{}: {error}", file_path.display()));
                    continue;
                }
            };
            std::fs::write(&file_path, new_bytes)?;
            strings_written += valid.len();
            files_modified += 1;
            files_written.push(file_path);
        }

        Ok(InjectionReport {
            skip_reasons,
            files_modified,
            strings_written,
            strings_skipped,
            warnings,
            files_written,
        })
    }
}

// ─── Build fixture data for tests ──────────────────────────────────────────

/// Build a minimal valid .rvdata2 with an array of 2 actor-like objects
pub fn build_test_fixture() -> Vec<u8> {
    let actors = MarshalValue::Array(vec![
        MarshalValue::Nil,
        MarshalValue::Object {
            class: "RPG::Actor".to_string(),
            ivars: {
                let mut m = HashMap::new();
                m.insert(
                    "@name".to_string(),
                    MarshalValue::Str("TestHero".to_string()),
                );
                m.insert(
                    "@description".to_string(),
                    MarshalValue::Str("A test hero".to_string()),
                );
                m.insert("@note".to_string(), MarshalValue::Str(String::new()));
                m.insert(
                    "@nickname".to_string(),
                    MarshalValue::Str("Brave".to_string()),
                );
                m.insert("@id".to_string(), MarshalValue::Int(1));
                m
            },
        },
        MarshalValue::Object {
            class: "RPG::Actor".to_string(),
            ivars: {
                let mut m = HashMap::new();
                m.insert(
                    "@name".to_string(),
                    MarshalValue::Str("TestMage".to_string()),
                );
                m.insert(
                    "@description".to_string(),
                    MarshalValue::Str("A test mage".to_string()),
                );
                m.insert("@note".to_string(), MarshalValue::Str(String::new()));
                m.insert(
                    "@nickname".to_string(),
                    MarshalValue::Str("Wise".to_string()),
                );
                m.insert("@id".to_string(), MarshalValue::Int(2));
                m
            },
        },
    ]);
    actors.try_serialize().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("locust_vxa_")
            .tempdir()
            .unwrap()
    }

    /// A link takes two bytes and stands for the whole symbol.
    #[test]
    fn links_to_a_long_symbol_cannot_multiply_the_file() {
        let links = 69u8;
        let mut file = vec![4, 8, b'[', links + 1 + 5, b':', 3, 0, 0, 0x10];
        file.resize(file.len() + (1 << 20), b'a');
        for _ in 0..links {
            file.extend_from_slice(b";\0");
        }
        let error = MarshalValue::parse(&file).unwrap_err().to_string();
        assert!(error.contains("symbol links"), "{error}");
        // A short symbol may be used any number of times.
        let mut file = vec![4, 8, b'[', 2, 0x11, 0x27, b':', 6, b'a'];
        file.extend(b";\0".repeat(10_000));
        assert!(MarshalValue::parse(&file).is_ok());
    }

    fn create_vxa_fixture() -> tempfile::TempDir {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let data_dir = dir.join("Data");
        fs::create_dir_all(&data_dir).unwrap();
        let bytes = build_test_fixture();
        fs::write(data_dir.join("Actors.rvdata2"), &bytes).unwrap();
        dir_guard
    }

    fn system_string(text: &str) -> MarshalValue {
        MarshalValue::Ivar {
            value: Box::new(MarshalValue::Str(text.into())),
            ivars: vec![(MarshalValue::Symbol("E".into()), MarshalValue::Bool(true))],
        }
    }

    fn system_strings(texts: &[&str]) -> MarshalValue {
        MarshalValue::Array(texts.iter().map(|text| system_string(text)).collect())
    }

    fn system_fixture() -> MarshalValue {
        let object = |class: &str, fields: Vec<(&str, MarshalValue)>| MarshalValue::Object {
            class: class.into(),
            ivars: fields.into_iter().map(|(k, v)| (k.into(), v)).collect(),
        };
        let terms = object(
            "RPG::System::Terms",
            vec![
                (
                    "@basic",
                    system_strings(&["Level", "Lv", "HP", "HP", "MP", "MP", "TP", "TP"]),
                ),
                (
                    "@params",
                    system_strings(&["Max HP", "Max MP", "ATK", "DEF", "MAT", "MDF", "AGI", "LUK"]),
                ),
                (
                    "@etypes",
                    system_strings(&["Weapon", "Shield", "Head", "Body", "Accessory"]),
                ),
                (
                    "@commands",
                    system_strings(&[
                        "Fight",
                        "Escape",
                        "Attack",
                        "Guard",
                        "Items",
                        "Skills",
                        "Equip",
                        "Status",
                        "Formation",
                        "Save",
                        "Game End",
                        "Weapons",
                        "Armor",
                        "Key Items",
                        "Equipment",
                        "Optimize",
                        "Clear",
                        "New Game",
                        "Continue",
                        "Shutdown",
                        "To Title",
                        "Cancel",
                        "Buy",
                    ]),
                ),
                ("@developer_note", system_string("Internal terms label")),
            ],
        );
        object(
            "RPG::System",
            vec![
                ("@game_title", system_string("Test Adventure")),
                ("@currency_unit", system_string("Gold")),
                ("@elements", system_strings(&["", "Physical", "Fire"])),
                ("@skill_types", system_strings(&["", "Special", "Magic"])),
                ("@weapon_types", system_strings(&["", "Axe", "Sword"])),
                ("@armor_types", system_strings(&["", "Light", "Heavy"])),
                ("@terms", terms),
                (
                    "@switches",
                    system_strings(&["", "Quest started", "Boss defeated"]),
                ),
                ("@variables", system_strings(&["", "Quest progress"])),
                ("@version_id", MarshalValue::Int(12345)),
                (
                    "@party_members",
                    MarshalValue::Array(vec![MarshalValue::Int(1)]),
                ),
                ("@opt_display_tp", MarshalValue::Bool(true)),
                ("@title1_name", system_string("TitleAsset")),
                (
                    "@unknown_data",
                    MarshalValue::UserDefined {
                        class: "Table".into(),
                        data: vec![0, 255, 12, 128],
                    },
                ),
            ],
        )
    }

    fn write_system_fixture(filename: &str, root: &MarshalValue) -> tempfile::TempDir {
        let dir = tempdir();
        fs::create_dir(dir.path().join("Data")).unwrap();
        fs::write(
            dir.path().join("Data").join(filename),
            root.try_serialize().unwrap(),
        )
        .unwrap();
        dir
    }

    #[test]
    fn test_system_vxa_extracts_all_ui_paths() {
        let dir = write_system_fixture("System.rvdata2", &system_fixture());
        let path = dir.path().join("Data/System.rvdata2");
        let plugin = RpgMakerVxaPlugin::new();
        let extraction = plugin.extract_with_diagnostics(&path).unwrap();
        assert!(extraction.complete);
        assert!(extraction.warnings.is_empty());
        assert_eq!(extraction.entries.len(), 54);

        let mut expected = vec![
            (
                "System.rvdata2#game_title".to_string(),
                "Test Adventure".to_string(),
            ),
            (
                "System.rvdata2#currency_unit".to_string(),
                "Gold".to_string(),
            ),
        ];
        let fixture = system_fixture();
        for (prefix, parent, fields) in [
            (
                "",
                &fixture,
                &["elements", "skill_types", "weapon_types", "armor_types"][..],
            ),
            (
                "terms.",
                fixture.get_ivar("@terms").unwrap(),
                &["basic", "params", "etypes", "commands"][..],
            ),
        ] {
            for field in fields {
                for (index, value) in parent
                    .get_ivar(&format!("@{field}"))
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                {
                    let text = value.as_str().unwrap();
                    if !text.is_empty() {
                        expected.push((
                            format!("System.rvdata2#{prefix}{field}#{index}"),
                            text.to_string(),
                        ));
                    }
                }
            }
        }
        let mut actual: Vec<_> = extraction
            .entries
            .iter()
            .map(|e| (e.id.clone(), e.source.clone()))
            .collect();
        expected.sort();
        actual.sort();
        assert_eq!(actual, expected);
        for entry in &extraction.entries {
            assert_eq!(entry.tags, ["system", "ui"]);
            assert_eq!(
                entry
                    .metadata
                    .get("format_id")
                    .and_then(|value| value.as_str()),
                Some("rpgmaker-vxa")
            );
            assert_eq!(entry.file_path, path);
        }
        let directory = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert!(directory.complete);
        assert!(directory.warnings.is_empty());
        assert_eq!(directory.entries.len(), 54);
        assert_eq!(
            plugin
                .extract(&path)
                .unwrap()
                .iter()
                .map(|e| &e.id)
                .collect::<Vec<_>>(),
            extraction.entries.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_system_vxa_skips_empty_strings_without_renumbering() {
        let mut root = system_fixture();
        *root.get_ivar_mut("@game_title").unwrap() = MarshalValue::Str("   ".into());
        let commands = root
            .get_ivar_mut("@terms")
            .unwrap()
            .get_ivar_mut("@commands")
            .unwrap();
        if let MarshalValue::Array(values) = commands {
            values[0] = system_string("");
            values[2] = system_string(" \t ");
        }
        let dir = write_system_fixture("System.rvdata2", &root);
        let entries = RpgMakerVxaPlugin::new().extract(dir.path()).unwrap();
        assert_eq!(entries.len(), 51);
        assert!(entries.iter().all(|e| !e.source.trim().is_empty()));
        assert!(entries
            .iter()
            .any(|e| e.id == "System.rvdata2#terms.commands#1" && e.source == "Escape"));
        assert!(entries
            .iter()
            .any(|e| e.id == "System.rvdata2#terms.commands#22" && e.source == "Buy"));
    }

    #[test]
    fn a_nil_slot_of_the_system_lists_is_left_out() {
        let mut root = system_fixture();
        for field in ["@elements", "@skill_types", "@weapon_types", "@armor_types"] {
            if let MarshalValue::Array(values) = root.get_ivar_mut(field).unwrap() {
                values[0] = MarshalValue::Nil;
            }
        }
        let dir = write_system_fixture("System.rvdata2", &root);
        let plugin = RpgMakerVxaPlugin::new();
        let extraction = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert!(extraction.complete, "{:?}", extraction.warnings);
        let mut rows = extraction.entries;
        rows.retain(|row| row.id == "System.rvdata2#elements#1");
        assert_eq!(rows[0].source, "Physical");
        rows[0].translation = Some("Físico".into());
        plugin.inject(dir.path(), &rows).unwrap();
        let again = plugin.extract(dir.path()).unwrap();
        assert!(again
            .iter()
            .any(|row| row.id == rows[0].id && row.source == "Físico"));
    }

    #[test]
    fn test_system_vxa_injection_preserves_other_ivars_and_encoding() {
        let dir = write_system_fixture("System.rvdata2", &system_fixture());
        let path = dir.path().join("Data/System.rvdata2");
        let original_bytes = fs::read(&path).unwrap();
        let original = MarshalValue::parse(&original_bytes).unwrap();
        let plugin = RpgMakerVxaPlugin::new();
        let mut entries = plugin.extract(&path).unwrap();
        assert_eq!(entries.len(), 54);
        for entry in &mut entries {
            if entry.id != "System.rvdata2#terms.commands#1" {
                entry.translation = Some(format!("Traducción: {}", entry.source));
            }
        }
        // Even supplied translations cannot write developer labels or empty slots.
        for (id, source) in [
            ("switches#1", "Quest started"),
            ("variables#1", "Quest progress"),
            ("title1_name", "TitleAsset"),
            ("elements#0", ""),
            ("terms.commands#999", "Missing"),
        ] {
            let mut entry = StringEntry::new(format!("System.rvdata2#{id}"), source, path.clone());
            entry.translation = Some("Do not write".into());
            entries.push(entry);
        }
        let report = plugin.inject(dir.path(), &entries).unwrap();
        assert_eq!(report.files_modified, 1);
        assert_eq!(report.strings_written, 53);
        assert_eq!(report.strings_skipped, 6);
        assert_eq!(report.skip_reasons.get("missing_target"), Some(&5));
        assert_eq!(report.skip_reasons.get("untranslated"), Some(&1));
        assert!(report.warnings.is_empty());

        let mut after = MarshalValue::parse(&fs::read(&path).unwrap()).unwrap();
        let reextracted = plugin.extract(&path).unwrap();
        assert_eq!(reextracted.len(), 54);
        for entry in &reextracted {
            let before = entries.iter().find(|e| e.id == entry.id).unwrap();
            assert_eq!(
                entry.source,
                before
                    .translation
                    .as_ref()
                    .unwrap_or(&before.source)
                    .as_str()
            );
            // Restore only the translated string payloads. Exact whole-file equality
            // below checks every other ivar, empty slot, ordering and encoding wrapper.
            let mut parts = entry.id.split('#').skip(1);
            let mut value = &mut after;
            for field in parts.next().unwrap().split('.') {
                value = value.get_ivar_mut(&format!("@{field}")).unwrap();
            }
            if let Some(index) = parts.next() {
                let MarshalValue::Array(values) = value else {
                    panic!("expected string array")
                };
                value = values[index.parse::<usize>().unwrap()].value_mut();
            }
            let MarshalValue::Str(text) = value.value_mut() else {
                panic!("expected string")
            };
            *text = before.source.clone();
        }
        for field in [
            "@switches",
            "@variables",
            "@version_id",
            "@party_members",
            "@opt_display_tp",
            "@title1_name",
            "@unknown_data",
        ] {
            assert_eq!(
                format!("{:?}", after.get_ivar(field)),
                format!("{:?}", original.get_ivar(field)),
                "changed {field}"
            );
        }
        assert_eq!(after.try_serialize().unwrap(), original_bytes);
    }

    fn assert_invalid_system(root: &MarshalValue, diagnostic: &str) {
        let dir = write_system_fixture("System.rvdata2", root);
        let file_path = dir.path().join("Data/System.rvdata2");
        let original = fs::read(&file_path).unwrap();
        let plugin = RpgMakerVxaPlugin::new();
        for path in [
            dir.path().to_path_buf(),
            dir.path().join("Data/System.rvdata2"),
        ] {
            let extraction = plugin.extract_with_diagnostics(&path).unwrap();
            assert!(
                extraction.entries.is_empty(),
                "unexpected rows for {diagnostic}"
            );
            assert!(!extraction.complete, "missing diagnostic for {diagnostic}");
            assert_eq!(extraction.warnings.len(), 1);
            assert!(extraction.warnings[0].contains("System.rvdata2"));
            assert!(
                extraction.warnings[0].contains(diagnostic),
                "{:?}",
                extraction.warnings
            );
            assert!(plugin.extract(&path).unwrap().is_empty());
        }
        let mut entry = StringEntry::new("System.rvdata2#currency_unit", "Gold", file_path.clone());
        entry.translation = Some("Oro".into());
        let report = plugin.inject(dir.path(), &[entry]).unwrap();
        assert_eq!(report.files_modified, 0);
        assert_eq!(report.strings_written, 0);
        assert_eq!(report.strings_skipped, 1);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains(diagnostic));
        assert_eq!(fs::read(file_path).unwrap(), original);
    }

    #[test]
    fn test_system_vxa_diagnoses_missing_and_malformed_fields() {
        let mut missing_terms = system_fixture();
        if let MarshalValue::Object { ivars, .. } = &mut missing_terms {
            ivars.remove("@terms");
        }
        assert_invalid_system(&missing_terms, "terms");
        for (parent, fields) in [
            (
                "",
                &["@elements", "@skill_types", "@weapon_types", "@armor_types"][..],
            ),
            ("@terms", &["@basic", "@params", "@etypes", "@commands"][..]),
        ] {
            for field in fields {
                for invalid in [
                    MarshalValue::Nil,
                    MarshalValue::Str("not an array".into()),
                    MarshalValue::Array(vec![MarshalValue::Int(42)]),
                ] {
                    let mut root = system_fixture();
                    let target = if parent.is_empty() {
                        &mut root
                    } else {
                        root.get_ivar_mut(parent).unwrap()
                    };
                    *target.get_ivar_mut(field).unwrap() = invalid;
                    assert_invalid_system(&root, field.trim_start_matches('@'));
                }
                let mut root = system_fixture();
                let target = if parent.is_empty() {
                    &mut root
                } else {
                    root.get_ivar_mut(parent).unwrap()
                };
                if let MarshalValue::Object { ivars, .. } = target {
                    ivars.remove(*field);
                }
                assert_invalid_system(&root, field.trim_start_matches('@'));
            }
        }
        for field in ["@game_title", "@currency_unit"] {
            let mut root = system_fixture();
            *root.get_ivar_mut(field).unwrap() = MarshalValue::Int(42);
            assert_invalid_system(&root, field.trim_start_matches('@'));
            if let MarshalValue::Object { ivars, .. } = &mut root {
                ivars.remove(field);
            }
            assert_invalid_system(&root, field.trim_start_matches('@'));
        }
    }

    #[test]
    fn test_system_vxa_diagnoses_unexpected_objects() {
        // A root that is not RPG::System is not a VX Ace System file: it keeps
        // the pre-System behaviour (no rows, complete, no warning).
        let mut wrong_class = system_fixture();
        if let MarshalValue::Object { class, .. } = &mut wrong_class {
            *class = "Custom::System".into();
        }
        for root in [MarshalValue::Nil, MarshalValue::Array(vec![]), wrong_class] {
            let dir = write_system_fixture("System.rvdata2", &root);
            let extraction = RpgMakerVxaPlugin::new()
                .extract_with_diagnostics(dir.path())
                .unwrap();
            assert!(extraction.complete, "{:?}", extraction.warnings);
            assert!(extraction.warnings.is_empty());
            assert!(extraction.entries.is_empty());
        }
        // A real RPG::System with a malformed @terms still reports a diagnostic.
        for invalid in [
            MarshalValue::Nil,
            MarshalValue::Array(vec![]),
            MarshalValue::Object {
                class: "Custom::Terms".into(),
                ivars: HashMap::new(),
            },
        ] {
            let mut root = system_fixture();
            *root.get_ivar_mut("@terms").unwrap() = invalid;
            assert_invalid_system(&root, "terms");
        }
    }

    fn assert_legacy_system_ignored(ext: &str) {
        let filename = format!("System.{ext}");
        let mut root = system_fixture();
        if let MarshalValue::Object { ivars, .. } = &mut root {
            let terms = ivars.remove("@terms").unwrap();
            ivars.insert("@words".into(), terms);
        }
        let dir = write_system_fixture(&filename, &root);
        let path = dir.path().join("Data").join(&filename);
        let original = fs::read(&path).unwrap();
        let plugin = RpgMakerVxaPlugin::new();
        for target in [dir.path(), path.as_path()] {
            let extraction = plugin.extract_with_diagnostics(target).unwrap();
            assert!(extraction.complete);
            assert!(extraction.entries.is_empty());
            assert!(extraction.warnings.is_empty());
        }
        let mut entry = StringEntry::new(format!("{filename}#currency_unit"), "Gold", path.clone());
        entry.translation = Some("Oro".into());
        let report = plugin.inject(dir.path(), &[entry]).unwrap();
        assert_eq!(report.strings_written, 0);
        assert_eq!(report.strings_skipped, 1);
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[test]
    fn test_system_vxa_non_system_root_stays_complete_without_rows() {
        // The RGSS oracle ships a placeholder System.rvdata2 (["SYSTEM", 17]).
        let root = MarshalValue::Array(vec![
            MarshalValue::Str("SYSTEM".into()),
            MarshalValue::Int(17),
        ]);
        let dir = write_system_fixture("System.rvdata2", &root);
        let extraction = RpgMakerVxaPlugin::new()
            .extract_with_diagnostics(dir.path())
            .unwrap();
        assert!(extraction.complete, "{:?}", extraction.warnings);
        assert!(extraction.warnings.is_empty());
        assert!(extraction.entries.is_empty());
    }

    #[test]
    fn the_menu_words_of_xp_and_vx_are_translated() {
        for (filename, field, class) in [
            ("System.rxdata", "words", "RPG::System::Words"),
            ("System.rvdata", "terms", "RPG::System::Terms"),
        ] {
            let system = |attack: &str, currency: &str| MarshalValue::OrderedObject {
                kind: b'o',
                class: Box::new(MarshalValue::Symbol("RPG::System".into())),
                ivars: vec![
                    (
                        MarshalValue::Symbol("@title_name".into()),
                        MarshalValue::Str("001-Title01".into()),
                    ),
                    (
                        MarshalValue::Symbol(format!("@{field}")),
                        MarshalValue::OrderedObject {
                            kind: b'o',
                            class: Box::new(MarshalValue::Symbol(class.into())),
                            ivars: [("@attack", attack), ("@guard", ""), ("@gold", currency)]
                                .map(|(name, text)| {
                                    let name = MarshalValue::Symbol(name.into());
                                    (name, MarshalValue::Str(text.into()))
                                })
                                .into(),
                        },
                    ),
                ],
            };
            let dir = write_system_fixture(filename, &system("Attack", "Gold"));
            let plugin = RpgMakerVxaPlugin::new();
            let mut rows = plugin.extract(dir.path()).unwrap();
            let found: Vec<_> = rows.iter().map(|row| (&*row.id, &*row.source)).collect();
            let id = |name: &str| format!("{filename}#{field}.{name}");
            assert_eq!(found, [(&*id("attack"), "Attack"), (&*id("gold"), "Gold")]);
            rows[0].translation = Some("Atacar".into());
            let report = plugin.inject(dir.path(), &rows).unwrap();
            assert_eq!((report.strings_written, report.strings_skipped), (1, 1));
            assert_eq!(
                fs::read(dir.path().join("Data").join(filename)).unwrap(),
                system("Atacar", "Gold").try_serialize().unwrap()
            );
        }
    }

    #[test]
    fn a_vx_system_of_another_layout_gives_no_rows() {
        assert_legacy_system_ignored("rvdata");
    }

    #[test]
    fn an_xp_system_of_another_layout_gives_no_rows() {
        assert_legacy_system_ignored("rxdata");
    }

    #[test]
    fn test_extract_diagnostics_warns_on_corrupt_marshal() {
        let dir = create_vxa_fixture();
        let plugin = RpgMakerVxaPlugin::new();
        let clean = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert!(clean.complete);
        assert!(clean.warnings.is_empty());
        assert!(clean.entries.iter().any(|e| e.source == "TestHero"));

        let corrupt = dir.path().join("Data").join("Map999.rvdata2");
        fs::write(&corrupt, b"not Marshal").unwrap();
        assert!(plugin.extract_with_diagnostics(&corrupt).is_err());
        let partial = plugin.extract_with_diagnostics(dir.path()).unwrap();
        assert_eq!(
            partial
                .entries
                .iter()
                .map(|e| (&e.id, &e.source))
                .collect::<Vec<_>>(),
            clean
                .entries
                .iter()
                .map(|e| (&e.id, &e.source))
                .collect::<Vec<_>>()
        );
        assert!(!partial.complete);
        assert_eq!(partial.warnings.len(), 1);
        assert!(partial.warnings[0].contains("Map999.rvdata2"));
    }

    #[test]
    fn message_block_keeps_speaker_line_apart_from_dialogue() {
        let line = |text: &str| make_cmd(401, vec![MarshalValue::Str(text.into())]);
        let lines_of = |list: &[MarshalValue]| -> Vec<String> {
            list.iter()
                .take_while(|c| cmd_code(c) == Some(401))
                .filter_map(cmd_first_str)
                .collect()
        };
        let body = "\"Bueno, bien. Vine aquí para quedar embarazada. Otra cuestión es si eres hijo de tu marido.\"";
        let mut list = vec![
            line("Man"),
            line("\"Well, good. I came here to be pregnant."),
            line("It's another matter whether you're your husband's child.\""),
            make_cmd(0, vec![]),
        ];
        let mut next_object_id = 100;
        RpgMakerVxaPlugin::apply_message_block(
            &mut list,
            0,
            &format!("hombre\n{body}"),
            Message101Role::FaceHeader,
            &mut next_object_id,
        );
        let lines = lines_of(&list);
        assert_eq!(lines[0], "Hombre", "{lines:?}");
        assert!(lines.len() > 2, "{lines:?}");
        assert_eq!(lines[1..].join(" "), body);
        assert_eq!(cmd_code(list.last().unwrap()), Some(0));

        // Without a speaker line the whole box still flows as one paragraph.
        let mut list = vec![
            line("Hello there,"),
            line("my friend."),
            make_cmd(0, vec![]),
        ];
        RpgMakerVxaPlugin::apply_message_block(
            &mut list,
            0,
            "Hola\nallí, amigo mío.",
            Message101Role::FaceHeader,
            &mut next_object_id,
        );
        assert_eq!(lines_of(&list), vec!["Hola allí, amigo mío."]);

        // The blank lines of the source stay.
        let mut list = vec![
            line("Hello there, my old friend."),
            line("How are you?"),
            line(""),
            line("Fourth line of it."),
            make_cmd(0, vec![]),
        ];
        RpgMakerVxaPlugin::apply_message_block(
            &mut list,
            0,
            "Hola, viejo amigo.\n¿Qué tal?\n\nCuarta línea.",
            Message101Role::FaceHeader,
            &mut next_object_id,
        );
        let lines = lines_of(&list);
        assert_eq!(lines[lines.len() - 2..], ["", "Cuarta línea."], "{lines:?}");
    }

    fn make_cmd(code: i64, params: Vec<MarshalValue>) -> MarshalValue {
        MarshalValue::Object {
            class: "RPG::EventCommand".to_string(),
            ivars: {
                let mut m = HashMap::new();
                m.insert("@code".to_string(), MarshalValue::Int(code));
                m.insert("@indent".to_string(), MarshalValue::Int(0));
                m.insert("@parameters".to_string(), MarshalValue::Array(params));
                m
            },
        }
    }

    fn create_event_fixture(filename: &str, commands: Vec<MarshalValue>) -> tempfile::TempDir {
        let object = |class: &str, field: &str, value| MarshalValue::Object {
            class: class.into(),
            ivars: HashMap::from([(field.into(), value)]),
        };
        let list = MarshalValue::Array(commands);
        let root = if filename.starts_with("Map") {
            let page = object("RPG::Event::Page", "@list", list);
            let event = object("RPG::Event", "@pages", MarshalValue::Array(vec![page]));
            object(
                "RPG::Map",
                "@events",
                MarshalValue::Hash(vec![(MarshalValue::Int(1), event)]),
            )
        } else {
            MarshalValue::Array(vec![
                MarshalValue::Nil,
                object("RPG::CommonEvent", "@list", list),
            ])
        };
        let dir = tempdir();
        fs::create_dir(dir.path().join("Data")).unwrap();
        fs::write(
            dir.path().join("Data").join(filename),
            root.try_serialize().unwrap(),
        )
        .unwrap();
        dir
    }

    fn fixture_event_list(root: &MarshalValue) -> &[MarshalValue] {
        let event = if let Some(MarshalValue::Hash(events)) = root.get_ivar("@events") {
            &events[0].1
        } else {
            &root.as_array().unwrap()[1]
        };
        let page = event
            .get_ivar("@pages")
            .and_then(MarshalValue::as_array)
            .map_or(event, |pages| &pages[0]);
        page.get_ivar("@list").unwrap().as_array().unwrap()
    }

    fn fixture_message_id(filename: &str, index: usize) -> String {
        if filename.starts_with("Map") {
            format!("{filename}#0#event_1#page_0#cmd_{index}#msg")
        } else {
            format!("{filename}#1#cmd_{index}#msg")
        }
    }

    fn face_header(face: &str) -> MarshalValue {
        make_cmd(
            101,
            vec![
                MarshalValue::Str(face.into()),
                MarshalValue::Int(3),
                MarshalValue::Int(1),
                MarshalValue::Int(2),
            ],
        )
    }

    fn assert_face_header_extraction(ext: &str, stem: &str) {
        let filename = format!("{stem}.{ext}");
        for face in ["Actor1", "", "   "] {
            for lines in [vec!["Hello"], vec!["Hello", "Second line"]] {
                let mut list = vec![face_header(face)];
                list.extend(
                    lines
                        .iter()
                        .map(|line| make_cmd(401, vec![MarshalValue::Str((*line).into())])),
                );
                // A header with no dialogue must never become a row either.
                list.extend([face_header("UnusedFace"), make_cmd(0, vec![])]);
                let dir = create_event_fixture(&filename, list);
                let entries = RpgMakerVxaPlugin::new().extract(dir.path()).unwrap();
                assert_eq!(entries[0].source, lines.join("\n"));
                assert_eq!(entries.len(), 1, "{filename}, face {face:?}");
                // Preserve the existing empty-face scheme: first 401, not 101.
                assert_eq!(entries[0].id, fixture_message_id(&filename, 1));
            }
        }
    }

    fn assert_face_header_injection(ext: &str, stem: &str) {
        let filename = format!("{stem}.{ext}");
        let plugin = RpgMakerVxaPlugin::new();
        for face in ["Actor1", ""] {
            for lines in [vec!["Hello"], vec!["Hello", "Second line"]] {
                for translation in [
                    "Hola",
                    "Una traducción bastante larga para ocupar varias líneas y comprobar que se conserva la cara del personaje.",
                ] {
                    let mut list = vec![face_header(face)];
                    list.extend(
                        lines
                            .iter()
                            .map(|line| make_cmd(401, vec![MarshalValue::Str((*line).into())])),
                    );
                    let choice_index = list.len();
                    list.extend([
                        make_cmd(
                            102,
                            vec![MarshalValue::Array(vec![MarshalValue::Str("Yes".into())])],
                        ),
                        make_cmd(402, vec![MarshalValue::Int(0), MarshalValue::Str("Yes".into())]),
                        face_header("A_very_long_face_asset_name_that_must_not_set_the_message_width"),
                        make_cmd(401, vec![MarshalValue::Str("Later".into())]),
                        make_cmd(0, vec![]),
                    ]);
                    let dir = create_event_fixture(&filename, list);
                    let path = dir.path().join("Data").join(&filename);
                    let before = MarshalValue::parse(&fs::read(&path).unwrap()).unwrap();
                    let headers = |root: &MarshalValue| {
                        fixture_event_list(root)
                            .iter()
                            .filter(|cmd| cmd_code(cmd) == Some(101))
                            .map(|cmd| cmd.get_ivar("@parameters").unwrap().try_serialize().unwrap())
                            .collect::<Vec<_>>()
                    };
                    let mut first = StringEntry::new(
                        fixture_message_id(&filename, 1),
                        lines.join("\n"),
                        path.clone(),
                    );
                    first.translation = Some(translation.into());
                    let mut later = StringEntry::new(
                        fixture_message_id(&filename, choice_index + 3),
                        "Later",
                        path.clone(),
                    );
                    later.translation = Some(translation.into());
                    let mut entries = vec![first, later];
                    if stem.starts_with("Map") {
                        let mut choice = StringEntry::new(
                            format!("{filename}#0#event_1#page_0#cmd_{choice_index}#choice_0"),
                            "Yes",
                            path.clone(),
                        );
                        choice.translation = Some("Sí".into());
                        entries.push(choice);
                    }
                    let report = plugin.inject(dir.path(), &entries).unwrap();
                    assert_eq!(report.strings_skipped, 0, "{filename}: {report:?}");
                    assert_eq!(report.strings_written, entries.len());
                    let after = MarshalValue::parse(&fs::read(&path).unwrap()).unwrap();
                    // Compare all four parameters as Marshal bytes, not just face text.
                    assert_eq!(headers(&before), headers(&after));
                    let expected = crate::rpgmaker_mv::wrap_message(translation, 40);
                    let list = fixture_event_list(&after);
                    assert_eq!(list.len(), expected.len() * 2 + 5);
                    assert_eq!(cmd_code(&list[0]), Some(101));
                    for (index, line) in expected.iter().enumerate() {
                        assert_eq!(cmd_code(&list[index + 1]), Some(401));
                        assert_eq!(cmd_first_str(&list[index + 1]).as_ref(), Some(line));
                    }
                    let branch = list.iter().find(|cmd| cmd_code(cmd) == Some(402)).unwrap();
                    let old_branch = fixture_event_list(&before)
                        .iter()
                        .find(|cmd| cmd_code(cmd) == Some(402))
                        .unwrap();
                    assert_eq!(
                        branch.get_ivar("@parameters").unwrap().try_serialize().unwrap(),
                        old_branch.get_ivar("@parameters").unwrap().try_serialize().unwrap()
                    );
                    let reextracted = plugin.extract(dir.path()).unwrap();
                    let messages: Vec<_> = reextracted.iter().filter(|e| e.id.ends_with("#msg")).collect();
                    assert_eq!(messages.len(), 2);
                    assert_eq!(messages[0].id, fixture_message_id(&filename, 1));
                    for message in messages {
                        assert_eq!(message.source, expected.join("\n"));
                    }
                    if stem.starts_with("Map") {
                        assert!(reextracted.iter().any(|e| e.source == "Sí"));
                    }
                }
            }
        }
    }

    /// Common events hold the shops, hubs and menus of many games.
    #[test]
    fn choices_are_translated_in_maps_and_common_events() {
        for filename in [
            "Map001.rxdata",
            "Map001.rvdata2",
            "CommonEvents.rxdata",
            "CommonEvents.rvdata",
            "CommonEvents.rvdata2",
        ] {
            let choices = ["Buy", "", "Leave"].map(|text| MarshalValue::Str(text.into()));
            let dir = create_event_fixture(
                filename,
                vec![
                    make_cmd(
                        102,
                        vec![MarshalValue::Array(choices.to_vec()), MarshalValue::Int(1)],
                    ),
                    make_cmd(
                        402,
                        vec![MarshalValue::Int(0), MarshalValue::Str("Buy".into())],
                    ),
                    make_cmd(0, vec![]),
                ],
            );
            let plugin = RpgMakerVxaPlugin::new();
            let mut rows = plugin.extract(dir.path()).unwrap();
            let prefix = fixture_message_id(filename, 0).replace("#msg", "");
            assert_eq!(
                rows.iter()
                    .map(|row| (row.id.clone(), row.source.as_str(), row.tags.clone()))
                    .collect::<Vec<_>>(),
                [
                    (format!("{prefix}#choice_0"), "Buy", vec!["menu".into()]),
                    (format!("{prefix}#choice_2"), "Leave", vec!["menu".into()]),
                ]
            );
            rows[1].translation = Some("Salir".into());
            let report = plugin.inject(dir.path(), &rows).unwrap();
            assert_eq!(report.strings_written, 1);
            let again = plugin.extract(dir.path()).unwrap();
            assert_eq!(
                again
                    .iter()
                    .map(|row| row.source.as_str())
                    .collect::<Vec<_>>(),
                ["Buy", "Salir"]
            );
        }
    }

    /// `Scripts.rvdata2` with these scripts, as the editor writes it.
    fn scripts_file(scripts: &[(&str, &str)]) -> Vec<u8> {
        let scripts = scripts.iter().map(|(name, code)| {
            let mut zip = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
            std::io::Write::write_all(&mut zip, code.as_bytes()).unwrap();
            MarshalValue::Array(vec![
                MarshalValue::Int(7),
                system_string(name),
                MarshalValue::BinaryString(zip.finish().unwrap()),
            ])
        });
        let root = MarshalValue::Array(scripts.collect());
        root.try_serialize().unwrap()
    }

    fn code_of(file: &[u8], script: usize) -> String {
        let root = MarshalValue::parse(file).unwrap();
        let script = root.as_array().unwrap()[script].as_array().unwrap();
        let MarshalValue::BinaryString(zipped) = script[2].value() else {
            panic!("the code is not binary");
        };
        std::io::read_to_string(flate2::read::ZlibDecoder::new(&zipped[..])).unwrap()
    }

    #[test]
    fn the_messages_of_the_vocab_script_are_translated() {
        let code = |buy: &str, damage: &str, gold: &str, own: &str| {
            format!(
                "# ** Vocab\r\nBefore = \"No\"\r\nmodule Vocab\r\n  # Shop\r\n  ShopBuy  = {buy}\r\n  \
                 #Old = \"Old\"\r\n=begin\r\n  Note = \"Note\"\r\n=end\r\n  ActorDamage = {damage} # hit\r\n  \
                 ObtainGold = {gold}\r\n  Joined = \"One\" + \"two\"\r\n  Live = \"Hi #{{name}}\"\r\n  \
                 Only = \"%s: %d\"\r\n  Twice = 'A'\r\n  Twice = {own}\r\n  def self.hp\r\n    \
                 Inner = \"No\"\r\n  end\r\nend\r\nAfter = \"No\"\r\n"
            )
        };
        let original = code(
            "\"Buy\"",
            "\"%s took %s damage!\"",
            r#""%s\\G \"found\"!""#,
            r"'It\'s \V[1]'",
        );
        let other = "class Shop\n  Title = \"Shop\"\nend\n";
        for filename in ["Scripts.rvdata2", "Scripts.rvdata"] {
            let game = tempdir();
            fs::create_dir(game.path().join("Data")).unwrap();
            let path = game.path().join("Data").join(filename);
            fs::write(
                &path,
                scripts_file(&[("Main", other), ("Vocab", &original)]),
            )
            .unwrap();
            let plugin = RpgMakerVxaPlugin::new();
            let mut rows = plugin.extract(game.path()).unwrap();
            let found: Vec<_> = rows.iter().map(|row| (&*row.id, &*row.source)).collect();
            let id = |name: &str| format!("{filename}#1#vocab#{name}");
            assert_eq!(
                found,
                [
                    (&*id("ShopBuy"), "Buy"),
                    (&*id("ActorDamage"), "%s took %s damage!"),
                    (&*id("ObtainGold"), r#"%s\G "found"!"#),
                    (&*id("Twice"), r"It's \V[1]"),
                ]
            );
            let texts = [
                "Comprar",
                "¡%s recibe %s de daño!",
                r#"¡%s\G "aquí"!"#,
                "#{exit}\n\\V[1]",
            ];
            for (row, text) in rows.iter_mut().zip(texts) {
                row.translation = Some(text.into());
            }
            let report = plugin.inject(game.path(), &rows).unwrap();
            assert_eq!((report.strings_written, report.strings_skipped), (4, 0));
            let written = fs::read(&path).unwrap();
            let expected = code(
                "\"Comprar\"",
                "\"¡%s recibe %s de daño!\"",
                r#""¡%s\\G \"aquí\"!""#,
                r#""\#{exit}\n\\V[1]""#,
            );
            assert_eq!(code_of(&written, 1), expected);
            assert_eq!(code_of(&written, 0), other);
            let again = plugin.extract(game.path()).unwrap();
            assert!(again
                .iter()
                .zip(texts)
                .all(|(row, text)| row.source == text));
        }
    }

    /// The lines inside a longer text look like constants, but they are not code.
    #[test]
    fn a_vocab_text_of_several_lines_ends_the_search() {
        for help in [
            "\"Keys:\n  A = 'confirm'\n  \"",
            "<<TEXT\n  A = 'confirm'\nTEXT",
            "%q(\n  A = 'confirm'\n)",
            "'Keys' + \"\n  A = 'confirm'\n  \"",
        ] {
            let game = tempdir();
            let path = game.path().join("Scripts.rvdata2");
            let code = format!(
                "module Vocab\n  Buy = \"Buy\" # it's\n  Sell = 'Sell'\n  Help = {help}\nend\n"
            );
            fs::write(&path, scripts_file(&[("Vocab", &code)])).unwrap();
            let rows = RpgMakerVxaPlugin::new().extract(&path).unwrap();
            let texts: Vec<_> = rows.iter().map(|row| row.source.as_str()).collect();
            assert_eq!(texts, ["Buy", "Sell"], "{help}");
        }
    }

    /// `sprintf` stops the game when a message asks for another value.
    #[test]
    fn a_vocab_message_keeps_the_values_of_the_game() {
        let game = tempdir();
        let path = game.path().join("Scripts.rvdata2");
        let original = scripts_file(&[("Vocab", "module Vocab\n  Hit = \"%s lost %d%%!\"\nend\n")]);
        for (text, valid) in [
            ("¡%s pierde un %d%%!", true),
            ("¡%s pierde un %d%!", false),
            ("¡%d%% menos para %s!", false),
            ("¡%s pierde!", false),
            ("¡%s pierde un %d%% %!", false),
        ] {
            fs::write(&path, &original).unwrap();
            let plugin = RpgMakerVxaPlugin::new();
            let mut rows = plugin.extract(&path).unwrap();
            assert_eq!(rows.len(), 1);
            rows[0].translation = Some(text.into());
            let report = plugin.inject(&path, &rows).unwrap();
            assert_eq!(report.strings_written, usize::from(valid), "{text}");
            if !valid {
                assert_eq!(report.skip_reasons["invalid_placeholders"], 1, "{text}");
                assert_eq!(fs::read(&path).unwrap(), original);
            }
        }
    }

    /// "{name} falls!", "{enemy} is defeated!": battle text of every fight.
    #[test]
    fn the_four_messages_of_a_state_are_translated() {
        let fields = ["@name", "@message1", "@message2", "@message3", "@message4"];
        let state = MarshalValue::Object {
            class: "RPG::State".into(),
            ivars: fields
                .map(|field| (field.into(), MarshalValue::Str(format!("text of {field}"))))
                .into(),
        };
        let root = MarshalValue::Array(vec![MarshalValue::Nil, state]);
        for filename in ["States.rvdata", "States.rvdata2"] {
            let dir = tempdir();
            fs::create_dir(dir.path().join("Data")).unwrap();
            let path = dir.path().join("Data").join(filename);
            fs::write(&path, root.try_serialize().unwrap()).unwrap();
            let plugin = RpgMakerVxaPlugin::new();
            let mut rows = plugin.extract(dir.path()).unwrap();
            assert_eq!(
                rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
                fields.map(|field| format!("{filename}#1#{field}"))
            );
            for row in &mut rows {
                row.translation = Some(format!("ES {}", row.source));
            }
            assert_eq!(plugin.inject(dir.path(), &rows).unwrap().strings_written, 5);
            for (row, field) in plugin.extract(dir.path()).unwrap().iter().zip(fields) {
                assert_eq!(row.source, format!("ES text of {field}"));
            }
        }
    }

    #[test]
    fn test_vx_face_header_map_extraction() {
        assert_face_header_extraction("rvdata", "Map001");
    }

    #[test]
    fn test_vxa_face_header_map_extraction() {
        assert_face_header_extraction("rvdata2", "Map001");
    }

    #[test]
    fn test_vx_face_header_common_events_extraction() {
        assert_face_header_extraction("rvdata", "CommonEvents");
    }

    #[test]
    fn test_vxa_face_header_common_events_extraction() {
        assert_face_header_extraction("rvdata2", "CommonEvents");
    }

    #[test]
    fn test_vx_face_header_map_injection() {
        assert_face_header_injection("rvdata", "Map001");
    }

    #[test]
    fn test_vxa_face_header_map_injection() {
        assert_face_header_injection("rvdata2", "Map001");
    }

    #[test]
    fn test_vx_face_header_common_events_injection() {
        assert_face_header_injection("rvdata", "CommonEvents");
    }

    #[test]
    fn test_vxa_face_header_common_events_injection() {
        assert_face_header_injection("rvdata2", "CommonEvents");
    }

    #[test]
    fn test_face_header_legacy_ids_cannot_overwrite_101() {
        for ext in ["rvdata", "rvdata2"] {
            for stem in ["Map001", "CommonEvents"] {
                let filename = format!("{stem}.{ext}");
                let dir = create_event_fixture(
                    &filename,
                    vec![
                        face_header("Actor1"),
                        make_cmd(401, vec![MarshalValue::Str("Hello".into())]),
                    ],
                );
                let path = dir.path().join("Data").join(&filename);
                let bytes = fs::read(&path).unwrap();
                let mut old = StringEntry::new(
                    fixture_message_id(&filename, 0),
                    "Actor1\nHello",
                    path.clone(),
                );
                old.translation = Some("Hola".into());
                let plugin = RpgMakerVxaPlugin::new();
                let report = plugin.inject(dir.path(), &[old.clone()]).unwrap();
                assert_eq!(report.strings_written, 0);
                assert_eq!(report.skip_reasons.get("missing_target"), Some(&1));
                assert_eq!(fs::read(&path).unwrap(), bytes);

                // Even internal/legacy per-line operations must respect the engine.
                for id in [old.id.clone(), old.id.trim_end_matches("#msg").to_string()] {
                    let mut root = MarshalValue::parse(&bytes).unwrap();
                    let mut entry = old.clone();
                    entry.id = id;
                    RpgMakerVxaPlugin::apply_translations(&mut root, &filename, &[entry]);
                    assert_eq!(root.try_serialize().unwrap(), bytes);
                }
            }
        }
    }

    #[test]
    fn test_face_header_id_change_merge_impact() {
        use locust_core::database::Database;

        let filename = "Map001.rvdata2";
        let dir = create_event_fixture(
            filename,
            vec![
                face_header("Actor1"),
                make_cmd(401, vec![MarshalValue::Str("Hello".into())]),
            ],
        );
        let path = dir.path().join("Data").join(filename);
        let mut old = StringEntry::new(fixture_message_id(filename, 0), "Actor1\nHello", path);
        old.translation = Some("Hola".into());
        let current = RpgMakerVxaPlugin::new().extract(dir.path()).unwrap();
        for partial in [false, true] {
            let db = Database::open_in_memory().unwrap();
            db.save_entries(&[old.clone()]).unwrap();
            let stats = if partial {
                db.merge_entries_preserving_missing(&current).unwrap()
            } else {
                db.merge_entries(&current).unwrap()
            };
            assert_eq!(stats.added, 1);
            assert_eq!(stats.removed, usize::from(!partial));
            assert_eq!(stats.stale_source_reset, 0);
            assert_eq!(stats.preserved_translations, 0);
            assert_eq!(stats.lost_translations, usize::from(!partial));
            let new = db
                .get_entry(&fixture_message_id(filename, 1))
                .unwrap()
                .unwrap();
            assert_eq!(new.source, "Hello");
            assert_eq!(new.translation, None);
            let saved_old = db.get_entry(&old.id).unwrap();
            assert_eq!(saved_old.is_some(), partial);
            if let Some(saved_old) = saved_old {
                assert_eq!(saved_old.translation.as_deref(), Some("Hola"));
            }
        }
    }

    #[test]
    fn test_xp_101_text_and_empty_line_ids_stay_stable() {
        for stem in ["Map001", "CommonEvents"] {
            for first in ["First line", ""] {
                let filename = format!("{stem}.rxdata");
                let dir = create_event_fixture(
                    &filename,
                    vec![
                        make_cmd(101, vec![MarshalValue::Str(first.into())]),
                        make_cmd(401, vec![MarshalValue::Str("Continuation".into())]),
                        make_cmd(0, vec![]),
                    ],
                );
                let plugin = RpgMakerVxaPlugin::new();
                let mut entries = plugin.extract(dir.path()).unwrap();
                assert_eq!(entries.len(), 1);
                let anchor = usize::from(first.is_empty());
                assert_eq!(entries[0].id, fixture_message_id(&filename, anchor));
                assert_eq!(
                    entries[0].source,
                    if first.is_empty() {
                        "Continuation"
                    } else {
                        "First line\nContinuation"
                    }
                );
                entries[0].translation = Some("Hola".into());
                assert_eq!(
                    plugin.inject(dir.path(), &entries).unwrap().strings_written,
                    1
                );
                let bytes = fs::read(dir.path().join("Data").join(&filename)).unwrap();
                let root = MarshalValue::parse(&bytes).unwrap();
                let list = fixture_event_list(&root);
                assert_eq!(cmd_code(&list[0]), Some(101));
                assert_eq!(
                    cmd_first_str(&list[0]).as_deref(),
                    Some(if first.is_empty() { "" } else { "Hola" })
                );
                assert_eq!(list.len(), anchor + 2);
                let after = plugin.extract(dir.path()).unwrap();
                assert_eq!(after[0].id, entries[0].id);
                assert_eq!(after[0].source, "Hola");
            }
        }
    }

    /// XP-style map: Show Text (101) carries the first line, 401s continue it.
    fn create_xp_map_fixture() -> tempfile::TempDir {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let data_dir = dir.join("Data");
        fs::create_dir_all(&data_dir).unwrap();

        let list = MarshalValue::Array(vec![
            make_cmd(
                101,
                vec![MarshalValue::Str("Hello there, brave".to_string())],
            ),
            make_cmd(
                401,
                vec![MarshalValue::Str("adventurer of the realm!".to_string())],
            ),
            make_cmd(0, vec![]),
        ]);
        let page = MarshalValue::Object {
            class: "RPG::Event::Page".to_string(),
            ivars: {
                let mut m = HashMap::new();
                m.insert("@list".to_string(), list);
                m
            },
        };
        let event = MarshalValue::Object {
            class: "RPG::Event".to_string(),
            ivars: {
                let mut m = HashMap::new();
                m.insert("@pages".to_string(), MarshalValue::Array(vec![page]));
                m
            },
        };
        let map = MarshalValue::Object {
            class: "RPG::Map".to_string(),
            ivars: {
                let mut m = HashMap::new();
                m.insert(
                    "@events".to_string(),
                    MarshalValue::Hash(vec![(MarshalValue::Int(1), event)]),
                );
                m
            },
        };
        fs::write(data_dir.join("Map001.rxdata"), map.try_serialize().unwrap()).unwrap();
        dir_guard
    }

    #[test]
    fn test_xp_message_block_extract_and_rewrap() {
        let dir_guard = create_xp_map_fixture();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RpgMakerVxaPlugin::new();
        let entries = plugin.extract(&dir).unwrap();

        // 101 first line + 401 continuation merged into one block
        let msg = entries
            .iter()
            .find(|e| e.id.ends_with("#msg"))
            .unwrap_or_else(|| {
                panic!(
                    "no #msg entry: {:?}",
                    entries.iter().map(|e| &e.id).collect::<Vec<_>>()
                )
            });
        assert_eq!(msg.source, "Hello there, brave\nadventurer of the realm!");

        // Inject a longer Spanish translation and verify structure
        let mut entries = entries;
        for e in &mut entries {
            if e.id.ends_with("#msg") {
                e.translation = Some(
                    "¡Hola, valiente aventurero de todos los reinos conocidos y por conocer, bienvenido seas a estas tierras!"
                        .to_string(),
                );
            }
        }
        plugin.inject(&dir, &entries).unwrap();

        let re = plugin.extract(&dir).unwrap();
        let msg = re.iter().find(|e| e.id.ends_with("#msg")).unwrap();
        // Round-trip: merged text equals the flat translation
        assert_eq!(
            msg.source.replace('\n', " "),
            "¡Hola, valiente aventurero de todos los reinos conocidos y por conocer, bienvenido seas a estas tierras!"
        );
        // And it re-wrapped into more than one line
        assert!(msg.source.contains('\n'), "{}", msg.source);
    }

    #[test]
    fn test_marshal_parse_integer() {
        // Build: header + int(42)
        let mut w = MarshalWriter::new();
        w.write_header();
        w.buf.push(b'i');
        w.write_packed_int(42);
        let val = MarshalValue::parse(&w.buf).unwrap();
        match val {
            MarshalValue::Int(v) => assert_eq!(v, 42),
            _ => panic!("expected Int, got {:?}", val),
        }
    }

    #[test]
    fn test_marshal_parse_string() {
        // Build: header + IVAR string "hello"
        let mut w = MarshalWriter::new();
        w.write_header();
        w.write_string_with_encoding("hello");
        let val = MarshalValue::parse(&w.buf).unwrap();
        assert_eq!(val.as_str(), Some("hello"));
    }

    #[test]
    fn test_marshal_parse_array() {
        let arr = MarshalValue::Array(vec![
            MarshalValue::Str("alpha".to_string()),
            MarshalValue::Str("beta".to_string()),
        ]);
        let bytes = arr.try_serialize().unwrap();
        let parsed = MarshalValue::parse(&bytes).unwrap();
        let items = parsed.as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].as_str(), Some("alpha"));
        assert_eq!(items[1].as_str(), Some("beta"));
    }

    #[test]
    fn test_detect_vxa_directory() {
        let dir_guard = create_vxa_fixture();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RpgMakerVxaPlugin::new();
        assert!(plugin.detect(&dir));
    }

    #[test]
    fn test_detect_ignores_mv() {
        let dir_guard = tempdir();
        let dir = dir_guard.path().to_path_buf();
        let data_dir = dir.join("data"); // lowercase = MV style
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join("Actors.json"), "[]").unwrap();
        let plugin = RpgMakerVxaPlugin::new();
        assert!(!plugin.detect(&dir));
    }

    #[test]
    fn test_extract_strings_from_fixture() {
        let dir_guard = create_vxa_fixture();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RpgMakerVxaPlugin::new();
        let entries = plugin.extract(&dir).unwrap();

        let hero = entries.iter().find(|e| e.id == "Actors.rvdata2#1#@name");
        assert!(
            hero.is_some(),
            "entries: {:?}",
            entries.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
        assert_eq!(hero.unwrap().source, "TestHero");

        let mage = entries.iter().find(|e| e.id == "Actors.rvdata2#2#@name");
        assert!(mage.is_some());
        assert_eq!(mage.unwrap().source, "TestMage");
    }

    #[test]
    fn test_inject_roundtrip() {
        let dir_guard = create_vxa_fixture();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RpgMakerVxaPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();

        for entry in &mut entries {
            if entry.id == "Actors.rvdata2#1#@name" {
                entry.translation = Some("TranslatedHero".to_string());
            }
        }

        plugin.inject(&dir, &entries).unwrap();

        // Re-extract and verify
        let entries2 = plugin.extract(&dir).unwrap();
        let hero = entries2
            .iter()
            .find(|e| e.id == "Actors.rvdata2#1#@name")
            .unwrap();
        assert_eq!(hero.source, "TranslatedHero");
    }

    #[test]
    fn an_encrypted_archive_beside_the_data_is_reported() {
        let plugin = RpgMakerVxaPlugin::new();
        for name in ["Game.rgss3a", "GAME.RGSS2A", "Game.rgssad"] {
            let guard = create_vxa_fixture();
            let game = guard.path();
            assert!(plugin.extract_with_diagnostics(game).unwrap().complete);
            fs::write(game.join(name), b"RGSSAD").unwrap();
            // The rows are all there, with a warning.
            let extraction = plugin.extract_with_diagnostics(game).unwrap();
            assert!(extraction.complete);
            assert!(extraction.warnings.iter().any(|text| text.contains(name)));
            let mut entries = extraction.entries;
            entries[0].translation = Some("Otro".into());
            let report = plugin.inject(game, &entries).unwrap();
            assert_eq!(report.strings_written, 1);
            assert!(report.warnings.iter().any(|text| text.contains(name)));

            // Without the data, the message tells what to do.
            fs::remove_dir_all(game.join("Data")).unwrap();
            for data in [false, true] {
                if data {
                    fs::create_dir(game.join("Data")).unwrap();
                }
                assert!(plugin.detect(game));
                let error = plugin.extract(game).unwrap_err().to_string();
                assert!(error.contains("encrypted archive"), "{error}");
                let refused = plugin.inject(game, &entries).unwrap_err().to_string();
                assert_eq!(refused, error);
            }
            fs::remove_file(game.join(name)).unwrap();
            assert!(!plugin.detect(game));
        }
    }

    #[test]
    fn test_inject_rewraps_flattened_multiline_description() {
        let dir_guard = create_vxa_fixture();
        let dir = dir_guard.path().to_path_buf();
        let plugin = RpgMakerVxaPlugin::new();
        const ID: &str = "Actors.rvdata2#1#@description";

        // Give the fixture a hand-wrapped description to translate against.
        // The source here is single-line, so this value is written verbatim.
        let wrapped = "Un héroe de prueba\nde las montañas del norte.";
        let mut entries = plugin.extract(&dir).unwrap();
        for e in &mut entries {
            if e.id == ID {
                e.translation = Some(wrapped.to_string());
            }
        }
        plugin.inject(&dir, &entries).unwrap();

        // Now the source is multi-line and a provider hands back one flat line.
        let flat = "Una heroina legendaria nacida en las montanas heladas del norte.";
        let mut entries = plugin.extract(&dir).unwrap();
        assert_eq!(
            entries.iter().find(|e| e.id == ID).unwrap().source,
            wrapped,
            "setup: description should now be multi-line"
        );
        for e in &mut entries {
            if e.id == ID {
                e.translation = Some(flat.to_string());
            }
        }
        plugin.inject(&dir, &entries).unwrap();

        let out = plugin.extract(&dir).unwrap();
        let written = &out.iter().find(|e| e.id == ID).unwrap().source;
        assert_eq!(written.lines().count(), 2, "{written:?}");
        for line in written.lines() {
            assert!(
                crate::rpgmaker_mv::visible_len(line) <= 40,
                "line over budget: {line:?}"
            );
        }
        assert_eq!(
            written.split_whitespace().collect::<Vec<_>>(),
            flat.split_whitespace().collect::<Vec<_>>(),
            "re-wrapping must not change wording"
        );
    }

    #[test]
    fn test_inject_preserves_binary_structure() {
        let dir_guard = create_vxa_fixture();
        let dir = dir_guard.path().to_path_buf();
        let file_path = dir.join("Data").join("Actors.rvdata2");
        let original_len = fs::metadata(&file_path).unwrap().len();

        let plugin = RpgMakerVxaPlugin::new();
        let mut entries = plugin.extract(&dir).unwrap();
        for entry in &mut entries {
            if entry.id == "Actors.rvdata2#1#@name" {
                // Same length replacement
                entry.translation = Some("TestHero".to_string());
            }
        }
        plugin.inject(&dir, &entries).unwrap();

        let new_len = fs::metadata(&file_path).unwrap().len();
        let ratio = new_len as f64 / original_len as f64;
        assert!(
            ratio > 0.9 && ratio < 1.1,
            "file size changed too much: {} -> {} (ratio: {:.2})",
            original_len,
            new_len,
            ratio
        );
    }
}
