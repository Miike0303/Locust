//! Exact layouts of a game's own scripts.
//!
//! A released Unity game has no type trees, but a Mono build ships its compiled
//! scripts in `<Game>_Data/Managed/*.dll`, and Unity saves the fields of a
//! script in the order they are declared. This module turns a class into the
//! layout of its saved objects. It gives up on anything it does not know, and a
//! reader must also check that the layout covers the object to its last byte.

use crate::dotnet_metadata::{
    take_byte, take_number, Assembly, Read, Unreadable, ASSEMBLY_REF, FIELD, TYPE_DEF, TYPE_REF,
    TYPE_SPEC,
};
use crate::unity_serialized::{repeated_texts, LayoutOp};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// Bounds for damaged files: base classes, moved types, types inside types.
const MAX_CHAIN: usize = 32;
/// The work for one class, and for all the classes of a game.
const MAX_CLASS_WORK: usize = 100_000;
const MAX_GAME_WORK: usize = 10_000_000;
/// Every text of an object carries the path of its field.
const MAX_PATH_BYTES: usize = 512;

#[derive(Debug, Clone)]
struct Class {
    dll: Arc<Assembly>,
    /// The name of the file, in lowercase and without its extension.
    library: Arc<str>,
    row: usize,
    /// What `T` stands for in a generic class. Shared: a damaged file can use
    /// each argument many times, level after level.
    arguments: Arc<[Type]>,
    /// How deeply the arguments hold classes with arguments.
    level: usize,
}

#[derive(Debug, Clone)]
enum Type {
    /// Its width, and whether the next field starts at a multiple of 4.
    Number(usize, bool),
    Text,
    Class(Class),
    List(Box<Type>),
    /// Unity never saves it.
    Unsaved,
}

enum Base {
    None,
    /// `MonoBehaviour`, `ScriptableObject` or `Object`.
    Unity,
    System(String),
    Class(Class),
}

/// Unity never saves lists of lists. Leaving them out here also keeps every type
/// small to copy.
fn list_of(element: Type) -> Type {
    match element {
        Type::List(_) | Type::Unsaved => Type::Unsaved,
        element => Type::List(Box::new(element)),
    }
}

fn number_type(code: usize) -> Option<Type> {
    Some(match code {
        0x02 | 0x04 | 0x05 => Type::Number(1, true),
        0x03 | 0x06 | 0x07 => Type::Number(2, true),
        0x08 | 0x09 | 0x0C => Type::Number(4, false),
        0x0A | 0x0B | 0x0D => Type::Number(8, false),
        _ => return None,
    })
}

/// Unity's own value types, saved as plain numbers.
fn engine_struct_size(name: &str) -> Option<usize> {
    Some(match name {
        "Color32" | "LayerMask" => 4,
        "Vector2" | "Vector2Int" => 8,
        "Vector3" | "Vector3Int" => 12,
        "Vector4" | "Quaternion" | "Color" | "Rect" | "RectInt" | "RectOffset" | "Hash128" => 16,
        "Bounds" | "BoundsInt" => 24,
        "Matrix4x4" => 64,
        _ => return None,
    })
}

fn library_name(path: &Path) -> String {
    let name = path.file_stem().unwrap_or_default();
    name.to_string_lossy().to_lowercase()
}

type Layout = Arc<Vec<LayoutOp>>;

#[derive(Debug)]
struct Scripts {
    files: HashMap<String, PathBuf>,
    assemblies: HashMap<String, Option<Arc<Assembly>>>,
    /// By assembly, namespace and class.
    layouts: HashMap<[String; 3], Option<Layout>>,
    /// Unity stops saving classes inside classes at this depth.
    max_nesting: usize,
    saves_generic_fields: bool,
    curve_key_bytes: usize,
    gradient_bytes: usize,
    class_work_left: usize,
    game_work_left: usize,
}

impl Scripts {
    fn work(&mut self, amount: usize) -> Read<()> {
        self.class_work_left = self.class_work_left.checked_sub(amount).ok_or(Unreadable)?;
        Ok(())
    }

    fn assembly(&mut self, library: &str) -> Read<Arc<Assembly>> {
        let files = &self.files;
        let open = || {
            let dll = Assembly::open(files.get(library)?).ok()?;
            Some(Arc::new(dll))
        };
        let found = self.assemblies.entry(library.to_owned());
        found.or_insert_with(open).clone().ok_or(Unreadable)
    }

    fn find(&mut self, assembly: &str, namespace: &str, name: &str) -> Read<Class> {
        let key = (namespace.to_owned(), name.to_owned());
        let mut library = assembly.to_lowercase();
        for _ in 0..MAX_CHAIN {
            self.work(1)?;
            let dll = self.assembly(&library)?;
            if let Some(&row) = dll.types.get(&key) {
                return Ok(Class {
                    dll,
                    library: library.into(),
                    row,
                    arguments: Arc::new([]),
                    level: 0,
                });
            }
            let row = *dll.moved.get(&key).ok_or(Unreadable)?;
            library = dll.string(ASSEMBLY_REF, row, 6)?.to_lowercase();
        }
        Err(Unreadable)
    }

    fn referenced(&mut self, dll: &Assembly, row: usize, depth: usize) -> Read<Class> {
        self.work(1)?;
        let scope = dll.cell(TYPE_REF, row, 0)?;
        let (namespace, name) = dll.type_name(TYPE_REF, row)?;
        match scope & 3 {
            2 => self.find(dll.string(ASSEMBLY_REF, scope >> 2, 6)?, namespace, name),
            // A type inside another one.
            3 if depth < MAX_CHAIN => {
                let outer = self.referenced(dll, scope >> 2, depth + 1)?;
                let inner = outer.dll.nested.get(&(outer.row, name.to_owned()));
                let row = *inner.ok_or(Unreadable)?;
                Ok(Class { row, ..outer })
            }
            _ => Err(Unreadable),
        }
    }

    /// The class of a token in a signature or of a base class in `from`.
    fn resolve(&mut self, from: &Class, token: usize, depth: usize) -> Read<Class> {
        match token & 3 {
            0 => Ok(Class {
                row: token >> 2,
                arguments: Arc::new([]),
                level: 0,
                ..from.clone()
            }),
            1 => self.referenced(&from.dll, token >> 2, 0),
            2 => {
                let mut signature = from.dll.signature(TYPE_SPEC, token >> 2, 0)?;
                match self.field_type(from, &mut signature, depth + 1)? {
                    Type::Class(class) => Ok(class),
                    _ => Err(Unreadable),
                }
            }
            _ => Err(Unreadable),
        }
    }

    /// The codes are those of ECMA-335 II.23.1.16.
    fn field_type(&mut self, from: &Class, signature: &mut &[u8], depth: usize) -> Read<Type> {
        if depth > MAX_CHAIN {
            return Err(Unreadable);
        }
        self.work(1)?;
        let code = take_byte(signature)?;
        if let Some(number) = number_type(code) {
            return Ok(number);
        }
        Ok(match code {
            0x0E => Type::Text,
            0x11 | 0x12 => {
                let token = take_number(signature)?;
                self.named(from, code, token, Vec::new(), depth)?
            }
            0x13 => {
                let argument = take_number(signature)?;
                from.arguments.get(argument).ok_or(Unreadable)?.clone()
            }
            0x15 => {
                let kind = take_byte(signature)?;
                let token = take_number(signature)?;
                let mut arguments = Vec::new();
                for _ in 0..take_number(signature)? {
                    arguments.push(self.field_type(from, signature, depth + 1)?);
                }
                self.named(from, kind, token, arguments, depth)?
            }
            0x1D => list_of(self.field_type(from, signature, depth + 1)?),
            // A modifier such as `volatile`, then the type itself.
            0x1F | 0x20 => {
                take_number(signature)?;
                self.field_type(from, signature, depth + 1)?
            }
            0x01 | 0x16 | 0x18 | 0x19 | 0x1C => Type::Unsaved,
            // Pointers and arrays of several dimensions: the rest is not read.
            _ => {
                *signature = &[];
                Type::Unsaved
            }
        })
    }

    fn named(
        &mut self,
        from: &Class,
        kind: usize,
        token: usize,
        mut arguments: Vec<Type>,
        depth: usize,
    ) -> Read<Type> {
        let mut system_class = false;
        if token & 3 == 1 {
            let (namespace, name) = from.dll.type_name(TYPE_REF, token >> 2)?;
            if (namespace, name) == ("System.Collections.Generic", "List`1") {
                return Ok(list_of(arguments.pop().ok_or(Unreadable)?));
            }
            // A value type could be an enum, which is saved.
            system_class = kind == 0x12 && namespace.split('.').next() == Some("System");
        }
        let levels = arguments.iter().map(|argument| match argument {
            Type::Class(class) => class.level + 1,
            Type::List(element) => match &**element {
                Type::Class(class) => class.level + 1,
                _ => 1,
            },
            _ => 1,
        });
        let level = levels.max().unwrap_or(0);
        if level > MAX_CHAIN {
            return Err(Unreadable);
        }
        match self.resolve(from, token, depth) {
            Ok(class) => Ok(Type::Class(Class {
                level,
                arguments: arguments.into(),
                ..class
            })),
            Err(Unreadable) if system_class => Ok(Type::Unsaved),
            Err(Unreadable) => Err(Unreadable),
        }
    }

    fn base(&mut self, class: &Class) -> Read<Base> {
        self.work(1)?;
        let token = class.dll.cell(TYPE_DEF, class.row, 3)?;
        if token >> 2 == 0 {
            return Ok(Base::None);
        }
        let known = |name: (&str, &str)| match name {
            ("UnityEngine", "MonoBehaviour" | "ScriptableObject" | "Object") => Some(Base::Unity),
            ("System", name) => Some(Base::System(name.to_owned())),
            _ => None,
        };
        if token & 3 == 1 {
            if let Some(base) = known(class.dll.type_name(TYPE_REF, token >> 2)?) {
                return Ok(base);
            }
        }
        let base = self.resolve(class, token, 0)?;
        let name = known(base.dll.type_name(TYPE_DEF, base.row)?);
        Ok(name.unwrap_or(Base::Class(base)))
    }

    /// Unity's objects are saved on their own, and a field points to them.
    fn is_unity_object(&mut self, class: &Class) -> Read<bool> {
        let mut class = class.clone();
        for _ in 0..MAX_CHAIN {
            if class.dll.type_name(TYPE_DEF, class.row)? == ("UnityEngine", "Object") {
                return Ok(true);
            }
            class = match self.base(&class)? {
                Base::Unity => return Ok(true),
                Base::None | Base::System(_) => return Ok(false),
                Base::Class(base) => base,
            };
        }
        Err(Unreadable)
    }

    /// The saved fields of a class, after those of its base classes.
    fn members(&mut self, class: &Class, path: &str, nesting: usize) -> Read<Vec<LayoutOp>> {
        let mut classes = vec![class.clone()];
        while let Base::Class(base) = self.base(&classes[classes.len() - 1])? {
            if classes.len() == MAX_CHAIN {
                return Err(Unreadable);
            }
            classes.push(base);
        }
        let mut out = Vec::new();
        for class in classes.iter().rev() {
            let dll = &class.dll;
            for field in dll.fields(class.row)? {
                self.work(1)?;
                let flags = dll.cell(FIELD, field, 0)?;
                // Static, read-only, constant or [NonSerialized].
                if flags & 0xF0 != 0 {
                    continue;
                }
                if dll.by_reference.contains(&field) {
                    return Err(Unreadable);
                }
                let is_public = flags & 7 == 6;
                if !is_public && !dll.serialized.contains(&field) {
                    continue;
                }
                let mut signature = dll.signature(FIELD, field, 2)?;
                take_byte(&mut signature)?; // the mark of a field
                let kind = self.field_type(class, &mut signature, 0)?;
                let path = format!("{path}{}", dll.string(FIELD, field, 1)?);
                let saved = self.saved(&kind, &path, nesting, false)?;
                out.extend(saved.unwrap_or_default());
            }
        }
        Ok(out)
    }

    /// How a value is saved; `None` when Unity leaves the field out.
    fn saved(
        &mut self,
        kind: &Type,
        path: &str,
        nesting: usize,
        in_list: bool,
    ) -> Read<Option<Vec<LayoutOp>>> {
        self.work(1 + path.len() / 32)?;
        if path.len() > MAX_PATH_BYTES {
            return Err(Unreadable);
        }
        Ok(Some(match kind {
            Type::Unsaved => return Ok(None),
            Type::Text => vec![LayoutOp::String(path.to_owned())],
            // Small numbers are packed inside a list.
            Type::Number(width, true) if !in_list => vec![LayoutOp::Bytes(*width), LayoutOp::Align],
            Type::Number(width, _) => vec![LayoutOp::Bytes(*width)],
            Type::List(element) => {
                let element = self.saved(element, &format!("{path}[]"), nesting, true)?;
                let Some(element) = element else {
                    return Ok(None);
                };
                vec![LayoutOp::Array(element), LayoutOp::Align]
            }
            Type::Class(class) => return self.saved_class(class, path, nesting, in_list),
        }))
    }

    fn saved_class(
        &mut self,
        class: &Class,
        path: &str,
        nesting: usize,
        in_list: bool,
    ) -> Read<Option<Vec<LayoutOp>>> {
        if self.is_unity_object(class)? {
            return Ok(Some(vec![LayoutOp::Bytes(12)]));
        }
        let dll = &class.dll;
        let base = self.base(class)?;
        let system_base = match &base {
            Base::System(name) => name.as_str(),
            _ => "",
        };
        if system_base == "Enum" {
            for field in dll.fields(class.row)? {
                self.work(1)?;
                // The one field that is not static holds the number.
                if dll.cell(FIELD, field, 0)? & 0x10 == 0 {
                    let signature = dll.signature(FIELD, field, 2)?;
                    let code = *signature.get(1).ok_or(Unreadable)?;
                    return match number_type(code.into()).ok_or(Unreadable)? {
                        Type::Number(8, _) => Ok(None),
                        number => self.saved(&number, path, nesting, in_list),
                    };
                }
            }
            return Err(Unreadable);
        }
        let (namespace, name) = dll.type_name(TYPE_DEF, class.row)?;
        if namespace == "UnityEngine" {
            if let Some(size) = engine_struct_size(name) {
                return Ok(Some(vec![LayoutOp::Bytes(size)]));
            }
            match name {
                "AnimationCurve" => {
                    let key = LayoutOp::Bytes(self.curve_key_bytes);
                    let keys = LayoutOp::Array(vec![key]);
                    return Ok(Some(vec![keys, LayoutOp::Align, LayoutOp::Bytes(12)]));
                }
                "Gradient" => {
                    let size = LayoutOp::Bytes(self.gradient_bytes);
                    return Ok(Some(vec![size, LayoutOp::Align]));
                }
                "GUIStyle" => return Err(Unreadable),
                _ => {}
            }
        }
        let flags = dll.cell(TYPE_DEF, class.row, 0)?;
        let is_interface_or_abstract = flags & 0xA0 != 0;
        let is_serializable = flags & 0x2000 != 0;
        let library = class.library.split('.').next().unwrap_or_default();
        if is_interface_or_abstract
            || !is_serializable
            || !(class.arguments.is_empty() || self.saves_generic_fields)
            || system_base == "MulticastDelegate"
            || matches!(library, "mscorlib" | "system" | "netstandard")
            || nesting == self.max_nesting
        {
            return Ok(None);
        }
        let members = self.members(class, &format!("{path}."), nesting + 1)?;
        Ok(Some(members))
    }

    fn layout(&mut self, key: [String; 3]) -> Option<Layout> {
        if let Some(known) = self.layouts.get(&key) {
            return known.clone();
        }
        let allowed = MAX_CLASS_WORK.min(self.game_work_left);
        self.class_work_left = allowed;
        let [assembly, namespace, name] = &key;
        let fields = self
            .find(assembly, namespace, name)
            .and_then(|class| self.members(&class, "", 0));
        self.game_work_left -= allowed - self.class_work_left;
        // m_GameObject, m_Enabled, m_Script and the name come first.
        let layout = fields.ok().map(|fields| {
            let mut all = vec![
                LayoutOp::Bytes(12),
                LayoutOp::Bytes(1),
                LayoutOp::Align,
                LayoutOp::Bytes(12),
                LayoutOp::String("m_Name".into()),
            ];
            all.extend(fields);
            Arc::new(all)
        });
        self.layouts.insert(key, layout.clone());
        layout
    }
}

/// The scripts of one game.
#[derive(Debug)]
pub(crate) struct GameScripts {
    scripts: Mutex<Scripts>,
    data_folder: PathBuf,
    /// Filled the first time that a field needs it.
    repeated: OnceLock<HashSet<String>>,
}

impl GameScripts {
    /// The scripts beside a data file. `None` for a game without `Managed`
    /// assemblies: IL2CPP builds have none.
    pub(crate) fn beside(data_file: &Path, unity_version: &str) -> Option<Arc<Self>> {
        type Game = (PathBuf, String);
        type Games = Vec<(Game, [Option<SystemTime>; 2], Arc<GameScripts>)>;
        static GAMES: OnceLock<Mutex<Games>> = OnceLock::new();
        let managed = data_file
            .ancestors()
            .skip(1)
            .map(|folder| folder.join("Managed"))
            .find(|folder| folder.is_dir())?;
        // A game update writes its scripts again.
        let changed = |path: &Path| path.metadata().and_then(|m| m.modified()).ok();
        let times = [&managed, &managed.join("Assembly-CSharp.dll")].map(|path| changed(path));
        let game = (managed, unity_version.to_owned());
        let mut games = GAMES.get_or_init(Mutex::default).lock().ok()?;
        if let Some((_, _, scripts)) = games.iter().find(|g| g.0 == game && g.1 == times) {
            return Some(scripts.clone());
        }
        let scripts = Arc::new(Self::open(&game.0, unity_version)?);
        games.retain(|known| known.0 != game);
        if games.len() >= 4 {
            games.remove(0);
        }
        games.push((game, times, scripts.clone()));
        Some(scripts)
    }

    fn open(managed: &Path, unity_version: &str) -> Option<Self> {
        let mut parts = unity_version.split('.').map(str::parse::<u32>);
        let version = (parts.next()?.ok()?, parts.next()?.ok()?);
        let files = std::fs::read_dir(managed)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
            })
            .map(|path| (library_name(&path), path))
            .collect();
        let scripts = Mutex::new(Scripts {
            files,
            assemblies: HashMap::new(),
            layouts: HashMap::new(),
            max_nesting: if version < (2019, 1) { 7 } else { 10 },
            saves_generic_fields: version >= (2020, 1),
            curve_key_bytes: if version < (2018, 1) { 16 } else { 28 },
            gradient_bytes: match version {
                v if v < (2017, 1) => 70,
                v if v < (2022, 2) => 166,
                _ => 164,
            },
            class_work_left: 0,
            game_work_left: MAX_GAME_WORK,
        });
        Some(Self {
            scripts,
            data_folder: managed.parent()?.to_owned(),
            repeated: OnceLock::new(),
        })
    }

    /// Whether two fields of the game's scripts hold this text.
    pub(crate) fn repeats(&self, text: &str) -> bool {
        self.repeated
            .get_or_init(|| repeated_texts(&self.data_folder))
            .contains(text.trim())
    }

    /// The whole saved object of a script class, from its first byte.
    pub(crate) fn layout(&self, assembly: &str, namespace: &str, class: &str) -> Option<Layout> {
        let assembly = assembly.strip_suffix(".dll").unwrap_or(assembly);
        let key = [assembly, namespace, class].map(str::to_owned);
        self.scripts.lock().ok()?.layout(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unity_serialized::parse_layout_schema;

    fn scripts(unity_version: &str) -> GameScripts {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unity-scripts");
        GameScripts::open(&folder, unity_version).unwrap()
    }

    fn layout(class: &str) -> Option<Layout> {
        scripts("2021.3.5f1").layout("Assembly-CSharp.dll", "", class)
    }

    const HEAD: &str = "12 1 a 12 s:m_Name";

    /// `tests/fixtures/unity-scripts/Assembly-CSharp.cs` has one field per
    /// rule: what is not in the layout is what Unity leaves out.
    #[test]
    fn a_script_is_laid_out_as_unity_saves_it() {
        let expected = "s:first s:title 1 a 1 a 4 8 [ 1 ] a [ 1 ] a 2 a 1 a \
            [ 2 a 1 a ] a s:pair.key s:pair.value.key 4 16 [ 28 ] a 12 166 a 12 [ 12 ] a \
            [ 12 s:onDone.m_Calls[].m_MethodName s:onDone.m_Calls[].m_StringArgument 1 a 4 ] a \
            s:ending";
        let schema = format!("{HEAD} {expected}");
        assert_eq!(*layout("Quest").unwrap(), parse_layout_schema(&schema));
        // The rules changed with the engine.
        let newer = scripts("2022.3.1f1").layout("Assembly-CSharp", "", "Quest");
        let newer_schema = schema.replace(" 166 ", " 164 ");
        assert_eq!(*newer.unwrap(), parse_layout_schema(&newer_schema));
        let older = scripts("2017.4.1f1").layout("Assembly-CSharp", "", "Quest");
        let older_schema = schema
            .replace(" s:pair.key s:pair.value.key 4 ", " ")
            .replace(" [ 28 ] ", " [ 16 ] ");
        assert_eq!(*older.unwrap(), parse_layout_schema(&older_schema));
    }

    #[test]
    fn a_class_inside_itself_stops_at_the_depth_of_unity() {
        fn depth(ops: &[LayoutOp]) -> usize {
            let deeper = ops.iter().map(|op| match op {
                LayoutOp::Array(element) => 1 + depth(element),
                _ => 0,
            });
            deeper.max().unwrap_or(0)
        }
        assert_eq!(depth(&layout("Story").unwrap()), 9);
        let older = scripts("2017.4.1f1").layout("Assembly-CSharp", "", "Story");
        assert_eq!(depth(&older.unwrap()), 6);
    }

    /// Each level of these two has eight times the types of the one before.
    /// `Maze` saves none of them, and `Palace` far too many.
    #[test]
    fn types_that_grow_at_each_level_take_little_work() {
        let scripts = scripts("2021.3.5f1");
        let maze = scripts.layout("Assembly-CSharp", "", "Maze").unwrap();
        assert_eq!(*maze, parse_layout_schema(HEAD));
        assert!(scripts.layout("Assembly-CSharp", "", "Palace").is_none());
        // The next class has its own limit.
        assert!(scripts.layout("Assembly-CSharp", "", "Quest").is_some());
    }

    #[test]
    fn a_list_of_lists_is_not_kept() {
        let list = list_of(Type::Text);
        assert!(matches!(&list, Type::List(_)));
        assert!(matches!(list_of(list), Type::Unsaved));
    }

    #[test]
    fn a_class_with_anything_unknown_has_no_layout() {
        for class in ["Graph", "Skin", "Missing"] {
            assert!(layout(class).is_none(), "{class}");
        }
        let elsewhere = scripts("2021.3.5f1").layout("Missing", "", "Quest");
        assert!(elsewhere.is_none());
    }

    #[test]
    fn the_scripts_of_a_game_are_beside_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("Game_Data");
        let bundle = data.join("StreamingAssets/texts.bundle/CAB-1");
        assert!(GameScripts::beside(&bundle, "2021.3.5f1").is_none());
        std::fs::create_dir_all(data.join("Managed")).unwrap();
        let first = GameScripts::beside(&bundle, "2021.3.5f1").unwrap();
        let again = GameScripts::beside(&data.join("level0"), "2021.3.5f1").unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        // A bundle built with another version does not take its place.
        let other = GameScripts::beside(&bundle, "2022.3.1f1").unwrap();
        let again = GameScripts::beside(&bundle, "2021.3.5f1").unwrap();
        assert!(!Arc::ptr_eq(&first, &other) && Arc::ptr_eq(&first, &again));
    }
}
