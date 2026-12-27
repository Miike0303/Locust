use rusqlite::{params, OptionalExtension};

use super::strings::read_entry;
use super::{lock_connection, Database};
use crate::error::Result;
use crate::models::StringEntry;
use crate::translation::natural_cmp;

/// The data file of an event command of RPG Maker MV/MZ:
/// `<File>.json#<index>#[event_<n>#]page_<n>#cmd_<n>[#<field>]`. The whole id must have
/// this form, because the name of a script in an archive can contain `#cmd_` too.
fn event_data_file(id: &str) -> Option<&str> {
    fn numbered(part: Option<&str>, prefix: &str) -> bool {
        part.and_then(|part| part.strip_prefix(prefix))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
    let mut parts = id.split('#');
    let file = parts.next().filter(|file| file.ends_with(".json"))?;
    if !numbered(parts.next(), "") {
        return None;
    }
    let mut part = parts.next();
    if numbered(part, "event_") {
        part = parts.next();
    }
    let command = numbered(part, "page_") && numbered(parts.next(), "cmd_");
    let field_only = parts.next().is_none_or(|field| !field.is_empty()) && parts.next().is_none();
    (command && field_only).then_some(file)
}

/// The script that a row belongs to: its id up to the place in the script. A game
/// archive has many scripts, and every row of them has the path of the archive.
fn script(id: &str) -> Option<&str> {
    event_data_file(id).or_else(|| id.rsplit_once('#').map(|(script, _)| script))
}

/// The `count` ids that are nearest to the row, which is before or after all of them.
fn nearest(mut ids: Vec<String>, count: usize, before: bool) -> Vec<String> {
    let order = |a: &String, b: &String| {
        let order = natural_cmp(a, b);
        if before {
            order.reverse()
        } else {
            order
        }
    };
    if ids.len() > count {
        ids.select_nth_unstable_by(count, order);
        ids.truncate(count);
    }
    ids.sort_by(|a, b| natural_cmp(a, b));
    ids
}

// `+file_path` keeps SQLite on the ids of one script: the index of the files would
// read every row of an archive.
const SCRIPT_IDS: &str = "SELECT id FROM strings
     WHERE id >= ?1 || '#' AND id < ?1 || '$' AND +file_path = ?2";
const FILE_IDS: &str = "SELECT id FROM strings WHERE file_path = ?1 AND instr(id, '#') = 0";

impl Database {
    /// The row, with up to `each_side` rows before and after it in the same script,
    /// in the order of the script.
    pub fn get_neighbors(&self, id: &str, each_side: usize) -> Result<Option<Vec<StringEntry>>> {
        let conn = lock_connection(&self.conn);
        let Some(file_path) = conn
            .prepare_cached("SELECT file_path FROM strings WHERE id = ?1")?
            .query_row([id], |row| row.get::<_, String>(0))
            .optional()?
        else {
            return Ok(None);
        };
        let own_script = script(id);
        let ids: Vec<String> = match own_script {
            Some(script) => conn
                .prepare_cached(SCRIPT_IDS)?
                .query_map(params![script, file_path], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?,
            None => conn
                .prepare_cached(FILE_IDS)?
                .query_map([&file_path], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?,
        };
        let (before, after) = ids
            .into_iter()
            .filter(|other| other != id && script(other) == own_script)
            .partition(|other| natural_cmp(other, id).is_lt());
        let mut rows = Vec::new();
        let before = nearest(before, each_side, true);
        let after = nearest(after, each_side, false);
        for id in before
            .iter()
            .map(String::as_str)
            .chain([id])
            .chain(after.iter().map(String::as_str))
        {
            rows.extend(read_entry(&conn, id)?);
        }
        Ok(Some(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn neighbors(rows: &[(String, &str)], id: &str) -> Vec<String> {
        let db = Database::open_in_memory().unwrap();
        let rows: Vec<_> = rows
            .iter()
            .map(|(id, file)| StringEntry::new(id.as_str(), "text", (*file).into()))
            .collect();
        db.save_entries(&rows).unwrap();
        let rows = db.get_neighbors(id, 3).unwrap().unwrap();
        rows.into_iter().map(|row| row.id).collect()
    }

    fn numbered(
        file: &'static str,
        numbers: &[usize],
        id: impl Fn(usize) -> String,
    ) -> Vec<(String, &'static str)> {
        numbers.iter().map(|n| (id(*n), file)).collect()
    }

    #[test]
    fn neighbors_follow_the_numbers_and_not_the_letters() {
        let ids: [fn(usize) -> String; 6] = [
            |n| format!("script.rpy#{n}"),
            |n| format!("scripts.rpa#chapter2.rpyc#s{n}"),
            |n| format!("Map001.json#0#event_1#page_0#cmd_{n}#msg"),
            |n| format!("Map001.json#0#event_{n}#page_0#cmd_0#msg"),
            |n| format!("Map001.json#0#event_1#page_{n}#cmd_0#msg"),
            |n| format!("Troops.json#1#page_0#cmd_{n}"),
        ];
        let numbers: Vec<_> = (1..=120).collect();
        for id in ids {
            let expected: Vec<_> = (5..=11).map(id).collect();
            assert_eq!(neighbors(&numbered("a", &numbers, id), &id(8)), expected);
        }
    }

    #[test]
    fn neighbors_stop_at_the_ends_of_a_script() {
        let mut rows = Vec::new();
        for script in [
            "chapter1.rpyc",
            "chapter2.rpyc",
            "chapter3.rpyc",
            "0#cmd_1#chapter4.rpyc",
        ] {
            rows.extend(numbered("scripts.rpa", &[0, 1, 2, 3, 4], |n| {
                format!("scripts.rpa#{script}#s{n}")
            }));
        }
        let of = |script: &str, numbers: [usize; 4]| -> Vec<String> {
            numbers.map(|n| format!("scripts.rpa#{script}#s{n}")).into()
        };
        for script in ["chapter2.rpyc", "0#cmd_1#chapter4.rpyc"] {
            let id = |n| format!("scripts.rpa#{script}#s{n}");
            assert_eq!(neighbors(&rows, &id(0)), of(script, [0, 1, 2, 3]));
            assert_eq!(neighbors(&rows, &id(4)), of(script, [1, 2, 3, 4]));
        }
        assert!(Database::open_in_memory()
            .unwrap()
            .get_neighbors("gone", 3)
            .unwrap()
            .is_none());
    }

    #[test]
    fn neighbors_stay_in_their_file() {
        let mut rows = numbered("dialogue.json", &[2, 10, 9], |n| format!("r{n}"));
        rows.push(("r8".into(), "other.json"));
        rows.push(("dialogue.json#1".into(), "dialogue.json"));
        assert_eq!(neighbors(&rows, "r9"), ["r2", "r9", "r10"]);
        let rows = [
            ("a.rpy#1".into(), "one/a.rpy"),
            ("a.rpy#2".into(), "two/a.rpy"),
        ];
        assert_eq!(neighbors(&rows, "a.rpy#2"), ["a.rpy#2"]);
    }

    #[test]
    fn neighbors_read_one_script_of_an_archive() {
        let db = Database::open_in_memory().unwrap();
        let conn = lock_connection(&db.conn);
        let plan: String = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {SCRIPT_IDS}"))
            .unwrap()
            .query_row(["a", "b"], |row| row.get(3))
            .unwrap();
        assert!(plan.contains("(id>? AND id<?)"), "{plan}");
    }
}
